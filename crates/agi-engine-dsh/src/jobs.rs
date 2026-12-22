//! Folding DSH's background jobs into the phone's task list.
//!
//! `job/registered` and `job/settled` are not conversation rows — the projection
//! drops them — but the session page still draws every job that has not been
//! forgotten. This module is pure: a page of raw log records goes in, the list
//! comes out. The engine keeps a second copy from the live feed and merges it
//! here, because a page can be cut before a job that already settled on the wire,
//! and a feed can be joined after the register event scrolled out of the window.

use std::collections::HashMap;

use agi_engine::{BackgroundTask, BackgroundTaskStatus};
use serde_json::Value;

use crate::projection::event_of;

/// Read one forwarded payload or one raw log record as a job update.
///
/// Anything that is not `job/registered` or `job/settled`, or that names no
/// job, is `None`. A settled event whose register was truncated out of the
/// window is still a whole task: it carries its own id, kind, label and times.
pub(crate) fn task_from_payload(payload: &Value) -> Option<BackgroundTask> {
    let event = event_of(payload)?;
    let kind = event.get("type")?.as_str()?;
    let data = event.get("data")?;
    let id = non_empty(data, "jobId")?;
    match kind {
        "job/registered" => Some(BackgroundTask {
            id,
            kind: non_empty(data, "kind").unwrap_or_default(),
            label: non_empty(data, "label").unwrap_or_default(),
            status: BackgroundTaskStatus::Running,
            started_at: epoch_ms(data, "startedAt").unwrap_or(0),
            finished_at: None,
            detail: None,
            exit_code: None,
        }),
        "job/settled" => {
            let outcome = data.get("outcome");
            let status = non_empty(data, "status")
                .or_else(|| outcome.and_then(|value| non_empty(value, "status")))
                .map(|status| status_of(&status))
                .unwrap_or(BackgroundTaskStatus::Failed);
            Some(BackgroundTask {
                id,
                kind: non_empty(data, "kind").unwrap_or_default(),
                label: non_empty(data, "label").unwrap_or_default(),
                status,
                started_at: epoch_ms(data, "startedAt").unwrap_or(0),
                finished_at: epoch_ms(data, "finishedAt"),
                detail: non_empty(data, "detail")
                    .or_else(|| outcome.and_then(|value| non_empty(value, "detail")))
                    .or_else(|| non_empty(data, "cause")),
                exit_code: exit_code(data).or_else(|| outcome.and_then(exit_code)),
            })
        }
        _ => None,
    }
}

/// Fold one raw page into the task list.
///
/// Records are applied in log order, not page order. A window that returns the
/// settlement before the registration still keeps the registration's label and
/// then the settlement's outcome. A settlement with no registration at all —
/// the register event fell out of the window — stands on its own.
pub fn fold_raw_events(records: &[Value]) -> Vec<BackgroundTask> {
    let mut ordered = Vec::new();
    for record in records {
        let Some(event) = event_of(record) else {
            continue;
        };
        let Some(task) = task_from_payload(record) else {
            continue;
        };
        let seq = event.get("seq").and_then(Value::as_i64).unwrap_or(0);
        ordered.push((seq, task));
    }
    ordered.sort_by_key(|(seq, _)| *seq);
    let mut jobs = HashMap::new();
    for (_, task) in ordered {
        upsert(&mut jobs, task);
    }
    sort_tasks(jobs.into_values().collect())
}

/// Overlay the live cache on a folded page.
///
/// The page is the log. The cache is what the feed has already applied, which
/// can be newer than the page (a settlement that landed after the cut) or the
/// only copy of a job the page no longer contains. A terminal status is never
/// walked back to `running`.
pub fn merge(page: Vec<BackgroundTask>, cache: Vec<BackgroundTask>) -> Vec<BackgroundTask> {
    let mut jobs = HashMap::new();
    for task in page {
        upsert(&mut jobs, task);
    }
    for task in cache {
        upsert(&mut jobs, task);
    }
    sort_tasks(jobs.into_values().collect())
}

/// Insert `incoming`, or fold it into the job already stored under its id.
///
/// The first non-empty label, kind and start time win. Status, finish time,
/// detail and exit code move forward: a later settlement replaces a running
/// row, and a register event that shows up after the settlement does not
/// restart it.
pub(crate) fn upsert(jobs: &mut HashMap<String, BackgroundTask>, incoming: BackgroundTask) {
    let Some(existing) = jobs.get_mut(&incoming.id) else {
        jobs.insert(incoming.id.clone(), incoming);
        return;
    };
    if existing.label.is_empty() && !incoming.label.is_empty() {
        existing.label = incoming.label.clone();
    }
    if existing.kind.is_empty() && !incoming.kind.is_empty() {
        existing.kind = incoming.kind.clone();
    }
    if existing.started_at == 0 && incoming.started_at != 0 {
        existing.started_at = incoming.started_at;
    }
    if !adopts_progress(existing, &incoming) {
        return;
    }
    existing.status = incoming.status;
    if incoming.finished_at.is_some() {
        existing.finished_at = incoming.finished_at;
    }
    if incoming.detail.is_some() {
        existing.detail = incoming.detail;
    }
    if incoming.exit_code.is_some() {
        existing.exit_code = incoming.exit_code;
    }
}

/// Running jobs first (newest start first), then settled jobs by finish time.
pub(crate) fn sort_tasks(mut tasks: Vec<BackgroundTask>) -> Vec<BackgroundTask> {
    tasks.sort_by(|left, right| {
        let left_running = left.status == BackgroundTaskStatus::Running;
        let right_running = right.status == BackgroundTaskStatus::Running;
        match (left_running, right_running) {
            (true, false) => std::cmp::Ordering::Less,
            (false, true) => std::cmp::Ordering::Greater,
            (true, true) => right
                .started_at
                .cmp(&left.started_at)
                .then_with(|| left.id.cmp(&right.id)),
            (false, false) => {
                let left_at = left.finished_at.unwrap_or(left.started_at);
                let right_at = right.finished_at.unwrap_or(right.started_at);
                right_at.cmp(&left_at).then_with(|| left.id.cmp(&right.id))
            }
        }
    });
    tasks
}

/// A running row accepts any newer observation. A settled row accepts another
/// settlement that is at least as new, and refuses to go back to running.
fn adopts_progress(existing: &BackgroundTask, incoming: &BackgroundTask) -> bool {
    let existing_done = existing.status != BackgroundTaskStatus::Running;
    let incoming_done = incoming.status != BackgroundTaskStatus::Running;
    match (existing_done, incoming_done) {
        (false, _) => true,
        (true, false) => false,
        (true, true) => {
            let existing_at = existing.finished_at.unwrap_or(existing.started_at);
            let incoming_at = incoming.finished_at.unwrap_or(incoming.started_at);
            incoming_at >= existing_at
        }
    }
}

fn status_of(raw: &str) -> BackgroundTaskStatus {
    if raw.eq_ignore_ascii_case("completed") {
        BackgroundTaskStatus::Completed
    } else if raw.eq_ignore_ascii_case("killed") {
        BackgroundTaskStatus::Killed
    } else if raw.eq_ignore_ascii_case("running") {
        BackgroundTaskStatus::Running
    } else if raw.eq_ignore_ascii_case("failed") {
        BackgroundTaskStatus::Failed
    } else {
        // An unrecognised settlement is still over: leaving it `running` would
        // pin a finished job at the top of the list forever.
        BackgroundTaskStatus::Failed
    }
}

fn non_empty(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

fn epoch_ms(value: &Value, key: &str) -> Option<i64> {
    value.get(key).and_then(Value::as_i64)
}

fn exit_code(value: &Value) -> Option<i32> {
    value
        .get("exitCode")
        .and_then(Value::as_i64)
        .and_then(|code| i32::try_from(code).ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn record(seq: i64, kind: &str, data: Value) -> Value {
        json!({ "type": kind, "seq": seq, "time": seq, "data": data })
    }

    fn ids(tasks: &[BackgroundTask]) -> Vec<&str> {
        tasks.iter().map(|task| task.id.as_str()).collect()
    }

    #[test]
    fn a_register_then_a_settlement_keeps_the_original_identity() {
        let tasks = fold_raw_events(&[
            record(
                2,
                "job/settled",
                json!({
                    "jobId": "job-1",
                    "kind": "other",
                    "label": "replaced",
                    "startedAt": 9,
                    "finishedAt": 2_000,
                    "status": "completed",
                    "detail": "exit code: 0",
                    "exitCode": 0
                }),
            ),
            record(
                1,
                "job/registered",
                json!({
                    "jobId": "job-1",
                    "owner": "turn-1",
                    "kind": "bash",
                    "label": "echo hi",
                    "startedAt": 1_000,
                    "toolCall": { "callId": "c1" }
                }),
            ),
        ]);
        assert_eq!(tasks.len(), 1);
        let task = &tasks[0];
        assert_eq!(task.id, "job-1");
        assert_eq!(task.kind, "bash");
        assert_eq!(task.label, "echo hi");
        assert_eq!(task.started_at, 1_000);
        assert_eq!(task.status, BackgroundTaskStatus::Completed);
        assert_eq!(task.finished_at, Some(2_000));
        assert_eq!(task.detail.as_deref(), Some("exit code: 0"));
        assert_eq!(task.exit_code, Some(0));
        let wire = serde_json::to_value(task).unwrap();
        assert_eq!(wire["startedAt"], 1_000);
        assert_eq!(wire["finishedAt"], 2_000);
        assert_eq!(wire["exitCode"], 0);
        assert_eq!(wire["status"], "completed");
    }

    #[test]
    fn running_jobs_sort_ahead_of_settled_ones() {
        let tasks = fold_raw_events(&[
            record(
                1,
                "job/registered",
                json!({"jobId": "run-old", "kind": "bash", "label": "old", "startedAt": 100}),
            ),
            record(
                2,
                "job/registered",
                json!({"jobId": "run-new", "kind": "bash", "label": "new", "startedAt": 300}),
            ),
            record(
                3,
                "job/settled",
                json!({
                    "jobId": "done-new", "kind": "bash", "label": "done",
                    "startedAt": 10, "finishedAt": 400, "status": "completed"
                }),
            ),
            record(
                4,
                "job/settled",
                json!({
                    "jobId": "done-old", "kind": "bash", "label": "older",
                    "startedAt": 10, "finishedAt": 50, "status": "failed"
                }),
            ),
            record(
                5,
                "job/settled",
                json!({
                    "jobId": "killed-tie-b", "kind": "bash", "label": "b",
                    "startedAt": 10, "finishedAt": 50, "status": "killed"
                }),
            ),
            record(
                6,
                "job/settled",
                json!({
                    "jobId": "killed-tie-a", "kind": "bash", "label": "a",
                    "startedAt": 10, "finishedAt": 50, "status": "killed"
                }),
            ),
            record(
                7,
                "job/settled",
                json!({
                    "jobId": "no-finish", "kind": "bash", "label": "open",
                    "startedAt": 40, "status": "failed"
                }),
            ),
        ]);
        assert_eq!(
            ids(&tasks),
            [
                "run-new",
                "run-old",
                "done-new",
                "done-old",
                "killed-tie-a",
                "killed-tie-b",
                "no-finish",
            ]
        );
        assert!(tasks[..2]
            .iter()
            .all(|task| task.status == BackgroundTaskStatus::Running));
    }

    #[test]
    fn a_settlement_without_its_registration_is_still_a_task() {
        let wrapped = json!({
            "header": { "origin": "session" },
            "event": {
                "type": "job/settled",
                "seq": 4,
                "time": 4,
                "data": {
                    "jobId": "job-orphan",
                    "kind": "bash",
                    "label": "sleep 30",
                    "startedAt": 10,
                    "finishedAt": 40,
                    "status": "killed",
                    "cause": "cancelled"
                }
            }
        });
        let tasks = fold_raw_events(&[wrapped]);
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].id, "job-orphan");
        assert_eq!(tasks[0].kind, "bash");
        assert_eq!(tasks[0].label, "sleep 30");
        assert_eq!(tasks[0].started_at, 10);
        assert_eq!(tasks[0].finished_at, Some(40));
        assert_eq!(tasks[0].status, BackgroundTaskStatus::Killed);
        assert_eq!(tasks[0].detail.as_deref(), Some("cancelled"));
    }

    #[test]
    fn a_nested_outcome_fills_status_detail_and_exit_code() {
        let tasks = fold_raw_events(&[record(
            1,
            "job/settled",
            json!({
                "jobId": "job-1",
                "kind": "bash",
                "label": "npm test",
                "startedAt": 5,
                "finishedAt": 9,
                "outcome": { "status": "completed", "detail": "ok", "exitCode": 0, "result": "pass" }
            }),
        )]);
        assert_eq!(tasks[0].status, BackgroundTaskStatus::Completed);
        assert_eq!(tasks[0].detail.as_deref(), Some("ok"));
        assert_eq!(tasks[0].exit_code, Some(0));

        let top_wins = fold_raw_events(&[record(
            1,
            "job/settled",
            json!({
                "jobId": "job-2",
                "kind": "bash",
                "label": "npm test",
                "startedAt": 5,
                "finishedAt": 9,
                "status": "failed",
                "detail": "top",
                "exitCode": 2,
                "outcome": { "status": "completed", "detail": "nested", "exitCode": 0 }
            }),
        )]);
        assert_eq!(top_wins[0].status, BackgroundTaskStatus::Failed);
        assert_eq!(top_wins[0].detail.as_deref(), Some("top"));
        assert_eq!(top_wins[0].exit_code, Some(2));
    }

    #[test]
    fn an_unknown_status_settles_as_failed_and_a_nameless_event_is_ignored() {
        let tasks = fold_raw_events(&[
            record(
                1,
                "job/settled",
                json!({
                    "jobId": "job-1",
                    "kind": "bash",
                    "label": "mystery",
                    "startedAt": 1,
                    "finishedAt": 2,
                    "status": "exploded"
                }),
            ),
            record(2, "job/registered", json!({"label": "no id"})),
            record(3, "user/message", json!({"jobId": "not-a-job"})),
            json!({"not": "an event"}),
        ]);
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].status, BackgroundTaskStatus::Failed);
        assert_eq!(tasks[0].id, "job-1");
    }

    #[test]
    fn the_live_cache_can_settle_a_job_the_page_still_shows_as_running() {
        let page = fold_raw_events(&[record(
            1,
            "job/registered",
            json!({"jobId": "job-1", "kind": "bash", "label": "echo hi", "startedAt": 10}),
        )]);
        let cache = fold_raw_events(&[
            record(
                1,
                "job/registered",
                json!({"jobId": "job-1", "kind": "bash", "label": "echo hi", "startedAt": 10}),
            ),
            record(
                2,
                "job/settled",
                json!({
                    "jobId": "job-1", "kind": "bash", "label": "echo hi",
                    "startedAt": 10, "finishedAt": 20, "status": "completed", "exitCode": 0
                }),
            ),
            record(
                3,
                "job/registered",
                json!({"jobId": "job-live", "kind": "bash", "label": "tail", "startedAt": 30}),
            ),
        ]);
        let merged = merge(page, cache);
        assert_eq!(ids(&merged), ["job-live", "job-1"]);
        assert_eq!(merged[1].status, BackgroundTaskStatus::Completed);
        assert_eq!(merged[1].label, "echo hi");
        assert_eq!(merged[1].exit_code, Some(0));
    }

    #[test]
    fn a_late_registration_does_not_restart_a_settled_job() {
        let mut jobs = HashMap::new();
        upsert(
            &mut jobs,
            task_from_payload(&record(
                2,
                "job/settled",
                json!({
                    "jobId": "job-1", "kind": "bash", "label": "echo hi",
                    "startedAt": 10, "finishedAt": 20, "status": "completed"
                }),
            ))
            .unwrap(),
        );
        upsert(
            &mut jobs,
            task_from_payload(&record(
                1,
                "job/registered",
                json!({"jobId": "job-1", "kind": "bash", "label": "echo hi", "startedAt": 10}),
            ))
            .unwrap(),
        );
        let task = jobs.get("job-1").unwrap();
        assert_eq!(task.status, BackgroundTaskStatus::Completed);
        assert_eq!(task.finished_at, Some(20));
    }
}
