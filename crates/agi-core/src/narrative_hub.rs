//! Per-session narrative machines, beside the kernel's event loop.
//!
//! The fast path (`on_record`, the store write, the broadcast) stays on the
//! caller. A narrator call is a spawned task: a slow model must not stall the
//! record that just arrived. When that task has no runtime — a plain unit
//! test folding records — the rule sentence already on the segment stands.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, Weak};

use agi_layout::{
    focus_category, FocusThrottle, NarrativeEvent, NarrativeMachine, Narrator, NarratorInput,
    RuleNarrator, CLOUD_NARRATOR_TIMEOUT,
};
use agi_protocol::domain::{InteractionKind, Record, RecordKind};
use agi_protocol::{
    DelegationProvenance, NarrativeActionKind, NarrativeLocale, NarrativePhase, SessionKey,
    SessionNarrativeSnapshot,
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
                input: slot.machine.narrator_input(),
                pending: facts
                    .is_some_and(|facts| !facts.subagents.is_empty() || !facts.jobs.is_empty()),
            });
            let view = merged(session, slot);
            let provenance = slot.provenance.clone();
            drop(slots);
            self.save(session, &view);
            self.broadcast(events, provenance);
            (focus, settle)
        };
        if let Some(focus) = job.0 {
            self.spawn_focus(focus);
        }
        if let Some(settle) = job.1 {
            self.spawn_settle(settle);
        }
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
        drop(slots);
        self.save(session, &view);
        self.broadcast(events, provenance);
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
            let narrator = hub.narrator();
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
            let narrator = hub.narrator();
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
            hub.finish_turn(&job.session, settled.verdict, &settled.summary, job.pending);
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
        drop(slots);
        self.save(session, &view);
        self.broadcast(events, provenance);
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
        drop(slots);
        self.save(session, &view);
        self.broadcast(events, provenance);
    }

    fn narrator(&self) -> Arc<dyn Narrator> {
        self.owner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .upgrade()
            .map(|core| {
                core.narrator_prefs
                    .build_narrator(core.narrator_sidecar_endpoint())
            })
            .unwrap_or_else(|| Arc::new(RuleNarrator))
    }

    fn save(&self, session: &SessionKey, snapshot: &SessionNarrativeSnapshot) {
        if let Err(error) = self.store.save_snapshot(session, snapshot) {
            tracing::debug!("narrative snapshot for {session} was not saved: {error}");
        }
    }

    fn broadcast(&self, events: Vec<NarrativeEvent>, provenance: Option<DelegationProvenance>) {
        for event in events {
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
    segments.extend(live.segments);
    SessionNarrativeSnapshot {
        session_id: if live.session_id.is_empty() {
            session.to_string()
        } else {
            live.session_id
        },
        revision: slot.base_revision.saturating_add(live.revision),
        segments,
        active_answer: live.active_answer,
        provenance: slot.provenance.clone().or(live.provenance),
    }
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
