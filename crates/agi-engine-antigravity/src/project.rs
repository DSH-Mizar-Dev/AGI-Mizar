//! Project ACP `session/update` notifications into the host's records.
//!
//! The projection is incremental because live updates arrive token by token and
//! a growing reply keeps its sequence number while its body changes. History
//! replay through `session/load` uses the same projection, which is what keeps
//! a cold-loaded conversation and a live one indistinguishable on the wire.

use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};

use agi_protocol::domain::{ContextPressure, Record, RecordKind, ToolInfo};
use serde_json::Value;

/// Same-seq body updates are how a reply grows. The phone rebuilds the
/// transcript from the history revision those updates mint, so a revision every
/// few milliseconds would rebuild it for each token.
pub const REVISE_INTERVAL_MS: i64 = 250;

/// One thought line kept beside the transcript. Reasoning is not a record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Thought {
    pub seq: i64,
    pub time: i64,
    pub turn: u32,
    pub text: String,
}

/// Token figures reported by ACP for one turn.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TurnTokens {
    pub input: u64,
    pub cache_read: u64,
    pub output: u64,
    pub thought: u64,
    pub total: u64,
}

impl TurnTokens {
    pub fn total_tokens(&self) -> u64 {
        if self.total > 0 {
            self.total
        } else {
            self.input
                .saturating_add(self.cache_read)
                .saturating_add(self.output)
        }
    }
}

/// What one session projection currently contains.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Projected {
    pub records: Vec<Record>,
    pub thoughts: Vec<Thought>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub llm_ms: i64,
    pub plan: Vec<(String, String)>,
    pub context: Option<ContextPressure>,
    pub title: Option<String>,
    pub turn: u32,
    pub in_turn: bool,
    pub pending_usage: Option<TurnTokens>,
}

/// An incremental projector for one session.
#[derive(Debug, Default)]
pub struct Projector {
    records: Vec<Record>,
    thoughts: Vec<Thought>,
    input_tokens: u64,
    output_tokens: u64,
    llm_ms: i64,
    plan: Vec<(String, String)>,
    context: Option<ContextPressure>,
    title: Option<String>,
    turn: u32,
    in_turn: bool,
    open_tools: Vec<(String, String)>,
    resulted: Vec<String>,
    pending_usage: Option<TurnTokens>,
}

impl Projector {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn apply_update(&mut self, update: &Value, time: i64) {
        let kind = update
            .get("sessionUpdate")
            .and_then(Value::as_str)
            .unwrap_or("");
        match kind {
            "user_message_chunk" => {
                let text = content_text(update);
                let force_new = update
                    .get("__agi_new_turn")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let continuation = !force_new
                    && self.in_turn
                    && matches!(
                        self.records.last().map(|record| record.kind),
                        Some(RecordKind::UserMessage)
                    );
                if continuation {
                    self.append_text(RecordKind::UserMessage, &text, time);
                    return;
                }
                if self.in_turn {
                    self.finish_turn(time, "end_turn");
                }
                self.turn = self.turn.saturating_add(1);
                self.in_turn = true;
                self.push(Record::message(
                    self.next_seq(),
                    time,
                    Some(self.turn),
                    RecordKind::TurnStart,
                    String::new(),
                ));
                self.append_text(RecordKind::UserMessage, &text, time);
            }
            "agent_message_chunk" => {
                if !self.in_turn {
                    self.turn = self.turn.saturating_add(1);
                    self.in_turn = true;
                    self.push(Record::message(
                        self.next_seq(),
                        time,
                        Some(self.turn),
                        RecordKind::TurnStart,
                        String::new(),
                    ));
                }
                let text = content_text(update);
                self.append_text(RecordKind::AssistantMessage, &text, time);
            }
            "agent_thought_chunk" => {
                let text = content_text(update);
                if text.is_empty() {
                    return;
                }
                if let Some(last) = self.thoughts.last_mut() {
                    if last.turn == self.turn && self.in_turn {
                        last.text.push_str(&text);
                        return;
                    }
                }
                let seq = self.next_seq();
                self.thoughts.push(Thought {
                    seq,
                    time,
                    turn: if self.in_turn { self.turn } else { 0 },
                    text,
                });
            }
            "tool_call" => {
                if !self.in_turn {
                    self.turn = self.turn.saturating_add(1);
                    self.in_turn = true;
                    self.push(Record::message(
                        self.next_seq(),
                        time,
                        Some(self.turn),
                        RecordKind::TurnStart,
                        String::new(),
                    ));
                }
                let id = tool_id(update);
                let name = tool_name(update);
                let text = update
                    .get("title")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                self.push(Record {
                    seq: self.next_seq(),
                    time,
                    turn: self.turn_of(),
                    step: None,
                    kind: RecordKind::ToolCall,
                    text,
                    tool: Some(ToolInfo {
                        call_id: id.clone(),
                        name: name.clone(),
                        arguments: arguments_of(update),
                        output: None,
                    }),
                });
                let status = update.get("status").and_then(Value::as_str).unwrap_or("");
                let output = tool_output(update);
                let finished = status == "completed" || status == "failed" || status == "error";
                if output.is_some() || finished {
                    let output = output.unwrap_or_default();
                    self.resulted.push(id.clone());
                    self.push(Record {
                        seq: self.next_seq(),
                        time,
                        turn: self.turn_of(),
                        step: None,
                        kind: RecordKind::ToolResult,
                        text: None,
                        tool: Some(ToolInfo {
                            call_id: id,
                            name,
                            arguments: None,
                            output: Some(output),
                        }),
                    });
                } else {
                    self.open_tools.push((id, name));
                }
            }
            "tool_call_update" => {
                let id = tool_id(update);
                if self.resulted.iter().any(|seen| seen == &id) {
                    return;
                }
                let status = update.get("status").and_then(Value::as_str).unwrap_or("");
                let output = tool_output(update);
                let finished = status == "completed" || status == "failed" || status == "error";
                if output.is_none() && !finished {
                    return;
                }
                let output = output.unwrap_or_default();
                self.resulted.push(id.clone());
                self.open_tools.retain(|(open, _)| open != &id);
                let name = update
                    .get("name")
                    .or_else(|| update.get("toolName"))
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or_else(|| {
                        self.records.iter().rev().find_map(|record| {
                            record
                                .tool
                                .as_ref()
                                .filter(|tool| tool.call_id == id)
                                .map(|tool| tool.name.clone())
                        })
                    })
                    .unwrap_or_else(|| tool_name(update));
                self.push(Record {
                    seq: self.next_seq(),
                    time,
                    turn: self.turn_of(),
                    step: None,
                    kind: RecordKind::ToolResult,
                    text: None,
                    tool: Some(ToolInfo {
                        call_id: id,
                        name,
                        arguments: None,
                        output: Some(output),
                    }),
                });
            }
            "plan" => {
                self.plan = plan_entries(update);
            }
            "usage_update" => {
                let used = number_at(update, &["used", "contextUsed", "tokensUsed"]);
                let size = number_at(update, &["size", "contextSize", "window", "maxTokens"]);
                if let (Some(used), Some(size)) = (used, size) {
                    if size > 0 {
                        let percent = (used as f64 / size as f64).clamp(0.0, 1.0);
                        self.context = Some(ContextPressure {
                            window: size,
                            used,
                            percent,
                        });
                    }
                }
                if let Some(tokens) = turn_tokens_of(update) {
                    self.pending_usage = Some(tokens);
                }
            }
            "session_info_update" => {
                if let Some(title) = update
                    .get("title")
                    .or_else(|| update.get("name"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|title| !title.is_empty())
                {
                    self.title = Some(title.to_string());
                }
            }
            "turn_completed" | "turn_end" => {
                let reason = update
                    .get("stop_reason")
                    .or_else(|| update.get("stopReason"))
                    .and_then(Value::as_str)
                    .unwrap_or("end_turn");
                if let Some(usage) = update.get("usage") {
                    let tokens = tokens_from_map(usage);
                    self.input_tokens = self
                        .input_tokens
                        .saturating_add(tokens.input.saturating_add(tokens.cache_read));
                    self.output_tokens = self.output_tokens.saturating_add(tokens.output);
                }
                if let Some(ms) = update
                    .get("elapsed_ms")
                    .or_else(|| update.get("elapsedMs"))
                    .and_then(Value::as_i64)
                {
                    self.llm_ms = self.llm_ms.saturating_add(ms);
                }
                self.finish_turn(time, reason);
            }
            "session_recap" | "auto_compact_completed" => {
                let text = update
                    .get("summary")
                    .or_else(|| update.get("summary_preview"))
                    .and_then(Value::as_str)
                    .unwrap_or(kind);
                let turn = self.turn_of();
                self.push(Record::message(
                    self.next_seq(),
                    time,
                    turn,
                    RecordKind::Notice,
                    text.to_string(),
                ));
            }
            _ => {}
        }
    }

    /// Close the open turn, emitting a `TurnEnd` and synthetic results for any
    /// tool call that never reported one.
    pub fn finish_turn(&mut self, time: i64, reason: &str) {
        let open = std::mem::take(&mut self.open_tools);
        for (id, name) in open {
            if self.resulted.iter().any(|seen| seen == &id) {
                continue;
            }
            self.resulted.push(id.clone());
            self.push(Record {
                seq: self.next_seq(),
                time,
                turn: self.turn_of(),
                step: None,
                kind: RecordKind::ToolResult,
                text: None,
                tool: Some(ToolInfo {
                    call_id: id,
                    name,
                    arguments: None,
                    output: Some(String::new()),
                }),
            });
        }
        if self.in_turn {
            let turn = self.turn;
            self.push(Record::message(
                self.next_seq(),
                time,
                Some(turn),
                RecordKind::TurnEnd,
                reason.to_string(),
            ));
            self.in_turn = false;
        }
    }

    pub fn snapshot(&self) -> Projected {
        Projected {
            records: self.records.clone(),
            thoughts: self.thoughts.clone(),
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
            llm_ms: self.llm_ms,
            plan: self.plan.clone(),
            context: self.context,
            title: self.title.clone(),
            turn: self.turn,
            in_turn: self.in_turn,
            pending_usage: self.pending_usage.clone(),
        }
    }

    pub fn records(&self) -> &[Record] {
        &self.records
    }

    pub fn plan(&self) -> &[(String, String)] {
        &self.plan
    }

    pub fn context(&self) -> Option<ContextPressure> {
        self.context
    }

    pub fn title(&self) -> Option<&str> {
        self.title.as_deref()
    }

    pub fn pending_usage(&self) -> Option<&TurnTokens> {
        self.pending_usage.as_ref()
    }

    pub fn clear_pending_usage(&mut self) {
        self.pending_usage = None;
    }

    pub fn current_turn(&self) -> u32 {
        self.turn
    }

    pub fn in_turn(&self) -> bool {
        self.in_turn
    }

    pub fn turns(&self) -> u32 {
        self.records
            .iter()
            .filter(|record| record.kind == RecordKind::TurnEnd)
            .count() as u32
    }

    fn next_seq(&self) -> i64 {
        (self.records.len() as i64) + 1
    }

    fn turn_of(&self) -> Option<u32> {
        if self.in_turn && self.turn > 0 {
            Some(self.turn)
        } else {
            None
        }
    }

    fn push(&mut self, record: Record) {
        self.records.push(record);
    }

    fn append_text(&mut self, kind: RecordKind, text: &str, time: i64) {
        if text.is_empty() {
            return;
        }
        let turn = if self.in_turn && self.turn > 0 {
            Some(self.turn)
        } else {
            None
        };
        if let Some(last) = self.records.last_mut() {
            if last.kind == kind && last.turn == turn {
                match &mut last.text {
                    Some(existing) => existing.push_str(text),
                    None => last.text = Some(text.to_string()),
                }
                return;
            }
        }
        self.push(Record::message(
            self.next_seq(),
            time,
            turn,
            kind,
            text.to_string(),
        ));
    }
}

/// Project a newline-delimited stream of updates, as history replay gives it.
#[allow(dead_code)]
pub fn project(text: &str) -> Projected {
    let mut projector = Projector::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(envelope) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let time = time_of(&envelope);
        let update = envelope
            .pointer("/params/update")
            .or_else(|| envelope.get("params"))
            .or_else(|| {
                if envelope.get("sessionUpdate").is_some() {
                    Some(&envelope)
                } else {
                    None
                }
            })
            .or_else(|| envelope.get("update"))
            .cloned()
            .unwrap_or(Value::Null);
        projector.apply_update(&update, time);
    }
    projector.snapshot()
}

#[allow(dead_code)]
fn time_of(envelope: &Value) -> i64 {
    if let Some(us) = envelope.get("timestamp_us").and_then(Value::as_i64) {
        return us / 1000;
    }
    if let Some(seconds) = envelope.get("timestamp").and_then(Value::as_i64) {
        return seconds.saturating_mul(1000);
    }
    now_ms()
}

fn content_text(update: &Value) -> String {
    let content = update.get("content");
    if let Some(text) = content
        .and_then(|content| content.get("text"))
        .and_then(Value::as_str)
    {
        return text.to_string();
    }
    if let Some(text) = content.and_then(Value::as_str) {
        return text.to_string();
    }
    if let Some(items) = content.and_then(Value::as_array) {
        let mut out = String::new();
        for item in items {
            if let Some(text) = item
                .get("text")
                .and_then(Value::as_str)
                .or_else(|| item.pointer("/content/text").and_then(Value::as_str))
            {
                out.push_str(text);
            }
        }
        if !out.is_empty() {
            return out;
        }
    }
    update
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn tool_id(update: &Value) -> String {
    update
        .get("toolCallId")
        .or_else(|| update.get("callId"))
        .or_else(|| update.get("id"))
        .and_then(Value::as_str)
        .unwrap_or("tool")
        .to_string()
}

fn tool_name(update: &Value) -> String {
    ["name", "toolName", "title", "kind"]
        .iter()
        .find_map(|key| {
            update
                .get(*key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_string)
        })
        .unwrap_or_else(|| "tool".to_string())
}

fn arguments_of(update: &Value) -> Option<String> {
    let value = update
        .get("rawInput")
        .or_else(|| update.get("args"))
        .or_else(|| update.get("input"))
        .or_else(|| update.get("arguments"))?;
    if value.is_null() {
        return None;
    }
    if let Some(text) = value.as_str() {
        return Some(text.to_string());
    }
    serde_json::to_string(value).ok()
}

fn tool_output(update: &Value) -> Option<String> {
    if let Some(text) = update
        .pointer("/content/text")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
    {
        return Some(text.to_string());
    }
    if let Some(content) = update.get("content") {
        if let Some(text) = content.as_str() {
            if !text.is_empty() {
                return Some(text.to_string());
            }
        }
        if let Some(items) = content.as_array() {
            let mut out = String::new();
            for item in items {
                if let Some(text) = item
                    .get("text")
                    .and_then(Value::as_str)
                    .or_else(|| item.pointer("/content/text").and_then(Value::as_str))
                {
                    out.push_str(text);
                }
            }
            if !out.is_empty() {
                return Some(out);
            }
        }
    }
    for key in ["rawOutput", "output", "result"] {
        if let Some(value) = update.get(key) {
            if value.is_null() {
                continue;
            }
            if let Some(text) = value.as_str() {
                if !text.is_empty() {
                    return Some(text.to_string());
                }
            } else if let Ok(text) = serde_json::to_string(value) {
                return Some(text);
            }
        }
    }
    None
}

fn plan_entries(update: &Value) -> Vec<(String, String)> {
    let Some(entries) = update.get("entries").and_then(Value::as_array) else {
        return Vec::new();
    };
    entries
        .iter()
        .filter_map(|entry| {
            let content = entry
                .get("content")
                .or_else(|| entry.get("title"))
                .or_else(|| entry.get("text"))
                .and_then(Value::as_str)?
                .trim()
                .to_string();
            if content.is_empty() {
                return None;
            }
            let status = entry
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("pending")
                .to_string();
            Some((content, status))
        })
        .collect()
}

fn number_at(value: &Value, names: &[&str]) -> Option<u64> {
    for name in names {
        if let Some(number) = value.get(*name).and_then(Value::as_u64) {
            return Some(number);
        }
    }
    None
}

fn turn_tokens_of(update: &Value) -> Option<TurnTokens> {
    let meta = update.pointer("/_meta/antigravity/turnUsage");
    let turn = update.get("turnUsage").or(meta);
    if let Some(value) = turn {
        let tokens = tokens_from_map(value);
        if tokens != TurnTokens::default() || value.is_object() {
            return Some(tokens);
        }
    }
    if update.get("inputTokens").is_some()
        || update.get("outputTokens").is_some()
        || update.get("totalTokens").is_some()
    {
        return Some(tokens_from_map(update));
    }
    None
}

/// Parse a usage object from a `session/prompt` result or a `usage_update`.
pub fn parse_turn_tokens(value: &Value) -> Option<TurnTokens> {
    if !value.is_object() {
        return None;
    }
    let has_any = [
        "inputTokens",
        "input_tokens",
        "outputTokens",
        "output_tokens",
        "cachedReadTokens",
        "cacheReadTokens",
        "cache_read_tokens",
        "thoughtTokens",
        "thought_tokens",
        "totalTokens",
        "total_tokens",
    ]
    .iter()
    .any(|key| value.get(*key).is_some());
    if !has_any {
        return None;
    }
    Some(tokens_from_map(value))
}

fn tokens_from_map(value: &Value) -> TurnTokens {
    let field = |names: &[&str]| -> u64 {
        for name in names {
            if let Some(number) = value.get(*name).and_then(Value::as_u64) {
                return number;
            }
        }
        0
    };
    let input = field(&["inputTokens", "input_tokens"]);
    let cache_read = field(&["cachedReadTokens", "cacheReadTokens", "cache_read_tokens"]);
    let output = field(&["outputTokens", "output_tokens"]);
    let thought = field(&["thoughtTokens", "thought_tokens"]);
    let explicit_total = field(&["totalTokens", "total_tokens"]);
    TurnTokens {
        input,
        cache_read,
        output,
        thought,
        total: if explicit_total > 0 {
            explicit_total
        } else {
            input
                .saturating_add(cache_read)
                .saturating_add(output)
                .saturating_add(thought)
        },
    }
}

/// Decide which records a scan should publish.
pub struct PublishPlan {
    pub emit: Vec<Record>,
    pub seen: i64,
    pub bodies: HashMap<i64, u64>,
    pub revised_at: i64,
}

/// New sequence numbers are new lines. The same sequence with a different body
/// is a reply still being written: the host replaces that line and the phone
/// rebuilds from the new history revision. Those replacements are throttled
/// unless this scan also has a new line, so the finished text is not held back
/// behind the interval.
pub fn plan_publish(
    previous: &HashMap<i64, u64>,
    seen: i64,
    revised_at: i64,
    now: i64,
    records: &[Record],
    replay_history: bool,
) -> PublishPlan {
    if replay_history {
        let mut bodies = HashMap::new();
        let mut last = seen;
        for record in records {
            bodies.insert(record.seq, fingerprint(record));
            last = last.max(record.seq);
        }
        return PublishPlan {
            emit: Vec::new(),
            seen: last,
            bodies,
            revised_at,
        };
    }
    let has_new = records
        .iter()
        .any(|record| !previous.contains_key(&record.seq));
    let allow_revise = has_new || now.saturating_sub(revised_at) >= REVISE_INTERVAL_MS;
    let mut bodies = previous.clone();
    let mut emit = Vec::new();
    let mut last = seen;
    let mut revised = revised_at;
    let mut did_revise = false;
    for record in records {
        last = last.max(record.seq);
        let fp = fingerprint(record);
        match previous.get(&record.seq) {
            Some(old) if *old == fp => {}
            Some(_) if allow_revise => {
                emit.push(record.clone());
                bodies.insert(record.seq, fp);
                did_revise = true;
            }
            Some(_) => {}
            None => {
                emit.push(record.clone());
                bodies.insert(record.seq, fp);
            }
        }
    }
    if did_revise {
        revised = now;
    }
    PublishPlan {
        emit,
        seen: last,
        bodies,
        revised_at: revised,
    }
}

fn fingerprint(record: &Record) -> u64 {
    let mut hasher = DefaultHasher::new();
    record.seq.hash(&mut hasher);
    format!("{:?}", record.kind).hash(&mut hasher);
    record.text.hash(&mut hasher);
    record.turn.hash(&mut hasher);
    if let Some(tool) = &record.tool {
        tool.call_id.hash(&mut hasher);
        tool.name.hash(&mut hasher);
        tool.arguments.hash(&mut hasher);
        tool.output.hash(&mut hasher);
    }
    hasher.finish()
}

#[allow(dead_code)]
fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn update(value: Value) -> Value {
        value
    }

    #[test]
    fn streaming_chunks_grow_one_record_without_renumbering() {
        let mut projector = Projector::new();
        projector.apply_update(
            &update(
                json!({"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"hi"}}),
            ),
            1_000,
        );
        projector.apply_update(
            &update(json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"yo"}})),
            2_000,
        );
        projector.apply_update(
            &update(
                json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"!"}}),
            ),
            3_000,
        );
        let projected = projector.snapshot();
        let kinds: Vec<_> = projected.records.iter().map(|r| r.kind).collect();
        assert_eq!(
            kinds,
            vec![
                RecordKind::TurnStart,
                RecordKind::UserMessage,
                RecordKind::AssistantMessage
            ]
        );
        let assistant = projected
            .records
            .iter()
            .find(|r| r.kind == RecordKind::AssistantMessage)
            .unwrap();
        assert_eq!(assistant.seq, 3);
        assert_eq!(assistant.text.as_deref(), Some("yo!"));
    }

    #[test]
    fn same_seq_updates_are_throttled_to_the_interval() {
        let mut projector = Projector::new();
        projector.apply_update(
            &update(
                json!({"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"hi"}}),
            ),
            1_000,
        );
        projector.apply_update(
            &update(json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"yo"}})),
            1_000,
        );
        let first = projector.snapshot();
        let opened = plan_publish(&HashMap::new(), 0, 0, 1_000, &first.records, false);
        assert_eq!(opened.emit.len(), 3);

        projector.apply_update(
            &update(
                json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"!"}}),
            ),
            1_100,
        );
        let grown = projector.snapshot();
        let revised = plan_publish(&opened.bodies, opened.seen, 0, 1_100, &grown.records, false);
        assert_eq!(revised.emit.len(), 1);
        assert_eq!(revised.emit[0].text.as_deref(), Some("yo!"));

        projector.apply_update(
            &update(
                json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"?"}}),
            ),
            1_200,
        );
        let again = projector.snapshot();
        let held = plan_publish(
            &revised.bodies,
            revised.seen,
            revised.revised_at,
            1_200,
            &again.records,
            false,
        );
        assert!(held.emit.is_empty());

        let later = plan_publish(
            &held.bodies,
            held.seen,
            held.revised_at,
            1_200 + REVISE_INTERVAL_MS,
            &again.records,
            false,
        );
        assert_eq!(later.emit.len(), 1);
        assert_eq!(later.emit[0].text.as_deref(), Some("yo!?"));
    }

    #[test]
    fn a_tool_call_gets_its_result_from_an_update() {
        let mut projector = Projector::new();
        projector.apply_update(
            &update(json!({"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"do it"}})),
            10,
        );
        projector.apply_update(
            &update(json!({
                "sessionUpdate":"tool_call",
                "toolCallId":"c1",
                "title":"write_file",
                "kind":"edit",
                "rawInput":{"path":"a.txt","content":"x"}
            })),
            20,
        );
        projector.apply_update(
            &update(json!({
                "sessionUpdate":"tool_call_update",
                "toolCallId":"c1",
                "status":"completed",
                "content":[{"type":"content","content":{"type":"text","text":"wrote a.txt"}}]
            })),
            30,
        );
        let projected = projector.snapshot();
        let call = projected
            .records
            .iter()
            .find(|r| r.kind == RecordKind::ToolCall)
            .expect("tool call");
        assert_eq!(call.tool.as_ref().unwrap().name, "write_file");
        assert!(call
            .tool
            .as_ref()
            .unwrap()
            .arguments
            .as_deref()
            .unwrap()
            .contains("a.txt"));
        let result = projected
            .records
            .iter()
            .find(|r| r.kind == RecordKind::ToolResult)
            .expect("tool result");
        assert_eq!(result.tool.as_ref().unwrap().call_id, "c1");
        assert_eq!(
            result.tool.as_ref().unwrap().output.as_deref(),
            Some("wrote a.txt")
        );
    }

    #[test]
    fn plan_and_usage_updates_are_captured() {
        let mut projector = Projector::new();
        projector.apply_update(
            &update(json!({
                "sessionUpdate":"plan",
                "entries":[
                    {"content":"Read files","status":"completed","priority":"high"},
                    {"content":"Edit code","status":"in_progress"},
                    {"title":"Verify","status":"pending"}
                ]
            })),
            10,
        );
        projector.apply_update(
            &update(json!({
                "sessionUpdate":"usage_update",
                "used":1200,
                "size":8000,
                "_meta":{"antigravity":{"turnUsage":{
                    "inputTokens":100,
                    "cachedReadTokens":20,
                    "outputTokens":30,
                    "thoughtTokens":5,
                    "totalTokens":155
                }}}
            })),
            20,
        );
        let projected = projector.snapshot();
        assert_eq!(
            projected.plan,
            vec![
                ("Read files".to_string(), "completed".to_string()),
                ("Edit code".to_string(), "in_progress".to_string()),
                ("Verify".to_string(), "pending".to_string()),
            ]
        );
        let context = projected.context.expect("context");
        assert_eq!(context.window, 8000);
        assert_eq!(context.used, 1200);
        assert!((context.percent - 0.15).abs() < 1e-9);
        let usage = projected.pending_usage.expect("turn usage");
        assert_eq!(usage.input, 100);
        assert_eq!(usage.cache_read, 20);
        assert_eq!(usage.output, 30);
        assert_eq!(usage.thought, 5);
        assert_eq!(usage.total_tokens(), 155);
    }

    #[test]
    fn a_replayed_load_stream_projects_history_and_closes_the_turn() {
        let replay = [
            json!({"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"hello"}}),
            json!({"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"thinking"}}),
            json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"hi there"}}),
            json!({"sessionUpdate":"tool_call","toolCallId":"c1","title":"read_file","rawInput":{"path":"a.txt"}}),
            json!({"sessionUpdate":"tool_call_update","toolCallId":"c1","status":"completed","rawOutput":"contents"}),
            json!({"sessionUpdate":"plan","entries":[{"content":"Step one","status":"completed"}]}),
            json!({"sessionUpdate":"usage_update","used":400,"size":1000}),
            json!({"sessionUpdate":"session_info_update","title":"A friendly hello"}),
        ];
        let mut projector = Projector::new();
        for item in replay {
            projector.apply_update(&item, 10);
        }
        projector.finish_turn(20, "end_turn");
        let projected = projector.snapshot();
        let kinds: Vec<_> = projected.records.iter().map(|r| r.kind).collect();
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
        assert_eq!(projected.records.len(), 6);
        assert_eq!(projected.thoughts.len(), 1);
        assert_eq!(projected.thoughts[0].text, "thinking");
        assert_eq!(projected.plan.len(), 1);
        assert_eq!(projected.context.unwrap().used, 400);
        assert_eq!(projected.title.as_deref(), Some("A friendly hello"));
        assert_eq!(projected.turn, 1);
    }

    #[test]
    fn a_completed_tool_call_in_replay_is_resulted_inline() {
        let mut projector = Projector::new();
        projector.apply_update(
            &update(json!({
                "sessionUpdate":"user_message_chunk",
                "content":{"type":"text","text":"read it"}
            })),
            10,
        );
        projector.apply_update(
            &update(json!({
                "sessionUpdate":"tool_call",
                "toolCallId":"replay-tool",
                "title":"read_file",
                "kind":"read",
                "status":"completed",
                "rawInput":{"path":"a.txt"},
                "rawOutput":"file contents",
                "content":[{"type":"content","content":{"type":"text","text":"file contents"}}]
            })),
            20,
        );
        projector.finish_turn(30, "end_turn");
        let projected = projector.snapshot();
        let kinds: Vec<_> = projected.records.iter().map(|r| r.kind).collect();
        assert_eq!(
            kinds,
            vec![
                RecordKind::TurnStart,
                RecordKind::UserMessage,
                RecordKind::ToolCall,
                RecordKind::ToolResult,
                RecordKind::TurnEnd,
            ]
        );
        let results: Vec<_> = projected
            .records
            .iter()
            .filter(|r| r.kind == RecordKind::ToolResult)
            .collect();
        assert_eq!(results.len(), 1);
        let result = results[0];
        assert_eq!(result.tool.as_ref().unwrap().call_id, "replay-tool");
        assert_eq!(result.tool.as_ref().unwrap().name, "read_file");
        assert_eq!(
            result.tool.as_ref().unwrap().output.as_deref(),
            Some("file contents")
        );
    }

    #[test]
    fn turn_boundaries_and_sequence_numbers_are_stable_across_turns() {
        let mut projector = Projector::new();
        projector.apply_update(
            &update(json!({"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"one"}})),
            10,
        );
        projector.apply_update(
            &update(json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"first"}})),
            20,
        );
        projector.finish_turn(30, "end_turn");
        let after_first = projector.snapshot();
        let first_records = after_first.records.clone();
        assert_eq!(first_records.last().unwrap().kind, RecordKind::TurnEnd);
        assert_eq!(
            first_records.last().unwrap().text.as_deref(),
            Some("end_turn")
        );

        projector.apply_update(
            &update(json!({"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"two"}})),
            40,
        );
        projector.apply_update(
            &update(json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"second"}})),
            50,
        );
        projector.finish_turn(60, "end_turn");
        let after_second = projector.snapshot();
        let kinds: Vec<_> = after_second.records.iter().map(|r| r.kind).collect();
        assert_eq!(
            kinds,
            vec![
                RecordKind::TurnStart,
                RecordKind::UserMessage,
                RecordKind::AssistantMessage,
                RecordKind::TurnEnd,
                RecordKind::TurnStart,
                RecordKind::UserMessage,
                RecordKind::AssistantMessage,
                RecordKind::TurnEnd,
            ]
        );
        for (index, old) in first_records.iter().enumerate() {
            assert_eq!(after_second.records[index].seq, old.seq);
            assert_eq!(after_second.records[index].text, old.text);
            assert_eq!(after_second.records[index].turn, old.turn);
        }
        assert_eq!(after_second.turn, 2);
        assert_eq!(after_second.records[4].turn, Some(2));
        let projected = project(
            &[
                json!({"timestamp_us":10000,"params":{"update":{"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"a"}}}}),
                json!({"timestamp_us":20000,"params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"b"}}}}),
                json!({"timestamp_us":30000,"params":{"update":{"sessionUpdate":"turn_completed","stop_reason":"end_turn","usage":{"input_tokens":3,"output_tokens":4}}}}),
            ]
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
        );
        assert_eq!(projected.records.last().unwrap().kind, RecordKind::TurnEnd);
        assert_eq!(projected.input_tokens, 3);
        assert_eq!(projected.output_tokens, 4);
    }
}
