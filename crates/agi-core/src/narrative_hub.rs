//! Per-session narrative machines, beside the kernel's event loop.
//!
//! The fast path (`on_record`, the store write, the broadcast) stays on the
//! caller. A narrator call is a spawned task: a slow model must not stall the
//! record that just arrived. When that task has no runtime — a plain unit
//! test folding records — the rule sentence already on the segment stands.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, Weak};

use agi_layout::narrative::{close_superseded_segments, heal_narrative_state};
use agi_layout::{
    focus_category, FocusThrottle, NarrativeEvent, NarrativeMachine, Narrator, NarratorInput,
    RuleNarrator, CLOUD_NARRATOR_TIMEOUT,
};
use agi_protocol::domain::{InteractionKind, Record, RecordKind};
use agi_protocol::{
    DelegationProvenance, NarrativeActionKind, NarrativeAnswerEvent, NarrativeLocale,
    NarrativePhase, SessionKey, SessionNarrativeSnapshot,
};
use tokio::sync::broadcast;

use crate::narrative_store::NarrativeStore;
use crate::remote::DelegationPortalUpdate;
use crate::Core;

const EVENT_BUFFER: usize = 1_024;

struct Slot {
    machine: NarrativeMachine,
    throttle: FocusThrottle,
    /// Segments loaded before this process started feeding the machine.
    history: SessionNarrativeSnapshot,
    base_revision: u64,
    provenance: Option<DelegationProvenance>,
}

struct FocusJob {
    session: SessionKey,
    segment_id: String,
    input: NarratorInput,
}

struct SettleJob {
    session: SessionKey,
    input: NarratorInput,
    pending: bool,
    /// Structural answer, when the event log already decides the turn.
    gate_verdict: Option<agi_layout::State>,
}

/// One install's narrative machines and the channel the phone reads.
pub struct NarrativeHub {
    events: broadcast::Sender<NarrativeEvent>,
    slots: Mutex<HashMap<SessionKey, Slot>>,
    locale: Mutex<NarrativeLocale>,
    archived: Mutex<HashMap<SessionKey, Vec<Record>>>,
    store: Arc<NarrativeStore>,
    owner: Mutex<Weak<Core>>,
    #[cfg(target_os = "macos")]
    computer_watch: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl NarrativeHub {
    pub fn new(store: Arc<NarrativeStore>) -> Arc<Self> {
        let (events, _) = broadcast::channel(EVENT_BUFFER);
        Arc::new(Self {
            events,
            slots: Mutex::new(HashMap::new()),
            locale: Mutex::new(NarrativeLocale::Zh),
            archived: Mutex::new(HashMap::new()),
            store,
            owner: Mutex::new(Weak::new()),
            #[cfg(target_os = "macos")]
            computer_watch: Mutex::new(None),
        })
    }

    pub fn bind_owner(&self, owner: Weak<Core>) {
        *self
            .owner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = owner;
    }

    pub fn subscribe(&self) -> broadcast::Receiver<NarrativeEvent> {
        self.events.subscribe()
    }

    pub fn set_locale(&self, locale: NarrativeLocale) {
        *self
            .locale
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = locale;
    }

    pub fn snapshot(&self, session: &SessionKey) -> SessionNarrativeSnapshot {
        if let Some(slot) = self
            .slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(session)
        {
            return merged(session, slot);
        }
        let mut stored = self
            .store
            .load_snapshot(session)
            .unwrap_or_else(|| empty_snapshot(session, None));
        if stored.provenance.is_none() {
            stored.provenance = self.store.load_provenance(session);
        }
        if stored.session_id.is_empty() {
            stored.session_id = session.to_string();
        }
        stored
    }

    pub fn active_focus(&self, session: &SessionKey) -> Option<String> {
        focus_of(&self.snapshot(session))
    }

    pub fn latest_summary(&self, session: &SessionKey) -> Option<String> {
        self.snapshot(session)
            .segments
            .iter()
            .rev()
            .find_map(|segment| {
                segment
                    .summary
                    .as_deref()
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                    .map(str::to_string)
            })
    }

    pub fn record_provenance(&self, session: &SessionKey, provenance: DelegationProvenance) {
        if let Err(error) = self.store.save_provenance(session, &provenance) {
            tracing::warn!("narrative provenance for {session} was not saved: {error}");
        }
        let view = {
            let mut slots = self
                .slots
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(slot) = slots.get_mut(session) {
                slot.provenance = Some(provenance.clone());
                Some(merged(session, slot))
            } else {
                None
            }
        };
        if let Some(mut view) = view {
            view.provenance = Some(provenance);
            self.save(session, &view);
            return;
        }
        if let Some(mut stored) = self.store.load_snapshot(session) {
            stored.provenance = Some(provenance);
            self.save(session, &stored);
        }
    }

    pub fn provenance(&self, session: &SessionKey) -> Option<DelegationProvenance> {
        self.slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(session)
            .and_then(|slot| slot.provenance.clone())
            .or_else(|| self.store.load_provenance(session))
    }

    /// A delegated child keeps its transcript after the engine drops the row.
    pub fn retains(&self, session: &SessionKey) -> bool {
        self.provenance(session).is_some()
    }

    pub fn archive_records(&self, session: &SessionKey, records: VecDeque<Record>) {
        self.archived
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(session.clone(), records.into_iter().collect());
    }

    pub fn archived_records(&self, session: &SessionKey) -> Vec<Record> {
        self.archived
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(session)
            .cloned()
            .unwrap_or_default()
    }

    /// Fold one new record. `facts` is the turn the record closed, when it did.
    pub fn on_record(
        self: &Arc<Self>,
        session: &SessionKey,
        record: &Record,
        facts: Option<&agi_layout::Facts>,
    ) {
        let job = {
            let mut slots = self
                .slots
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let slot = self.ensure_slot(&mut slots, session);
            let events = slot.machine.on_record(record);
            let focus = if record.kind == RecordKind::TurnEnd {
                None
            } else {
                plan_focus(session, slot, record.time)
            };
            let settle = (record.kind == RecordKind::TurnEnd).then(|| SettleJob {
                session: session.clone(),
                input: slot.machine.settle_input(facts),
                pending: facts
                    .is_some_and(|facts| !facts.subagents.is_empty() || !facts.jobs.is_empty()),
                gate_verdict: facts.and_then(agi_layout::gate),
            });
            let view = merged(session, slot);
            let provenance = slot.provenance.clone();
            let base_revision = slot.base_revision;
            drop(slots);
            self.save(session, &view);
            self.broadcast(events, base_revision, provenance);
            (focus, settle)
        };
        if let Some(focus) = job.0 {
            self.spawn_focus(focus);
        }
        if let Some(settle) = job.1 {
            self.spawn_settle(settle);
        }
    }

    /// Apply a same-seq assistant body replacement.
    ///
    /// The live machine handles a turn it has already folded. A turn that only
    /// exists in the restored history — the machine was created empty — updates
    /// that snapshot's answer and is broadcast as a final full answer.
    pub fn on_replaced_record(self: &Arc<Self>, session: &SessionKey, record: &Record) {
        if record.kind != RecordKind::AssistantMessage {
            return;
        }
        let Some(text) = record
            .text
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
        else {
            return;
        };
        let prepared = {
            let mut slots = self
                .slots
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let slot = self.ensure_slot(&mut slots, session);
            let mut events = slot.machine.on_replaced_record(record);
            let live_empty = slot.machine.snapshot().segments.is_empty();
            if events.is_empty() && live_empty {
                let current = slot.history.active_answer.as_ref().map(|answer| {
                    agi_protocol::NarrativeActiveAnswer {
                        segment_id: answer.segment_id.clone(),
                        turn: answer.turn,
                        text: answer.text.clone(),
                        final_: answer.final_,
                    }
                });
                let apply = current.as_ref().is_some_and(|probe| {
                    history_owns_answer(probe, &slot.history.segments, record)
                        && replaced_body_is_newer(&probe.text, text)
                });
                if apply {
                    let answer = slot
                        .history
                        .active_answer
                        .as_mut()
                        .expect("the answer was copied above");
                    answer.text = text.to_string();
                    answer.final_ = true;
                    slot.base_revision = slot.base_revision.saturating_add(1);
                    events.push(NarrativeEvent::Answer(NarrativeAnswerEvent {
                        session_id: session.to_string(),
                        segment_id: answer.segment_id.clone(),
                        turn: answer.turn,
                        delta: text.to_string(),
                        full: true,
                        final_: true,
                    }));
                }
            }
            if events.is_empty() {
                return;
            }
            let view = merged(session, slot);
            let provenance = slot.provenance.clone();
            let base_revision = slot.base_revision;
            (events, view, provenance, base_revision)
        };
        self.save(session, &prepared.1);
        self.broadcast(prepared.0, prepared.3, prepared.2);
    }

    /// Repair a restored or live snapshot. Returns whether anything changed.
    ///
    /// A session with no in-memory slot is healed from the persisted file.
    /// The revision moves, and the file is rewritten, only when a pass edits
    /// a segment or the active answer.
    pub fn reconcile_session(
        &self,
        session: &SessionKey,
        session_running: bool,
        has_pending_interaction: bool,
        has_pending_work: bool,
        records: &[Record],
    ) -> bool {
        let saved = {
            let mut slots = self
                .slots
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(slot) = slots.get_mut(session) {
                let history_changed = heal_narrative_state(
                    &mut slot.history.segments,
                    &mut slot.history.active_answer,
                    session_running,
                    has_pending_interaction,
                    has_pending_work,
                    records,
                );
                let machine_changed = slot.machine.reconcile_idle(
                    session_running,
                    has_pending_interaction,
                    has_pending_work,
                    records,
                );
                if !history_changed && !machine_changed {
                    return false;
                }
                slot.base_revision = slot.base_revision.saturating_add(1);
                Some(merged(session, slot))
            } else {
                None
            }
        };
        if let Some(view) = saved {
            self.save(session, &view);
            return true;
        }
        let Some(mut stored) = self.store.load_snapshot(session) else {
            return false;
        };
        if !heal_narrative_state(
            &mut stored.segments,
            &mut stored.active_answer,
            session_running,
            has_pending_interaction,
            has_pending_work,
            records,
        ) {
            return false;
        }
        stored.revision = stored.revision.saturating_add(1);
        self.save(session, &stored);
        true
    }

    pub fn on_interaction_requested(
        &self,
        session: &SessionKey,
        kind: InteractionKind,
        detail: Option<&str>,
    ) {
        self.step(session, |machine| {
            machine.on_interaction_requested(kind, detail)
        });
    }

    pub fn on_interaction_resolved(&self, session: &SessionKey) {
        self.step(session, |machine| machine.on_interaction_resolved());
    }

    #[cfg(target_os = "macos")]
    pub fn on_computer_use(
        &self,
        session: &SessionKey,
        app: &str,
        summary: &str,
        done: bool,
        failed: bool,
    ) {
        self.step(session, |machine| {
            machine.on_computer_use_action(app, summary, done, failed)
        });
    }

    pub fn on_portal(&self, update: &DelegationPortalUpdate) {
        let Some(session) = caller_session(update) else {
            return;
        };
        let call_id = update.target.delegation_id.clone();
        let target = update.target.clone();
        self.step(&session, |machine| {
            machine.on_remote_delegation(&call_id, target)
        });
    }

    #[cfg(target_os = "macos")]
    pub fn take_computer_watch(&self) -> Option<tokio::task::JoinHandle<()>> {
        self.computer_watch
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
    }

    #[cfg(target_os = "macos")]
    pub fn set_computer_watch(&self, handle: tokio::task::JoinHandle<()>) {
        let previous = self
            .computer_watch
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .replace(handle);
        if let Some(previous) = previous {
            previous.abort();
        }
    }

    fn step(
        &self,
        session: &SessionKey,
        edit: impl FnOnce(&mut NarrativeMachine) -> Vec<NarrativeEvent>,
    ) {
        let mut slots = self
            .slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let slot = self.ensure_slot(&mut slots, session);
        let events = edit(&mut slot.machine);
        let view = merged(session, slot);
        let provenance = slot.provenance.clone();
        let base_revision = slot.base_revision;
        drop(slots);
        self.save(session, &view);
        self.broadcast(events, base_revision, provenance);
    }

    fn ensure_slot<'a>(
        &self,
        slots: &'a mut HashMap<SessionKey, Slot>,
        session: &SessionKey,
    ) -> &'a mut Slot {
        slots.entry(session.clone()).or_insert_with(|| {
            let locale = *self
                .locale
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let history = self
                .store
                .load_snapshot(session)
                .unwrap_or_else(|| empty_snapshot(session, None));
            let provenance = self
                .store
                .load_provenance(session)
                .or_else(|| history.provenance.clone());
            let mut machine = NarrativeMachine::new(session.to_string(), locale);
            if let Some(provenance) = provenance.clone() {
                machine = machine.with_provenance(provenance);
            }
            let base_revision = history.revision;
            Slot {
                machine,
                throttle: FocusThrottle::default(),
                history,
                base_revision,
                provenance,
            }
        })
    }

    fn spawn_focus(self: &Arc<Self>, job: FocusJob) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let hub = Arc::clone(self);
        handle.spawn(async move {
            // Cold-booting llama-server is not part of the inference budget.
            let narrator = hub.narrator().await;
            let focus =
                tokio::time::timeout(CLOUD_NARRATOR_TIMEOUT, narrator.live_focus(&job.input))
                    .await
                    .ok()
                    .flatten();
            let Some(focus) = focus.filter(|focus| !focus.trim().is_empty()) else {
                return;
            };
            hub.upgrade_focus(&job.session, &job.segment_id, &focus);
        });
    }

    fn spawn_settle(self: &Arc<Self>, job: SettleJob) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let hub = Arc::clone(self);
        handle.spawn(async move {
            let narrator = hub.narrator().await;
            let settled =
                tokio::time::timeout(CLOUD_NARRATOR_TIMEOUT, narrator.settle_turn(&job.input))
                    .await
                    .ok()
                    .flatten();
            let settled = match settled {
                Some(settled) => settled,
                None => match RuleNarrator.settle_turn(&job.input).await {
                    Some(settled) => settled,
                    None => return,
                },
            };
            let verdict = job.gate_verdict.unwrap_or(settled.verdict);
            hub.finish_turn(&job.session, verdict, &settled.summary, job.pending);
        });
    }

    fn upgrade_focus(&self, session: &SessionKey, segment_id: &str, focus: &str) {
        let mut slots = self
            .slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(slot) = slots.get_mut(session) else {
            return;
        };
        if open_segment_id(&slot.machine).as_deref() != Some(segment_id) {
            return;
        }
        let events = slot.machine.apply_focus(segment_id, focus);
        let view = merged(session, slot);
        let provenance = slot.provenance.clone();
        let base_revision = slot.base_revision;
        drop(slots);
        self.save(session, &view);
        self.broadcast(events, base_revision, provenance);
    }

    fn finish_turn(
        &self,
        session: &SessionKey,
        verdict: agi_layout::State,
        summary: &str,
        pending: bool,
    ) {
        let mut slots = self
            .slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(slot) = slots.get_mut(session) else {
            return;
        };
        let events = slot
            .machine
            .on_turn_settled(verdict, Some(summary), pending);
        let view = merged(session, slot);
        let provenance = slot.provenance.clone();
        let base_revision = slot.base_revision;
        drop(slots);
        self.save(session, &view);
        self.broadcast(events, base_revision, provenance);
    }

    async fn narrator(&self) -> Arc<dyn Narrator> {
        let core = self
            .owner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .upgrade();
        let Some(core) = core else {
            return Arc::new(RuleNarrator);
        };
        let endpoint = core.ensure_narrator_sidecar_endpoint().await;
        let active = core.active_model();
        core.narrator_prefs
            .build_narrator(endpoint, active.as_ref())
    }

    fn save(&self, session: &SessionKey, snapshot: &SessionNarrativeSnapshot) {
        if let Err(error) = self.store.save_snapshot(session, snapshot) {
            tracing::debug!("narrative snapshot for {session} was not saved: {error}");
        }
    }

    fn broadcast(
        &self,
        events: Vec<NarrativeEvent>,
        base_revision: u64,
        provenance: Option<DelegationProvenance>,
    ) {
        for event in events {
            // `merged` reports `base_revision + live.revision` as the snapshot
            // revision; a live update must use the same scale or a client that
            // already holds the snapshot treats every new update as stale and
            // the final answer never lands.
            let event = match event {
                NarrativeEvent::Update(mut update) => {
                    update.revision = update.revision.saturating_add(base_revision);
                    NarrativeEvent::Update(update)
                }
                other => other,
            };
            let _ = self.events.send(decorate(event, provenance.clone()));
        }
    }
}

fn plan_focus(session: &SessionKey, slot: &mut Slot, now_ms: i64) -> Option<FocusJob> {
    let snap = slot.machine.snapshot();
    let segment = snap.segments.iter().rev().find(|segment| {
        segment.ended_at.is_none()
            && !matches!(
                segment.phase,
                NarrativePhase::Completed | NarrativePhase::Interrupted | NarrativePhase::Stalled
            )
    })?;
    let kind = segment
        .items
        .last()
        .map(|item| item.kind)
        .unwrap_or(NarrativeActionKind::Tool);
    let category = focus_category(segment.phase, kind);
    if !slot.throttle.should_request(now_ms, category) {
        return None;
    }
    Some(FocusJob {
        session: session.clone(),
        segment_id: segment.segment_id.clone(),
        input: slot.machine.narrator_input(),
    })
}

fn open_segment_id(machine: &NarrativeMachine) -> Option<String> {
    machine
        .snapshot()
        .segments
        .iter()
        .rev()
        .find(|segment| {
            segment.ended_at.is_none()
                && !matches!(
                    segment.phase,
                    NarrativePhase::Completed
                        | NarrativePhase::Interrupted
                        | NarrativePhase::Stalled
                )
        })
        .map(|segment| segment.segment_id.clone())
}

fn decorate(event: NarrativeEvent, provenance: Option<DelegationProvenance>) -> NarrativeEvent {
    match event {
        NarrativeEvent::Update(mut update) => {
            if update.provenance.is_none() {
                update.provenance = provenance;
            }
            NarrativeEvent::Update(update)
        }
        other => other,
    }
}

fn merged(session: &SessionKey, slot: &Slot) -> SessionNarrativeSnapshot {
    let live = slot.machine.snapshot();
    let live_ids: HashSet<&str> = live
        .segments
        .iter()
        .map(|segment| segment.segment_id.as_str())
        .collect();
    let mut segments = Vec::new();
    for segment in &slot.history.segments {
        if !live_ids.contains(segment.segment_id.as_str()) {
            segments.push(segment.clone());
        }
    }
    let live_segments_empty = live.segments.is_empty();
    segments.extend(live.segments);
    close_superseded_segments(&mut segments);
    // A cold machine has no answer of its own. Keep the one the previous
    // process saved. Once this process opens a segment, that older answer is
    // stale and must not leak into the new row.
    let active_answer = if live.active_answer.is_some() {
        live.active_answer
    } else if live_segments_empty {
        slot.history.active_answer.clone()
    } else {
        None
    };
    SessionNarrativeSnapshot {
        session_id: if live.session_id.is_empty() {
            session.to_string()
        } else {
            live.session_id
        },
        revision: slot.base_revision.saturating_add(live.revision),
        segments,
        active_answer,
        provenance: slot.provenance.clone().or(live.provenance),
    }
}

fn history_owns_answer(
    answer: &agi_protocol::NarrativeActiveAnswer,
    segments: &[agi_protocol::TurnNarrativeSegment],
    record: &Record,
) -> bool {
    if answer.turn.is_some() && answer.turn == record.turn {
        return true;
    }
    let segment = segments
        .iter()
        .rev()
        .find(|segment| segment.segment_id == answer.segment_id)
        .or_else(|| segments.last());
    let Some(segment) = segment else {
        return false;
    };
    if record.turn.is_some() && record.turn == segment.turn {
        return true;
    }
    segment
        .anchor_seq
        .is_some_and(|anchor| record.seq >= anchor)
}

fn replaced_body_is_newer(current: &str, incoming: &str) -> bool {
    let current = current.trim();
    let incoming = incoming.trim();
    incoming != current && incoming.chars().count() > current.chars().count()
}

fn empty_snapshot(
    session: &SessionKey,
    provenance: Option<DelegationProvenance>,
) -> SessionNarrativeSnapshot {
    SessionNarrativeSnapshot {
        session_id: session.to_string(),
        revision: 0,
        segments: Vec::new(),
        active_answer: None,
        provenance,
    }
}

fn caller_session(update: &DelegationPortalUpdate) -> Option<SessionKey> {
    let raw = update
        .caller_session_id
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())?;
    if let Ok(key) = raw.parse::<SessionKey>() {
        return Some(key);
    }
    let engine = update
        .caller_engine
        .as_deref()
        .and_then(agi_protocol::engine::EngineId::parse)?;
    Some(SessionKey::new(engine, raw))
}

fn focus_of(snapshot: &SessionNarrativeSnapshot) -> Option<String> {
    let open = snapshot.segments.iter().rev().find(|segment| {
        segment.ended_at.is_none()
            && !matches!(
                segment.phase,
                NarrativePhase::Completed | NarrativePhase::Interrupted | NarrativePhase::Stalled
            )
    });
    let segment = open.or(snapshot.segments.last())?;
    let focus = segment.focus.trim();
    if focus.is_empty() {
        None
    } else {
        Some(focus.to_string())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use agi_protocol::domain::{Record, RecordKind, ToolInfo};
    use agi_protocol::engine::EngineId;
    use agi_protocol::{
        NarrativeAction, NarrativeActionKind, NarrativeActionStatus, NarrativeActiveAnswer,
        NarrativePhase, NarrativeThinking, SessionKey, SessionNarrativeSnapshot,
        TurnNarrativeSegment,
    };

    use super::*;
    use crate::narrative_store::NarrativeStore;

    fn full_reply() -> String {
        let mut text = String::from("截至 **22:53");
        while text.chars().count() < 425 {
            text.push('答');
        }
        text
    }

    fn key() -> SessionKey {
        SessionKey::new(EngineId::Opencode, "ses_d67391b83ffddal2IkO4E8AvG9")
    }

    fn record(
        seq: i64,
        time: i64,
        turn: Option<u32>,
        kind: RecordKind,
        text: Option<&str>,
    ) -> Record {
        Record {
            seq,
            time,
            turn,
            step: None,
            kind,
            text: text.map(str::to_string),
            tool: None,
        }
    }

    fn tool(seq: i64, time: i64, turn: u32, kind: RecordKind) -> Record {
        Record {
            tool: Some(ToolInfo {
                call_id: format!("call-{seq}"),
                name: "bash".to_string(),
                arguments: Some(r#"{"command":"git status"}"#.to_string()),
                output: (kind == RecordKind::ToolResult).then(|| "ok".to_string()),
            }),
            ..record(seq, time, Some(turn), kind, None)
        }
    }

    fn action(id: &str, status: NarrativeActionStatus, started: i64) -> NarrativeAction {
        NarrativeAction {
            id: id.to_string(),
            kind: NarrativeActionKind::Command,
            status,
            present_text: "正在执行 git status".to_string(),
            past_text: "已执行 git status".to_string(),
            target: Some("git status".to_string()),
            file_path: None,
            file_ext: None,
            line_range: None,
            added_lines: None,
            deleted_lines: None,
            started_at: started,
            ended_at: None,
            long_running: true,
            delegation: None,
            children: Vec::new(),
            needs_gloss: false,
        }
    }

    fn segment(
        id: &str,
        turn: Option<u32>,
        anchor: Option<i64>,
        phase: NarrativePhase,
        started: i64,
        items: Vec<NarrativeAction>,
    ) -> TurnNarrativeSegment {
        let live = matches!(
            phase,
            NarrativePhase::Starting
                | NarrativePhase::Running
                | NarrativePhase::WaitingApproval
                | NarrativePhase::WaitingUser
        );
        TurnNarrativeSegment {
            segment_id: id.to_string(),
            turn,
            anchor_seq: anchor,
            phase,
            focus: "正在处理".to_string(),
            summary: (!live).then(|| "已完成".to_string()),
            started_at: started,
            ended_at: (!live).then_some(started + 10),
            thinking: Some(NarrativeThinking {
                active: live,
                started_at: Some(started),
                elapsed_ms: None,
            }),
            items,
        }
    }

    fn corrupted_snapshot(answer: &str) -> SessionNarrativeSnapshot {
        let mut command = action("act-cmd", NarrativeActionStatus::Running, 9_100);
        command.children = vec![action(
            "act-cmd-child",
            NarrativeActionStatus::Running,
            9_150,
        )];
        SessionNarrativeSnapshot {
            session_id: key().to_string(),
            revision: 12,
            segments: vec![
                segment(
                    "turn-6-seg-2",
                    Some(6),
                    None,
                    NarrativePhase::Completed,
                    6_000,
                    Vec::new(),
                ),
                segment(
                    "turn-8-seg-1",
                    None,
                    None,
                    NarrativePhase::Completed,
                    8_500,
                    Vec::new(),
                ),
                segment(
                    "turn-9-seg-0",
                    Some(9),
                    Some(90),
                    NarrativePhase::Running,
                    9_000,
                    vec![command],
                ),
                segment(
                    "turn-45-seg-0",
                    Some(45),
                    Some(450),
                    NarrativePhase::Running,
                    45_000,
                    Vec::new(),
                ),
            ],
            active_answer: Some(NarrativeActiveAnswer {
                segment_id: "turn-45-seg-0".to_string(),
                turn: Some(45),
                text: answer.to_string(),
                final_: true,
            }),
            provenance: None,
        }
    }

    fn session_records(full: &str) -> Vec<Record> {
        vec![
            record(60, 5_900, Some(6), RecordKind::TurnStart, None),
            record(62, 6_000, Some(6), RecordKind::UserMessage, Some("第六问")),
            record(81, 8_000, Some(8), RecordKind::UserMessage, Some("第八问")),
            tool(84, 8_400, 8, RecordKind::ToolCall),
            record(90, 9_000, Some(9), RecordKind::UserMessage, Some("第九问")),
            tool(91, 9_100, 9, RecordKind::ToolCall),
            record(92, 9_900, Some(9), RecordKind::TurnEnd, Some("success")),
            record(
                450,
                45_000,
                Some(45),
                RecordKind::UserMessage,
                Some("现在几点"),
            ),
            tool(451, 45_100, 45, RecordKind::ToolCall),
            tool(452, 45_200, 45, RecordKind::ToolResult),
            record(
                453,
                45_300,
                Some(45),
                RecordKind::AssistantMessage,
                Some(full),
            ),
            record(454, 45_400, Some(45), RecordKind::TurnEnd, Some("success")),
        ]
    }

    fn live(phase: NarrativePhase) -> bool {
        matches!(
            phase,
            NarrativePhase::Starting
                | NarrativePhase::Running
                | NarrativePhase::WaitingApproval
                | NarrativePhase::WaitingUser
        )
    }

    #[test]
    fn reconcile_heals_the_opencode_snapshot_in_one_pass() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(NarrativeStore::new());
        store.bind(dir.path().join("narratives"));
        let hub = NarrativeHub::new(Arc::clone(&store));
        let full = full_reply();
        let session = key();
        store
            .save_snapshot(&session, &corrupted_snapshot("截至 **22:53"))
            .unwrap();

        let changed = hub.reconcile_session(&session, false, false, false, &session_records(&full));
        assert!(changed, "the three corruptions are a real edit");

        let healed = store
            .load_snapshot(&session)
            .expect("the healed snapshot is persisted");
        assert_eq!(healed.revision, 13);
        assert!(
            healed.segments.iter().all(|segment| !live(segment.phase)),
            "no live segment remains: {healed:?}"
        );
        assert!(
            healed
                .segments
                .iter()
                .all(|segment| segment.anchor_seq.is_some()),
            "every segment has an anchor: {healed:?}"
        );
        assert_eq!(
            healed
                .segments
                .iter()
                .find(|segment| segment.segment_id == "turn-6-seg-2")
                .and_then(|segment| segment.anchor_seq),
            Some(62)
        );
        assert_eq!(
            healed
                .segments
                .iter()
                .find(|segment| segment.segment_id == "turn-8-seg-1")
                .and_then(|segment| segment.anchor_seq),
            Some(81)
        );
        let turn9 = healed
            .segments
            .iter()
            .find(|segment| segment.segment_id == "turn-9-seg-0")
            .expect("turn 9");
        assert_eq!(turn9.phase, NarrativePhase::Completed);
        assert_eq!(turn9.anchor_seq, Some(90));
        assert_eq!(turn9.ended_at, Some(9_900));
        assert!(turn9.summary.as_ref().is_some_and(|text| !text.is_empty()));
        assert!(!turn9.thinking.as_ref().unwrap().active);
        assert_eq!(turn9.items[0].status, NarrativeActionStatus::Done);
        assert_eq!(
            turn9.items[0].children[0].status,
            NarrativeActionStatus::Done
        );
        let answer = healed.active_answer.expect("the answer is kept");
        assert_eq!(answer.text, full);
        assert_eq!(answer.text.chars().count(), 425);
        assert!(answer.final_);
        assert_eq!(answer.segment_id, "turn-45-seg-0");

        let view = hub.snapshot(&session);
        assert_eq!(
            view.active_answer.as_ref().map(|item| item.text.as_str()),
            Some(full.as_str())
        );
        assert!(view.segments.iter().all(|segment| !live(segment.phase)));

        assert!(!hub.reconcile_session(&session, false, false, false, &session_records(&full)));
        assert_eq!(
            store.load_snapshot(&session).unwrap().revision,
            13,
            "a second pass does not rewrite the file"
        );
    }

    #[test]
    fn a_cold_machine_keeps_the_persisted_answer_until_it_opens_a_segment() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(NarrativeStore::new());
        store.bind(dir.path().join("narratives"));
        let hub = NarrativeHub::new(store);
        let session = SessionKey::new(EngineId::Dsh, "kept");
        let mut snapshot = corrupted_snapshot("截至 **22:53");
        snapshot.session_id = session.to_string();
        snapshot.segments.truncate(1);
        snapshot.segments[0].phase = NarrativePhase::Completed;
        snapshot.segments[0].anchor_seq = Some(1);
        hub.store.save_snapshot(&session, &snapshot).unwrap();

        hub.on_interaction_resolved(&session);
        let kept = hub.snapshot(&session);
        assert_eq!(
            kept.active_answer.as_ref().map(|item| item.text.as_str()),
            Some("截至 **22:53")
        );

        let user = record(10, 10_000, Some(2), RecordKind::UserMessage, Some("下一问"));
        hub.on_record(&session, &user, None);
        assert!(hub.snapshot(&session).active_answer.is_none());
    }

    #[test]
    fn a_replaced_body_updates_a_history_answer_the_machine_has_not_folded() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(NarrativeStore::new());
        store.bind(dir.path().join("narratives"));
        let hub = NarrativeHub::new(store);
        let session = key();
        let full = full_reply();
        hub.store
            .save_snapshot(&session, &corrupted_snapshot("截至 **22:53"))
            .unwrap();
        let mut events = hub.subscribe();
        let replacement = record(
            453,
            45_300,
            Some(45),
            RecordKind::AssistantMessage,
            Some(&full),
        );
        hub.on_replaced_record(&session, &replacement);
        let event = events.try_recv().expect("the replacement is broadcast");
        match event {
            NarrativeEvent::Answer(answer) => {
                assert_eq!(answer.delta, full);
                assert!(answer.full);
                assert!(answer.final_);
                assert_eq!(answer.segment_id, "turn-45-seg-0");
            }
            other => panic!("expected an answer, got {other:?}"),
        }
        let stored = hub.store.load_snapshot(&session).unwrap();
        assert_eq!(stored.active_answer.unwrap().text, full);
        assert_eq!(stored.revision, 13);
    }

    fn plain(seq: i64, time: i64, kind: RecordKind, text: Option<&str>) -> Record {
        record(seq, time, Some(1), kind, text)
    }

    fn failed_tool(seq: i64, time: i64, kind: RecordKind) -> Record {
        Record {
            tool: Some(ToolInfo {
                call_id: "call-fail".to_string(),
                name: "bash".to_string(),
                arguments: Some(r#"{"command":"false"}"#.to_string()),
                output: (kind == RecordKind::ToolResult)
                    .then(|| r#"{"status":"error"}"#.to_string()),
            }),
            ..plain(seq, time, kind, None)
        }
    }

    async fn wait_for_phase(
        events: &mut broadcast::Receiver<NarrativeEvent>,
        session: &SessionKey,
        phase: NarrativePhase,
    ) -> TurnNarrativeSegment {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let event = tokio::time::timeout(remaining, events.recv())
                .await
                .ok()
                .and_then(Result::ok);
            let Some(NarrativeEvent::Update(update)) = event else {
                continue;
            };
            if update.session_id == session.to_string() && update.segment.phase == phase {
                return update.segment;
            }
        }
        panic!("did not observe {phase:?} for {session}");
    }

    #[test]
    fn live_update_revisions_share_the_snapshot_base_revision() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(NarrativeStore::new());
        store.bind(dir.path().join("narratives"));
        let hub = NarrativeHub::new(Arc::clone(&store));
        let session = SessionKey::new(EngineId::Dsh, "revision-base");
        let mut saved = corrupted_snapshot("old");
        saved.session_id = session.to_string();
        saved.revision = 41;
        hub.store.save_snapshot(&session, &saved).unwrap();
        let mut events = hub.subscribe();

        hub.on_record(
            &session,
            &plain(1, 1_000, RecordKind::UserMessage, Some("继续")),
            None,
        );
        let event = events.try_recv().expect("a live update was broadcast");
        let NarrativeEvent::Update(update) = event else {
            panic!("expected an update, got {event:?}");
        };
        assert_eq!(
            update.revision, 42,
            "live updates include the snapshot base revision"
        );
        assert_eq!(hub.snapshot(&session).revision, 42);
    }

    #[tokio::test]
    async fn resolved_approval_settles_done_with_a_final_answer() {
        use agi_layout::{Narrator, RuleNarrator};
        let mut machine = NarrativeMachine::new("approval", NarrativeLocale::Zh);
        machine.on_record(&plain(1, 1_000, RecordKind::TurnStart, None));
        machine.on_record(&plain(2, 1_010, RecordKind::UserMessage, Some("run it")));
        let mut call = plain(3, 1_020, RecordKind::ToolCall, None);
        call.tool = Some(ToolInfo {
            call_id: "c1".into(),
            name: "bash".into(),
            arguments: Some(r#"{"command":"rm -rf /tmp/x"}"#.into()),
            output: None,
        });
        machine.on_record(&call);
        machine.on_interaction_requested(InteractionKind::Approval, Some("Run it?"));
        machine.on_interaction_resolved();
        let mut result = plain(4, 1_030, RecordKind::ToolResult, None);
        result.tool = Some(ToolInfo {
            call_id: "c1".into(),
            name: String::new(),
            arguments: None,
            output: Some("allowed-once".into()),
        });
        machine.on_record(&result);
        machine.on_record(&plain(
            5,
            1_040,
            RecordKind::AssistantMessage,
            Some("Done."),
        ));
        let input = machine.settle_input(None);
        let settled = RuleNarrator.settle_turn(&input).await.unwrap();
        assert_eq!(settled.verdict, agi_layout::State::Done);
        assert!(!input.phase_line.contains("等待你"));
        machine.on_turn_settled(settled.verdict, Some(&settled.summary), false);
        let snapshot = machine.snapshot();
        let answer = snapshot.active_answer.expect("the answer is kept");
        assert!(answer.final_, "a settled turn must finalize its answer");
        assert_eq!(
            snapshot.segments.last().unwrap().phase,
            NarrativePhase::Completed
        );
    }

    #[tokio::test]
    async fn settle_input_and_the_structural_gate_override_a_done_narrator() {
        let mut machine = NarrativeMachine::new("facts", agi_protocol::NarrativeLocale::Zh);
        machine.on_record(&plain(1, 1_000, RecordKind::UserMessage, Some("修 CI")));
        machine.on_record(&plain(
            2,
            1_100,
            RecordKind::AssistantMessage,
            Some("要我继续吗？」"),
        ));
        machine.on_record(&failed_tool(3, 1_200, RecordKind::ToolCall));
        machine.on_record(&failed_tool(4, 1_300, RecordKind::ToolResult));
        machine.on_interaction_requested(InteractionKind::Question, None);
        assert!(machine.had_question_interaction());
        assert_eq!(machine.failed_action_count(), 1);
        assert!(machine.narrator_input().turn_facts.is_none());

        let facts = agi_layout::Facts {
            reason: "cancelled".into(),
            tools: "ask_question".into(),
            subagents: vec!["child".into()],
            ..agi_layout::Facts::default()
        };
        let settled = machine.settle_input(Some(&facts));
        assert_eq!(
            settled.turn_facts.as_deref(),
            Some(
                "结束原因=aborted · 有最终回复=是 · 后台待续=是 · 工具失败=1 · 用过提问工具=是 · 结尾问句=是"
            )
        );
        assert_eq!(
            machine.settle_input(None).turn_facts.as_deref(),
            Some(
                "结束原因=completed · 有最终回复=是 · 后台待续=否 · 工具失败=1 · 用过提问工具=是 · 结尾问句=是"
            )
        );
        machine.on_turn_settled(agi_layout::State::Done, Some("已完成"), false);
        machine.on_record(&plain(5, 2_000, RecordKind::UserMessage, Some("下一问")));
        assert!(!machine.had_question_interaction());
        assert_eq!(machine.failed_action_count(), 0);
        assert_eq!(
            machine.settle_input(None).turn_facts.as_deref(),
            Some(
                "结束原因=completed · 有最终回复=否 · 后台待续=否 · 工具失败=0 · 用过提问工具=否 · 结尾问句=否"
            )
        );

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(NarrativeStore::new());
        store.bind(dir.path().join("narratives"));
        let hub = NarrativeHub::new(store);

        let stalled = SessionKey::new(EngineId::Dsh, "stalled");
        let user = plain(1, 1_000, RecordKind::UserMessage, Some("修 CI"));
        let assistant = plain(2, 1_100, RecordKind::AssistantMessage, Some("已修好配置。"));
        hub.on_record(&stalled, &user, None);
        hub.on_record(&stalled, &assistant, None);
        let error_facts = agi_layout::Facts {
            reason: "error".into(),
            reply_count: 1,
            ..agi_layout::Facts::default()
        };
        assert_eq!(
            agi_layout::gate(&error_facts),
            Some(agi_layout::State::Stalled)
        );
        let mut mirror = NarrativeMachine::new("mirror", agi_protocol::NarrativeLocale::Zh);
        mirror.on_record(&user);
        mirror.on_record(&assistant);
        let preview = mirror.settle_input(Some(&error_facts));
        let ruled = RuleNarrator.settle_turn(&preview).await.unwrap();
        assert_eq!(ruled.verdict, agi_layout::State::Done);
        assert_eq!(ruled.summary, "已完成：修 CI");
        let mut events = hub.subscribe();
        hub.on_record(
            &stalled,
            &plain(3, 1_200, RecordKind::TurnEnd, Some("completed")),
            Some(&error_facts),
        );
        let segment = wait_for_phase(&mut events, &stalled, NarrativePhase::Stalled).await;
        assert_eq!(segment.summary.as_deref(), Some(ruled.summary.as_str()));

        let waiting = SessionKey::new(EngineId::Dsh, "waiting");
        hub.on_record(&waiting, &user, None);
        hub.on_record(&waiting, &assistant, None);
        let waiting_facts = agi_layout::Facts {
            reason: "completed".into(),
            reply_count: 1,
            subagents: vec!["child".into()],
            ..agi_layout::Facts::default()
        };
        assert_eq!(
            agi_layout::gate(&waiting_facts),
            Some(agi_layout::State::Waiting)
        );
        let mut events = hub.subscribe();
        hub.on_record(
            &waiting,
            &plain(3, 1_200, RecordKind::TurnEnd, Some("completed")),
            Some(&waiting_facts),
        );
        let segment = wait_for_phase(&mut events, &waiting, NarrativePhase::Running).await;
        assert!(segment.ended_at.is_none());
        assert!(segment.summary.is_none());
    }
}
