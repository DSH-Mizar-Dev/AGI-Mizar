//! The host-facing engine. Disk is the session list; ACP is the control plane.

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agi_engine::{
    Answer, Engine, EngineError, EngineEvent, FrozenPromptSettings, GoalPlan, Plan, PlanStep,
    PromptAcceptance, PromptEngineTurnReceipt, PromptMode,
};
use agi_protocol::api::{ModelUsage, UsageDay};
use agi_protocol::domain::{
    ActivityEntry, ActivityKind, AttachmentKind, Balance, DeliveredFile, Interaction,
    InteractionKind, ModelInfo, PermissionPreset, PromptAttachment, Question, Record, RecordKind,
    Session, SessionKey, SessionStats, Workspace,
};
use agi_protocol::engine::{Capabilities, EngineId};
use agi_protocol::usage::{ModelPair, ModelSelection, SessionUsage, Throughput, UsageContext};
use async_trait::async_trait;
use base64::Engine as _;
use chrono::{Datelike, Local, TimeZone, Timelike};
use serde_json::{json, Value};
use tokio::sync::{broadcast, mpsc};

use crate::acp::{AcpClient, AgentRequest};
use crate::project::{self, Projected};
use crate::store::{self, StoredSession};

const EFFORTS: [&str; 4] = ["low", "medium", "high", "xhigh"];
/// Same-seq body updates are how a reply grows. The phone rebuilds the
/// transcript from the history revision those updates mint, so a chunk
/// every few milliseconds would rebuild it for each token.
const REVISE_INTERVAL_MS: i64 = 250;

/// How to find the CLI. Empty fields mean the usual install.
#[derive(Debug, Clone, Default)]
pub struct GrokConfig {
    pub binary: Option<PathBuf>,
    pub home: Option<PathBuf>,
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

struct Cache {
    connected: bool,
    detail: Option<String>,
    running: HashSet<String>,
    loaded: HashSet<String>,
    archived: HashSet<String>,
    titles: HashMap<String, String>,
    permission: HashMap<String, String>,
    effort: HashMap<String, String>,
    pending: HashMap<String, Pending>,
    seen_seq: HashMap<String, i64>,
    /// Fingerprint of each record already published. A later scan with the
    /// same seq and a different body is a revision, not a new line.
    seen_body: HashMap<String, HashMap<i64, u64>>,
    /// When this session last republished a grown record.
    revised_at: HashMap<String, i64>,
    operations: HashMap<String, PromptEngineTurnReceipt>,
    models: Vec<ModelInfo>,
    /// Last session card we published, so a quiet disk scan does not repaint.
    listed: HashMap<String, (i64, bool, Option<String>)>,
}

impl Default for Cache {
    fn default() -> Self {
        Self {
            connected: false,
            detail: Some("Grok CLI is not connected".to_string()),
            running: HashSet::new(),
            loaded: HashSet::new(),
            archived: HashSet::new(),
            titles: HashMap::new(),
            permission: HashMap::new(),
            effort: HashMap::new(),
            pending: HashMap::new(),
            seen_seq: HashMap::new(),
            seen_body: HashMap::new(),
            revised_at: HashMap::new(),
            operations: HashMap::new(),
            models: Vec::new(),
            listed: HashMap::new(),
        }
    }
}

/// Grok Build's CLI, adapted to [`Engine`].
pub struct GrokEngine {
    config: GrokConfig,
    events: broadcast::Sender<EngineEvent>,
    cache: Mutex<Cache>,
    client: Mutex<Option<Arc<AcpClient>>>,
    done_tx: mpsc::UnboundedSender<String>,
    done_rx: Mutex<Option<mpsc::UnboundedReceiver<String>>>,
}

impl GrokEngine {
    /// Build the adapter and start the supervisor. The caller keeps the `Arc`.
    pub fn new(config: GrokConfig) -> Arc<Self> {
        let (events, _) = broadcast::channel(1024);
        let (done_tx, done_rx) = mpsc::unbounded_channel();
        let engine = Arc::new(Self {
            config,
            events,
            cache: Mutex::new(Cache::default()),
            client: Mutex::new(None),
            done_tx,
            done_rx: Mutex::new(Some(done_rx)),
        });
        {
            let mut cache = engine.cache();
            cache.archived = read_id_set(&engine.overlay_path("grok-archived.json"));
            cache.titles = read_map(&engine.overlay_path("grok-titles.json"));
            cache.permission = read_map(&engine.overlay_path("grok-permissions.json"));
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

    fn home(&self) -> PathBuf {
        self.config.home.clone().unwrap_or_else(store::grok_home)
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
                engine: EngineId::Grok,
            })
    }

    async fn client(&self) -> Result<Arc<AcpClient>, EngineError> {
        if let Some(client) = self
            .client
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
        {
            return Ok(client);
        }
        self.connect().await
    }

    async fn connect(&self) -> Result<Arc<AcpClient>, EngineError> {
        let binary = self.binary()?;
        let client = match AcpClient::spawn(binary).await {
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
            if self
                .client
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .is_none()
                && self.connect().await.is_err()
            {
                tokio::time::sleep(Duration::from_secs(5)).await;
                continue;
            }
            self.refresh_sessions();
            let client = {
                self.client
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone()
            };
            let Some(client) = client else {
                continue;
            };
            let sleep = tokio::time::sleep(Duration::from_secs(2));
            tokio::pin!(sleep);
            let mut notes = client.notifications.lock().await;
            let mut incoming = client.requests.lock().await;
            tokio::select! {
                _ = &mut sleep => {}
                Some(request) = incoming.recv() => {
                    drop(notes);
                    drop(incoming);
                    self.on_request(request).await;
                }
                Some(note) = notes.recv() => {
                    drop(notes);
                    drop(incoming);
                    self.on_notification(&note);
                }
                Some(session_id) = recv_done(&mut finished) => {
                    drop(notes);
                    drop(incoming);
                    {
                        let mut cache = self.cache();
                        cache.running.remove(&session_id);
                        if let Some(receipt) = cache.operations.values_mut().find(|receipt| {
                            receipt.message_id == session_id && !receipt.turn_ended
                        }) {
                            receipt.turn_ended = true;
                        }
                    }
                }
            }
        }
    }

    fn refresh_sessions(&self) {
        let stored = store::list_sessions(&self.home());
        let running = self.cache().running.clone();
        let archived = self.cache().archived.clone();
        let titles = self.cache().titles.clone();
        for item in stored {
            if archived.contains(&item.id) {
                continue;
            }
            let running_now = running.contains(&item.id);
            let title = titles.get(&item.id).cloned();
            let stamp = (item.updated_at, running_now, title.clone());
            let changed = self.cache().listed.get(&item.id) != Some(&stamp);
            self.publish_new_records(&item);
            if changed {
                self.cache().listed.insert(item.id.clone(), stamp);
                self.emit(EngineEvent::SessionUpdated(self.session_of(
                    &item,
                    running_now,
                    title,
                )));
            }
        }
    }

    fn session_of(&self, item: &StoredSession, running: bool, title: Option<String>) -> Session {
        store::to_session(item, running, title)
    }

    fn publish_new_records(&self, item: &StoredSession) {
        let projected = project::project(&store::read_updates(&item.dir));
        let mut cache = self.cache();
        let seen = cache.seen_seq.get(&item.id).copied().unwrap_or(0);
        let ours = cache.loaded.contains(&item.id) || cache.running.contains(&item.id);
        // A session found at startup already has its history. The phone reads
        // that through `records`. A session this process loaded or is running
        // is live, so the first scan has to stream.
        let replay = seen == 0 && !projected.records.is_empty() && !ours;
        let previous = cache.seen_body.get(&item.id).cloned().unwrap_or_default();
        let revised_at = cache.revised_at.get(&item.id).copied().unwrap_or(0);
        let plan = plan_publish(
            &previous,
            seen,
            revised_at,
            now_ms(),
            &projected.records,
            replay,
        );
        cache.seen_seq.insert(item.id.clone(), plan.seen);
        cache.seen_body.insert(item.id.clone(), plan.bodies);
        if plan.revised_at != revised_at {
            cache.revised_at.insert(item.id.clone(), plan.revised_at);
        }
        drop(cache);
        let key = SessionKey::new(EngineId::Grok, item.id.clone());
        for record in plan.emit {
            self.emit(EngineEvent::RecordAppended {
                session: key.clone(),
                record,
            });
        }
    }

    fn on_notification(&self, note: &Value) {
        let method = note.get("method").and_then(Value::as_str).unwrap_or("");
        if method != "session/update"
            && method != "x.ai/session/update"
            && method != "_x.ai/session/update"
        {
            return;
        }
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
            .unwrap_or(Value::Null);
        let kind = update
            .get("sessionUpdate")
            .and_then(Value::as_str)
            .unwrap_or("");
        if kind == "turn_completed" {
            let mut cache = self.cache();
            cache.running.remove(session_id);
        }
        if let Some(item) = self.find_stored(session_id) {
            let running = self.cache().running.contains(session_id);
            let title = self.cache().titles.get(session_id).cloned();
            self.publish_new_records(&item);
            self.emit(EngineEvent::SessionUpdated(
                self.session_of(&item, running, title),
            ));
        }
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
            .or_else(|| request.params.pointer("/toolCall/kind"))
            .and_then(Value::as_str)
            .unwrap_or("permission")
            .to_string();
        let detail = request
            .params
            .pointer("/toolCall/rawInput")
            .map(|value| value.to_string());
        let id = format!("grok:{session_id}:{}", request.id);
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
                Some(SessionKey::new(EngineId::Grok, session_id))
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
        let id = format!("grok:{session_id}:{}", request.id);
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
                Some(SessionKey::new(EngineId::Grok, session_id))
            },
            kind: InteractionKind::Question,
            title,
            detail: None,
            requested_at: now_ms(),
            questions,
        }));
    }

    fn find_stored(&self, id: &str) -> Option<StoredSession> {
        store::list_sessions(&self.home())
            .into_iter()
            .find(|session| session.id == id)
    }

    fn require_known(&self, session: &SessionKey) -> Result<StoredSession, EngineError> {
        self.find_stored(session.raw())
            .ok_or_else(|| EngineError::UnknownSession(session.clone()))
    }

    async fn ensure_loaded(&self, session: &StoredSession) -> Result<(), EngineError> {
        if self.cache().loaded.contains(&session.id) {
            return Ok(());
        }
        let client = self.client().await?;
        let permission = self
            .cache()
            .permission
            .get(&session.id)
            .cloned()
            .unwrap_or_else(|| "default".to_string());
        let meta = permission_meta(&permission);
        client
            .call(
                "session/load",
                json!({
                    "sessionId": session.id,
                    "cwd": session.cwd,
                    "mcpServers": [],
                    "_meta": meta,
                }),
            )
            .await
            .map_err(EngineError::upstream)?;
        self.cache().loaded.insert(session.id.clone());
        Ok(())
    }

    async fn send_prompt(
        &self,
        session: &StoredSession,
        text: &str,
        attachments: &[PromptAttachment],
        operation_id: Option<String>,
    ) -> Result<(), EngineError> {
        self.ensure_loaded(session).await?;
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
                    let staged = stage_attachment(&session.cwd, attachment);
                    let name = &attachment.name;
                    let text = match staged {
                        Some(path) => format!("Attached file {name} is at {path}"),
                        None => format!("Attached file: {name}"),
                    };
                    prompt.push(json!({ "type": "text", "text": text }));
                }
            }
        }
        if prompt.is_empty() {
            return Err(EngineError::upstream("empty prompt"));
        }
        self.cache().running.insert(session.id.clone());
        let session_id = session.id.clone();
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
                tracing::warn!(target: "agi_engine_grok", "prompt failed: {message}");
            }
            let _ = done.send(session_id);
        });
        if let Some(operation_id) = operation_id {
            self.cache().operations.insert(
                operation_id.clone(),
                PromptEngineTurnReceipt {
                    request_id: operation_id,
                    message_id: session.id.clone(),
                    turn_id: format!("{}:{}", session.id, now_ms()),
                    turn_ended: false,
                },
            );
        }
        let title = self.cache().titles.get(&session.id).cloned();
        self.emit(EngineEvent::SessionUpdated(
            self.session_of(session, true, title),
        ));
        Ok(())
    }

    fn projected(&self, session: &StoredSession) -> Projected {
        project::project(&store::read_updates(&session.dir))
    }
}

async fn recv_done(slot: &mut Option<mpsc::UnboundedReceiver<String>>) -> Option<String> {
    let rx = slot.as_mut()?;
    rx.recv().await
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

fn questions_of(params: &Value) -> Vec<Question> {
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
            Some(Question {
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

fn permission_meta(preset: &str) -> Value {
    match preset {
        "bypass" => {
            json!({"yoloMode": true, "autoMode": false, "permissionMode": "bypassPermissions"})
        }
        "auto" => json!({"yoloMode": false, "autoMode": true, "permissionMode": "auto"}),
        "accept-edits" => json!({"permissionMode": "acceptEdits"}),
        "plan" => json!({"permissionMode": "plan"}),
        "dont-ask" => json!({"permissionMode": "dontAsk"}),
        _ => json!({"yoloMode": false, "autoMode": false, "permissionMode": "default"}),
    }
}

fn presets() -> Vec<PermissionPreset> {
    vec![
        PermissionPreset {
            id: "default".to_string(),
            label: "Ask".to_string(),
            description: Some("Ask before each tool runs.".to_string()),
        },
        PermissionPreset {
            id: "accept-edits".to_string(),
            label: "Accept edits".to_string(),
            description: Some("Allow file edits and ask for the rest.".to_string()),
        },
        PermissionPreset {
            id: "plan".to_string(),
            label: "Plan".to_string(),
            description: Some("Plan only, without applying edits.".to_string()),
        },
        PermissionPreset {
            id: "auto".to_string(),
            label: "Auto".to_string(),
            description: Some("Grok's auto permission mode.".to_string()),
        },
        PermissionPreset {
            id: "dont-ask".to_string(),
            label: "Don't ask".to_string(),
            description: Some("Deny anything that is not already allowed.".to_string()),
        },
        PermissionPreset {
            id: "bypass".to_string(),
            label: "Allow all".to_string(),
            description: Some("Run tools without asking. Deny rules still apply.".to_string()),
        },
    ]
}

fn read_id_set(path: &Path) -> HashSet<String> {
    read_map_raw(path)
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
    read_map_raw(path)
        .and_then(|value| value.as_object().cloned())
        .map(|map| {
            map.into_iter()
                .filter_map(|(key, value)| value.as_str().map(|text| (key, text.to_string())))
                .collect()
        })
        .unwrap_or_default()
}

fn read_map_raw(path: &Path) -> Option<Value> {
    let bytes = fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Put a non-image attachment where the CLI can read it.
///
/// ACP has no file blob. A path the host already stored is named as-is; bytes
/// are written under the session directory so the model can open them.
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

fn write_json(path: &Path, value: &Value) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(bytes) = serde_json::to_vec_pretty(value) {
        let _ = fs::write(path, bytes);
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

#[async_trait]
impl Engine for GrokEngine {
    fn id(&self) -> EngineId {
        EngineId::Grok
    }

    fn subscribe(&self) -> broadcast::Receiver<EngineEvent> {
        self.events.subscribe()
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            attachments: true,
            file_preview: true,
            // `session/fork` is registered, but grok 1.0.112 answers "method not
            // found" once `sessionId` and `cwd` are both present. Advertising
            // the button would only surface that error.
            fork: false,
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
        let stored = store::list_sessions(&self.home());
        let cache = self.cache();
        Ok(stored
            .iter()
            .filter(|session| !cache.archived.contains(&session.id))
            .map(|session| {
                self.session_of(
                    session,
                    cache.running.contains(&session.id),
                    cache.titles.get(&session.id).cloned(),
                )
            })
            .collect())
    }

    async fn archived_sessions(&self) -> Result<Vec<Session>, EngineError> {
        let stored = store::list_sessions(&self.home());
        let cache = self.cache();
        Ok(stored
            .iter()
            .filter(|session| cache.archived.contains(&session.id))
            .map(|session| self.session_of(session, false, cache.titles.get(&session.id).cloned()))
            .collect())
    }

    async fn records(
        &self,
        session: &SessionKey,
        limit: usize,
        before: Option<i64>,
    ) -> Result<Vec<Record>, EngineError> {
        let stored = self.require_known(session)?;
        let mut records = self.projected(&stored).records;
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
        let stored = self.require_known(session)?;
        self.send_prompt(&stored, text, &[], None).await
    }

    async fn steer(&self, session: &SessionKey, text: &str) -> Result<(), EngineError> {
        self.prompt(session, text).await
    }

    async fn cancel(&self, session: &SessionKey) -> Result<(), EngineError> {
        let client = self.client().await?;
        client
            .notify("session/cancel", json!({ "sessionId": session.raw() }))
            .await
            .map_err(EngineError::upstream)?;
        self.cache().running.remove(session.raw());
        Ok(())
    }

    async fn compact(&self, _session: &SessionKey) -> Result<(), EngineError> {
        // grok 1.0.112 does not register `x.ai/compact_conversation` on stdio.
        Err(self.unsupported("COMPACT_UNSUPPORTED"))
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
                // `allow_always` is never chosen. A prompt whose only allow row
                // is "always" is cancelled instead.
                let chosen = pending.options.iter().find(|option| {
                    let kind = option.kind.as_str();
                    if allow {
                        kind == "allow_once" || kind == "allow"
                    } else {
                        kind.contains("reject") || kind.contains("deny")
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
        let stored = self.require_known(session)?;
        self.ensure_loaded(&stored).await?;
        let client = self.client().await?;
        client
            .call(
                "session/set_config_option",
                json!({
                    "sessionId": session.raw(),
                    "configId": "model",
                    "value": model
                }),
            )
            .await
            .map_err(EngineError::upstream)?;
        if let Some(effort) = reasoning_effort {
            client
                .call(
                    "session/set_config_option",
                    json!({
                        "sessionId": session.raw(),
                        "configId": "reasoning_effort",
                        "value": effort
                    }),
                )
                .await
                .map_err(EngineError::upstream)?;
            self.cache()
                .effort
                .insert(session.raw().to_string(), effort.to_string());
        }
        Ok(())
    }

    async fn set_permission(&self, session: &SessionKey, preset: &str) -> Result<(), EngineError> {
        if !presets().iter().any(|item| item.id == preset) {
            return Err(EngineError::upstream(format!(
                "unknown permission {preset}"
            )));
        }
        let _ = self.require_known(session)?;
        self.cache()
            .permission
            .insert(session.raw().to_string(), preset.to_string());
        self.cache().loaded.remove(session.raw());
        let map = self.cache().permission.clone();
        write_json(
            &self.overlay_path("grok-permissions.json"),
            &serde_json::to_value(map).unwrap_or(Value::Null),
        );
        Ok(())
    }

    async fn reconnect(&self) -> Result<(), EngineError> {
        *self.client.lock().unwrap_or_else(|p| p.into_inner()) = None;
        self.cache().loaded.clear();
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
        let stored = self.require_known(session)?;
        self.send_prompt(&stored, text, attachments, None).await
    }

    async fn prompt_with_operation_id(
        &self,
        session: &SessionKey,
        text: &str,
        attachments: &[PromptAttachment],
        mode: PromptMode,
        operation_id: &str,
    ) -> Result<PromptAcceptance, EngineError> {
        let _ = mode;
        let stored = self.require_known(session)?;
        self.send_prompt(&stored, text, attachments, Some(operation_id.to_string()))
            .await?;
        Ok(PromptAcceptance {
            request_id: operation_id.to_string(),
        })
    }

    async fn read_frozen_settings(
        &self,
        session: &SessionKey,
    ) -> Result<FrozenPromptSettings, EngineError> {
        let stored = self.require_known(session)?;
        let permission = self
            .cache()
            .permission
            .get(session.raw())
            .cloned()
            .unwrap_or_else(|| "default".to_string());
        let effort = self
            .cache()
            .effort
            .get(session.raw())
            .cloned()
            .or(stored.effort);
        Ok(FrozenPromptSettings {
            provider: "xai".to_string(),
            model: stored.model.unwrap_or_else(|| "grok-4.7".to_string()),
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
        // Permission is applied on the next `session/load`. Set it first so the
        // load that carries the model change already uses the new mode.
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
        let stored = self.require_known(session)?;
        self.send_prompt(&stored, text, attachments, Some(operation_id.to_string()))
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
        let stored = self.require_known(session)?;
        let projected = self.projected(&stored);
        let mut lines = Vec::new();
        for thought in &projected.thoughts {
            lines.push(ActivityEntry {
                id: format!("grok:{}:thought:{}", session.raw(), thought.seq),
                seq: thought.seq,
                at: thought.time,
                kind: ActivityKind::Thinking,
                title: "Thinking".to_string(),
                text: thought.text.chars().take(160).collect(),
                turn: Some(thought.turn),
            });
        }
        for record in &projected.records {
            if record.kind != RecordKind::ToolCall {
                continue;
            }
            let name = record
                .tool
                .as_ref()
                .map(|tool| tool.name.clone())
                .unwrap_or_else(|| "tool".to_string());
            lines.push(ActivityEntry {
                id: format!("grok:{}:tool:{}", session.raw(), record.seq),
                seq: record.seq,
                at: record.time,
                kind: ActivityKind::Tool,
                title: name,
                text: record.text.clone().unwrap_or_default(),
                turn: record.turn,
            });
        }
        if lines.len() > limit {
            lines = lines.split_off(lines.len() - limit);
        }
        Ok(lines)
    }

    async fn stats(&self, session: &SessionKey) -> Result<SessionStats, EngineError> {
        let stored = self.require_known(session)?;
        let projected = self.projected(&stored);
        let signals = store::read_json(&stored.dir.join("signals.json")).unwrap_or(Value::Null);
        Ok(SessionStats {
            turns: signals.get("turnCount").and_then(Value::as_u64).unwrap_or(
                projected
                    .records
                    .iter()
                    .filter(|r| r.kind == RecordKind::TurnEnd)
                    .count() as u64,
            ) as u32,
            steps: signals
                .get("toolCallCount")
                .and_then(Value::as_u64)
                .unwrap_or(0) as u32,
            llm_ms: projected.llm_ms,
            tool_ms: 0,
            input_tokens: projected.input_tokens,
            output_tokens: projected.output_tokens,
        })
    }

    async fn usage(&self, session: &SessionKey) -> Result<SessionUsage, EngineError> {
        let stored = self.require_known(session)?;
        let permission = self
            .cache()
            .permission
            .get(session.raw())
            .cloned()
            .unwrap_or_else(|| "default".to_string());
        let title = self
            .cache()
            .titles
            .get(session.raw())
            .cloned()
            .or(stored.title.clone());
        let context = stored.context.map(|pressure| UsageContext {
            window: Some(pressure.window),
            pressure_tokens: Some(pressure.used),
            projected_tokens: Some(pressure.used),
            percent: Some((pressure.percent * 100.0).clamp(0.0, 100.0) as u64),
            breakdown: None,
        });
        let model = stored.model.clone().map(|model| ModelPair {
            last_used: Some(ModelSelection {
                provider: "xai".to_string(),
                model,
                reasoning_effort: stored.effort.clone(),
            }),
            next: None,
        });
        let projected = self.projected(&stored);
        Ok(SessionUsage {
            token_usage: None,
            cache_hit: None,
            context,
            throughput: Some(Throughput {
                turns: stored.turns as u64,
                steps: projected
                    .records
                    .iter()
                    .filter(|record| record.kind == RecordKind::ToolCall)
                    .count() as u64,
                llm_ms: projected.llm_ms,
                tool_ms: 0,
                ttft_ms: None,
                decode_tokens_per_second: None,
            }),
            model,
            permission_preset: Some(permission),
            title,
        })
    }

    async fn goal_plan(&self, session: &SessionKey) -> Result<GoalPlan, EngineError> {
        let stored = self.require_known(session)?;
        let steps = store::plan_steps(&stored.dir);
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
        let stored = self.require_known(session)?;
        let mut files = Vec::new();
        for record in self.projected(&stored).records {
            if record.kind != RecordKind::ToolCall {
                continue;
            }
            let Some(tool) = record.tool else { continue };
            let Some(arguments) = tool.arguments else {
                continue;
            };
            let Ok(value) = serde_json::from_str::<Value>(&arguments) else {
                continue;
            };
            let Some(path) = value
                .get("path")
                .or_else(|| value.get("file_path"))
                .or_else(|| value.get("filePath"))
                .and_then(Value::as_str)
            else {
                continue;
            };
            let name = Path::new(path)
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.to_string());
            files.push(DeliveredFile {
                path: path.to_string(),
                name,
                description: Some(tool.name),
            });
        }
        Ok(files)
    }

    async fn usage_history(&self) -> Result<Vec<UsageDay>, EngineError> {
        let mut days: HashMap<String, UsageDay> = HashMap::new();
        for stored in store::list_sessions(&self.home()) {
            if stored.updated_at <= 0 {
                continue;
            }
            let local = Local
                .timestamp_millis_opt(stored.updated_at)
                .single()
                .unwrap_or_else(Local::now);
            let date = format!(
                "{:04}-{:02}-{:02}",
                local.year(),
                local.month(),
                local.day()
            );
            let day = days.entry(date.clone()).or_insert_with(|| UsageDay {
                date,
                ..UsageDay::default()
            });
            let messages = stored.turns.max(1) as u64;
            day.messages += messages;
            let hour = local.hour() as usize;
            if hour < 24 {
                day.hours[hour] += messages;
            }
            if let Some(model) = stored.model.clone() {
                if let Some(existing) = day.models.iter_mut().find(|item| item.model == model) {
                    existing.messages += messages;
                } else {
                    day.models.push(ModelUsage {
                        model,
                        messages,
                        ..ModelUsage::default()
                    });
                }
            }
        }
        let mut list: Vec<_> = days.into_values().collect();
        list.sort_by(|a, b| a.date.cmp(&b.date));
        Ok(list)
    }

    async fn models(&self) -> Result<Vec<ModelInfo>, EngineError> {
        let cached = self.cache().models.clone();
        if !cached.is_empty() {
            return Ok(cached);
        }
        let binary = self.binary()?;
        let output = tokio::process::Command::new(binary)
            .arg("models")
            .output()
            .await
            .map_err(|error| EngineError::upstream(error.to_string()))?;
        let text = String::from_utf8_lossy(&output.stdout);
        let mut models = Vec::new();
        for line in text.lines() {
            let line = line.trim().trim_start_matches(['*', '-']).trim();
            let id = line.split_whitespace().next().unwrap_or("");
            if !id.starts_with("grok-") {
                continue;
            }
            models.push(ModelInfo {
                id: id.to_string(),
                label: id.to_string(),
                provider: Some("xai".to_string()),
                reasoning: EFFORTS.iter().map(|effort| (*effort).to_string()).collect(),
            });
        }
        if models.is_empty() {
            models.push(ModelInfo {
                id: "grok-4.7".to_string(),
                label: "grok-4.7".to_string(),
                provider: Some("xai".to_string()),
                reasoning: EFFORTS.iter().map(|effort| (*effort).to_string()).collect(),
            });
        }
        self.cache().models = models.clone();
        Ok(models)
    }

    async fn permissions(&self) -> Result<Vec<PermissionPreset>, EngineError> {
        Ok(presets())
    }

    async fn create(&self, cwd: Option<&str>) -> Result<SessionKey, EngineError> {
        let cwd = cwd.unwrap_or(".");
        let client = self.client().await?;
        let result = client
            .call(
                "session/new",
                json!({ "cwd": cwd, "mcpServers": [], "_meta": permission_meta("default") }),
            )
            .await
            .map_err(EngineError::upstream)?;
        let id = result
            .get("sessionId")
            .and_then(Value::as_str)
            .ok_or_else(|| EngineError::upstream("session/new returned no sessionId"))?;
        self.cache().loaded.insert(id.to_string());
        Ok(SessionKey::new(EngineId::Grok, id))
    }

    async fn create_with_session_id(
        &self,
        cwd: Option<&str>,
        session_id: &str,
    ) -> Result<SessionKey, EngineError> {
        if let Some(existing) = self.find_stored(session_id) {
            if existing.id == session_id {
                return Ok(SessionKey::new(EngineId::Grok, session_id));
            }
        }
        let cwd = cwd.unwrap_or(".");
        let client = self.client().await?;
        let result = client
            .call(
                "session/new",
                json!({
                    "cwd": cwd,
                    "mcpServers": [],
                    "sessionId": session_id,
                    "_meta": permission_meta("default")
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
        self.cache().loaded.insert(id.to_string());
        Ok(SessionKey::new(EngineId::Grok, session_id))
    }

    async fn rename(&self, session: &SessionKey, title: &str) -> Result<(), EngineError> {
        let _ = self.require_known(session)?;
        self.cache()
            .titles
            .insert(session.raw().to_string(), title.to_string());
        let map = self.cache().titles.clone();
        write_json(
            &self.overlay_path("grok-titles.json"),
            &serde_json::to_value(map).unwrap_or(Value::Null),
        );
        Ok(())
    }

    async fn archive(&self, session: &SessionKey, stop_activity: bool) -> Result<(), EngineError> {
        let _ = self.require_known(session)?;
        if stop_activity && self.cache().running.contains(session.raw()) {
            let _ = self.cancel(session).await;
        }
        self.cache().archived.insert(session.raw().to_string());
        let ids: Vec<_> = self.cache().archived.iter().cloned().collect();
        write_json(
            &self.overlay_path("grok-archived.json"),
            &serde_json::to_value(ids).unwrap_or(Value::Null),
        );
        self.emit(EngineEvent::SessionRemoved(session.clone()));
        Ok(())
    }

    async fn workspaces(&self) -> Result<Vec<Workspace>, EngineError> {
        let stored = store::list_sessions(&self.home());
        let archived = self.cache().archived.clone();
        let mut groups: HashMap<String, Vec<String>> = HashMap::new();
        for session in stored {
            if archived.contains(&session.id) || session.cwd.is_empty() {
                continue;
            }
            groups
                .entry(session.cwd)
                .or_default()
                .push(format!("grok:{}", session.id));
        }
        let mut workspaces: Vec<_> = groups
            .into_iter()
            .map(|(path, session_ids)| {
                let name = Path::new(&path)
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned());
                Workspace {
                    id: format!("grok:{path}"),
                    path,
                    name,
                    session_ids: Some(session_ids),
                }
            })
            .collect();
        workspaces.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(workspaces)
    }

    async fn fork(&self, _session: &SessionKey, _at_seq: i64) -> Result<SessionKey, EngineError> {
        Err(self.unsupported("fork"))
    }

    async fn session_cwd(&self, session: &SessionKey) -> Result<String, EngineError> {
        let stored = self.require_known(session)?;
        if stored.cwd.is_empty() {
            return Err(EngineError::UnknownSession(session.clone()));
        }
        Ok(stored.cwd)
    }

    async fn balance(&self) -> Result<Balance, EngineError> {
        Err(self.unsupported("balance"))
    }
}

struct PublishPlan {
    emit: Vec<Record>,
    seen: i64,
    bodies: HashMap<i64, u64>,
    revised_at: i64,
}

/// Decide which records a scan should publish.
///
/// New sequence numbers are new lines. The same sequence with a different
/// body is the reply still being written: the host replaces that line and
/// the phone rebuilds from the new history revision. Those replacements are
/// throttled unless this scan also has a new line, so the finished text is
/// not held back behind the interval.
fn plan_publish(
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

#[cfg(test)]
mod tests {
    use super::*;

    fn message(seq: i64, text: &str) -> Record {
        Record::message(
            seq,
            1,
            Some(1),
            RecordKind::AssistantMessage,
            text.to_string(),
        )
    }

    #[test]
    fn history_is_remembered_and_not_replayed() {
        let records = vec![message(1, "old")];
        let plan = plan_publish(&HashMap::new(), 0, 0, 1_000, &records, true);
        assert!(plan.emit.is_empty());
        assert_eq!(plan.seen, 1);
        let again = plan_publish(&plan.bodies, plan.seen, 0, 2_000, &records, false);
        assert!(again.emit.is_empty());
    }

    #[test]
    fn a_live_scan_emits_new_lines_and_a_grown_line() {
        let first = vec![message(1, "yo")];
        let opened = plan_publish(&HashMap::new(), 0, 0, 1_000, &first, false);
        assert_eq!(opened.emit.len(), 1);
        assert_eq!(opened.emit[0].text.as_deref(), Some("yo"));

        let grown = vec![message(1, "yo!")];
        let revised = plan_publish(&opened.bodies, opened.seen, 0, 1_100, &grown, false);
        assert_eq!(revised.emit.len(), 1);
        assert_eq!(revised.emit[0].text.as_deref(), Some("yo!"));

        let held = vec![message(1, "yo!!")];
        let throttled = plan_publish(
            &revised.bodies,
            revised.seen,
            revised.revised_at,
            1_200,
            &held,
            false,
        );
        assert!(throttled.emit.is_empty());

        let later = plan_publish(
            &throttled.bodies,
            throttled.seen,
            throttled.revised_at,
            1_200 + REVISE_INTERVAL_MS,
            &held,
            false,
        );
        assert_eq!(later.emit.len(), 1);
        assert_eq!(later.emit[0].text.as_deref(), Some("yo!!"));
    }

    #[test]
    fn a_new_line_flushes_a_grown_line_inside_the_interval() {
        let opened = plan_publish(&HashMap::new(), 0, 0, 1_000, &[message(1, "yo")], false);
        let grown = plan_publish(
            &opened.bodies,
            opened.seen,
            0,
            1_100,
            &[message(1, "yo!")],
            false,
        );
        let mut both = vec![message(1, "yo!!")];
        both.push(Record::message(
            2,
            1,
            Some(1),
            RecordKind::TurnEnd,
            "end".to_string(),
        ));
        let finished = plan_publish(
            &grown.bodies,
            grown.seen,
            grown.revised_at,
            1_150,
            &both,
            false,
        );
        assert_eq!(finished.emit.len(), 2);
        assert_eq!(finished.emit[0].text.as_deref(), Some("yo!!"));
        assert_eq!(finished.emit[1].kind, RecordKind::TurnEnd);
    }
}
