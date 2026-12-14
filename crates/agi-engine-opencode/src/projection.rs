//! Projecting OpenCode messages onto the host's `Record` stream.
//!
//! Two numbering schemes are kept side by side so the live probe can compare
//! them:
//!
//! - [`SeqMode::Ordinal`] uses the message's position in the session's full,
//!   oldest-first list. It is simple, but it needs the whole list and shifts if
//!   a message is inserted before an existing one.
//! - [`SeqMode::Timestamp`] uses `time.created` in milliseconds, a rank for
//!   messages that share the same millisecond, and a part ordinal. It is stable
//!   for appends, needs no history index, and is the candidate the adapter
//!   should start with.
//!
//! In both modes a message owns a thousand-numbered block (`base + part`), so a
//! growing assistant message only adds parts; it never renumbers the records
//! that were already sent to a phone.

use std::collections::BTreeMap;

use agi_protocol::domain::{Record, RecordKind, ToolInfo};
use serde_json::Value;

/// How a record's `seq` is derived.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeqMode {
    Ordinal,
    Timestamp,
}

impl SeqMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ordinal => "ordinal",
            Self::Timestamp => "timestamp",
        }
    }
}

/// One record plus the OpenCode message and part it came from.
#[derive(Debug, Clone, PartialEq)]
pub struct ProjectedRecord {
    pub record: Record,
    pub message_id: String,
    pub part: u32,
}

/// The records of one session, oldest first.
#[derive(Debug, Clone, Default)]
pub struct Projection {
    pub records: Vec<ProjectedRecord>,
    pub turns: u32,
    pub messages: usize,
    pub unknown_types: Vec<String>,
    pub skipped_parts: usize,
}

/// Map every `(message, part)` to its `seq`, for stability checks.
pub fn seq_map(projection: &Projection) -> BTreeMap<(String, u32), i64> {
    projection
        .records
        .iter()
        .map(|record| ((record.message_id.clone(), record.part), record.record.seq))
        .collect()
}

/// Project every message in one session.
pub fn project(messages: &[Value], mode: SeqMode) -> Projection {
    let mut out = Projection::default();
    let mut turn: u32 = 0;
    let mut step: u32 = 0;
    let mut last_created: i64 = 0;
    let mut same_ms_rank: u32 = 0;

    for (index, message) in messages.iter().enumerate() {
        let message_id = id(message).to_string();
        let message_kind = kind(message);
        let raw_created = created(message);
        let time = if raw_created == 0 {
            last_created
        } else {
            last_created = raw_created;
            raw_created
        };
        if index > 0 && raw_created == created(&messages[index - 1]) {
            same_ms_rank += 1;
        } else {
            same_ms_rank = 0;
        }

        let base = match mode {
            SeqMode::Ordinal => ((index + 1) as i64) * 1000,
            SeqMode::Timestamp => time
                .saturating_mul(1_000_000)
                .saturating_add((same_ms_rank as i64) * 1000),
        };
        let seq = |part: u32| base + part as i64;
        let turn_opt = (turn > 0).then_some(turn);

        match message_kind {
            "user" => {
                turn += 1;
                step = 0;
                out.records.push(record(
                    seq(0),
                    time,
                    Some(turn),
                    None,
                    RecordKind::TurnStart,
                    None,
                    None,
                    &message_id,
                    0,
                ));
                let mut text = text_of(message).unwrap_or("").to_string();
                let files = message
                    .get("files")
                    .and_then(Value::as_array)
                    .map(Vec::len)
                    .unwrap_or(0);
                if files > 0 {
                    text.push_str(&format!("\n[{files} attachment(s)]"));
                }
                out.records.push(record(
                    seq(1),
                    time,
                    Some(turn),
                    None,
                    RecordKind::UserMessage,
                    Some(text),
                    None,
                    &message_id,
                    1,
                ));
            }
            "assistant" => {
                step += 1;
                let mut assistant_text = Vec::new();
                let mut tools = Vec::new();
                for part in content(message) {
                    match part_kind(part) {
                        "text" => {
                            if let Some(text) = part.get("text").and_then(Value::as_str) {
                                if !text.is_empty() {
                                    assistant_text.push(text.to_string());
                                }
                            }
                        }
                        "tool" => tools.push(part),
                        "reasoning" => {}
                        _ => out.skipped_parts += 1,
                    }
                }
                let text = assistant_text.join("\n");
                if !text.is_empty() {
                    out.records.push(record(
                        seq(0),
                        time,
                        turn_opt,
                        Some(step),
                        RecordKind::AssistantMessage,
                        Some(text),
                        None,
                        &message_id,
                        0,
                    ));
                }
                for (index, tool) in tools.iter().enumerate() {
                    let call_part = 1 + (index as u32) * 2;
                    let result_part = call_part + 1;
                    let name = tool
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("tool")
                        .to_string();
                    let call_id = tool
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or(&message_id)
                        .to_string();
                    let call = ToolInfo {
                        call_id: call_id.clone(),
                        name: name.clone(),
                        arguments: tool_input(tool),
                        output: None,
                    };
                    out.records.push(record(
                        seq(call_part),
                        time,
                        turn_opt,
                        Some(step),
                        RecordKind::ToolCall,
                        None,
                        Some(call),
                        &message_id,
                        call_part,
                    ));
                    if let Some(output) = tool_output(tool) {
                        let result = ToolInfo {
                            call_id,
                            name,
                            arguments: None,
                            output: Some(output),
                        };
                        out.records.push(record(
                            seq(result_part),
                            time,
                            turn_opt,
                            Some(step),
                            RecordKind::ToolResult,
                            None,
                            Some(result),
                            &message_id,
                            result_part,
                        ));
                    }
                }
            }
            "idle" => {
                let outcome = message
                    .get("outcome")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_string();
                out.records.push(record(
                    seq(0),
                    time,
                    turn_opt,
                    None,
                    RecordKind::TurnEnd,
                    Some(outcome),
                    None,
                    &message_id,
                    0,
                ));
            }
            "shell" => {
                let command = message
                    .get("command")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let call_id = message_id.clone();
                let call = ToolInfo {
                    call_id: call_id.clone(),
                    name: "shell".to_string(),
                    arguments: Some(command),
                    output: None,
                };
                out.records.push(record(
                    seq(0),
                    time,
                    turn_opt,
                    None,
                    RecordKind::ToolCall,
                    None,
                    Some(call),
                    &message_id,
                    0,
                ));
                if let Some(output) = shell_output(message) {
                    let result = ToolInfo {
                        call_id,
                        name: "shell".to_string(),
                        arguments: None,
                        output: Some(output),
                    };
                    out.records.push(record(
                        seq(1),
                        time,
                        turn_opt,
                        None,
                        RecordKind::ToolResult,
                        None,
                        Some(result),
                        &message_id,
                        1,
                    ));
                }
            }
            "compaction" => {
                let status = message
                    .get("status")
                    .and_then(Value::as_str)
                    .or_else(|| message.pointer("/state/status").and_then(Value::as_str))
                    .unwrap_or("compaction");
                out.records.push(record(
                    seq(0),
                    time,
                    turn_opt,
                    None,
                    RecordKind::Notice,
                    Some(format!("compaction: {status}")),
                    None,
                    &message_id,
                    0,
                ));
            }
            "" => {}
            other => {
                if !matches!(
                    other,
                    "system"
                        | "skill"
                        | "synthetic"
                        | "agent-switched"
                        | "model-switched"
                        | "location-switched"
                ) {
                    out.unknown_types.push(other.to_string());
                }
                out.records.push(record(
                    seq(0),
                    time,
                    turn_opt,
                    None,
                    RecordKind::Notice,
                    Some(summarize(other, message)),
                    None,
                    &message_id,
                    0,
                ));
            }
        }
        out.messages += 1;
    }
    out.turns = turn;
    out
}

#[allow(clippy::too_many_arguments)]
fn record(
    seq: i64,
    time: i64,
    turn: Option<u32>,
    step: Option<u32>,
    kind: RecordKind,
    text: Option<String>,
    tool: Option<ToolInfo>,
    message_id: &str,
    part: u32,
) -> ProjectedRecord {
    ProjectedRecord {
        record: Record {
            seq,
            time,
            turn,
            step,
            kind,
            text,
            tool,
        },
        message_id: message_id.to_string(),
        part,
    }
}

fn kind(value: &Value) -> &str {
    value.get("type").and_then(Value::as_str).unwrap_or("")
}

fn id(value: &Value) -> &str {
    value.get("id").and_then(Value::as_str).unwrap_or("")
}

fn text_of(value: &Value) -> Option<&str> {
    value.get("text").and_then(Value::as_str)
}

fn created(value: &Value) -> i64 {
    match value.pointer("/time/created") {
        Some(Value::Number(number)) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|value| value as i64))
            .unwrap_or(0),
        _ => 0,
    }
}

fn content(value: &Value) -> &[Value] {
    value
        .get("content")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn part_kind(value: &Value) -> &str {
    value.get("type").and_then(Value::as_str).unwrap_or("")
}

fn tool_state(tool: &Value) -> &Value {
    tool.get("state").unwrap_or(&Value::Null)
}

fn tool_input(tool: &Value) -> Option<String> {
    tool_state(tool)
        .get("input")
        .filter(|value| !value.is_null())
        .map(Value::to_string)
}

fn tool_output(tool: &Value) -> Option<String> {
    let state = tool_state(tool);
    let status = state.get("status").and_then(Value::as_str).unwrap_or("");
    if status == "error" {
        if let Some(error) = state.get("error") {
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("tool failed");
            return Some(truncate(message, 4000));
        }
    }
    let mut texts = Vec::new();
    if let Some(content) = state.get("content").and_then(Value::as_array) {
        for part in content {
            match part.get("type").and_then(Value::as_str) {
                Some("text") => {
                    if let Some(text) = part.get("text").and_then(Value::as_str) {
                        texts.push(text.to_string());
                    }
                }
                Some("file") => {
                    let name = part.get("name").and_then(Value::as_str).unwrap_or("file");
                    texts.push(format!("[file] {name}"));
                }
                _ => {}
            }
        }
    }
    if texts.is_empty() {
        None
    } else {
        Some(truncate(&texts.join("\n"), 4000))
    }
}

fn shell_output(message: &Value) -> Option<String> {
    message
        .pointer("/output/output")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(|text| truncate(text, 4000))
}

fn summarize(kind: &str, message: &Value) -> String {
    match kind {
        "system" => format!("system: {}", truncate(text_of(message).unwrap_or(""), 200)),
        "skill" => format!(
            "skill: {}",
            message
                .get("id")
                .or_else(|| message.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("")
        ),
        "synthetic" => "synthetic message".to_string(),
        "agent-switched" => format!(
            "agent: {}",
            message.get("agent").and_then(Value::as_str).unwrap_or("")
        ),
        "model-switched" => format!(
            "model: {}",
            message
                .get("model")
                .map(Value::to_string)
                .unwrap_or_default()
        ),
        "location-switched" => format!(
            "location: {}",
            message
                .get("location")
                .map(Value::to_string)
                .unwrap_or_default()
        ),
        other => other.to_string(),
    }
}

fn truncate(text: &str, limit: usize) -> String {
    let mut out: String = text.chars().take(limit).collect();
    if text.chars().count() > limit {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn user(id: &str, created: i64, text: &str) -> Value {
        json!({
            "id": id,
            "type": "user",
            "time": { "created": created },
            "text": text,
        })
    }

    fn assistant(id: &str, created: i64, text: &str, tool: Option<Value>) -> Value {
        let mut content = vec![json!({ "type": "text", "text": text })];
        if let Some(tool) = tool {
            content.push(tool);
        }
        json!({
            "id": id,
            "type": "assistant",
            "time": { "created": created },
            "content": content,
        })
    }

    fn idle(id: &str, created: i64) -> Value {
        json!({
            "id": id,
            "type": "idle",
            "time": { "created": created },
            "outcome": "succeeded",
        })
    }

    fn tool(id: &str, name: &str, status: &str) -> Value {
        json!({
            "type": "tool",
            "id": id,
            "name": name,
            "state": {
                "status": status,
                "input": { "command": "printf probe" },
                "content": [ { "type": "text", "text": "probe" } ],
            },
        })
    }

    #[test]
    fn ordinal_numbers_user_assistant_tools_and_idle() {
        let messages = vec![
            user("msg_u1", 1000, "hello"),
            assistant(
                "msg_a1",
                1010,
                "done",
                Some(tool("call_1", "shell", "completed")),
            ),
            idle("msg_i1", 1020),
        ];
        let projection = project(&messages, SeqMode::Ordinal);
        assert_eq!(projection.turns, 1);
        assert_eq!(projection.messages, 3);
        assert_eq!(projection.records.len(), 6);
        let kinds: Vec<RecordKind> = projection
            .records
            .iter()
            .map(|record| record.record.kind)
            .collect();
        assert_eq!(
            kinds,
            vec![
                RecordKind::TurnStart,
                RecordKind::UserMessage,
                RecordKind::AssistantMessage,
                RecordKind::ToolCall,
                RecordKind::ToolResult,
                RecordKind::TurnEnd,
            ]
        );
        let seqs: Vec<i64> = projection
            .records
            .iter()
            .map(|record| record.record.seq)
            .collect();
        assert_eq!(seqs, vec![1000, 1001, 2000, 2001, 2002, 3000]);
        assert_eq!(projection.records[2].record.turn, Some(1));
        assert_eq!(projection.records[2].record.step, Some(1));
    }

    #[test]
    fn a_second_user_message_advances_the_turn() {
        let messages = vec![
            user("msg_u1", 1000, "one"),
            assistant("msg_a1", 1010, "first", None),
            idle("msg_i1", 1020),
            user("msg_u2", 2000, "two"),
            assistant("msg_a2", 2010, "second", None),
            idle("msg_i2", 2020),
        ];
        let projection = project(&messages, SeqMode::Ordinal);
        assert_eq!(projection.turns, 2);
        assert_eq!(projection.records[0].record.turn, Some(1));
        assert_eq!(projection.records[2].record.turn, Some(1));
        assert_eq!(projection.records[4].record.turn, Some(2));
        assert_eq!(projection.records[6].record.turn, Some(2));
        assert_eq!(projection.records[7].record.turn, Some(2));
    }

    #[test]
    fn timestamp_mode_keeps_same_millisecond_messages_apart() {
        let messages = vec![user("msg_u1", 1000, "one"), user("msg_u2", 1000, "two")];
        let projection = project(&messages, SeqMode::Timestamp);
        let first = projection.records[0].record.seq;
        let second = projection.records[2].record.seq;
        assert_ne!(first, second);
        assert!(second > first);
    }

    #[test]
    fn seqs_do_not_move_when_a_turn_grows() {
        let before = vec![
            user("msg_u1", 1000, "hello"),
            assistant("msg_a1", 1010, "partial", None),
        ];
        let after = vec![
            user("msg_u1", 1000, "hello"),
            assistant(
                "msg_a1",
                1010,
                "partial",
                Some(tool("call_1", "shell", "completed")),
            ),
            idle("msg_i1", 1020),
        ];
        for mode in [SeqMode::Ordinal, SeqMode::Timestamp] {
            let before = project(&before, mode);
            let after = project(&after, mode);
            let before_map = seq_map(&before);
            let after_map = seq_map(&after);
            for (key, seq) in &before_map {
                assert_eq!(after_map.get(key), Some(seq), "mode {mode:?} key {key:?}");
            }
            assert!(after.records.len() > before.records.len());
        }
    }

    #[test]
    fn shell_messages_become_a_call_and_a_result() {
        let messages = vec![json!({
            "id": "msg_s1",
            "type": "shell",
            "time": { "created": 1000 },
            "command": "printf probe",
            "status": "exited",
            "output": { "output": "probe", "cursor": 5, "size": 5, "truncated": false },
        })];
        let projection = project(&messages, SeqMode::Ordinal);
        assert_eq!(projection.records.len(), 2);
        assert_eq!(projection.records[0].record.kind, RecordKind::ToolCall);
        assert_eq!(
            projection.records[0].record.tool.as_ref().unwrap().name,
            "shell"
        );
        assert_eq!(
            projection.records[1]
                .record
                .tool
                .as_ref()
                .unwrap()
                .output
                .as_deref(),
            Some("probe")
        );
    }

    #[test]
    fn a_failed_tool_still_produces_a_result() {
        let failed = json!({
            "type": "tool",
            "id": "call_1",
            "name": "shell",
            "state": {
                "status": "error",
                "error": { "message": "permission denied" },
            },
        });
        let messages = vec![assistant("msg_a1", 1000, "", Some(failed))];
        let projection = project(&messages, SeqMode::Ordinal);
        assert_eq!(projection.records.len(), 2);
        assert_eq!(projection.records[1].record.kind, RecordKind::ToolResult);
        assert!(projection.records[1]
            .record
            .tool
            .as_ref()
            .unwrap()
            .output
            .as_deref()
            .unwrap()
            .contains("permission denied"));
    }
}
