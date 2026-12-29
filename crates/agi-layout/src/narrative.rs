//! Fast-path narrative for one session.
//!
//! The machine turns the engine-neutral record stream into the phone's process
//! row: present/past sentences, groups, thinking gaps, steer splits and
//! cross-turn wake-ups. It does not call a model. A narrator may later replace
//! [`TurnNarrativeSegment::focus`] via [`NarrativeMachine::apply_focus`], or
//! gloss a command whose [`NarrativeAction::needs_gloss`] flag is set.

use std::collections::HashMap;

use agi_protocol::domain::InteractionKind;
use agi_protocol::{
    DelegationProvenance, DelegationTarget, NarrativeAction, NarrativeActionKind,
    NarrativeActionStatus, NarrativeActiveAnswer, NarrativeAnswerEvent, NarrativeLocale,
    NarrativePhase, NarrativeThinking, NarrativeUpdateEvent, Record, RecordKind,
    SessionNarrativeSnapshot, ToolInfo, TurnNarrativeSegment,
};
use serde_json::Value;

use crate::State;

/// One thing the kernel should push after a machine step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NarrativeEvent {
    Update(Box<NarrativeUpdateEvent>),
    Answer(NarrativeAnswerEvent),
}

/// A shell command after the fast path has phrased it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandPhrase {
    pub present: String,
    pub past: String,
    /// Builds, tests and unknown pipelines keep their own timer.
    pub long_running: bool,
    /// The phrase is only a truncation; a narrator may replace it.
    pub needs_gloss: bool,
}

/// Facts the narrator is allowed to see. Built by [`NarrativeMachine::narrator_parts`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NarratorParts {
    pub instruction: String,
    pub recent_actions: String,
    pub recent_aside: String,
    pub phase_line: String,
    pub locale: NarrativeLocale,
}

#[derive(Debug, Clone, Copy)]
struct Loc {
    seg: usize,
    top: usize,
    child: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    Read,
    Write,
    Edit,
    Search,
    Command,
    Subagent,
    Remote,
    Browser,
    Tool,
}

/// Per-session narrative reducer. Pure aside from the records it is fed.
#[derive(Debug, Clone)]
pub struct NarrativeMachine {
    session_id: String,
    locale: NarrativeLocale,
    provenance: Option<DelegationProvenance>,
    revision: u64,
    segments: Vec<TurnNarrativeSegment>,
    turn: Option<u32>,
    seg_turn: Option<u32>,
    seg_in_turn: u32,
    action_seq: u64,
    now: i64,
    instruction: String,
    aside: String,
    /// Assistant text for the open answer, keyed by record seq so a same-seq
    /// body replacement overwrites one part instead of concatenating it.
    provisional_parts: Vec<(i64, String)>,
    /// Seqs that built the latest segment's answer.
    last_answer_seqs: Vec<i64>,
    last_answer_turn: Option<u32>,
    active_answer: Option<NarrativeActiveAnswer>,
    answer_finalized: bool,
    /// A user message has arrived since the last turn boundary.
    user_since_boundary: bool,
    /// Settlement said a subagent or background job is still out.
    force_pending: bool,
    interaction: Option<InteractionKind>,
    /// The open segment has seen [`InteractionKind::Question`]. Cleared by
    /// [`Self::open_segment`].
    had_question: bool,
    calls: HashMap<String, Loc>,
    open_computer: Option<Loc>,
}

impl NarrativeMachine {
    /// A machine for one session, speaking `locale` for every generated line.
    pub fn new(session_id: impl Into<String>, locale: NarrativeLocale) -> Self {
        Self {
            session_id: session_id.into(),
            locale,
            provenance: None,
            revision: 0,
            segments: Vec::new(),
            turn: None,
            seg_turn: None,
            seg_in_turn: 0,
            action_seq: 0,
            now: 0,
            instruction: String::new(),
            aside: String::new(),
            provisional_parts: Vec::new(),
            last_answer_seqs: Vec::new(),
            last_answer_turn: None,
            active_answer: None,
            answer_finalized: false,
            user_since_boundary: false,
            force_pending: false,
            interaction: None,
            had_question: false,
            calls: HashMap::new(),
            open_computer: None,
        }
    }

    /// Attach portal provenance. Later updates carry it; nothing is emitted yet.
    pub fn with_provenance(mut self, provenance: DelegationProvenance) -> Self {
        self.provenance = Some(provenance);
        self
    }

    pub fn locale(&self) -> NarrativeLocale {
        self.locale
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// The reconnect / history snapshot.
    pub fn snapshot(&self) -> SessionNarrativeSnapshot {
        SessionNarrativeSnapshot {
            session_id: self.session_id.clone(),
            revision: self.revision,
            segments: self.segments.clone(),
            active_answer: self.active_answer.clone(),
            provenance: self.provenance.clone(),
        }
    }

    pub(crate) fn narrator_parts(&self) -> NarratorParts {
        let seg = self.segments.last();
        NarratorParts {
            instruction: self.instruction.clone(),
            recent_actions: seg.map(|s| actions_brief(&s.items)).unwrap_or_default(),
            recent_aside: self.aside.clone(),
            phase_line: seg.map(|s| s.focus.clone()).unwrap_or_default(),
            locale: self.locale,
        }
    }

    /// Whether the open segment has seen a question interaction.
    pub fn had_question_interaction(&self) -> bool {
        self.had_question
    }

    /// Failed micro-actions in the latest segment. A group counts its failed
    /// children, not the rolled-up parent row.
    pub fn failed_action_count(&self) -> usize {
        self.segments
            .last()
            .map(|segment| count_failed_actions(&segment.items))
            .unwrap_or(0)
    }

    /// [`Self::narrator_input`] plus the `narrative.v2.1` turn-facts line.
    pub fn settle_input(&self, facts: Option<&crate::Facts>) -> crate::NarratorInput {
        let mut input = self.narrator_input();
        let turn_facts = crate::narrator::TurnFacts::from_runtime(
            facts,
            &input.recent_aside,
            self.had_question_interaction(),
            self.failed_action_count(),
        );
        input.turn_facts = Some(crate::narrator::format_turn_facts(self.locale, &turn_facts));
        input
    }

    /// Feed one engine record.
    pub fn on_record(&mut self, record: &Record) -> Vec<NarrativeEvent> {
        self.now = record.time;
        if let Some(turn) = record.turn {
            self.turn = Some(turn);
        }
        match record.kind {
            RecordKind::UserMessage => self.on_user(record),
            RecordKind::TurnStart => self.on_turn_start(record),
            RecordKind::TurnEnd => self.on_turn_end(record),
            RecordKind::ToolCall => self.on_tool_call(record),
            RecordKind::ToolResult => self.on_tool_result(record),
            RecordKind::AssistantMessage => self.on_assistant(record),
            RecordKind::Step | RecordKind::Notice => Vec::new(),
        }
    }

    /// The agent is blocked on an approval or a question.
    pub fn on_interaction_requested(
        &mut self,
        kind: InteractionKind,
        detail: Option<&str>,
    ) -> Vec<NarrativeEvent> {
        let idx = self.ensure_open(self.now, None);
        self.interaction = Some(kind);
        if kind == InteractionKind::Question {
            self.had_question = true;
        }
        let phase = match kind {
            InteractionKind::Approval => NarrativePhase::WaitingApproval,
            InteractionKind::Question => NarrativePhase::WaitingUser,
        };
        if let Some(seg) = self.segments.get_mut(idx) {
            seg.phase = phase;
            seg.focus = waiting_focus(self.locale, kind, detail);
        }
        self.stop_thinking(idx, self.now);
        let mut events = self.emit(idx);
        if matches!(kind, InteractionKind::Question) {
            if let Some(answer) = self.take_answer(false) {
                events.push(answer);
            }
        }
        events
    }

    /// The operator answered, or the request was withdrawn.
    pub fn on_interaction_resolved(&mut self) -> Vec<NarrativeEvent> {
        self.interaction = None;
        let Some(idx) = self.open_index() else {
            return Vec::new();
        };
        let waiting = matches!(
            self.segments[idx].phase,
            NarrativePhase::WaitingApproval | NarrativePhase::WaitingUser
        );
        if !waiting {
            return Vec::new();
        }
        self.segments[idx].phase = NarrativePhase::Running;
        // Clear the waiting line as soon as the answer resolves: the settle
        // prompt reads this focus, and a stale “Waiting for your …” line makes
        // the rule narrator judge the finished turn as NeedsUser even though
        // the tool completed normally.
        self.segments[idx].focus = self.segments[idx]
            .items
            .last()
            .map(|item| item.present_text.clone())
            .filter(|text| !text.trim().is_empty())
            .unwrap_or_else(|| understanding(self.locale));
        self.sync_thinking(self.now);
        self.emit(idx)
    }

    /// Bind a tool call to an AGI Mizar Remote delegation.
    ///
    /// Remote rows are never folded into a group. If the call had already been
    /// grouped, it is lifted back out.
    pub fn on_remote_delegation(
        &mut self,
        call_id: &str,
        target: DelegationTarget,
    ) -> Vec<NarrativeEvent> {
        self.force_pending = true;
        let host = target.target_host_name.clone();
        let (present, past) = remote_phrases(self.locale, &host);
        if let Some(loc) = self.lift_call(call_id) {
            self.with_action_mut(loc, |action| {
                action.kind = NarrativeActionKind::Remote;
                action.long_running = true;
                action.needs_gloss = false;
                action.delegation = Some(target);
                action.target = Some(host);
                action.file_path = None;
                action.present_text = present;
                action.past_text = past;
            });
            self.note_running_phase(loc.seg);
            self.sync_thinking(self.now);
            return self.emit(loc.seg);
        }
        let idx = self.ensure_open(self.now, None);
        self.note_running_phase(idx);
        let action = NarrativeAction {
            id: self.alloc_id(),
            kind: NarrativeActionKind::Remote,
            status: NarrativeActionStatus::Running,
            present_text: present,
            past_text: past,
            target: Some(host),
            file_path: None,
            file_ext: None,
            line_range: None,
            added_lines: None,
            deleted_lines: None,
            started_at: self.now,
            ended_at: None,
            long_running: true,
            delegation: Some(target),
            children: Vec::new(),
            needs_gloss: false,
        };
        let call = if call_id.is_empty() {
            None
        } else {
            Some(call_id.to_string())
        };
        self.push_action(idx, action, call);
        self.sync_thinking(self.now);
        self.emit(idx)
    }

    /// One Computer Use step. Browsers use [`NarrativeActionKind::Browser`].
    pub fn on_computer_use_action(
        &mut self,
        app_name: &str,
        summary: &str,
        done: bool,
        failed: bool,
    ) -> Vec<NarrativeEvent> {
        let app = app_name.trim();
        let app = if app.is_empty() { "App" } else { app };
        let browser = is_browser(app);
        let present = computer_present(self.locale, app, summary);
        let past = computer_past(self.locale, app, browser, failed);
        let (status, ended) = match (done, failed) {
            (_, true) => (NarrativeActionStatus::Failed, Some(self.now)),
            (true, false) => (NarrativeActionStatus::Done, Some(self.now)),
            (false, false) => (NarrativeActionStatus::Running, None),
        };
        if let Some(loc) = self.open_computer {
            let same = self
                .action_ref(loc)
                .and_then(|action| action.target.clone())
                .as_deref()
                == Some(app);
            let running = self
                .action_ref(loc)
                .is_some_and(|action| action.status == NarrativeActionStatus::Running);
            if same && running {
                self.with_action_mut(loc, |action| {
                    action.status = status;
                    action.ended_at = ended;
                    action.present_text = present;
                    action.past_text = past;
                });
                self.refresh_group_at(loc);
                if status != NarrativeActionStatus::Running {
                    self.open_computer = None;
                }
                self.sync_thinking(self.now);
                return self.emit(loc.seg);
            }
        }
        let idx = self.ensure_open(self.now, None);
        self.note_running_phase(idx);
        let action = NarrativeAction {
            id: self.alloc_id(),
            kind: if browser {
                NarrativeActionKind::Browser
            } else {
                NarrativeActionKind::Tool
            },
            status,
            present_text: present,
            past_text: past,
            target: Some(app.to_string()),
            file_path: None,
            file_ext: None,
            line_range: None,
            added_lines: None,
            deleted_lines: None,
            started_at: self.now,
            ended_at: ended,
            long_running: false,
            delegation: None,
            children: Vec::new(),
            needs_gloss: false,
        };
        let loc = self.push_action(idx, action, None);
        if status == NarrativeActionStatus::Running {
            self.open_computer = Some(loc);
        }
        self.sync_thinking(self.now);
        self.emit(idx)
    }

    /// Close or hold the current segment from the layout verdict.
    ///
    /// `summary_override` wins over the rule sentence. While `has_pending_work`
    /// is set, or a remote/subagent/long task is still running, the segment
    /// stays `running` and no final answer is emitted.
    pub fn on_turn_settled(
        &mut self,
        verdict: State,
        summary_override: Option<&str>,
        has_pending_work: bool,
    ) -> Vec<NarrativeEvent> {
        let Some(idx) = self.segments.len().checked_sub(1) else {
            return Vec::new();
        };
        match verdict {
            State::Waiting => {
                self.force_pending = true;
                self.mark_running(idx);
                self.emit(idx)
            }
            State::Done | State::NeedsUser | State::Stalled
                if has_pending_work || self.has_open_suspension() =>
            {
                self.force_pending = true;
                self.mark_running(idx);
                self.emit(idx)
            }
            State::Done => {
                self.force_pending = false;
                self.finish(idx, NarrativePhase::Completed, summary_override);
                let mut events = self.emit(idx);
                if let Some(answer) = self.take_answer(true) {
                    events.push(answer);
                }
                events
            }
            State::NeedsUser => {
                self.force_pending = false;
                if let Some(seg) = self.segments.get_mut(idx) {
                    seg.phase = NarrativePhase::WaitingUser;
                    seg.focus = waiting_focus(self.locale, InteractionKind::Question, None);
                }
                self.stop_thinking(idx, self.now);
                let mut events = self.emit(idx);
                if let Some(answer) = self.take_answer(false) {
                    events.push(answer);
                }
                events
            }
            State::Stalled => {
                self.force_pending = false;
                self.finish(idx, NarrativePhase::Stalled, summary_override);
                self.emit(idx)
            }
        }
    }

    /// Replace one segment's macro line. Empty text is ignored.
    pub fn apply_focus(&mut self, segment_id: &str, focus: &str) -> Vec<NarrativeEvent> {
        let focus = focus.trim();
        if focus.is_empty() {
            return Vec::new();
        }
        let Some(idx) = self
            .segments
            .iter()
            .position(|seg| seg.segment_id == segment_id)
        else {
            return Vec::new();
        };
        if self.segments[idx].focus == focus {
            return Vec::new();
        }
        self.segments[idx].focus = focus.to_string();
        self.emit(idx)
    }

    /// Apply an engine same-seq body replacement to the answer the phone shows.
    ///
    /// `ReplacedBody` is not a new append, so [`Self::on_record`] never sees it.
    /// A second assistant body with the same `seq` overwrites that part. Before
    /// the segment settles, the growing body is pushed as a non-final answer,
    /// including the first time any answer is on screen. After it settles, the
    /// final answer is replaced and pushed again.
    pub fn on_replaced_record(&mut self, record: &Record) -> Vec<NarrativeEvent> {
        if record.kind != RecordKind::AssistantMessage {
            return Vec::new();
        }
        let Some(text) = record
            .text
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
        else {
            return Vec::new();
        };
        if !self.answer_finalized {
            let known = self
                .provisional_parts
                .iter()
                .any(|(seq, _)| *seq == record.seq);
            if !known && !self.latest_segment_owns(record) {
                return Vec::new();
            }
            self.note_aside(text, true);
            if known {
                self.replace_provisional(record.seq, text);
            } else if !self.answer_is_busy() {
                self.provisional_parts.push((record.seq, text.to_string()));
            } else {
                return Vec::new();
            }
            return self.refresh_nonfinal_answer();
        }
        if !self.latest_segment_owns(record) {
            return Vec::new();
        }
        self.note_aside(text, true);
        self.replace_final_part(record.seq, text);
        self.emit_final_answer()
    }

    /// Close live segments that the session record no longer supports.
    ///
    /// Historical rows that stayed `starting` or `running` after a later
    /// segment opened, and any row left open after the session itself stopped,
    /// are settled here. Missing anchors and a truncated final answer are
    /// repaired from `records` in the same pass. Nothing is written when the
    /// snapshot is already consistent.
    pub fn reconcile_idle(
        &mut self,
        session_running: bool,
        has_pending_interaction: bool,
        has_pending_work: bool,
        records: &[Record],
    ) -> bool {
        heal_narrative_state(
            &mut self.segments,
            &mut self.active_answer,
            session_running,
            has_pending_interaction,
            has_pending_work,
            records,
        )
    }

    fn on_user(&mut self, record: &Record) -> Vec<NarrativeEvent> {
        let mut events = Vec::new();
        if self.should_steer() {
            let idx = self.segments.len() - 1;
            self.freeze_steer(idx);
            events.extend(self.emit(idx));
            self.open_segment(record.turn.or(self.turn), Some(record.seq), record.time);
            events.extend(self.emit(self.segments.len() - 1));
        } else if self.open_index().is_none() {
            self.open_segment(record.turn.or(self.turn), Some(record.seq), record.time);
            events.extend(self.emit(self.segments.len() - 1));
        } else if let Some(idx) = self.open_index() {
            let seg = &mut self.segments[idx];
            if seg.items.is_empty() || seg.anchor_seq.is_none() {
                seg.anchor_seq = Some(record.seq);
            }
            if seg.turn.is_none() {
                seg.turn = record.turn;
            }
            events.extend(self.emit(idx));
        }
        self.instruction = record.text.clone().unwrap_or_default();
        self.user_since_boundary = true;
        events
    }

    fn on_turn_start(&mut self, record: &Record) -> Vec<NarrativeEvent> {
        let fresh_user = self.user_since_boundary;
        self.user_since_boundary = false;
        if let Some(turn) = record.turn {
            self.turn = Some(turn);
        }
        if !fresh_user && self.should_resume() {
            let idx = self.segments.len() - 1;
            if let Some(seg) = self.segments.get_mut(idx) {
                seg.ended_at = None;
                seg.phase = NarrativePhase::Running;
                if let Some(turn) = record.turn {
                    seg.turn = Some(turn);
                }
            }
            self.sync_thinking(record.time);
            return self.emit(idx);
        }
        if let Some(idx) = self.open_index() {
            if let Some(turn) = record.turn {
                if let Some(seg) = self.segments.get_mut(idx) {
                    seg.turn = Some(turn);
                }
            }
            return self.emit(idx);
        }
        Vec::new()
    }

    fn on_turn_end(&mut self, record: &Record) -> Vec<NarrativeEvent> {
        self.user_since_boundary = false;
        let reason = record.text.as_deref().unwrap_or("completed");
        let Some(idx) = self
            .open_index()
            .or_else(|| self.segments.len().checked_sub(1))
        else {
            return Vec::new();
        };
        if matches!(
            self.segments[idx].phase,
            NarrativePhase::Completed | NarrativePhase::Stalled
        ) {
            return Vec::new();
        }
        match reason {
            "error" | "failed" | "failure" => {
                self.force_pending = false;
                self.finish(idx, NarrativePhase::Stalled, None);
                self.emit(idx)
            }
            "aborted" | "interrupted" | "cancelled" | "canceled" => {
                self.force_pending = false;
                self.finish(idx, NarrativePhase::Interrupted, None);
                self.emit(idx)
            }
            _ => Vec::new(),
        }
    }

    fn on_tool_call(&mut self, record: &Record) -> Vec<NarrativeEvent> {
        let Some(tool) = record.tool.clone() else {
            return Vec::new();
        };
        let mut events = Vec::new();
        if let Some(idx) = self.open_index() {
            let has_text = !self.provisional_parts.is_empty()
                || self
                    .active_answer
                    .as_ref()
                    .is_some_and(|answer| !answer.text.trim().is_empty());
            if has_text && !self.segments[idx].items.is_empty() {
                self.finish(idx, NarrativePhase::Completed, None);
                events.extend(self.emit(idx));
                events.extend(self.emit_final_answer());
                self.open_segment(record.turn.or(self.turn), Some(record.seq), record.time);
            } else if has_text {
                if let Some(segment) = self.segments.get_mut(idx) {
                    segment.anchor_seq = Some(record.seq);
                }
                self.provisional_parts.clear();
                self.last_answer_seqs.clear();
                self.last_answer_turn = None;
                self.active_answer = None;
                self.answer_finalized = false;
            }
        }
        let idx = self.ensure_open(record.time, Some(record.seq));
        if let Some(turn) = record.turn {
            self.turn = Some(turn);
            if let Some(seg) = self.segments.get_mut(idx) {
                seg.turn = Some(turn);
            }
        }
        self.note_running_phase(idx);
        let id = self.alloc_id();
        let action = build_action(id, &tool, record.time, self.locale);
        if matches!(
            action.kind,
            NarrativeActionKind::Remote | NarrativeActionKind::Subagent
        ) {
            self.force_pending = true;
        }
        let call = if tool.call_id.is_empty() {
            None
        } else {
            Some(tool.call_id)
        };
        self.push_action(idx, action, call);
        self.sync_thinking(record.time);
        events.extend(self.emit(idx));
        events
    }

    fn on_tool_result(&mut self, record: &Record) -> Vec<NarrativeEvent> {
        let Some(tool) = record.tool.as_ref() else {
            return Vec::new();
        };
        let Some(loc) = self.loc_for_result(&tool.call_id) else {
            return Vec::new();
        };
        let status = outcome_of(tool.output.as_deref().unwrap_or(""));
        self.with_action_mut(loc, |action| {
            action.status = status;
            action.ended_at = Some(record.time);
        });
        self.refresh_group_at(loc);
        if self.open_computer.is_some_and(|open| {
            open.seg == loc.seg && open.top == loc.top && open.child == loc.child
        }) {
            self.open_computer = None;
        }
        self.sync_thinking(record.time);
        self.emit(loc.seg)
    }

    fn on_assistant(&mut self, record: &Record) -> Vec<NarrativeEvent> {
        let Some(text) = record
            .text
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
        else {
            return Vec::new();
        };
        let known = self
            .provisional_parts
            .iter()
            .any(|(seq, _)| *seq == record.seq);
        self.note_aside(text, known);
        if known {
            self.replace_provisional(record.seq, text);
            if self.answer_finalized || self.answer_is_busy() {
                return Vec::new();
            }
            return self.refresh_nonfinal_answer();
        }
        if self.answer_finalized || self.answer_is_busy() {
            return Vec::new();
        }
        self.provisional_parts.push((record.seq, text.to_string()));
        self.take_answer(false).into_iter().collect()
    }

    fn should_steer(&self) -> bool {
        let Some(seg) = self.segments.last() else {
            return false;
        };
        if seg.ended_at.is_some()
            || matches!(
                seg.phase,
                NarrativePhase::Completed | NarrativePhase::Stalled | NarrativePhase::Interrupted
            )
        {
            return false;
        }
        !seg.items.is_empty()
            || matches!(
                seg.phase,
                NarrativePhase::Running
                    | NarrativePhase::WaitingApproval
                    | NarrativePhase::WaitingUser
            )
    }

    fn should_resume(&self) -> bool {
        let Some(seg) = self.segments.last() else {
            return false;
        };
        if self.force_pending || self.has_open_suspension() {
            return true;
        }
        if matches!(
            seg.phase,
            NarrativePhase::Completed
                | NarrativePhase::Stalled
                | NarrativePhase::Interrupted
                | NarrativePhase::WaitingUser
                | NarrativePhase::WaitingApproval
        ) {
            return false;
        }
        true
    }

    fn freeze_steer(&mut self, idx: usize) {
        let locale = self.locale;
        let time = self.now;
        let Some(seg) = self.segments.get_mut(idx) else {
            return;
        };
        let summary = seg
            .summary
            .clone()
            .unwrap_or_else(|| steer_summary(locale, seg.items.len()));
        seg.summary = Some(summary.clone());
        seg.focus = summary;
        seg.ended_at = Some(time);
        seg.phase = NarrativePhase::Interrupted;
        if let Some(thinking) = seg.thinking.as_mut() {
            if thinking.active {
                if let Some(start) = thinking.started_at {
                    thinking.elapsed_ms = Some((time - start).max(0));
                }
                thinking.active = false;
            }
        }
    }

    fn finish(&mut self, idx: usize, phase: NarrativePhase, summary_override: Option<&str>) {
        let locale = self.locale;
        let instruction = self.instruction.clone();
        let time = self.now;
        let Some(seg) = self.segments.get_mut(idx) else {
            return;
        };
        let summary = summary_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| outcome_summary(locale, phase, &instruction, &seg.items));
        seg.phase = phase;
        seg.ended_at = Some(time);
        seg.summary = Some(summary.clone());
        seg.focus = summary;
        if let Some(thinking) = seg.thinking.as_mut() {
            if thinking.active {
                if let Some(start) = thinking.started_at {
                    thinking.elapsed_ms = Some((time - start).max(0));
                }
                thinking.active = false;
            }
        }
    }

    fn mark_running(&mut self, idx: usize) {
        if let Some(seg) = self.segments.get_mut(idx) {
            seg.ended_at = None;
            if !matches!(
                seg.phase,
                NarrativePhase::WaitingApproval | NarrativePhase::WaitingUser
            ) {
                seg.phase = NarrativePhase::Running;
            }
        }
        self.sync_thinking(self.now);
    }

    fn note_running_phase(&mut self, idx: usize) {
        if self.interaction.is_some() {
            return;
        }
        if let Some(seg) = self.segments.get_mut(idx) {
            if matches!(
                seg.phase,
                NarrativePhase::Starting
                    | NarrativePhase::WaitingApproval
                    | NarrativePhase::WaitingUser
            ) {
                seg.phase = NarrativePhase::Running;
            }
        }
    }

    fn take_answer(&mut self, final_: bool) -> Option<NarrativeEvent> {
        if (final_ && self.blocks_answer()) || (final_ && self.answer_finalized) {
            return None;
        }
        let built = self.provisional_text();
        let text = if built.is_empty() {
            self.active_answer
                .as_ref()
                .map(|answer| answer.text.clone())
                .unwrap_or_default()
        } else {
            built
        };
        if text.is_empty() {
            return None;
        }
        if !final_
            && self
                .active_answer
                .as_ref()
                .is_some_and(|answer| answer.text == text && !answer.final_)
        {
            return None;
        }
        let seg = self.segments.last()?;
        let segment_id = seg.segment_id.clone();
        let turn = seg.turn;
        self.publish_answer(segment_id, turn, text, final_)
            .into_iter()
            .next()
    }

    fn latest_segment_owns(&self, record: &Record) -> bool {
        let Some(seg) = self.segments.last() else {
            return false;
        };
        let same_turn = record.turn.is_some()
            && (record.turn == seg.turn || record.turn == self.last_answer_turn);
        same_turn
            || self.last_answer_seqs.contains(&record.seq)
            || seg.anchor_seq.is_some_and(|anchor| record.seq >= anchor)
    }

    fn answer_is_busy(&self) -> bool {
        self.open_index()
            .is_some_and(|idx| segment_has_running(&self.segments[idx]))
    }

    fn replace_provisional(&mut self, seq: i64, text: &str) {
        if let Some((_, part)) = self
            .provisional_parts
            .iter_mut()
            .find(|(part_seq, _)| *part_seq == seq)
        {
            *part = text.to_string();
        }
    }

    fn replace_final_part(&mut self, seq: i64, text: &str) {
        if let Some((_, part)) = self
            .provisional_parts
            .iter_mut()
            .find(|(part_seq, _)| *part_seq == seq)
        {
            *part = text.to_string();
        } else if self.provisional_parts.len() > 1 {
            self.provisional_parts.push((seq, text.to_string()));
        } else {
            self.provisional_parts.clear();
            self.provisional_parts.push((seq, text.to_string()));
        }
        if !self.last_answer_seqs.contains(&seq) {
            self.last_answer_seqs.push(seq);
        }
    }

    fn provisional_text(&self) -> String {
        self.provisional_parts
            .iter()
            .map(|(_, text)| text.as_str())
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn refresh_nonfinal_answer(&mut self) -> Vec<NarrativeEvent> {
        let text = self.provisional_text();
        if text.is_empty() {
            return Vec::new();
        }
        let Some(seg) = self.segments.last() else {
            return Vec::new();
        };
        if let Some(current) = &self.active_answer {
            if current.final_ || current.segment_id != seg.segment_id || current.text == text {
                return Vec::new();
            }
        }
        self.publish_answer(seg.segment_id.clone(), seg.turn, text, false)
    }

    fn emit_final_answer(&mut self) -> Vec<NarrativeEvent> {
        let text = self.provisional_text();
        let text = if text.is_empty() {
            self.active_answer
                .as_ref()
                .map(|answer| answer.text.clone())
                .unwrap_or_default()
        } else {
            text
        };
        if text.is_empty() {
            return Vec::new();
        }
        if self
            .active_answer
            .as_ref()
            .is_some_and(|answer| answer.final_ && answer.text == text)
        {
            return Vec::new();
        }
        let (segment_id, turn) = if let Some(answer) = &self.active_answer {
            (answer.segment_id.clone(), answer.turn)
        } else if let Some(seg) = self.segments.last() {
            (seg.segment_id.clone(), seg.turn)
        } else {
            return Vec::new();
        };
        self.publish_answer(segment_id, turn, text, true)
    }

    fn publish_answer(
        &mut self,
        segment_id: String,
        turn: Option<u32>,
        text: String,
        final_: bool,
    ) -> Vec<NarrativeEvent> {
        self.active_answer = Some(NarrativeActiveAnswer {
            segment_id: segment_id.clone(),
            turn,
            text: text.clone(),
            final_,
        });
        if !self.provisional_parts.is_empty() {
            self.last_answer_seqs = self.provisional_parts.iter().map(|(seq, _)| *seq).collect();
        }
        self.last_answer_turn = turn;
        if final_ {
            self.answer_finalized = true;
        }
        vec![NarrativeEvent::Answer(NarrativeAnswerEvent {
            session_id: self.session_id.clone(),
            segment_id,
            turn,
            delta: text,
            full: true,
            final_,
        })]
    }

    fn blocks_answer(&self) -> bool {
        self.force_pending || self.has_open_suspension()
    }

    fn has_open_suspension(&self) -> bool {
        self.segments.iter().any(|seg| {
            seg.items
                .iter()
                .any(|item| action_blocks(item) || item.children.iter().any(action_blocks))
        })
    }

    fn push_aside(&mut self, text: &str) {
        let clip = clip_chars(text, 240);
        if !self.aside.is_empty() {
            self.aside.push('\n');
        }
        self.aside.push_str(&clip);
        self.truncate_aside();
    }

    /// A same-seq replacement grows the previous aside line instead of appending
    /// the truncated body and the full body as two messages.
    fn note_aside(&mut self, text: &str, replacing: bool) {
        if !replacing {
            self.push_aside(text);
            return;
        }
        let clip = clip_chars(text, 240);
        let trimmed = self.aside.trim();
        if trimmed.is_empty() || text.starts_with(trimmed) {
            self.aside = clip;
            return;
        }
        if let Some((head, last)) = self.aside.rsplit_once('\n') {
            if !last.trim().is_empty() && text.starts_with(last.trim()) {
                self.aside = format!("{head}\n{clip}");
                self.truncate_aside();
                return;
            }
        }
        self.push_aside(text);
    }

    fn truncate_aside(&mut self) {
        // Same tail window as training `tail_clip(..., 1200)`.
        const ASIDE_TAIL_CHARS: usize = 1200;
        let count = self.aside.chars().count();
        if count > ASIDE_TAIL_CHARS {
            self.aside = self.aside.chars().skip(count - ASIDE_TAIL_CHARS).collect();
        }
    }

    fn open_segment(&mut self, turn: Option<u32>, anchor: Option<i64>, time: i64) {
        if self.seg_turn != turn {
            self.seg_turn = turn;
            self.seg_in_turn = 0;
        }
        let segment_id = format!("turn-{}-seg-{}", turn.unwrap_or(0), self.seg_in_turn);
        self.seg_in_turn += 1;
        self.provisional_parts.clear();
        self.last_answer_seqs.clear();
        self.last_answer_turn = None;
        self.aside.clear();
        self.had_question = false;
        self.answer_finalized = false;
        self.active_answer = None;
        self.segments.push(TurnNarrativeSegment {
            segment_id,
            turn,
            anchor_seq: anchor,
            phase: NarrativePhase::Starting,
            focus: understanding(self.locale),
            summary: None,
            started_at: time,
            ended_at: None,
            thinking: Some(NarrativeThinking {
                active: true,
                started_at: Some(time),
                elapsed_ms: None,
            }),
            items: Vec::new(),
        });
    }

    fn ensure_open(&mut self, time: i64, anchor_hint: Option<i64>) -> usize {
        if let Some(idx) = self.open_index() {
            return idx;
        }
        // A tool that runs after the previous segment settled must anchor on
        // that tool's seq. iOS places a segment on the turn whose order seq
        // window contains `anchor_seq`, so `None` floats to the last turn.
        let anchor = anchor_hint.or_else(|| self.segments.last().and_then(|seg| seg.anchor_seq));
        self.open_segment(self.turn, anchor, time);
        self.segments.len() - 1
    }

    fn open_index(&self) -> Option<usize> {
        let idx = self.segments.len().checked_sub(1)?;
        let seg = &self.segments[idx];
        if seg.ended_at.is_none()
            && !matches!(
                seg.phase,
                NarrativePhase::Completed | NarrativePhase::Stalled | NarrativePhase::Interrupted
            )
        {
            Some(idx)
        } else {
            None
        }
    }

    fn alloc_id(&mut self) -> String {
        self.action_seq += 1;
        format!("act-{}", self.action_seq)
    }

    fn emit(&mut self, idx: usize) -> Vec<NarrativeEvent> {
        let Some(segment) = self.segments.get(idx).cloned() else {
            return Vec::new();
        };
        self.revision = self.revision.saturating_add(1);
        vec![NarrativeEvent::Update(Box::new(NarrativeUpdateEvent {
            session_id: self.session_id.clone(),
            revision: self.revision,
            segment,
            provenance: self.provenance.clone(),
        }))]
    }

    fn push_action(&mut self, seg: usize, action: NarrativeAction, call_id: Option<String>) -> Loc {
        if !can_merge(&action) {
            return self.append_action(seg, action, call_id);
        }
        let target = action.target.clone().unwrap_or_default();
        if let Some(top) = self
            .find_running_target(seg, &target)
            .or_else(|| self.last_same_target(seg, &target))
        {
            return self.merge_into(seg, top, action, call_id);
        }
        self.append_action(seg, action, call_id)
    }

    fn append_action(
        &mut self,
        seg: usize,
        action: NarrativeAction,
        call_id: Option<String>,
    ) -> Loc {
        let top = self.segments[seg].items.len();
        self.segments[seg].items.push(action);
        let loc = Loc {
            seg,
            top,
            child: None,
        };
        if let Some(id) = call_id {
            self.calls.insert(id, loc);
        }
        loc
    }

    fn find_running_target(&self, seg: usize, target: &str) -> Option<usize> {
        let items = &self.segments.get(seg)?.items;
        items.iter().enumerate().rev().find_map(|(idx, item)| {
            let same = item.target.as_deref() == Some(target);
            let running = item.status == NarrativeActionStatus::Running
                || item
                    .children
                    .iter()
                    .any(|child| child.status == NarrativeActionStatus::Running);
            if same && running && can_merge(item) {
                Some(idx)
            } else {
                None
            }
        })
    }

    fn last_same_target(&self, seg: usize, target: &str) -> Option<usize> {
        let items = &self.segments.get(seg)?.items;
        let idx = items.len().checked_sub(1)?;
        let item = &items[idx];
        if item.target.as_deref() == Some(target) && can_merge(item) {
            Some(idx)
        } else {
            None
        }
    }

    fn merge_into(
        &mut self,
        seg: usize,
        top: usize,
        action: NarrativeAction,
        call_id: Option<String>,
    ) -> Loc {
        let locale = self.locale;
        if self.segments[seg].items[top].kind == NarrativeActionKind::Group {
            self.segments[seg].items[top].children.push(action);
            paint_group(&mut self.segments[seg].items[top], locale);
            let child = self.segments[seg].items[top].children.len() - 1;
            let loc = Loc {
                seg,
                top,
                child: Some(child),
            };
            if let Some(id) = call_id {
                self.calls.insert(id, loc);
            }
            return loc;
        }
        let old = self.segments[seg].items[top].clone();
        let mut group = NarrativeAction {
            id: self.alloc_id(),
            kind: NarrativeActionKind::Group,
            status: NarrativeActionStatus::Running,
            present_text: String::new(),
            past_text: String::new(),
            target: old.target.clone(),
            file_path: None,
            file_ext: old.file_ext.clone(),
            line_range: None,
            added_lines: None,
            deleted_lines: None,
            started_at: old.started_at,
            ended_at: None,
            long_running: false,
            delegation: None,
            children: vec![old, action],
            needs_gloss: false,
        };
        paint_group(&mut group, locale);
        self.segments[seg].items[top] = group;
        for loc in self.calls.values_mut() {
            if loc.seg == seg && loc.top == top && loc.child.is_none() {
                loc.child = Some(0);
            }
        }
        let loc = Loc {
            seg,
            top,
            child: Some(1),
        };
        if let Some(id) = call_id {
            self.calls.insert(id, loc);
        }
        loc
    }

    fn lift_call(&mut self, call_id: &str) -> Option<Loc> {
        let loc = *self.calls.get(call_id)?;
        let Some(child_idx) = loc.child else {
            return Some(loc);
        };
        let locale = self.locale;
        let lifted = {
            let group = self.segments.get_mut(loc.seg)?.items.get_mut(loc.top)?;
            if child_idx >= group.children.len() {
                return None;
            }
            group.children.remove(child_idx)
        };
        let seg = loc.seg;
        let top = loc.top;
        let siblings: Vec<(String, usize)> = self
            .calls
            .iter()
            .filter_map(|(id, other)| {
                if other.seg == seg && other.top == top {
                    other.child.map(|ci| (id.clone(), ci))
                } else {
                    None
                }
            })
            .collect();
        for (id, ci) in siblings {
            if let Some(other) = self.calls.get_mut(&id) {
                if ci == child_idx {
                    other.child = None;
                } else if ci > child_idx {
                    other.child = Some(ci - 1);
                }
            }
        }
        let remaining = self.segments[seg].items[top].children.len();
        if remaining == 0 {
            self.segments[seg].items.remove(top);
            for other in self.calls.values_mut() {
                if other.seg == seg && other.top > top {
                    other.top -= 1;
                }
            }
        } else if remaining == 1 {
            let only = self.segments[seg].items[top].children.remove(0);
            self.segments[seg].items[top] = only;
            for other in self.calls.values_mut() {
                if other.seg == seg && other.top == top {
                    other.child = None;
                }
            }
        } else {
            paint_group(&mut self.segments[seg].items[top], locale);
        }
        let new_top = self.segments[seg].items.len();
        self.segments[seg].items.push(lifted);
        let new_loc = Loc {
            seg,
            top: new_top,
            child: None,
        };
        self.calls.insert(call_id.to_string(), new_loc);
        Some(new_loc)
    }

    fn loc_for_result(&self, call_id: &str) -> Option<Loc> {
        if !call_id.is_empty() {
            if let Some(loc) = self.calls.get(call_id) {
                return Some(*loc);
            }
        }
        self.calls.values().copied().find(|loc| {
            self.action_ref(*loc)
                .is_some_and(|action| action.status == NarrativeActionStatus::Running)
        })
    }

    fn action_ref(&self, loc: Loc) -> Option<&NarrativeAction> {
        let item = self.segments.get(loc.seg)?.items.get(loc.top)?;
        if let Some(child) = loc.child {
            item.children.get(child)
        } else {
            Some(item)
        }
    }

    fn with_action_mut(&mut self, loc: Loc, f: impl FnOnce(&mut NarrativeAction)) {
        let Some(item) = self
            .segments
            .get_mut(loc.seg)
            .and_then(|seg| seg.items.get_mut(loc.top))
        else {
            return;
        };
        if let Some(child) = loc.child {
            if let Some(action) = item.children.get_mut(child) {
                f(action);
            }
        } else {
            f(item);
        }
    }

    fn refresh_group_at(&mut self, loc: Loc) {
        if loc.child.is_none() {
            return;
        }
        let locale = self.locale;
        if let Some(item) = self
            .segments
            .get_mut(loc.seg)
            .and_then(|seg| seg.items.get_mut(loc.top))
        {
            if item.kind == NarrativeActionKind::Group {
                paint_group(item, locale);
            }
        }
    }

    fn sync_thinking(&mut self, time: i64) {
        let Some(idx) = self.open_index() else {
            return;
        };
        let quiet = matches!(
            self.segments[idx].phase,
            NarrativePhase::Running | NarrativePhase::Starting
        ) && !segment_has_running(&self.segments[idx]);
        if quiet {
            self.start_thinking(idx, time);
        } else {
            self.stop_thinking(idx, time);
        }
    }

    fn start_thinking(&mut self, idx: usize, time: i64) {
        let Some(seg) = self.segments.get_mut(idx) else {
            return;
        };
        match seg.thinking.as_mut() {
            Some(thinking) if thinking.active => {}
            Some(thinking) => {
                thinking.active = true;
                thinking.started_at = Some(time);
                thinking.elapsed_ms = None;
            }
            None => {
                seg.thinking = Some(NarrativeThinking {
                    active: true,
                    started_at: Some(time),
                    elapsed_ms: None,
                });
            }
        }
    }

    fn stop_thinking(&mut self, idx: usize, time: i64) {
        let Some(thinking) = self
            .segments
            .get_mut(idx)
            .and_then(|seg| seg.thinking.as_mut())
        else {
            return;
        };
        if !thinking.active {
            return;
        }
        if let Some(start) = thinking.started_at {
            thinking.elapsed_ms = Some((time - start).max(0));
        }
        thinking.active = false;
    }
}

fn can_merge(action: &NarrativeAction) -> bool {
    action.target.is_some()
        && !matches!(
            action.kind,
            NarrativeActionKind::Remote | NarrativeActionKind::Subagent
        )
}

fn action_blocks(action: &NarrativeAction) -> bool {
    action.status == NarrativeActionStatus::Running
        && (action.long_running
            || matches!(
                action.kind,
                NarrativeActionKind::Remote | NarrativeActionKind::Subagent
            ))
}

fn segment_has_running(seg: &TurnNarrativeSegment) -> bool {
    fn sync_running(action: &NarrativeAction) -> bool {
        (action.status == NarrativeActionStatus::Running && !action_blocks(action))
            || action.children.iter().any(sync_running)
    }
    seg.items.iter().any(sync_running)
}

fn actions_brief(items: &[NarrativeAction]) -> String {
    items
        .iter()
        .take(8)
        .map(|item| {
            if item.status == NarrativeActionStatus::Running {
                item.present_text.clone()
            } else {
                item.past_text.clone()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn understanding(locale: NarrativeLocale) -> String {
    match locale {
        NarrativeLocale::Zh => "正在理解你的请求…".to_string(),
        NarrativeLocale::En => "Understanding your request…".to_string(),
    }
}

fn count_failed_actions(items: &[NarrativeAction]) -> usize {
    items
        .iter()
        .map(|item| {
            if item.children.is_empty() {
                usize::from(item.status == NarrativeActionStatus::Failed)
            } else {
                count_failed_actions(&item.children)
            }
        })
        .sum()
}

fn waiting_focus(locale: NarrativeLocale, kind: InteractionKind, detail: Option<&str>) -> String {
    let detail = detail
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(|text| clip_chars(text, 36));
    match (locale, kind, detail) {
        (NarrativeLocale::Zh, InteractionKind::Approval, None) => "正在等待你的操作确认".into(),
        (NarrativeLocale::Zh, InteractionKind::Question, None) => "正在等待你的回答".into(),
        (NarrativeLocale::Zh, InteractionKind::Approval, Some(text)) => {
            format!("正在等待你的操作确认：{text}")
        }
        (NarrativeLocale::Zh, InteractionKind::Question, Some(text)) => {
            format!("正在等待你的回答：{text}")
        }
        (NarrativeLocale::En, InteractionKind::Approval, None) => {
            "Waiting for your confirmation".into()
        }
        (NarrativeLocale::En, InteractionKind::Question, None) => "Waiting for your answer".into(),
        (NarrativeLocale::En, InteractionKind::Approval, Some(text)) => {
            format!("Waiting for your confirmation: {text}")
        }
        (NarrativeLocale::En, InteractionKind::Question, Some(text)) => {
            format!("Waiting for your answer: {text}")
        }
    }
}

fn steer_summary(locale: NarrativeLocale, count: usize) -> String {
    match (locale, count) {
        (NarrativeLocale::Zh, 0) => "已暂停，准备按你的新指令继续".into(),
        (NarrativeLocale::Zh, n) => format!("已先处理 {n} 项操作，等待你的新指令"),
        (NarrativeLocale::En, 0) => "Paused for your new instruction".into(),
        (NarrativeLocale::En, n) => format!("Paused after {n} actions for your new instruction"),
    }
}

fn outcome_summary(
    locale: NarrativeLocale,
    phase: NarrativePhase,
    instruction: &str,
    items: &[NarrativeAction],
) -> String {
    match phase {
        NarrativePhase::Interrupted if items.is_empty() => match locale {
            NarrativeLocale::Zh => "已中止：尚未完成当前任务".into(),
            NarrativeLocale::En => "Stopped before the task finished".into(),
        },
        NarrativePhase::Interrupted => match locale {
            NarrativeLocale::Zh => "已中止：已完成部分操作，尚未收尾".into(),
            NarrativeLocale::En => "Stopped after partial progress".into(),
        },
        NarrativePhase::Stalled => match locale {
            NarrativeLocale::Zh => "已停下：任务没有完成".into(),
            NarrativeLocale::En => "Stopped: the task did not finish".into(),
        },
        _ => success_summary(locale, instruction, items),
    }
}

fn success_summary(
    locale: NarrativeLocale,
    instruction: &str,
    items: &[NarrativeAction],
) -> String {
    let flat = flatten(items);
    let edited = unique_targets(&flat, |action| {
        matches!(
            action.kind,
            NarrativeActionKind::Write | NarrativeActionKind::Edit
        )
    });
    if !edited.is_empty() {
        let names = join_names(locale, &edited);
        return match locale {
            NarrativeLocale::Zh => format!("已更新 {names}"),
            NarrativeLocale::En => format!("Updated {names}"),
        };
    }
    let reads = unique_targets(&flat, |action| action.kind == NarrativeActionKind::Read);
    if !reads.is_empty() {
        let names = join_names(locale, &reads);
        return match locale {
            NarrativeLocale::Zh => format!("已查看 {names}"),
            NarrativeLocale::En => format!("Reviewed {names}"),
        };
    }
    if flat
        .iter()
        .any(|action| action.kind == NarrativeActionKind::Remote)
    {
        return match locale {
            NarrativeLocale::Zh => "已完成远端委派".into(),
            NarrativeLocale::En => "Finished the remote delegation".into(),
        };
    }
    if flat
        .iter()
        .any(|action| action.kind == NarrativeActionKind::Command)
    {
        return match locale {
            NarrativeLocale::Zh => "已完成相关命令".into(),
            NarrativeLocale::En => "Finished the requested commands".into(),
        };
    }
    let instruction = clip_chars(instruction.trim(), 32);
    if instruction.is_empty() {
        match locale {
            NarrativeLocale::Zh => "已完成你的请求".into(),
            NarrativeLocale::En => "Finished your request".into(),
        }
    } else {
        match locale {
            NarrativeLocale::Zh => format!("已完成：{instruction}"),
            NarrativeLocale::En => format!("Finished: {instruction}"),
        }
    }
}

fn flatten(items: &[NarrativeAction]) -> Vec<&NarrativeAction> {
    let mut out = Vec::new();
    for item in items {
        if item.kind == NarrativeActionKind::Group {
            out.extend(item.children.iter());
        } else {
            out.push(item);
        }
    }
    out
}

fn unique_targets(
    items: &[&NarrativeAction],
    pred: impl Fn(&NarrativeAction) -> bool,
) -> Vec<String> {
    let mut names = Vec::new();
    for action in items {
        if !pred(action) {
            continue;
        }
        let Some(target) = action.target.clone() else {
            continue;
        };
        if !names.contains(&target) {
            names.push(target);
        }
    }
    names
}

fn join_names(locale: NarrativeLocale, names: &[String]) -> String {
    let shown: Vec<&str> = names.iter().take(2).map(String::as_str).collect();
    match locale {
        NarrativeLocale::Zh => shown.join("、"),
        NarrativeLocale::En => shown.join(", "),
    }
}

fn remote_phrases(locale: NarrativeLocale, host: &str) -> (String, String) {
    let host = host.trim();
    if host.is_empty() {
        return match locale {
            NarrativeLocale::Zh => (
                "正在通过 AGI Mizar Remote 委派任务".into(),
                "已完成远端委派".into(),
            ),
            NarrativeLocale::En => (
                "Delegating through AGI Mizar Remote".into(),
                "Finished the remote delegation".into(),
            ),
        };
    }
    match locale {
        NarrativeLocale::Zh => (
            format!("正在通过 AGI Mizar Remote 委派 {host} 执行任务"),
            format!("已完成 {host} 远端任务"),
        ),
        NarrativeLocale::En => (
            format!("Delegating to {host} through AGI Mizar Remote"),
            format!("Finished the remote task on {host}"),
        ),
    }
}

fn computer_present(locale: NarrativeLocale, app: &str, summary: &str) -> String {
    let summary = summary.trim();
    let phrase = if summary.is_empty() {
        app.to_string()
    } else if summary
        .to_ascii_lowercase()
        .contains(&app.to_ascii_lowercase())
    {
        summary.to_string()
    } else {
        format!("{app} {summary}")
    };
    match locale {
        NarrativeLocale::Zh => format!("正在操作 {phrase}"),
        NarrativeLocale::En => format!("Operating {phrase}"),
    }
}

fn computer_past(locale: NarrativeLocale, app: &str, browser: bool, failed: bool) -> String {
    match (locale, browser, failed) {
        (NarrativeLocale::Zh, true, false) => format!("已完成 {app} 页面操作"),
        (NarrativeLocale::Zh, false, false) => format!("已完成 {app} 操作"),
        (NarrativeLocale::Zh, _, true) => format!("未能完成 {app} 操作"),
        (NarrativeLocale::En, true, false) => format!("Finished the {app} page action"),
        (NarrativeLocale::En, false, false) => format!("Finished the {app} action"),
        (NarrativeLocale::En, _, true) => format!("Could not finish the {app} action"),
    }
}

fn is_browser(app: &str) -> bool {
    let name = app.to_ascii_lowercase();
    [
        "safari", "chrome", "firefox", "edge", "browser", "arc", "brave", "opera",
    ]
    .iter()
    .any(|needle| name.contains(needle))
}

fn build_action(
    id: String,
    tool: &ToolInfo,
    time: i64,
    locale: NarrativeLocale,
) -> NarrativeAction {
    let args = coerce_args(tool.arguments.as_deref().unwrap_or(""));
    let class = classify(&tool.name);
    let (
        kind,
        present,
        past,
        target,
        file_ext,
        line_range,
        added,
        deleted,
        long_running,
        needs_gloss,
    ) = phrase_action(class, &tool.name, &args, locale);
    NarrativeAction {
        id,
        kind,
        status: NarrativeActionStatus::Running,
        present_text: present,
        past_text: past,
        target,
        file_path: file_path_of(class, &args),
        file_ext,
        line_range,
        added_lines: added,
        deleted_lines: deleted,
        started_at: time,
        ended_at: None,
        long_running,
        delegation: None,
        children: Vec::new(),
        needs_gloss,
    }
}

const FILE_ARG_KEYS: &[&str] = &[
    "file_path",
    "filePath",
    "path",
    "file",
    "target_file",
    "targetFile",
];

fn file_path_of(class: Class, args: &Value) -> Option<String> {
    match class {
        Class::Read | Class::Write | Class::Edit => arg_str(args, FILE_ARG_KEYS)
            .map(normalize_file_path)
            .filter(|path| !path.is_empty()),
        Class::Search
        | Class::Command
        | Class::Subagent
        | Class::Remote
        | Class::Browser
        | Class::Tool => None,
    }
}

/// Trim surrounding whitespace and drop a leading `./`.
///
/// Relative paths such as `iOS/.../AppModel.swift` and absolute paths stay
/// otherwise unchanged, so the host can resolve them with `file.stat`.
fn normalize_file_path(path: &str) -> String {
    let mut rest = path.trim();
    while let Some(stripped) = rest.strip_prefix("./") {
        rest = stripped.trim_start();
    }
    rest.trim().to_string()
}

#[allow(clippy::type_complexity)]
fn phrase_action(
    class: Class,
    name: &str,
    args: &Value,
    locale: NarrativeLocale,
) -> (
    NarrativeActionKind,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<u32>,
    Option<u32>,
    bool,
    bool,
) {
    match class {
        Class::Read => {
            let path = arg_str(args, FILE_ARG_KEYS);
            let (file_name, ext) = path
                .map(file_parts)
                .unwrap_or_else(|| (name.to_string(), None));
            let range = line_range_of(args);
            let (present, past) = file_read_text(locale, &file_name, range.as_deref());
            (
                NarrativeActionKind::Read,
                present,
                past,
                Some(file_name),
                ext,
                range,
                None,
                None,
                false,
                false,
            )
        }
        Class::Write | Class::Edit => {
            let path = arg_str(args, FILE_ARG_KEYS);
            let (file_name, ext) = path
                .map(file_parts)
                .unwrap_or_else(|| (name.to_string(), None));
            let (added, deleted) = line_delta(args);
            let (present, past) = file_write_text(locale, &file_name, added, deleted);
            let kind = if class == Class::Write {
                NarrativeActionKind::Write
            } else {
                NarrativeActionKind::Edit
            };
            (
                kind,
                present,
                past,
                Some(file_name),
                ext,
                None,
                added,
                deleted,
                false,
                false,
            )
        }
        Class::Search => {
            let query =
                arg_str(args, &["pattern", "query", "glob", "regex", "search", "q"]).unwrap_or("");
            let path = arg_str(args, &["path", "file_path", "filePath", "cwd"]);
            let target = search_target(path, query);
            let (present, past) = search_text(locale, query);
            (
                NarrativeActionKind::Search,
                present,
                past,
                Some(target),
                None,
                None,
                None,
                None,
                false,
                false,
            )
        }
        Class::Command => {
            let raw = arg_str(args, &["command", "cmd", "script", "input"]).unwrap_or("");
            let raw = if raw.is_empty() {
                args.as_str().unwrap_or(name)
            } else {
                raw
            };
            let phrase = describe_command(raw, locale);
            (
                NarrativeActionKind::Command,
                phrase.present,
                phrase.past,
                Some(clip_chars(raw.trim(), 80)),
                None,
                None,
                None,
                None,
                phrase.long_running,
                phrase.needs_gloss,
            )
        }
        Class::Subagent => {
            let hint =
                arg_str(args, &["description", "prompt", "task", "title", "name"]).unwrap_or("");
            let (present, past) = subagent_text(locale, hint);
            let target = if hint.is_empty() {
                Some("subagent".to_string())
            } else {
                Some(clip_chars(hint, 48))
            };
            (
                NarrativeActionKind::Subagent,
                present,
                past,
                target,
                None,
                None,
                None,
                None,
                true,
                false,
            )
        }
        Class::Remote => {
            let host = arg_str(args, &["host", "target", "peer", "name"]).unwrap_or("");
            let (present, past) = remote_phrases(locale, host);
            (
                NarrativeActionKind::Remote,
                present,
                past,
                if host.is_empty() {
                    Some("remote".to_string())
                } else {
                    Some(host.to_string())
                },
                None,
                None,
                None,
                None,
                true,
                false,
            )
        }
        Class::Browser => {
            let app =
                arg_str(args, &["app", "application", "app_name", "appName"]).unwrap_or("Safari");
            let summary = arg_str(args, &["summary", "goal", "url", "action"]).unwrap_or("");
            (
                NarrativeActionKind::Browser,
                computer_present(locale, app, summary),
                computer_past(locale, app, true, false),
                Some(app.to_string()),
                None,
                None,
                None,
                None,
                false,
                false,
            )
        }
        Class::Tool => {
            let (present, past) = match locale {
                NarrativeLocale::Zh => (format!("正在调用 {name}"), format!("已调用 {name}")),
                NarrativeLocale::En => (format!("Calling {name}"), format!("Called {name}")),
            };
            (
                NarrativeActionKind::Tool,
                present,
                past,
                None,
                None,
                None,
                None,
                None,
                false,
                false,
            )
        }
    }
}

fn classify(name: &str) -> Class {
    let normalized = name.trim().to_ascii_lowercase().replace('-', "_");
    let base = normalized
        .rsplit(['.', '/', ':'])
        .next()
        .unwrap_or(normalized.as_str());
    let base = base.rsplit("__").next().unwrap_or(base);
    match base {
        "read" | "read_file" | "view_file" | "view" | "open_file" | "read_text"
        | "read_text_file" | "cat" => Class::Read,
        "write" | "write_file" | "create_file" | "new_file" => Class::Write,
        "edit" | "edit_file" | "apply_patch" | "strreplace" | "str_replace" | "search_replace"
        | "multiedit" | "multi_edit" | "notebook_edit" | "update_file" => Class::Edit,
        "grep" | "search" | "glob" | "find" | "rg" | "codebase_search" | "semantic_search"
        | "search_files" | "find_files" => Class::Search,
        "shell" | "bash" | "exec" | "run_command" | "run_terminal_cmd" | "terminal"
        | "powershell" | "execute_command" | "local_shell" => Class::Command,
        "task" | "subagent" | "spawn_agent" | "agent" | "delegate_subagent" => Class::Subagent,
        "browser" | "browser_action" | "computer" | "computer_use" => Class::Browser,
        other if other.contains("subagent") => Class::Subagent,
        other if other.contains("remote") => Class::Remote,
        _ => Class::Tool,
    }
}

fn file_read_text(locale: NarrativeLocale, name: &str, range: Option<&str>) -> (String, String) {
    let label = match range {
        Some(range) if !range.is_empty() => format!("{name} {range}"),
        _ => name.to_string(),
    };
    match locale {
        NarrativeLocale::Zh => (format!("正在分析 {label}"), format!("已分析 {label}")),
        NarrativeLocale::En => (format!("Analyzing {label}"), format!("Analyzed {label}")),
    }
}

fn file_write_text(
    locale: NarrativeLocale,
    name: &str,
    added: Option<u32>,
    deleted: Option<u32>,
) -> (String, String) {
    let suffix = match (added, deleted) {
        (Some(added), Some(deleted)) => format!(" +{added} -{deleted}"),
        _ => String::new(),
    };
    match locale {
        NarrativeLocale::Zh => (format!("正在修改 {name}"), format!("已写入 {name}{suffix}")),
        NarrativeLocale::En => (format!("Editing {name}"), format!("Wrote {name}{suffix}")),
    }
}

fn search_text(locale: NarrativeLocale, query: &str) -> (String, String) {
    let query = query.trim();
    let query = if query.is_empty() {
        match locale {
            NarrativeLocale::Zh => "代码".to_string(),
            NarrativeLocale::En => "the code".to_string(),
        }
    } else {
        clip_chars(query, 32)
    };
    match locale {
        NarrativeLocale::Zh => (format!("正在检索 {query}"), format!("已检索 {query}")),
        NarrativeLocale::En => (format!("Searching {query}"), format!("Searched {query}")),
    }
}

fn subagent_text(locale: NarrativeLocale, hint: &str) -> (String, String) {
    let hint = clip_chars(hint.trim(), 32);
    match (locale, hint.is_empty()) {
        (NarrativeLocale::Zh, true) => ("正在运行子代理".into(), "已完成子代理任务".into()),
        (NarrativeLocale::Zh, false) => (
            format!("正在运行子代理：{hint}"),
            format!("已完成子代理：{hint}"),
        ),
        (NarrativeLocale::En, true) => (
            "Running a subagent".into(),
            "Finished the subagent task".into(),
        ),
        (NarrativeLocale::En, false) => (
            format!("Running a subagent: {hint}"),
            format!("Finished the subagent: {hint}"),
        ),
    }
}

fn search_target(path: Option<&str>, query: &str) -> String {
    if let Some(path) = path {
        let base = basename(path);
        if !base.is_empty() && base != "." && base != "/" {
            return base;
        }
    }
    if query.trim().is_empty() {
        "search".to_string()
    } else {
        clip_chars(query.trim(), 48)
    }
}

/// Phrase a shell command in the session language.
///
/// Known project commands become a short human sentence. Anything piped,
/// chained or simply long is truncated, marked long-running, and flagged for
/// an optional narrator gloss.
pub fn describe_command(raw: &str, locale: NarrativeLocale) -> CommandPhrase {
    let core = normalize_command(raw);
    if core.is_empty() {
        return match locale {
            NarrativeLocale::Zh => CommandPhrase {
                present: "正在执行命令".into(),
                past: "已执行命令".into(),
                long_running: false,
                needs_gloss: false,
            },
            NarrativeLocale::En => CommandPhrase {
                present: "Running a command".into(),
                past: "Ran a command".into(),
                long_running: false,
                needs_gloss: false,
            },
        };
    }
    let lower = core.to_ascii_lowercase();
    if let Some(known) = known_command(&lower) {
        let (present, past) = match locale {
            NarrativeLocale::Zh => (known.0.to_string(), known.1.to_string()),
            NarrativeLocale::En => (known.2.to_string(), known.3.to_string()),
        };
        return CommandPhrase {
            present,
            past,
            long_running: known.4,
            needs_gloss: false,
        };
    }
    let complex = is_complex(&core);
    let shown = clip_chars(&compact_words(&core), 48);
    let (present, past) = match locale {
        NarrativeLocale::Zh => (format!("正在执行 {shown}"), format!("已执行 {shown}")),
        NarrativeLocale::En => (format!("Running {shown}"), format!("Ran {shown}")),
    };
    CommandPhrase {
        present,
        past,
        long_running: complex,
        needs_gloss: complex,
    }
}

fn known_command(
    lower: &str,
) -> Option<(&'static str, &'static str, &'static str, &'static str, bool)> {
    const TABLE: &[(&str, &str, &str, &str, &str, bool)] = &[
        (
            "git status",
            "正在查看工作区状态",
            "已查看工作区状态",
            "Checking the working tree",
            "Checked the working tree",
            false,
        ),
        (
            "git diff",
            "正在查看代码差异",
            "已查看代码差异",
            "Reviewing the diff",
            "Reviewed the diff",
            false,
        ),
        (
            "git log",
            "正在查看提交记录",
            "已查看提交记录",
            "Reading the commit history",
            "Read the commit history",
            false,
        ),
        (
            "git fetch",
            "正在获取远端更新",
            "已获取远端更新",
            "Fetching remote updates",
            "Fetched remote updates",
            false,
        ),
        (
            "git pull",
            "正在拉取远端更新",
            "已拉取远端更新",
            "Pulling remote updates",
            "Pulled remote updates",
            false,
        ),
        (
            "cargo test",
            "正在运行 Cargo 测试",
            "已运行 Cargo 测试",
            "Running Cargo tests",
            "Ran Cargo tests",
            true,
        ),
        (
            "cargo clippy",
            "正在运行 Clippy 检查",
            "已运行 Clippy 检查",
            "Running Clippy",
            "Ran Clippy",
            false,
        ),
        (
            "cargo build",
            "正在构建 Cargo 项目",
            "已构建 Cargo 项目",
            "Building the Cargo project",
            "Built the Cargo project",
            true,
        ),
        (
            "cargo fmt",
            "正在格式化 Rust 代码",
            "已格式化 Rust 代码",
            "Formatting Rust code",
            "Formatted Rust code",
            false,
        ),
        (
            "swift test",
            "正在运行 Swift 测试",
            "已运行 Swift 测试",
            "Running Swift tests",
            "Ran Swift tests",
            true,
        ),
        (
            "swift build",
            "正在构建 Swift 项目",
            "已构建 Swift 项目",
            "Building the Swift project",
            "Built the Swift project",
            true,
        ),
        (
            "xcodebuild",
            "正在执行 Xcode 构建",
            "已执行 Xcode 构建",
            "Running the Xcode build",
            "Ran the Xcode build",
            true,
        ),
        (
            "npm test",
            "正在运行测试",
            "已运行测试",
            "Running tests",
            "Ran tests",
            true,
        ),
        (
            "npm run test",
            "正在运行测试",
            "已运行测试",
            "Running tests",
            "Ran tests",
            true,
        ),
        (
            "pnpm test",
            "正在运行测试",
            "已运行测试",
            "Running tests",
            "Ran tests",
            true,
        ),
        (
            "pnpm run test",
            "正在运行测试",
            "已运行测试",
            "Running tests",
            "Ran tests",
            true,
        ),
        (
            "yarn test",
            "正在运行测试",
            "已运行测试",
            "Running tests",
            "Ran tests",
            true,
        ),
        (
            "npm run build",
            "正在构建项目",
            "已构建项目",
            "Building the project",
            "Built the project",
            true,
        ),
        (
            "pnpm build",
            "正在构建项目",
            "已构建项目",
            "Building the project",
            "Built the project",
            true,
        ),
        (
            "pnpm run build",
            "正在构建项目",
            "已构建项目",
            "Building the project",
            "Built the project",
            true,
        ),
        (
            "yarn build",
            "正在构建项目",
            "已构建项目",
            "Building the project",
            "Built the project",
            true,
        ),
        (
            "npm run typecheck",
            "正在做类型检查",
            "已完成类型检查",
            "Typechecking",
            "Typechecked",
            false,
        ),
        (
            "pnpm typecheck",
            "正在做类型检查",
            "已完成类型检查",
            "Typechecking",
            "Typechecked",
            false,
        ),
        (
            "pnpm run typecheck",
            "正在做类型检查",
            "已完成类型检查",
            "Typechecking",
            "Typechecked",
            false,
        ),
        (
            "yarn typecheck",
            "正在做类型检查",
            "已完成类型检查",
            "Typechecking",
            "Typechecked",
            false,
        ),
        (
            "npx tsc",
            "正在做类型检查",
            "已完成类型检查",
            "Typechecking",
            "Typechecked",
            false,
        ),
        (
            "tsc",
            "正在做类型检查",
            "已完成类型检查",
            "Typechecking",
            "Typechecked",
            false,
        ),
        (
            "python -m pytest",
            "正在运行 pytest",
            "已运行 pytest",
            "Running pytest",
            "Ran pytest",
            true,
        ),
        (
            "python3 -m pytest",
            "正在运行 pytest",
            "已运行 pytest",
            "Running pytest",
            "Ran pytest",
            true,
        ),
        (
            "pytest",
            "正在运行 pytest",
            "已运行 pytest",
            "Running pytest",
            "Ran pytest",
            true,
        ),
    ];
    TABLE
        .iter()
        .find_map(|(prefix, zh_present, zh_past, en_present, en_past, long)| {
            if starts_cmd(lower, prefix) {
                Some((*zh_present, *zh_past, *en_present, *en_past, *long))
            } else {
                None
            }
        })
}

fn starts_cmd(lower: &str, prefix: &str) -> bool {
    lower == prefix
        || (lower.starts_with(prefix)
            && lower[prefix.len()..].starts_with(|ch: char| ch.is_whitespace()))
}

fn is_complex(core: &str) -> bool {
    core.contains('|')
        || core.contains("&&")
        || core.contains(';')
        || core.split_whitespace().count() >= 6
        || core.chars().count() > 48
}

fn compact_words(core: &str) -> String {
    let words: Vec<&str> = core.split_whitespace().take(6).collect();
    if words.len() > 4 {
        format!("{} …", words[..4].join(" "))
    } else {
        words.join(" ")
    }
}

fn normalize_command(raw: &str) -> String {
    let mut text = raw.trim();
    loop {
        let next = strip_prefix_noise(text);
        if next == text {
            break;
        }
        text = next.trim();
        if text.is_empty() {
            break;
        }
    }
    text.to_string()
}

fn strip_prefix_noise(text: &str) -> &str {
    let text = text.trim();
    if let Some(rest) = strip_env(text) {
        return rest;
    }
    if let Some(rest) = strip_cd(text) {
        return rest;
    }
    text
}

fn strip_env(text: &str) -> Option<&str> {
    let (first, rest) = text.split_once(char::is_whitespace)?;
    if first.contains('=')
        && !first.starts_with('-')
        && !first.contains('/')
        && !first.contains('\\')
    {
        Some(rest.trim())
    } else {
        None
    }
}

fn strip_cd(text: &str) -> Option<&str> {
    let lower = text.to_ascii_lowercase();
    if !lower.starts_with("cd ") {
        return None;
    }
    let rest = text[3..].trim();
    rest.split_once("&&").map(|(_, cmd)| cmd.trim())
}

pub(crate) fn clip_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn file_parts(path: &str) -> (String, Option<String>) {
    let name = basename(path);
    let ext = name.rsplit_once('.').and_then(|(_, ext)| {
        if ext.is_empty() || ext.len() > 8 || ext.chars().any(|ch| !ch.is_ascii_alphanumeric()) {
            None
        } else {
            Some(ext.to_string())
        }
    });
    (name, ext)
}

fn basename(path: &str) -> String {
    let trimmed = path.trim().trim_end_matches(['/', '\\']);
    trimmed
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(trimmed)
        .to_string()
}

fn line_range_of(args: &Value) -> Option<String> {
    if let Some(text) = arg_str(args, &["line_range", "lineRange"]) {
        return Some(normalize_range(text));
    }
    if let Some(range) = lookup(args, &["view_range", "viewRange"]).and_then(Value::as_array) {
        if range.len() >= 2 {
            let start = range[0].as_i64()?;
            let end = range[1].as_i64()?;
            return Some(format!("L{start}-{end}"));
        }
    }
    let start = first_i64(
        args,
        &["offset", "start_line", "startLine", "start", "line"],
    );
    let end = first_i64(args, &["end_line", "endLine", "end"]);
    let limit = first_i64(args, &["limit", "count", "lines"]);
    match (start, end, limit) {
        (Some(start), Some(end), _) => Some(format!("L{start}-{end}")),
        (Some(start), None, Some(limit)) if limit > 1 => {
            Some(format!("L{start}-{}", start + limit - 1))
        }
        (Some(start), None, _) => Some(format!("L{start}")),
        _ => None,
    }
}

fn normalize_range(text: &str) -> String {
    let text = text.trim();
    if text.is_empty() {
        return String::new();
    }
    if let Some(rest) = text.strip_prefix('L').or_else(|| text.strip_prefix('l')) {
        format!("L{rest}")
    } else {
        format!("L{text}")
    }
}

fn line_delta(args: &Value) -> (Option<u32>, Option<u32>) {
    let old = arg_str(
        args,
        &["old_string", "oldString", "old_str", "original", "before"],
    );
    let new = arg_str(
        args,
        &[
            "new_string",
            "newString",
            "new_str",
            "replacement",
            "after",
            "contents",
            "content",
            "text",
        ],
    );
    if let (Some(old), Some(new)) = (old, new) {
        if old != new {
            let (added, deleted) = line_change(old, new);
            return (Some(added), Some(deleted));
        }
    }
    if let Some(patch) = arg_str(args, &["patch", "diff", "unified_diff", "unifiedDiff"]) {
        if let Some((added, deleted)) = patch_stats(patch) {
            return (Some(added), Some(deleted));
        }
    }
    if old.is_none() {
        if let Some(content) = arg_str(args, &["contents", "content", "text", "file_text"]) {
            return (Some(count_lines(content)), Some(0));
        }
    }
    (None, None)
}

fn line_change(before: &str, after: &str) -> (u32, u32) {
    let left = split_lines(before);
    let right = split_lines(after);
    if left.len().saturating_mul(right.len()) > 40_000 {
        return (right.len() as u32, left.len() as u32);
    }
    let shared = lcs_len(&left, &right);
    ((right.len() - shared) as u32, (left.len() - shared) as u32)
}

fn split_lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        Vec::new()
    } else {
        text.lines().collect()
    }
}

fn count_lines(text: &str) -> u32 {
    split_lines(text).len() as u32
}

fn lcs_len(left: &[&str], right: &[&str]) -> usize {
    let mut prev = vec![0usize; right.len() + 1];
    let mut curr = vec![0usize; right.len() + 1];
    for row in left {
        curr[0] = 0;
        for (col, cell) in right.iter().enumerate() {
            curr[col + 1] = if row == cell {
                prev[col] + 1
            } else {
                prev[col + 1].max(curr[col])
            };
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[right.len()]
}

fn patch_stats(patch: &str) -> Option<(u32, u32)> {
    if !looks_like_patch(patch) {
        return None;
    }
    let mut added = 0u32;
    let mut deleted = 0u32;
    for line in patch.lines() {
        if line.starts_with("+++") || line.starts_with("---") || line.starts_with("@@") {
            continue;
        }
        if line.starts_with('+') {
            added += 1;
        } else if line.starts_with('-') {
            deleted += 1;
        }
    }
    Some((added, deleted))
}

fn looks_like_patch(text: &str) -> bool {
    text.contains("\n@@")
        || text.starts_with("@@")
        || text.contains("\n+++")
        || text.starts_with("diff --git")
        || text.contains("\n--- ")
}

fn outcome_of(output: &str) -> NarrativeActionStatus {
    let trimmed = output.trim();
    if trimmed.is_empty() {
        return NarrativeActionStatus::Done;
    }
    if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
        if let Some(status) = outcome_of_json(&value) {
            return status;
        }
    }
    if trimmed.chars().count() > 500 {
        return NarrativeActionStatus::Done;
    }
    if reject_phrase(trimmed) {
        return NarrativeActionStatus::Rejected;
    }
    if fail_phrase(trimmed) {
        return NarrativeActionStatus::Failed;
    }
    NarrativeActionStatus::Done
}

fn outcome_of_json(value: &Value) -> Option<NarrativeActionStatus> {
    let status = value
        .get("status")
        .or_else(|| value.get("outcome"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    if matches!(status.as_str(), "rejected" | "denied" | "permission_denied") {
        return Some(NarrativeActionStatus::Rejected);
    }
    if value.get("rejected").and_then(Value::as_bool) == Some(true) {
        return Some(NarrativeActionStatus::Rejected);
    }
    if matches!(status.as_str(), "error" | "failed" | "failure") {
        return Some(NarrativeActionStatus::Failed);
    }
    if value
        .get("is_error")
        .or_else(|| value.get("isError"))
        .and_then(Value::as_bool)
        == Some(true)
    {
        return Some(NarrativeActionStatus::Failed);
    }
    if let Some(code) = value
        .get("exit_code")
        .or_else(|| value.get("exitCode"))
        .or_else(|| value.get("exit_status"))
        .and_then(Value::as_i64)
    {
        return Some(if code == 0 {
            NarrativeActionStatus::Done
        } else {
            NarrativeActionStatus::Failed
        });
    }
    if matches!(status.as_str(), "ok" | "success" | "completed" | "done") {
        return Some(NarrativeActionStatus::Done);
    }
    None
}

fn reject_phrase(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    const PHRASES: &[&str] = &[
        "permission denied",
        "access denied",
        "operation not permitted",
        "user rejected",
        "was rejected",
        "request rejected",
        "approval rejected",
        "not permitted",
        "\"status\":\"rejected\"",
        "\"outcome\":\"rejected\"",
        "\"outcome\":\"denied\"",
    ];
    PHRASES.iter().any(|phrase| lower.contains(phrase))
        || text.contains("已拒绝")
        || text.contains("权限被拒绝")
}

fn fail_phrase(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    if lower.starts_with("error:") || lower.starts_with("error ") {
        return true;
    }
    if lower.contains("command failed")
        || lower.contains("process exited")
        || lower.contains("non-zero")
        || lower.contains("\"is_error\":true")
        || lower.contains("\"status\":\"error\"")
    {
        return true;
    }
    exit_nonzero(&lower)
}

fn exit_nonzero(lower: &str) -> bool {
    for key in ["exit code", "exit_code", "exit status", "exit_status"] {
        let Some(idx) = lower.find(key) else {
            continue;
        };
        let rest = lower[idx + key.len()..]
            .trim_start_matches(|ch: char| ch == ':' || ch == '=' || ch.is_whitespace());
        if let Some(ch) = rest.chars().next() {
            if ch.is_ascii_digit() && ch != '0' {
                return true;
            }
        }
    }
    false
}

fn coerce_args(raw: &str) -> Value {
    match serde_json::from_str::<Value>(raw) {
        Ok(Value::String(inner)) => serde_json::from_str(&inner).unwrap_or(Value::String(inner)),
        Ok(value) => value,
        Err(_) => {
            if raw.is_empty() {
                Value::Null
            } else {
                Value::String(raw.to_string())
            }
        }
    }
}

fn arg_str<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a str> {
    lookup(value, keys)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
}

fn first_i64(value: &Value, keys: &[&str]) -> Option<i64> {
    let found = lookup(value, keys)?;
    found.as_i64().or_else(|| found.as_u64().map(|n| n as i64))
}

fn lookup<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    if let Some(found) = lookup_flat(value, keys) {
        return Some(found);
    }
    for nest in ["input", "arguments", "params", "args"] {
        if let Some(found) = value.get(nest).and_then(|child| lookup_flat(child, keys)) {
            return Some(found);
        }
    }
    None
}

fn lookup_flat<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    for key in keys {
        if let Some(found) = value.get(*key) {
            if !found.is_null() {
                return Some(found);
            }
        }
    }
    None
}

fn paint_group(group: &mut NarrativeAction, locale: NarrativeLocale) {
    let count = group.children.len();
    let target = group.target.clone().unwrap_or_default();
    let all_read = group
        .children
        .iter()
        .all(|child| child.kind == NarrativeActionKind::Read);
    let all_edit = group.children.iter().all(|child| {
        matches!(
            child.kind,
            NarrativeActionKind::Write | NarrativeActionKind::Edit
        )
    });
    let any_running = group
        .children
        .iter()
        .any(|child| child.status == NarrativeActionStatus::Running);
    group.status = if any_running {
        NarrativeActionStatus::Running
    } else if group
        .children
        .iter()
        .any(|child| child.status == NarrativeActionStatus::Failed)
    {
        NarrativeActionStatus::Failed
    } else if group
        .children
        .iter()
        .any(|child| child.status == NarrativeActionStatus::Rejected)
    {
        NarrativeActionStatus::Rejected
    } else if group
        .children
        .iter()
        .any(|child| child.status == NarrativeActionStatus::Interrupted)
    {
        NarrativeActionStatus::Interrupted
    } else {
        NarrativeActionStatus::Done
    };
    group.present_text = group_line(locale, true, all_read, all_edit, &target, count);
    group.past_text = group_line(locale, false, all_read, all_edit, &target, count);
    group.started_at = group
        .children
        .iter()
        .map(|child| child.started_at)
        .min()
        .unwrap_or(group.started_at);
    group.ended_at = if any_running {
        None
    } else {
        group
            .children
            .iter()
            .filter_map(|child| child.ended_at)
            .max()
    };
    group.long_running = group.children.iter().any(|child| child.long_running);
    group.needs_gloss = group.children.iter().any(|child| child.needs_gloss);
    group.file_ext = group
        .children
        .iter()
        .find_map(|child| child.file_ext.clone());
    if group
        .children
        .iter()
        .any(|child| child.added_lines.is_some() || child.deleted_lines.is_some())
    {
        group.added_lines = Some(
            group
                .children
                .iter()
                .filter_map(|child| child.added_lines)
                .sum(),
        );
        group.deleted_lines = Some(
            group
                .children
                .iter()
                .filter_map(|child| child.deleted_lines)
                .sum(),
        );
    }
    group.kind = NarrativeActionKind::Group;
    group.line_range = None;
    group.delegation = None;
    group.file_path = None;
}

fn group_line(
    locale: NarrativeLocale,
    live: bool,
    all_read: bool,
    all_edit: bool,
    target: &str,
    count: usize,
) -> String {
    match (locale, live, all_read, all_edit) {
        (NarrativeLocale::Zh, true, true, _) => format!("正在多处查阅 {target}（{count} 处）"),
        (NarrativeLocale::Zh, false, true, _) => format!("已查阅 {target}（{count} 处）"),
        (NarrativeLocale::Zh, true, false, true) => format!("正在多处修改 {target}（{count} 处）"),
        (NarrativeLocale::Zh, false, false, true) => format!("已修改 {target}（{count} 处）"),
        (NarrativeLocale::Zh, true, _, _) => format!("正在处理 {target}（{count} 处）"),
        (NarrativeLocale::Zh, false, _, _) => format!("已处理 {target}（{count} 处）"),
        (NarrativeLocale::En, true, true, _) => format!("Reviewing {target} ({count} places)"),
        (NarrativeLocale::En, false, true, _) => format!("Reviewed {target} ({count} places)"),
        (NarrativeLocale::En, true, false, true) => format!("Editing {target} ({count} places)"),
        (NarrativeLocale::En, false, false, true) => format!("Edited {target} ({count} places)"),
        (NarrativeLocale::En, true, _, _) => format!("Working on {target} ({count} places)"),
        (NarrativeLocale::En, false, _, _) => format!("Worked on {target} ({count} places)"),
    }
}

/// Why a still-open segment is being closed.
#[derive(Clone, Copy)]
enum SettleMode {
    /// A later segment already exists. Only `starting` / `running` rows move.
    Superseded,
    /// The session is idle. Any live phase, including a wait, can close.
    Idle,
}

/// Close `starting` / `running` segments that a later segment has superseded.
///
/// The merged view uses this when it has no record log: the row becomes
/// `interrupted` so a historical zombie cannot keep the stop button up.
pub fn close_superseded_segments(segments: &mut [TurnNarrativeSegment]) {
    let _ = close_zombie_segments(segments, true, true, true, &[]);
}

/// Idempotently close zombie rows, fill anchors, and restore the settled answer.
pub fn heal_narrative_state(
    segments: &mut [TurnNarrativeSegment],
    active_answer: &mut Option<NarrativeActiveAnswer>,
    session_running: bool,
    has_pending_interaction: bool,
    has_pending_work: bool,
    records: &[Record],
) -> bool {
    let mut changed = close_zombie_segments(
        segments,
        session_running,
        has_pending_interaction,
        has_pending_work,
        records,
    );
    changed |= finalize_settled_answer(segments, active_answer, has_pending_work);
    changed |= backfill_anchors(segments, records);
    changed |= heal_truncated_answer(segments, active_answer, session_running, records);
    changed |= restore_missing_answer(
        segments,
        active_answer,
        session_running,
        has_pending_interaction,
        has_pending_work,
        records,
    );
    changed
}

/// A settled turn's visible answer must not stay marked non-final. Reconcile can
/// close a segment whose finalize task has not run yet; leaving `final: false`
/// keeps the phone showing a streaming answer and a running composer forever.
fn finalize_settled_answer(
    segments: &[TurnNarrativeSegment],
    active_answer: &mut Option<NarrativeActiveAnswer>,
    has_pending_work: bool,
) -> bool {
    let Some(answer) = active_answer.as_mut() else {
        return false;
    };
    if answer.final_ || answer.text.trim().is_empty() {
        return false;
    }
    if has_pending_work
        && segments
            .last()
            .is_some_and(|segment| segment.segment_id == answer.segment_id)
    {
        return false;
    }
    let settled = segments.iter().any(|segment| {
        segment.segment_id == answer.segment_id
            && (segment.ended_at.is_some()
                || matches!(
                    segment.phase,
                    NarrativePhase::Completed
                        | NarrativePhase::Interrupted
                        | NarrativePhase::Stalled
                ))
    });
    if settled {
        answer.final_ = true;
        true
    } else {
        false
    }
}

fn close_zombie_segments(
    segments: &mut [TurnNarrativeSegment],
    session_running: bool,
    has_pending_interaction: bool,
    has_pending_work: bool,
    records: &[Record],
) -> bool {
    let mut changed = false;
    let last = segments.len().saturating_sub(1);
    for index in 0..segments.len() {
        let next_started = segments.get(index + 1).map(|segment| segment.started_at);
        let phase = segments[index].phase;
        let superseded =
            index < last && matches!(phase, NarrativePhase::Starting | NarrativePhase::Running);
        let idle_live = !session_running
            && !has_pending_interaction
            && !has_pending_work
            && matches!(
                phase,
                NarrativePhase::Starting
                    | NarrativePhase::Running
                    | NarrativePhase::WaitingApproval
                    | NarrativePhase::WaitingUser
            );
        if superseded {
            changed |= settle_segment(
                &mut segments[index],
                next_started,
                records,
                SettleMode::Superseded,
            );
        } else if idle_live {
            changed |= settle_segment(
                &mut segments[index],
                next_started,
                records,
                SettleMode::Idle,
            );
        }
    }
    changed
}

fn restore_missing_answer(
    segments: &[TurnNarrativeSegment],
    active_answer: &mut Option<NarrativeActiveAnswer>,
    session_running: bool,
    has_pending_interaction: bool,
    has_pending_work: bool,
    records: &[Record],
) -> bool {
    if session_running || has_pending_interaction || has_pending_work || active_answer.is_some() {
        return false;
    }
    let Some(segment) = segments.last() else {
        return false;
    };
    if segment.ended_at.is_none()
        && !matches!(
            segment.phase,
            NarrativePhase::Completed | NarrativePhase::Interrupted | NarrativePhase::Stalled
        )
    {
        return false;
    }
    let Some(anchor) = segment.anchor_seq else {
        return false;
    };
    let mut messages: Vec<&Record> = records
        .iter()
        .filter(|record| {
            record.kind == RecordKind::AssistantMessage
                && record.seq > anchor
                && (segment.turn.is_none() || record.turn == segment.turn)
                && record
                    .text
                    .as_deref()
                    .is_some_and(|text| !text.trim().is_empty())
        })
        .collect();
    messages.sort_by_key(|record| record.seq);
    if messages.is_empty() {
        return false;
    }
    let text = messages
        .into_iter()
        .filter_map(|record| record.text.as_deref())
        .collect::<Vec<_>>()
        .join("\n");
    *active_answer = Some(NarrativeActiveAnswer {
        segment_id: segment.segment_id.clone(),
        turn: segment.turn,
        text,
        final_: true,
    });
    true
}

fn settle_segment(
    segment: &mut TurnNarrativeSegment,
    next_started: Option<i64>,
    records: &[Record],
    mode: SettleMode,
) -> bool {
    let mut changed = false;
    let phase = desired_phase(segment, records, mode);
    if segment.phase != phase {
        segment.phase = phase;
        changed = true;
    }
    if segment.ended_at.is_none() {
        segment.ended_at = Some(pick_ended_at(segment, next_started, records));
        changed = true;
    }
    let ended = segment.ended_at.unwrap_or(segment.started_at);
    if stop_segment_thinking(segment, ended) {
        changed = true;
    }
    let item_status = if phase == NarrativePhase::Completed {
        NarrativeActionStatus::Done
    } else {
        NarrativeActionStatus::Interrupted
    };
    if settle_running_items(&mut segment.items, item_status, segment.ended_at) {
        changed = true;
    }
    if segment
        .summary
        .as_ref()
        .map(|text| text.trim().is_empty())
        .unwrap_or(true)
    {
        segment.summary = Some(healed_summary(phase, &segment.items));
        changed = true;
    }
    changed
}

fn desired_phase(
    segment: &TurnNarrativeSegment,
    records: &[Record],
    mode: SettleMode,
) -> NarrativePhase {
    match mode {
        SettleMode::Superseded => {
            if turn_end_succeeded(records, segment.turn) {
                NarrativePhase::Completed
            } else {
                NarrativePhase::Interrupted
            }
        }
        SettleMode::Idle => {
            if turn_has_end_or_assistant(records, segment.turn) {
                NarrativePhase::Completed
            } else {
                NarrativePhase::Interrupted
            }
        }
    }
}

fn turn_end_succeeded(records: &[Record], turn: Option<u32>) -> bool {
    let Some(turn) = turn else {
        return false;
    };
    records.iter().any(|record| {
        record.kind == RecordKind::TurnEnd
            && record.turn == Some(turn)
            && turn_end_reason_ok(record.text.as_deref())
    })
}

fn turn_end_reason_ok(text: Option<&str>) -> bool {
    let reason = text.unwrap_or("").trim().to_ascii_lowercase();
    matches!(
        reason.as_str(),
        "" | "completed" | "success" | "done" | "ok" | "stop" | "end_turn" | "finished"
    )
}

fn turn_has_end_or_assistant(records: &[Record], turn: Option<u32>) -> bool {
    let Some(turn) = turn else {
        return false;
    };
    records.iter().any(|record| {
        record.turn == Some(turn)
            && (record.kind == RecordKind::TurnEnd
                || (record.kind == RecordKind::AssistantMessage
                    && record
                        .text
                        .as_deref()
                        .is_some_and(|text| !text.trim().is_empty())))
    })
}

fn pick_ended_at(
    segment: &TurnNarrativeSegment,
    next_started: Option<i64>,
    records: &[Record],
) -> i64 {
    if let Some(turn) = segment.turn {
        if let Some(end) = records
            .iter()
            .rev()
            .find(|record| record.kind == RecordKind::TurnEnd && record.turn == Some(turn))
        {
            return end.time;
        }
    }
    if let Some(item) = segment.items.last() {
        return item.ended_at.unwrap_or(item.started_at);
    }
    next_started.unwrap_or(segment.started_at)
}

fn stop_segment_thinking(segment: &mut TurnNarrativeSegment, time: i64) -> bool {
    let Some(thinking) = segment.thinking.as_mut() else {
        return false;
    };
    if !thinking.active {
        return false;
    }
    if let Some(start) = thinking.started_at {
        thinking.elapsed_ms = Some((time - start).max(0));
    }
    thinking.active = false;
    true
}

fn settle_running_items(
    items: &mut [NarrativeAction],
    status: NarrativeActionStatus,
    ended_at: Option<i64>,
) -> bool {
    let mut changed = false;
    for item in items {
        if item.status == NarrativeActionStatus::Running {
            item.status = status;
            if item.ended_at.is_none() {
                item.ended_at = ended_at;
            }
            changed = true;
        }
        if settle_running_items(&mut item.children, status, ended_at) {
            changed = true;
        }
    }
    changed
}

fn healed_summary(phase: NarrativePhase, items: &[NarrativeAction]) -> String {
    match phase {
        NarrativePhase::Interrupted if items.is_empty() => "已中止：尚未完成当前任务".to_string(),
        NarrativePhase::Interrupted => "已中止：已完成部分操作，尚未收尾".to_string(),
        NarrativePhase::Completed
            if items.iter().any(|item| {
                item.kind == NarrativeActionKind::Command
                    || item
                        .children
                        .iter()
                        .any(|child| child.kind == NarrativeActionKind::Command)
            }) =>
        {
            "已完成相关命令".to_string()
        }
        _ => "已完成你的请求".to_string(),
    }
}

fn backfill_anchors(segments: &mut [TurnNarrativeSegment], records: &[Record]) -> bool {
    let mut changed = false;
    for segment in segments.iter_mut() {
        if segment.anchor_seq.is_some() {
            continue;
        }
        let Some(seq) = anchor_for_segment(segment, records) else {
            continue;
        };
        segment.anchor_seq = Some(seq);
        changed = true;
    }
    changed
}

fn anchor_for_segment(segment: &TurnNarrativeSegment, records: &[Record]) -> Option<i64> {
    if let Some(turn) = segment.turn {
        let mut matching: Vec<&Record> = records
            .iter()
            .filter(|record| record.turn == Some(turn))
            .collect();
        if !matching.is_empty() {
            matching.sort_by_key(|record| record.seq);
            if let Some(user) = matching
                .iter()
                .find(|record| record.kind == RecordKind::UserMessage)
            {
                return Some(user.seq);
            }
            return Some(matching[0].seq);
        }
    }
    nearest_record_before(segment.started_at, records)
}

fn nearest_record_before(started_at: i64, records: &[Record]) -> Option<i64> {
    let mut best_user: Option<&Record> = None;
    let mut best_any: Option<&Record> = None;
    for record in records {
        if record.time > started_at {
            continue;
        }
        if nearer(record, best_any) {
            best_any = Some(record);
        }
        if record.kind == RecordKind::UserMessage && nearer(record, best_user) {
            best_user = Some(record);
        }
    }
    best_user.or(best_any).map(|record| record.seq)
}

fn nearer(candidate: &Record, best: Option<&Record>) -> bool {
    match best {
        None => true,
        Some(prev) => {
            candidate.time > prev.time || (candidate.time == prev.time && candidate.seq >= prev.seq)
        }
    }
}

fn heal_truncated_answer(
    segments: &[TurnNarrativeSegment],
    active_answer: &mut Option<NarrativeActiveAnswer>,
    session_running: bool,
    records: &[Record],
) -> bool {
    let Some(answer) = active_answer.as_mut() else {
        return false;
    };
    let segment = segments
        .iter()
        .find(|segment| segment.segment_id == answer.segment_id);
    let settled = segment.is_some_and(|segment| {
        segment.ended_at.is_some()
            || matches!(
                segment.phase,
                NarrativePhase::Completed | NarrativePhase::Interrupted | NarrativePhase::Stalled
            )
    });
    if !(settled || answer.final_ || !session_running) {
        return false;
    }
    let turn = answer
        .turn
        .or_else(|| segment.and_then(|segment| segment.turn));
    let anchor = segment.and_then(|segment| segment.anchor_seq);
    let next_anchor = segment.and_then(|segment| {
        let index = segments
            .iter()
            .position(|item| item.segment_id == segment.segment_id)?;
        segments
            .iter()
            .skip(index + 1)
            .find_map(|item| item.anchor_seq)
    });
    let Some(record) = latest_post_tool_assistant(records, turn, anchor, next_anchor) else {
        return false;
    };
    let complete = record.text.as_deref().unwrap_or("").trim();
    let current = answer.text.trim();
    if complete.chars().count() <= current.chars().count() {
        return false;
    }
    let grew_from_prefix = current.is_empty() || complete.starts_with(current);
    let latest_and_longer = is_latest_completed_turn(segments, turn, records);
    if !(grew_from_prefix || latest_and_longer) {
        return false;
    }
    answer.text = complete.to_string();
    true
}

fn is_latest_completed_turn(
    segments: &[TurnNarrativeSegment],
    turn: Option<u32>,
    records: &[Record],
) -> bool {
    let Some(turn) = turn else {
        return false;
    };
    let from_segments = segments.iter().filter_map(|segment| segment.turn).max();
    let from_records = records.iter().filter_map(|record| record.turn).max();
    let latest = match (from_segments, from_records) {
        (Some(left), Some(right)) => left.max(right),
        (Some(turn), None) | (None, Some(turn)) => turn,
        (None, None) => return false,
    };
    if turn != latest {
        return false;
    }
    let settled = segments.iter().any(|segment| {
        segment.turn == Some(turn)
            && matches!(
                segment.phase,
                NarrativePhase::Completed | NarrativePhase::Interrupted | NarrativePhase::Stalled
            )
    });
    let ended = records
        .iter()
        .any(|record| record.kind == RecordKind::TurnEnd && record.turn == Some(turn));
    settled || ended
}

fn latest_post_tool_assistant(
    records: &[Record],
    turn: Option<u32>,
    anchor: Option<i64>,
    next_anchor: Option<i64>,
) -> Option<&Record> {
    let mut chosen = answer_records(records, turn, anchor, next_anchor);
    chosen.sort_by_key(|record| record.seq);
    let mut saw_tool = false;
    let mut post_tool: Option<&Record> = None;
    let mut last_assistant: Option<&Record> = None;
    for record in chosen {
        if matches!(record.kind, RecordKind::ToolCall | RecordKind::ToolResult) {
            saw_tool = true;
        }
        if record.kind != RecordKind::AssistantMessage {
            continue;
        }
        let text = record.text.as_deref().map(str::trim).unwrap_or("");
        if text.is_empty() {
            continue;
        }
        last_assistant = Some(record);
        if saw_tool {
            post_tool = Some(record);
        }
    }
    post_tool.or(last_assistant)
}

fn answer_records(
    records: &[Record],
    turn: Option<u32>,
    anchor: Option<i64>,
    next_anchor: Option<i64>,
) -> Vec<&Record> {
    let in_range = |record: &Record| {
        let Some(anchor) = anchor else {
            return false;
        };
        record.seq >= anchor && next_anchor.is_none_or(|end| record.seq < end)
    };
    let same_turn = |record: &Record| turn.is_some_and(|turn| record.turn == Some(turn));
    let both: Vec<&Record> = records
        .iter()
        .filter(|record| same_turn(record) && (anchor.is_none() || in_range(record)))
        .collect();
    if !both.is_empty() {
        return both;
    }
    let by_turn: Vec<&Record> = records.iter().filter(|record| same_turn(record)).collect();
    if !by_turn.is_empty() {
        return by_turn;
    }
    records.iter().filter(|record| in_range(record)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use agi_protocol::{DelegationTarget, Record, RecordKind, ToolInfo};

    fn machine(locale: NarrativeLocale) -> NarrativeMachine {
        NarrativeMachine::new("claude:sess-1", locale)
    }

    fn user(seq: i64, time: i64, turn: u32, text: &str) -> Record {
        Record {
            seq,
            time,
            turn: Some(turn),
            step: None,
            kind: RecordKind::UserMessage,
            text: Some(text.into()),
            tool: None,
        }
    }

    fn turn(seq: i64, time: i64, turn: u32, kind: RecordKind) -> Record {
        Record {
            seq,
            time,
            turn: Some(turn),
            step: None,
            kind,
            text: None,
            tool: None,
        }
    }

    fn assistant(seq: i64, time: i64, turn: u32, text: &str) -> Record {
        Record {
            seq,
            time,
            turn: Some(turn),
            step: None,
            kind: RecordKind::AssistantMessage,
            text: Some(text.into()),
            tool: None,
        }
    }

    fn call(seq: i64, time: i64, turn: u32, id: &str, name: &str, args: &str) -> Record {
        Record {
            seq,
            time,
            turn: Some(turn),
            step: None,
            kind: RecordKind::ToolCall,
            text: None,
            tool: Some(ToolInfo {
                call_id: id.into(),
                name: name.into(),
                arguments: Some(args.into()),
                output: None,
            }),
        }
    }

    fn result(seq: i64, time: i64, turn: u32, id: &str, output: &str) -> Record {
        Record {
            seq,
            time,
            turn: Some(turn),
            step: None,
            kind: RecordKind::ToolResult,
            text: None,
            tool: Some(ToolInfo {
                call_id: id.into(),
                name: String::new(),
                arguments: None,
                output: Some(output.into()),
            }),
        }
    }

    fn answers(events: &[NarrativeEvent]) -> Vec<&NarrativeAnswerEvent> {
        events
            .iter()
            .filter_map(|event| match event {
                NarrativeEvent::Answer(answer) => Some(answer),
                NarrativeEvent::Update(_) => None,
            })
            .collect()
    }

    fn target() -> DelegationTarget {
        DelegationTarget {
            delegation_id: "del_abc".into(),
            route: "wan".into(),
            target_host_id: Some("host-win-1".into()),
            target_host_name: "Windows PC".into(),
            target_engine: "dsh".into(),
            target_session_id: "dsh:sess-99".into(),
            archived: false,
        }
    }

    #[test]
    fn read_lines_are_bilingual_and_keep_the_file_facts() {
        let args = r#"{"file_path":"Sources/AppModel.swift","offset":234,"limit":362}"#;
        for (locale, present, past) in [
            (
                NarrativeLocale::Zh,
                "正在分析 AppModel.swift L234-595",
                "已分析 AppModel.swift L234-595",
            ),
            (
                NarrativeLocale::En,
                "Analyzing AppModel.swift L234-595",
                "Analyzed AppModel.swift L234-595",
            ),
        ] {
            let mut session = machine(locale);
            session.on_record(&user(1, 1_000, 1, "看一下模型"));
            session.on_record(&call(2, 1_100, 1, "c1", "read_file", args));
            let item = &session.snapshot().segments[0].items[0];
            assert_eq!(item.kind, NarrativeActionKind::Read);
            assert_eq!(item.status, NarrativeActionStatus::Running);
            assert_eq!(item.present_text, present);
            assert_eq!(item.past_text, past);
            assert_eq!(item.target.as_deref(), Some("AppModel.swift"));
            assert_eq!(item.file_ext.as_deref(), Some("swift"));
            assert_eq!(item.line_range.as_deref(), Some("L234-595"));
            let wire = serde_json::to_value(item).unwrap();
            assert_eq!(wire["presentText"], present);
            assert_eq!(wire["lineRange"], "L234-595");
            assert!(wire.get("present_text").is_none());
        }
    }

    #[test]
    fn edits_report_the_real_line_delta() {
        let args = r#"{"path":"AppModel.swift","old_string":"alpha\nbeta\n","new_string":"alpha\ngamma\n"}"#;
        let mut session = machine(NarrativeLocale::Zh);
        session.on_record(&user(1, 1_000, 1, "改一下"));
        session.on_record(&call(2, 1_100, 1, "c1", "edit_file", args));
        session.on_record(&result(3, 1_200, 1, "c1", "ok"));
        let item = &session.snapshot().segments[0].items[0];
        assert_eq!(item.kind, NarrativeActionKind::Edit);
        assert_eq!(item.added_lines, Some(1));
        assert_eq!(item.deleted_lines, Some(1));
        assert_eq!(item.present_text, "正在修改 AppModel.swift");
        assert_eq!(item.past_text, "已写入 AppModel.swift +1 -1");
        assert_eq!(item.status, NarrativeActionStatus::Done);

        let patch =
            "--- a/AppModel.swift\n+++ b/AppModel.swift\n@@ -1 +1,2 @@\n-old\n+new\n+extra\n";
        let args = serde_json::json!({ "path": "AppModel.swift", "patch": patch });
        let mut session = machine(NarrativeLocale::En);
        session.on_record(&user(1, 1_000, 1, "patch"));
        session.on_record(&call(2, 1_100, 1, "c1", "apply_patch", &args.to_string()));
        let item = &session.snapshot().segments[0].items[0];
        assert_eq!(item.added_lines, Some(2));
        assert_eq!(item.deleted_lines, Some(1));
        assert_eq!(item.past_text, "Wrote AppModel.swift +2 -1");
    }

    #[test]
    fn file_actions_publish_a_normalized_path_and_keep_the_short_target() {
        let mut write = machine(NarrativeLocale::En);
        write.on_record(&user(1, 1_000, 1, "write"));
        write.on_record(&call(
            2,
            1_100,
            1,
            "c1",
            "write_file",
            r#"{"file_path":"  ./src/app.swift  ","contents":"hi\n"}"#,
        ));
        let item = &write.snapshot().segments[0].items[0];
        assert_eq!(item.kind, NarrativeActionKind::Write);
        assert_eq!(item.target.as_deref(), Some("app.swift"));
        assert_eq!(item.file_path.as_deref(), Some("src/app.swift"));

        let mut edit = machine(NarrativeLocale::En);
        edit.on_record(&user(1, 1_000, 1, "edit"));
        edit.on_record(&call(
            2,
            1_100,
            1,
            "c1",
            "edit_file",
            r#"{"path":"./src/app.swift","old_string":"a\n","new_string":"b\n"}"#,
        ));
        let item = &edit.snapshot().segments[0].items[0];
        assert_eq!(item.kind, NarrativeActionKind::Edit);
        assert_eq!(item.target.as_deref(), Some("app.swift"));
        assert_eq!(item.file_path.as_deref(), Some("src/app.swift"));

        let mut read = machine(NarrativeLocale::En);
        read.on_record(&user(1, 1_000, 1, "read"));
        read.on_record(&call(
            2,
            1_100,
            1,
            "c1",
            "read_file",
            r#"{"filePath":"./src/app.swift"}"#,
        ));
        let item = &read.snapshot().segments[0].items[0];
        assert_eq!(item.kind, NarrativeActionKind::Read);
        assert_eq!(item.target.as_deref(), Some("app.swift"));
        assert_eq!(item.file_path.as_deref(), Some("src/app.swift"));

        let mut grouped = machine(NarrativeLocale::Zh);
        grouped.on_record(&user(1, 1_000, 1, "改两次"));
        grouped.on_record(&call(
            2,
            1_100,
            1,
            "c1",
            "edit",
            r#"{"path":"./src/app.swift","old_string":"a\n","new_string":"b\n"}"#,
        ));
        grouped.on_record(&call(
            3,
            1_200,
            1,
            "c2",
            "edit_file",
            r#"{"file_path":"  ./src/app.swift","old_string":"b\n","new_string":"c\n"}"#,
        ));
        let group = &grouped.snapshot().segments[0].items[0];
        assert_eq!(group.kind, NarrativeActionKind::Group);
        assert!(group.file_path.is_none());
        assert_eq!(group.target.as_deref(), Some("app.swift"));
        assert_eq!(group.children.len(), 2);
        assert!(group.children.iter().all(|child| {
            child.file_path.as_deref() == Some("src/app.swift")
                && child.target.as_deref() == Some("app.swift")
        }));

        let mut command = machine(NarrativeLocale::En);
        command.on_record(&user(1, 1_000, 1, "status"));
        command.on_record(&call(
            2,
            1_100,
            1,
            "c1",
            "shell",
            r#"{"command":"git status"}"#,
        ));
        let item = &command.snapshot().segments[0].items[0];
        assert_eq!(item.kind, NarrativeActionKind::Command);
        assert!(item.file_path.is_none());

        let mut search = machine(NarrativeLocale::En);
        search.on_record(&user(1, 1_000, 1, "find"));
        search.on_record(&call(
            2,
            1_100,
            1,
            "c1",
            "grep",
            r#"{"pattern":"filePath","path":"./src"}"#,
        ));
        let item = &search.snapshot().segments[0].items[0];
        assert_eq!(item.kind, NarrativeActionKind::Search);
        assert!(item.file_path.is_none());

        let mut absolute = machine(NarrativeLocale::En);
        absolute.on_record(&user(1, 1_000, 1, "abs"));
        absolute.on_record(&call(
            2,
            1_100,
            1,
            "c1",
            "read",
            r#"{"path":"/Users/example/foo.swift"}"#,
        ));
        let item = &absolute.snapshot().segments[0].items[0];
        assert_eq!(item.target.as_deref(), Some("foo.swift"));
        assert_eq!(item.file_path.as_deref(), Some("/Users/example/foo.swift"));

        let mut relative = machine(NarrativeLocale::En);
        relative.on_record(&user(1, 1_000, 1, "rel"));
        relative.on_record(&call(
            2,
            1_100,
            1,
            "c1",
            "read",
            r#"{"path":"iOS/DSH-Mizar/App/AppModel.swift"}"#,
        ));
        let item = &relative.snapshot().segments[0].items[0];
        assert_eq!(item.target.as_deref(), Some("AppModel.swift"));
        assert_eq!(
            item.file_path.as_deref(),
            Some("iOS/DSH-Mizar/App/AppModel.swift")
        );
    }

    #[test]
    fn search_and_known_commands_stay_in_one_language() {
        let mut zh = machine(NarrativeLocale::Zh);
        zh.on_record(&user(1, 1_000, 1, "找一下"));
        zh.on_record(&call(
            2,
            1_100,
            1,
            "c1",
            "grep",
            r#"{"pattern":"会话流状态机定义","path":"src"}"#,
        ));
        zh.on_record(&call(
            3,
            1_200,
            1,
            "c2",
            "shell",
            r#"{"command":"git status --short"}"#,
        ));
        let items = &zh.snapshot().segments[0].items;
        assert_eq!(items[0].kind, NarrativeActionKind::Search);
        assert_eq!(items[0].present_text, "正在检索 会话流状态机定义");
        assert_eq!(items[0].past_text, "已检索 会话流状态机定义");
        assert_eq!(items[1].present_text, "正在查看工作区状态");
        assert_eq!(items[1].past_text, "已查看工作区状态");
        assert!(!items[1].long_running);
        assert!(!items[1].needs_gloss);

        let mut en = machine(NarrativeLocale::En);
        en.on_record(&user(1, 1_000, 1, "test"));
        en.on_record(&call(
            2,
            1_100,
            1,
            "c1",
            "bash",
            r#"{"command":"cargo test -p agi-layout"}"#,
        ));
        let item = &en.snapshot().segments[0].items[0];
        assert_eq!(item.present_text, "Running Cargo tests");
        assert_eq!(item.past_text, "Ran Cargo tests");
        assert!(item.long_running);
        assert!(!item.needs_gloss);

        let messy = describe_command(
            "curl https://example.com | jq . | head -n 20",
            NarrativeLocale::Zh,
        );
        assert!(messy.long_running);
        assert!(messy.needs_gloss);
        assert!(messy.present.starts_with("正在执行 curl"));
        assert!(messy.present.contains('…'));
        assert!(messy.present.chars().count() < 64);
    }

    #[test]
    fn tool_results_distinguish_failure_from_rejection() {
        let mut session = machine(NarrativeLocale::Zh);
        session.on_record(&user(1, 1_000, 1, "跑一下"));
        session.on_record(&call(
            2,
            1_100,
            1,
            "c1",
            "shell",
            r#"{"command":"cargo test"}"#,
        ));
        session.on_record(&call(
            3,
            1_150,
            1,
            "c2",
            "shell",
            r#"{"command":"git diff"}"#,
        ));
        session.on_record(&result(4, 1_300, 1, "c1", "exit code 2"));
        session.on_record(&result(5, 1_400, 1, "c2", "permission denied"));
        let items = &session.snapshot().segments[0].items;
        assert_eq!(items[0].status, NarrativeActionStatus::Failed);
        assert_eq!(items[1].status, NarrativeActionStatus::Rejected);
        assert_eq!(items[0].past_text, "已运行 Cargo 测试");
    }

    #[test]
    fn the_same_file_groups_and_a_remote_never_joins_the_group() {
        let args = r#"{"path":"Sources/AppModel.swift","offset":1,"limit":20}"#;
        let mut session = machine(NarrativeLocale::Zh);
        session.on_record(&user(1, 1_000, 1, "读两处"));
        session.on_record(&call(2, 1_100, 1, "c1", "read", args));
        session.on_record(&call(3, 1_200, 1, "c2", "read_file", args));
        let items = &session.snapshot().segments[0].items;
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].kind, NarrativeActionKind::Group);
        assert_eq!(items[0].children.len(), 2);
        assert_eq!(items[0].present_text, "正在多处查阅 AppModel.swift（2 处）");
        assert_eq!(items[0].children[0].line_range.as_deref(), Some("L1-20"));

        session.on_record(&result(4, 1_300, 1, "c1", "ok"));
        session.on_record(&result(5, 1_400, 1, "c2", "ok"));
        let group = &session.snapshot().segments[0].items[0];
        assert_eq!(group.status, NarrativeActionStatus::Done);
        assert_eq!(group.past_text, "已查阅 AppModel.swift（2 处）");

        session.on_remote_delegation("c-remote", target());
        let items = &session.snapshot().segments[0].items;
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].kind, NarrativeActionKind::Group);
        assert_eq!(items[1].kind, NarrativeActionKind::Remote);
        assert!(items[1].children.is_empty());
        assert!(items[1].long_running);
        assert_eq!(
            items[1]
                .delegation
                .as_ref()
                .map(|item| item.delegation_id.as_str()),
            Some("del_abc")
        );
        assert_eq!(
            items[1].present_text,
            "正在通过 AGI Mizar Remote 委派 Windows PC 执行任务"
        );

        // A call already inside the group is lifted out instead of staying merged.
        let mut session = machine(NarrativeLocale::En);
        session.on_record(&user(1, 1_000, 1, "read"));
        session.on_record(&call(2, 1_100, 1, "c1", "read", args));
        session.on_record(&call(3, 1_200, 1, "c2", "read", args));
        session.on_remote_delegation("c2", target());
        let items = &session.snapshot().segments[0].items;
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].kind, NarrativeActionKind::Read);
        assert_eq!(items[1].kind, NarrativeActionKind::Remote);
        assert!(items
            .iter()
            .all(|item| item.kind != NarrativeActionKind::Group));
    }

    #[test]
    fn a_steer_freezes_the_open_segment_and_anchors_the_next_one() {
        let mut session = machine(NarrativeLocale::Zh);
        session.on_record(&user(10, 1_000, 4, "先看一下"));
        session.on_record(&turn(11, 1_010, 4, RecordKind::TurnStart));
        session.on_record(&call(
            12,
            1_100,
            4,
            "c1",
            "read",
            r#"{"path":"AppModel.swift","offset":10,"limit":5}"#,
        ));
        session.on_record(&user(20, 2_000, 4, "换个方案"));
        session.on_record(&call(
            21,
            2_100,
            4,
            "c2",
            "edit",
            r#"{"path":"AppModel.swift","old_string":"a\n","new_string":"b\n"}"#,
        ));
        let segs = session.snapshot().segments;
        assert_eq!(segs.len(), 2);
        assert_eq!(segs[0].anchor_seq, Some(10));
        assert_eq!(segs[0].ended_at, Some(2_000));
        assert_eq!(segs[0].phase, NarrativePhase::Interrupted);
        assert!(segs[0]
            .summary
            .as_deref()
            .unwrap()
            .contains("等待你的新指令"));
        assert!(segs[0]
            .items
            .iter()
            .all(|item| item.kind != NarrativeActionKind::Edit));
        assert_eq!(segs[1].anchor_seq, Some(20));
        assert_eq!(segs[1].segment_id, "turn-4-seg-1");
        assert!(segs[1].ended_at.is_none());
        assert_eq!(segs[1].items[0].kind, NarrativeActionKind::Edit);
    }

    #[test]
    fn a_later_turn_without_a_user_message_reopens_the_same_segment() {
        let mut session = machine(NarrativeLocale::Zh);
        session.on_record(&user(1, 1_000, 1, "交给子代理"));
        session.on_record(&turn(2, 1_010, 1, RecordKind::TurnStart));
        session.on_record(&call(
            3,
            1_100,
            1,
            "c1",
            "task",
            r#"{"description":"构建验证"}"#,
        ));
        let early = session.on_record(&assistant(4, 1_200, 1, "我先等子代理回来"));
        assert_eq!(answers(&early)[0].delta, "我先等子代理回来");
        assert!(!answers(&early)[0].final_);
        let held = session.on_turn_settled(State::Waiting, None, true);
        assert!(answers(&held).is_empty());
        assert_eq!(session.snapshot().segments.len(), 1);
        assert_eq!(
            session.snapshot().segments[0].phase,
            NarrativePhase::Running
        );
        let active = session.snapshot().active_answer.unwrap();
        assert_eq!(active.text, "我先等子代理回来");
        assert!(!active.final_);

        session.on_record(&turn(5, 3_000, 2, RecordKind::TurnStart));
        let snap = session.snapshot();
        assert_eq!(snap.segments.len(), 1, "wake stays on the same process row");
        assert_eq!(snap.segments[0].segment_id, "turn-1-seg-0");
        assert_eq!(snap.segments[0].phase, NarrativePhase::Running);
        assert_eq!(snap.segments[0].turn, Some(2));

        session.on_record(&result(6, 3_100, 2, "c1", "ok"));
        session.on_record(&assistant(7, 3_200, 2, "构建通过了"));
        let settled = session.on_turn_settled(State::Done, Some("已完成远端构建"), false);
        let answer = answers(&settled);
        assert_eq!(answer.len(), 1);
        assert_eq!(answer[0].delta, "我先等子代理回来\n构建通过了");
        assert!(answer[0].full);
        assert!(answer[0].final_);
        let seg = &session.snapshot().segments[0];
        assert_eq!(seg.phase, NarrativePhase::Completed);
        assert_eq!(seg.summary.as_deref(), Some("已完成远端构建"));
        assert_eq!(
            seg.items.last().map(|item| item.kind),
            Some(NarrativeActionKind::Subagent)
        );
    }

    #[test]
    fn pending_subagent_work_publishes_nonfinal_updates_without_settling() {
        let mut session = machine(NarrativeLocale::En);
        session.on_record(&user(1, 1_000, 1, "delegate"));
        session.on_record(&call(
            2,
            1_100,
            1,
            "c1",
            "subagent",
            r#"{"prompt":"build"}"#,
        ));
        let report = session.on_record(&assistant(3, 1_200, 1, "The build is ready."));
        let answer = answers(&report);
        assert_eq!(answer.len(), 1);
        assert_eq!(answer[0].delta, "The build is ready.");
        assert!(!answer[0].final_);
        let too_soon = session.on_turn_settled(State::Done, Some("Finished the build"), true);
        assert!(answers(&too_soon).is_empty());
        let active = session.snapshot().active_answer.unwrap();
        assert_eq!(active.text, "The build is ready.");
        assert!(!active.final_);
        assert_eq!(
            session.snapshot().segments[0].phase,
            NarrativePhase::Running
        );
    }

    #[test]
    fn assistant_append_and_replacement_publish_during_forced_pending() {
        let mut appended = machine(NarrativeLocale::En);
        let mut replaced = machine(NarrativeLocale::En);
        for session in [&mut appended, &mut replaced] {
            session.on_record(&user(1, 1_000, 1, "delegate"));
            session.on_record(&call(
                2,
                1_100,
                1,
                "c1",
                "subagent",
                r#"{"prompt":"build"}"#,
            ));
        }

        let first = appended.on_record(&assistant(3, 1_200, 1, "Stage report"));
        let initial = answers(&first);
        assert_eq!(initial.len(), 1);
        assert!(!initial[0].final_);

        replaced.on_record(&assistant(3, 1_200, 1, "Stage"));
        let grown = replaced.on_replaced_record(&assistant(3, 1_300, 1, "Stage report"));
        let updated = answers(&grown);
        assert_eq!(updated.len(), 1);
        assert_eq!(updated[0].delta, initial[0].delta);
        assert!(!updated[0].final_);
        assert_eq!(
            appended.snapshot().active_answer,
            replaced.snapshot().active_answer
        );
    }

    #[test]
    fn thinking_runs_only_while_no_tool_is_in_flight() {
        let mut session = machine(NarrativeLocale::Zh);
        session.on_record(&user(1, 1_000, 1, "想一下"));
        let thinking = session.snapshot().segments[0].thinking.clone().unwrap();
        assert!(thinking.active);
        assert_eq!(thinking.started_at, Some(1_000));
        session.on_record(&call(2, 1_500, 1, "c1", "read", r#"{"path":"A.swift"}"#));
        let thinking = session.snapshot().segments[0].thinking.clone().unwrap();
        assert!(!thinking.active);
        assert_eq!(thinking.elapsed_ms, Some(500));
        session.on_record(&result(3, 1_800, 1, "c1", "ok"));
        let thinking = session.snapshot().segments[0].thinking.clone().unwrap();
        assert!(thinking.active);
        assert_eq!(thinking.started_at, Some(1_800));
    }

    #[test]
    fn computer_use_and_approval_use_the_design_sentences() {
        let mut session = machine(NarrativeLocale::Zh);
        session.on_record(&user(1, 1_000, 1, "打开官网"));
        session.on_computer_use_action("Safari", "打开 Apple 官网", false, false);
        let item = &session.snapshot().segments[0].items[0];
        assert_eq!(item.kind, NarrativeActionKind::Browser);
        assert_eq!(item.present_text, "正在操作 Safari 打开 Apple 官网");
        session.on_computer_use_action("Safari", "打开 Apple 官网", true, false);
        let item = &session.snapshot().segments[0].items[0];
        assert_eq!(item.status, NarrativeActionStatus::Done);
        assert_eq!(item.past_text, "已完成 Safari 页面操作");

        session.on_interaction_requested(InteractionKind::Approval, None);
        assert_eq!(
            session.snapshot().segments[0].phase,
            NarrativePhase::WaitingApproval
        );
        assert_eq!(session.snapshot().segments[0].focus, "正在等待你的操作确认");

        let mut en = machine(NarrativeLocale::En);
        en.on_computer_use_action("Notes", "create a note", true, true);
        let item = &en.snapshot().segments[0].items[0];
        assert_eq!(item.kind, NarrativeActionKind::Tool);
        assert_eq!(item.status, NarrativeActionStatus::Failed);
        assert_eq!(item.past_text, "Could not finish the Notes action");
    }

    fn full_reply() -> String {
        let prefix = "截至 **22:53";
        let mut text = String::from(prefix);
        while text.chars().count() < 425 {
            text.push('答');
        }
        text
    }

    #[test]
    fn a_same_seq_assistant_replacement_refreshes_the_answer_before_and_after_settle() {
        let full = full_reply();
        assert_eq!(full.chars().count(), 425);
        assert!(full.starts_with("截至 **22:53"));

        let mut folded = machine(NarrativeLocale::Zh);
        folded.on_record(&user(1, 1_000, 45, "现在几点"));
        folded.on_record(&assistant(8, 1_200, 45, "截至 **22:53"));
        folded.on_record(&assistant(8, 1_300, 45, &full));
        let settled = folded.on_turn_settled(State::Done, None, false);
        let answer = answers(&settled);
        assert_eq!(answer.len(), 1);
        assert_eq!(answer[0].delta, full);
        assert!(!answer[0].delta.contains('\n'));

        let mut before = machine(NarrativeLocale::Zh);
        before.on_record(&user(1, 1_000, 45, "现在几点"));
        before.on_record(&assistant(8, 1_200, 45, "截至 **22:53"));
        let replaced_early = before.on_replaced_record(&assistant(8, 1_500, 45, &full));
        let early = answers(&replaced_early);
        assert_eq!(early.len(), 1);
        assert_eq!(early[0].delta, full);
        assert!(early[0].full);
        assert!(!early[0].final_);
        let settled = before.on_turn_settled(State::Done, None, false);
        let answer = answers(&settled);
        assert_eq!(answer.len(), 1);
        assert_eq!(answer[0].delta, full);
        assert!(answer[0].full);
        assert!(answer[0].final_);
        assert_eq!(
            before
                .snapshot()
                .active_answer
                .as_ref()
                .map(|item| item.text.as_str()),
            Some(full.as_str())
        );

        let mut streaming = machine(NarrativeLocale::Zh);
        streaming.on_record(&user(1, 1_000, 45, "现在几点"));
        let streamed = streaming.on_record(&assistant(8, 1_200, 45, "截至 **22:53"));
        assert_eq!(answers(&streamed)[0].delta, "截至 **22:53");
        assert!(!answers(&streamed)[0].final_);
        let asked = streaming.on_interaction_requested(InteractionKind::Question, None);
        assert!(
            answers(&asked).is_empty(),
            "the streamed answer is already on screen"
        );
        let refreshed = streaming.on_replaced_record(&assistant(8, 1_500, 45, &full));
        let answer = answers(&refreshed);
        assert_eq!(answer.len(), 1);
        assert_eq!(answer[0].delta, full);
        assert!(answer[0].full);
        assert!(!answer[0].final_);
        assert_eq!(
            streaming
                .snapshot()
                .active_answer
                .as_ref()
                .map(|item| item.text.as_str()),
            Some(full.as_str())
        );

        let mut after = machine(NarrativeLocale::Zh);
        after.on_record(&user(1, 1_000, 45, "现在几点"));
        after.on_record(&assistant(8, 1_200, 45, "截至 **22:53"));
        let settled = after.on_turn_settled(State::Done, None, false);
        assert_eq!(answers(&settled)[0].delta, "截至 **22:53");
        assert!(answers(&settled)[0].final_);
        let refreshed = after.on_replaced_record(&assistant(8, 1_800, 45, &full));
        let answer = answers(&refreshed);
        assert_eq!(answer.len(), 1);
        assert_eq!(answer[0].delta, full);
        assert!(answer[0].full);
        assert!(answer[0].final_);
        let active = after
            .snapshot()
            .active_answer
            .expect("the final answer stays");
        assert_eq!(active.text, full);
        assert!(active.final_);
        assert_eq!(active.text.chars().count(), 425);
    }

    #[test]
    fn a_growing_assistant_body_reaches_the_phone_before_the_turn_ends() {
        let mut session = machine(NarrativeLocale::Zh);
        session.on_record(&user(1, 1_000, 3, "解释一下"));
        let first = session.on_record(&assistant(8, 1_200, 3, "正在"));
        let answer = answers(&first);
        assert_eq!(answer.len(), 1);
        assert_eq!(answer[0].delta, "正在");
        assert!(!answer[0].final_);
        let grown = session.on_replaced_record(&assistant(8, 1_400, 3, "正在写完整的回答"));
        let answer = answers(&grown);
        assert_eq!(answer.len(), 1);
        assert_eq!(answer[0].delta, "正在写完整的回答");
        assert!(answer[0].full);
        assert!(!answer[0].final_);
        assert!(
            !session
                .snapshot()
                .active_answer
                .expect("the live answer stays")
                .final_
        );
    }

    #[test]
    fn idle_reconciliation_restores_a_missing_answer_but_pending_work_keeps_it_open() {
        let mut session = machine(NarrativeLocale::Zh);
        let user_record = user(1, 1_000, 3, "做完后汇报");
        let assistant_record = assistant(2, 1_200, 3, "全部完成");
        let end_record = turn(3, 1_300, 3, RecordKind::TurnEnd);
        session.on_record(&user_record);
        session.on_record(&assistant_record);
        session.on_record(&end_record);
        session.on_turn_settled(State::Done, None, false);

        let mut segments = session.snapshot().segments;
        let mut answer = None;
        let records = vec![user_record, assistant_record, end_record];
        assert!(heal_narrative_state(
            &mut segments,
            &mut answer,
            false,
            false,
            false,
            &records
        ));
        let restored = answer.expect("settled history restores its visible answer");
        assert_eq!(restored.text, "全部完成");
        assert!(restored.final_);

        let mut held_segments = segments;
        held_segments.last_mut().unwrap().phase = NarrativePhase::Running;
        held_segments.last_mut().unwrap().ended_at = None;
        let mut held_answer = None;
        assert!(!heal_narrative_state(
            &mut held_segments,
            &mut held_answer,
            false,
            false,
            true,
            &records
        ));
        assert!(
            held_answer.is_none(),
            "pending work is not settled as an answer"
        );
        assert_eq!(held_segments.last().unwrap().phase, NarrativePhase::Running);
        assert!(held_segments.last().unwrap().ended_at.is_none());
    }

    #[test]
    fn a_tool_after_an_opening_body_keeps_it_and_does_not_leave_an_empty_segment() {
        let mut session = machine(NarrativeLocale::Zh);
        session.on_record(&user(1, 1_000, 1, "查一下"));
        let opening = session.on_record(&assistant(2, 1_100, 1, "先看一下"));
        assert_eq!(answers(&opening)[0].delta, "先看一下");
        assert!(session.snapshot().active_answer.is_some());
        assert!(
            answers(&session.on_record(&call(3, 1_200, 1, "c1", "read", r#"{"path":"A.swift"}"#)))
                .iter()
                .all(|answer| !answer.delta.is_empty()),
            "a tool call must never clear already displayed prose"
        );
        assert!(session.snapshot().active_answer.is_none());
        assert_eq!(session.snapshot().segments.len(), 1);
        assert_eq!(session.snapshot().segments[0].anchor_seq, Some(3));
        session.on_record(&result(4, 1_300, 1, "c1", "ok"));
        session.on_record(&assistant(5, 1_400, 1, "真正的回答"));
        let settled = session.on_turn_settled(State::Done, None, false);
        let answer = answers(&settled);
        assert_eq!(answer.len(), 1);
        assert_eq!(answer[0].delta, "真正的回答");
        assert!(answer[0].final_);
    }

    #[test]
    fn prose_then_another_tool_starts_a_new_narrative_segment() {
        let mut session = machine(NarrativeLocale::Zh);
        session.on_record(&user(1, 1_000, 1, "先查再汇报"));
        session.on_record(&call(2, 1_100, 1, "c1", "read", r#"{"path":"A.swift"}"#));
        session.on_record(&result(3, 1_200, 1, "c1", "内容"));
        session.on_record(&assistant(4, 1_300, 1, "第一阶段汇报"));

        let boundary = session.on_record(&call(5, 1_400, 1, "c2", "read", r#"{"path":"B.swift"}"#));
        let final_answer = answers(&boundary);
        assert_eq!(final_answer.len(), 1);
        assert_eq!(final_answer[0].delta, "第一阶段汇报");
        assert!(final_answer[0].final_);

        let split = session.snapshot();
        assert_eq!(split.segments.len(), 2);
        assert_eq!(split.segments[0].phase, NarrativePhase::Completed);
        assert_eq!(split.segments[0].ended_at, Some(1_400));
        assert_eq!(split.segments[1].segment_id, "turn-1-seg-1");
        assert_eq!(split.segments[1].anchor_seq, Some(5));

        session.on_record(&result(6, 1_500, 1, "c2", "内容"));
        let latest = session.on_record(&assistant(7, 1_600, 1, "第二阶段汇报"));
        assert_eq!(answers(&latest)[0].delta, "第二阶段汇报");
        let active = session.snapshot().active_answer.unwrap();
        assert_eq!(active.segment_id, "turn-1-seg-1");
        assert!(!active.final_);
    }

    #[test]
    fn a_tool_burst_after_a_settled_turn_anchors_the_steered_segment() {
        let mut session = machine(NarrativeLocale::Zh);
        session.on_record(&user(10, 1_000, 4, "先做完"));
        session.on_record(&assistant(11, 1_200, 4, "做好了"));
        session.on_turn_settled(State::Done, None, false);
        assert_eq!(
            session.snapshot().segments[0].phase,
            NarrativePhase::Completed
        );
        assert_eq!(session.snapshot().segments[0].anchor_seq, Some(10));

        session.on_record(&call(
            30,
            2_000,
            5,
            "c1",
            "shell",
            r#"{"command":"git status --short"}"#,
        ));
        session.on_record(&call(
            31,
            2_100,
            5,
            "c2",
            "shell",
            r#"{"command":"git diff"}"#,
        ));
        let mid = session.snapshot();
        assert_eq!(mid.segments.len(), 2);
        assert_eq!(mid.segments[1].anchor_seq, Some(30));

        session.on_record(&user(40, 3_000, 6, "换个做法"));
        let segs = session.snapshot().segments;
        assert_eq!(segs.len(), 3);
        assert_eq!(segs[1].anchor_seq, Some(30));
        assert_ne!(segs[1].anchor_seq, None);
        assert_eq!(segs[1].phase, NarrativePhase::Interrupted);
        assert_eq!(segs[2].anchor_seq, Some(40));
    }

    #[test]
    fn an_open_without_a_record_seq_inherits_the_previous_anchor() {
        let mut session = machine(NarrativeLocale::Zh);
        session.on_record(&user(10, 1_000, 1, "先看一下"));
        session.on_record(&assistant(11, 1_200, 1, "看完了"));
        session.on_turn_settled(State::Done, None, false);
        session.on_interaction_requested(InteractionKind::Approval, None);
        assert_eq!(session.snapshot().segments.len(), 2);
        assert_eq!(session.snapshot().segments[1].anchor_seq, Some(10));
    }
}
