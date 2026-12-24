//! The OpenCode engine adapter.
//!
//! OpenCode is not spawned by AGI Mizar: it is a local HTTP server that the
//! desktop app, the TUI and this adapter share. The adapter therefore has two
//! halves:
//!
//! - the [`Engine`] implementation, which answers session/record/prompt calls by
//!   talking to `/api/*` and by projecting messages through [`crate::projection`];
//! - a supervisor that keeps the service alive, consumes `/api/event`, and turns
//!   those events into the host's [`EngineEvent`] stream (sessions, records,
//!   approvals, questions, status).
//!
//! The phone still talks only to AGI Mizar. Nothing here opens a port.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use agi_engine::{
    Answer, Engine, EngineError, EngineEvent, FrozenPromptSettings, GoalPlan, Plan, PlanStep,
    PromptAcceptance, PromptMode, PromptTurnConfig, PromptTurnObservation, PromptTurnReceipt,
};
use agi_protocol::api::{ModelUsage, UsageDay};
use agi_protocol::domain::{
    ActivityEntry, ActivityKind, Balance, ContextPressure, DeliveredFile, Interaction,
    InteractionKind, ModelInfo, PermissionPreset, Record, RecordKind, Session, SessionKey,
    SessionStats, Workspace,
};
use agi_protocol::engine::{Capabilities, EngineId};
use agi_protocol::usage::{
    CacheHit, ModelPair, ModelSelection, SessionUsage, Throughput, TokenUsage, UsageContext,
};
use async_trait::async_trait;
use chrono::{Datelike, Local, TimeZone, Timelike};
use serde_json::{json, Value};
use tokio::sync::broadcast;

use crate::mapping;
use crate::projection::{self, Projection, SeqMode};
use crate::service::{Service, ServiceError};

/// How the adapter reaches OpenCode.
#[derive(Debug, Clone, Default)]
pub struct OpenCodeConfig {
    /// An explicit server, for a standalone or remote instance.
    pub url: Option<String>,
    /// The password for that server.
    pub password: Option<String>,
}

/// One discovery attempt's answer.
#[derive(Debug, Clone)]
struct Health {
    connected: bool,
    detail: Option<String>,
    version: Option<String>,
}

impl Default for Health {
    fn default() -> Self {
        Self {
            connected: false,
            detail: Some("OpenCode service is not connected".to_string()),
            version: None,
        }
    }
}

/// A pending approval or question, kept with the raw form so it can be answered.
#[derive(Clone)]
struct PendingInteraction {
    kind: InteractionKind,
    session_id: String,
    form: Option<Value>,
}

/// Everything the supervisor learns between requests.
#[derive(Default)]
struct Cache {
    /// Raw `Session.Info` rows by OpenCode id.
    sessions: HashMap<String, Value>,
    /// Sessions the server says are running.
    running: HashSet<String>,
    /// The last turn count seen for a session.
    turns: HashMap<String, u32>,
    /// The last context reading for a session.
    contexts: HashMap<String, ContextPressure>,
    /// The projected records, for paging without refetching in the same tick.
    projections: HashMap<String, Projection>,
    /// `(message, part)` to a debug signature, for new/changed record emission.
    seen: HashMap<String, BTreeMap<(String, u32), String>>,
    /// Activity rows for the running turn.
    activities: HashMap<String, Vec<ActivityEntry>>,
    activity_seq: HashMap<String, i64>,
    /// The turn the activity rows belong to.
    active_turn: HashMap<String, u32>,
    /// Pending interactions by host-facing id.
    interactions: HashMap<String, PendingInteraction>,
    /// Request id -> OpenCode message id, for stable-operation lookups.
    operations: HashMap<String, String>,
}

/// How often a streamed assistant body is re-read. OpenCode emits a
/// `session.text.delta` per token; one read per burst is enough for the phone.
const TEXT_REFRESH_INTERVAL: Duration = Duration::from_millis(350);
/// How often a quiet session is compared with the server. Short turns can
/// finish between SSE events, so this is tighter than the old 30s pass.
const RECONCILE_INTERVAL: Duration = Duration::from_secs(15);
const INFO_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// Coalesces message re-reads so a burst of SSE events cannot stall the stream.
#[derive(Default)]
struct RefreshGate {
    /// Sessions whose `refresh_records` task is currently running.
    inflight: HashSet<String>,
    /// A follow-up read requested while one was already running.
    pending: HashMap<String, RefreshFollowUp>,
    /// Sessions whose streamed text changed and needs one throttled re-read.
    text_dirty: HashSet<String>,
    /// Bumped whenever a session is marked running, including a continuation
    /// that was already running. An idle announcement that captured an older
    /// value is dropped, so a turn that restarted mid-read stays running.
    running_epoch: HashMap<String, u64>,
}

/// One queued re-read. Flags only upgrade: a later request cannot clear
/// `wait_for_end` or `announce_after` that an earlier request already asked for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct RefreshFollowUp {
    /// The follow-up must wait until the latest turn has a `TurnEnd`.
    wait_for_end: bool,
    /// After that read, publish `running = false` if `running_epoch` still
    /// matches the generation captured when the idle announcement was scheduled.
    announce_after: bool,
    /// Generation captured when this idle announcement was scheduled.
    running_epoch: u64,
}

/// OR-merge. A plain text refresh must not clear an idle announcement or move
/// its captured epoch backwards.
fn merge_follow_up(slot: RefreshFollowUp, incoming: RefreshFollowUp) -> RefreshFollowUp {
    let running_epoch = if incoming.announce_after {
        slot.running_epoch.max(incoming.running_epoch)
    } else {
        slot.running_epoch
    };
    RefreshFollowUp {
        wait_for_end: slot.wait_for_end || incoming.wait_for_end,
        announce_after: slot.announce_after || incoming.announce_after,
        running_epoch,
    }
}

enum ServiceProbe {
    Healthy,
    Failed,
    TimedOut,
}

/// The OpenCode adapter. One instance per computer.
pub struct OpenCodeEngine {
    config: OpenCodeConfig,
    service: Mutex<Option<Service>>,
    health: Mutex<Health>,
    events: broadcast::Sender<EngineEvent>,
    cache: Mutex<Cache>,
    refresh_gate: Mutex<RefreshGate>,
    seq_mode: SeqMode,
}

impl OpenCodeEngine {
    /// Build the adapter and start its supervisor. The caller keeps the `Arc`.
    pub fn new(config: OpenCodeConfig) -> Arc<Self> {
        let (events, _) = broadcast::channel(512);
        let engine = Arc::new(Self {
            config,
            service: Mutex::new(None),
            health: Mutex::new(Health::default()),
            events,
            cache: Mutex::new(Cache::default()),
            refresh_gate: Mutex::new(RefreshGate::default()),
            seq_mode: SeqMode::Timestamp,
        });
        let runner = Arc::clone(&engine);
        tokio::spawn(async move { runner.run().await });
        engine
    }

    fn cache(&self) -> std::sync::MutexGuard<'_, Cache> {
        self.cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn refresh_gate(&self) -> std::sync::MutexGuard<'_, RefreshGate> {
        self.refresh_gate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn note_text_delta(&self, session_id: &str) {
        self.refresh_gate()
            .text_dirty
            .insert(session_id.to_string());
    }

    fn clear_text_dirty(&self, session_id: &str) {
        self.refresh_gate().text_dirty.remove(session_id);
    }

    fn drain_text_dirty(&self) -> Vec<String> {
        self.refresh_gate().text_dirty.drain().collect()
    }

    /// Read one session's messages off the event loop. A second request for the
    /// same session waits and runs once after the current read, so a delta
    /// burst cannot stack HTTP calls or fill the SSE channel.
    ///
    /// `announce_after` publishes `running = false` only after that read returns.
    /// Doing it earlier lets `SessionUpdated` reach Core before the finishing
    /// `AssistantMessage` and `TurnEnd`, and Core then settles the open segment
    /// as interrupted.
    fn schedule_records(
        self: &Arc<Self>,
        service: Service,
        session_id: String,
        wait_for_end: bool,
        announce_after: bool,
    ) {
        let request = {
            let mut gate = self.refresh_gate();
            let running_epoch = if announce_after {
                gate.running_epoch.get(&session_id).copied().unwrap_or(0)
            } else {
                0
            };
            let incoming = RefreshFollowUp {
                wait_for_end,
                announce_after,
                running_epoch,
            };
            if gate.inflight.contains(&session_id) {
                let merged = merge_follow_up(
                    gate.pending.get(&session_id).copied().unwrap_or_default(),
                    incoming,
                );
                gate.pending.insert(session_id, merged);
                return;
            }
            gate.inflight.insert(session_id.clone());
            incoming
        };
        let engine = Arc::clone(self);
        tokio::spawn(async move {
            let mut request = request;
            loop {
                engine
                    .refresh_records(&service, &session_id, request.wait_for_end)
                    .await;
                if request.announce_after {
                    engine
                        .announce_idle_if_current(&service, &session_id, request.running_epoch)
                        .await;
                }
                let next = {
                    let mut gate = engine.refresh_gate();
                    if let Some(next) = gate.pending.remove(&session_id) {
                        Some(next)
                    } else {
                        gate.inflight.remove(&session_id);
                        None
                    }
                };
                let Some(next) = next else { break };
                request = next;
            }
        });
    }

    fn bump_running_epoch(&self, session_id: &str) {
        let mut gate = self.refresh_gate();
        let slot = gate
            .running_epoch
            .entry(session_id.to_string())
            .or_insert(0);
        *slot = slot.saturating_add(1);
    }

    fn running_epoch_of(&self, session_id: &str) -> u64 {
        self.refresh_gate()
            .running_epoch
            .get(session_id)
            .copied()
            .unwrap_or(0)
    }

    /// Drop `running` and emit `SessionUpdated` after the finishing records.
    /// A newer epoch means a turn started during the read: leave that turn
    /// running, and republish if the idle event already went out stale.
    async fn announce_idle_if_current(
        &self,
        service: &Service,
        session_id: &str,
        captured_epoch: u64,
    ) {
        if self.running_epoch_of(session_id) != captured_epoch {
            return;
        }
        self.cache().running.remove(session_id);
        if self.running_epoch_of(session_id) != captured_epoch {
            self.cache().running.insert(session_id.to_string());
            return;
        }
        self.refresh_one(service, session_id).await;
        if self.running_epoch_of(session_id) != captured_epoch
            && self.cache().running.contains(session_id)
        {
            self.refresh_one(service, session_id).await;
        }
    }

    async fn probe_service(&self, service: &Service) -> ServiceProbe {
        match tokio::time::timeout(INFO_PROBE_TIMEOUT, service.info()).await {
            Ok(Ok(_)) => ServiceProbe::Healthy,
            Ok(Err(_)) => ServiceProbe::Failed,
            Err(_) => ServiceProbe::TimedOut,
        }
    }

    fn health(&self) -> std::sync::MutexGuard<'_, Health> {
        self.health
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn service_slot(&self) -> std::sync::MutexGuard<'_, Option<Service>> {
        self.service
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn emit(&self, event: EngineEvent) {
        let _ = self.events.send(event);
    }

    fn set_health(&self, connected: bool, detail: Option<String>, version: Option<String>) {
        let changed = {
            let mut health = self.health();
            let changed = health.connected != connected;
            health.connected = connected;
            health.detail = detail.clone();
            if version.is_some() {
                health.version = version;
            }
            changed
        };
        if changed {
            self.emit(EngineEvent::StatusChanged { connected, detail });
        }
    }

    async fn run(self: Arc<Self>) {
        loop {
            if !self.ensure_service().await {
                tokio::time::sleep(Duration::from_secs(5)).await;
                continue;
            }
            self.event_loop().await;
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }

    /// Probe the registered service, discovering it again when needed.
    async fn ensure_service(&self) -> bool {
        let existing = self.service_slot().clone();
        if let Some(service) = existing {
            match tokio::time::timeout(Duration::from_secs(5), service.info()).await {
                Ok(Ok(info)) => {
                    let version = info
                        .get("version")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    let detail = Some(format!(
                        "OpenCode {} at {}",
                        version.as_deref().unwrap_or("unknown"),
                        service.base_url()
                    ));
                    self.set_health(true, detail, version);
                    return true;
                }
                Ok(Err(error)) => {
                    self.set_health(
                        false,
                        Some(format!("OpenCode service is not answering: {error}")),
                        None,
                    );
                }
                Err(_) => {
                    self.set_health(false, Some("OpenCode service timed out".to_string()), None);
                }
            }
            *self.service_slot() = None;
        }

        match Service::discover(self.config.url.clone(), self.config.password.clone()) {
            Ok(service) => match tokio::time::timeout(Duration::from_secs(5), service.info()).await
            {
                Ok(Ok(info)) => {
                    let version = info
                        .get("version")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    let detail = Some(format!(
                        "OpenCode {} at {}",
                        version.as_deref().unwrap_or("unknown"),
                        service.base_url()
                    ));
                    *self.service_slot() = Some(service);
                    self.set_health(true, detail, version);
                    true
                }
                Ok(Err(error)) => {
                    self.set_health(false, Some(error.to_string()), None);
                    false
                }
                Err(_) => {
                    self.set_health(false, Some("OpenCode service timed out".to_string()), None);
                    false
                }
            },
            Err(error) => {
                self.set_health(false, Some(error.to_string()), None);
                false
            }
        }
    }

    async fn service(&self) -> Result<Service, EngineError> {
        let existing = self.service_slot().clone();
        if let Some(service) = existing {
            return Ok(service);
        }
        if self.ensure_service().await {
            let existing = self.service_slot().clone();
            if let Some(service) = existing {
                return Ok(service);
            }
        }
        Err(not_connected())
    }

    async fn seed(&self, service: &Service) {
        let _stale = self.refresh_sessions(service).await;
        self.refresh_interactions(service).await;
    }

    async fn event_loop(self: &Arc<Self>) {
        let Ok(service) = self.service().await else {
            return;
        };
        // Subscribe before the seed read: a prompt that arrives while the seed
        // is listing sessions must not fall into a gap with no event stream.
        let (handle, mut events) = service.spawn_events();
        let _guard = AbortTask(handle);
        let text_flush = {
            let engine = Arc::clone(self);
            let flush_service = service.clone();
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(TEXT_REFRESH_INTERVAL);
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    tick.tick().await;
                    for session_id in engine.drain_text_dirty() {
                        engine.schedule_records(flush_service.clone(), session_id, false, false);
                    }
                }
            })
        };
        let _text_flush = AbortTask(text_flush);
        self.seed(&service).await;
        let mut interval = tokio::time::interval(RECONCILE_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // `interval` fires immediately. The seed read just happened, so drop
        // that first tick and wait a full period before reconciling.
        interval.tick().await;
        let mut info_failures: u32 = 0;
        loop {
            tokio::select! {
                event = events.recv() => {
                    let Some(event) = event else { break };
                    if !self.handle_event(&service, event).await {
                        break;
                    }
                }
                _ = interval.tick() => {
                    match self.probe_service(&service).await {
                        ServiceProbe::Healthy => info_failures = 0,
                        ServiceProbe::TimedOut => break,
                        ServiceProbe::Failed => {
                            info_failures = info_failures.saturating_add(1);
                            if info_failures >= 2 {
                                break;
                            }
                            continue;
                        }
                    }
                    self.reconcile(&service).await;
                }
            }
        }
    }

    /// One server event. `false` means the stream is gone and the supervisor
    /// should rediscover and resubscribe.
    async fn handle_event(self: &Arc<Self>, service: &Service, event: Value) -> bool {
        let event_type = event.get("type").and_then(Value::as_str).unwrap_or("");
        if event_type == "probe.stream_error" {
            let message = event
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("event stream failed");
            self.set_health(
                false,
                Some(format!("OpenCode event stream: {message}")),
                None,
            );
            return false;
        }
        if event_type == "probe.stream_end" {
            return false;
        }
        let data = event.get("data").unwrap_or(&Value::Null);
        let session_id = session_id_of(data);

        if event_marks_running(event_type) {
            if let Some(session_id) = &session_id {
                // Bump even when the session is already running. A continuation
                // (`synthetic` / `step.started`) must invalidate an in-flight
                // idle announcement that captured the previous epoch.
                self.bump_running_epoch(session_id);
                let inserted = self.cache().running.insert(session_id.clone());
                // Step and synthetic wakes only announce when the session was
                // idle. Inbox and execution start announce every time, because
                // that is the moment the phone should show a new user message.
                let announce =
                    inserted || !matches!(event_type, "session.synthetic" | "session.step.started");
                if announce {
                    self.refresh_one(service, session_id).await;
                }
            }
        }

        match event_type {
            "session.created"
            | "session.updated"
            | "session.renamed"
            | "session.unarchived"
            | "session.forked"
            | "session.agent.selected"
            | "session.model.selected"
            | "session.moved"
            | "session.metadata.updated" => {
                if let Some(session_id) = &session_id {
                    self.refresh_one(service, session_id).await;
                }
            }
            "session.archived" | "session.deleted" => {
                if let Some(session_id) = &session_id {
                    self.forget_session(session_id).await;
                }
            }
            "session.execution.started" => {
                if let Some(session_id) = &session_id {
                    self.schedule_records(service.clone(), session_id.clone(), false, false);
                }
            }
            "session.execution.succeeded"
            | "session.execution.failed"
            | "session.execution.interrupted"
            | "session.idle" => {
                if let Some(session_id) = &session_id {
                    // Keep `running` until the spawned read has emitted the
                    // final assistant message and `TurnEnd`.
                    self.schedule_records(service.clone(), session_id.clone(), true, true);
                }
            }
            "session.status" => {
                if let Some(session_id) = &session_id {
                    if let Some(running) = session_status_running(data) {
                        let was = self.cache().running.contains(session_id);
                        if was != running {
                            if running {
                                self.bump_running_epoch(session_id);
                                self.cache().running.insert(session_id.clone());
                                self.refresh_one(service, session_id).await;
                                self.schedule_records(
                                    service.clone(),
                                    session_id.clone(),
                                    false,
                                    false,
                                );
                            } else {
                                self.schedule_records(
                                    service.clone(),
                                    session_id.clone(),
                                    true,
                                    true,
                                );
                            }
                        }
                    }
                }
            }
            "session.text.started" => {
                if let Some(session_id) = &session_id {
                    self.push_activity(session_id, ActivityKind::Output, "writing", "");
                }
            }
            "session.text.delta" => {
                if let Some(session_id) = &session_id {
                    let text = data.get("delta").and_then(Value::as_str).unwrap_or("");
                    self.push_activity(session_id, ActivityKind::Output, "writing", text);
                    self.note_text_delta(session_id);
                }
            }
            "session.text.ended" => {
                if let Some(session_id) = &session_id {
                    self.clear_text_dirty(session_id);
                }
            }
            "session.reasoning.delta" => {
                if let Some(session_id) = &session_id {
                    let text = data.get("delta").and_then(Value::as_str).unwrap_or("");
                    self.push_activity(session_id, ActivityKind::Thinking, "thinking", text);
                }
            }
            "session.tool.called" => {
                if let Some(session_id) = &session_id {
                    let name = data.get("name").and_then(Value::as_str).unwrap_or("tool");
                    self.push_activity(session_id, ActivityKind::Tool, name, &data.to_string());
                }
            }
            "session.tool.success" | "session.tool.failed" => {
                if let Some(session_id) = &session_id {
                    let name = data.get("name").and_then(Value::as_str).unwrap_or("tool");
                    self.push_activity(session_id, ActivityKind::Output, name, "");
                }
            }
            "shell.started" | "session.shell.started" | "shell.created" => {
                if let Some(session_id) = &session_id {
                    let command = data.get("command").and_then(Value::as_str).unwrap_or("");
                    self.push_activity(session_id, ActivityKind::Command, "shell", command);
                }
            }
            "shell.exited" | "shell.deleted" | "session.shell.ended" => {
                if let Some(session_id) = &session_id {
                    self.push_activity(session_id, ActivityKind::Output, "shell", "");
                }
            }
            "session.usage.updated" | "session.permissions" => {
                if let Some(session_id) = &session_id {
                    self.refresh_one(service, session_id).await;
                }
            }
            "permission.asked" => {
                if let Some(interaction) = mapping::interaction_from_permission(&event) {
                    self.remember_interaction(interaction, None);
                }
            }
            "permission.replied" => {
                if let Some(request_id) = data.get("requestID").and_then(Value::as_str) {
                    self.resolve_interaction(&format!("opencode:{request_id}"));
                }
            }
            "form.created" => {
                if let Some(form) = data.get("form").cloned() {
                    if let Some(interaction) = mapping::interaction_from_form(&form) {
                        self.remember_interaction(interaction, Some(form));
                    } else {
                        self.emit(EngineEvent::Notice {
                            level: "info".to_string(),
                            message:
                                "OpenCode asked a free-text question; answer it on the computer"
                                    .to_string(),
                        });
                    }
                }
            }
            "form.replied" => {
                if let Some(form_id) = data.get("id").and_then(Value::as_str) {
                    self.resolve_interaction(&format!("opencode:{form_id}"));
                }
            }
            _ => {}
        }
        if let Some(session_id) = session_id.as_deref() {
            if event_refreshes_records(event_type) {
                self.schedule_records(service.clone(), session_id.to_string(), false, false);
            }
        }
        true
    }

    async fn reconcile(self: &Arc<Self>, service: &Service) {
        let stale = self.refresh_sessions(service).await;
        let mut targets: HashSet<String> = self.cache().running.iter().cloned().collect();
        targets.extend(stale);
        for session_id in targets {
            self.schedule_records(service.clone(), session_id, false, false);
        }
        self.refresh_interactions(service).await;
    }

    /// Refresh the session list. The returned ids are the ones whose
    /// `time.updated` moved or whose running bit flipped, so a short turn that
    /// never stayed in `cache.running` is still re-read.
    async fn refresh_sessions(&self, service: &Service) -> Vec<String> {
        let raw = match service.list_sessions(false).await {
            Ok(raw) => raw,
            Err(error) => {
                tracing::warn!(%error, "OpenCode session list failed");
                return Vec::new();
            }
        };
        let active = match service.active_sessions().await {
            Ok(value) => parse_active(&value),
            Err(_) => self.cache().running.clone(),
        };
        let old: HashMap<String, Value> = self.cache().sessions.clone();
        let old_running = self.cache().running.clone();
        let new_ids: HashSet<String> = raw
            .iter()
            .filter_map(mapping::raw_session_id)
            .map(str::to_string)
            .collect();
        {
            let mut cache = self.cache();
            for value in &raw {
                if let Some(id) = mapping::raw_session_id(value) {
                    cache.sessions.insert(id.to_string(), value.clone());
                }
            }
            cache.running = active.clone();
        }
        for id in old.keys().filter(|id| !new_ids.contains(*id)) {
            self.emit(EngineEvent::SessionRemoved(SessionKey::new(
                EngineId::Opencode,
                id.clone(),
            )));
        }
        let mut stale = Vec::new();
        for value in &raw {
            let Some(id) = mapping::raw_session_id(value) else {
                continue;
            };
            let diff = session_refresh_diff(
                old.get(id),
                value,
                old_running.contains(id),
                active.contains(id),
            );
            if diff.records_stale {
                stale.push(id.to_string());
            }
            if !diff.emit_updated {
                continue;
            }
            if let Some(session) = self.session_from_raw(value) {
                self.emit(EngineEvent::SessionUpdated(session));
            }
        }
        stale
    }

    async fn refresh_one(&self, service: &Service, session_id: &str) {
        match service.session(session_id).await {
            Ok(value) => {
                if let Some(id) = mapping::raw_session_id(&value) {
                    self.cache().sessions.insert(id.to_string(), value.clone());
                }
                if let Some(session) = self.session_from_raw(&value) {
                    self.emit(EngineEvent::SessionUpdated(session));
                }
            }
            Err(error) => {
                if is_not_found(&error) {
                    self.forget_session(session_id).await;
                } else {
                    tracing::warn!(%error, session = session_id, "OpenCode session read failed");
                }
            }
        }
    }

    async fn forget_session(&self, session_id: &str) {
        let key = SessionKey::new(EngineId::Opencode, session_id);
        {
            let mut cache = self.cache();
            cache.sessions.remove(session_id);
            cache.running.remove(session_id);
            cache.turns.remove(session_id);
            cache.contexts.remove(session_id);
            cache.projections.remove(session_id);
            cache.seen.remove(session_id);
            cache.activities.remove(session_id);
            cache.activity_seq.remove(session_id);
            cache.active_turn.remove(session_id);
            cache
                .interactions
                .retain(|_, pending| pending.session_id != session_id);
        }
        self.emit(EngineEvent::SessionRemoved(key));
    }

    /// Read, project and announce new/changed records for one session.
    async fn refresh_records(&self, service: &Service, session_id: &str, wait_for_end: bool) {
        let deadline = Instant::now() + Duration::from_secs(2);
        let projection = loop {
            let messages = match service.messages(session_id).await {
                Ok(messages) => messages,
                Err(error) => {
                    tracing::warn!(%error, session = session_id, "OpenCode message read failed");
                    return;
                }
            };
            let projection = projection::project(&messages, self.seq_mode);
            if !wait_for_end || has_turn_end(&projection) || Instant::now() >= deadline {
                break projection;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        };

        let key = SessionKey::new(EngineId::Opencode, session_id);
        let mut fresh = Vec::new();
        {
            let mut cache = self.cache();
            cache.turns.insert(session_id.to_string(), projection.turns);
            let seen = cache.seen.entry(session_id.to_string()).or_default();
            if seen.is_empty() {
                // The first live refresh is not a history replay. Seed every
                // finished turn. An open turn, and a turn we are explicitly
                // waiting to finish, still go out on the event stream. A turn
                // that already ended (inbox enqueue before the new user message
                // is stored) is seeded too, so the previous turn is not replayed.
                let emit_latest = first_refresh_emits_latest(wait_for_end, &projection);
                for projected in &projection.records {
                    let is_latest =
                        projection.turns > 0 && projected.record.turn == Some(projection.turns);
                    if is_latest && emit_latest {
                        continue;
                    }
                    seen.insert(
                        (projected.message_id.clone(), projected.part),
                        format!("{:?}", projected.record),
                    );
                }
            }
            for projected in &projection.records {
                let part = (projected.message_id.clone(), projected.part);
                let signature = format!("{:?}", projected.record);
                if seen.get(&part) != Some(&signature) {
                    seen.insert(part, signature);
                    fresh.push(projected.record.clone());
                }
            }
            cache
                .projections
                .insert(session_id.to_string(), projection.clone());
        }
        for record in fresh {
            self.emit(EngineEvent::RecordAppended {
                session: key.clone(),
                record,
            });
        }
    }

    async fn refresh_interactions(&self, service: &Service) {
        let locations: HashSet<String> = self
            .cache()
            .sessions
            .values()
            .filter_map(mapping::session_location)
            .collect();
        for location in locations {
            if let Ok(items) = service.pending_permissions(&location).await {
                for item in items {
                    if let Some(interaction) = mapping::interaction_from_permission(&item) {
                        self.remember_interaction(interaction, None);
                    }
                }
            }
            if let Ok(items) = service.pending_forms(&location).await {
                for item in items {
                    if let Some(interaction) = mapping::interaction_from_form(&item) {
                        let form = item
                            .get("data")
                            .and_then(|data| data.get("form"))
                            .cloned()
                            .or_else(|| item.get("form").cloned())
                            .or_else(|| Some(item.clone()));
                        self.remember_interaction(interaction, form);
                    }
                }
            }
        }
    }

    fn remember_interaction(&self, interaction: Interaction, form: Option<Value>) {
        let new = {
            let mut cache = self.cache();
            if cache.interactions.contains_key(&interaction.id) {
                false
            } else {
                cache.interactions.insert(
                    interaction.id.clone(),
                    PendingInteraction {
                        kind: interaction.kind,
                        session_id: interaction
                            .session
                            .as_ref()
                            .map(|session| session.raw().to_string())
                            .unwrap_or_default(),
                        form,
                    },
                );
                true
            }
        };
        if new {
            self.emit(EngineEvent::InteractionRequested(interaction));
        }
    }

    fn resolve_interaction(&self, id: &str) {
        let removed = self.cache().interactions.remove(id).is_some();
        if removed {
            self.emit(EngineEvent::InteractionResolved { id: id.to_string() });
        }
    }

    fn push_activity(&self, session_id: &str, kind: ActivityKind, title: &str, text: &str) {
        let mut cache = self.cache();
        let seq = {
            let next = cache
                .activity_seq
                .entry(session_id.to_string())
                .or_insert(0);
            *next += 1;
            *next
        };
        let turn = cache.active_turn.get(session_id).copied();
        let entry = ActivityEntry {
            id: format!("opencode:{session_id}:{seq}"),
            seq,
            at: now_ms(),
            kind,
            title: title.to_string(),
            text: truncate(text, 240),
            turn,
        };
        let rows = cache.activities.entry(session_id.to_string()).or_default();
        rows.push(entry);
        if rows.len() > 300 {
            let excess = rows.len() - 300;
            rows.drain(..excess);
        }
    }

    fn session_from_raw(&self, value: &Value) -> Option<Session> {
        let id = mapping::raw_session_id(value)?;
        let cache = self.cache();
        let running = cache.running.contains(id);
        let turns = cache.turns.get(id).copied().unwrap_or(0);
        let context = cache.contexts.get(id).copied();
        mapping::session_from_value(value, running, turns, context).ok()
    }

    async fn projection_for(
        &self,
        service: &Service,
        session: &SessionKey,
    ) -> Result<Projection, EngineError> {
        let messages = service.messages(session.raw()).await.map_err(map_service)?;
        let projection = projection::project(&messages, self.seq_mode);
        {
            let mut cache = self.cache();
            cache
                .turns
                .insert(session.raw().to_string(), projection.turns);
            cache
                .projections
                .insert(session.raw().to_string(), projection.clone());
        }
        Ok(projection)
    }

    async fn session_value(
        &self,
        service: &Service,
        session: &SessionKey,
    ) -> Result<Value, EngineError> {
        service.session(session.raw()).await.map_err(map_service)
    }

    fn model_parts(&self, session: &SessionKey, model: &str) -> mapping::ModelParts {
        let mut parts = mapping::parse_model_string(model);
        if parts.provider.is_empty() {
            let session_value = self.cache().sessions.get(session.raw()).cloned();
            if let Some(value) = session_value {
                if let Some(current) = mapping::session_model_parts(&value) {
                    parts.provider = current.provider;
                }
            }
        }
        parts
    }
}

/// Abort the SSE task when the supervisor leaves the loop, including on `?`.
struct AbortTask(tokio::task::JoinHandle<()>);

impl Drop for AbortTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[async_trait]
impl Engine for OpenCodeEngine {
    fn id(&self) -> EngineId {
        EngineId::Opencode
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            attachments: true,
            file_preview: true,
            fork: true,
            archive: true,
            activity: true,
            // OpenCode has usage limits, not a wallet balance.
            balance: false,
            models: true,
            permissions: true,
        }
    }

    fn status(&self) -> (bool, Option<String>) {
        let health = self.health();
        (health.connected, health.detail.clone())
    }

    fn session_bridged(&self, session: &SessionKey) -> bool {
        self.status().0 && self.cache().sessions.contains_key(session.raw())
    }

    async fn sessions(&self) -> Result<Vec<Session>, EngineError> {
        let service = self.service().await?;
        let raw = service.list_sessions(false).await.map_err(map_service)?;
        let active = service
            .active_sessions()
            .await
            .ok()
            .map(|value| parse_active(&value))
            .unwrap_or_else(|| self.cache().running.clone());
        {
            let mut cache = self.cache();
            for value in &raw {
                if let Some(id) = mapping::raw_session_id(value) {
                    cache.sessions.insert(id.to_string(), value.clone());
                }
            }
            cache.running = active;
        }
        Ok(raw
            .iter()
            .filter_map(|value| self.session_from_raw(value))
            .collect())
    }

    async fn archived_sessions(&self) -> Result<Vec<Session>, EngineError> {
        let service = self.service().await?;
        let raw = service.list_sessions(true).await.map_err(map_service)?;
        Ok(raw
            .iter()
            .filter_map(|value| self.session_from_raw(value))
            .collect())
    }

    async fn records(
        &self,
        session: &SessionKey,
        limit: usize,
        before: Option<i64>,
    ) -> Result<Vec<Record>, EngineError> {
        if session.engine != EngineId::Opencode {
            return Err(EngineError::UnknownSession(session.clone()));
        }
        let service = self.service().await?;
        let projection = self.projection_for(&service, session).await?;
        let mut records: Vec<Record> = projection
            .records
            .into_iter()
            .filter(|projected| before.is_none_or(|cut| projected.record.seq < cut))
            .map(|projected| projected.record)
            .collect();
        let limit = limit.max(1);
        if records.len() > limit {
            records = records.split_off(records.len() - limit);
        }
        Ok(records)
    }

    async fn prompt(&self, session: &SessionKey, text: &str) -> Result<(), EngineError> {
        let service = self.service().await?;
        let message_id = new_message_id();
        service
            .prompt(session.raw(), &message_id, text, "steer")
            .await
            .map_err(map_service)?;
        Ok(())
    }

    async fn steer(&self, session: &SessionKey, text: &str) -> Result<(), EngineError> {
        let service = self.service().await?;
        let message_id = new_message_id();
        service
            .prompt(session.raw(), &message_id, text, "steer")
            .await
            .map_err(map_service)?;
        Ok(())
    }

    async fn cancel(&self, session: &SessionKey) -> Result<(), EngineError> {
        let service = self.service().await?;
        service.interrupt(session.raw()).await.map_err(map_service)
    }

    async fn compact(&self, session: &SessionKey) -> Result<(), EngineError> {
        let service = self.service().await?;
        service.compact(session.raw()).await.map_err(map_service)
    }

    async fn answer(&self, id: &str, answer: Answer) -> Result<(), EngineError> {
        let service = self.service().await?;
        let pending = self.pending_interaction(id).await?;
        match pending.kind {
            InteractionKind::Approval => {
                let request_id = id.strip_prefix("opencode:").unwrap_or(id);
                let decision = match answer.outcome.as_deref() {
                    Some("allowed-once") => "once",
                    Some("rejected") | None => "reject",
                    Some(other) => {
                        return Err(EngineError::upstream(format!(
                            "unknown approval outcome {other}"
                        )))
                    }
                };
                service
                    .reply_permission(&pending.session_id, request_id, decision)
                    .await
                    .map_err(map_service)?;
            }
            InteractionKind::Question => {
                let form_id = id.strip_prefix("opencode:").unwrap_or(id);
                let form = pending
                    .form
                    .as_ref()
                    .ok_or_else(|| EngineError::upstream("the form payload is missing"))?;
                let payload = mapping::form_answer(form, answer.answers.as_deref().unwrap_or(&[]))
                    .map_err(EngineError::upstream)?;
                service
                    .reply_form(&pending.session_id, form_id, &payload)
                    .await
                    .map_err(map_service)?;
            }
        }
        self.resolve_interaction(id);
        Ok(())
    }

    async fn set_model(&self, session: &SessionKey, model: &str) -> Result<(), EngineError> {
        let service = self.service().await?;
        let parts = self.model_parts(session, model);
        if parts.provider.is_empty() {
            return Err(EngineError::upstream(
                "an OpenCode model needs a provider; pick one from the catalog",
            ));
        }
        service
            .switch_model(session.raw(), &mapping::model_ref(&parts))
            .await
            .map_err(map_service)
    }

    async fn set_model_with_effort(
        &self,
        session: &SessionKey,
        model: &str,
        reasoning_effort: Option<&str>,
    ) -> Result<(), EngineError> {
        let service = self.service().await?;
        let mut parts = self.model_parts(session, model);
        if let Some(effort) = reasoning_effort {
            parts.variant = Some(effort.to_string());
        }
        if parts.provider.is_empty() {
            return Err(EngineError::upstream(
                "an OpenCode model needs a provider; pick one from the catalog",
            ));
        }
        service
            .switch_model(session.raw(), &mapping::model_ref(&parts))
            .await
            .map_err(map_service)
    }

    async fn set_permission(&self, session: &SessionKey, preset: &str) -> Result<(), EngineError> {
        let service = self.service().await?;
        let rules = mapping::preset_rules(preset)
            .ok_or_else(|| EngineError::upstream(format!("unknown permission preset {preset}")))?;
        service
            .update_session(session.raw(), &json!({ "permissions": rules }))
            .await
            .map_err(map_service)?;
        self.refresh_one(&service, session.raw()).await;
        Ok(())
    }

    async fn reconnect(&self) -> Result<(), EngineError> {
        if self.ensure_service().await {
            Ok(())
        } else {
            Err(not_connected())
        }
    }

    fn supports_attachments(&self) -> bool {
        true
    }

    async fn prompt_with(
        &self,
        session: &SessionKey,
        text: &str,
        attachments: &[agi_protocol::domain::PromptAttachment],
    ) -> Result<(), EngineError> {
        let service = self.service().await?;
        let files = attachment_files(attachments);
        let message_id = new_message_id();
        service
            .prompt_with_files(session.raw(), &message_id, text, &files, "steer")
            .await
            .map_err(map_service)?;
        Ok(())
    }

    async fn prompt_with_operation_id(
        &self,
        session: &SessionKey,
        text: &str,
        attachments: &[agi_protocol::domain::PromptAttachment],
        mode: PromptMode,
        operation_id: &str,
    ) -> Result<PromptAcceptance, EngineError> {
        let service = self.service().await?;
        let message_id = operation_message_id(operation_id);
        let files = attachment_files(attachments);
        let value = service
            .prompt_with_files(session.raw(), &message_id, text, &files, mode.as_str())
            .await
            .map_err(map_service)?;
        let actual = value
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or(&message_id)
            .to_string();
        self.cache()
            .operations
            .insert(operation_id.to_string(), actual);
        Ok(PromptAcceptance {
            request_id: operation_id.to_string(),
        })
    }

    async fn prompt_turn_observation(
        &self,
        session: &SessionKey,
        request_id: &str,
    ) -> Result<PromptTurnObservation, EngineError> {
        let service = self.service().await?;
        let projection = self.projection_for(&service, session).await?;
        let message_id = self
            .cache()
            .operations
            .get(request_id)
            .cloned()
            .unwrap_or_else(|| operation_message_id(request_id));
        let Some(record) = projection.records.iter().find(|projected| {
            projected.message_id == message_id
                && matches!(
                    projected.record.kind,
                    RecordKind::UserMessage | RecordKind::TurnStart
                )
        }) else {
            return Ok(PromptTurnObservation::Unknown {
                request_id: request_id.to_string(),
            });
        };
        let turn = record.record.turn;
        let end = projection.records.iter().find(|projected| {
            projected.record.kind == RecordKind::TurnEnd && projected.record.turn == turn
        });
        let value = self.session_value(&service, session).await.ok();
        let config = value
            .as_ref()
            .map(|value| {
                let model = mapping::session_model_parts(value);
                PromptTurnConfig {
                    provider: model.as_ref().map(|model| model.provider.clone()),
                    model: model.as_ref().map(|model| model.model.clone()),
                    reasoning_effort: model.and_then(|model| model.variant),
                    permission: Some(mapping::preset_of(&mapping::session_permissions(value))),
                }
            })
            .unwrap_or_default();
        Ok(PromptTurnObservation::Observed {
            receipt: PromptTurnReceipt {
                request_id: request_id.to_string(),
                message_id,
                turn,
                turn_id: turn.map(|turn| format!("{}:{turn}", session.raw())),
                config,
                turn_ended: end.is_some(),
                end_reason: end.and_then(|projected| projected.record.text.clone()),
            },
        })
    }

    async fn enhance(
        &self,
        session: &SessionKey,
        _provider: &str,
        _model: &str,
        system: &str,
        draft: &str,
        _max_tokens: u32,
    ) -> Result<String, EngineError> {
        let service = self.service().await?;
        let prompt = format!("{system}\n\n{draft}");
        let value = service
            .generate_text(session.raw(), &prompt)
            .await
            .map_err(map_service)?;
        value
            .get("text")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| EngineError::upstream("OpenCode generated no text"))
    }

    async fn activity(
        &self,
        session: &SessionKey,
        limit: usize,
    ) -> Result<Vec<ActivityEntry>, EngineError> {
        let cache = self.cache();
        let mut entries = cache
            .activities
            .get(session.raw())
            .cloned()
            .unwrap_or_default();
        // A text delta can arrive after the refresh that learned the turn
        // number. Fill the gap at read time so the phone can place the row.
        if let Some(turn) = cache
            .turns
            .get(session.raw())
            .copied()
            .filter(|turn| *turn > 0)
        {
            for entry in entries.iter_mut().filter(|entry| entry.turn.is_none()) {
                entry.turn = Some(turn);
            }
        }
        let limit = limit.max(1);
        Ok(if entries.len() > limit {
            entries[entries.len() - limit..].to_vec()
        } else {
            entries
        })
    }

    async fn stats(&self, session: &SessionKey) -> Result<SessionStats, EngineError> {
        let service = self.service().await?;
        let value = self.session_value(&service, session).await?;
        let projection = self.projection_for(&service, session).await?;
        let totals = mapping::tokens(&value);
        let input_tokens = totals.billed_input();
        let output_tokens = totals.output_total();
        let steps = projection
            .records
            .iter()
            .filter(|projected| projected.record.kind == RecordKind::AssistantMessage)
            .count() as u32;
        Ok(SessionStats {
            turns: projection.turns,
            steps,
            llm_ms: 0,
            tool_ms: 0,
            input_tokens,
            output_tokens,
        })
    }

    async fn turn_usage(&self, session: &SessionKey) -> Result<HashMap<u32, u64>, EngineError> {
        if session.engine != EngineId::Opencode {
            return Err(EngineError::UnknownSession(session.clone()));
        }
        let service = self.service().await?;
        let projection = self.projection_for(&service, session).await?;
        Ok(projection.turn_tokens.into_iter().collect())
    }

    async fn usage(&self, session: &SessionKey) -> Result<SessionUsage, EngineError> {
        let service = self.service().await?;
        let value = self.session_value(&service, session).await?;
        let totals = mapping::tokens(&value);
        let billed_input = totals.billed_input();
        let output_tokens = totals.output_total();
        let context = service.context_usage(session.raw()).await.ok();
        let model = mapping::session_model_parts(&value);
        let cache_ratio = if billed_input > 0 {
            totals.cache_read as f64 / billed_input as f64
        } else {
            0.0
        };
        let display_percent = (cache_ratio < 1.0).then(|| format!("{:.1}%", cache_ratio * 100.0));
        let context_pressure = context.as_ref().and_then(|context| {
            let window = context.pointer("/window/limit").and_then(Value::as_u64)?;
            let used = context
                .pointer("/window/measured")
                .and_then(Value::as_u64)
                .or_else(|| context.get("estimatedTotal").and_then(Value::as_u64))?;
            let percent = if window > 0 {
                (used as f64 / window as f64 * 100.0).min(100.0)
            } else {
                0.0
            };
            Some(ContextPressure {
                window,
                used,
                percent,
            })
        });
        if let Some(context) = context_pressure {
            self.cache()
                .contexts
                .insert(session.raw().to_string(), context);
        }
        let usage_context = context.as_ref().map(|context| {
            let window = context.pointer("/window/limit").and_then(Value::as_u64);
            let measured = context
                .pointer("/window/measured")
                .and_then(Value::as_u64)
                .or_else(|| context.get("estimatedTotal").and_then(Value::as_u64));
            let projected = context.get("estimatedTotal").and_then(Value::as_u64);
            let percent = match (window, measured) {
                (Some(window), Some(measured)) if window > 0 => Some(
                    ((measured as f64 / window as f64) * 100.0)
                        .ceil()
                        .min(100.0) as u64,
                ),
                _ => None,
            };
            UsageContext {
                window,
                pressure_tokens: measured,
                projected_tokens: projected,
                percent,
                breakdown: None,
            }
        });
        let selection = model.map(|model| ModelSelection {
            provider: model.provider,
            model: model.model,
            reasoning_effort: model.variant,
        });
        Ok(SessionUsage {
            token_usage: Some(TokenUsage {
                uncached_input_tokens: totals.input,
                output_tokens,
                cache_read_tokens: totals.cache_read,
                cache_write_tokens: totals.cache_write,
                billed_input_tokens: billed_input,
            }),
            cache_hit: Some(CacheHit {
                ratio: (billed_input > 0).then_some(cache_ratio),
                display_percent,
            }),
            context: usage_context,
            throughput: Some(Throughput {
                turns: self.cache().turns.get(session.raw()).copied().unwrap_or(0) as u64,
                steps: 0,
                llm_ms: 0,
                tool_ms: 0,
                ttft_ms: None,
                decode_tokens_per_second: None,
            }),
            model: Some(ModelPair {
                last_used: selection.clone(),
                next: selection,
            }),
            permission_preset: Some(mapping::preset_of(&mapping::session_permissions(&value))),
            title: value
                .get("title")
                .and_then(Value::as_str)
                .map(str::to_string),
        })
    }

    async fn read_frozen_settings(
        &self,
        session: &SessionKey,
    ) -> Result<FrozenPromptSettings, EngineError> {
        let service = self.service().await?;
        let value = self.session_value(&service, session).await?;
        let mut model = mapping::session_model_parts(&value);
        if model.is_none() {
            // A session that still runs on the server default may omit `model`
            // on its row; the last assistant message carries what was used.
            if let Ok(messages) = service.messages(session.raw()).await {
                model = messages.iter().rev().find_map(mapping::model_from_message);
            }
        }
        let model = model.ok_or_else(|| EngineError::upstream("OpenCode session has no model"))?;
        let permissions = mapping::session_permissions(&value);
        Ok(FrozenPromptSettings {
            provider: model.provider,
            model: model.model,
            reasoning_effort: model.variant,
            permission: mapping::preset_of(&permissions),
            approval_policy: Value::Array(permissions),
        })
    }

    async fn apply_frozen_settings(
        &self,
        session: &SessionKey,
        settings: &FrozenPromptSettings,
    ) -> Result<FrozenPromptSettings, EngineError> {
        let service = self.service().await?;
        if !settings.provider.is_empty() && !settings.model.is_empty() {
            let parts = mapping::ModelParts {
                provider: settings.provider.clone(),
                model: settings.model.clone(),
                variant: settings.reasoning_effort.clone(),
            };
            service
                .switch_model(session.raw(), &mapping::model_ref(&parts))
                .await
                .map_err(map_service)?;
        }
        let rules = mapping::preset_rules(&settings.permission).ok_or_else(|| {
            EngineError::upstream(format!("unknown permission preset {}", settings.permission))
        })?;
        service
            .update_session(session.raw(), &json!({ "permissions": rules }))
            .await
            .map_err(map_service)?;
        self.refresh_one(&service, session.raw()).await;
        self.read_frozen_settings(session).await
    }

    async fn goal_plan(&self, session: &SessionKey) -> Result<GoalPlan, EngineError> {
        let service = self.service().await?;
        let messages = service.messages(session.raw()).await.map_err(map_service)?;
        let mut latest: Option<Vec<PlanStep>> = None;
        for message in messages {
            if message.get("type").and_then(Value::as_str) != Some("assistant") {
                continue;
            }
            let Some(content) = message.get("content").and_then(Value::as_array) else {
                continue;
            };
            for part in content {
                if part.get("type").and_then(Value::as_str) != Some("tool") {
                    continue;
                }
                let Some(name) = part.get("name").and_then(Value::as_str) else {
                    continue;
                };
                if !name.to_ascii_lowercase().contains("todo") {
                    continue;
                }
                let Some(todos) = part.pointer("/state/input/todos").and_then(Value::as_array)
                else {
                    continue;
                };
                let steps: Vec<PlanStep> = todos
                    .iter()
                    .filter_map(|todo| {
                        let content = todo
                            .get("content")
                            .or_else(|| todo.get("text"))
                            .or_else(|| todo.get("title"))
                            .and_then(Value::as_str)?;
                        let status = todo
                            .get("status")
                            .and_then(Value::as_str)
                            .unwrap_or("pending")
                            .replace('-', "_");
                        Some(PlanStep {
                            content: content.to_string(),
                            status,
                        })
                    })
                    .collect();
                if !steps.is_empty() {
                    latest = Some(steps);
                }
            }
        }
        Ok(GoalPlan {
            goal: None,
            plan: latest.map(|steps| Plan { steps }),
        })
    }

    async fn usage_history(&self) -> Result<Vec<UsageDay>, EngineError> {
        let service = self.service().await?;
        let mut raw = service.list_sessions(false).await.map_err(map_service)?;
        raw.extend(service.list_sessions(true).await.unwrap_or_default());
        let mut seen = HashSet::new();
        let mut days: BTreeMap<String, UsageDay> = BTreeMap::new();
        for value in raw {
            let Some(id) = mapping::raw_session_id(&value) else {
                continue;
            };
            if !seen.insert(id.to_string()) {
                continue;
            }
            let updated = value
                .pointer("/time/updated")
                .and_then(Value::as_i64)
                .or_else(|| value.pointer("/time/created").and_then(Value::as_i64))
                .unwrap_or(0);
            let Some(date) = local_date(updated) else {
                continue;
            };
            let totals = mapping::tokens(&value);
            let turns = self.cache().turns.get(id).copied().unwrap_or(0);
            let messages = u64::from(turns).saturating_mul(2).max(1);
            let model = mapping::session_model_parts(&value)
                .map(|model| format!("{}/{}", model.provider, model.model))
                .unwrap_or_else(|| "unknown".to_string());
            let hour = local_hour(updated).unwrap_or(0);
            let input_tokens = totals.billed_input();
            let output_tokens = totals.output_total();
            let day = days.entry(date.clone()).or_insert_with(|| UsageDay {
                date,
                messages: 0,
                input_tokens: 0,
                output_tokens: 0,
                hours: [0; 24],
                models: Vec::new(),
            });
            day.messages += messages;
            day.input_tokens += input_tokens;
            day.output_tokens += output_tokens;
            day.hours[hour as usize] += messages;
            match day.models.iter_mut().find(|entry| entry.model == model) {
                Some(entry) => {
                    entry.messages += messages;
                    entry.input_tokens += input_tokens;
                    entry.output_tokens += output_tokens;
                }
                None => day.models.push(ModelUsage {
                    model,
                    messages,
                    input_tokens,
                    output_tokens,
                }),
            }
        }
        Ok(days.into_values().collect())
    }

    async fn models(&self) -> Result<Vec<ModelInfo>, EngineError> {
        let service = self.service().await?;
        let raw = service.list_models().await.map_err(map_service)?;
        let models: Vec<ModelInfo> = raw
            .iter()
            .filter(|value| mapping::model_is_chat(value))
            .filter_map(mapping::model_info)
            .collect();
        Ok(models)
    }

    async fn permissions(&self) -> Result<Vec<PermissionPreset>, EngineError> {
        Ok(mapping::permission_presets())
    }

    async fn create(&self, cwd: Option<&str>) -> Result<SessionKey, EngineError> {
        let service = self.service().await?;
        let title = cwd
            .and_then(|cwd| Path::new(cwd).file_name())
            .and_then(|name| name.to_str())
            .map(|name| format!("OpenCode · {name}"))
            .unwrap_or_else(|| "OpenCode session".to_string());
        let value = service
            .create_session_auto(&title, cwd, json!([]))
            .await
            .map_err(map_service)?;
        let id = value
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| EngineError::upstream("OpenCode created no session id"))?;
        let key = SessionKey::new(EngineId::Opencode, id);
        self.refresh_one(&service, id).await;
        Ok(key)
    }

    async fn create_with_session_id(
        &self,
        cwd: Option<&str>,
        session_id: &str,
    ) -> Result<SessionKey, EngineError> {
        let service = self.service().await?;
        let value = service
            .create_session(session_id, "OpenCode session", cwd, json!([]))
            .await
            .map_err(map_service)?;
        let actual = value
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or(session_id);
        if actual != session_id {
            return Err(EngineError::upstream(format!(
                "OpenCode minted {actual} instead of {session_id}"
            )));
        }
        let key = SessionKey::new(EngineId::Opencode, session_id);
        self.refresh_one(&service, session_id).await;
        Ok(key)
    }

    async fn rename(&self, session: &SessionKey, title: &str) -> Result<(), EngineError> {
        let service = self.service().await?;
        service
            .update_session(session.raw(), &json!({ "title": title }))
            .await
            .map_err(map_service)?;
        Ok(())
    }

    async fn archive(&self, session: &SessionKey, stop_activity: bool) -> Result<(), EngineError> {
        let service = self.service().await?;
        if stop_activity {
            let _ = service.interrupt(session.raw()).await;
        }
        service
            .update_session(session.raw(), &json!({ "archived": true }))
            .await
            .map_err(map_service)?;
        self.forget_session(session.raw()).await;
        Ok(())
    }

    async fn workspaces(&self) -> Result<Vec<Workspace>, EngineError> {
        let service = self.service().await?;
        let projects = service.list_projects().await.map_err(map_service)?;
        let sessions = self
            .cache()
            .sessions
            .values()
            .cloned()
            .collect::<Vec<Value>>();
        Ok(projects
            .iter()
            .filter_map(|project| {
                let project_id = project.get("id").and_then(Value::as_str)?;
                let ids = sessions
                    .iter()
                    .filter(|session| mapping::session_project_id(session) == Some(project_id))
                    .filter_map(mapping::raw_session_id)
                    .map(str::to_string)
                    .collect();
                mapping::workspace_from_project(project, ids)
            })
            .collect())
    }

    async fn fork(&self, session: &SessionKey, at_seq: i64) -> Result<SessionKey, EngineError> {
        let service = self.service().await?;
        let projection = self.projection_for(&service, session).await?;
        let before = projection
            .records
            .iter()
            .filter(|projected| projected.record.seq <= at_seq)
            .max_by_key(|projected| projected.record.seq)
            .map(|projected| projected.message_id.clone());
        let value = service
            .fork(session.raw(), before.as_deref())
            .await
            .map_err(map_service)?;
        let id = value
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| EngineError::upstream("OpenCode forked no session id"))?;
        let key = SessionKey::new(EngineId::Opencode, id);
        self.refresh_one(&service, id).await;
        Ok(key)
    }

    async fn session_cwd(&self, session: &SessionKey) -> Result<String, EngineError> {
        let service = self.service().await?;
        let value = self.session_value(&service, session).await?;
        mapping::session_location(&value)
            .ok_or_else(|| EngineError::upstream("OpenCode session has no working directory"))
    }

    async fn balance(&self) -> Result<Balance, EngineError> {
        Err(unsupported("balance"))
    }

    async fn deliverables(&self, _session: &SessionKey) -> Result<Vec<DeliveredFile>, EngineError> {
        Ok(Vec::new())
    }

    fn subscribe(&self) -> broadcast::Receiver<EngineEvent> {
        self.events.subscribe()
    }
}

impl OpenCodeEngine {
    async fn pending_interaction(&self, id: &str) -> Result<PendingInteraction, EngineError> {
        if let Some(pending) = self.cache().interactions.get(id).cloned() {
            return Ok(pending);
        }
        let service = self.service().await?;
        self.refresh_interactions(&service).await;
        self.cache()
            .interactions
            .get(id)
            .cloned()
            .ok_or_else(|| EngineError::upstream(format!("no pending interaction {id}")))
    }
}

fn parse_active(value: &Value) -> HashSet<String> {
    value
        .as_object()
        .map(|map| map.keys().cloned().collect())
        .unwrap_or_default()
}

/// OpenCode 2.6.7 emits inbox, shell, synthetic and text lifecycle events in
/// addition to the older content-updated edge. Re-read messages on these so a
/// prompt is not stuck until the turn ends. Token deltas are throttled
/// separately and are intentionally absent here.
fn event_refreshes_records(event_type: &str) -> bool {
    matches!(
        event_type,
        "session.inbox.enqueued"
            | "session.inbox.delivered"
            | "session.synthetic"
            | "session.step.started"
            | "session.step.ended"
            | "session.step.failed"
            | "session.text.started"
            | "session.text.ended"
            | "session.reasoning.ended"
            | "session.message.content.updated"
            | "session.compaction.started"
            | "session.compaction.ended"
            | "session.compaction.failed"
            | "session.tool.called"
            | "session.tool.success"
            | "session.tool.failed"
            | "shell.started"
            | "shell.exited"
            | "shell.created"
            | "session.shell.started"
            | "session.shell.ended"
    )
}

/// Events that mean the session is executing, including a background wake that
/// does not emit `session.execution.started`.
fn event_marks_running(event_type: &str) -> bool {
    matches!(
        event_type,
        "session.inbox.enqueued"
            | "session.inbox.delivered"
            | "session.execution.started"
            | "session.synthetic"
            | "session.step.started"
    )
}

fn session_id_of(data: &Value) -> Option<String> {
    data.get("sessionID")
        .and_then(Value::as_str)
        .or_else(|| data.pointer("/form/sessionID").and_then(Value::as_str))
        .or_else(|| data.pointer("/session/id").and_then(Value::as_str))
        .or_else(|| data.pointer("/message/sessionID").and_then(Value::as_str))
        .or_else(|| data.pointer("/info/sessionID").and_then(Value::as_str))
        .map(str::to_string)
}

/// `session.status` carries either `"busy"` / `"idle"` or `{ "type": "busy" }`.
/// `Some(true)` is executing. Unknown shapes return `None` so a status we do
/// not understand cannot flip the running bit.
fn session_status_running(data: &Value) -> Option<bool> {
    let status = data.get("status")?;
    let kind = status
        .as_str()
        .or_else(|| status.get("type").and_then(Value::as_str))?;
    match kind {
        "busy" | "running" | "retry" => Some(true),
        "idle" => Some(false),
        _ => None,
    }
}

fn has_turn_end(projection: &Projection) -> bool {
    // The latest turn can contain an earlier `TurnEnd` from a background wake.
    // The turn is finished only when its last substantive record is that end.
    last_substantive(projection).is_some_and(|record| record.kind == RecordKind::TurnEnd)
}

fn last_substantive(projection: &Projection) -> Option<&Record> {
    if projection.turns == 0 {
        return None;
    }
    let turn = Some(projection.turns);
    projection
        .records
        .iter()
        .rev()
        .find(|projected| projected.record.turn == turn && is_substantive(projected.record.kind))
        .map(|projected| &projected.record)
}

fn is_substantive(kind: RecordKind) -> bool {
    matches!(
        kind,
        RecordKind::TurnStart
            | RecordKind::UserMessage
            | RecordKind::AssistantMessage
            | RecordKind::ToolCall
            | RecordKind::ToolResult
            | RecordKind::TurnEnd
    )
}

/// `true` when the newest turn should be emitted on a first refresh.
fn first_refresh_emits_latest(wait_for_end: bool, projection: &Projection) -> bool {
    if projection.turns == 0 {
        return false;
    }
    wait_for_end || !has_turn_end(projection)
}

struct SessionRefreshDiff {
    emit_updated: bool,
    records_stale: bool,
}

fn time_updated(value: &Value) -> i64 {
    value
        .pointer("/time/updated")
        .and_then(Value::as_i64)
        .unwrap_or(0)
}

fn session_refresh_diff(
    old: Option<&Value>,
    new: &Value,
    was_running: bool,
    now_running: bool,
) -> SessionRefreshDiff {
    let signature_changed = match old {
        Some(old) => session_signature(old) != session_signature(new),
        None => true,
    };
    let updated_changed = match old {
        Some(old) => time_updated(old) != time_updated(new),
        None => true,
    };
    let running_changed = was_running != now_running;
    SessionRefreshDiff {
        emit_updated: signature_changed || running_changed,
        records_stale: updated_changed || running_changed,
    }
}

fn session_signature(value: &Value) -> String {
    format!(
        "{}|{}|{}|{}|{}",
        value.get("title").and_then(Value::as_str).unwrap_or(""),
        value.get("model").map(Value::to_string).unwrap_or_default(),
        value
            .pointer("/time/updated")
            .and_then(Value::as_i64)
            .unwrap_or(0),
        value.get("parentID").and_then(Value::as_str).unwrap_or(""),
        value.get("fork").is_some()
    )
}

fn attachment_files(attachments: &[agi_protocol::domain::PromptAttachment]) -> Vec<Value> {
    attachments
        .iter()
        .filter_map(|attachment| {
            let uri = if !attachment.bytes.is_empty() {
                format!(
                    "data:{};base64,{}",
                    attachment.media_type,
                    agi_protocol::b64::encode(&attachment.bytes)
                )
            } else if let Some(path) = &attachment.path {
                format!("file://{path}")
            } else {
                return None;
            };
            Some(json!({
                "uri": uri,
                "name": attachment.name,
            }))
        })
        .collect()
}

fn new_message_id() -> String {
    format!("msg_{}", uuid::Uuid::new_v4().simple())
}

fn operation_message_id(operation_id: &str) -> String {
    let clean: String = operation_id
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '-' || character == '_' {
                character
            } else {
                '_'
            }
        })
        .take(120)
        .collect();
    format!("msg_op_{clean}")
}

fn truncate(text: &str, limit: usize) -> String {
    let mut out: String = text.chars().take(limit).collect();
    if text.chars().count() > limit {
        out.push('…');
    }
    out
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

fn local_date(ms: i64) -> Option<String> {
    let date = Local.timestamp_millis_opt(ms).single()?;
    Some(format!(
        "{:04}-{:02}-{:02}",
        date.year(),
        date.month(),
        date.day()
    ))
}

fn local_hour(ms: i64) -> Option<u32> {
    Some(Local.timestamp_millis_opt(ms).single()?.hour())
}

fn not_connected() -> EngineError {
    EngineError::NotConnected {
        engine: EngineId::Opencode,
    }
}

fn unsupported(feature: &'static str) -> EngineError {
    EngineError::Unsupported {
        engine: EngineId::Opencode,
        feature,
    }
}

fn map_service(error: ServiceError) -> EngineError {
    EngineError::Upstream {
        code: "OPENCODE_ERROR".to_string(),
        message: error.to_string(),
        details: None,
    }
}

fn is_not_found(error: &ServiceError) -> bool {
    matches!(error, ServiceError::Http { status: 404, .. })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::projection::SeqMode;
    use serde_json::{json, Value};

    #[test]
    fn inbox_delivery_and_step_events_refresh_records() {
        for event in [
            "session.inbox.enqueued",
            "session.inbox.delivered",
            "session.synthetic",
            "session.step.started",
            "session.step.ended",
            "session.step.failed",
            "session.text.started",
            "session.text.ended",
            "session.tool.success",
            "session.tool.failed",
            "shell.started",
            "shell.exited",
            "shell.created",
            "session.shell.started",
            "session.shell.ended",
        ] {
            assert!(event_refreshes_records(event), "{event}");
        }
        for event in [
            "session.text.delta",
            "session.reasoning.delta",
            "session.execution.started",
            "session.usage.updated",
            "session.permissions",
            "session.status",
        ] {
            assert!(!event_refreshes_records(event), "{event}");
        }
    }

    #[test]
    fn wake_events_mark_the_session_running() {
        for event in [
            "session.inbox.enqueued",
            "session.inbox.delivered",
            "session.execution.started",
            "session.synthetic",
            "session.step.started",
        ] {
            assert!(event_marks_running(event), "{event}");
        }
        assert!(!event_marks_running("session.text.delta"));
        assert!(!event_marks_running("session.status"));
        assert!(!event_marks_running("session.idle"));
    }

    #[test]
    fn session_id_reads_each_opencode_2_6_shape() {
        assert_eq!(
            session_id_of(&json!({ "sessionID": "ses_direct" })).as_deref(),
            Some("ses_direct")
        );
        assert_eq!(
            session_id_of(&json!({ "form": { "sessionID": "ses_form" } })).as_deref(),
            Some("ses_form")
        );
        assert_eq!(
            session_id_of(&json!({ "session": { "id": "ses_nested" } })).as_deref(),
            Some("ses_nested")
        );
        assert_eq!(
            session_id_of(&json!({ "message": { "sessionID": "ses_message" } })).as_deref(),
            Some("ses_message")
        );
        assert_eq!(
            session_id_of(&json!({ "info": { "sessionID": "ses_info" } })).as_deref(),
            Some("ses_info")
        );
        assert_eq!(session_id_of(&json!({ "other": "nope" })), None);
    }

    #[test]
    fn session_status_parses_strings_and_objects() {
        assert_eq!(
            session_status_running(&json!({ "status": "busy" })),
            Some(true)
        );
        assert_eq!(
            session_status_running(&json!({ "status": "running" })),
            Some(true)
        );
        assert_eq!(
            session_status_running(&json!({ "status": "idle" })),
            Some(false)
        );
        assert_eq!(
            session_status_running(&json!({ "status": { "type": "busy" } })),
            Some(true)
        );
        assert_eq!(
            session_status_running(&json!({ "status": { "type": "idle" } })),
            Some(false)
        );
        assert_eq!(
            session_status_running(&json!({ "status": { "type": "retry" } })),
            Some(true)
        );
        assert_eq!(session_status_running(&json!({})), None);
        assert_eq!(
            session_status_running(&json!({ "status": { "type": "mystery" } })),
            None
        );
    }

    #[test]
    fn a_running_bit_change_updates_the_session_even_when_the_row_is_unchanged() {
        let row = json!({
            "id": "ses_1",
            "title": "same",
            "time": { "updated": 50 },
        });
        let idle = session_refresh_diff(Some(&row), &row, true, false);
        assert!(idle.emit_updated);
        assert!(idle.records_stale);

        let still = session_refresh_diff(Some(&row), &row, false, false);
        assert!(!still.emit_updated);
        assert!(!still.records_stale);

        let moved = json!({
            "id": "ses_1",
            "title": "same",
            "time": { "updated": 80 },
        });
        let advanced = session_refresh_diff(Some(&row), &moved, false, false);
        assert!(advanced.emit_updated);
        assert!(advanced.records_stale);

        let renamed = json!({
            "id": "ses_1",
            "title": "renamed",
            "time": { "updated": 50 },
        });
        let title_only = session_refresh_diff(Some(&row), &renamed, false, false);
        assert!(title_only.emit_updated);
        assert!(!title_only.records_stale);
    }

    #[test]
    fn has_turn_end_ignores_an_earlier_end_after_a_background_resume() {
        let finished = crate::projection::project(&resume_messages(true), SeqMode::Timestamp);
        assert!(has_turn_end(&finished));
        let resumed = crate::projection::project(&resume_messages(false), SeqMode::Timestamp);
        assert!(
            !has_turn_end(&resumed),
            "the idle from before the wake must not finish the resumed turn"
        );
        assert!(!first_refresh_emits_latest(false, &finished));
        assert!(first_refresh_emits_latest(true, &finished));
        assert!(first_refresh_emits_latest(false, &resumed));
    }

    fn resume_messages(with_final_idle: bool) -> Vec<Value> {
        let mut messages = vec![
            json!({
                "id": "msg_u1",
                "type": "user",
                "time": { "created": 1000 },
                "text": "go",
            }),
            json!({
                "id": "msg_a1",
                "type": "assistant",
                "time": { "created": 1010 },
                "content": [{ "type": "text", "text": "started" }],
            }),
            json!({
                "id": "msg_i1",
                "type": "idle",
                "time": { "created": 1020 },
                "outcome": "succeeded",
            }),
            json!({
                "id": "msg_syn",
                "type": "synthetic",
                "time": { "created": 1030 },
                "text": "wake",
            }),
            json!({
                "id": "msg_a2",
                "type": "assistant",
                "time": { "created": 1040 },
                "content": [{ "type": "text", "text": "still going" }],
            }),
        ];
        if with_final_idle {
            messages.push(json!({
                "id": "msg_i2",
                "type": "idle",
                "time": { "created": 1050 },
                "outcome": "succeeded",
            }));
        }
        messages
    }

    #[test]
    fn follow_up_merges_wait_for_end_and_announce_after() {
        let wait = RefreshFollowUp {
            wait_for_end: true,
            announce_after: false,
            running_epoch: 0,
        };
        let announce_at = |epoch: u64| RefreshFollowUp {
            wait_for_end: false,
            announce_after: true,
            running_epoch: epoch,
        };
        let idle_at = |epoch: u64| RefreshFollowUp {
            wait_for_end: true,
            announce_after: true,
            running_epoch: epoch,
        };

        assert_eq!(merge_follow_up(RefreshFollowUp::default(), wait), wait);
        assert_eq!(
            merge_follow_up(RefreshFollowUp::default(), announce_at(4)),
            announce_at(4)
        );
        assert_eq!(merge_follow_up(announce_at(4), wait), idle_at(4));
        assert_eq!(merge_follow_up(wait, announce_at(7)), idle_at(7));
        assert_eq!(
            merge_follow_up(announce_at(3), announce_at(9)),
            announce_at(9)
        );
        assert_eq!(
            merge_follow_up(announce_at(9), announce_at(2)),
            announce_at(9)
        );
        // A non-announcing follow-up must not clear the idle publish or retarget
        // the epoch, even if it carries a stale generation of its own.
        assert_eq!(
            merge_follow_up(
                idle_at(5),
                RefreshFollowUp {
                    wait_for_end: false,
                    announce_after: false,
                    running_epoch: 99,
                }
            ),
            idle_at(5)
        );
        assert_eq!(
            merge_follow_up(idle_at(1), idle_at(6)),
            idle_at(6),
            "a newer end wins the epoch so the restarted turn can still go idle"
        );
    }
}
