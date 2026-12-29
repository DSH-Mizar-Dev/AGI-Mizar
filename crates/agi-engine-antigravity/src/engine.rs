//! The host-facing engine. ACP is the control plane and the in-memory
//! projection is the authoritative record store.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use agi_engine::{
    Answer, Engine, EngineError, EngineEvent, FrozenPromptSettings, GoalPlan, Plan, PlanStep,
    PromptAcceptance, PromptEngineTurnReceipt, PromptMode,
};
use agi_protocol::api::UsageDay;
use agi_protocol::catalog::{
    ModelCatalog, ModelOption, PermissionCatalog, PermissionOption, ProviderGroup, ReasoningEffort,
};
use agi_protocol::domain::{
    ActivityEntry, ActivityKind, AttachmentKind, Balance, ContextPressure, DeliveredFile,
    Interaction, InteractionKind, ModelInfo, PermissionPreset, PromptAttachment, Record,
    RecordKind, Session, SessionKey, SessionStats, Workspace,
};
use agi_protocol::engine::{Capabilities, EngineId};
use agi_protocol::usage::{
    CacheHit, ModelPair, ModelSelection, SessionUsage, Throughput, TokenUsage, UsageContext,
};
use async_trait::async_trait;
use base64::Engine as _;
use serde_json::{json, Value};
use tokio::sync::{broadcast, mpsc};

use crate::acp::{AcpClient, AgentRequest};
use crate::app_store::{self, AppSessionSummary, AppTranscriptSnapshot};
use crate::project::{self, plan_publish, Projector, Thought, TurnTokens};
use crate::store;
use crate::sync;

const EFFORTS: [&str; 4] = ["low", "medium", "high", "xhigh"];
const DEFAULT_MODELS: [(&str, &str); 6] = [
    ("gemini-4-neon", "Gemini 4 Neon"),
    ("gemini-4-carbon", "Gemini 4 Carbon"),
    ("gemini-4-hydrogen", "Gemini 4 Hydrogen"),
    (
        "gemini-pro-orchestrator-neon",
        "Gemini Pro Orchestrator Neon",
    ),
    ("claude-opus-5-5", "Claude Opus 5.5"),
    ("claude-sonnet-5-5", "Claude Sonnet 5.5"),
];

/// How to find the CLI. Empty fields mean the usual install.
#[derive(Debug, Clone, Default)]
pub struct AntigravityConfig {
    pub binary: Option<PathBuf>,
    pub home: Option<PathBuf>,
    /// Desktop App home (`~/.gemini/antigravity` by default in production).
    pub app_home: Option<PathBuf>,
    /// Root passed to `agy --gemini-dir` when mirroring the App.
    pub mirror_gemini_dir: Option<PathBuf>,
    /// Shared `~/.gemini/config` root for projects and skills.
    pub config_home: Option<PathBuf>,
}

struct Pending {
    rpc_id: Value,
    session_id: String,
    options: Vec<PermOption>,
    kind: InteractionKind,
}

struct PermOption {
    id: String,
    kind: String,
}

#[derive(Debug, Clone, Default)]
struct UsageTotals {
    input: u64,
    cache_read: u64,
    output: u64,
    thought: u64,
    total: u64,
}

impl UsageTotals {
    fn add(&mut self, tokens: &TurnTokens) {
        self.input = self.input.saturating_add(tokens.input);
        self.cache_read = self.cache_read.saturating_add(tokens.cache_read);
        self.output = self.output.saturating_add(tokens.output);
        self.thought = self.thought.saturating_add(tokens.thought);
        self.total = self.total.saturating_add(tokens.total_tokens());
    }

    fn is_zero(&self) -> bool {
        self.input == 0 && self.cache_read == 0 && self.output == 0 && self.total == 0
    }
}

#[derive(Debug, Clone)]
struct SessionMeta {
    cwd: String,
    created_at: i64,
    updated_at: i64,
    model: Option<String>,
    effort: Option<String>,
    mode: Option<String>,
    title: Option<String>,
    context: Option<ContextPressure>,
    parent: Option<String>,
    origin: Option<String>,
    archived: bool,
    app_running: bool,
    app_steps: u64,
    turns: Option<u32>,
}

impl SessionMeta {
    fn new(cwd: &str, now: i64) -> Self {
        Self {
            cwd: cwd.to_string(),
            created_at: now,
            updated_at: now,
            model: None,
            effort: None,
            mode: None,
            title: None,
            context: None,
            parent: None,
            origin: None,
            archived: false,
            app_running: false,
            app_steps: 0,
            turns: None,
        }
    }
}

#[derive(Debug, Clone)]
struct ModelDef {
    id: String,
    name: String,
}

#[derive(Debug, Clone, Default)]
struct CatalogState {
    models: Vec<ModelDef>,
    model_efforts: HashMap<String, Vec<String>>,
    available: Vec<String>,
    available_names: HashMap<String, String>,
    thought_levels: Vec<String>,
    current_model: Option<String>,
    current_effort: Option<String>,
    current_mode: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct Currents {
    model: Option<String>,
    effort: Option<String>,
    mode: Option<String>,
    composite_model: Option<String>,
    mode_from_modes: Option<String>,
}

struct SessionEntry {
    meta: SessionMeta,
    projector: Projector,
    loaded: bool,
    hydrated: bool,
    usage: UsageTotals,
    turn_usage: HashMap<u32, u64>,
}

impl SessionEntry {
    fn new(_id: &str, cwd: &str, now: i64) -> Self {
        Self {
            meta: SessionMeta::new(cwd, now),
            projector: Projector::new(),
            loaded: false,
            hydrated: false,
            usage: UsageTotals::default(),
            turn_usage: HashMap::new(),
        }
    }
}

struct Cache {
    connected: bool,
    detail: Option<String>,
    running: HashSet<String>,
    replaying: HashSet<String>,
    archived: HashSet<String>,
    titles: HashMap<String, String>,
    permission: HashMap<String, String>,
    pending: HashMap<String, Pending>,
    seen_seq: HashMap<String, i64>,
    seen_body: HashMap<String, HashMap<i64, u64>>,
    revised_at: HashMap<String, i64>,
    operations: HashMap<String, PromptEngineTurnReceipt>,
    catalog: CatalogState,
    sessions: HashMap<String, SessionEntry>,
    turn_gen: HashMap<String, u64>,
    watched_app: HashSet<String>,
    gui_seen_seq: HashMap<String, i64>,
    gui_seen_body: HashMap<String, HashMap<i64, u64>>,
    gui_revised_at: HashMap<String, i64>,
}

impl Default for Cache {
    fn default() -> Self {
        Self {
            connected: false,
            detail: Some("Antigravity is not connected".to_string()),
            running: HashSet::new(),
            replaying: HashSet::new(),
            archived: HashSet::new(),
            titles: HashMap::new(),
            permission: HashMap::new(),
            pending: HashMap::new(),
            seen_seq: HashMap::new(),
            seen_body: HashMap::new(),
            revised_at: HashMap::new(),
            operations: HashMap::new(),
            catalog: CatalogState::default(),
            sessions: HashMap::new(),
            turn_gen: HashMap::new(),
            watched_app: HashSet::new(),
            gui_seen_seq: HashMap::new(),
            gui_seen_body: HashMap::new(),
            gui_revised_at: HashMap::new(),
        }
    }
}

struct PromptDone {
    session_id: String,
    generation: u64,
    operation_id: Option<String>,
    result: Result<Value, String>,
}

/// Antigravity CLI, adapted to [`Engine`].
pub struct AntigravityEngine {
    config: AntigravityConfig,
    events: broadcast::Sender<EngineEvent>,
    cache: Mutex<Cache>,
    client: Mutex<Option<Arc<AcpClient>>>,
    connect_lock: tokio::sync::Mutex<()>,
    me: OnceLock<Weak<AntigravityEngine>>,
    done_tx: mpsc::UnboundedSender<PromptDone>,
    done_rx: Mutex<Option<mpsc::UnboundedReceiver<PromptDone>>>,
}

impl AntigravityEngine {
    /// Build the adapter and start the supervisor. The caller keeps the `Arc`.
    pub fn new(config: AntigravityConfig) -> Arc<Self> {
        let (events, _) = broadcast::channel(1024);
        let (done_tx, done_rx) = mpsc::unbounded_channel();
        let engine = Arc::new(Self {
            config,
            events,
            cache: Mutex::new(Cache::default()),
            client: Mutex::new(None),
            connect_lock: tokio::sync::Mutex::new(()),
            me: OnceLock::new(),
            done_tx,
            done_rx: Mutex::new(Some(done_rx)),
        });
        let _ = engine.me.set(Arc::downgrade(&engine));
        {
            let mut cache = engine.cache();
            cache.archived = read_id_set(&engine.overlay_path("antigravity-archived.json"));
            cache.titles = read_map(&engine.overlay_path("antigravity-titles.json"));
            cache.permission = read_map(&engine.overlay_path("antigravity-permissions.json"));
        }
        let runner = Arc::clone(&engine);
        tokio::spawn(async move { runner.run().await });
        engine
    }

    fn cache(&self) -> std::sync::MutexGuard<'_, Cache> {
        self.cache
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    fn emit(&self, event: EngineEvent) {
        let _ = self.events.send(event);
    }

    fn app_home(&self) -> Option<PathBuf> {
        if let Some(path) = &self.config.app_home {
            return Some(path.clone());
        }
        // Isolation rule: an explicit CLI home without an explicit App home is
        // a pure CLI test/portable install and must never inspect the real
        // `~/.gemini/antigravity`.
        if self.config.home.is_some() {
            return None;
        }
        Some(agi_platform::antigravity_app_home())
    }

    fn app_sync_enabled(&self) -> bool {
        self.app_home()
            .map(|home| home.join("conversation_summaries.db").is_file())
            .unwrap_or(false)
    }

    fn mirror_gemini_dir_path(&self) -> PathBuf {
        if let Some(path) = &self.config.mirror_gemini_dir {
            return path.clone();
        }
        if let Some(home) = &self.config.home {
            if home.file_name().and_then(|name| name.to_str()) == Some("antigravity-cli") {
                if let Some(parent) = home.parent() {
                    return parent.to_path_buf();
                }
            }
        }
        agi_platform::antigravity_mirror_gemini_dir()
    }

    fn config_home_path(&self) -> PathBuf {
        if let Some(path) = &self.config.config_home {
            return path.clone();
        }
        if let Some(app) = &self.config.app_home {
            if let Some(parent) = app.parent() {
                if !parent.as_os_str().is_empty() {
                    return parent.join("config");
                }
            }
        }
        agi_platform::antigravity_skills_home()
    }

    fn home(&self) -> PathBuf {
        if self.app_sync_enabled() {
            if let Some(home) = &self.config.home {
                return home.clone();
            }
            return self.mirror_gemini_dir_path().join("antigravity-cli");
        }
        self.config.home.clone().unwrap_or_else(store::cli_home)
    }

    fn client_slot(&self) -> Option<Arc<AcpClient>> {
        self.client
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
    }

    fn overlay_path(&self, name: &str) -> PathBuf {
        agi_platform::data_dir().join(name)
    }

    fn binary(&self) -> Result<PathBuf, EngineError> {
        self.config
            .binary
            .clone()
            .or_else(store::find_binary)
            .ok_or(EngineError::NotConnected {
                engine: EngineId::Antigravity,
            })
    }

    async fn client(&self) -> Result<Arc<AcpClient>, EngineError> {
        if let Some(client) = self.client_slot() {
            return Ok(client);
        }
        self.connect().await
    }

    async fn connect(&self) -> Result<Arc<AcpClient>, EngineError> {
        let _guard = self.connect_lock.lock().await;
        if let Some(client) = self.client_slot() {
            return Ok(client);
        }
        let binary = self.binary()?;
        let gemini_dir = if self.app_sync_enabled() {
            let mirror = self.mirror_gemini_dir_path();
            let config_home = self.config_home_path();
            let mirror_clone = mirror.clone();
            let config_clone = config_home.clone();
            tokio::task::spawn_blocking(move || {
                sync::ensure_mirror_ready(&mirror_clone, &config_clone)
            })
            .await
            .map_err(|error| EngineError::upstream(error.to_string()))?
            .map_err(EngineError::upstream)?;
            Some(mirror)
        } else {
            None
        };
        let weak = self.me.get().cloned();
        let sink: Arc<dyn Fn(Value) + Send + Sync> = Arc::new(move |note| {
            if let Some(engine) = weak.as_ref().and_then(Weak::upgrade) {
                engine.on_notification(&note);
            }
        });
        let client = match AcpClient::spawn(binary, gemini_dir, sink).await {
            Ok(client) => Arc::new(client),
            Err(message) => {
                self.set_status(false, Some(message.clone()));
                return Err(EngineError::upstream(message));
            }
        };
        if let Err(message) = client.initialize().await {
            self.set_status(false, Some(message.clone()));
            return Err(EngineError::upstream(message));
        }
        self.set_status(true, None);
        let mut slot = self.client.lock().unwrap_or_else(|p| p.into_inner());
        *slot = Some(Arc::clone(&client));
        Ok(client)
    }

    fn set_status(&self, connected: bool, detail: Option<String>) {
        let changed = {
            let mut cache = self.cache();
            let changed = cache.connected != connected || cache.detail != detail;
            cache.connected = connected;
            cache.detail = detail.clone();
            changed
        };
        if changed {
            self.emit(EngineEvent::StatusChanged { connected, detail });
        }
    }

    async fn run(self: Arc<Self>) {
        let mut finished = self
            .done_rx
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take();
        loop {
            if self.client_slot().is_none() && self.connect().await.is_err() {
                if self.app_sync_enabled() {
                    tokio::time::sleep(self.app_poll_interval()).await;
                    self.sync_app_sessions().await;
                    continue;
                }
                tokio::time::sleep(Duration::from_secs(5)).await;
                continue;
            }
            let client = self.client_slot();
            let Some(client) = client else {
                continue;
            };
            let sleep = tokio::time::sleep(self.app_poll_interval());
            tokio::pin!(sleep);
            let mut incoming = client.requests.lock().await;
            tokio::select! {
                _ = &mut sleep => {
                    drop(incoming);
                    self.sync_session_list().await;
                    self.sync_app_sessions().await;
                }
                maybe_request = incoming.recv() => {
                    drop(incoming);
                    match maybe_request {
                        Some(request) => self.on_request(request).await,
                        None => self.on_disconnect().await,
                    }
                }
                Some(done) = recv_done(&mut finished) => {
                    drop(incoming);
                    self.on_prompt_done(done).await;
                }
            }
        }
    }

    async fn on_disconnect(&self) {
        {
            let mut slot = self.client.lock().unwrap_or_else(|p| p.into_inner());
            *slot = None;
        }
        self.resolve_all_pending(None).await;
        let now = now_ms();
        let finished_sessions: Vec<String> = {
            let mut cache = self.cache();
            for entry in cache.sessions.values_mut() {
                entry.loaded = false;
            }
            cache.replaying.clear();
            let running: Vec<String> = cache.running.drain().collect();
            for id in &running {
                if let Some(entry) = cache.sessions.get_mut(id) {
                    if entry.projector.in_turn() {
                        entry.projector.finish_turn(now, "error");
                    }
                    entry.meta.updated_at = now;
                }
            }
            running
        };
        for id in finished_sessions {
            self.emit_session(&id);
        }
        self.set_status(false, Some("Antigravity exited; reconnecting".to_string()));
        tokio::time::sleep(Duration::from_millis(500)).await;
    }

    fn app_poll_interval(&self) -> Duration {
        if self.app_sync_enabled()
            && self
                .cache()
                .sessions
                .values()
                .any(|entry| entry.meta.app_running)
        {
            Duration::from_millis(500)
        } else {
            Duration::from_secs(2)
        }
    }

    fn on_notification(&self, note: &Value) {
        let method = note.get("method").and_then(Value::as_str).unwrap_or("");
        if method == "session/update"
            || method.ends_with("/session/update")
            || method.contains("session/update")
        {
            let session_id = note
                .pointer("/params/sessionId")
                .and_then(Value::as_str)
                .unwrap_or("");
            if session_id.is_empty() {
                return;
            }
            let update = note
                .pointer("/params/update")
                .cloned()
                .or_else(|| note.get("params").cloned())
                .unwrap_or(Value::Null);
            self.handle_session_update(session_id, &update);
            return;
        }
        if method == "config_option_update" {
            let params = note.get("params").cloned().unwrap_or(Value::Null);
            let session_id = params
                .get("sessionId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let now = now_ms();
            let mut cache = self.cache();
            let Cache {
                catalog, sessions, ..
            } = &mut *cache;
            let currents = absorb_config(catalog, &params);
            if !session_id.is_empty() {
                if let Some(entry) = sessions.get_mut(&session_id) {
                    apply_currents(&mut entry.meta, catalog, &currents, now);
                }
            }
            drop(cache);
            if !session_id.is_empty() {
                self.emit_session(&session_id);
            }
            return;
        }
        if method == "current_mode_update" {
            let params = note.get("params").cloned().unwrap_or(Value::Null);
            let session_id = params
                .get("sessionId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let mode = params
                .get("currentModeId")
                .or_else(|| params.get("modeId"))
                .or_else(|| params.get("mode"))
                .and_then(Value::as_str)
                .map(str::to_string);
            if !session_id.is_empty() {
                if let Some(mode) = mode {
                    if let Some(entry) = self.cache().sessions.get_mut(&session_id) {
                        entry.meta.mode = Some(mode);
                        entry.meta.updated_at = now_ms();
                    }
                    self.emit_session(&session_id);
                }
            }
        }
    }

    fn handle_session_update(&self, session_id: &str, update: &Value) {
        let now = now_ms();
        let replaying = {
            let mut cache = self.cache();
            let replaying = cache.replaying.contains(session_id);
            let kind = update
                .get("sessionUpdate")
                .and_then(Value::as_str)
                .unwrap_or("");
            if kind == "config_option_update"
                || update.get("configOptions").is_some()
                || update.get("models").is_some()
                || update.get("modes").is_some()
            {
                let Cache {
                    catalog, sessions, ..
                } = &mut *cache;
                let currents = absorb_config(catalog, update);
                if let Some(entry) = sessions.get_mut(session_id) {
                    apply_currents(&mut entry.meta, catalog, &currents, now);
                }
            }
            let Cache { sessions, .. } = &mut *cache;
            let entry = sessions
                .entry(session_id.to_string())
                .or_insert_with(|| SessionEntry::new(session_id, "", now));
            if kind == "current_mode_update" {
                if let Some(mode) = update
                    .get("currentModeId")
                    .or_else(|| update.get("modeId"))
                    .or_else(|| update.get("mode"))
                    .and_then(Value::as_str)
                {
                    entry.meta.mode = Some(mode.to_string());
                }
            }
            entry.projector.apply_update(update, now);
            if let Some(context) = entry.projector.context() {
                entry.meta.context = Some(context);
            }
            if let Some(title) = entry.projector.title().map(str::to_string) {
                entry.meta.title = Some(title);
            }
            entry.meta.updated_at = now;
            replaying
        };
        if replaying {
            return;
        }
        self.publish_live(session_id);
    }

    fn publish_live(&self, session_id: &str) {
        let (emit_records, session) = {
            let mut cache = self.cache();
            let Some(snapshot) = cache
                .sessions
                .get(session_id)
                .map(|entry| entry.projector.snapshot())
            else {
                return;
            };
            let now = now_ms();
            let seen = cache.seen_seq.get(session_id).copied().unwrap_or(0);
            let previous = cache.seen_body.get(session_id).cloned().unwrap_or_default();
            let revised_at = cache.revised_at.get(session_id).copied().unwrap_or(0);
            let plan = plan_publish(&previous, seen, revised_at, now, &snapshot.records, false);
            cache.seen_seq.insert(session_id.to_string(), plan.seen);
            cache.seen_body.insert(session_id.to_string(), plan.bodies);
            if plan.revised_at != revised_at {
                cache
                    .revised_at
                    .insert(session_id.to_string(), plan.revised_at);
            }
            if let Some(entry) = cache.sessions.get_mut(session_id) {
                if let Some(context) = snapshot.context {
                    entry.meta.context = Some(context);
                }
                if let Some(title) = snapshot.title.clone() {
                    entry.meta.title = Some(title);
                }
                entry.meta.updated_at = now;
            }
            let session = session_of(&cache, session_id);
            (plan.emit, session)
        };
        let key = SessionKey::new(EngineId::Antigravity, session_id);
        for record in emit_records {
            self.emit(EngineEvent::RecordAppended {
                session: key.clone(),
                record,
            });
        }
        if let Some(session) = session {
            self.emit(EngineEvent::SessionUpdated(session));
        }
    }

    fn emit_session(&self, session_id: &str) {
        let session = {
            let cache = self.cache();
            session_of(&cache, session_id)
        };
        if let Some(session) = session {
            self.emit(EngineEvent::SessionUpdated(session));
        }
    }

    async fn sync_session_list(&self) {
        let client = self.client_slot();
        let Some(client) = client else {
            return;
        };
        let result = match tokio::time::timeout(
            Duration::from_secs(3),
            client.call("session/list", json!({})),
        )
        .await
        {
            Ok(Ok(value)) => value,
            _ => return,
        };
        let items = result
            .get("sessions")
            .and_then(Value::as_array)
            .cloned()
            .or_else(|| result.as_array().cloned())
            .unwrap_or_default();
        let now = now_ms();
        let mut cache = self.cache();
        for item in items {
            let id = item
                .get("sessionId")
                .or_else(|| item.get("id"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if id.is_empty() {
                continue;
            }
            let cwd = item
                .get("cwd")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let title = item
                .get("title")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|title| !title.is_empty())
                .map(str::to_string);
            let updated = item
                .get("updatedAt")
                .or_else(|| item.get("updated_at"))
                .map(parse_time_value)
                .unwrap_or(0);
            let entry = cache
                .sessions
                .entry(id.to_string())
                .or_insert_with(|| SessionEntry::new(id, &cwd, now));
            if !cwd.is_empty() {
                entry.meta.cwd = cwd;
            }
            if let Some(title) = title {
                entry.meta.title = Some(title);
            }
            if updated > entry.meta.updated_at {
                entry.meta.updated_at = updated;
            }
        }
    }

    async fn sync_app_sessions(&self) {
        if !self.app_sync_enabled() {
            return;
        }
        let Some(app_home) = self.app_home() else {
            return;
        };
        let config_home = self.config_home_path();
        let list_home = app_home.clone();
        let summaries = match tokio::task::spawn_blocking(move || {
            app_store::list_app_sessions(&list_home, &config_home)
        })
        .await
        {
            Ok(summaries) => summaries,
            Err(_) => return,
        };
        let now = now_ms();
        let targets: Vec<String> = {
            let cache = self.cache();
            summaries
                .iter()
                .filter_map(|summary| {
                    if cache
                        .sessions
                        .get(&summary.id)
                        .map(|entry| entry.loaded)
                        .unwrap_or(false)
                        || cache.running.contains(&summary.id)
                    {
                        return None;
                    }
                    let known = cache.sessions.contains_key(&summary.id);
                    let watched = cache.watched_app.contains(&summary.id);
                    if summary.gui_running || watched || !known {
                        Some(summary.id.clone())
                    } else {
                        None
                    }
                })
                .collect()
        };
        let snapshots: HashMap<String, AppTranscriptSnapshot> = if targets.is_empty() {
            HashMap::new()
        } else {
            let snap_home = app_home.clone();
            tokio::task::spawn_blocking(move || {
                let mut out = HashMap::new();
                for id in targets {
                    if let Ok(snapshot) = app_store::read_app_transcript(&snap_home, &id) {
                        out.insert(id, snapshot);
                    }
                }
                out
            })
            .await
            .unwrap_or_default()
        };
        let summaries: HashMap<String, AppSessionSummary> = summaries
            .into_iter()
            .map(|summary| (summary.id.clone(), summary))
            .collect();
        let mut changed: HashSet<String> = HashSet::new();
        let mut appends: Vec<(String, Record)> = Vec::new();
        {
            let mut cache = self.cache();
            for (id, summary) in &summaries {
                let known = cache.sessions.contains_key(id);
                let mut entry_changed = false;
                {
                    let session_running = cache.running.contains(id);
                    let entry = cache.sessions.entry(id.clone()).or_insert_with(|| {
                        let initial = if summary.updated_at > 0 {
                            summary.updated_at
                        } else {
                            now
                        };
                        SessionEntry::new(id, summary.cwd.as_deref().unwrap_or(""), initial)
                    });
                    if !known {
                        entry_changed = true;
                    }
                    if let Some(cwd) = &summary.cwd {
                        if !cwd.is_empty() && entry.meta.cwd != *cwd {
                            entry.meta.cwd = cwd.clone();
                            entry_changed = true;
                        }
                    }
                    if let Some(title) = &summary.title {
                        if !title.is_empty() && entry.meta.title.as_deref() != Some(title.as_str())
                        {
                            entry.meta.title = Some(title.clone());
                            entry_changed = true;
                        }
                    }
                    if summary.updated_at > entry.meta.updated_at {
                        entry.meta.updated_at = summary.updated_at;
                        entry_changed = true;
                    }
                    if entry.meta.archived != summary.archived {
                        entry.meta.archived = summary.archived;
                        entry_changed = true;
                    }
                    if entry.meta.app_running != summary.gui_running {
                        entry.meta.app_running = summary.gui_running;
                        entry_changed = true;
                    }
                    if entry.loaded
                        && !session_running
                        && entry.meta.app_steps > 0
                        && summary.step_count > entry.meta.app_steps
                    {
                        entry.loaded = false;
                        entry.hydrated = false;
                        entry_changed = true;
                    }
                    if entry.meta.app_steps != summary.step_count {
                        entry.meta.app_steps = summary.step_count;
                        entry_changed = true;
                    }
                }
                if entry_changed {
                    changed.insert(id.clone());
                }
            }
            for (id, snapshot) in &snapshots {
                if cache.running.contains(id)
                    || cache
                        .sessions
                        .get(id)
                        .map(|entry| entry.loaded)
                        .unwrap_or(false)
                {
                    continue;
                }
                let mut meta_changed = false;
                if let Some(entry) = cache.sessions.get_mut(id) {
                    let old_turns = entry.meta.turns;
                    let old_model = entry.meta.model.clone();
                    let old_effort = entry.meta.effort.clone();
                    let old_running = entry.meta.app_running;
                    entry.meta.turns = Some(snapshot.turns);
                    if let Some(model) = &snapshot.model {
                        entry.meta.model = Some(model.clone());
                    }
                    if let Some(effort) = &snapshot.effort {
                        entry.meta.effort = Some(effort.clone());
                    }
                    if snapshot.in_flight_running {
                        entry.meta.app_running = true;
                    }
                    if old_turns != entry.meta.turns
                        || old_model != entry.meta.model
                        || old_effort != entry.meta.effort
                        || old_running != entry.meta.app_running
                    {
                        meta_changed = true;
                    }
                }
                let seen = cache.gui_seen_seq.get(id).copied().unwrap_or(0);
                let previous = cache.gui_seen_body.get(id).cloned().unwrap_or_default();
                let revised = cache.gui_revised_at.get(id).copied().unwrap_or(0);
                let plan = plan_publish(&previous, seen, revised, now, &snapshot.records, false);
                cache.gui_seen_seq.insert(id.clone(), plan.seen);
                cache.gui_seen_body.insert(id.clone(), plan.bodies);
                if plan.revised_at != revised {
                    cache.gui_revised_at.insert(id.clone(), plan.revised_at);
                }
                if !plan.emit.is_empty() {
                    meta_changed = true;
                    if let Some(entry) = cache.sessions.get_mut(id) {
                        entry.meta.updated_at = now;
                    }
                    for record in plan.emit {
                        appends.push((id.clone(), record));
                    }
                }
                if meta_changed {
                    changed.insert(id.clone());
                }
            }
        }
        for (id, record) in appends {
            self.emit(EngineEvent::RecordAppended {
                session: SessionKey::new(EngineId::Antigravity, &id),
                record,
            });
        }
        for id in changed {
            self.emit_session(&id);
        }
    }

    fn absorb_app_snapshot_meta(
        &self,
        session_id: &str,
        snapshot: &AppTranscriptSnapshot,
        now: i64,
    ) -> bool {
        let mut cache = self.cache();
        let Some(entry) = cache.sessions.get_mut(session_id) else {
            return false;
        };
        let mut changed = false;
        if entry.meta.turns != Some(snapshot.turns) {
            entry.meta.turns = Some(snapshot.turns);
            changed = true;
        }
        if let Some(model) = &snapshot.model {
            if entry.meta.model.as_deref() != Some(model.as_str()) {
                entry.meta.model = Some(model.clone());
                changed = true;
            }
        }
        if let Some(effort) = &snapshot.effort {
            if entry.meta.effort.as_deref() != Some(effort.as_str()) {
                entry.meta.effort = Some(effort.clone());
                changed = true;
            }
        }
        if snapshot.in_flight_running && !entry.meta.app_running {
            entry.meta.app_running = true;
            changed = true;
        }
        if changed {
            entry.meta.updated_at = now;
        }
        changed
    }

    async fn read_app_snapshot(
        &self,
        cid: &str,
    ) -> Result<Option<AppTranscriptSnapshot>, EngineError> {
        if !self.app_sync_enabled() {
            return Ok(None);
        }
        let Some(app_home) = self.app_home() else {
            return Ok(None);
        };
        let cid = cid.to_string();
        tokio::task::spawn_blocking(move || {
            let db_path = app_home.join("conversations").join(format!("{cid}.db"));
            let transcript = app_home
                .join("brain")
                .join(&cid)
                .join(".system_generated")
                .join("logs")
                .join("transcript.jsonl");
            if !db_path.is_file() && !transcript.is_file() {
                return Ok(None);
            }
            app_store::read_app_transcript(&app_home, &cid).map(Some)
        })
        .await
        .map_err(|error| EngineError::upstream(error.to_string()))?
        .map_err(EngineError::upstream)
    }

    async fn app_snapshot_if_unloaded(
        &self,
        session: &SessionKey,
    ) -> Result<Option<AppTranscriptSnapshot>, EngineError> {
        if !self.app_sync_enabled() {
            return Ok(None);
        }
        let id = session.raw().to_string();
        {
            let cache = self.cache();
            if let Some(entry) = cache.sessions.get(&id) {
                if entry.loaded || cache.running.contains(&id) {
                    return Ok(None);
                }
            }
        }
        self.cache().watched_app.insert(id.clone());
        self.read_app_snapshot(&id).await
    }

    async fn write_back_session(&self, session_id: &str) {
        if !self.app_sync_enabled() {
            return;
        }
        let Some(app_home) = self.app_home() else {
            return;
        };
        let config_home = self.config_home_path();
        let mirror_home = self.home();
        let (cwd, title, archived) = {
            let cache = self.cache();
            let Some(entry) = cache.sessions.get(session_id) else {
                return;
            };
            let title = cache
                .titles
                .get(session_id)
                .cloned()
                .or_else(|| entry.meta.title.clone())
                .or_else(|| entry.projector.title().map(str::to_string));
            let archived = cache.archived.contains(session_id) || entry.meta.archived;
            (entry.meta.cwd.clone(), title, archived)
        };
        let cid = session_id.to_string();
        let outcome = tokio::task::spawn_blocking(move || {
            sync::sync_mirror_to_app(
                &mirror_home,
                &app_home,
                &config_home,
                &cid,
                &cwd,
                title.as_deref(),
                archived,
            )
        })
        .await;
        match outcome {
            Ok(Ok(outcome)) => {
                if outcome.existed_in_app {
                    tracing::info!(
                        target: "agi_engine_antigravity",
                        session = session_id,
                        steps = outcome.steps,
                        "updated existing Antigravity App conversation"
                    );
                    self.emit(EngineEvent::Notice {
                        level: "info".to_string(),
                        message: "Updated an existing Antigravity App conversation; restart the Antigravity App if its window shows stale content.".to_string(),
                    });
                }
            }
            Ok(Err(message)) => {
                tracing::debug!(
                    target: "agi_engine_antigravity",
                    "App write-back skipped for {session_id}: {message}"
                );
            }
            Err(error) => {
                tracing::warn!(
                    target: "agi_engine_antigravity",
                    "App write-back task failed for {session_id}: {error}"
                );
            }
        }
    }

    async fn stored(&self, session: &SessionKey) -> Result<SessionMeta, EngineError> {
        if !self.cache().sessions.contains_key(session.raw()) {
            if self.app_sync_enabled() {
                self.sync_app_sessions().await;
            }
            if !self.cache().sessions.contains_key(session.raw()) {
                let _ = self.client().await;
                self.sync_session_list().await;
            }
        }
        let cache = self.cache();
        cache
            .sessions
            .get(session.raw())
            .map(|entry| entry.meta.clone())
            .ok_or_else(|| EngineError::UnknownSession(session.clone()))
    }

    async fn ensure_loaded(&self, session: &SessionKey) -> Result<(), EngineError> {
        let (loaded, hydrated, cwd) = {
            let cache = self.cache();
            let entry = cache
                .sessions
                .get(session.raw())
                .ok_or_else(|| EngineError::UnknownSession(session.clone()))?;
            (entry.loaded, entry.hydrated, entry.meta.cwd.clone())
        };
        if loaded {
            return Ok(());
        }
        let client = self.client().await?;
        if hydrated {
            let result = client
                .call(
                    "session/resume",
                    json!({
                        "sessionId": session.raw(),
                        "cwd": cwd,
                        "mcpServers": [],
                    }),
                )
                .await;
            if let Ok(result) = result {
                self.absorb_config_result(session.raw(), &result);
                {
                    let mut cache = self.cache();
                    if let Some(entry) = cache.sessions.get_mut(session.raw()) {
                        entry.loaded = true;
                        entry.hydrated = true;
                        entry.meta.updated_at = now_ms();
                    }
                }
                self.emit_session(session.raw());
                return Ok(());
            }
        }
        self.cache().replaying.insert(session.raw().to_string());
        let result = client
            .call(
                "session/load",
                json!({
                    "sessionId": session.raw(),
                    "cwd": cwd,
                    "mcpServers": [],
                }),
            )
            .await;
        match result {
            Ok(result) => {
                let now = now_ms();
                {
                    let mut cache = self.cache();
                    cache.replaying.remove(session.raw());
                    if let Some(entry) = cache.sessions.get_mut(session.raw()) {
                        if entry.projector.in_turn() {
                            entry.projector.finish_turn(now, "end_turn");
                        }
                        if let Some(context) = entry.projector.context() {
                            entry.meta.context = Some(context);
                        }
                        if let Some(title) = entry.projector.title().map(str::to_string) {
                            entry.meta.title = Some(title);
                        }
                        entry.loaded = true;
                        entry.hydrated = true;
                        entry.meta.updated_at = now;
                    }
                    let Cache {
                        catalog,
                        sessions,
                        seen_seq,
                        seen_body,
                        revised_at,
                        ..
                    } = &mut *cache;
                    let currents = absorb_config(catalog, &result);
                    if let Some(entry) = sessions.get_mut(session.raw()) {
                        apply_currents(&mut entry.meta, catalog, &currents, now);
                    }
                    let records = sessions
                        .get(session.raw())
                        .map(|entry| entry.projector.snapshot().records)
                        .unwrap_or_default();
                    let seen = seen_seq.get(session.raw()).copied().unwrap_or(0);
                    let previous = seen_body.get(session.raw()).cloned().unwrap_or_default();
                    let plan = plan_publish(
                        &previous,
                        seen,
                        revised_at.get(session.raw()).copied().unwrap_or(0),
                        now,
                        &records,
                        true,
                    );
                    seen_seq.insert(session.raw().to_string(), plan.seen);
                    seen_body.insert(session.raw().to_string(), plan.bodies);
                }
                self.emit_session(session.raw());
                Ok(())
            }
            Err(message) => {
                self.cache().replaying.remove(session.raw());
                Err(EngineError::upstream(message))
            }
        }
    }

    fn absorb_config_result(&self, session_id: &str, result: &Value) {
        if result.get("configOptions").is_none()
            && result.get("models").is_none()
            && result.get("modes").is_none()
        {
            return;
        }
        let now = now_ms();
        let mut cache = self.cache();
        let Cache {
            catalog, sessions, ..
        } = &mut *cache;
        let currents = absorb_config(catalog, result);
        if let Some(entry) = sessions.get_mut(session_id) {
            apply_currents(&mut entry.meta, catalog, &currents, now);
        }
    }

    async fn send_prompt(
        &self,
        session: &SessionKey,
        text: &str,
        attachments: &[PromptAttachment],
        operation_id: Option<String>,
    ) -> Result<(), EngineError> {
        self.stored(session).await?;
        let cid = session.raw().to_string();
        if self.app_sync_enabled() {
            if let Some(app_home) = self.app_home() {
                if let Some(snapshot) = self.read_app_snapshot(&cid).await? {
                    self.absorb_app_snapshot_meta(&cid, &snapshot, now_ms());
                }
                let app_db = app_home.join("conversations").join(format!("{cid}.db"));
                if app_db.is_file() {
                    let mirror_home = self.home();
                    let app_home_task = app_home.clone();
                    let mirror_task = mirror_home.clone();
                    let cid_task = cid.clone();
                    let synced = tokio::task::spawn_blocking(move || -> Result<bool, String> {
                        if sync::is_gui_session_running(&app_home_task, &cid_task) {
                            return Err(sync::GUI_RUNNING_MESSAGE.to_string());
                        }
                        let app_db = app_home_task
                            .join("conversations")
                            .join(format!("{cid_task}.db"));
                        let mirror_db = mirror_task
                            .join("conversations")
                            .join(format!("{cid_task}.db"));
                        let app_steps = sync::conversation_step_count(&app_db)?;
                        let mirror_steps = if mirror_db.is_file() {
                            sync::conversation_step_count(&mirror_db).unwrap_or(0)
                        } else {
                            0
                        };
                        if !mirror_db.is_file() || mirror_steps < app_steps {
                            sync::sync_app_to_mirror(&app_home_task, &mirror_task, &cid_task)?;
                            Ok(true)
                        } else {
                            Ok(false)
                        }
                    })
                    .await
                    .map_err(|error| EngineError::upstream(error.to_string()))?
                    .map_err(EngineError::upstream)?;
                    if synced {
                        let mut cache = self.cache();
                        if let Some(entry) = cache.sessions.get_mut(&cid) {
                            entry.loaded = false;
                            entry.hydrated = false;
                            entry.projector = Projector::new();
                        }
                        cache.seen_seq.remove(&cid);
                        cache.seen_body.remove(&cid);
                        cache.revised_at.remove(&cid);
                        cache.gui_seen_seq.remove(&cid);
                        cache.gui_seen_body.remove(&cid);
                        cache.gui_revised_at.remove(&cid);
                    }
                }
            }
        }
        let (prior_model, prior_effort) = {
            let cache = self.cache();
            cache
                .sessions
                .get(&cid)
                .map(|entry| (entry.meta.model.clone(), entry.meta.effort.clone()))
                .unwrap_or((None, None))
        };
        let meta = self.stored(session).await?;
        self.ensure_loaded(session).await?;
        if self.app_sync_enabled() {
            if let Some(model) = prior_model {
                if !model.is_empty() {
                    self.set_model_with_effort(session, &model, prior_effort.as_deref())
                        .await?;
                }
            }
        }
        let client = self.client().await?;
        let mut prompt = Vec::new();
        if !text.is_empty() {
            prompt.push(json!({"type": "text", "text": text}));
        }
        for attachment in attachments {
            match attachment.kind {
                AttachmentKind::Image => {
                    prompt.push(json!({
                        "type": "image",
                        "mimeType": attachment.media_type,
                        "data": base64::engine::general_purpose::STANDARD.encode(&attachment.bytes),
                    }));
                }
                AttachmentKind::File => {
                    if attachment.media_type.starts_with("audio/") {
                        prompt.push(json!({
                            "type": "audio",
                            "mimeType": attachment.media_type,
                            "data": base64::engine::general_purpose::STANDARD.encode(&attachment.bytes),
                        }));
                    } else {
                        let staged = stage_attachment(&meta.cwd, attachment);
                        let name = &attachment.name;
                        let blocked = match staged {
                            Some(path) => format!("Attached file {name} is at {path}"),
                            None => format!("Attached file: {name}"),
                        };
                        prompt.push(json!({ "type": "text", "text": blocked }));
                    }
                }
            }
        }
        if prompt.is_empty() {
            return Err(EngineError::upstream("empty prompt"));
        }
        let synthetic = if !text.is_empty() {
            text.to_string()
        } else {
            attachments
                .iter()
                .map(|attachment| format!("[{}: {}]", attachment.kind.as_str(), attachment.name))
                .collect::<Vec<_>>()
                .join("\n")
        };
        let now = now_ms();
        let generation = {
            let mut cache = self.cache();
            let generation = {
                let next = cache.turn_gen.entry(session.raw().to_string()).or_insert(0);
                *next = next.saturating_add(1);
                *next
            };
            cache.running.insert(session.raw().to_string());
            if let Some(entry) = cache.sessions.get_mut(session.raw()) {
                let update = json!({
                    "sessionUpdate": "user_message_chunk",
                    "content": { "type": "text", "text": synthetic },
                    "__agi_new_turn": true,
                });
                entry.projector.apply_update(&update, now);
                entry.meta.updated_at = now;
            }
            if let Some(operation_id) = &operation_id {
                cache.operations.insert(
                    operation_id.clone(),
                    PromptEngineTurnReceipt {
                        request_id: operation_id.clone(),
                        message_id: session.raw().to_string(),
                        turn_id: format!("{}:{}", session.raw(), generation),
                        turn_ended: false,
                    },
                );
            }
            generation
        };
        self.publish_live(session.raw());
        let session_id = session.raw().to_string();
        let done = self.done_tx.clone();
        let client = Arc::clone(&client);
        tokio::spawn(async move {
            let result = client
                .call(
                    "session/prompt",
                    json!({ "sessionId": session_id, "prompt": prompt }),
                )
                .await;
            if let Err(message) = &result {
                tracing::warn!(target: "agi_engine_antigravity", "prompt failed: {message}");
            }
            let _ = done.send(PromptDone {
                session_id,
                generation,
                operation_id,
                result,
            });
        });
        Ok(())
    }

    async fn on_prompt_done(&self, done: PromptDone) {
        let active = {
            let cache = self.cache();
            cache.turn_gen.get(&done.session_id).copied()
        };
        if active != Some(done.generation) {
            return;
        }
        let now = now_ms();
        match &done.result {
            Ok(value) => {
                let stop_reason = value
                    .get("stopReason")
                    .and_then(Value::as_str)
                    .unwrap_or("end_turn")
                    .to_string();
                let result_tokens = value.get("usage").and_then(project::parse_turn_tokens);
                {
                    let mut cache = self.cache();
                    let tokens;
                    {
                        let Some(entry) = cache.sessions.get_mut(&done.session_id) else {
                            cache.running.remove(&done.session_id);
                            return;
                        };
                        if entry.projector.in_turn() {
                            entry.projector.finish_turn(now, &stop_reason);
                        }
                        tokens = result_tokens.or_else(|| entry.projector.pending_usage().cloned());
                        if let Some(tokens) = &tokens {
                            entry.usage.add(tokens);
                            let turn = entry.projector.current_turn();
                            if turn > 0 {
                                entry.turn_usage.insert(turn, tokens.total_tokens());
                            }
                        }
                        entry.projector.clear_pending_usage();
                        entry.meta.updated_at = now;
                    }
                    cache.running.remove(&done.session_id);
                    mark_receipt(&mut cache, &done);
                }
                self.publish_live(&done.session_id);
            }
            Err(message) => {
                tracing::warn!(target: "agi_engine_antigravity", "turn failed: {message}");
                {
                    let mut cache = self.cache();
                    if let Some(entry) = cache.sessions.get_mut(&done.session_id) {
                        if entry.projector.in_turn() {
                            entry.projector.finish_turn(now, "error");
                        }
                        entry.projector.clear_pending_usage();
                        entry.meta.updated_at = now;
                    }
                    cache.running.remove(&done.session_id);
                    mark_receipt(&mut cache, &done);
                }
                self.publish_live(&done.session_id);
            }
        }
        self.write_back_session(&done.session_id).await;
    }

    async fn on_request(&self, request: AgentRequest) {
        if request.method == "session/request_permission" || request.method.contains("permission") {
            self.park_permission(request).await;
            return;
        }
        if request.method.contains("ask_user") || request.method.contains("question") {
            self.park_question(request).await;
            return;
        }
        let client = self
            .client
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone();
        if let Some(client) = client {
            let _ = client
                .respond_error(
                    &request.id,
                    "agi-mizar does not implement this client method",
                )
                .await;
        }
    }

    async fn park_permission(&self, request: AgentRequest) {
        let session_id = request
            .params
            .get("sessionId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let options = permission_options(&request.params);
        let title = request
            .params
            .pointer("/toolCall/title")
            .or_else(|| request.params.pointer("/toolCall/name"))
            .or_else(|| request.params.pointer("/toolCall/kind"))
            .and_then(Value::as_str)
            .unwrap_or("permission")
            .to_string();
        let detail = request
            .params
            .pointer("/toolCall/rawInput")
            .or_else(|| request.params.pointer("/toolCall/args"))
            .map(|value| value.to_string());
        let id = format!("antigravity:{session_id}:{}", id_text(&request.id));
        {
            let mut cache = self.cache();
            cache.pending.insert(
                id.clone(),
                Pending {
                    rpc_id: request.id.clone(),
                    session_id: session_id.clone(),
                    options,
                    kind: InteractionKind::Approval,
                },
            );
        }
        self.emit(EngineEvent::InteractionRequested(Interaction {
            id,
            session: if session_id.is_empty() {
                None
            } else {
                Some(SessionKey::new(EngineId::Antigravity, session_id))
            },
            kind: InteractionKind::Approval,
            title,
            detail,
            requested_at: now_ms(),
            questions: Vec::new(),
        }));
    }

    async fn park_question(&self, request: AgentRequest) {
        let session_id = request
            .params
            .get("sessionId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let questions = questions_of(&request.params);
        if questions.is_empty() {
            self.park_permission(request).await;
            return;
        }
        let id = format!("antigravity:{session_id}:{}", id_text(&request.id));
        let title = questions
            .first()
            .map(|question| question.text.clone())
            .unwrap_or_else(|| "question".to_string());
        {
            let mut cache = self.cache();
            cache.pending.insert(
                id.clone(),
                Pending {
                    rpc_id: request.id.clone(),
                    session_id: session_id.clone(),
                    options: Vec::new(),
                    kind: InteractionKind::Question,
                },
            );
        }
        self.emit(EngineEvent::InteractionRequested(Interaction {
            id,
            session: if session_id.is_empty() {
                None
            } else {
                Some(SessionKey::new(EngineId::Antigravity, session_id))
            },
            kind: InteractionKind::Question,
            title,
            detail: None,
            requested_at: now_ms(),
            questions,
        }));
    }

    async fn resolve_pending_for_session(&self, session_id: &str, client: Option<Arc<AcpClient>>) {
        let pending: Vec<(String, Pending)> = {
            let mut cache = self.cache();
            let ids: Vec<String> = cache
                .pending
                .iter()
                .filter(|(_, pending)| pending.session_id == session_id)
                .map(|(id, _)| id.clone())
                .collect();
            ids.into_iter()
                .filter_map(|id| cache.pending.remove(&id).map(|pending| (id, pending)))
                .collect()
        };
        for (id, pending) in pending {
            if let Some(client) = &client {
                let result = match pending.kind {
                    InteractionKind::Approval => {
                        json!({ "outcome": { "outcome": "cancelled" } })
                    }
                    InteractionKind::Question => {
                        json!({ "outcome": { "outcome": "cancelled" } })
                    }
                };
                let _ = client.respond(&pending.rpc_id, result).await;
            }
            self.emit(EngineEvent::InteractionResolved { id });
        }
    }

    async fn resolve_all_pending(&self, client: Option<Arc<AcpClient>>) {
        let session_ids: Vec<String> = {
            let cache = self.cache();
            cache
                .pending
                .values()
                .map(|pending| pending.session_id.clone())
                .collect::<HashSet<_>>()
                .into_iter()
                .collect()
        };
        for session_id in session_ids {
            self.resolve_pending_for_session(&session_id, client.clone())
                .await;
        }
    }
}

async fn recv_done(slot: &mut Option<mpsc::UnboundedReceiver<PromptDone>>) -> Option<PromptDone> {
    let rx = slot.as_mut()?;
    rx.recv().await
}

fn mark_receipt(cache: &mut Cache, done: &PromptDone) {
    if let Some(operation_id) = &done.operation_id {
        if let Some(receipt) = cache.operations.get_mut(operation_id) {
            receipt.turn_ended = true;
        }
    } else {
        for receipt in cache.operations.values_mut() {
            if receipt.message_id == done.session_id && !receipt.turn_ended {
                receipt.turn_ended = true;
            }
        }
    }
}

fn id_text(id: &Value) -> String {
    match id {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn session_of(cache: &Cache, session_id: &str) -> Option<Session> {
    let entry = cache.sessions.get(session_id)?;
    let title = cache
        .titles
        .get(session_id)
        .cloned()
        .or_else(|| entry.meta.title.clone())
        .or_else(|| entry.projector.title().map(str::to_string));
    let context = entry.projector.context().or(entry.meta.context);
    Some(Session {
        key: SessionKey::new(EngineId::Antigravity, session_id),
        cwd: if entry.meta.cwd.is_empty() {
            None
        } else {
            Some(entry.meta.cwd.clone())
        },
        title,
        model: entry.meta.model.clone(),
        updated_at: entry.meta.updated_at,
        running: cache.running.contains(session_id) || entry.meta.app_running,
        parent: entry.meta.parent.clone(),
        origin: entry.meta.origin.clone(),
        source: None,
        turns: entry.meta.turns.unwrap_or_else(|| entry.projector.turns()),
        context,
    })
}

fn permission_options(params: &Value) -> Vec<PermOption> {
    let Some(items) = params.get("options").and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let id = item.get("optionId").and_then(Value::as_str)?.to_string();
            let kind = item
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("allow_once")
                .to_string();
            Some(PermOption { id, kind })
        })
        .collect()
}

fn questions_of(params: &Value) -> Vec<agi_protocol::domain::Question> {
    let items = params
        .get("questions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    items
        .iter()
        .enumerate()
        .filter_map(|(index, item)| {
            let text = item
                .get("question")
                .or_else(|| item.get("text"))
                .and_then(Value::as_str)?
                .to_string();
            let options = item
                .get("options")
                .and_then(Value::as_array)
                .map(|options| {
                    options
                        .iter()
                        .filter_map(|option| {
                            option
                                .get("label")
                                .or_else(|| option.get("name"))
                                .and_then(Value::as_str)
                                .map(str::to_string)
                        })
                        .collect()
                })
                .unwrap_or_default();
            Some(agi_protocol::domain::Question {
                id: item
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("q{index}")),
                text,
                header: item
                    .get("header")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                detail: None,
                options,
                multi_select: item
                    .get("multiSelect")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            })
        })
        .collect()
}

fn presets() -> Vec<PermissionPreset> {
    vec![
        PermissionPreset {
            id: "default".to_string(),
            label: "Default".to_string(),
            description: Some("Ask before tools that need approval.".to_string()),
        },
        PermissionPreset {
            id: "accept-edits".to_string(),
            label: "Accept edits".to_string(),
            description: Some("Allow file edits and ask for the rest.".to_string()),
        },
        PermissionPreset {
            id: "auto".to_string(),
            label: "Auto".to_string(),
            description: Some("Let Antigravity decide which tools to run.".to_string()),
        },
        PermissionPreset {
            id: "plan".to_string(),
            label: "Plan".to_string(),
            description: Some("Plan changes without applying edits.".to_string()),
        },
    ]
}

fn provider_for(model: &str) -> &'static str {
    let lower = model.to_ascii_lowercase();
    if lower.starts_with("gemini") {
        "google"
    } else if lower.starts_with("claude") {
        "anthropic"
    } else {
        "antigravity"
    }
}

fn split_effort(model: &str) -> Option<(&str, &str)> {
    for effort in ["xhigh", "medium", "high", "low"] {
        let suffix = format!("-{effort}");
        if let Some(base) = model.strip_suffix(&suffix) {
            if !base.is_empty() {
                return Some((base, effort));
            }
        }
    }
    None
}

fn strip_effort_label(name: &str) -> String {
    let trimmed = name.trim();
    let lower = trimmed.to_ascii_lowercase();
    for effort in ["xhigh", "high", "medium", "low", "extra"] {
        let suffix = format!(" ({effort})");
        if lower.ends_with(&suffix) {
            return trimmed[..trimmed.len() - suffix.len()]
                .trim_end()
                .to_string();
        }
    }
    trimmed.to_string()
}

fn rebuild_models_from_available(catalog: &mut CatalogState) {
    let available = catalog.available.clone();
    let names = catalog.available_names.clone();
    let mut efforts: HashMap<String, Vec<String>> = HashMap::new();
    let mut additions: Vec<ModelDef> = Vec::new();
    for id in &available {
        if let Some((base, effort)) = split_effort(id) {
            let base = base.to_string();
            if !catalog.models.iter().any(|model| model.id == base)
                && !additions.iter().any(|model| model.id == base)
            {
                let name = names
                    .get(id)
                    .map(|name| {
                        let stripped = name.strip_suffix(&format!("-{effort}")).unwrap_or(name);
                        strip_effort_label(stripped)
                    })
                    .filter(|name| !name.is_empty())
                    .unwrap_or_else(|| base.clone());
                additions.push(ModelDef {
                    id: base.clone(),
                    name,
                });
            }
            let list = efforts.entry(base).or_default();
            if !list.iter().any(|item| item == effort) {
                list.push(effort.to_string());
            }
        } else if !catalog.models.iter().any(|model| model.id == *id)
            && !additions.iter().any(|model| model.id == *id)
        {
            additions.push(ModelDef {
                id: id.clone(),
                name: names
                    .get(id)
                    .map(|name| strip_effort_label(name))
                    .filter(|name| !name.is_empty())
                    .unwrap_or_else(|| id.clone()),
            });
        }
    }
    catalog.models.extend(additions);
    catalog.model_efforts = efforts;
}

fn absorb_config(catalog: &mut CatalogState, value: &Value) -> Currents {
    let mut currents = Currents::default();
    if let Some(options) = value.get("configOptions").and_then(Value::as_array) {
        for option in options {
            let id = option.get("id").and_then(Value::as_str).unwrap_or("");
            let current = option
                .get("currentValue")
                .and_then(Value::as_str)
                .map(str::to_string);
            let items = option.get("options").and_then(Value::as_array);
            match id {
                "model" => {
                    if let Some(items) = items {
                        let mut models = Vec::new();
                        for item in items {
                            let val = item
                                .get("value")
                                .or_else(|| item.get("id"))
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            if val.is_empty() {
                                continue;
                            }
                            let name = item
                                .get("name")
                                .or_else(|| item.get("label"))
                                .and_then(Value::as_str)
                                .unwrap_or(val)
                                .to_string();
                            if !models.iter().any(|model: &ModelDef| model.id == val) {
                                models.push(ModelDef {
                                    id: val.to_string(),
                                    name,
                                });
                            }
                        }
                        if !models.is_empty() {
                            catalog.models = models;
                        }
                    }
                    if let Some(current) = current {
                        currents.model = Some(current);
                    }
                }
                "thought_level" | "reasoning_effort" => {
                    if let Some(items) = items {
                        let mut levels = Vec::new();
                        for item in items {
                            let val = item
                                .get("value")
                                .or_else(|| item.get("id"))
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            if !val.is_empty() && !levels.iter().any(|level| level == val) {
                                levels.push(val.to_string());
                            }
                        }
                        if !levels.is_empty() {
                            catalog.thought_levels = levels;
                        }
                    }
                    if let Some(current) = current {
                        currents.effort = Some(current);
                    }
                }
                "mode" => {
                    if let Some(current) = current {
                        currents.mode = Some(current);
                    }
                }
                _ => {}
            }
        }
    }
    if let Some(models) = value.get("models") {
        if let Some(current) = models.get("currentModelId").and_then(Value::as_str) {
            currents.composite_model = Some(current.to_string());
        }
        if let Some(items) = models.get("availableModels").and_then(Value::as_array) {
            let mut available = Vec::new();
            let mut names = HashMap::new();
            for item in items {
                let (id, name) = match item {
                    Value::String(id) => (id.clone(), id.clone()),
                    _ => {
                        let id = item
                            .get("modelId")
                            .or_else(|| item.get("id"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let name = item.get("name").and_then(Value::as_str).unwrap_or(id);
                        (id.to_string(), name.to_string())
                    }
                };
                if id.is_empty() {
                    continue;
                }
                if !available.contains(&id) {
                    available.push(id.clone());
                }
                names.insert(id, name);
            }
            if !available.is_empty() {
                catalog.available = available;
                catalog.available_names = names;
                rebuild_models_from_available(catalog);
            }
        }
    }
    if let Some(modes) = value.get("modes") {
        if let Some(current) = modes.get("currentModeId").and_then(Value::as_str) {
            currents.mode_from_modes = Some(current.to_string());
        }
    }
    if let Some(composite) = currents.composite_model.as_deref() {
        if let Some((base, effort)) = split_effort(composite) {
            if currents.model.is_none() {
                currents.model = Some(base.to_string());
            }
            if currents.effort.is_none() {
                currents.effort = Some(effort.to_string());
            }
        } else if currents.model.is_none() {
            currents.model = Some(composite.to_string());
        }
    }
    if currents.model.is_some() {
        catalog.current_model = currents.model.clone();
    } else if catalog.current_model.is_none() {
        catalog.current_model = catalog.models.first().map(|model| model.id.clone());
    }
    if currents.effort.is_some() {
        catalog.current_effort = currents.effort.clone();
    }
    if currents.mode.is_some() {
        catalog.current_mode = currents.mode.clone();
    } else if currents.mode_from_modes.is_some() {
        catalog.current_mode = currents.mode_from_modes.clone();
    }
    currents
}

fn apply_currents(meta: &mut SessionMeta, catalog: &CatalogState, currents: &Currents, now: i64) {
    let derived = currents.composite_model.as_deref().and_then(split_effort);
    if let Some(model) = currents
        .model
        .clone()
        .or_else(|| derived.map(|(base, _)| base.to_string()))
    {
        meta.model = Some(model);
    } else if meta.model.is_none() {
        meta.model = catalog.current_model.clone();
    }
    if let Some(effort) = currents
        .effort
        .clone()
        .or_else(|| derived.map(|(_, effort)| effort.to_string()))
    {
        meta.effort = Some(effort);
    }
    if let Some(mode) = currents
        .mode
        .clone()
        .or_else(|| currents.mode_from_modes.clone())
    {
        meta.mode = Some(mode);
    } else if meta.mode.is_none() {
        meta.mode = catalog.current_mode.clone();
    }
    meta.updated_at = now;
}

fn model_infos(catalog: &CatalogState) -> Vec<ModelInfo> {
    let mut out = Vec::new();
    for def in &catalog.models {
        if out.iter().any(|model: &ModelInfo| model.id == def.id) {
            continue;
        }
        let mut efforts = catalog
            .model_efforts
            .get(&def.id)
            .cloned()
            .unwrap_or_default();
        if efforts.is_empty() && catalog.available.is_empty() && !catalog.thought_levels.is_empty()
        {
            efforts = catalog.thought_levels.clone();
        }
        let mut ordered: Vec<String> = EFFORTS
            .iter()
            .filter(|effort| efforts.iter().any(|item| item == **effort))
            .map(|effort| (*effort).to_string())
            .collect();
        for effort in efforts {
            if !ordered.contains(&effort) {
                ordered.push(effort);
            }
        }
        out.push(ModelInfo {
            id: def.id.clone(),
            label: def.name.clone(),
            provider: Some(provider_for(&def.id).to_string()),
            reasoning: ordered,
        });
    }
    out
}

fn default_catalog() -> CatalogState {
    let mut catalog = CatalogState::default();
    for (id, name) in DEFAULT_MODELS {
        catalog.models.push(ModelDef {
            id: id.to_string(),
            name: name.to_string(),
        });
        catalog.model_efforts.insert(
            id.to_string(),
            EFFORTS.iter().map(|effort| (*effort).to_string()).collect(),
        );
    }
    catalog.thought_levels = EFFORTS.iter().map(|effort| (*effort).to_string()).collect();
    catalog.current_model = Some(DEFAULT_MODELS[0].0.to_string());
    catalog.current_effort = Some("high".to_string());
    catalog
}

fn catalog_from_cli_output(text: &str) -> Option<CatalogState> {
    let mut catalog = CatalogState::default();
    let mut found = false;
    let normalized = text.replace('\r', "\n");
    for line in normalized.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let cleaned = trimmed.trim_start_matches(['*', '-', '•']).trim();
        let mut tokens = cleaned.split_whitespace();
        let Some(first) = tokens.next() else {
            continue;
        };
        let rest: Vec<&str> = tokens.collect();
        let first =
            first.trim_matches(|ch: char| !ch.is_ascii_alphanumeric() && ch != '-' && ch != '_');
        let lower = first.to_ascii_lowercase();
        if !(lower.starts_with("gemini")
            || lower.starts_with("claude")
            || lower.starts_with("gpt-")
            || lower.starts_with("antigravity"))
        {
            continue;
        }
        found = true;
        let (base, suffix) = match split_effort(first) {
            Some((base, effort)) => (base.to_string(), Some(effort.to_string())),
            None => (first.to_string(), None),
        };
        let display = strip_effort_label(&rest.join(" "));
        let label = if display.is_empty() {
            base.clone()
        } else {
            display
        };
        if !catalog.models.iter().any(|model| model.id == base) {
            catalog.models.push(ModelDef {
                id: base.clone(),
                name: label,
            });
        }
        let mut efforts = Vec::new();
        if let Some(effort) = suffix {
            efforts.push(effort);
        }
        for token in rest {
            let token = token
                .trim_matches(|ch: char| !ch.is_ascii_alphanumeric() && ch != '-' && ch != '_')
                .to_ascii_lowercase();
            if EFFORTS.contains(&token.as_str()) && !efforts.contains(&token) {
                efforts.push(token);
            }
        }
        if !efforts.is_empty() {
            let entry = catalog.model_efforts.entry(base).or_default();
            for effort in efforts {
                if !entry.contains(&effort) {
                    entry.push(effort);
                }
            }
        }
    }
    if found && !catalog.models.is_empty() {
        catalog.available = catalog
            .models
            .iter()
            .map(|model| model.id.clone())
            .collect();
        catalog.thought_levels = EFFORTS.iter().map(|effort| (*effort).to_string()).collect();
        catalog.current_model = catalog.models.first().map(|model| model.id.clone());
        Some(catalog)
    } else {
        None
    }
}

fn parse_time_value(value: &Value) -> i64 {
    if let Some(number) = value.as_i64() {
        if number > 10_000_000_000 {
            number
        } else {
            number.saturating_mul(1000)
        }
    } else if let Some(text) = value.as_str() {
        chrono::DateTime::parse_from_rfc3339(text.trim())
            .map(|time| time.timestamp_millis())
            .unwrap_or(0)
    } else {
        0
    }
}

fn read_id_set(path: &Path) -> HashSet<String> {
    store::read_json(path)
        .and_then(|value| value.as_array().cloned())
        .map(|items| {
            items
                .into_iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn read_map(path: &Path) -> HashMap<String, String> {
    store::read_json(path)
        .and_then(|value| value.as_object().cloned())
        .map(|map| {
            map.into_iter()
                .filter_map(|(key, value)| value.as_str().map(|text| (key, text.to_string())))
                .collect()
        })
        .unwrap_or_default()
}

fn stage_attachment(cwd: &str, attachment: &PromptAttachment) -> Option<String> {
    if let Some(path) = attachment.path.as_deref() {
        if !path.is_empty() {
            return Some(path.to_string());
        }
    }
    if cwd.is_empty() || attachment.bytes.is_empty() {
        return None;
    }
    let dir = Path::new(cwd).join(".agi-mizar-uploads");
    fs::create_dir_all(&dir).ok()?;
    let safe: String = attachment
        .name
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    let stem = if safe.is_empty() || safe == "." || safe == ".." {
        "file".to_string()
    } else {
        safe
    };
    let path = dir.join(format!("{}-{stem}", now_ms()));
    fs::write(&path, &attachment.bytes).ok()?;
    Some(path.to_string_lossy().into_owned())
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

fn is_write_tool(tool_name: &str) -> bool {
    let lower = tool_name.to_ascii_lowercase();
    const NAMES: [&str; 10] = [
        "write_file",
        "edit_file",
        "write_to_file",
        "replace_file_content",
        "multi_replace_file_content",
        "create_file",
        "apply_patch",
        "edit",
        "write",
        "patch",
    ];
    if NAMES
        .iter()
        .any(|name| lower == *name || lower.contains(name))
    {
        return true;
    }
    lower.contains("write")
        || lower.contains("edit")
        || lower.contains("replace")
        || lower.contains("create")
}

fn activity_lines(
    session_id: &str,
    records: &[Record],
    thoughts: &[Thought],
) -> Vec<ActivityEntry> {
    let mut lines = Vec::new();
    for Thought {
        seq,
        time,
        turn,
        text,
    } in thoughts
    {
        lines.push(ActivityEntry {
            id: format!("antigravity:{}:thought:{}", session_id, seq),
            seq: *seq,
            at: *time,
            kind: ActivityKind::Thinking,
            title: "Thinking".to_string(),
            text: text.chars().take(160).collect(),
            turn: Some(*turn),
        });
    }
    for record in records {
        if record.kind != RecordKind::ToolCall {
            continue;
        }
        let name = record
            .tool
            .as_ref()
            .map(|tool| tool.name.clone())
            .unwrap_or_else(|| "tool".to_string());
        lines.push(ActivityEntry {
            id: format!("antigravity:{}:tool:{}", session_id, record.seq),
            seq: record.seq,
            at: record.time,
            kind: ActivityKind::Tool,
            title: name,
            text: record.text.clone().unwrap_or_default(),
            turn: record.turn,
        });
    }
    lines
}

fn deliverables_from_records(records: &[Record]) -> Vec<DeliveredFile> {
    let mut files: Vec<DeliveredFile> = Vec::new();
    for record in records {
        if record.kind != RecordKind::ToolCall {
            continue;
        }
        let Some(tool) = &record.tool else { continue };
        if !is_write_tool(&tool.name) {
            continue;
        }
        let Some(arguments) = &tool.arguments else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<Value>(arguments) else {
            continue;
        };
        let Some(path) = deliverable_path(&value) else {
            continue;
        };
        if files.iter().any(|file| file.path == path) {
            continue;
        }
        let name = Path::new(path)
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.to_string());
        files.push(DeliveredFile {
            path: path.to_string(),
            name,
            description: Some(tool.name.clone()),
        });
    }
    files
}

fn deliverable_path(value: &Value) -> Option<&str> {
    [
        "path",
        "file_path",
        "filePath",
        "target_file",
        "absolute_path",
        "file",
        "Path",
        "TargetFile",
        "AbsolutePath",
        "FilePath",
    ]
    .iter()
    .find_map(|key| value.get(*key).and_then(Value::as_str))
}

#[async_trait]
impl Engine for AntigravityEngine {
    fn id(&self) -> EngineId {
        EngineId::Antigravity
    }

    fn subscribe(&self) -> broadcast::Receiver<EngineEvent> {
        self.events.subscribe()
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            attachments: true,
            file_preview: true,
            fork: true,
            archive: true,
            activity: true,
            balance: false,
            models: true,
            permissions: true,
        }
    }

    fn status(&self) -> (bool, Option<String>) {
        let cache = self.cache();
        (cache.connected, cache.detail.clone())
    }

    async fn sessions(&self) -> Result<Vec<Session>, EngineError> {
        let _ = self.client().await;
        self.sync_session_list().await;
        self.sync_app_sessions().await;
        let cache = self.cache();
        let mut sessions: Vec<Session> = cache
            .sessions
            .keys()
            .filter(|id| !cache.archived.contains(*id))
            .filter(|id| {
                !cache
                    .sessions
                    .get(*id)
                    .map(|entry| entry.meta.archived)
                    .unwrap_or(false)
            })
            .filter_map(|id| session_of(&cache, id))
            .collect();
        sessions.sort_by_key(|session| session.updated_at);
        Ok(sessions)
    }

    async fn archived_sessions(&self) -> Result<Vec<Session>, EngineError> {
        let _ = self.client().await;
        self.sync_session_list().await;
        self.sync_app_sessions().await;
        let cache = self.cache();
        let mut sessions: Vec<Session> = cache
            .sessions
            .keys()
            .filter(|id| {
                cache.archived.contains(*id)
                    || cache
                        .sessions
                        .get(*id)
                        .map(|entry| entry.meta.archived)
                        .unwrap_or(false)
            })
            .filter_map(|id| session_of(&cache, id))
            .collect();
        sessions.sort_by_key(|session| session.updated_at);
        Ok(sessions)
    }

    async fn records(
        &self,
        session: &SessionKey,
        limit: usize,
        before: Option<i64>,
    ) -> Result<Vec<Record>, EngineError> {
        self.stored(session).await?;
        if let Some(snapshot) = self.app_snapshot_if_unloaded(session).await? {
            self.absorb_app_snapshot_meta(session.raw(), &snapshot, now_ms());
            let mut records = snapshot.records;
            if let Some(before) = before {
                records.retain(|record| record.seq < before);
            }
            let limit = limit.max(1);
            if records.len() > limit {
                records = records.split_off(records.len() - limit);
            }
            return Ok(records);
        }
        self.ensure_loaded(session).await?;
        let mut records = {
            let cache = self.cache();
            cache
                .sessions
                .get(session.raw())
                .map(|entry| entry.projector.snapshot().records)
                .unwrap_or_default()
        };
        if let Some(before) = before {
            records.retain(|record| record.seq < before);
        }
        let limit = limit.max(1);
        if records.len() > limit {
            records = records.split_off(records.len() - limit);
        }
        Ok(records)
    }

    async fn prompt(&self, session: &SessionKey, text: &str) -> Result<(), EngineError> {
        self.send_prompt(session, text, &[], None).await
    }

    async fn steer(&self, session: &SessionKey, text: &str) -> Result<(), EngineError> {
        self.send_prompt(session, text, &[], None).await
    }

    async fn cancel(&self, session: &SessionKey) -> Result<(), EngineError> {
        let client = self.client().await?;
        client
            .notify("session/cancel", json!({ "sessionId": session.raw() }))
            .await
            .map_err(EngineError::upstream)?;
        self.resolve_pending_for_session(session.raw(), Some(Arc::clone(&client)))
            .await;
        let now = now_ms();
        {
            let mut cache = self.cache();
            let next = cache.turn_gen.entry(session.raw().to_string()).or_insert(0);
            *next = next.saturating_add(1);
            let was_running = cache.running.remove(session.raw());
            if was_running {
                if let Some(entry) = cache.sessions.get_mut(session.raw()) {
                    if entry.projector.in_turn() {
                        entry.projector.finish_turn(now, "cancelled");
                    }
                    entry.projector.clear_pending_usage();
                    entry.meta.updated_at = now;
                }
                for receipt in cache.operations.values_mut() {
                    if receipt.message_id == session.raw() && !receipt.turn_ended {
                        receipt.turn_ended = true;
                    }
                }
            }
        }
        self.publish_live(session.raw());
        Ok(())
    }

    async fn compact(&self, session: &SessionKey) -> Result<(), EngineError> {
        let _ = self.stored(session).await?;
        if self.cache().running.contains(session.raw()) {
            return Err(EngineError::upstream(
                "the session is running; cancel before compacting",
            ));
        }
        let binary = self.binary()?;
        let output = tokio::process::Command::new(&binary)
            .args(["conversations", "compact", "--yes", session.raw()])
            .output()
            .await
            .map_err(|error| EngineError::upstream(error.to_string()))?;
        if output.status.success() {
            Ok(())
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
            let detail = if !stderr.is_empty() { stderr } else { stdout };
            Err(EngineError::upstream(format!("compact failed: {detail}")))
        }
    }

    async fn answer(&self, id: &str, answer: Answer) -> Result<(), EngineError> {
        let pending = self
            .cache()
            .pending
            .get(id)
            .map(|pending| Pending {
                rpc_id: pending.rpc_id.clone(),
                session_id: pending.session_id.clone(),
                options: pending
                    .options
                    .iter()
                    .map(|option| PermOption {
                        id: option.id.clone(),
                        kind: option.kind.clone(),
                    })
                    .collect(),
                kind: pending.kind,
            })
            .ok_or_else(|| EngineError::upstream(format!("unknown interaction {id}")))?;
        let client = self.client().await?;
        let result = match pending.kind {
            InteractionKind::Approval => {
                let allow = answer.outcome.as_deref() == Some("allowed-once");
                let chosen = pending.options.iter().find(|option| {
                    let kind = option.kind.as_str();
                    if allow {
                        kind == "allow_once" || kind == "allow"
                    } else {
                        kind == "reject_once" || kind.contains("reject") || kind.contains("deny")
                    }
                });
                match chosen {
                    Some(option) => json!({
                        "outcome": { "outcome": "selected", "optionId": option.id }
                    }),
                    None => json!({ "outcome": { "outcome": "cancelled" } }),
                }
            }
            InteractionKind::Question => json!({
                "outcome": { "outcome": "selected" },
                "answers": answer.answers.unwrap_or_default(),
            }),
        };
        client
            .respond(&pending.rpc_id, result)
            .await
            .map_err(EngineError::upstream)?;
        self.cache().pending.remove(id);
        self.emit(EngineEvent::InteractionResolved { id: id.to_string() });
        Ok(())
    }

    async fn set_model(&self, session: &SessionKey, model: &str) -> Result<(), EngineError> {
        self.set_model_with_effort(session, model, None).await
    }

    async fn set_model_with_effort(
        &self,
        session: &SessionKey,
        model: &str,
        reasoning_effort: Option<&str>,
    ) -> Result<(), EngineError> {
        let meta = self.stored(session).await?;
        self.ensure_loaded(session).await?;
        let client = self.client().await?;
        let (catalog, old_model) = {
            let cache = self.cache();
            (cache.catalog.clone(), meta.model.clone())
        };
        let explicit_effort = reasoning_effort.map(str::to_string);
        let split =
            split_effort(model).map(|(base, effort)| (base.to_string(), effort.to_string()));
        let is_base = catalog.models.iter().any(|item| item.id == model)
            || (catalog.models.is_empty() && split.is_none());
        let is_composite = catalog.available.iter().any(|item| item == model);
        let mut final_base = model.to_string();
        let mut final_effort = explicit_effort.clone();
        let mut result_value: Option<Value> = None;

        if !is_base && (is_composite || split.is_some()) && explicit_effort.is_none() {
            match client
                .call(
                    "session/set_model",
                    json!({ "sessionId": session.raw(), "modelId": model }),
                )
                .await
            {
                Ok(value) => {
                    if let Some((base, effort)) = &split {
                        final_base = base.clone();
                        final_effort = Some(effort.clone());
                    }
                    result_value = Some(value);
                }
                Err(first_error) => {
                    let Some((base, effort)) = &split else {
                        return Err(EngineError::upstream(first_error));
                    };
                    final_base = base.clone();
                    final_effort = Some(effort.clone());
                    let _ = client
                        .call(
                            "session/set_config_option",
                            json!({
                                "sessionId": session.raw(),
                                "configId": "model",
                                "value": base
                            }),
                        )
                        .await
                        .map_err(EngineError::upstream)?;
                    let value = client
                        .call(
                            "session/set_config_option",
                            json!({
                                "sessionId": session.raw(),
                                "configId": "thought_level",
                                "value": effort
                            }),
                        )
                        .await
                        .map_err(EngineError::upstream)?;
                    result_value = Some(value);
                }
            }
        } else {
            let base = if is_base {
                model.to_string()
            } else if let Some((base, _)) = &split {
                base.clone()
            } else {
                model.to_string()
            };
            final_base = base.clone();
            if explicit_effort.is_some() {
                final_effort = explicit_effort.clone();
            } else if split.is_some() && !is_base {
                final_effort = split.as_ref().map(|(_, effort)| effort.clone());
            }
            let value = match client
                .call(
                    "session/set_config_option",
                    json!({
                        "sessionId": session.raw(),
                        "configId": "model",
                        "value": base
                    }),
                )
                .await
            {
                Ok(value) => value,
                Err(error) => {
                    let composite = match &final_effort {
                        Some(effort) => format!("{base}-{effort}"),
                        None => base.clone(),
                    };
                    match client
                        .call(
                            "session/set_model",
                            json!({ "sessionId": session.raw(), "modelId": composite }),
                        )
                        .await
                    {
                        Ok(value) => value,
                        Err(_) => return Err(EngineError::upstream(error)),
                    }
                }
            };
            if final_effort.is_none() {
                result_value = Some(value);
            }
            if let Some(effort) = &final_effort {
                match client
                    .call(
                        "session/set_config_option",
                        json!({
                            "sessionId": session.raw(),
                            "configId": "thought_level",
                            "value": effort
                        }),
                    )
                    .await
                {
                    Ok(value) => result_value = Some(value),
                    Err(error) => {
                        let composite = format!("{base}-{effort}");
                        match client
                            .call(
                                "session/set_model",
                                json!({ "sessionId": session.raw(), "modelId": composite }),
                            )
                            .await
                        {
                            Ok(value) => result_value = Some(value),
                            Err(_) => return Err(EngineError::upstream(error)),
                        }
                    }
                }
            }
        }
        if let Some(value) = result_value {
            self.absorb_config_result(session.raw(), &value);
        }
        {
            let mut cache = self.cache();
            if let Some(entry) = cache.sessions.get_mut(session.raw()) {
                entry.meta.model = Some(final_base.clone());
                if let Some(effort) = final_effort {
                    entry.meta.effort = Some(effort);
                } else if old_model.as_deref() != Some(final_base.as_str()) {
                    entry.meta.effort = None;
                }
                entry.meta.updated_at = now_ms();
            }
        }
        self.emit_session(session.raw());
        Ok(())
    }

    async fn set_permission(&self, session: &SessionKey, preset: &str) -> Result<(), EngineError> {
        if !presets().iter().any(|item| item.id == preset) {
            return Err(EngineError::upstream(format!(
                "unknown permission {preset}"
            )));
        }
        let _ = self.stored(session).await?;
        self.ensure_loaded(session).await?;
        let client = self.client().await?;
        client
            .call(
                "session/set_mode",
                json!({ "sessionId": session.raw(), "modeId": preset }),
            )
            .await
            .map_err(EngineError::upstream)?;
        {
            let mut cache = self.cache();
            cache
                .permission
                .insert(session.raw().to_string(), preset.to_string());
            if let Some(entry) = cache.sessions.get_mut(session.raw()) {
                entry.meta.mode = Some(preset.to_string());
                entry.meta.updated_at = now_ms();
            }
        }
        let map = self.cache().permission.clone();
        store::write_json(
            &self.overlay_path("antigravity-permissions.json"),
            &serde_json::to_value(map).unwrap_or(Value::Null),
        );
        self.emit_session(session.raw());
        Ok(())
    }

    async fn reconnect(&self) -> Result<(), EngineError> {
        let old = self.client.lock().unwrap_or_else(|p| p.into_inner()).take();
        self.resolve_all_pending(old).await;
        {
            let mut cache = self.cache();
            for entry in cache.sessions.values_mut() {
                entry.loaded = false;
            }
            cache.replaying.clear();
        }
        self.connect().await.map(|_| ())
    }

    fn supports_attachments(&self) -> bool {
        true
    }

    async fn prompt_with(
        &self,
        session: &SessionKey,
        text: &str,
        attachments: &[PromptAttachment],
    ) -> Result<(), EngineError> {
        self.send_prompt(session, text, attachments, None).await
    }

    async fn prompt_with_operation_id(
        &self,
        session: &SessionKey,
        text: &str,
        attachments: &[PromptAttachment],
        _mode: PromptMode,
        operation_id: &str,
    ) -> Result<PromptAcceptance, EngineError> {
        self.send_prompt(session, text, attachments, Some(operation_id.to_string()))
            .await?;
        Ok(PromptAcceptance {
            request_id: operation_id.to_string(),
        })
    }

    async fn read_frozen_settings(
        &self,
        session: &SessionKey,
    ) -> Result<FrozenPromptSettings, EngineError> {
        let meta = self.stored(session).await?;
        let cache = self.cache();
        let permission = cache
            .permission
            .get(session.raw())
            .cloned()
            .or_else(|| meta.mode.clone())
            .unwrap_or_else(|| "default".to_string());
        let model = meta
            .model
            .clone()
            .or_else(|| cache.catalog.current_model.clone())
            .or_else(|| cache.catalog.models.first().map(|item| item.id.clone()))
            .ok_or_else(|| EngineError::upstream("this session has no known model"))?;
        let effort = meta
            .effort
            .clone()
            .or_else(|| cache.catalog.current_effort.clone());
        Ok(FrozenPromptSettings {
            provider: provider_for(&model).to_string(),
            model,
            reasoning_effort: effort,
            permission: permission.clone(),
            approval_policy: json!(permission),
        })
    }

    async fn apply_frozen_settings(
        &self,
        session: &SessionKey,
        settings: &FrozenPromptSettings,
    ) -> Result<FrozenPromptSettings, EngineError> {
        self.set_permission(session, &settings.permission).await?;
        self.set_model_with_effort(
            session,
            &settings.model,
            settings.reasoning_effort.as_deref(),
        )
        .await?;
        self.read_frozen_settings(session).await
    }

    async fn prompt_with_frozen_settings(
        &self,
        session: &SessionKey,
        text: &str,
        attachments: &[PromptAttachment],
        _mode: PromptMode,
        operation_id: &str,
        settings: &FrozenPromptSettings,
    ) -> Result<PromptEngineTurnReceipt, EngineError> {
        self.apply_frozen_settings(session, settings).await?;
        self.send_prompt(session, text, attachments, Some(operation_id.to_string()))
            .await?;
        self.prompt_engine_turn_receipt(session, operation_id)
            .await?
            .ok_or_else(|| EngineError::upstream("prompt was accepted without a receipt"))
    }

    async fn prompt_engine_turn_receipt(
        &self,
        _session: &SessionKey,
        request_id: &str,
    ) -> Result<Option<PromptEngineTurnReceipt>, EngineError> {
        Ok(self.cache().operations.get(request_id).cloned())
    }

    async fn activity(
        &self,
        session: &SessionKey,
        limit: usize,
    ) -> Result<Vec<ActivityEntry>, EngineError> {
        let _ = self.stored(session).await?;
        if let Some(snapshot) = self.app_snapshot_if_unloaded(session).await? {
            self.absorb_app_snapshot_meta(session.raw(), &snapshot, now_ms());
            let thoughts: Vec<Thought> = snapshot
                .thoughts
                .into_iter()
                .map(|thought| Thought {
                    seq: thought.seq,
                    time: thought.time,
                    turn: thought.turn,
                    text: thought.text,
                })
                .collect();
            let mut lines = activity_lines(session.raw(), &snapshot.records, &thoughts);
            if lines.len() > limit {
                lines = lines.split_off(lines.len() - limit);
            }
            return Ok(lines);
        }
        self.ensure_loaded(session).await?;
        let projected = {
            let cache = self.cache();
            cache
                .sessions
                .get(session.raw())
                .map(|entry| entry.projector.snapshot())
                .unwrap_or_default()
        };
        let mut lines = activity_lines(session.raw(), &projected.records, &projected.thoughts);
        if lines.len() > limit {
            lines = lines.split_off(lines.len() - limit);
        }
        Ok(lines)
    }

    async fn stats(&self, session: &SessionKey) -> Result<SessionStats, EngineError> {
        let _ = self.stored(session).await?;
        if let Some(snapshot) = self.app_snapshot_if_unloaded(session).await? {
            self.absorb_app_snapshot_meta(session.raw(), &snapshot, now_ms());
            let steps = snapshot
                .records
                .iter()
                .filter(|record| record.kind == RecordKind::ToolCall)
                .count() as u32;
            return Ok(SessionStats {
                turns: snapshot.turns,
                steps,
                llm_ms: 0,
                tool_ms: 0,
                input_tokens: snapshot
                    .input_tokens
                    .saturating_add(snapshot.cache_read_tokens),
                output_tokens: snapshot.output_tokens,
            });
        }
        self.ensure_loaded(session).await?;
        let (turns, steps, usage) = {
            let cache = self.cache();
            let entry = cache
                .sessions
                .get(session.raw())
                .ok_or_else(|| EngineError::UnknownSession(session.clone()))?;
            let projected = entry.projector.snapshot();
            let turns = entry.projector.turns();
            let steps = projected
                .records
                .iter()
                .filter(|record| record.kind == RecordKind::ToolCall)
                .count() as u32;
            (turns, steps, entry.usage.clone())
        };
        Ok(SessionStats {
            turns,
            steps,
            llm_ms: 0,
            tool_ms: 0,
            input_tokens: usage.input.saturating_add(usage.cache_read),
            output_tokens: usage.output,
        })
    }

    async fn usage(&self, session: &SessionKey) -> Result<SessionUsage, EngineError> {
        let meta = self.stored(session).await?;
        if let Some(snapshot) = self.app_snapshot_if_unloaded(session).await? {
            self.absorb_app_snapshot_meta(session.raw(), &snapshot, now_ms());
            let (permission, title, model, effort) = {
                let cache = self.cache();
                let entry = cache.sessions.get(session.raw());
                let permission = cache
                    .permission
                    .get(session.raw())
                    .cloned()
                    .or_else(|| entry.and_then(|entry| entry.meta.mode.clone()))
                    .unwrap_or_else(|| "default".to_string());
                let title = cache
                    .titles
                    .get(session.raw())
                    .cloned()
                    .or_else(|| entry.and_then(|entry| entry.meta.title.clone()));
                let model = entry
                    .and_then(|entry| entry.meta.model.clone())
                    .or_else(|| snapshot.model.clone())
                    .or_else(|| cache.catalog.current_model.clone());
                let effort = entry
                    .and_then(|entry| entry.meta.effort.clone())
                    .or_else(|| snapshot.effort.clone());
                (permission, title, model, effort)
            };
            let input = snapshot.input_tokens;
            let cache_read = snapshot.cache_read_tokens;
            let output = snapshot.output_tokens;
            let thought = snapshot.thought_tokens;
            let has_tokens = input != 0
                || cache_read != 0
                || output != 0
                || thought != 0
                || snapshot.total_tokens != 0;
            let token_usage = if has_tokens {
                Some(TokenUsage {
                    uncached_input_tokens: input,
                    output_tokens: output,
                    cache_read_tokens: cache_read,
                    cache_write_tokens: 0,
                    billed_input_tokens: input.saturating_add(cache_read),
                })
            } else {
                None
            };
            let billed = input.saturating_add(cache_read);
            let cache_hit = if billed > 0 {
                let ratio = cache_read as f64 / billed as f64;
                Some(CacheHit {
                    ratio: Some(ratio),
                    display_percent: (ratio < 1.0).then(|| format!("{:.1}%", ratio * 100.0)),
                })
            } else {
                None
            };
            let model = model.map(|model| {
                let provider = provider_for(&model).to_string();
                ModelPair {
                    last_used: Some(ModelSelection {
                        provider,
                        model,
                        reasoning_effort: effort.clone(),
                    }),
                    next: None,
                }
            });
            let steps = snapshot
                .records
                .iter()
                .filter(|record| record.kind == RecordKind::ToolCall)
                .count() as u64;
            return Ok(SessionUsage {
                token_usage,
                cache_hit,
                context: None,
                throughput: Some(Throughput {
                    turns: snapshot.turns as u64,
                    steps,
                    llm_ms: 0,
                    tool_ms: 0,
                    ttft_ms: None,
                    decode_tokens_per_second: None,
                }),
                model,
                permission_preset: Some(permission),
                title,
            });
        }
        self.ensure_loaded(session).await?;
        let cache = self.cache();
        let entry = cache
            .sessions
            .get(session.raw())
            .ok_or_else(|| EngineError::UnknownSession(session.clone()))?;
        let permission = cache
            .permission
            .get(session.raw())
            .cloned()
            .or_else(|| meta.mode.clone())
            .unwrap_or_else(|| "default".to_string());
        let title = cache
            .titles
            .get(session.raw())
            .cloned()
            .or_else(|| entry.meta.title.clone())
            .or_else(|| entry.projector.title().map(str::to_string));
        let context = entry
            .projector
            .context()
            .or(entry.meta.context)
            .map(|pressure| UsageContext {
                window: Some(pressure.window),
                pressure_tokens: Some(pressure.used),
                projected_tokens: Some(pressure.used),
                percent: Some((pressure.percent * 100.0).clamp(0.0, 100.0) as u64),
                breakdown: None,
            });
        let usage = &entry.usage;
        let token_usage = if usage.is_zero() {
            None
        } else {
            Some(TokenUsage {
                uncached_input_tokens: usage.input,
                output_tokens: usage.output,
                cache_read_tokens: usage.cache_read,
                cache_write_tokens: 0,
                billed_input_tokens: usage.input.saturating_add(usage.cache_read),
            })
        };
        let billed = usage.input.saturating_add(usage.cache_read);
        let cache_hit = if billed > 0 {
            let ratio = usage.cache_read as f64 / billed as f64;
            Some(CacheHit {
                ratio: Some(ratio),
                display_percent: (ratio < 1.0).then(|| format!("{:.1}%", ratio * 100.0)),
            })
        } else {
            None
        };
        let model = entry
            .meta
            .model
            .clone()
            .or_else(|| cache.catalog.current_model.clone())
            .map(|model| {
                let provider = provider_for(&model).to_string();
                ModelPair {
                    last_used: Some(ModelSelection {
                        provider,
                        model,
                        reasoning_effort: entry.meta.effort.clone(),
                    }),
                    next: None,
                }
            });
        let steps = entry
            .projector
            .records()
            .iter()
            .filter(|record| record.kind == RecordKind::ToolCall)
            .count() as u64;
        Ok(SessionUsage {
            token_usage,
            cache_hit,
            context,
            throughput: Some(Throughput {
                turns: entry.projector.turns() as u64,
                steps,
                llm_ms: 0,
                tool_ms: 0,
                ttft_ms: None,
                decode_tokens_per_second: None,
            }),
            model,
            permission_preset: Some(permission),
            title,
        })
    }

    async fn turn_usage(&self, session: &SessionKey) -> Result<HashMap<u32, u64>, EngineError> {
        let _ = self.stored(session).await?;
        if let Some(snapshot) = self.app_snapshot_if_unloaded(session).await? {
            self.absorb_app_snapshot_meta(session.raw(), &snapshot, now_ms());
            return Ok(snapshot.turn_usage);
        }
        self.ensure_loaded(session).await?;
        let cache = self.cache();
        Ok(cache
            .sessions
            .get(session.raw())
            .map(|entry| entry.turn_usage.clone())
            .unwrap_or_default())
    }

    async fn goal_plan(&self, session: &SessionKey) -> Result<GoalPlan, EngineError> {
        let _ = self.stored(session).await?;
        if self.app_snapshot_if_unloaded(session).await?.is_some() {
            return Ok(GoalPlan::default());
        }
        self.ensure_loaded(session).await?;
        let steps = {
            let cache = self.cache();
            cache
                .sessions
                .get(session.raw())
                .map(|entry| entry.projector.plan().to_vec())
                .unwrap_or_default()
        };
        if steps.is_empty() {
            return Ok(GoalPlan::default());
        }
        Ok(GoalPlan {
            goal: None,
            plan: Some(Plan {
                steps: steps
                    .into_iter()
                    .map(|(content, status)| PlanStep { content, status })
                    .collect(),
            }),
        })
    }

    async fn deliverables(&self, session: &SessionKey) -> Result<Vec<DeliveredFile>, EngineError> {
        let _ = self.stored(session).await?;
        if let Some(snapshot) = self.app_snapshot_if_unloaded(session).await? {
            self.absorb_app_snapshot_meta(session.raw(), &snapshot, now_ms());
            return Ok(deliverables_from_records(&snapshot.records));
        }
        self.ensure_loaded(session).await?;
        let records = {
            let cache = self.cache();
            cache
                .sessions
                .get(session.raw())
                .map(|entry| entry.projector.snapshot().records)
                .unwrap_or_default()
        };
        Ok(deliverables_from_records(&records))
    }

    async fn usage_history(&self) -> Result<Vec<UsageDay>, EngineError> {
        let mut homes = Vec::new();
        if self.app_sync_enabled() {
            if let Some(app_home) = self.app_home() {
                homes.push(app_home);
            }
        }
        homes.push(self.home());
        Ok(store::usage_history_multi(&homes))
    }

    async fn models(&self) -> Result<Vec<ModelInfo>, EngineError> {
        let cached = {
            let cache = self.cache();
            if cache.catalog.models.is_empty() {
                Vec::new()
            } else {
                model_infos(&cache.catalog)
            }
        };
        if !cached.is_empty() {
            return Ok(cached);
        }
        let binary = self.binary()?;
        let probed = match tokio::time::timeout(
            Duration::from_secs(5),
            tokio::process::Command::new(&binary).arg("models").output(),
        )
        .await
        {
            Ok(Ok(output)) => {
                let text = String::from_utf8_lossy(&output.stdout);
                catalog_from_cli_output(&text)
            }
            _ => None,
        };
        let mut cache = self.cache();
        if cache.catalog.models.is_empty() {
            cache.catalog = probed.unwrap_or_else(default_catalog);
        }
        Ok(model_infos(&cache.catalog))
    }

    async fn model_catalog(&self) -> Result<ModelCatalog, EngineError> {
        let models = self.models().await?;
        let (current_model, current_effort) = {
            let cache = self.cache();
            (
                cache.catalog.current_model.clone(),
                cache.catalog.current_effort.clone(),
            )
        };
        let mut providers: Vec<ProviderGroup> = Vec::new();
        for model in &models {
            let provider = model
                .provider
                .clone()
                .unwrap_or_else(|| provider_for(&model.id).to_string());
            let default_effort = if current_model.as_deref() == Some(model.id.as_str()) {
                current_effort.clone()
            } else {
                None
            };
            let option = ModelOption {
                id: model.id.clone(),
                name: model.label.clone(),
                description: None,
                efforts: model
                    .reasoning
                    .iter()
                    .map(|effort| ReasoningEffort {
                        name: effort.clone(),
                        id: effort.clone(),
                        description: None,
                    })
                    .collect(),
                default_effort,
            };
            match providers.iter_mut().find(|group| group.id == provider) {
                Some(group) => group.models.push(option),
                None => providers.push(ProviderGroup {
                    id: provider.clone(),
                    name: provider,
                    models: vec![option],
                }),
            }
        }
        let default_model = current_model.or_else(|| models.first().map(|model| model.id.clone()));
        let default = default_model.map(|model| ModelSelection {
            provider: provider_for(&model).to_string(),
            model,
            reasoning_effort: current_effort,
        });
        Ok(ModelCatalog {
            default,
            providers,
            failures: Vec::new(),
        })
    }

    async fn permissions(&self) -> Result<Vec<PermissionPreset>, EngineError> {
        Ok(presets())
    }

    async fn permission_catalog(&self) -> Result<PermissionCatalog, EngineError> {
        let presets = self.permissions().await?;
        let options: Vec<PermissionOption> = presets
            .into_iter()
            .map(|preset| PermissionOption {
                value: preset.id,
                name: preset.label,
                description: preset.description,
            })
            .collect();
        let default_preset = options
            .first()
            .map(|option| option.value.clone())
            .unwrap_or_default();
        Ok(PermissionCatalog {
            defaults: options.clone(),
            options,
            default_preset,
        })
    }

    async fn create(&self, cwd: Option<&str>) -> Result<SessionKey, EngineError> {
        let cwd = cwd.unwrap_or(".");
        let client = self.client().await?;
        let result = client
            .call("session/new", json!({ "cwd": cwd, "mcpServers": [] }))
            .await
            .map_err(EngineError::upstream)?;
        self.finish_create(&result, cwd).await
    }

    async fn create_with_session_id(
        &self,
        cwd: Option<&str>,
        session_id: &str,
    ) -> Result<SessionKey, EngineError> {
        if self.cache().sessions.contains_key(session_id) {
            return Ok(SessionKey::new(EngineId::Antigravity, session_id));
        }
        let cwd = cwd.unwrap_or(".");
        let client = self.client().await?;
        let result = client
            .call(
                "session/new",
                json!({
                    "cwd": cwd,
                    "mcpServers": [],
                    "sessionId": session_id
                }),
            )
            .await
            .map_err(EngineError::upstream)?;
        let id = result
            .get("sessionId")
            .and_then(Value::as_str)
            .unwrap_or("");
        if id != session_id {
            return Err(EngineError::upstream(format!(
                "session/new minted {id}, not the requested id"
            )));
        }
        self.finish_create(&result, cwd).await
    }

    async fn rename(&self, session: &SessionKey, title: &str) -> Result<(), EngineError> {
        let _ = self.stored(session).await?;
        {
            let mut cache = self.cache();
            cache
                .titles
                .insert(session.raw().to_string(), title.to_string());
        }
        let map = self.cache().titles.clone();
        store::write_json(
            &self.overlay_path("antigravity-titles.json"),
            &serde_json::to_value(map).unwrap_or(Value::Null),
        );
        if self.app_sync_enabled() {
            if let Some(app_home) = self.app_home() {
                let path = app_home
                    .join("annotations")
                    .join(format!("{}.pbtxt", session.raw()));
                let title = title.to_string();
                tokio::task::spawn_blocking(move || {
                    app_store::write_annotation_pbtxt(&path, Some(&title), None)
                })
                .await
                .map_err(|error| EngineError::upstream(error.to_string()))?
                .map_err(EngineError::upstream)?;
            }
        }
        self.emit_session(session.raw());
        Ok(())
    }

    async fn archive(&self, session: &SessionKey, stop_activity: bool) -> Result<(), EngineError> {
        let _ = self.stored(session).await?;
        if stop_activity && self.cache().running.contains(session.raw()) {
            let _ = self.cancel(session).await;
        }
        {
            let mut cache = self.cache();
            cache.archived.insert(session.raw().to_string());
            if let Some(entry) = cache.sessions.get_mut(session.raw()) {
                entry.meta.archived = true;
            }
        }
        let ids: Vec<_> = self.cache().archived.iter().cloned().collect();
        store::write_json(
            &self.overlay_path("antigravity-archived.json"),
            &serde_json::to_value(ids).unwrap_or(Value::Null),
        );
        if self.app_sync_enabled() {
            if let Some(app_home) = self.app_home() {
                let path = app_home
                    .join("annotations")
                    .join(format!("{}.pbtxt", session.raw()));
                tokio::task::spawn_blocking(move || {
                    app_store::write_annotation_pbtxt(&path, None, Some(true))
                })
                .await
                .map_err(|error| EngineError::upstream(error.to_string()))?
                .map_err(EngineError::upstream)?;
            }
        }
        self.emit(EngineEvent::SessionRemoved(session.clone()));
        Ok(())
    }

    async fn workspaces(&self) -> Result<Vec<Workspace>, EngineError> {
        let sessions = self.sessions().await?;
        let mut groups: HashMap<String, (Option<String>, Vec<String>)> = HashMap::new();
        if self.app_sync_enabled() || self.config.config_home.is_some() {
            let registry = app_store::load_project_registry(&self.config_home_path());
            for project in registry.projects() {
                groups
                    .entry(project.path)
                    .or_insert_with(|| (Some(project.name), Vec::new()));
            }
        }
        for session in sessions {
            let Some(cwd) = session.cwd.clone() else {
                continue;
            };
            if cwd.is_empty() {
                continue;
            }
            groups
                .entry(cwd)
                .or_insert_with(|| (None, Vec::new()))
                .1
                .push(session.key.to_string());
        }
        let mut workspaces: Vec<_> = groups
            .into_iter()
            .map(|(path, (project_name, session_ids))| {
                let name = project_name.or_else(|| {
                    Path::new(&path)
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                });
                Workspace {
                    id: format!("antigravity:{path}"),
                    path,
                    name,
                    session_ids: Some(session_ids),
                }
            })
            .collect();
        workspaces.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(workspaces)
    }

    async fn fork(&self, session: &SessionKey, _at_seq: i64) -> Result<SessionKey, EngineError> {
        let meta = self.stored(session).await?;
        self.ensure_loaded(session).await?;
        let client = self.client().await?;
        let result = client
            .call(
                "session/fork",
                json!({
                    "sessionId": session.raw(),
                    "cwd": meta.cwd,
                }),
            )
            .await
            .map_err(EngineError::upstream)?;
        let new_id = result
            .get("sessionId")
            .or_else(|| result.get("forkedSessionId"))
            .or_else(|| result.get("newSessionId"))
            .or_else(|| result.get("id"))
            .or_else(|| result.pointer("/session/sessionId"))
            .and_then(Value::as_str)
            .or_else(|| result.as_str())
            .map(str::to_string)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| EngineError::upstream("session/fork returned no sessionId"))?;
        if new_id == session.raw() {
            return Err(EngineError::upstream(
                "session/fork returned the source session",
            ));
        }
        let now = now_ms();
        {
            let mut cache = self.cache();
            let mut child = SessionEntry::new(&new_id, &meta.cwd, now);
            child.meta.model = meta.model.clone();
            child.meta.effort = meta.effort.clone();
            child.meta.mode = meta.mode.clone();
            child.meta.title = meta.title.clone();
            child.meta.context = meta.context;
            child.meta.parent = Some(session.raw().to_string());
            child.meta.origin = None;
            cache.sessions.insert(new_id.clone(), child);
            if let Some(mode) = meta.mode {
                cache.permission.entry(new_id.clone()).or_insert(mode);
            }
        }
        self.absorb_config_result(&new_id, &result);
        self.emit_session(&new_id);
        self.write_back_session(&new_id).await;
        Ok(SessionKey::new(EngineId::Antigravity, new_id))
    }

    async fn session_cwd(&self, session: &SessionKey) -> Result<String, EngineError> {
        let meta = self.stored(session).await?;
        if meta.cwd.is_empty() {
            return Err(EngineError::UnknownSession(session.clone()));
        }
        Ok(meta.cwd)
    }

    async fn balance(&self) -> Result<Balance, EngineError> {
        Err(self.unsupported("balance"))
    }
}

impl AntigravityEngine {
    async fn finish_create(&self, result: &Value, cwd: &str) -> Result<SessionKey, EngineError> {
        let id = result
            .get("sessionId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| EngineError::upstream("session/new returned no sessionId"))?;
        let now = now_ms();
        {
            let mut cache = self.cache();
            let Cache {
                catalog, sessions, ..
            } = &mut *cache;
            let currents = absorb_config(catalog, result);
            let entry = sessions
                .entry(id.to_string())
                .or_insert_with(|| SessionEntry::new(id, cwd, now));
            entry.meta.cwd = cwd.to_string();
            entry.meta.created_at = now;
            entry.meta.updated_at = now;
            entry.loaded = true;
            entry.hydrated = true;
            apply_currents(&mut entry.meta, catalog, &currents, now);
            if entry.meta.mode.is_none() {
                entry.meta.mode = Some("default".to_string());
            }
            if let Some(title) = result
                .get("title")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|title| !title.is_empty())
            {
                entry.meta.title = Some(title.to_string());
            }
        }
        self.emit_session(id);
        self.write_back_session(id).await;
        Ok(SessionKey::new(EngineId::Antigravity, id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agi_protocol::domain::{AttachmentKind, PromptAttachment};
    use serde_json::json;
    use tokio::sync::broadcast::error::TryRecvError;

    static DATA_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    const MOCK_SCRIPT: &str = r#"#!/usr/bin/env python3
import sys, os, json, threading, itertools

LOG = __LOG__
args = sys.argv[1:]
lock = threading.RLock()

def log(obj):
    with lock:
        with open(LOG, "a") as fh:
            fh.write(json.dumps(obj) + "\n")

log({"argv": args})

def send(obj):
    with lock:
        sys.stdout.write(json.dumps(obj) + "\n")
        sys.stdout.flush()
        log({"sent": obj})

if args[:1] == ["models"]:
    print("gemini-4-neon\nclaude-opus-5-5\n")
    sys.exit(0)
if args[:1] == ["conversations"]:
    log({"compact": args})
    sys.exit(0)

CONFIG = {
    "models": {
        "currentModelId": "gemini-4-neon-high",
        "availableModels": [
            {"modelId": "gemini-4-neon-low", "name": "Gemini 4 Neon Low"},
            {"modelId": "gemini-4-neon-medium", "name": "Gemini 4 Neon Medium"},
            {"modelId": "gemini-4-neon-high", "name": "Gemini 4 Neon High"},
            {"modelId": "gemini-4-neon-xhigh", "name": "Gemini 4 Neon XHigh"},
            {"modelId": "gemini-4-carbon-high", "name": "Gemini 4 Carbon High"},
            {"modelId": "claude-opus-5-5-high", "name": "Claude Opus 5.5 High"},
        ],
    },
    "modes": {
        "currentModeId": "default",
        "availableModes": [
            {"id": "default", "name": "Default", "description": "Ask"},
            {"id": "accept-edits", "name": "Accept edits", "description": "Edit"},
            {"id": "auto", "name": "Auto", "description": "Auto"},
            {"id": "plan", "name": "Plan", "description": "Plan"},
        ],
    },
    "configOptions": [
        {
            "id": "model",
            "type": "select",
            "currentValue": "gemini-4-neon",
            "options": [
                {"value": "gemini-4-neon", "name": "Gemini 4 Neon"},
                {"value": "gemini-4-carbon", "name": "Gemini 4 Carbon"},
                {"value": "gemini-4-hydrogen", "name": "Gemini 4 Hydrogen"},
                {"value": "gemini-pro-orchestrator-neon", "name": "Gemini Pro Orchestrator Neon"},
                {"value": "claude-opus-5-5", "name": "Claude Opus 5.5"},
                {"value": "claude-sonnet-5-5", "name": "Claude Sonnet 5.5"},
            ],
        },
        {
            "id": "thought_level",
            "type": "select",
            "currentValue": "high",
            "options": [
                {"value": "low", "name": "Low"},
                {"value": "medium", "name": "Medium"},
                {"value": "high", "name": "High"},
                {"value": "xhigh", "name": "XHigh"},
            ],
        },
        {
            "id": "mode",
            "type": "select",
            "currentValue": "default",
            "options": [
                {"value": "default", "name": "Default"},
                {"value": "accept-edits", "name": "Accept edits"},
                {"value": "auto", "name": "Auto"},
                {"value": "plan", "name": "Plan"},
            ],
        },
    ],
}

sessions = {}
counter = itertools.count(1)
state_lock = threading.Lock()
perm_events = {}
permission_responses = {}
steer_second_event = threading.Event()
cancel_events = {}

def emit(sid, update):
    send({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": sid, "update": update}})

def reply(mid, result):
    log({"reply": mid, "result": result})
    send({"jsonrpc": "2.0", "id": mid, "result": result})

def handle_prompt(msg_id, params):
    sid = params.get("sessionId", "")
    prompt = params.get("prompt", [])
    log({"prompt_received": sid, "prompt": prompt})
    text = " ".join(b.get("text", "") for b in prompt if b.get("type") == "text")
    if "exit-process" in text:
        log({"exiting": True})
        os._exit(0)
    if "permission" in text:
        rid = "1"
        ev = threading.Event()
        with state_lock:
            perm_events[rid] = ev
        send({
            "jsonrpc": "2.0",
            "id": rid,
            "method": "session/request_permission",
            "params": {
                "sessionId": sid,
                "toolCall": {
                    "toolCallId": "tool-1",
                    "name": "run_command",
                    "title": "Run command",
                    "kind": "execute",
                    "rawInput": {"command": "ls"},
                },
                "options": [
                    {"optionId": "allow-1", "name": "Allow once", "kind": "allow_once"},
                    {"optionId": "reject-1", "name": "Reject", "kind": "reject_once"},
                ],
            },
        })
        ev.wait(5)
        with state_lock:
            resp = permission_responses.get(rid)
        log({"permission_response": resp})
        if resp and resp.get("id") == "1" and resp.get("result", {}).get("outcome", {}).get("optionId") == "allow-1":
            emit(sid, {"sessionUpdate": "tool_call", "toolCallId": "tool-1", "title": "run_command", "kind": "execute", "rawInput": {"command": "ls"}})
            emit(sid, {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "tool-1",
                "status": "completed",
                "content": [{"type": "content", "content": {"type": "text", "text": "ok"}}],
            })
            with state_lock:
                if sid in sessions:
                    sessions[sid]["turned"] = True
                    sessions[sid]["turns"] += 1
            reply(msg_id, {
                "stopReason": "end_turn",
                "usage": {"inputTokens": 10, "cachedReadTokens": 0, "outputTokens": 2, "thoughtTokens": 0, "totalTokens": 12},
            })
        else:
            reply(msg_id, {"stopReason": "cancelled"})
        return
    if text.startswith("steer-first"):
        steer_second_event.wait(5)
        reply(msg_id, {"stopReason": "end_turn"})
        return
    if text.startswith("steer-second"):
        steer_second_event.set()
        emit(sid, {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "steered"}})
        with state_lock:
            ev = cancel_events.setdefault(sid, threading.Event())
        ev.wait(5)
        reply(msg_id, {"stopReason": "cancelled"})
        return
    emit(sid, {"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": "thinking"}})
    emit(sid, {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Hello "}})
    emit(sid, {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "world"}})
    emit(sid, {"sessionUpdate": "plan", "entries": [
        {"content": "Step A", "status": "completed"},
        {"content": "Step B", "status": "pending"},
    ]})
    emit(sid, {"sessionUpdate": "tool_call", "toolCallId": "write-1", "title": "write_file", "kind": "edit", "rawInput": {"path": "notes/out.txt", "content": "hi"}})
    emit(sid, {"sessionUpdate": "tool_call_update", "toolCallId": "write-1", "status": "completed", "rawOutput": "wrote"})
    emit(sid, {"sessionUpdate": "tool_call", "toolCallId": "write-pascal", "title": "write_file", "kind": "edit", "rawInput": {"Path": "/tmp/a.rs", "Content": "fn main() {}"}})
    emit(sid, {"sessionUpdate": "tool_call_update", "toolCallId": "write-pascal", "status": "completed", "rawOutput": "wrote"})
    emit(sid, {
        "sessionUpdate": "usage_update",
        "used": 500,
        "size": 8000,
        "_meta": {"antigravity": {"turnUsage": {
            "inputTokens": 100, "cachedReadTokens": 20, "outputTokens": 30,
            "thoughtTokens": 5, "totalTokens": 155,
        }}},
    })
    with state_lock:
        if sid in sessions:
            sessions[sid]["turned"] = True
            sessions[sid]["turns"] += 1
    reply(msg_id, {
        "stopReason": "end_turn",
        "usage": {"inputTokens": 100, "cachedReadTokens": 20, "outputTokens": 30, "thoughtTokens": 5, "totalTokens": 155},
    })

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    try:
        msg = json.loads(line)
    except Exception:
        continue
    log({"recv": msg})
    method = msg.get("method")
    mid = msg.get("id")
    if method == "initialize":
        reply(mid, {"protocolVersion": 1, "agentCapabilities": {}})
    elif method == "session/new":
        sid = "sess-" + str(next(counter))
        cwd = msg.get("params", {}).get("cwd", "")
        with state_lock:
            sessions[sid] = {"cwd": cwd, "turns": 0, "turned": False, "title": ""}
        res = {"sessionId": sid}
        res.update(CONFIG)
        reply(mid, res)
    elif method == "session/list":
        with state_lock:
            items = [
                {"sessionId": k, "cwd": v["cwd"], "title": v.get("title", ""), "updatedAt": "2026-10-27T09:00:00Z"}
                for k, v in sessions.items() if v.get("turned")
            ]
        reply(mid, {"sessions": items})
    elif method == "session/load":
        sid = msg.get("params", {}).get("sessionId", "")
        emit(sid, {"sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": "replayed question"}})
        emit(sid, {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "replayed answer"}})
        emit(sid, {"sessionUpdate": "tool_call", "toolCallId": "replay-tool", "title": "read_file", "rawInput": {"path": "a.txt"}})
        emit(sid, {"sessionUpdate": "tool_call_update", "toolCallId": "replay-tool", "status": "completed", "rawOutput": "contents"})
        emit(sid, {"sessionUpdate": "plan", "entries": [{"content": "Replay step", "status": "completed"}]})
        emit(sid, {"sessionUpdate": "usage_update", "used": 250, "size": 8000})
        emit(sid, {"sessionUpdate": "session_info_update", "title": "Replayed title"})
        res = {"sessionId": sid}
        res.update(CONFIG)
        reply(mid, res)
    elif method == "session/resume":
        sid = msg.get("params", {}).get("sessionId", "")
        res = {"sessionId": sid}
        res.update(CONFIG)
        reply(mid, res)
    elif method in ("session/set_config_option", "session/set_mode", "session/set_model"):
        reply(mid, {})
    elif method == "session/fork":
        sid = msg.get("params", {}).get("sessionId", "")
        cwd = msg.get("params", {}).get("cwd", "")
        new_sid = "fork-" + sid
        with state_lock:
            sessions[new_sid] = {"cwd": cwd, "turns": 0, "turned": False, "title": ""}
        reply(mid, {"sessionId": new_sid})
    elif method == "session/prompt":
        threading.Thread(target=handle_prompt, args=(mid, msg.get("params", {})), daemon=True).start()
    elif method == "session/cancel":
        sid = msg.get("params", {}).get("sessionId", "")
        with state_lock:
            ev = cancel_events.setdefault(sid, threading.Event())
            ev.set()
    elif method is None and mid is not None:
        with state_lock:
            permission_responses[mid] = msg
            permission_responses[str(mid)] = msg
            ev = perm_events.get(mid)
        if ev:
            ev.set()
    else:
        if mid is not None:
            reply(mid, {})
"#;

    struct Homes {
        previous: Vec<(&'static str, Option<std::ffi::OsString>)>,
    }

    impl Homes {
        fn set(key: &'static str, value: &std::path::Path) -> Self {
            let previous = vec![(key, std::env::var_os(key))];
            std::env::set_var(key, value);
            Self { previous }
        }
    }

    impl Drop for Homes {
        fn drop(&mut self) {
            for (key, value) in self.previous.drain(..) {
                match value {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
    }

    fn drain_events(rx: &mut broadcast::Receiver<EngineEvent>, sink: &mut Vec<EngineEvent>) {
        loop {
            match rx.try_recv() {
                Ok(event) => sink.push(event),
                Err(TryRecvError::Lagged(_)) => continue,
                Err(_) => break,
            }
        }
    }

    async fn wait_until<F>(mut check: F)
    where
        F: FnMut() -> bool,
    {
        for _ in 0..500 {
            if check() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("condition was not met before the timeout");
    }

    async fn wait_for_event<F>(
        rx: &mut broadcast::Receiver<EngineEvent>,
        sink: &mut Vec<EngineEvent>,
        mut predicate: F,
    ) -> EngineEvent
    where
        F: FnMut(&EngineEvent) -> bool,
    {
        for _ in 0..500 {
            drain_events(rx, sink);
            if let Some(index) = sink.iter().position(&mut predicate) {
                return sink.remove(index);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("event was not emitted before the timeout");
    }

    fn log_lines(path: &Path) -> Vec<Value> {
        fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .collect()
    }

    #[cfg(unix)]
    fn make_executable(path: &Path) {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn write_mock_cli(dir: &Path, log_path: &Path) -> PathBuf {
        let log_json = serde_json::to_string(&log_path.to_string_lossy().to_string()).unwrap();
        let script = MOCK_SCRIPT.replace("__LOG__", &log_json);
        #[cfg(unix)]
        {
            let script_path: PathBuf = dir.join("mock-agy");
            fs::write(&script_path, script).unwrap();
            make_executable(&script_path);
            script_path
        }
        #[cfg(windows)]
        {
            // Windows cannot launch an extensionless Python script via its
            // shebang, so write a .py file and a .cmd launcher that invokes it.
            let py_path: PathBuf = dir.join("mock-agy.py");
            fs::write(&py_path, script).unwrap();
            let cmd_path: PathBuf = dir.join("mock-agy.cmd");
            let launcher: &str = "@echo off\r\npython \"%~dp0mock-agy.py\" %*\r\n";
            fs::write(&cmd_path, launcher).unwrap();
            cmd_path
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mock_acp_covers_the_full_antigravity_surface() {
        let _guard = DATA_LOCK.lock().await;
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().join("data");
        let _homes = Homes::set("MIZAR_DATA_DIR", &data);
        let cli_home = temp.path().join("cli-home");
        let logs = cli_home
            .join("brain")
            .join("transcript-a")
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&logs).unwrap();
        fs::write(
            logs.join("transcript.jsonl"),
            r#"{"type":"PLANNER_RESPONSE","created_at":"2026-10-27T09:01:00Z","model":"gemini-4-neon","input_tokens":100,"cache_read_tokens":25,"output_tokens":10}
"#,
        )
        .unwrap();
        let log_path = temp.path().join("mock.log");
        let script_path = write_mock_cli(temp.path(), &log_path);
        let workdir = temp.path().join("work");
        fs::create_dir_all(&workdir).unwrap();
        let engine = AntigravityEngine::new(AntigravityConfig {
            binary: Some(script_path),
            home: Some(cli_home),
            ..Default::default()
        });
        let caps = engine.capabilities();
        assert!(caps.attachments && caps.fork && caps.archive && caps.models && caps.permissions);
        assert!(!caps.balance);
        let mut rx = engine.subscribe();
        let mut events: Vec<EngineEvent> = Vec::new();

        let key = engine
            .create(Some(workdir.to_string_lossy().as_ref()))
            .await
            .unwrap();
        let session_sid = key.raw().to_string();
        assert!(session_sid.starts_with("sess-"));

        // A fresh 0-turn session is not in session/list, but sessions() sees it.
        let sessions = engine.sessions().await.unwrap();
        let created = sessions
            .iter()
            .find(|session| session.key == key)
            .expect("fresh session is listed");
        assert_eq!(
            created.cwd.as_deref(),
            Some(workdir.to_string_lossy().as_ref())
        );
        assert_eq!(created.turns, 0);
        assert!(!created.running);

        let models = engine.models().await.unwrap();
        assert!(models.iter().any(|model| model.id == "gemini-4-neon"));
        assert!(models.iter().any(|model| model.id == "claude-opus-5-5"));
        let neon = models
            .iter()
            .find(|model| model.id == "gemini-4-neon")
            .unwrap();
        assert_eq!(neon.provider.as_deref(), Some("google"));
        assert_eq!(neon.reasoning, vec!["low", "medium", "high", "xhigh"]);
        let opus = models
            .iter()
            .find(|model| model.id == "claude-opus-5-5")
            .unwrap();
        assert_eq!(opus.provider.as_deref(), Some("anthropic"));
        let catalog = engine.model_catalog().await.unwrap();
        assert!(catalog.providers.iter().any(|group| group.id == "google"));
        assert!(catalog
            .providers
            .iter()
            .any(|group| group.id == "anthropic"));
        let default = catalog.default.expect("default route");
        assert_eq!(default.model, "gemini-4-neon");
        assert_eq!(default.reasoning_effort.as_deref(), Some("high"));

        let permissions = engine.permissions().await.unwrap();
        let ids: Vec<&str> = permissions
            .iter()
            .map(|preset| preset.id.as_str())
            .collect();
        assert_eq!(ids, vec!["default", "accept-edits", "auto", "plan"]);

        let frozen = engine.read_frozen_settings(&key).await.unwrap();
        assert_eq!(frozen.provider, "google");
        assert_eq!(frozen.model, "gemini-4-neon");
        assert_eq!(frozen.reasoning_effort.as_deref(), Some("high"));
        assert_eq!(frozen.permission, "default");

        engine
            .set_model_with_effort(&key, "gemini-4-carbon", Some("low"))
            .await
            .unwrap();
        let frozen = engine.read_frozen_settings(&key).await.unwrap();
        assert_eq!(frozen.model, "gemini-4-carbon");
        assert_eq!(frozen.reasoning_effort.as_deref(), Some("low"));

        let settings = FrozenPromptSettings {
            provider: "google".to_string(),
            model: "gemini-4-neon".to_string(),
            reasoning_effort: Some("high".to_string()),
            permission: "accept-edits".to_string(),
            approval_policy: json!("accept-edits"),
        };
        let applied = engine.apply_frozen_settings(&key, &settings).await.unwrap();
        assert_eq!(applied.model, "gemini-4-neon");
        assert_eq!(applied.reasoning_effort.as_deref(), Some("high"));
        assert_eq!(applied.permission, "accept-edits");

        engine.set_model(&key, "gemini-4-neon-high").await.unwrap();
        let calls = log_lines(&log_path);
        assert!(
            calls.iter().any(|line| line.pointer("/recv/method")
                == Some(&json!("session/set_config_option"))
                && line.pointer("/recv/params/configId") == Some(&json!("thought_level"))
                && line.pointer("/recv/params/value") == Some(&json!("low"))),
            "set_model_with_effort should use config options"
        );
        assert!(
            calls.iter().any(|line| line.pointer("/recv/method")
                == Some(&json!("session/set_mode"))
                && line.pointer("/recv/params/modeId") == Some(&json!("accept-edits"))),
            "set_permission should call session/set_mode"
        );
        assert!(
            calls.iter().any(|line| line.pointer("/recv/method")
                == Some(&json!("session/set_model"))
                && line.pointer("/recv/params/modelId") == Some(&json!("gemini-4-neon-high"))),
            "a composite model id should use session/set_model"
        );

        // Normal prompt with a text and an image attachment.
        let attachment = PromptAttachment {
            kind: AttachmentKind::Image,
            name: "screen.png".to_string(),
            media_type: "image/png".to_string(),
            bytes: vec![0x89, b'P', b'N', b'G'],
            path: None,
        };
        engine
            .prompt_with(&key, "hello", std::slice::from_ref(&attachment))
            .await
            .unwrap();
        wait_until(|| {
            let cache = engine.cache();
            cache
                .sessions
                .get(&session_sid)
                .map(|entry| entry.projector.turns() >= 1 && !cache.running.contains(&session_sid))
                .unwrap_or(false)
        })
        .await;
        drain_events(&mut rx, &mut events);
        let records: Vec<Record> = events
            .iter()
            .filter_map(|event| match event {
                EngineEvent::RecordAppended { session, record } if session == &key => {
                    Some(record.clone())
                }
                _ => None,
            })
            .collect();
        assert!(records
            .iter()
            .any(|record| record.kind == RecordKind::TurnStart));
        assert!(records.iter().any(|record| {
            record.kind == RecordKind::UserMessage && record.text.as_deref() == Some("hello")
        }));
        assert!(records.iter().any(|record| {
            record.kind == RecordKind::AssistantMessage
                && record.text.as_deref() == Some("Hello world")
        }));
        assert!(records
            .iter()
            .any(|record| record.kind == RecordKind::ToolCall));
        assert!(records
            .iter()
            .any(|record| record.kind == RecordKind::ToolResult));
        assert!(records
            .iter()
            .any(|record| record.kind == RecordKind::TurnEnd));
        let calls = log_lines(&log_path);
        assert!(calls.iter().any(|line| {
            line.get("prompt_received").is_some()
                && line
                    .pointer("/prompt")
                    .and_then(Value::as_array)
                    .map(|blocks| {
                        blocks.iter().any(|block| {
                            block.get("type") == Some(&json!("image"))
                                && block.get("mimeType") == Some(&json!("image/png"))
                                && block.get("data").and_then(Value::as_str).is_some()
                        })
                    })
                    .unwrap_or(false)
        }));

        let plan = engine.goal_plan(&key).await.unwrap();
        let plan = plan.plan.expect("plan");
        let steps: Vec<(String, String)> = plan
            .steps
            .into_iter()
            .map(|step| (step.content, step.status))
            .collect();
        assert_eq!(
            steps,
            vec![
                ("Step A".to_string(), "completed".to_string()),
                ("Step B".to_string(), "pending".to_string()),
            ]
        );
        let usage = engine.usage(&key).await.unwrap();
        let context = usage.context.expect("context pressure");
        assert_eq!(context.window, Some(8000));
        assert_eq!(context.pressure_tokens, Some(500));
        assert_eq!(usage.permission_preset.as_deref(), Some("accept-edits"));
        let stats = engine.stats(&key).await.unwrap();
        assert_eq!(stats.input_tokens, 120);
        assert_eq!(stats.output_tokens, 30);
        let turn_usage = engine.turn_usage(&key).await.unwrap();
        assert_eq!(turn_usage.get(&1), Some(&155));
        let deliverables = engine.deliverables(&key).await.unwrap();
        assert!(deliverables.iter().any(|file| file.path == "notes/out.txt"));
        assert!(deliverables.iter().any(|file| file.path == "/tmp/a.rs"));
        let sessions = engine.sessions().await.unwrap();
        let session = sessions.iter().find(|session| session.key == key).unwrap();
        assert_eq!(session.turns, 1);
        assert!(!session.running);
        assert_eq!(session.context.unwrap().used, 500);

        // Permission request with a string JSON-RPC id "1".
        let receipt = engine
            .prompt_with_operation_id(
                &key,
                "permission please",
                &[],
                PromptMode::Steer,
                "op-permission",
            )
            .await
            .unwrap();
        assert_eq!(receipt.request_id, "op-permission");
        let interaction = wait_for_event(&mut rx, &mut events, |event| {
            matches!(event, EngineEvent::InteractionRequested(interaction) if interaction.kind == InteractionKind::Approval)
        })
        .await;
        let interaction = match interaction {
            EngineEvent::InteractionRequested(interaction) => interaction,
            _ => unreachable!(),
        };
        assert_eq!(interaction.title, "Run command");
        assert_eq!(interaction.session.as_ref(), Some(&key));
        engine
            .answer(
                &interaction.id,
                Answer {
                    outcome: Some("allowed-once".to_string()),
                    answers: None,
                },
            )
            .await
            .unwrap();
        wait_until(|| {
            !engine.cache().running.contains(&session_sid)
                && engine
                    .cache()
                    .operations
                    .get("op-permission")
                    .map(|receipt| receipt.turn_ended)
                    .unwrap_or(false)
        })
        .await;
        drain_events(&mut rx, &mut events);
        assert!(events.iter().any(|event| {
            matches!(event, EngineEvent::InteractionResolved { id } if id == &interaction.id)
        }));
        let calls = log_lines(&log_path);
        assert!(
            calls.iter().any(|line| {
                line.pointer("/recv/id") == Some(&json!("1"))
                    && line.pointer("/recv/result/outcome/optionId") == Some(&json!("allow-1"))
            }),
            "permission answer must echo the string id \"1\""
        );
        let records = engine.records(&key, 100, None).await.unwrap();
        assert!(records.iter().any(|record| {
            record.kind == RecordKind::ToolResult
                && record.tool.as_ref().and_then(|tool| tool.output.as_deref()) == Some("ok")
        }));

        // Concurrent steer: the first prompt's end_turn must not end the turn.
        engine.prompt(&key, "steer-first").await.unwrap();
        wait_until(|| {
            log_lines(&log_path).iter().any(|line| {
                line.pointer("/prompt_received") == Some(&json!(session_sid))
                    && line
                        .pointer("/prompt")
                        .and_then(Value::as_array)
                        .map(|blocks| {
                            blocks.iter().any(|block| {
                                block.get("text").and_then(Value::as_str) == Some("steer-first")
                            })
                        })
                        .unwrap_or(false)
            })
        })
        .await;
        engine.steer(&key, "steer-second").await.unwrap();
        wait_until(|| {
            log_lines(&log_path).iter().any(|line| {
                line.get("reply").is_some()
                    && line.pointer("/result/stopReason") == Some(&json!("end_turn"))
                    && line.get("prompt_received").is_none()
            })
        })
        .await;
        // Give the supervisor a moment to process the superseded completion.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let sessions = engine.sessions().await.unwrap();
        let session = sessions.iter().find(|session| session.key == key).unwrap();
        assert!(session.running, "the newer generation still owns the turn");
        assert!(
            engine.compact(&key).await.is_err(),
            "compact refuses while running"
        );
        engine.cancel(&key).await.unwrap();
        wait_until(|| !engine.cache().running.contains(&session_sid)).await;
        wait_until(|| {
            log_lines(&log_path)
                .iter()
                .any(|line| line.pointer("/recv/method") == Some(&json!("session/cancel")))
        })
        .await;
        let calls = log_lines(&log_path);
        let cancel_message = calls
            .iter()
            .find(|line| line.pointer("/recv/method") == Some(&json!("session/cancel")))
            .expect("cancel notification");
        assert!(
            cancel_message.pointer("/recv/id").is_none(),
            "session/cancel must be a notification without id"
        );

        // Fork and replay from session/load with no transcript on disk.
        let fork = engine.fork(&key, 0).await.unwrap();
        assert_eq!(fork.engine, EngineId::Antigravity);
        assert_ne!(fork, key);
        let fork_session = engine
            .sessions()
            .await
            .unwrap()
            .into_iter()
            .find(|session| session.key == fork)
            .expect("forked session is listed");
        assert_eq!(fork_session.origin, None);
        assert_eq!(fork_session.parent.as_deref(), Some(session_sid.as_str()));
        events.clear();
        let replayed = engine.records(&fork, 100, None).await.unwrap();
        assert!(!events.iter().any(|event| matches!(
            event,
            EngineEvent::RecordAppended { session, .. } if session == &fork
        )));
        let kinds: Vec<RecordKind> = replayed.iter().map(|record| record.kind).collect();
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
        assert_eq!(
            replayed
                .iter()
                .find(|record| record.kind == RecordKind::UserMessage)
                .and_then(|record| record.text.as_deref()),
            Some("replayed question")
        );
        assert_eq!(
            engine.goal_plan(&fork).await.unwrap().plan.unwrap().steps[0].content,
            "Replay step"
        );

        // Rename and archive overlays.
        engine.rename(&key, "Renamed conversation").await.unwrap();
        let sessions = engine.sessions().await.unwrap();
        let session = sessions.iter().find(|session| session.key == key).unwrap();
        assert_eq!(session.title.as_deref(), Some("Renamed conversation"));
        assert!(data.join("antigravity-titles.json").is_file());
        engine.archive(&key, false).await.unwrap();
        assert!(!engine
            .sessions()
            .await
            .unwrap()
            .iter()
            .any(|session| session.key == key));
        assert!(engine
            .archived_sessions()
            .await
            .unwrap()
            .iter()
            .any(|session| session.key == key));
        assert!(data.join("antigravity-archived.json").is_file());
        engine.compact(&key).await.unwrap();
        let calls = log_lines(&log_path);
        assert!(calls.iter().any(|line| {
            line.pointer("/compact/0") == Some(&json!("conversations"))
                && line.pointer("/compact/3") == Some(&json!(session_sid))
        }));

        let days = engine.usage_history().await.unwrap();
        assert!(!days.is_empty());
    }

    #[test]
    fn deliverables_recognize_pascal_case_path_keys() {
        assert!(is_write_tool("write_file"));
        assert_eq!(
            deliverable_path(&json!({"Path": "/tmp/a.rs"})),
            Some("/tmp/a.rs")
        );
        assert_eq!(
            deliverable_path(&json!({"TargetFile": "/tmp/b.rs"})),
            Some("/tmp/b.rs")
        );
        assert_eq!(
            deliverable_path(&json!({"AbsolutePath": "/tmp/c.rs"})),
            Some("/tmp/c.rs")
        );
        assert_eq!(
            deliverable_path(&json!({"FilePath": "/tmp/d.rs"})),
            Some("/tmp/d.rs")
        );
        assert_eq!(
            deliverable_path(&json!({"path": "notes/out.txt"})),
            Some("notes/out.txt")
        );
    }

    #[test]
    fn catalog_from_cli_output_handles_cr_spinner_and_effort_labels() {
        let output = "\r\u{2834} Fetching available models...\rgemini-4-neon-high  Gemini 4 Neon (High)\n\
\r\u{2834} Fetching available models...\rgemini-4-carbon-medium  Gemini 4 Carbon (Medium)\n\
\r\u{2834} Fetching available models...\rgemini-pro-orchestrator-neon  Gemini Pro Orchestrator Neon\n";
        let catalog = catalog_from_cli_output(output).expect("catalog");
        let models = model_infos(&catalog);
        let neon = models
            .iter()
            .find(|model| model.id == "gemini-4-neon")
            .expect("first model after spinner is parsed");
        assert_eq!(neon.label, "Gemini 4 Neon");
        assert_eq!(neon.reasoning, vec!["high"]);
        let carbon = models
            .iter()
            .find(|model| model.id == "gemini-4-carbon")
            .expect("carbon model");
        assert_eq!(carbon.label, "Gemini 4 Carbon");
        assert_eq!(carbon.reasoning, vec!["medium"]);
        let orchestrator = models
            .iter()
            .find(|model| model.id == "gemini-pro-orchestrator-neon")
            .expect("orchestrator model");
        assert_eq!(orchestrator.label, "Gemini Pro Orchestrator Neon");
        assert!(orchestrator.reasoning.is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn supervisor_reconnects_after_cli_exit() {
        let _guard = DATA_LOCK.lock().await;
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().join("data");
        let _homes = Homes::set("MIZAR_DATA_DIR", &data);
        let cli_home = temp.path().join("cli-home");
        fs::create_dir_all(&cli_home).unwrap();
        let log_path = temp.path().join("mock.log");
        let script_path = write_mock_cli(temp.path(), &log_path);
        let workdir = temp.path().join("work");
        fs::create_dir_all(&workdir).unwrap();
        let engine = AntigravityEngine::new(AntigravityConfig {
            binary: Some(script_path),
            home: Some(cli_home),
            ..Default::default()
        });
        let mut rx = engine.subscribe();
        let mut events: Vec<EngineEvent> = Vec::new();
        let key = engine
            .create(Some(workdir.to_string_lossy().as_ref()))
            .await
            .unwrap();
        let sid = key.raw().to_string();
        let initializes = |path: &Path| {
            log_lines(path)
                .iter()
                .filter(|line| line.pointer("/recv/method") == Some(&json!("initialize")))
                .count()
        };
        engine.prompt(&key, "hello").await.unwrap();
        wait_until(|| {
            let cache = engine.cache();
            cache
                .sessions
                .get(&sid)
                .map(|entry| entry.projector.turns() >= 1 && !cache.running.contains(&sid))
                .unwrap_or(false)
        })
        .await;
        assert_eq!(initializes(&log_path), 1);

        engine.prompt(&key, "exit-process").await.unwrap();
        wait_until(|| {
            let cache = engine.cache();
            cache.connected && cache.running.is_empty() && initializes(&log_path) >= 2
        })
        .await;
        drain_events(&mut rx, &mut events);
        assert!(events.iter().any(|event| matches!(
            event,
            EngineEvent::StatusChanged { connected: false, detail }
                if detail.as_deref() == Some("Antigravity exited; reconnecting")
        )));
        assert!(!engine.cache().sessions.get(&sid).unwrap().loaded);

        engine.prompt(&key, "after-reconnect").await.unwrap();
        wait_until(|| {
            let cache = engine.cache();
            cache
                .sessions
                .get(&sid)
                .map(|entry| entry.projector.turns() >= 2 && !cache.running.contains(&sid))
                .unwrap_or(false)
        })
        .await;
        let records = engine.records(&key, 100, None).await.unwrap();
        assert!(records.iter().any(|record| {
            record.kind == RecordKind::AssistantMessage
                && record.text.as_deref() == Some("Hello world")
        }));
        assert!(log_lines(&log_path).iter().any(|line| {
            line.pointer("/prompt")
                .and_then(Value::as_array)
                .map(|blocks| {
                    blocks
                        .iter()
                        .any(|block| block.get("text") == Some(&json!("after-reconnect")))
                })
                .unwrap_or(false)
        }));
        assert!(engine.cache().connected);
    }

    fn write_app_fixture(app_home: &Path, config_home: &Path, cid: &str, workdir: &Path) {
        use rusqlite::Connection;
        fs::create_dir_all(app_home.join("conversations")).unwrap();
        fs::create_dir_all(app_home.join("annotations")).unwrap();
        fs::create_dir_all(
            app_home
                .join("brain")
                .join(cid)
                .join(".system_generated/logs"),
        )
        .unwrap();
        fs::create_dir_all(config_home.join("projects")).unwrap();
        fs::write(
            config_home.join("projects/p1.json"),
            serde_json::json!({
                "id": "proj-gui",
                "name": "GUI Project",
                "projectResources": {
                    "resources": [{
                        "gitFolder": {
                            "folderUri": format!("file://{}", workdir.display())
                        }
                    }]
                }
            })
            .to_string(),
        )
        .unwrap();
        fs::write(
            app_home.join("annotations").join(format!("{cid}.pbtxt")),
            "last_user_view_time:{seconds: 42}\ntitle: \"GUI Session\"\n",
        )
        .unwrap();
        let summary_conn = Connection::open(app_home.join("conversation_summaries.db")).unwrap();
        summary_conn
            .execute_batch(
                "CREATE TABLE conversation_summaries (
                    conversation_id TEXT, title TEXT, preview TEXT, step_count INTEGER,
                    last_modified_time INTEGER, workspace_uris TEXT, status TEXT,
                    project_id TEXT, not_fully_idle INTEGER, app_data_dir TEXT,
                    nesting_depth INTEGER, parent_conversation_id TEXT, killed INTEGER
                );",
            )
            .unwrap();
        summary_conn
            .execute(
                "INSERT INTO conversation_summaries VALUES (?1, 'Row Title', 'preview', 2, 1700000000000, ?2, 'CASCADE_RUN_STATUS_IDLE', 'proj-gui', 0, 'antigravity', 0, '', 0)",
                rusqlite::params![
                    cid,
                    serde_json::to_string(&vec![format!("file://{}", workdir.display())]).unwrap()
                ],
            )
            .unwrap();
        let db =
            Connection::open(app_home.join("conversations").join(format!("{cid}.db"))).unwrap();
        db.execute_batch(
            "PRAGMA user_version = 1;
             CREATE TABLE battle_mode_infos (id INTEGER PRIMARY KEY);
             CREATE TABLE executor_metadata (id INTEGER PRIMARY KEY);
             CREATE TABLE gen_metadata (id INTEGER PRIMARY KEY);
             CREATE TABLE parent_references (id INTEGER PRIMARY KEY);
             CREATE TABLE trajectory_meta (source INTEGER);
             CREATE TABLE trajectory_metadata_blob (blob BLOB);
             CREATE TABLE steps (idx INTEGER, step_type INTEGER, status INTEGER, step_format INTEGER);
             INSERT INTO trajectory_meta (source) VALUES (1);
             INSERT INTO trajectory_metadata_blob (blob) VALUES (X'');
             INSERT INTO steps VALUES (1, 1, 3, 0);
             INSERT INTO steps VALUES (2, 2, 3, 0);",
        )
        .unwrap();
        let body = "\
{\"type\":\"USER_INPUT\",\"created_at\":\"2026-10-27T09:00:00Z\",\"content\":\"<USER_REQUEST>Hello GUI</USER_REQUEST>\"}\n\
{\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"2026-10-27T09:00:01Z\",\"step_index\":1,\"model\":\"gemini-4-neon-high\",\"thinking\":\"thinking hard\",\"content\":\"GUI answer\",\"input_tokens\":100,\"cache_read_tokens\":20,\"output_tokens\":30,\"tool_calls\":[{\"name\":\"write_file\",\"args\":{\"path\":\"notes/out.txt\"}}]}\n\
{\"type\":\"GENERIC\",\"created_at\":\"2026-10-27T09:00:02Z\",\"step_index\":2,\"content\":\"wrote\"}\n";
        fs::write(
            app_home
                .join("brain")
                .join(cid)
                .join(".system_generated/logs/transcript.jsonl"),
            body,
        )
        .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn app_gui_sessions_observe_read_only_and_stream_live_progress() {
        let _guard = DATA_LOCK.lock().await;
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().join("data");
        let _homes = Homes::set("MIZAR_DATA_DIR", &data);
        let app_home = temp.path().join("antigravity");
        let config_home = temp.path().join("config");
        let workdir = temp.path().join("project");
        fs::create_dir_all(&workdir).unwrap();
        let cid = "gui-1";
        write_app_fixture(&app_home, &config_home, cid, &workdir);
        let mirror_root = temp.path().join("mirror");
        let engine = AntigravityEngine::new(AntigravityConfig {
            binary: Some(temp.path().join("missing-agy")),
            app_home: Some(app_home.clone()),
            config_home: Some(config_home.clone()),
            mirror_gemini_dir: Some(mirror_root),
            ..Default::default()
        });
        let key = SessionKey::new(EngineId::Antigravity, cid);
        let sessions = engine.sessions().await.unwrap();
        let session = sessions
            .iter()
            .find(|session| session.key == key)
            .expect("GUI session listed without ACP");
        assert_eq!(session.title.as_deref(), Some("GUI Session"));
        let expected_cwd = workdir.to_string_lossy().replace('\\', "/");
        assert_eq!(session.cwd.as_deref(), Some(expected_cwd.as_str()));
        assert_eq!(session.source, None);
        assert_eq!(session.turns, 1);

        let records = engine.records(&key, 100, None).await.unwrap();
        assert!(records.iter().any(|record| {
            record.kind == RecordKind::AssistantMessage
                && record.text.as_deref() == Some("GUI answer")
        }));
        assert_eq!(engine.stats(&key).await.unwrap().input_tokens, 120);
        assert_eq!(engine.turn_usage(&key).await.unwrap().get(&1), Some(&150));
        assert!(engine
            .deliverables(&key)
            .await
            .unwrap()
            .iter()
            .any(|file| file.path == "notes/out.txt"));
        let workspaces = engine.workspaces().await.unwrap();
        assert!(workspaces
            .iter()
            .any(|workspace| workspace.path == expected_cwd
                && workspace.name.as_deref() == Some("GUI Project")));

        let mut rx = engine.subscribe();
        let mut events = Vec::new();
        let transcript = app_home
            .join("brain")
            .join(cid)
            .join(".system_generated/logs/transcript.jsonl");
        let mut text = fs::read_to_string(&transcript).unwrap();
        text.push_str("{\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"2026-10-27T09:00:03Z\",\"step_index\":3,\"content\":\"Live answer\",\"input_tokens\":5,\"output_tokens\":1}\n");
        fs::write(&transcript, text).unwrap();
        wait_for_event(&mut rx, &mut events, |event| {
            matches!(
                event,
                EngineEvent::RecordAppended { session, record }
                    if session == &key
                        && record.kind == RecordKind::AssistantMessage
                        && record.text.as_deref() == Some("Live answer")
            )
        })
        .await;

        engine.rename(&key, "Phone Title").await.unwrap();
        let annotation = app_store::parse_annotation_pbtxt(
            &app_home.join("annotations").join(format!("{cid}.pbtxt")),
        );
        assert_eq!(annotation.title.as_deref(), Some("Phone Title"));
        let raw =
            fs::read_to_string(app_home.join("annotations").join(format!("{cid}.pbtxt"))).unwrap();
        assert!(raw.contains("last_user_view_time"));

        // Mark the GUI session as actively running: the phone prompt is refused.
        let db =
            rusqlite::Connection::open(app_home.join("conversations").join(format!("{cid}.db")))
                .unwrap();
        db.execute(
            "INSERT INTO steps (idx, step_type, status, step_format) VALUES (9, 1, 2, 0)",
            [],
        )
        .unwrap();
        let error = engine.prompt(&key, "hello").await.unwrap_err().to_string();
        assert!(error.contains("Antigravity desktop is currently running a turn"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sync_app_sessions_skips_loaded_and_running_gui_appends() {
        let _guard = DATA_LOCK.lock().await;
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().join("data");
        let _homes = Homes::set("MIZAR_DATA_DIR", &data);
        let app_home = temp.path().join("antigravity");
        let config_home = temp.path().join("config");
        let workdir = temp.path().join("project");
        fs::create_dir_all(&workdir).unwrap();
        let cid = "gui-owned";
        write_app_fixture(&app_home, &config_home, cid, &workdir);
        let engine = AntigravityEngine::new(AntigravityConfig {
            binary: Some(temp.path().join("missing-agy")),
            app_home: Some(app_home.clone()),
            config_home: Some(config_home.clone()),
            mirror_gemini_dir: Some(temp.path().join("mirror")),
            ..Default::default()
        });
        let key = SessionKey::new(EngineId::Antigravity, cid);
        engine.sessions().await.unwrap();
        let mut rx = engine.subscribe();
        let mut events = Vec::new();
        let transcript = app_home
            .join("brain")
            .join(cid)
            .join(".system_generated/logs/transcript.jsonl");

        {
            let mut cache = engine.cache();
            cache.sessions.get_mut(cid).unwrap().loaded = true;
        }
        let mut text = fs::read_to_string(&transcript).unwrap();
        text.push_str("{\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"2026-10-27T09:00:04Z\",\"step_index\":4,\"content\":\"Loaded duplicate\",\"input_tokens\":1,\"output_tokens\":1}\n");
        fs::write(&transcript, text.clone()).unwrap();
        engine.sync_app_sessions().await;
        drain_events(&mut rx, &mut events);
        assert!(!events.iter().any(|event| matches!(
            event,
            EngineEvent::RecordAppended { session, record }
                if session == &key && record.text.as_deref() == Some("Loaded duplicate")
        )));

        {
            let mut cache = engine.cache();
            cache.sessions.get_mut(cid).unwrap().loaded = false;
            cache.running.insert(cid.to_string());
        }
        text.push_str("{\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"2026-10-27T09:00:05Z\",\"step_index\":5,\"content\":\"Running duplicate\",\"input_tokens\":1,\"output_tokens\":1}\n");
        fs::write(&transcript, text).unwrap();
        engine.sync_app_sessions().await;
        events.clear();
        drain_events(&mut rx, &mut events);
        assert!(!events.iter().any(|event| matches!(
            event,
            EngineEvent::RecordAppended { session, record }
                if session == &key && record.text.as_deref() == Some("Running duplicate")
        )));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sync_app_sessions_invalidates_loaded_idle_session_when_app_steps_grow() {
        let _guard = DATA_LOCK.lock().await;
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().join("data");
        let _homes = Homes::set("MIZAR_DATA_DIR", &data);
        let app_home = temp.path().join("antigravity");
        let config_home = temp.path().join("config");
        let workdir = temp.path().join("project");
        fs::create_dir_all(&workdir).unwrap();
        let cid = "gui-grow";
        write_app_fixture(&app_home, &config_home, cid, &workdir);
        let engine = AntigravityEngine::new(AntigravityConfig {
            binary: Some(temp.path().join("missing-agy")),
            app_home: Some(app_home.clone()),
            config_home: Some(config_home.clone()),
            mirror_gemini_dir: Some(temp.path().join("mirror")),
            ..Default::default()
        });
        engine.sessions().await.unwrap();
        {
            let mut cache = engine.cache();
            let entry = cache.sessions.get_mut(cid).unwrap();
            entry.loaded = true;
            entry.hydrated = true;
            assert_eq!(entry.meta.app_steps, 2);
        }
        let summary_conn =
            rusqlite::Connection::open(app_home.join("conversation_summaries.db")).unwrap();
        summary_conn
            .execute(
                "UPDATE conversation_summaries SET step_count = 5 WHERE conversation_id = ?1",
                [cid],
            )
            .unwrap();
        drop(summary_conn);
        engine.sync_app_sessions().await;
        let cache = engine.cache();
        let entry = cache.sessions.get(cid).unwrap();
        assert!(!entry.loaded);
        assert!(!entry.hydrated);
        assert_eq!(entry.meta.app_steps, 5);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn app_takeover_uses_isolated_mirror_and_preserves_model_effort() {
        let _guard = DATA_LOCK.lock().await;
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().join("data");
        let _homes = Homes::set("MIZAR_DATA_DIR", &data);
        let app_home = temp.path().join("antigravity");
        let config_home = temp.path().join("config");
        let workdir = temp.path().join("project");
        fs::create_dir_all(&workdir).unwrap();
        let cid = "gui-takeover";
        write_app_fixture(&app_home, &config_home, cid, &workdir);
        let mirror_root = temp.path().join("mirror");
        let log_path = temp.path().join("mock.log");
        let script_path = write_mock_cli(temp.path(), &log_path);
        let engine = AntigravityEngine::new(AntigravityConfig {
            binary: Some(script_path),
            app_home: Some(app_home.clone()),
            config_home: Some(config_home.clone()),
            mirror_gemini_dir: Some(mirror_root.clone()),
            ..Default::default()
        });
        let key = SessionKey::new(EngineId::Antigravity, cid);
        let mut rx = engine.subscribe();
        let mut events = Vec::new();
        engine.prompt(&key, "take over please").await.unwrap();
        wait_for_event(&mut rx, &mut events, |event| {
            matches!(event, EngineEvent::Notice { .. })
        })
        .await;
        let calls = log_lines(&log_path);
        assert!(calls.iter().any(|line| {
            line.get("argv")
                .and_then(Value::as_array)
                .map(|args| {
                    args.iter().any(|arg| arg == "--gemini-dir")
                        && args.iter().any(|arg| arg == "--app-data-dir")
                        && args.iter().any(|arg| arg == "antigravity-cli")
                        && args.iter().any(|arg| {
                            arg.as_str()
                                .map(|text| text.ends_with("mirror"))
                                .unwrap_or(false)
                        })
                })
                .unwrap_or(false)
        }));
        assert!(calls.iter().any(|line| {
            line.pointer("/recv/method") == Some(&json!("session/set_config_option"))
                && line.pointer("/recv/params/configId") == Some(&json!("thought_level"))
                && line.pointer("/recv/params/value") == Some(&json!("high"))
        }));
        assert!(mirror_root
            .join("antigravity-cli/conversations")
            .join(format!("{cid}.db"))
            .is_file());
        assert!(app_home
            .join("conversations")
            .join(format!("{cid}.db"))
            .is_file());
    }
}
