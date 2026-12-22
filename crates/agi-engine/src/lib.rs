//! What an engine adapter has to provide.
//!
//! The trait is deliberately small. Every method here is something a person does
//! to an agent — read its sessions, read a conversation, send a prompt, stop it,
//! answer it, choose a model or a permission level. Anything an engine can do
//! beyond that is reached through the engine's own escape hatch, not through this
//! interface: a trait that grows one method per product feature becomes a union
//! of three products rather than an abstraction over them.
//!
//! ### Events, not polling
//!
//! An adapter pushes [`EngineEvent`]s; the core never asks "what changed". That
//! is what makes the UI feel immediate on three engines with three different
//! update mechanisms (a WebSocket firehose, a JSON-RPC notification stream, a
//! file being appended to).

use agi_protocol::catalog::{
    ModelCatalog, ModelOption, PermissionCatalog, PermissionOption, ProviderGroup, ReasoningEffort,
};
use agi_protocol::domain::{
    ActivityEntry, Balance, DeliveredFile, FilePreview, FileSlice, FileStat, Interaction,
    ModelInfo, PermissionPreset, Record, Session, SessionKey, SessionStats, Workspace,
};
use agi_protocol::engine::{Capabilities, EngineId};
use async_trait::async_trait;
use serde_json::Value;

pub mod goal_plan;
pub mod process_presence;
pub mod usage;

pub use goal_plan::{Goal, GoalPlan, Plan, PlanStep};
pub use usage::UsageDays;

/// Whether a background job is still running or how it stopped.
///
/// The spellings are the ones DSH writes on `job/settled` (`completed`,
/// `killed`, `failed`) plus `running` for a job that has been registered and
/// not yet settled. A client that meets a status this build has not named
/// should treat it as failed rather than leave the row spinning.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum BackgroundTaskStatus {
    Running,
    Completed,
    Failed,
    Killed,
}

/// One background job a session has registered.
///
/// DSH records these beside the conversation, not as rows in it. The phone
/// asks for the list on its own, so the shape is the whole answer for one job:
/// identity, the human label, and how the job ended when it has.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BackgroundTask {
    pub id: String,
    pub kind: String,
    pub label: String,
    pub status: BackgroundTaskStatus,
    /// Epoch milliseconds.
    pub started_at: i64,
    /// Epoch milliseconds, once the job has settled.
    pub finished_at: Option<i64>,
    pub detail: Option<String>,
    pub exit_code: Option<i32>,
}

/// Something that happened in an engine.
#[derive(Debug, Clone)]
pub enum EngineEvent {
    /// A session appeared, or its summary changed.
    SessionUpdated(Session),
    /// A session is gone from this engine's list.
    SessionRemoved(SessionKey),
    /// One committed record.
    RecordAppended { session: SessionKey, record: Record },
    /// An agent is blocked on the operator.
    InteractionRequested(Interaction),
    /// An interaction was answered, here or elsewhere.
    InteractionResolved { id: String },
    /// The engine connected or disconnected.
    StatusChanged {
        connected: bool,
        detail: Option<String>,
    },
    /// Something to show that is not an error.
    Notice { level: String, message: String },
}

/// How an operator answered an interaction.
#[derive(Debug, Clone, Default)]
pub struct Answer {
    /// An approval outcome: `allowed-once` or `rejected`.
    pub outcome: Option<String>,
    /// A question batch: one entry per question.
    pub answers: Option<Vec<Value>>,
}

/// How DSH should deliver a prompt that carries a stable operation ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptMode {
    Queue,
    Steer,
}

impl PromptMode {
    /// The spelling DSH uses on `session/prompt`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queue => "queue",
            Self::Steer => "steer",
        }
    }
}

/// A prompt accepted by an engine under a caller-owned stable request ID.
///
/// `Ok(PromptAcceptance)` means the engine accepted the request. It does not
/// claim that a turn started, completed, or has a separately queryable turn ID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptAcceptance {
    pub request_id: String,
}

/// A configured thread snapshot or the settings requested for a new turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrozenPromptSettings {
    pub provider: String,
    pub model: String,
    /// `None` selects the requested model's declared default at dispatch.
    pub reasoning_effort: Option<String>,
    /// The engine's exact named permission profile identifier.
    pub permission: String,
    /// The engine's approval policy, in its native representation.
    pub approval_policy: Value,
}

/// The call configuration DSH records for the request carrying a prompt.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptTurnConfig {
    pub provider: Option<String>,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub permission: Option<String>,
}

/// A prompt found in the engine's durable journal under its stable request ID.
///
/// `request_id` remains the RPC idempotency key. `message_id` and `turn` are
/// separate engine identities established by journal order. `turn` is absent
/// when the journal has the message but no unambiguous open-turn boundary.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptTurnReceipt {
    pub request_id: String,
    pub message_id: String,
    pub turn: Option<u32>,
    pub turn_id: Option<String>,
    pub config: PromptTurnConfig,
    pub turn_ended: bool,
    pub end_reason: Option<String>,
}

/// A turn identity returned by an engine protocol that has no DSH journal.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptEngineTurnReceipt {
    pub request_id: String,
    /// Codex exposes the client-supplied message identifier in this protocol.
    pub message_id: String,
    pub turn_id: String,
    pub turn_ended: bool,
}

/// A successful journal lookup result.
///
/// `Unknown` means the requested correlation was not found in the engine's
/// authoritative readable window. It must not be interpreted as "not sent".
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum PromptTurnObservation {
    Observed { receipt: PromptTurnReceipt },
    Unknown { request_id: String },
}

/// Why an engine call failed.
#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    /// The engine is not attached right now.
    #[error("{engine} is not connected")]
    NotConnected { engine: EngineId },
    /// The engine cannot do this, and its capabilities said so.
    #[error("{engine} does not support {feature}")]
    Unsupported {
        engine: EngineId,
        feature: &'static str,
    },
    /// The engine reported a failure. The code is the engine's own.
    #[error("{code}: {message}")]
    Upstream {
        code: String,
        message: String,
        details: Option<Value>,
    },
    /// The session is not one this engine knows.
    #[error("unknown session {0}")]
    UnknownSession(SessionKey),
    /// The call did not finish in time.
    #[error("timed out: {0}")]
    Timeout(&'static str),
}

impl EngineError {
    /// A failure with no engine code of its own.
    pub fn upstream(message: impl Into<String>) -> Self {
        Self::Upstream {
            code: "REMOTE_ERROR".to_string(),
            message: message.into(),
            details: None,
        }
    }

    /// The code a client should branch on.
    pub fn code(&self) -> &str {
        match self {
            Self::NotConnected { .. } => "NOT_CONNECTED",
            Self::Unsupported { .. } => "UNSUPPORTED",
            Self::Upstream { code, .. } => code,
            Self::UnknownSession(_) => "UNKNOWN_SESSION",
            Self::Timeout(_) => "TIMEOUT",
        }
    }
}

/// One agent product, adapted to the shared model.
#[async_trait]
pub trait Engine: Send + Sync {
    /// Which product this is.
    fn id(&self) -> EngineId;

    /// What this adapter can do. The UI renders from this.
    fn capabilities(&self) -> Capabilities;

    /// Whether a prompt can be sent right now, and a one-line reason.
    fn status(&self) -> (bool, Option<String>);

    /// Whether this agent currently has a standing bridge to AGI Mizar.
    ///
    /// This is the lamp's answer, not the send gate: an agent whose bridge is
    /// healthy is one the operator can start a conversation with, even while no
    /// turn is running. DSH and Codex reuse [`Engine::status`]; Claude overrides
    /// it with the hook installation's health because its transcripts alone do
    /// not prove that AGI Mizar can observe or answer a turn.
    fn bridge_attached(&self) -> (bool, Option<String>) {
        self.status()
    }

    /// Whether one session is driven by this engine's AGI Mizar bridge.
    ///
    /// The default is the engine-level answer. Claude overrides it with the
    /// lifecycle marker its hooks write, so a global `PreToolUse` from an
    /// unrelated agent does not become a phone notification.
    fn session_bridged(&self, _session: &SessionKey) -> bool {
        self.bridge_attached().0
    }

    /// Every session this engine currently lists.
    async fn sessions(&self) -> Result<Vec<Session>, EngineError>;

    /// Sessions the engine keeps but no longer lists, for the historical
    /// dataset backfill.
    ///
    /// `sessions()` is the operator's live list: an archived conversation is
    /// deliberately absent from it. The default is empty because an adapter
    /// that has no archive cannot invent one; an adapter that does (Codex)
    /// overrides this with the same query it uses for the live list, asking for
    /// the archived side.
    async fn archived_sessions(&self) -> Result<Vec<Session>, EngineError> {
        Ok(Vec::new())
    }

    /// A page of records, newest last, at most `limit` of them.
    ///
    /// `before` pages backwards: only records with a smaller `seq`.
    async fn records(
        &self,
        session: &SessionKey,
        limit: usize,
        before: Option<i64>,
    ) -> Result<Vec<Record>, EngineError>;

    /// Send a prompt.
    async fn prompt(&self, session: &SessionKey, text: &str) -> Result<(), EngineError>;

    /// Add a message to a turn that is already running.
    ///
    /// Not every engine has a separate steer channel; the default reports the
    /// gap rather than silently starting a second turn.
    async fn steer(&self, _session: &SessionKey, _text: &str) -> Result<(), EngineError> {
        Err(self.unsupported("STEER_UNSUPPORTED"))
    }

    /// Stop the running turn.
    async fn cancel(&self, session: &SessionKey) -> Result<(), EngineError>;

    /// Compact this session's context using the engine's own mechanism.
    ///
    /// This is deliberately not a prompt shaped like `/compact`: DSH runs its
    /// compaction command, Claude Code runs its local slash command, and Codex
    /// asks its app server for a compaction thread. An engine that has no such
    /// mechanism reports `UNSUPPORTED`.
    async fn compact(&self, _session: &SessionKey) -> Result<(), EngineError> {
        Err(self.unsupported("COMPACT_UNSUPPORTED"))
    }

    /// Answer a pending interaction.
    async fn answer(&self, id: &str, answer: Answer) -> Result<(), EngineError>;

    /// Choose a model.
    async fn set_model(&self, session: &SessionKey, model: &str) -> Result<(), EngineError>;

    /// Choose a model and a reasoning level in one call.
    ///
    /// Engines that do not distinguish reasoning levels keep their old
    /// behaviour. DSH accepts both in `session/selectModel`.
    async fn set_model_with_effort(
        &self,
        session: &SessionKey,
        model: &str,
        _reasoning_effort: Option<&str>,
    ) -> Result<(), EngineError> {
        self.set_model(session, model).await
    }

    /// Choose a permission preset.
    async fn set_permission(&self, session: &SessionKey, preset: &str) -> Result<(), EngineError>;

    /// Drop whatever link the engine holds and let it try again.
    ///
    /// A default that refuses is the honest answer for an engine whose
    /// connection is a file on disk rather than a socket.
    async fn reconnect(&self) -> Result<(), EngineError> {
        Err(self.unsupported("RECONNECT_UNSUPPORTED"))
    }

    /// Whether this engine can carry an attachment into a prompt.
    ///
    /// The default is no: an engine that never implements this must not be
    /// handed a blob it will quietly drop.
    fn supports_attachments(&self) -> bool {
        false
    }

    /// Send a prompt with attachments.
    ///
    /// An engine that cannot carry a blob falls back to the text alone rather
    /// than refusing the turn: the operator typed something, and losing the
    /// words because a screenshot could not follow is the worse failure.
    async fn prompt_with(
        &self,
        session: &SessionKey,
        text: &str,
        attachments: &[agi_protocol::domain::PromptAttachment],
    ) -> Result<(), EngineError> {
        let _ = attachments;
        self.prompt(session, text).await
    }

    /// Send a prompt using a caller-owned stable operation ID.
    ///
    /// This is separate from [`Engine::prompt_with`] so an adapter that cannot
    /// carry a durable request ID refuses explicitly instead of generating a
    /// fresh one, which would make a safe retry start a second prompt.
    async fn prompt_with_operation_id(
        &self,
        _session: &SessionKey,
        _text: &str,
        _attachments: &[agi_protocol::domain::PromptAttachment],
        _mode: PromptMode,
        _operation_id: &str,
    ) -> Result<PromptAcceptance, EngineError> {
        Err(self.unsupported("STABLE_OPERATION_ID"))
    }

    /// Read the authoritative settings of a session eligible for an exact prompt.
    async fn read_frozen_settings(
        &self,
        _session: &SessionKey,
    ) -> Result<FrozenPromptSettings, EngineError> {
        Err(self.unsupported("FROZEN_PROMPT_SETTINGS"))
    }

    /// Apply a complete settings selection to an idle native session and
    /// return its verified configuration. The selection carries the current
    /// approval policy and may omit effort to select the model's default.
    async fn apply_frozen_settings(
        &self,
        _session: &SessionKey,
        _settings: &FrozenPromptSettings,
    ) -> Result<FrozenPromptSettings, EngineError> {
        Err(self.unsupported("FROZEN_SETTINGS_APPLY"))
    }

    /// Submit content and settings together to start a new engine turn.
    /// The returned receipt carries the independent engine-issued turn identity.
    /// An uncertain submission must be queried by its original operation ID.
    async fn prompt_with_frozen_settings(
        &self,
        _session: &SessionKey,
        _text: &str,
        _attachments: &[agi_protocol::domain::PromptAttachment],
        _mode: PromptMode,
        _operation_id: &str,
        _settings: &FrozenPromptSettings,
    ) -> Result<PromptEngineTurnReceipt, EngineError> {
        Err(self.unsupported("FROZEN_PROMPT_SETTINGS"))
    }

    /// Look for the durable message, turn, and effective request configuration
    /// associated with a previously accepted stable request ID.
    async fn prompt_turn_observation(
        &self,
        _session: &SessionKey,
        _request_id: &str,
    ) -> Result<PromptTurnObservation, EngineError> {
        Err(self.unsupported("PROMPT_TURN_RECEIPT"))
    }

    /// Return a protocol-issued turn ID that is separate from the request ID.
    ///
    /// DSH's numeric journal turn uses [`Engine::prompt_turn_observation`].
    /// Adapters whose protocol returns an opaque turn ID use this lookup.
    async fn prompt_engine_turn_receipt(
        &self,
        _session: &SessionKey,
        _request_id: &str,
    ) -> Result<Option<PromptEngineTurnReceipt>, EngineError> {
        Err(self.unsupported("PROMPT_ENGINE_TURN_RECEIPT"))
    }

    /// Rewrite a draft with a single model call.
    ///
    /// This is a one-shot completion, not a turn: it must not start one, must
    /// not append to the session log, and must not disturb a turn that is
    /// already running. The `session` names the engine (and its credentials and
    /// provider list) the call is scoped to; nothing is recorded for it, so
    /// calling this twice on the same draft costs two calls and changes nothing
    /// a client could read back. The answer is the rewritten text itself, not a
    /// JSON envelope.
    ///
    /// The default refuses: an adapter with no model service of its own has no
    /// model to spend, and pretending otherwise would spend the operator's
    /// account in a product it did not choose.
    async fn enhance(
        &self,
        _session: &SessionKey,
        _provider: &str,
        _model: &str,
        _system: &str,
        _draft: &str,
        _max_tokens: u32,
    ) -> Result<String, EngineError> {
        Err(self.unsupported("ENHANCE_UNSUPPORTED"))
    }

    /// The engine's event stream. One receiver per subscriber.
    fn subscribe(&self) -> tokio::sync::broadcast::Receiver<EngineEvent>;

    // ---- capabilities below are optional ----
    //
    // Each has a default that reports the gap rather than pretending. An adapter
    // implements the ones its product can actually do, and the capability flags
    // it reports are what the UI draws from.

    /// What the running turn is doing, oldest first.
    async fn activity(
        &self,
        _session: &SessionKey,
        _limit: usize,
    ) -> Result<Vec<ActivityEntry>, EngineError> {
        Err(self.unsupported("activity"))
    }

    /// What this session has cost so far.
    async fn stats(&self, _session: &SessionKey) -> Result<SessionStats, EngineError> {
        Err(self.unsupported("stats"))
    }

    /// The usage frame a phone's details panel draws, when the engine keeps the
    /// projections behind it.
    ///
    /// An empty frame rather than an error, because every field is optional: an
    /// engine with no projection model still lets the host answer with the
    /// title and context it derived itself, and the app merges what it gets.
    async fn usage(
        &self,
        _session: &SessionKey,
    ) -> Result<agi_protocol::usage::SessionUsage, EngineError> {
        Ok(agi_protocol::usage::SessionUsage::default())
    }

    /// The goal and todo list this session is working through.
    ///
    /// The default is an empty plan rather than an error, for the same reason
    /// [`Engine::usage`] is: an adapter with no projection model still lets the
    /// phone draw the rest of the session page, and "this engine has no goals"
    /// is not a failure the client should show. DSH is the only product with
    /// these projections today.
    async fn goal_plan(&self, _session: &SessionKey) -> Result<GoalPlan, EngineError> {
        Ok(GoalPlan::default())
    }

    /// Background jobs this session has registered, running ones first.
    ///
    /// The default is an empty list rather than an error, for the same reason
    /// [`Engine::goal_plan`] is: an adapter with no job log still lets the
    /// phone draw the rest of the session page. DSH is the only product that
    /// records these jobs today.
    async fn background_tasks(
        &self,
        _session: &SessionKey,
    ) -> Result<Vec<BackgroundTask>, EngineError> {
        Ok(Vec::new())
    }

    /// Files the model said it produced.
    async fn deliverables(&self, _session: &SessionKey) -> Result<Vec<DeliveredFile>, EngineError> {
        Err(self.unsupported("deliverables"))
    }

    /// What each turn of a session cost, when the engine can say.
    ///
    /// The conversation's per-turn footer is the one place a figure was never
    /// available: the day charts are folded from the same records, so an
    /// adapter that can answer `usage_history` can usually answer this too.
    /// An engine that cannot returns an empty map rather than an error -- a
    /// missing footer is a smaller failure than a conversation that will not
    /// open.
    async fn turn_usage(
        &self,
        _session: &SessionKey,
    ) -> Result<std::collections::HashMap<u32, u64>, EngineError> {
        Ok(std::collections::HashMap::new())
    }

    /// Every day of work this engine can account for, oldest first.
    ///
    /// The home page's charts are one graph across three products, so each
    /// adapter answers with days it folded itself: only the adapter knows where
    /// its own usage records live. Days with no activity are absent rather than
    /// zero, because the window draws a 365-day heatmap and a day that never
    /// happened is not a quiet day.
    async fn usage_history(&self) -> Result<Vec<agi_protocol::api::UsageDay>, EngineError> {
        Err(self.unsupported("USAGE_UNSUPPORTED"))
    }

    /// Every model this engine offers.
    async fn models(&self) -> Result<Vec<ModelInfo>, EngineError> {
        Err(self.unsupported("models"))
    }

    /// Every permission preset this engine offers.
    async fn permissions(&self) -> Result<Vec<PermissionPreset>, EngineError> {
        Err(self.unsupported("permissions"))
    }

    /// Start a new session in a directory.
    async fn create(&self, _cwd: Option<&str>) -> Result<SessionKey, EngineError> {
        Err(self.unsupported("create"))
    }

    /// Start a new session under a caller-owned stable identity.
    ///
    /// An adapter must either return a session with exactly `session_id` or
    /// fail. Retrying the same identity may resume that session, but it must
    /// never accept a replacement minted by the engine.
    async fn create_with_session_id(
        &self,
        _cwd: Option<&str>,
        _session_id: &str,
    ) -> Result<SessionKey, EngineError> {
        Err(self.unsupported("create_with_session_id"))
    }

    /// Give a session a name.
    async fn rename(&self, _session: &SessionKey, _title: &str) -> Result<(), EngineError> {
        Err(self.unsupported("rename"))
    }

    /// Hide a session without deleting it.
    async fn archive(
        &self,
        _session: &SessionKey,
        _stop_activity: bool,
    ) -> Result<(), EngineError> {
        Err(self.unsupported("archive"))
    }

    /// The host's own workspace grouping.
    async fn workspaces(&self) -> Result<Vec<Workspace>, EngineError> {
        Err(self.unsupported("workspaces"))
    }

    /// What the provider account is worth.
    async fn balance(&self) -> Result<Balance, EngineError> {
        Err(self.unsupported("balance"))
    }

    /// Read a file a session delivered.
    ///
    /// Implemented here rather than per adapter, because "a file inside the
    /// session's directory" is the same question for all three products: they
    /// all report a working directory, and none of them needs its own answer.
    /// The fence is the point — a path outside the directory, or one that
    /// resolves outside it through a symlink, is refused, not served.
    async fn read_file(
        &self,
        session: &SessionKey,
        path: &str,
    ) -> Result<FilePreview, EngineError> {
        let cwd = self.session_cwd(session).await.map_err(refused_cwd)?;
        read_within(std::path::Path::new(&cwd), path)
    }

    /// What a path is, as the phone's preview page asks before reading.
    async fn file_stat(&self, session: &SessionKey, path: &str) -> Result<FileStat, EngineError> {
        let cwd = self.session_cwd(session).await.map_err(refused_cwd)?;
        stat_within(std::path::Path::new(&cwd), path)
    }

    /// One slice of a file, for a client that reads it a chunk at a time.
    async fn file_slice(
        &self,
        session: &SessionKey,
        path: &str,
        offset: u64,
        length: u64,
    ) -> Result<FileSlice, EngineError> {
        let cwd = self.session_cwd(session).await.map_err(refused_cwd)?;
        slice_within(std::path::Path::new(&cwd), path, offset, length)
    }

    /// Fork a session at a completed turn boundary.
    async fn fork(&self, _session: &SessionKey, _at_seq: i64) -> Result<SessionKey, EngineError> {
        Err(self.unsupported("fork"))
    }

    /// The model catalog a phone's picker draws.
    ///
    /// An engine that only knows its models by name still gives the app
    /// something to render; one that has a real catalog overrides this.
    async fn model_catalog(&self) -> Result<ModelCatalog, EngineError> {
        let models = self.models().await?;
        let mut providers: Vec<ProviderGroup> = Vec::new();
        for model in models {
            let provider = model
                .provider
                .clone()
                .unwrap_or_else(|| self.id().as_str().to_string());
            let group = match providers.iter_mut().find(|group| group.id == provider) {
                Some(group) => group,
                None => {
                    providers.push(ProviderGroup {
                        id: provider.clone(),
                        name: provider.clone(),
                        models: Vec::new(),
                    });
                    providers.last_mut().expect("just pushed")
                }
            };
            group.models.push(ModelOption {
                id: model.id,
                name: model.label,
                description: None,
                efforts: model
                    .reasoning
                    .into_iter()
                    .map(|effort| ReasoningEffort {
                        name: effort.clone(),
                        id: effort,
                        description: None,
                    })
                    .collect(),
                default_effort: None,
            });
        }
        Ok(ModelCatalog {
            default: None,
            providers,
            failures: Vec::new(),
        })
    }

    /// The permission catalog a phone's picker draws.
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

    /// The working directory a session's file reads are fenced to.
    async fn session_cwd(&self, session: &SessionKey) -> Result<String, EngineError> {
        self.sessions()
            .await?
            .into_iter()
            .find(|candidate| candidate.key == *session)
            .and_then(|candidate| candidate.cwd)
            .ok_or_else(|| EngineError::UnknownSession(session.clone()))
    }

    /// The failure for a capability this adapter does not have.
    fn unsupported(&self, feature: &'static str) -> EngineError {
        EngineError::Unsupported {
            engine: self.id(),
            feature,
        }
    }
}

/// The refusal for a path the fence does not allow.
fn forbidden(path: &str, reason: String) -> EngineError {
    EngineError::Upstream {
        code: "FILE_FORBIDDEN".to_string(),
        message: format!("{path}: {reason}"),
        details: None,
    }
}

/// Resolve `.` and `..` without touching the filesystem.
///
/// `canonicalize` cannot answer "is this inside" for a path that does not exist,
/// and the answer should not depend on whether the file is there: a fence that
/// only holds for existing files is not a fence.
fn lexical_normalize(path: &std::path::Path) -> std::path::PathBuf {
    use std::path::Component;

    let mut out = std::path::PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// How much of a file a preview may carry.
pub const PREVIEW_LIMIT: u64 = 256 * 1024;

/// The largest file the phone may read.
pub const MAX_FILE_BYTES: u64 = 32 * 1024 * 1024;

/// The largest slice one `file.read` may ask for: 256 KiB of bytes is 341 KiB of
/// base64, which still fits one frame beside its envelope.
pub const MAX_SLICE_BYTES: u64 = 256 * 1024;

/// Read a file, refusing anything outside `cwd`.
///
/// `canonicalize` on both sides is what makes the fence real: a symlink inside
/// the directory that points outside it resolves to a path that no longer
/// starts with the directory, and is refused. Comparing the strings as written
/// would let `../` and symlinks through.
pub fn read_within(cwd: &std::path::Path, path: &str) -> Result<FilePreview, EngineError> {
    use std::io::Read;

    let resolved = resolve_within(cwd, path)?;
    let metadata = std::fs::metadata(&resolved).map_err(|error| unknown(path, &error))?;
    let name = file_name(&resolved, path);

    let mut buffer = Vec::new();
    std::fs::File::open(&resolved)
        .and_then(|file| file.take(PREVIEW_LIMIT + 1).read_to_end(&mut buffer))
        .map_err(|error| unknown(path, &error))?;
    let truncated = buffer.len() as u64 > PREVIEW_LIMIT;
    buffer.truncate(PREVIEW_LIMIT as usize);

    Ok(FilePreview {
        path: path.to_string(),
        name,
        size: metadata.len(),
        // Binary is not an error: it is a file a window cannot draw as text.
        text: String::from_utf8(buffer).ok(),
        truncated,
    })
}

/// Resolve a path inside `cwd`, refusing anything outside it.
///
/// The root is canonicalised first and the candidate is built *from it*, so a
/// lexical comparison is meaningful: on macOS `/var` is a symlink to
/// `/private/var`, and joining the raw cwd would compare two spellings of the
/// same directory and call every file outside. On Windows the platform seam
/// strips the `\\?\` prefix that `std::fs::canonicalize` adds and names a
/// prefix a component, so two spellings of one directory compare correctly.
fn resolve_within(cwd: &std::path::Path, path: &str) -> Result<std::path::PathBuf, EngineError> {
    let root = agi_platform::canonicalize(cwd).map_err(|error| {
        forbidden(
            cwd.display().to_string().as_str(),
            format!("the session's working directory cannot be resolved ({error})"),
        )
    })?;
    let candidate = if std::path::Path::new(path).is_absolute() {
        std::path::PathBuf::from(path)
    } else {
        root.join(path)
    };

    // Two checks, in this order. The lexical one answers "does this path even
    // point inside" for a file that may not exist, so a `../` is refused as a
    // fence violation rather than as a missing file. The canonical one is what
    // catches a symlink inside the directory that resolves outside it.
    //
    // The written form of the root counts too: a working directory recorded as
    // `/tmp/proj` and a canonical root of `/private/tmp/proj` are the same
    // directory, and an absolute path the model wrote in the first spelling is
    // not an escape. `path_is_under` compares case-insensitively on Windows,
    // where `C:\Project` and `c:\project` are one directory.
    let written_root = lexical_normalize(cwd);
    let lexical = lexical_normalize(&candidate);
    if !agi_platform::path_is_under(&root, &lexical)
        && !agi_platform::path_is_under(&written_root, &lexical)
    {
        return Err(forbidden(
            path,
            "it is outside the session's directory".to_string(),
        ));
    }
    let resolved = agi_platform::canonicalize(&candidate).map_err(|error| unknown(path, &error))?;
    if !agi_platform::path_is_under(&root, &resolved) {
        return Err(forbidden(
            path,
            "it is outside the session's directory".to_string(),
        ));
    }
    let metadata = std::fs::metadata(&resolved).map_err(|error| unknown(path, &error))?;
    if !metadata.is_file() {
        return Err(forbidden(path, "it is not a regular file".to_string()));
    }
    // A preview is a read of whatever the model pointed at, and "whatever" must
    // not include the operator's credentials because a sentence in a summary
    // asked for them.
    if denied_name(&file_name(&resolved, path)) {
        return Err(forbidden(path, "this name is not readable".to_string()));
    }
    Ok(resolved)
}

/// The refusal for a session whose files cannot be read at all.
fn refused_cwd(_error: EngineError) -> EngineError {
    EngineError::Upstream {
        code: "FILE_FORBIDDEN".to_string(),
        message: "this session has no working directory to read from".to_string(),
        details: None,
    }
}

/// The file's own name, falling back to the path as written.
fn file_name(resolved: &std::path::Path, path: &str) -> String {
    resolved
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| path.to_string())
}

/// A file that is not there — or is there and cannot be opened.
fn unknown(path: &str, error: &std::io::Error) -> EngineError {
    EngineError::Upstream {
        code: "FILE_UNKNOWN".to_string(),
        message: format!("{path}: {error}"),
        details: None,
    }
}

/// A file beyond what the phone may read in one go.
fn too_large(path: &str, size: u64) -> EngineError {
    EngineError::Upstream {
        code: "FILE_TOO_LARGE".to_string(),
        message: format!("{path} is {size} bytes; the preview ceiling is {MAX_FILE_BYTES}"),
        details: None,
    }
}

/// Names refused even inside the workspace.
///
/// Deliberately short and about credentials only.
fn denied_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    const EXACT: [&str; 12] = [
        ".netrc",
        ".npmrc",
        ".pypirc",
        ".git-credentials",
        "id_rsa",
        "id_dsa",
        "id_ecdsa",
        "id_ed25519",
        "id_rsa.pub",
        "id_dsa.pub",
        "id_ecdsa.pub",
        "id_ed25519.pub",
    ];
    if EXACT.contains(&lower.as_str()) {
        return true;
    }
    if lower == ".env" || lower.starts_with(".env.") {
        return true;
    }
    [".pem", ".key", ".p12", ".pfx", ".mobileprovision"]
        .iter()
        .any(|extension| lower.ends_with(extension))
}

/// The media type this host associates with a name, and whether the phone has a
/// viewer for it.
fn media_type(name: &str) -> (&'static str, bool) {
    let extension = name
        .rsplit_once('.')
        .map(|(_, tail)| tail.to_ascii_lowercase())
        .unwrap_or_default();
    match extension.as_str() {
        "md" | "markdown" => ("text/markdown", true),
        "pdf" => ("application/pdf", true),
        "docx" => (
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
            true,
        ),
        "txt" => ("text/plain", false),
        _ => ("application/octet-stream", false),
    }
}

/// A file's facts, refused by the same fence as a read.
pub fn stat_within(cwd: &std::path::Path, path: &str) -> Result<FileStat, EngineError> {
    let resolved = resolve_within(cwd, path)?;
    let metadata = std::fs::metadata(&resolved).map_err(|error| unknown(path, &error))?;
    if metadata.len() > MAX_FILE_BYTES {
        return Err(too_large(path, metadata.len()));
    }
    let name = file_name(&resolved, path);
    let (media, previewable) = media_type(&name);
    let modified_at = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|since| since.as_millis() as i64)
        .unwrap_or(0);
    Ok(FileStat {
        path: path.to_string(),
        name,
        byte_size: metadata.len(),
        modified_at,
        media_type: media.to_string(),
        previewable,
    })
}

/// One slice of a file, read without keeping state between calls.
pub fn slice_within(
    cwd: &std::path::Path,
    path: &str,
    offset: u64,
    length: u64,
) -> Result<FileSlice, EngineError> {
    use std::io::{Read, Seek, SeekFrom};

    let resolved = resolve_within(cwd, path)?;
    let size = std::fs::metadata(&resolved)
        .map_err(|error| unknown(path, &error))?
        .len();
    if size > MAX_FILE_BYTES {
        return Err(too_large(path, size));
    }
    if offset > size {
        return Err(EngineError::Upstream {
            code: "FILE_SLICE_INVALID".to_string(),
            message: format!("offset {offset} is past the end of {path} ({size} bytes)"),
            details: None,
        });
    }

    let wanted = length.clamp(1, MAX_SLICE_BYTES).min(size - offset);
    let mut buffer = vec![0u8; wanted as usize];
    let mut file = std::fs::File::open(&resolved).map_err(|error| unknown(path, &error))?;
    file.seek(SeekFrom::Start(offset))
        .map_err(|error| unknown(path, &error))?;
    let mut read = 0;
    while read < buffer.len() {
        match file.read(&mut buffer[read..]) {
            Ok(0) => break,
            Ok(count) => read += count,
            Err(error) => return Err(unknown(path, &error)),
        }
    }
    buffer.truncate(read);

    Ok(FileSlice {
        offset,
        length: read as u64,
        byte_size: size,
        data: buffer,
        eof: offset + read as u64 >= size,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_file_inside_the_directory() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "hello").unwrap();
        let preview = read_within(dir.path(), "a.txt").unwrap();
        assert_eq!(preview.text.as_deref(), Some("hello"));
        assert_eq!(preview.name, "a.txt");
        assert!(!preview.truncated);
    }

    #[test]
    fn refuses_a_path_that_climbs_out() {
        let dir = tempfile::tempdir().unwrap();
        let error = read_within(dir.path(), "../outside.txt").unwrap_err();
        assert_eq!(error.code(), "FILE_FORBIDDEN");
    }

    #[test]
    fn refuses_an_absolute_path_outside() {
        let dir = tempfile::tempdir().unwrap();
        let error = read_within(dir.path(), "/etc/hosts").unwrap_err();
        assert_eq!(error.code(), "FILE_FORBIDDEN");
    }

    #[cfg(windows)]
    #[test]
    fn a_differently_cased_path_inside_the_directory_is_allowed() {
        // Windows paths compare case-insensitively: a session whose working
        // directory was recorded as `C:\Project` must not fence out a file the
        // tool wrote as `c:\project\a.txt`. The old string comparison called that
        // spelling an escape.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "hi").unwrap();
        let as_written_elsewhere = dir.path().join("a.txt").to_string_lossy().to_uppercase();
        let preview = read_within(dir.path(), &as_written_elsewhere).unwrap();
        assert_eq!(preview.text.as_deref(), Some("hi"));
    }

    #[cfg(windows)]
    #[test]
    fn a_differently_cased_sibling_is_still_refused() {
        // Case-insensitivity must not turn a shared prefix into containment:
        // `C:\...\project-other` is not inside `C:\...\project`.
        let parent = tempfile::tempdir().unwrap();
        let dir = parent.path().join("project");
        std::fs::create_dir(&dir).unwrap();
        let other = parent.path().join("project-other");
        std::fs::create_dir(&other).unwrap();
        std::fs::write(other.join("secret.txt"), "secret").unwrap();
        let outside = other.join("secret.txt").to_string_lossy().to_uppercase();
        let error = read_within(&dir, &outside).unwrap_err();
        assert_eq!(error.code(), "FILE_FORBIDDEN");
    }

    #[test]
    fn a_binary_file_has_no_text_but_still_answers() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("blob.bin"), [0xff, 0xfe, 0x00, 0x01]).unwrap();
        let preview = read_within(dir.path(), "blob.bin").unwrap();
        assert!(preview.text.is_none());
        assert_eq!(preview.size, 4);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_that_points_out_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.txt"), "nope").unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("secret.txt"),
            dir.path().join("link.txt"),
        )
        .unwrap();
        let error = read_within(dir.path(), "link.txt").unwrap_err();
        assert_eq!(error.code(), "FILE_FORBIDDEN");
    }

    #[test]
    fn credentials_inside_the_workspace_are_refused_too() {
        let dir = tempfile::tempdir().unwrap();
        for name in [".env", ".env.local", "server.pem", "id_ed25519", ".npmrc"] {
            std::fs::write(dir.path().join(name), "secret").unwrap();
            let error = read_within(dir.path(), name).unwrap_err();
            assert_eq!(error.code(), "FILE_FORBIDDEN", "{name} should be refused");
            let error = stat_within(dir.path(), name).unwrap_err();
            assert_eq!(error.code(), "FILE_FORBIDDEN", "{name} should be refused");
        }
        // A file that merely contains the word is nobody's credential.
        std::fs::write(dir.path().join("environment.md"), "notes").unwrap();
        assert!(read_within(dir.path(), "environment.md").is_ok());
    }

    #[test]
    fn stat_names_the_type_and_the_time() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("report.md"), "# hi").unwrap();
        let stat = stat_within(dir.path(), "report.md").unwrap();
        assert_eq!(stat.name, "report.md");
        assert_eq!(stat.byte_size, 4);
        assert_eq!(stat.media_type, "text/markdown");
        assert!(stat.previewable);
        assert!(stat.modified_at > 0);

        std::fs::write(dir.path().join("blob.bin"), [0u8; 4]).unwrap();
        let unknown_type = stat_within(dir.path(), "blob.bin").unwrap();
        assert_eq!(unknown_type.media_type, "application/octet-stream");
        assert!(!unknown_type.previewable);
    }

    #[test]
    fn a_file_is_read_in_slices_that_end_where_it_does() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), b"0123456789").unwrap();

        let first = slice_within(dir.path(), "a.txt", 0, 4).unwrap();
        assert_eq!(first.data, b"0123");
        assert_eq!(first.length, 4);
        assert_eq!(first.byte_size, 10);
        assert!(!first.eof);

        let rest = slice_within(dir.path(), "a.txt", 4, 100).unwrap();
        assert_eq!(rest.data, b"456789");
        assert!(rest.eof);

        // The end of a file is a zero-length slice that says so, not an error.
        let end = slice_within(dir.path(), "a.txt", 10, 4).unwrap();
        assert_eq!(end.length, 0);
        assert!(end.eof);

        // Past the end is a mistake the caller should see.
        let error = slice_within(dir.path(), "a.txt", 11, 4).unwrap_err();
        assert_eq!(error.code(), "FILE_SLICE_INVALID");
    }

    #[test]
    fn a_file_that_is_not_there_is_unknown_rather_than_forbidden() {
        let dir = tempfile::tempdir().unwrap();
        let error = stat_within(dir.path(), "missing.md").unwrap_err();
        assert_eq!(error.code(), "FILE_UNKNOWN");
    }

    #[test]
    fn the_credential_list_is_case_insensitive() {
        let dir = tempfile::tempdir().unwrap();
        for name in [".ENV", "SERVER.PEM", "Id_RSA"] {
            std::fs::write(dir.path().join(name), "secret").unwrap();
            assert_eq!(
                read_within(dir.path(), name).unwrap_err().code(),
                "FILE_FORBIDDEN",
                "{name} should be refused"
            );
        }
    }

    #[test]
    fn a_file_beyond_the_ceiling_is_refused_before_it_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("huge.bin");
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(MAX_FILE_BYTES + 1).unwrap();
        drop(file);
        // A stat is the first thing the app asks; answering it with the size and
        // then failing the first slice costs a round trip and a progress bar
        // that never moves.
        assert_eq!(
            stat_within(dir.path(), "huge.bin").unwrap_err().code(),
            "FILE_TOO_LARGE"
        );
        assert_eq!(
            slice_within(dir.path(), "huge.bin", 0, 16)
                .unwrap_err()
                .code(),
            "FILE_TOO_LARGE"
        );
    }

    #[test]
    fn an_empty_file_is_one_empty_slice_that_says_it_ended() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("empty.txt"), []).unwrap();
        let slice = slice_within(dir.path(), "empty.txt", 0, 16).unwrap();
        assert_eq!(slice.length, 0);
        assert!(slice.data.is_empty());
        assert!(slice.eof);
    }

    #[test]
    fn a_working_directory_reached_through_a_symlink_still_reads() {
        // `/tmp` is `/private/tmp` on macOS, and a session recorded with either
        // spelling must not turn its own files into escapes.
        let real = tempfile::tempdir().unwrap();
        std::fs::write(real.path().join("a.txt"), "hi").unwrap();
        #[cfg(target_os = "macos")]
        let link = std::path::PathBuf::from("/tmp")
            .join(format!("agi-engine-link-{}", std::process::id()));
        #[cfg(not(target_os = "macos"))]
        let link = real.path().join("nested-link");
        #[cfg(target_os = "macos")]
        {
            let _ = std::fs::remove_file(&link);
            std::os::unix::fs::symlink(real.path(), &link).unwrap();
        }
        let preview = read_within(&link, "a.txt");
        #[cfg(target_os = "macos")]
        let _ = std::fs::remove_file(&link);
        if cfg!(target_os = "macos") {
            assert_eq!(preview.unwrap().text.as_deref(), Some("hi"));
        }
    }
}
