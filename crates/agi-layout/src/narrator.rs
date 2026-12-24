//! Pluggable narrative judge.
//!
//! `Mizarllm`, `Mizarllm Lite` and a cloud OpenAI-compatible endpoint all speak
//! the same chat-completions call. [`RuleNarrator`] answers in the same shape
//! with no network, and it is what the kernel keeps when a tier is down, slow
//! or unreadable. [`FocusThrottle`] decides when a micro-action is worth a
//! model call at all.

use std::borrow::Cow;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};

use agi_protocol::{NarrativeActionKind, NarrativeLocale, NarrativePhase};

use crate::narrative::{clip_chars, describe_command};
use crate::{NarrativeMachine, State};

/// How long a local sidecar may think before the rule line stands.
pub const LOCAL_NARRATOR_TIMEOUT: Duration = Duration::from_millis(1_500);
/// Cloud models are allowed a little longer, and no more.
pub const CLOUD_NARRATOR_TIMEOUT: Duration = Duration::from_millis(4_000);

/// What the judge may read. Tool output and secrets stay out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NarratorInput {
    /// The user instruction that opened this segment.
    pub instruction: String,
    /// Recent micro-actions, already phrased, one per line.
    pub recent_actions: String,
    /// Assistant asides the list itself does not show.
    pub recent_aside: String,
    /// The macro line currently on screen.
    pub phase_line: String,
    pub locale: NarrativeLocale,
    /// `narrative.v2.1` settle facts. `None` keeps the frozen v2 user message.
    /// Live focus never sends this line.
    pub turn_facts: Option<String>,
}

/// Facts the settle prompt states instead of asking the model to infer them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnFacts {
    pub end_reason: String,
    pub has_final_reply: bool,
    pub pending_bg: bool,
    pub failed_tools: usize,
    pub asked_tool: bool,
    pub ends_with_question: bool,
}

impl TurnFacts {
    /// Build the settle facts from the structural record and the open segment.
    pub fn from_runtime(
        facts: Option<&crate::Facts>,
        aside: &str,
        had_question_interaction: bool,
        seg_failed_tools: usize,
    ) -> Self {
        Self {
            end_reason: normalize_end_reason(
                facts
                    .map(|item| item.reason.as_str())
                    .unwrap_or("completed"),
            )
            .to_string(),
            has_final_reply: !aside.trim().is_empty()
                || facts.is_some_and(|item| item.reply_count > 0),
            pending_bg: facts.is_some_and(|item| item.suspended()),
            failed_tools: facts
                .map(|item| item.failures.len().max(seg_failed_tools))
                .unwrap_or(seg_failed_tools),
            asked_tool: had_question_interaction
                || facts.is_some_and(|item| item.asked_with_tool()),
            ends_with_question: facts.is_some_and(|item| item.ends_with_question)
                || text_ends_with_question(aside),
        }
    }
}

/// Map a turn-end reason onto the three settle labels.
pub fn normalize_end_reason(reason: &str) -> &'static str {
    match reason.trim().to_ascii_lowercase().as_str() {
        "error" => "error",
        "aborted" | "interrupted" | "cancelled" | "canceled" => "aborted",
        _ => "completed",
    }
}

/// Whether `text`, after trailing wrappers and whitespace, ends in `?` or `？`.
pub fn text_ends_with_question(text: &str) -> bool {
    const CLOSING: &[char] = &[
        '"', '\'', '”', '’', '」', '』', '】', ')', '）', ']', '>', '*', '`',
    ];
    let mut rest = text.trim_end();
    loop {
        let mut chars = rest.chars();
        let Some(last) = chars.next_back() else {
            return false;
        };
        if CLOSING.contains(&last) {
            rest = chars.as_str().trim_end();
            continue;
        }
        return last == '?' || last == '？';
    }
}

/// The `轮次事实` / `Turn facts` value. No trailing space.
pub fn format_turn_facts(locale: NarrativeLocale, facts: &TurnFacts) -> String {
    let end = normalize_end_reason(&facts.end_reason);
    match locale {
        NarrativeLocale::Zh => format!(
            "结束原因={end} · 有最终回复={} · 后台待续={} · 工具失败={} · 用过提问工具={} · 结尾问句={}",
            zh_yes(facts.has_final_reply),
            zh_yes(facts.pending_bg),
            facts.failed_tools,
            zh_yes(facts.asked_tool),
            zh_yes(facts.ends_with_question),
        ),
        NarrativeLocale::En => format!(
            "end={end} · final_reply={} · pending_bg={} · failed_tools={} · asked_tool={} · ends_question={}",
            en_yes(facts.has_final_reply),
            en_yes(facts.pending_bg),
            facts.failed_tools,
            en_yes(facts.asked_tool),
            en_yes(facts.ends_with_question),
        ),
    }
}

fn zh_yes(value: bool) -> &'static str {
    if value {
        "是"
    } else {
        "否"
    }
}

fn en_yes(value: bool) -> &'static str {
    if value {
        "yes"
    } else {
        "no"
    }
}

/// A past-tense close for one turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnSettlement {
    pub verdict: State,
    /// One sentence, in [`NarratorInput::locale`].
    pub summary: String,
}

impl NarrativeMachine {
    /// The judge's view of the segment that is open, or the latest one.
    pub fn narrator_input(&self) -> NarratorInput {
        let parts = self.narrator_parts();
        NarratorInput {
            instruction: parts.instruction,
            recent_actions: parts.recent_actions,
            recent_aside: parts.recent_aside,
            phase_line: parts.phase_line,
            locale: parts.locale,
            turn_facts: None,
        }
    }
}

/// Slow-path copy. Every method returns [`None`] when it cannot commit to a
/// single clean sentence, so the caller can keep the rule line.
#[async_trait]
pub trait Narrator: Send + Sync {
    /// One present-tense purpose line. Not a repeat of the last micro-action.
    async fn live_focus(&self, input: &NarratorInput) -> Option<String>;
    /// A short human phrase for a raw shell command.
    async fn gloss_command(&self, raw_cmd: &str, locale: NarrativeLocale) -> Option<String>;
    /// Whether the turn is finished, and the one-sentence result.
    async fn settle_turn(&self, input: &NarratorInput) -> Option<TurnSettlement>;
}

/// Deterministic Chinese and English copy. Instant, and the fallback for every tier.
#[derive(Debug, Default, Clone, Copy)]
pub struct RuleNarrator;

#[async_trait]
impl Narrator for RuleNarrator {
    async fn live_focus(&self, input: &NarratorInput) -> Option<String> {
        Some(rule_focus(input))
    }

    async fn gloss_command(&self, raw_cmd: &str, locale: NarrativeLocale) -> Option<String> {
        let trimmed = raw_cmd.trim();
        if trimmed.is_empty() {
            return None;
        }
        Some(describe_command(trimmed, locale).present)
    }

    async fn settle_turn(&self, input: &NarratorInput) -> Option<TurnSettlement> {
        Some(TurnSettlement {
            verdict: rule_verdict(input),
            summary: rule_summary(input),
        })
    }
}

/// One client for a local `llama-server` and for a cloud OpenAI-compatible API.
///
/// Leave `model` empty for a sidecar that only serves the GGUF it loaded.
/// The client times out on its own; a late body is discarded, not shown.
#[derive(Debug, Clone)]
pub struct OpenAiChatNarrator {
    endpoint: String,
    model: String,
    api_key: Option<String>,
    client: reqwest::Client,
    include_turn_facts: bool,
}

impl OpenAiChatNarrator {
    /// `timeout` bounds the whole round trip, connect included.
    pub fn new(
        endpoint: impl Into<String>,
        model: impl Into<String>,
        api_key: Option<String>,
        timeout: Duration,
    ) -> Self {
        let client = reqwest::Client::builder()
            .timeout(timeout)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            endpoint: endpoint.into(),
            model: model.into(),
            api_key,
            client,
            include_turn_facts: false,
        }
    }

    /// Local Mizarllm or Mizarllm Lite. The sidecar ignores `model`.
    ///
    /// Turn facts stay off so a frozen `narrative.v2` model keeps its prompt.
    pub fn local(endpoint: impl Into<String>, timeout: Duration) -> Self {
        Self::new(endpoint, "", None, timeout).with_turn_facts(false)
    }

    /// Cloud tier. `api_key` may be empty when the endpoint does not require one.
    ///
    /// Cloud models receive the `narrative.v2.1` turn-facts line.
    pub fn cloud(
        endpoint: impl Into<String>,
        model: impl Into<String>,
        api_key: Option<String>,
        timeout: Duration,
    ) -> Self {
        Self::new(endpoint, model, api_key, timeout).with_turn_facts(true)
    }

    /// Choose whether [`Narrator::settle_turn`] may send [`NarratorInput::turn_facts`].
    pub fn with_turn_facts(mut self, enabled: bool) -> Self {
        self.include_turn_facts = enabled;
        self
    }

    async fn complete(&self, system: &str, user: &str, max_tokens: u32) -> Option<String> {
        let body = narrator_chat_body(&self.model, system, user, max_tokens);
        let url = format!(
            "{}/v1/chat/completions",
            self.endpoint.trim_end_matches('/')
        );
        let mut request = self.client.post(url).json(&body);
        if let Some(key) = self.api_key.as_deref().filter(|key| !key.is_empty()) {
            request = request.bearer_auth(key);
        }
        let response = request.send().await.ok()?;
        if !response.status().is_success() {
            return None;
        }
        let json: Value = response.json().await.ok()?;
        chat_message_text(&json)
    }
}

#[async_trait]
impl Narrator for OpenAiChatNarrator {
    async fn live_focus(&self, input: &NarratorInput) -> Option<String> {
        let view = prompt_input(input, false);
        let text = self
            .complete(focus_system(input.locale), &focus_user(&view), 64)
            .await?;
        clean_narrator_line(&text)
    }

    async fn gloss_command(&self, raw_cmd: &str, locale: NarrativeLocale) -> Option<String> {
        let raw_cmd = raw_cmd.trim();
        if raw_cmd.is_empty() {
            return None;
        }
        let text = self
            .complete(gloss_system(locale), &gloss_user(raw_cmd, locale), 48)
            .await?;
        clean_narrator_line(&text)
    }

    async fn settle_turn(&self, input: &NarratorInput) -> Option<TurnSettlement> {
        let view = prompt_input(input, self.include_turn_facts);
        let text = self
            .complete(settle_system(input.locale), &focus_user(&view), 96)
            .await?;
        parse_settlement(&text)
    }
}

/// Live focus always drops turn facts. Settle drops them unless the model
/// advertised `narrative.v2.1`.
fn prompt_input<'a>(input: &'a NarratorInput, include_turn_facts: bool) -> Cow<'a, NarratorInput> {
    if include_turn_facts || input.turn_facts.is_none() {
        Cow::Borrowed(input)
    } else {
        let mut stripped = input.clone();
        stripped.turn_facts = None;
        Cow::Owned(stripped)
    }
}

/// The stage a focus call belongs to. Micro-actions inside one stage share a line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusCategory {
    Understand,
    Investigate,
    Edit,
    Command,
    Remote,
    Browser,
    Waiting,
    Settle,
}

/// Map a phase and the latest action kind onto a throttle stage.
pub fn focus_category(phase: NarrativePhase, kind: NarrativeActionKind) -> FocusCategory {
    match phase {
        NarrativePhase::WaitingApproval | NarrativePhase::WaitingUser => FocusCategory::Waiting,
        NarrativePhase::Completed | NarrativePhase::Interrupted | NarrativePhase::Stalled => {
            FocusCategory::Settle
        }
        NarrativePhase::Starting => FocusCategory::Understand,
        NarrativePhase::Running => match kind {
            NarrativeActionKind::Read
            | NarrativeActionKind::Search
            | NarrativeActionKind::Group
            | NarrativeActionKind::Tool => FocusCategory::Investigate,
            NarrativeActionKind::Write | NarrativeActionKind::Edit => FocusCategory::Edit,
            NarrativeActionKind::Command => FocusCategory::Command,
            NarrativeActionKind::Remote | NarrativeActionKind::Subagent => FocusCategory::Remote,
            NarrativeActionKind::Browser => FocusCategory::Browser,
        },
    }
}

/// When to spend a model call on [`Narrator::live_focus`].
///
/// A stage change always asks. Inside a stage, asks wait until `action_threshold`
/// more actions have landed or `min_interval_ms` has passed. The clock is the
/// caller's, so tests do not sleep.
#[derive(Debug, Clone)]
pub struct FocusThrottle {
    min_interval_ms: i64,
    action_threshold: u32,
    last_at: Option<i64>,
    last_category: Option<FocusCategory>,
    actions_since: u32,
}

impl FocusThrottle {
    pub fn new(min_interval_ms: i64, action_threshold: u32) -> Self {
        Self {
            min_interval_ms,
            action_threshold: action_threshold.max(1),
            last_at: None,
            last_category: None,
            actions_since: 0,
        }
    }

    /// `true` when the caller should invoke the model.
    pub fn should_request(&mut self, now_ms: i64, category: FocusCategory) -> bool {
        if self.last_category != Some(category) {
            self.last_category = Some(category);
            self.last_at = Some(now_ms);
            self.actions_since = 0;
            return true;
        }
        self.actions_since = self.actions_since.saturating_add(1);
        let elapsed = self
            .last_at
            .map(|then| now_ms.saturating_sub(then) >= self.min_interval_ms)
            .unwrap_or(true);
        if self.actions_since >= self.action_threshold || elapsed {
            self.last_at = Some(now_ms);
            self.actions_since = 0;
            true
        } else {
            false
        }
    }
}

impl Default for FocusThrottle {
    fn default() -> Self {
        // A stage holds its sentence across a handful of micro-actions.
        Self::new(8_000, 6)
    }
}

fn rule_focus(input: &NarratorInput) -> String {
    let line = input.phase_line.trim();
    if line.contains("等待") || line.to_ascii_lowercase().contains("waiting") {
        return line.to_string();
    }
    let actions = input.recent_actions.to_ascii_lowercase();
    let zh = input.locale == NarrativeLocale::Zh;
    if actions.contains("remote") || input.recent_actions.contains("委派") {
        return if zh {
            "正在使用 AGI Mizar Remote 集成工具".into()
        } else {
            "Using AGI Mizar Remote".into()
        };
    }
    if actions.contains("safari")
        || actions.contains("browser")
        || input.recent_actions.contains("浏览器")
    {
        return if zh {
            "正在操作浏览器完成页面任务".into()
        } else {
            "Operating the browser".into()
        };
    }
    if actions.contains("edit")
        || actions.contains("wrote")
        || input.recent_actions.contains("修改")
        || input.recent_actions.contains("写入")
    {
        return if zh {
            "正在修改相关代码".into()
        } else {
            "Updating the relevant code".into()
        };
    }
    if actions.contains("search") || input.recent_actions.contains("检索") {
        return if zh {
            "正在调查相关实现".into()
        } else {
            "Investigating the relevant code".into()
        };
    }
    if actions.contains("analyz") || input.recent_actions.contains("分析") {
        return if zh {
            "正在阅读相关代码".into()
        } else {
            "Reading the relevant code".into()
        };
    }
    if input.recent_actions.trim().is_empty() {
        return if zh {
            "正在理解你的请求…".into()
        } else {
            "Understanding your request…".into()
        };
    }
    let instruction = clip_chars(input.instruction.trim(), 28);
    if instruction.is_empty() {
        return if zh {
            "正在推进当前任务".into()
        } else {
            "Working through the current task".into()
        };
    }
    if zh {
        format!("正在处理：{instruction}")
    } else {
        format!("Working on: {instruction}")
    }
}

fn rule_verdict(input: &NarratorInput) -> State {
    let aside = input.recent_aside.trim_end();
    let line = input.phase_line.trim();
    if aside.ends_with('?')
        || aside.ends_with('？')
        || line.ends_with('?')
        || line.ends_with('？')
        || line.contains("等待你")
        || line.to_ascii_lowercase().contains("waiting for your")
    {
        State::NeedsUser
    } else if input.recent_actions.trim().is_empty() && input.recent_aside.trim().is_empty() {
        State::Stalled
    } else {
        State::Done
    }
}

fn rule_summary(input: &NarratorInput) -> String {
    let actions = input.recent_actions.to_ascii_lowercase();
    let zh = input.locale == NarrativeLocale::Zh;
    if actions.contains("edit")
        || actions.contains("wrote")
        || input.recent_actions.contains("修改")
        || input.recent_actions.contains("写入")
    {
        return if zh {
            "已更新相关代码".into()
        } else {
            "Updated the relevant code".into()
        };
    }
    if actions.contains("search") || input.recent_actions.contains("检索") {
        return if zh {
            "已完成相关检索".into()
        } else {
            "Finished the search".into()
        };
    }
    if actions.contains("analyz") || input.recent_actions.contains("分析") {
        return if zh {
            "已查看相关代码".into()
        } else {
            "Reviewed the relevant code".into()
        };
    }
    if actions.contains("remote") || input.recent_actions.contains("委派") {
        return if zh {
            "已完成远端委派".into()
        } else {
            "Finished the remote delegation".into()
        };
    }
    let instruction = clip_chars(input.instruction.trim(), 32);
    if instruction.is_empty() {
        return if zh {
            "已完成本轮处理".into()
        } else {
            "Finished this turn".into()
        };
    }
    if zh {
        format!("已完成：{instruction}")
    } else {
        format!("Finished: {instruction}")
    }
}

fn focus_system(locale: NarrativeLocale) -> &'static str {
    match locale {
        NarrativeLocale::Zh => {
            "你是会话叙事判官。只用一句自然中文写当前正在攻克的目的，进行时。不要引号，不要复述最后一条微动作，不要思考过程。"
        }
        NarrativeLocale::En => {
            "Write one short present-tense English sentence about the current goal. No quotes, no thinking, and do not repeat the last micro-action."
        }
    }
}

fn gloss_system(locale: NarrativeLocale) -> &'static str {
    match locale {
        NarrativeLocale::Zh => "把命令改写成一句简短中文，不要引号，不要解释。",
        NarrativeLocale::En => "Rewrite the command as one short English phrase. No quotes.",
    }
}

fn settle_system(locale: NarrativeLocale) -> &'static str {
    match locale {
        NarrativeLocale::Zh => {
            "只输出 JSON：{\"state\":\"done|needs_user|stalled|waiting\",\"summary\":\"一句过去时中文\"}。不要思考过程。"
        }
        NarrativeLocale::En => {
            "Reply with JSON only: {\"state\":\"done|needs_user|stalled|waiting\",\"summary\":\"one past-tense English sentence\"}. No thinking."
        }
    }
}

fn focus_user(input: &NarratorInput) -> String {
    let mut text = match input.locale {
        NarrativeLocale::Zh => format!(
            "用户指令：{}\n最近动作：{}\n模型中途的话：{}\n当前短句：{}",
            blank(&input.instruction, NarrativeLocale::Zh),
            blank(&input.recent_actions, NarrativeLocale::Zh),
            blank(&input.recent_aside, NarrativeLocale::Zh),
            blank(&input.phase_line, NarrativeLocale::Zh),
        ),
        NarrativeLocale::En => format!(
            "User instruction: {}\nRecent actions: {}\nAssistant aside: {}\nCurrent focus: {}",
            blank(&input.instruction, NarrativeLocale::En),
            blank(&input.recent_actions, NarrativeLocale::En),
            blank(&input.recent_aside, NarrativeLocale::En),
            blank(&input.phase_line, NarrativeLocale::En),
        ),
    };
    if let Some(facts) = input
        .turn_facts
        .as_deref()
        .map(str::trim)
        .filter(|line| !line.is_empty())
    {
        text.push('\n');
        match input.locale {
            NarrativeLocale::Zh => {
                text.push_str("轮次事实：");
                text.push_str(facts);
            }
            NarrativeLocale::En => {
                text.push_str("Turn facts: ");
                text.push_str(facts);
            }
        }
    }
    text
}

fn gloss_user(raw_cmd: &str, locale: NarrativeLocale) -> String {
    match locale {
        NarrativeLocale::Zh => format!("命令：{raw_cmd}\n用一句中文说它在做什么。"),
        NarrativeLocale::En => {
            format!("Command: {raw_cmd}\nSay what it does in one English phrase.")
        }
    }
}

fn blank(text: &str, locale: NarrativeLocale) -> &str {
    let text = text.trim();
    if text.is_empty() {
        match locale {
            NarrativeLocale::Zh => "（空）",
            NarrativeLocale::En => "(empty)",
        }
    } else {
        text
    }
}

fn narrator_chat_body(model: &str, system: &str, user: &str, max_tokens: u32) -> Value {
    let mut body = json!({
        "messages": [
            {"role": "system", "content": system},
            {"role": "user", "content": user},
        ],
        "temperature": 0.0,
        "max_tokens": max_tokens,
    });
    if model.is_empty() {
        // llama-server knobs. A cloud endpoint, which always has a model name,
        // is not sent keys it may reject.
        body["chat_template_kwargs"] = json!({ "enable_thinking": false });
        body["cache_prompt"] = json!(true);
    } else {
        body["model"] = json!(model);
    }
    body
}

/// Pull assistant text out of an OpenAI chat-completions body.
pub fn chat_message_text(json: &Value) -> Option<String> {
    if let Some(content) = json.pointer("/choices/0/message/content") {
        if let Some(text) = content_to_string(content) {
            return Some(text);
        }
    }
    json.pointer("/choices/0/text")
        .and_then(Value::as_str)
        .map(str::to_string)
        .filter(|text| !text.is_empty())
}

fn content_to_string(content: &Value) -> Option<String> {
    match content {
        Value::String(text) if !text.is_empty() => Some(text.clone()),
        Value::Array(parts) => {
            let text: String = parts
                .iter()
                .filter_map(|part| {
                    part.get("text")
                        .and_then(Value::as_str)
                        .or_else(|| part.as_str())
                })
                .collect();
            if text.is_empty() {
                None
            } else {
                Some(text)
            }
        }
        _ => None,
    }
}

/// Keep a single sentence and drop thinking tags, labels and wrapping quotes.
pub fn clean_narrator_line(raw: &str) -> Option<String> {
    let stripped = strip_thinking(raw);
    let mut line = stripped.trim();
    if line.is_empty() {
        return None;
    }
    line = line.lines().find(|line| !line.trim().is_empty())?.trim();
    line = strip_wrapping_quotes(line);
    line = strip_label(line.trim());
    line = strip_wrapping_quotes(line.trim());
    if is_bare_verdict_or_json(line) {
        return None;
    }
    let sentence = first_sentence(line.trim());
    let sentence = sentence.trim();
    if sentence.is_empty()
        || sentence.contains("<think")
        || sentence.contains("redacted_thinking")
        || is_bare_verdict_or_json(sentence)
    {
        return None;
    }
    Some(sentence.to_string())
}

/// Reject control/classification leakage in a focus or gloss line.
///
/// A narrator focus/phrase must be a natural sentence; a bare four-way verdict
/// (`done`, `needs_user`, `stalled`, `waiting`) or a raw JSON object/array is
/// the model emitting its class/settlement format into the wrong field.
fn is_bare_verdict_or_json(sentence: &str) -> bool {
    let trimmed = sentence.trim();
    let lower = trimmed.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "done" | "needs_user" | "stalled" | "waiting"
    ) {
        return true;
    }
    trimmed.starts_with('{') || trimmed.starts_with('[')
}

/// Read `{"state","summary"}` out of a model reply, thinking wrapper included.
pub fn parse_settlement(raw: &str) -> Option<TurnSettlement> {
    let stripped = strip_thinking(raw);
    let object = extract_object(&stripped)?;
    let value: Value = serde_json::from_str(object).ok()?;
    let verdict = value
        .get("state")
        .and_then(Value::as_str)
        .and_then(verdict_of)?;
    let summary = value.get("summary").and_then(Value::as_str).unwrap_or("");
    let summary = clean_narrator_line(summary)?;
    Some(TurnSettlement { verdict, summary })
}

fn verdict_of(text: &str) -> Option<State> {
    let lower = text.trim().to_ascii_lowercase();
    if lower.contains("needs_user") {
        Some(State::NeedsUser)
    } else if lower.contains("stalled") {
        Some(State::Stalled)
    } else if lower.contains("waiting") {
        Some(State::Waiting)
    } else if lower.contains("done") {
        Some(State::Done)
    } else {
        None
    }
}

fn extract_object(text: &str) -> Option<&str> {
    let start = text.find('{')?;
    let end = text.rfind('}')?;
    if end <= start {
        return None;
    }
    Some(&text[start..=end])
}

fn strip_thinking(raw: &str) -> String {
    let mut text = raw.to_string();
    const END: &str = "<｜end▁of▁thinking｜>";
    if let Some(index) = text.find(END) {
        text = text[index + END.len()..].to_string();
    }
    const PAIRS: &[(&str, &str)] = &[
        ("<think>", "</think>"),
        ("<thinking>", "</thinking>"),
        ("<|redacted_thinking|>", "<|/redacted_thinking|>"),
    ];
    for (open, close) in PAIRS {
        while let Some(index) = text.find(open) {
            if let Some(rel) = text[index + open.len()..].find(close) {
                let end = index + open.len() + rel + close.len();
                text.replace_range(index..end, "");
            } else {
                text.replace_range(index.., "");
                break;
            }
        }
    }
    text
}

fn strip_wrapping_quotes(text: &str) -> &str {
    let text = text.trim();
    let mut chars = text.chars();
    let Some(first) = chars.next() else {
        return text;
    };
    let Some(last) = text.chars().next_back() else {
        return text;
    };
    let wrapped = matches!(
        (first, last),
        ('"', '"') | ('\'', '\'') | ('“', '”') | ('「', '」') | ('`', '`')
    );
    if !wrapped || text.chars().count() < 2 {
        return text;
    }
    let start = first.len_utf8();
    let end = text.len() - last.len_utf8();
    if start >= end {
        text
    } else {
        text[start..end].trim()
    }
}

fn strip_label(text: &str) -> &str {
    const LABELS: &[&str] = &[
        "focus:",
        "summary:",
        "status:",
        "answer:",
        "短句：",
        "短句:",
        "摘要：",
        "摘要:",
    ];
    let lower = text.to_ascii_lowercase();
    for label in LABELS {
        if lower.starts_with(&label.to_ascii_lowercase()) || text.starts_with(label) {
            let rest = if text.len() >= label.len() {
                &text[label.len()..]
            } else {
                ""
            };
            return rest.trim();
        }
    }
    text
}

fn first_sentence(line: &str) -> &str {
    for mark in ['。', '！', '？'] {
        if let Some(index) = line.find(mark) {
            let end = index + mark.len_utf8();
            return line[..end].trim();
        }
    }
    if let Some(index) = line.find(". ") {
        return line[..=index].trim();
    }
    if let Some(index) = line.find("! ") {
        return line[..=index].trim();
    }
    if let Some(index) = line.find("? ") {
        return line[..=index].trim();
    }
    line.trim()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::NarrativeMachine;
    use agi_protocol::NarrativeLocale;

    fn input(
        locale: NarrativeLocale,
        instruction: &str,
        actions: &str,
        aside: &str,
    ) -> NarratorInput {
        NarratorInput {
            instruction: instruction.into(),
            recent_actions: actions.into(),
            recent_aside: aside.into(),
            phase_line: String::new(),
            locale,
            turn_facts: None,
        }
    }

    #[tokio::test]
    async fn rule_narrator_speaks_one_language_and_does_not_echo_the_action() {
        let rules = RuleNarrator;
        let zh = input(
            NarrativeLocale::Zh,
            "修一下远端 CI",
            "正在分析 AppModel.swift L234-595",
            "",
        );
        let focus = rules.live_focus(&zh).await.unwrap();
        assert_eq!(focus, "正在阅读相关代码");
        assert!(!focus.contains("AppModel"));
        let settled = rules.settle_turn(&zh).await.unwrap();
        assert_eq!(settled.verdict, State::Done);
        assert_eq!(settled.summary, "已查看相关代码");

        let en = input(
            NarrativeLocale::En,
            "fix the CI config",
            "Editing AppModel.swift",
            "",
        );
        let focus = rules.live_focus(&en).await.unwrap();
        assert_eq!(focus, "Updating the relevant code");
        assert!(!focus.contains("正在"));
        let settled = rules.settle_turn(&en).await.unwrap();
        assert_eq!(settled.summary, "Updated the relevant code");

        let gloss = rules
            .gloss_command("git status --short", NarrativeLocale::Zh)
            .await
            .unwrap();
        assert_eq!(gloss, "正在查看工作区状态");

        let asking = input(NarrativeLocale::Zh, "可以提交吗", "", "要我现在提交吗？");
        assert_eq!(
            rules.settle_turn(&asking).await.unwrap().verdict,
            State::NeedsUser
        );
        let silent = input(NarrativeLocale::En, "", "", "");
        assert_eq!(
            rules.settle_turn(&silent).await.unwrap().verdict,
            State::Stalled
        );
    }

    #[test]
    fn the_openai_parser_drops_thinking_tags_quotes_and_extra_sentences() {
        let wrapped = "<think>先想一下</think>\n\"已修复远端 CI。下一步再看测试。\"";
        assert_eq!(
            clean_narrator_line(wrapped).as_deref(),
            Some("已修复远端 CI。")
        );
        let token = " thinking\n<｜end▁of▁thinking｜>\nFocus: \"Investigating the remote CI.\"";
        assert_eq!(
            clean_narrator_line(token).as_deref(),
            Some("Investigating the remote CI.")
        );
        assert_eq!(clean_narrator_line("<think>only thought</think>"), None);

        let body = json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "<thinking>hidden</thinking>\n正在调查远端 CI"
                }
            }]
        });
        assert_eq!(
            clean_narrator_line(&chat_message_text(&body).unwrap()).as_deref(),
            Some("正在调查远端 CI")
        );
        let legacy = json!({ "choices": [{ "text": "needs_user" }] });
        assert_eq!(chat_message_text(&legacy).as_deref(), Some("needs_user"));
        let empty = json!({ "choices": [{ "message": { "content": null } }] });
        assert_eq!(chat_message_text(&empty), None);

        let settled = parse_settlement(
            " reasoning <｜end▁of▁thinking｜>\n{\"state\":\"done\",\"summary\":\"\\\"已修复远端 CI 配置\\\"\"}",
        )
        .unwrap();
        assert_eq!(settled.verdict, State::Done);
        assert_eq!(settled.summary, "已修复远端 CI 配置");
        assert_eq!(
            parse_settlement("{\"state\":\"needs_user\",\"summary\":\"要不要我继续？\"}")
                .unwrap()
                .verdict,
            State::NeedsUser
        );
        assert!(parse_settlement("not json").is_none());
    }

    #[test]
    fn local_and_cloud_bodies_stay_in_their_own_shape() {
        let local = narrator_chat_body("", "system", "user", 32);
        assert!(local.get("model").is_none());
        assert_eq!(local["temperature"], 0.0);
        assert_eq!(local["max_tokens"], 32);
        assert_eq!(local["chat_template_kwargs"]["enable_thinking"], false);
        assert_eq!(local["messages"][0]["role"], "system");
        assert_eq!(local["messages"][1]["content"], "user");

        let cloud = narrator_chat_body("gpt-4.1-mini", "system", "user", 48);
        assert_eq!(cloud["model"], "gpt-4.1-mini");
        assert!(cloud.get("chat_template_kwargs").is_none());
        assert!(cloud.get("cache_prompt").is_none());
    }

    #[test]
    fn the_throttle_asks_on_a_stage_change_a_threshold_or_an_interval() {
        let mut throttle = FocusThrottle::new(10_000, 3);
        assert!(throttle.should_request(0, FocusCategory::Understand));
        assert!(!throttle.should_request(10, FocusCategory::Understand));
        assert!(!throttle.should_request(20, FocusCategory::Understand));
        assert!(throttle.should_request(30, FocusCategory::Understand));
        assert!(throttle.should_request(40, FocusCategory::Edit));
        assert!(!throttle.should_request(50, FocusCategory::Edit));

        let mut timed = FocusThrottle::new(1_000, 100);
        assert!(timed.should_request(0, FocusCategory::Command));
        assert!(!timed.should_request(100, FocusCategory::Command));
        assert!(timed.should_request(1_000, FocusCategory::Command));

        assert_eq!(
            focus_category(NarrativePhase::Running, NarrativeActionKind::Read),
            FocusCategory::Investigate
        );
        assert_eq!(
            focus_category(
                NarrativePhase::WaitingApproval,
                NarrativeActionKind::Command
            ),
            FocusCategory::Waiting
        );
        assert_eq!(
            focus_category(NarrativePhase::Running, NarrativeActionKind::Remote),
            FocusCategory::Remote
        );
    }

    #[test]
    fn the_machine_hands_the_narrator_the_open_segment() {
        let mut session = NarrativeMachine::new("claude:s", NarrativeLocale::Zh);
        session.on_record(&agi_protocol::Record {
            seq: 1,
            time: 1_000,
            turn: Some(1),
            step: None,
            kind: agi_protocol::RecordKind::UserMessage,
            text: Some("修 CI".into()),
            tool: None,
        });
        let input = session.narrator_input();
        assert_eq!(input.instruction, "修 CI");
        assert_eq!(input.locale, NarrativeLocale::Zh);
        assert_eq!(input.phase_line, "正在理解你的请求…");
        assert!(input.recent_actions.is_empty());
    }
    #[test]
    fn english_focus_prompt_uses_english_field_labels_and_empty_marker() {
        let en = input(
            NarrativeLocale::En,
            "fix the CI config",
            "Edited AppModel.swift",
            "checking logs next",
        );
        assert_eq!(focus_system(NarrativeLocale::En), "Write one short present-tense English sentence about the current goal. No quotes, no thinking, and do not repeat the last micro-action.");
        assert_eq!(
            focus_user(&en),
            "User instruction: fix the CI config\nRecent actions: Edited AppModel.swift\nAssistant aside: checking logs next\nCurrent focus: (empty)"
        );
        let empty = input(NarrativeLocale::En, "", "", "");
        assert_eq!(
            focus_user(&empty),
            "User instruction: (empty)\nRecent actions: (empty)\nAssistant aside: (empty)\nCurrent focus: (empty)"
        );
        let zh = input(NarrativeLocale::Zh, "修 CI", "", "");
        assert_eq!(
            focus_user(&zh),
            "用户指令：修 CI\n最近动作：（空）\n模型中途的话：（空）\n当前短句：（空）"
        );
    }

    #[test]
    fn clean_narrator_line_rejects_bare_verdicts_and_raw_json() {
        for raw in [
            "done",
            "\"stalled\"",
            "  needs_user  ",
            "waiting",
            "{\"state\":\"done\",\"summary\":\"已修复\"}",
            "[\"done\"]",
        ] {
            assert_eq!(clean_narrator_line(raw), None, "must reject {raw:?}");
        }
        assert_eq!(
            clean_narrator_line("正在修复 CI 配置").as_deref(),
            Some("正在修复 CI 配置")
        );
        assert_eq!(
            clean_narrator_line("Investigating the CI failure.").as_deref(),
            Some("Investigating the CI failure.")
        );
    }

    #[test]
    fn frozen_prompt_parity_fixtures_match_rust_rendering() {
        let raw = include_str!("../tests/fixtures/prompt_parity_fixtures.json");
        let doc: Value = serde_json::from_str(raw).unwrap();
        assert_eq!(doc["prompt_version"], "narrator.v2.1");
        let fixtures = doc["fixtures"].as_array().unwrap();
        assert_eq!(fixtures.len(), 24);
        for f in fixtures {
            let id = f["id"].as_str().unwrap();
            let task = f["task"].as_str().unwrap();
            let locale = match f["locale"].as_str().unwrap() {
                "zh" => NarrativeLocale::Zh,
                "en" => NarrativeLocale::En,
                other => panic!("bad locale {other}"),
            };
            let inp = &f["input"];
            let system = match task {
                "live_focus" => focus_system(locale),
                "gloss_command" => gloss_system(locale),
                "settle_turn" => settle_system(locale),
                other => panic!("bad task {other}"),
            };
            assert_eq!(
                system,
                f["system"].as_str().unwrap(),
                "system mismatch in {id}"
            );
            let user = if task == "gloss_command" {
                gloss_user(inp["raw_cmd"].as_str().unwrap_or(""), locale)
            } else {
                focus_user(&NarratorInput {
                    instruction: inp["instruction"].as_str().unwrap_or("").to_string(),
                    recent_actions: inp["recent_actions"].as_str().unwrap_or("").to_string(),
                    recent_aside: inp["recent_aside"].as_str().unwrap_or("").to_string(),
                    phase_line: inp["phase_line"].as_str().unwrap_or("").to_string(),
                    locale,
                    turn_facts: inp["turn_facts"].as_str().map(str::to_string),
                })
            };
            assert_eq!(user, f["user"].as_str().unwrap(), "user mismatch in {id}");
            let assistant = f["assistant_text"].as_str().unwrap();
            if task == "settle_turn" {
                let parsed = parse_settlement(assistant).expect("settle fixture must parse");
                let target = &f["target"];
                assert_eq!(parsed.verdict.as_str(), target["state"].as_str().unwrap());
                assert_eq!(parsed.summary, target["summary"].as_str().unwrap().trim());
            } else {
                assert_eq!(
                    clean_narrator_line(assistant).as_deref(),
                    Some(assistant.trim()),
                    "target mismatch in {id}"
                );
            }
        }
    }

    fn user_record(seq: i64, text: &str) -> agi_protocol::Record {
        agi_protocol::Record {
            seq,
            time: seq * 1_000,
            turn: Some(1),
            step: None,
            kind: agi_protocol::RecordKind::UserMessage,
            text: Some(text.to_string()),
            tool: None,
        }
    }

    fn assistant_record(seq: i64, text: &str) -> agi_protocol::Record {
        agi_protocol::Record {
            seq,
            time: seq * 1_000,
            turn: Some(1),
            step: None,
            kind: agi_protocol::RecordKind::AssistantMessage,
            text: Some(text.to_string()),
            tool: None,
        }
    }

    #[test]
    fn turn_facts_match_v21_and_legacy_prompts_stay_byte_identical() {
        assert_eq!(normalize_end_reason(" Error "), "error");
        assert_eq!(normalize_end_reason("Interrupted"), "aborted");
        assert_eq!(normalize_end_reason("cancelled"), "aborted");
        assert_eq!(normalize_end_reason("Canceled"), "aborted");
        for reason in ["completed", "", "open", "unknown", "failed"] {
            assert_eq!(normalize_end_reason(reason), "completed", "{reason}");
        }

        assert!(text_ends_with_question("要我继续吗？"));
        assert!(text_ends_with_question("continue? ）\""));
        assert!(text_ends_with_question("  really? 】 "));
        assert!(text_ends_with_question("ok?`"));
        assert!(!text_ends_with_question("done."));
        assert!(!text_ends_with_question("   "));

        let zh_done = TurnFacts {
            end_reason: "completed".into(),
            has_final_reply: true,
            pending_bg: false,
            failed_tools: 0,
            asked_tool: false,
            ends_with_question: false,
        };
        assert_eq!(
            format_turn_facts(NarrativeLocale::Zh, &zh_done),
            "结束原因=completed · 有最终回复=是 · 后台待续=否 · 工具失败=0 · 用过提问工具=否 · 结尾问句=否"
        );
        let en_aborted = TurnFacts {
            end_reason: "Interrupted".into(),
            has_final_reply: false,
            pending_bg: false,
            failed_tools: 1,
            asked_tool: false,
            ends_with_question: false,
        };
        let en_line = format_turn_facts(NarrativeLocale::En, &en_aborted);
        assert_eq!(
            en_line,
            "end=aborted · final_reply=no · pending_bg=no · failed_tools=1 · asked_tool=no · ends_question=no"
        );
        assert!(!en_line.ends_with(' '));

        let asked = crate::Facts {
            tools: "Ask_Question".into(),
            reason: "completed".into(),
            ..crate::Facts::default()
        };
        assert!(TurnFacts::from_runtime(Some(&asked), "", false, 0).asked_tool);
        let counted = crate::Facts {
            reason: "error".into(),
            reply_count: 2,
            failures: vec!["bash".into()],
            ..crate::Facts::default()
        };
        let from_counts = TurnFacts::from_runtime(Some(&counted), "  ", false, 3);
        assert!(from_counts.has_final_reply);
        assert_eq!(from_counts.end_reason, "error");
        assert_eq!(from_counts.failed_tools, 3);
        assert_eq!(
            TurnFacts::from_runtime(
                Some(&crate::Facts {
                    failures: vec!["a".into(), "b".into()],
                    ..crate::Facts::default()
                }),
                "",
                false,
                1,
            )
            .failed_tools,
            2
        );

        let mut with_facts = input(NarrativeLocale::Zh, "修 CI", "", "已修好。");
        with_facts.turn_facts = Some(format_turn_facts(NarrativeLocale::Zh, &zh_done));
        let bare = input(NarrativeLocale::Zh, "修 CI", "", "已修好。");
        assert!(focus_user(&with_facts).ends_with(&format!(
            "\n轮次事实：{}",
            with_facts.turn_facts.as_deref().unwrap()
        )));
        assert_eq!(
            focus_user(&prompt_input(&with_facts, false)),
            focus_user(&bare)
        );
        assert!(focus_user(&prompt_input(&with_facts, true)).contains("轮次事实："));
        with_facts.turn_facts = Some("   ".into());
        assert_eq!(focus_user(&with_facts), focus_user(&bare));
        assert_eq!(rule_verdict(&with_facts), rule_verdict(&bare));
        assert_eq!(rule_summary(&with_facts), rule_summary(&bare));

        let mut machine = NarrativeMachine::new("aside", NarrativeLocale::Zh);
        machine.on_record(&user_record(1, "修 CI"));
        for seq in 2..10 {
            let mut text = "甲".repeat(200);
            text.push_str(&format!("{seq:04}"));
            machine.on_record(&assistant_record(seq, &text));
        }
        let aside = machine.narrator_input().recent_aside;
        assert!(aside.chars().count() > 800, "{}", aside.chars().count());
        assert!(aside.chars().count() <= 1200, "{}", aside.chars().count());
        assert!(aside.contains("0009"), "{aside}");
        assert!(machine.narrator_input().turn_facts.is_none());
    }
}
