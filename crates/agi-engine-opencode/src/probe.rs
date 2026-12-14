//! The live probe: create a scratch session, force one permission, answer it,
//! and check that the message projection keeps its numbering while a turn grows.
//!
//! Safety boundaries:
//!
//! - only the scratch session created here is read or written;
//! - the prompt runs `printf opencode-probe-ok` in a temporary directory;
//! - only a `shell: ask` rule is added, so the rest of the session keeps the
//!   OpenCode default the operator chose;
//! - the third OpenCode reply, `always`, is never used.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use agi_protocol::domain::RecordKind;
use anyhow::{Context, Result};
use serde::Serialize;
use serde_json::{json, Value};
use tokio::sync::mpsc;

use crate::permission::{self, Decision, ProbeApproval};
use crate::projection::{self, Projection, SeqMode};
use crate::service::Service;

/// The probe's knobs.
#[derive(Debug, Clone)]
pub struct ProbeConfig {
    /// Explicit server URL; `None` reads the shared service registration.
    pub url: Option<String>,
    /// Explicit password; must be paired with `url`.
    pub password: Option<String>,
    pub decision: Decision,
    pub seq_mode: SeqMode,
    /// Leave the scratch session and directory in place for inspection.
    pub keep: bool,
    pub permission_timeout: Duration,
    pub turn_timeout: Duration,
}

impl Default for ProbeConfig {
    fn default() -> Self {
        Self {
            url: None,
            password: None,
            decision: Decision::Once,
            seq_mode: SeqMode::Timestamp,
            keep: false,
            permission_timeout: Duration::from_secs(60),
            turn_timeout: Duration::from_secs(180),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Check {
    pub name: String,
    pub pass: bool,
    pub detail: String,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct PermissionReport {
    pub asked: u32,
    pub mapped: u32,
    pub replied: u32,
    pub decision: String,
    pub pending_seen: bool,
    pub requests: Vec<ProbeApproval>,
    pub replied_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProbeReport {
    pub service_url: String,
    pub version: String,
    pub session_id: String,
    pub directory: String,
    pub kept: bool,
    pub seq_mode: String,
    pub turns: u32,
    pub records: usize,
    pub messages: usize,
    pub seq_stable: bool,
    pub checks: Vec<Check>,
    pub permission: PermissionReport,
    pub record_preview: Vec<String>,
    pub notes: Vec<String>,
}

impl ProbeReport {
    pub fn passed(&self) -> bool {
        self.checks.iter().all(|check| check.pass)
    }
}

#[derive(Debug, Clone)]
struct TurnOutcome {
    ended: bool,
    detail: String,
    events: Vec<String>,
}

/// Abort the SSE task on every return path, including `?`.
struct AbortTask(tokio::task::JoinHandle<()>);

impl Drop for AbortTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Run one probe. Cleanup happens even when the checks fail.
pub async fn run(config: ProbeConfig) -> Result<ProbeReport> {
    let service = Service::discover(config.url.clone(), config.password.clone())
        .context("discovering the OpenCode service")?;
    let info = tokio::time::timeout(Duration::from_secs(10), service.info())
        .await
        .context("timed out asking /api/info")?
        .context("reading /api/info")?;
    let version = info
        .get("version")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string();

    let dir = tempfile::Builder::new()
        .prefix("agi-opencode-probe-")
        .tempdir()
        .context("creating the scratch directory")?;
    let directory = dir.path().to_string_lossy().to_string();
    let requested_id = format!("ses_probe_{}", uuid::Uuid::new_v4().simple());
    let permissions = json!([
        { "action": "shell", "resource": "*", "effect": "ask" }
    ]);

    let session = service
        .create_session(
            &requested_id,
            "AGI Mizar OpenCode probe",
            Some(&directory),
            permissions,
        )
        .await
        .with_context(|| format!("creating the scratch session {requested_id}"))?;
    let session_id = session
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or(&requested_id)
        .to_string();

    let result = run_with_session(
        &service,
        &config,
        &directory,
        &session_id,
        &requested_id,
        &version,
        &session,
    )
    .await;

    if !config.keep {
        if let Err(error) = service.delete_session(&session_id).await {
            tracing::warn!(%error, "could not delete the scratch session");
        }
    }

    let mut report = result?;
    report.kept = config.keep;
    if config.keep {
        tracing::info!(session = %session_id, directory = %directory, "leaving the scratch session in place");
        std::mem::forget(dir);
    }
    Ok(report)
}

#[allow(clippy::too_many_arguments)]
async fn run_with_session(
    service: &Service,
    config: &ProbeConfig,
    directory: &str,
    session_id: &str,
    requested_id: &str,
    version: &str,
    session: &Value,
) -> Result<ProbeReport> {
    let mut checks = Vec::new();
    let mut notes = Vec::new();
    let mut permission = PermissionReport {
        decision: config.decision.label().to_string(),
        ..PermissionReport::default()
    };

    let title = session.get("title").and_then(Value::as_str).unwrap_or("");
    let cwd = session
        .pointer("/location/directory")
        .and_then(Value::as_str)
        .unwrap_or("");
    check(
        &mut checks,
        "session.mapped",
        !title.is_empty() && cwd == directory,
        format!("title={title:?} cwd={cwd:?}"),
    );
    if session_id != requested_id {
        notes.push(format!(
            "OpenCode minted {session_id} instead of the requested {requested_id}; \
             create_with_session_id needs a fallback"
        ));
    }

    let (events_task, mut events) = service.spawn_events();
    let _events_task = AbortTask(events_task);

    // ---- turn one: force a shell permission -------------------------------
    let prompt_id = format!("msg_probe_{}", uuid::Uuid::new_v4().simple());
    let prompt_text = "Use the shell tool to run exactly `printf opencode-probe-ok` \
                       and report its exact output. Do not modify any files.";
    let accepted = service
        .prompt(session_id, &prompt_id, prompt_text, "steer")
        .await
        .context("sending the first prompt")?;
    let accepted_id = accepted
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or(&prompt_id)
        .to_string();
    check(
        &mut checks,
        "prompt.accepted",
        accepted_id == prompt_id,
        format!("accepted id {accepted_id}"),
    );

    let appeared = wait_for_message(service, session_id, &accepted_id, Duration::from_secs(15))
        .await
        .context("waiting for the first user message")?;
    check(
        &mut checks,
        "message.user_visible",
        appeared,
        "the accepted user message is in the ordered list",
    );

    let messages_a = service
        .messages(session_id)
        .await
        .context("reading the first message snapshot")?;
    let projection_a = projection::project(&messages_a, config.seq_mode);
    check(
        &mut checks,
        "projection.turn1",
        projection_a.turns >= 1 && has_kind(&projection_a, RecordKind::UserMessage),
        format!(
            "{} records, {} turns, {} messages",
            projection_a.records.len(),
            projection_a.turns,
            projection_a.messages
        ),
    );

    let first = watch_turn(
        service,
        &mut events,
        session_id,
        directory,
        config,
        &mut permission,
        &mut checks,
        &mut notes,
    )
    .await
    .context("watching the first turn")?;
    check(&mut checks, "turn1.ended", first.ended, first.detail);

    // The execution event can arrive just before the idle message is committed.
    // Wait for it so the turn-end projection is not racing the write.
    let _ = wait_for_any_message(service, session_id, Duration::from_secs(5), |message| {
        message.get("type").and_then(Value::as_str) == Some("idle")
    })
    .await?;

    let messages_b = service
        .messages(session_id)
        .await
        .context("reading the turn-end snapshot")?;
    let projection_b = projection::project(&messages_b, config.seq_mode);
    check(
        &mut checks,
        "projection.turn_end",
        has_kind(&projection_b, RecordKind::TurnEnd),
        "the idle message became a turn end",
    );
    if config.decision == Decision::Once {
        check(
            &mut checks,
            "projection.assistant",
            has_kind(&projection_b, RecordKind::AssistantMessage),
            "the assistant text became a record",
        );
    } else {
        notes.push("assistant text is not required after a rejected turn".to_string());
    }

    // ---- turn two: grow the transcript ------------------------------------
    let prompt2_id = format!("msg_probe_{}", uuid::Uuid::new_v4().simple());
    let prompt2_text = "Reply with the single word OK. Do not use any tools.";
    let accepted2 = service
        .prompt(session_id, &prompt2_id, prompt2_text, "steer")
        .await
        .context("sending the second prompt")?;
    let accepted2_id = accepted2
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or(&prompt2_id)
        .to_string();
    let appeared2 = wait_for_message(service, session_id, &accepted2_id, Duration::from_secs(15))
        .await
        .context("waiting for the second user message")?;
    check(
        &mut checks,
        "message.second_visible",
        appeared2,
        "the second user message is in the ordered list",
    );

    let second = watch_turn(
        service,
        &mut events,
        session_id,
        directory,
        config,
        &mut permission,
        &mut checks,
        &mut notes,
    )
    .await
    .context("watching the second turn")?;
    check(&mut checks, "turn2.ended", second.ended, second.detail);

    let messages_c = service
        .messages(session_id)
        .await
        .context("reading the final snapshot")?;
    let projection_c = projection::project(&messages_c, config.seq_mode);
    check(
        &mut checks,
        "projection.turns",
        projection_c.turns >= 2,
        format!("{} turns", projection_c.turns),
    );

    let before = projection::seq_map(&projection_a);
    let after = projection::seq_map(&projection_c);
    let mut moved = Vec::new();
    for (key, seq) in &before {
        match after.get(key) {
            Some(now) if now == seq => {}
            Some(now) => moved.push(format!("{key:?}: {seq} -> {now}")),
            None => moved.push(format!("{key:?}: {seq} disappeared")),
        }
    }
    let stable = moved.is_empty();
    check(
        &mut checks,
        "seq.stable",
        stable,
        if stable {
            format!("{} records kept their seq", before.len())
        } else {
            moved.join("; ")
        },
    );

    // ---- idempotent prompt id --------------------------------------------
    let repeated = service
        .prompt(session_id, &accepted2_id, prompt2_text, "steer")
        .await
        .context("repeating the second prompt id")?;
    let repeated_id = repeated.get("id").and_then(Value::as_str).unwrap_or("");
    check(
        &mut checks,
        "prompt.idempotent",
        repeated_id == accepted2_id,
        format!("repeated id {repeated_id}"),
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    let messages_d = service
        .messages(session_id)
        .await
        .context("reading the idempotency snapshot")?;
    let user_rows = messages_d
        .iter()
        .filter(|message| {
            message.get("type").and_then(Value::as_str) == Some("user")
                && message.get("id").and_then(Value::as_str) == Some(accepted2_id.as_str())
        })
        .count();
    check(
        &mut checks,
        "prompt.no_duplicate",
        user_rows == 1,
        format!("{user_rows} user rows with the repeated id"),
    );

    let permission_ok = permission.asked > 0
        && permission.mapped > 0
        && permission.replied > 0
        && permission.replied_ids.len() == permission.replied as usize;
    check(
        &mut checks,
        "permission.mapped",
        permission_ok,
        format!(
            "asked={} mapped={} replied={}",
            permission.asked, permission.mapped, permission.replied
        ),
    );
    if permission.asked == 0 {
        notes.push(
            "the agent did not ask for a shell permission; the probe cannot validate the mapping"
                .to_string(),
        );
    }

    let mut record_preview = Vec::new();
    for record in projection_c.records.iter().take(16) {
        let text = record
            .record
            .text
            .as_deref()
            .map(|text| text.chars().take(80).collect::<String>())
            .unwrap_or_default();
        record_preview.push(format!(
            "#{} turn={:?} step={:?} {:?} {}",
            record.record.seq, record.record.turn, record.record.step, record.record.kind, text
        ));
    }
    if !projection_c.unknown_types.is_empty() {
        notes.push(format!(
            "unknown message types: {}",
            projection_c.unknown_types.join(", ")
        ));
    }
    if projection_c.skipped_parts > 0 {
        notes.push(format!(
            "{} assistant content parts were not projected",
            projection_c.skipped_parts
        ));
    }
    if !first.events.is_empty() {
        notes.push(format!("turn one events: {}", first.events.join(", ")));
    }
    if !second.events.is_empty() {
        notes.push(format!("turn two events: {}", second.events.join(", ")));
    }

    Ok(ProbeReport {
        service_url: service.base_url().to_string(),
        version: version.to_string(),
        session_id: session_id.to_string(),
        directory: directory.to_string(),
        kept: false,
        seq_mode: config.seq_mode.as_str().to_string(),
        turns: projection_c.turns,
        records: projection_c.records.len(),
        messages: projection_c.messages,
        seq_stable: stable,
        checks,
        permission,
        record_preview,
        notes,
    })
}

#[allow(clippy::too_many_arguments)]
async fn watch_turn(
    service: &Service,
    events: &mut mpsc::Receiver<Value>,
    session_id: &str,
    directory: &str,
    config: &ProbeConfig,
    permission: &mut PermissionReport,
    checks: &mut Vec<Check>,
    notes: &mut Vec<String>,
) -> Result<TurnOutcome> {
    let deadline = Instant::now() + config.turn_timeout;
    let mut answered: HashSet<String> = HashSet::new();
    let mut pending_checked = false;
    let mut relevant = Vec::new();

    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            let _ = service.interrupt(session_id).await;
            return Ok(TurnOutcome {
                ended: false,
                detail: "timed out waiting for the turn to end".to_string(),
                events: relevant,
            });
        }
        let event = match tokio::time::timeout(remaining, events.recv()).await {
            Err(_) => {
                let _ = service.interrupt(session_id).await;
                return Ok(TurnOutcome {
                    ended: false,
                    detail: "timed out waiting for the event stream".to_string(),
                    events: relevant,
                });
            }
            Ok(None) => {
                return Ok(TurnOutcome {
                    ended: false,
                    detail: "the event stream ended".to_string(),
                    events: relevant,
                });
            }
            Ok(Some(event)) => event,
        };

        let event_type = event.get("type").and_then(Value::as_str).unwrap_or("");
        if event_type == "probe.stream_error" {
            let message = event
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown stream error");
            return Ok(TurnOutcome {
                ended: false,
                detail: format!("event stream failed: {message}"),
                events: relevant,
            });
        }
        if event_type == "probe.stream_end" {
            return Ok(TurnOutcome {
                ended: false,
                detail: "the event stream ended".to_string(),
                events: relevant,
            });
        }

        let data = event.get("data").unwrap_or(&Value::Null);
        let raw_session = data
            .get("sessionID")
            .and_then(Value::as_str)
            .or_else(|| data.pointer("/form/sessionID").and_then(Value::as_str));
        let Some(raw_session) = raw_session else {
            continue;
        };

        if event_type == "permission.asked" {
            if raw_session != session_id && !belongs_to(service, raw_session, session_id).await {
                continue;
            }
            let Some(approval) = permission::from_value(&event) else {
                notes.push("a permission.asked event did not carry a request".to_string());
                continue;
            };
            permission.asked += 1;
            permission.mapped += 1;
            permission.requests.push(approval.clone());
            relevant.push(format!("permission.asked {}", approval.request_id));

            if !pending_checked {
                pending_checked = true;
                match service.pending_permissions(directory).await {
                    Ok(pending) => {
                        let seen = pending.iter().any(|item| {
                            item.get("id").and_then(Value::as_str)
                                == Some(approval.request_id.as_str())
                        });
                        permission.pending_seen = seen;
                        if !seen {
                            notes.push(format!(
                                "the pending-permission list did not show {}",
                                approval.request_id
                            ));
                        }
                    }
                    Err(error) => notes.push(format!(
                        "could not read the pending-permission list: {error}"
                    )),
                }
                if let Ok(active) = service.active_sessions().await {
                    let running = active.get(session_id).is_some();
                    notes.push(format!("active during permission: {running}"));
                }
            }

            if answered.insert(approval.request_id.clone()) {
                match service
                    .reply_permission(
                        &approval.session_id,
                        &approval.request_id,
                        config.decision.as_reply(),
                    )
                    .await
                {
                    Ok(()) => {
                        permission.replied += 1;
                        permission.replied_ids.push(approval.request_id.clone());
                        relevant.push(format!(
                            "permission.replied {} -> {}",
                            approval.request_id,
                            config.decision.as_reply()
                        ));
                    }
                    Err(error) => {
                        check(
                            checks,
                            "permission.reply",
                            false,
                            format!("{}: {error}", approval.request_id),
                        );
                        notes.push(format!("reply failed for {}: {error}", approval.request_id));
                    }
                }
            }
            continue;
        }

        if event_type == "form.created" {
            if raw_session != session_id && !belongs_to(service, raw_session, session_id).await {
                continue;
            }
            let _ = service.interrupt(session_id).await;
            return Ok(TurnOutcome {
                ended: false,
                detail: "a form was asked; forms are not covered by this probe".to_string(),
                events: relevant,
            });
        }

        if event_type == "session.execution.started" {
            if raw_session == session_id {
                relevant.push(event_type.to_string());
            }
            continue;
        }

        if matches!(
            event_type,
            "session.execution.succeeded"
                | "session.execution.failed"
                | "session.execution.interrupted"
        ) {
            if raw_session != session_id {
                continue;
            }
            relevant.push(event_type.to_string());
            return Ok(TurnOutcome {
                ended: true,
                detail: event_type.to_string(),
                events: relevant,
            });
        }

        if event_type == "permission.replied" && raw_session == session_id {
            if let Some(request_id) = data.get("requestID").and_then(Value::as_str) {
                relevant.push(format!("server permission.replied {request_id}"));
            }
        }
    }
}

async fn belongs_to(service: &Service, raw_session: &str, scratch: &str) -> bool {
    if raw_session == scratch {
        return true;
    }
    match service.session(raw_session).await {
        Ok(session) => session.get("parentID").and_then(Value::as_str) == Some(scratch),
        Err(_) => false,
    }
}

async fn wait_for_message(
    service: &Service,
    session_id: &str,
    message_id: &str,
    timeout: Duration,
) -> Result<bool> {
    wait_for_any_message(service, session_id, timeout, |message| {
        message.get("id").and_then(Value::as_str) == Some(message_id)
    })
    .await
}

async fn wait_for_any_message<F>(
    service: &Service,
    session_id: &str,
    timeout: Duration,
    predicate: F,
) -> Result<bool>
where
    F: Fn(&Value) -> bool,
{
    let deadline = Instant::now() + timeout;
    loop {
        let messages = service.messages(session_id).await?;
        if messages.iter().any(&predicate) {
            return Ok(true);
        }
        if Instant::now() >= deadline {
            return Ok(false);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn has_kind(projection: &Projection, kind: RecordKind) -> bool {
    projection
        .records
        .iter()
        .any(|record| record.record.kind == kind)
}

fn check(checks: &mut Vec<Check>, name: &str, pass: bool, detail: impl Into<String>) {
    checks.push(Check {
        name: name.to_string(),
        pass,
        detail: detail.into(),
    });
}
