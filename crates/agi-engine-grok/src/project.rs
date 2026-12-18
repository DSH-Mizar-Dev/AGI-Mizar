//! Project `updates.jsonl` into the host's records.
//!
//! Sequence numbers are the count of records emitted from the start of the
//! file. The log is append-only, so a later line never renumbers an earlier
//! record.

use agi_protocol::domain::{Record, RecordKind, ToolInfo};
use serde_json::Value;

/// One thought line kept beside the transcript. Reasoning is not a record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Thought {
    pub seq: i64,
    pub time: i64,
    pub turn: u32,
    pub text: String,
}

/// What one session log projects to.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Projected {
    pub records: Vec<Record>,
    pub thoughts: Vec<Thought>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub llm_ms: i64,
}

/// Project a whole updates log.
pub fn project(text: &str) -> Projected {
    let mut out = Projected::default();
    let mut turn: u32 = 0;
    let mut in_turn = false;
    let mut user = String::new();
    let mut assistant = String::new();
    let mut thought = String::new();
    let mut thought_time = 0_i64;
    let mut open_tools: Vec<String> = Vec::new();
    let mut resulted: Vec<String> = Vec::new();

    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(envelope) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let time = time_of(&envelope);
        let Some(update) = envelope
            .get("params")
            .and_then(|params| params.get("update"))
            .cloned()
            .or_else(|| envelope.get("update").cloned())
        else {
            continue;
        };
        let kind = update
            .get("sessionUpdate")
            .and_then(Value::as_str)
            .unwrap_or("");
        match kind {
            "user_message_chunk" => {
                if !in_turn {
                    flush_assistant(&mut out, &mut assistant, turn, time);
                    flush_thought(&mut out, &mut thought, turn, thought_time);
                    turn = turn.saturating_add(1);
                    in_turn = true;
                    push(
                        &mut out,
                        Record::message(0, time, Some(turn), RecordKind::TurnStart, String::new()),
                    );
                }
                push_text(&mut user, text_of(&update));
            }
            "agent_message_chunk" => {
                flush_user(&mut out, &mut user, turn, time, in_turn);
                push_text(&mut assistant, text_of(&update));
            }
            "agent_thought_chunk" => {
                if thought.is_empty() {
                    thought_time = time;
                }
                push_text(&mut thought, text_of(&update));
            }
            "tool_call" => {
                flush_user(&mut out, &mut user, turn, time, in_turn);
                flush_assistant(&mut out, &mut assistant, turn, time);
                flush_thought(&mut out, &mut thought, turn, thought_time);
                let id = tool_id(&update);
                open_tools.push(id.clone());
                push(
                    &mut out,
                    Record {
                        seq: 0,
                        time,
                        turn: turn_of(in_turn, turn),
                        step: None,
                        kind: RecordKind::ToolCall,
                        text: update
                            .get("title")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        tool: Some(ToolInfo {
                            call_id: id,
                            name: tool_name(&update),
                            arguments: json_text(update.get("rawInput")),
                            output: None,
                        }),
                    },
                );
            }
            "tool_call_update" => {
                let id = tool_id(&update);
                let output = output_of(&update);
                if output.is_none() || resulted.iter().any(|seen| seen == &id) {
                    continue;
                }
                resulted.push(id.clone());
                open_tools.retain(|open| open != &id);
                push(
                    &mut out,
                    Record {
                        seq: 0,
                        time,
                        turn: turn_of(in_turn, turn),
                        step: None,
                        kind: RecordKind::ToolResult,
                        text: None,
                        tool: Some(ToolInfo {
                            call_id: id,
                            name: tool_name(&update),
                            arguments: None,
                            output,
                        }),
                    },
                );
            }
            "turn_completed" => {
                flush_user(&mut out, &mut user, turn, time, in_turn);
                flush_assistant(&mut out, &mut assistant, turn, time);
                flush_thought(&mut out, &mut thought, turn, thought_time);
                for id in open_tools.drain(..) {
                    if resulted.iter().any(|seen| seen == &id) {
                        continue;
                    }
                    push(
                        &mut out,
                        Record {
                            seq: 0,
                            time,
                            turn: turn_of(in_turn, turn),
                            step: None,
                            kind: RecordKind::ToolResult,
                            text: None,
                            tool: Some(ToolInfo {
                                call_id: id,
                                name: "tool".to_string(),
                                arguments: None,
                                output: Some(String::new()),
                            }),
                        },
                    );
                }
                if in_turn {
                    let reason = update
                        .get("stop_reason")
                        .and_then(Value::as_str)
                        .unwrap_or("end");
                    push(
                        &mut out,
                        Record::message(
                            0,
                            time,
                            Some(turn),
                            RecordKind::TurnEnd,
                            reason.to_string(),
                        ),
                    );
                    in_turn = false;
                }
                if let Some(usage) = update.get("usage") {
                    out.input_tokens +=
                        number(usage, &["input_tokens", "inputTokens", "prompt_tokens"]);
                    out.output_tokens += number(
                        usage,
                        &["output_tokens", "outputTokens", "completion_tokens"],
                    );
                }
                out.llm_ms += update
                    .get("elapsed_ms")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
            }
            "session_recap" | "auto_compact_completed" => {
                flush_user(&mut out, &mut user, turn, time, in_turn);
                flush_assistant(&mut out, &mut assistant, turn, time);
                let text = update
                    .get("summary")
                    .or_else(|| update.get("summary_preview"))
                    .and_then(Value::as_str)
                    .unwrap_or(kind);
                push(
                    &mut out,
                    Record::message(
                        0,
                        time,
                        turn_of(in_turn, turn),
                        RecordKind::Notice,
                        text.to_string(),
                    ),
                );
            }
            _ => {}
        }
    }
    let end = now_ms();
    flush_user(&mut out, &mut user, turn, end, in_turn);
    flush_assistant(&mut out, &mut assistant, turn, end);
    flush_thought(&mut out, &mut thought, turn, thought_time);
    for (index, record) in out.records.iter_mut().enumerate() {
        record.seq = (index as i64) + 1;
    }
    out
}

fn push(out: &mut Projected, record: Record) {
    out.records.push(record);
}

fn flush_user(out: &mut Projected, buffer: &mut String, turn: u32, time: i64, in_turn: bool) {
    if buffer.is_empty() {
        return;
    }
    let text = std::mem::take(buffer);
    push(
        out,
        Record::message(
            0,
            time,
            turn_of(in_turn, turn),
            RecordKind::UserMessage,
            text,
        ),
    );
}

fn flush_assistant(out: &mut Projected, buffer: &mut String, turn: u32, time: i64) {
    if buffer.is_empty() {
        return;
    }
    let text = std::mem::take(buffer);
    let turn = if turn == 0 { None } else { Some(turn) };
    push(
        out,
        Record::message(0, time, turn, RecordKind::AssistantMessage, text),
    );
}

fn flush_thought(out: &mut Projected, buffer: &mut String, turn: u32, time: i64) {
    if buffer.is_empty() {
        return;
    }
    let text = std::mem::take(buffer);
    let seq = (out.records.len() as i64) + 1;
    out.thoughts.push(Thought {
        seq,
        time,
        turn,
        text,
    });
}

fn push_text(buffer: &mut String, text: String) {
    if text.is_empty() {
        return;
    }
    buffer.push_str(&text);
}

fn text_of(update: &Value) -> String {
    update
        .get("content")
        .and_then(|content| content.get("text"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn output_of(update: &Value) -> Option<String> {
    if let Some(text) = update
        .get("content")
        .and_then(|content| content.get("text"))
        .and_then(Value::as_str)
    {
        if !text.is_empty() {
            return Some(text.to_string());
        }
    }
    json_text(update.get("rawOutput").or_else(|| update.get("output")))
}

fn tool_id(update: &Value) -> String {
    update
        .get("toolCallId")
        .and_then(Value::as_str)
        .unwrap_or("tool")
        .to_string()
}

fn tool_name(update: &Value) -> String {
    update
        .get("title")
        .or_else(|| update.get("kind"))
        .and_then(Value::as_str)
        .unwrap_or("tool")
        .to_string()
}

fn json_text(value: Option<&Value>) -> Option<String> {
    let value = value?;
    if value.is_null() {
        return None;
    }
    if let Some(text) = value.as_str() {
        return Some(text.to_string());
    }
    serde_json::to_string(value).ok()
}

fn time_of(envelope: &Value) -> i64 {
    if let Some(us) = envelope.get("timestamp_us").and_then(Value::as_i64) {
        return us / 1000;
    }
    if let Some(seconds) = envelope.get("timestamp").and_then(Value::as_i64) {
        return seconds.saturating_mul(1000);
    }
    now_ms()
}

fn turn_of(in_turn: bool, turn: u32) -> Option<u32> {
    if in_turn && turn > 0 {
        Some(turn)
    } else {
        None
    }
}

fn number(value: &Value, names: &[&str]) -> u64 {
    for name in names {
        if let Some(number) = value.get(*name).and_then(Value::as_u64) {
            return number;
        }
    }
    0
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_turn_projects_in_order_and_stays_stable_when_appended() {
        let first = r#"{"timestamp_us":1000000,"params":{"update":{"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"hi"}}}}
{"timestamp_us":2000000,"params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"yo"}}}}
{"timestamp_us":3000000,"params":{"update":{"sessionUpdate":"tool_call","toolCallId":"c1","title":"bash","rawInput":{"command":"true"}}}}
{"timestamp_us":4000000,"params":{"update":{"sessionUpdate":"tool_call_update","toolCallId":"c1","title":"bash","content":{"type":"text","text":"ok"}}}}
{"timestamp_us":5000000,"params":{"update":{"sessionUpdate":"turn_completed","stop_reason":"end_turn","elapsed_ms":12,"usage":{"input_tokens":3,"output_tokens":4}}}}
"#;
        let projected = project(first);
        let kinds: Vec<_> = projected.records.iter().map(|record| record.kind).collect();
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
        assert_eq!(projected.records[0].seq, 1);
        assert_eq!(projected.records[1].text.as_deref(), Some("hi"));
        assert_eq!(projected.input_tokens, 3);
        assert_eq!(projected.output_tokens, 4);
        let again = project(&format!("{first}{{\"timestamp_us\":6000000,\"params\":{{\"update\":{{\"sessionUpdate\":\"session_recap\",\"summary\":\"later\"}}}}}}\n"));
        assert_eq!(again.records[0].seq, projected.records[0].seq);
        assert_eq!(again.records.last().unwrap().kind, RecordKind::Notice);
    }

    #[test]
    fn an_open_reply_keeps_one_sequence_as_it_grows() {
        let partial = r#"{"timestamp_us":1000000,"params":{"update":{"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"hi"}}}}
{"timestamp_us":2000000,"params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"yo"}}}}
"#;
        let early = project(partial);
        let assistant = early
            .records
            .iter()
            .find(|record| record.kind == RecordKind::AssistantMessage)
            .expect("partial reply");
        let grown = project(&format!(
            "{partial}{{\"timestamp_us\":2500000,\"params\":{{\"update\":{{\"sessionUpdate\":\"agent_message_chunk\",\"content\":{{\"type\":\"text\",\"text\":\"!\"}}}}}}}}\n"
        ));
        let later = grown
            .records
            .iter()
            .find(|record| record.kind == RecordKind::AssistantMessage)
            .expect("grown reply");
        assert_eq!(assistant.seq, later.seq);
        assert_eq!(assistant.text.as_deref(), Some("yo"));
        assert_eq!(later.text.as_deref(), Some("yo!"));
    }
}
