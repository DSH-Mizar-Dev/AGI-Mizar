//! One computer, three agents, and a phone that asked for one of them.
//!
//! The reported shape: a phone connected for DSH listed DSH's five workspaces
//! and, under them, two folders that belong to Codex — drawn as empty headings,
//! because the sessions in them had been filtered out and the folders had not.
//! `workspace.list` merged all three adapters while `session.list` honoured the
//! scope, so one screen was built from two different answers.
//!
//! These tests put three fake engines behind a real server, a real pairing and a
//! real WebSocket, and check what each kind of connection can see. Nothing is
//! mocked on the transport: the failures this guards against were in the frames,
//! not in the adapters.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agi_core::Core;
use agi_engine::{
    Engine, EngineEvent, FrozenPromptSettings, PromptAcceptance, PromptEngineTurnReceipt,
    PromptMode, PromptTurnConfig, PromptTurnObservation, PromptTurnReceipt,
};
use agi_mizar::{DeviceStore, MizarServer};
use agi_protocol::api::{ModelUsage, UsageDay};
use agi_protocol::catalog::{
    ModelCatalog, ModelOption, PermissionCatalog, PermissionOption, ProviderGroup, ReasoningEffort,
};
use agi_protocol::domain::{
    ContextPressure, Interaction, Record, RecordKind, Session, SessionKey, Workspace,
};
use agi_protocol::engine::{Capabilities, EngineId};
use agi_protocol::settings::SessionSettingsConfiguration;
use agi_protocol::usage::{ModelPair, ModelSelection, SessionUsage};
use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::broadcast;
use tokio_tungstenite::{connect_async, tungstenite::Message};

/// One agent that answers from memory.
///
/// It has sessions and one workspace, which is all the phone-facing methods
/// under test read. Everything else is the trait's own refusal, so a test that
/// starts depending on a real adapter's behaviour fails instead of quietly
/// passing.
struct Fake {
    id: EngineId,
    workspace: Workspace,
    sessions: Vec<Session>,
    /// The transcript every session has: three assistant messages, seq 1..3.
    ///
    /// Small on purpose. It is enough to prove a delta read returns only what is
    /// newer than the position the phone named, which is the difference between
    /// an incremental sync costing one record and costing a whole page.
    records: Vec<Record>,
    events: broadcast::Sender<EngineEvent>,
    connected: AtomicBool,
    status_detail: Mutex<Option<String>>,
    create_calls: AtomicUsize,
    workspace_calls: AtomicUsize,
    workspace_fails: std::sync::atomic::AtomicBool,
    /// Every `create_with_session_id` entry, including adapters that refuse it.
    create_with_session_id_calls: AtomicUsize,
    /// Makes a planned create answer with a different engine identity.
    create_identity_mismatch: std::sync::atomic::AtomicBool,
    prompt_calls: AtomicUsize,
    model_set_calls: AtomicUsize,
    permission_set_calls: AtomicUsize,
    settings: Mutex<SessionSettingsConfiguration>,
    prompt_receipt: Mutex<Option<PromptTurnReceipt>>,
    engine_prompt_receipt: Mutex<Option<PromptEngineTurnReceipt>>,
    frozen_prompt: Mutex<Option<FrozenPromptSettings>>,
    frozen_settings_unknown: std::sync::atomic::AtomicBool,
    /// Makes the CLI frozen boundary refuse this session, the way a Claude
    /// Desktop transcript or a missing session model does.
    frozen_unavailable: std::sync::atomic::AtomicBool,
    /// Makes one frozen submission return a Claude ambiguous-outcome code after
    /// recording that the prompt was attempted.
    frozen_prompt_ambiguous: std::sync::atomic::AtomicBool,
}

impl Fake {
    fn new(id: EngineId) -> Arc<Self> {
        let (events, _) = broadcast::channel(16);
        let id_text = id.as_str();
        let workspace = Workspace {
            id: format!("ws-{id_text}"),
            path: format!("/tmp/{id_text}-project"),
            name: Some(format!("{id_text} project")),
            session_ids: Some(vec![format!("{id_text}:session-1")]),
        };
        let mut session = Session::bare(SessionKey::new(id, "session-1"), 1_700_000_000_000);
        session.cwd = Some(workspace.path.clone());
        session.title = Some(format!("{id_text} conversation"));
        session.turns = 1;
        // The two fields `session.list` now carries so the phone does not have
        // to ask `session.stats` once per row to draw the model and the context
        // ring. Values are recognisable rather than realistic.
        session.model = Some(format!("{id_text}-model"));
        session.context = Some(ContextPressure {
            window: 128_000,
            used: 32_000,
            percent: 25.0,
        });
        let records = (1..=3)
            .map(|seq| Record {
                seq,
                time: seq * 1_000,
                turn: Some(1),
                step: Some(1),
                kind: RecordKind::AssistantMessage,
                text: Some(format!("answer {seq}")),
                tool: None,
            })
            .collect();
        Arc::new(Self {
            id,
            workspace,
            sessions: vec![session],
            records,
            events,
            connected: AtomicBool::new(true),
            status_detail: Mutex::new(None),
            create_calls: AtomicUsize::new(0),
            workspace_calls: AtomicUsize::new(0),
            workspace_fails: std::sync::atomic::AtomicBool::new(false),
            create_with_session_id_calls: AtomicUsize::new(0),
            create_identity_mismatch: std::sync::atomic::AtomicBool::new(false),
            prompt_calls: AtomicUsize::new(0),
            model_set_calls: AtomicUsize::new(0),
            permission_set_calls: AtomicUsize::new(0),
            settings: Mutex::new(SessionSettingsConfiguration {
                model: Some(ModelSelection {
                    provider: format!("{id_text}-provider"),
                    model: format!("{id_text}-model"),
                    reasoning_effort: Some("medium".to_string()),
                }),
                permission_preset: Some(format!("{id_text}-permission")),
            }),
            prompt_receipt: Mutex::new(None),
            engine_prompt_receipt: Mutex::new(None),
            frozen_prompt: Mutex::new(None),
            frozen_settings_unknown: std::sync::atomic::AtomicBool::new(false),
            frozen_unavailable: std::sync::atomic::AtomicBool::new(false),
            frozen_prompt_ambiguous: std::sync::atomic::AtomicBool::new(false),
        })
    }

    /// Raise an approval the phone has to answer.
    fn ask(&self, interaction: Interaction) {
        // A full channel is a test bug, not a runtime condition.
        self.events
            .send(EngineEvent::InteractionRequested(interaction))
            .ok();
    }

    /// Tell the kernel a turn happened, the way an adapter does.
    fn record(&self, seq: i64, turn: u32, kind: RecordKind, text: Option<&str>) {
        self.events
            .send(EngineEvent::RecordAppended {
                session: SessionKey::new(self.id, "session-1"),
                record: Record {
                    seq,
                    time: seq * 1_000,
                    turn: Some(turn),
                    step: None,
                    kind,
                    text: text.map(str::to_string),
                    tool: None,
                },
            })
            .ok();
    }

    fn set_running(&self, running: bool) {
        let mut session = self.sessions[0].clone();
        session.running = running;
        self.events.send(EngineEvent::SessionUpdated(session)).ok();
    }

    fn set_connected_silently(&self, connected: bool, detail: Option<&str>) {
        *self
            .status_detail
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = detail.map(str::to_string);
        self.connected.store(connected, Ordering::SeqCst);
    }

    fn publish_status(&self, connected: bool, detail: &str) {
        self.set_connected_silently(connected, Some(detail));
        self.events
            .send(EngineEvent::StatusChanged {
                connected,
                detail: Some(detail.to_string()),
            })
            .ok();
    }

    fn remove_session(&self) {
        self.events
            .send(EngineEvent::SessionRemoved(SessionKey::new(
                self.id,
                "session-1",
            )))
            .ok();
    }
}

#[async_trait]
impl Engine for Fake {
    fn id(&self) -> EngineId {
        self.id
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            attachments: false,
            file_preview: false,
            fork: false,
            archive: false,
            activity: false,
            balance: false,
            models: false,
            permissions: false,
        }
    }

    fn status(&self) -> (bool, Option<String>) {
        (
            self.connected.load(Ordering::SeqCst),
            self.status_detail
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone(),
        )
    }

    async fn sessions(&self) -> Result<Vec<Session>, agi_engine::EngineError> {
        Ok(self.sessions.clone())
    }

    async fn create(&self, _cwd: Option<&str>) -> Result<SessionKey, agi_engine::EngineError> {
        self.create_calls.fetch_add(1, Ordering::SeqCst);
        Ok(SessionKey::new(self.id, "peer-created"))
    }

    async fn create_with_session_id(
        &self,
        _cwd: Option<&str>,
        session_id: &str,
    ) -> Result<SessionKey, agi_engine::EngineError> {
        self.create_with_session_id_calls
            .fetch_add(1, Ordering::SeqCst);
        // Only DSH implements the caller-owned identity; the other two keep
        // the trait's explicit unsupported answer, never a minted fallback.
        if self.id != EngineId::Dsh {
            return Err(agi_engine::EngineError::Unsupported {
                engine: self.id,
                feature: "create_with_session_id",
            });
        }
        if self.create_identity_mismatch.load(Ordering::SeqCst) {
            return Ok(SessionKey::new(self.id, "replacement-session"));
        }
        Ok(SessionKey::new(self.id, session_id))
    }

    async fn records(
        &self,
        _session: &SessionKey,
        limit: usize,
        before: Option<i64>,
    ) -> Result<Vec<agi_protocol::domain::Record>, agi_engine::EngineError> {
        let mut kept: Vec<Record> = self
            .records
            .iter()
            .filter(|record| before.is_none_or(|cut| record.seq < cut))
            .cloned()
            .collect();
        let start = kept.len().saturating_sub(limit);
        Ok(kept.split_off(start))
    }

    async fn prompt(
        &self,
        _session: &SessionKey,
        _text: &str,
    ) -> Result<(), agi_engine::EngineError> {
        Ok(())
    }

    async fn cancel(&self, _session: &SessionKey) -> Result<(), agi_engine::EngineError> {
        Ok(())
    }

    async fn answer(
        &self,
        _id: &str,
        _answer: agi_engine::Answer,
    ) -> Result<(), agi_engine::EngineError> {
        Ok(())
    }

    async fn set_model(
        &self,
        _session: &SessionKey,
        model: &str,
    ) -> Result<(), agi_engine::EngineError> {
        let (provider, model) = model.split_once('/').unwrap_or((self.id.as_str(), model));
        self.settings
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .model = Some(ModelSelection {
            provider: provider.to_string(),
            model: model.to_string(),
            reasoning_effort: None,
        });
        Ok(())
    }

    async fn set_model_with_effort(
        &self,
        _session: &SessionKey,
        model: &str,
        reasoning_effort: Option<&str>,
    ) -> Result<(), agi_engine::EngineError> {
        self.model_set_calls.fetch_add(1, Ordering::SeqCst);
        let (provider, model) = model.split_once('/').unwrap_or((self.id.as_str(), model));
        self.settings
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .model = Some(ModelSelection {
            provider: provider.to_string(),
            model: model.to_string(),
            reasoning_effort: reasoning_effort.map(str::to_string),
        });
        Ok(())
    }

    async fn set_permission(
        &self,
        _session: &SessionKey,
        preset: &str,
    ) -> Result<(), agi_engine::EngineError> {
        self.permission_set_calls.fetch_add(1, Ordering::SeqCst);
        self.settings
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .permission_preset = Some(preset.to_string());
        Ok(())
    }

    async fn workspaces(&self) -> Result<Vec<Workspace>, agi_engine::EngineError> {
        self.workspace_calls.fetch_add(1, Ordering::SeqCst);
        if self.workspace_fails.load(Ordering::SeqCst) {
            return Err(agi_engine::EngineError::upstream(
                "workspace registry unavailable",
            ));
        }
        Ok(vec![self.workspace.clone()])
    }

    async fn usage_history(&self) -> Result<Vec<UsageDay>, agi_engine::EngineError> {
        Ok(vec![UsageDay {
            date: "2026-12-04".to_string(),
            messages: 1,
            models: vec![ModelUsage {
                model: format!("{}-usage", self.id.as_str()),
                messages: 1,
                ..ModelUsage::default()
            }],
            ..UsageDay::default()
        }])
    }

    async fn model_catalog(&self) -> Result<ModelCatalog, agi_engine::EngineError> {
        let model = format!("{}-model", self.id.as_str());
        Ok(ModelCatalog {
            default: Some(ModelSelection {
                provider: format!("{}-provider", self.id.as_str()),
                model: model.clone(),
                reasoning_effort: None,
            }),
            providers: vec![ProviderGroup {
                id: format!("{}-provider", self.id.as_str()),
                name: format!("{}-provider", self.id.as_str()),
                models: vec![ModelOption {
                    id: model.clone(),
                    name: model,
                    description: None,
                    efforts: ["medium", "high"]
                        .into_iter()
                        .map(|effort| ReasoningEffort {
                            id: effort.to_string(),
                            name: effort.to_string(),
                            description: None,
                        })
                        .collect(),
                    default_effort: Some("medium".to_string()),
                }],
            }],
            failures: Vec::new(),
        })
    }

    async fn permission_catalog(&self) -> Result<PermissionCatalog, agi_engine::EngineError> {
        let option = PermissionOption {
            value: format!("{}-permission", self.id.as_str()),
            name: format!("{}-permission", self.id.as_str()),
            description: None,
        };
        let read_only = PermissionOption {
            value: "read-only".to_string(),
            name: "Read only".to_string(),
            description: None,
        };
        Ok(PermissionCatalog {
            options: vec![option.clone(), read_only.clone()],
            defaults: vec![option, read_only],
            default_preset: format!("{}-permission", self.id.as_str()),
        })
    }

    async fn usage(&self, _session: &SessionKey) -> Result<SessionUsage, agi_engine::EngineError> {
        let settings = self
            .settings
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        Ok(SessionUsage {
            model: settings.model.map(|model| ModelPair {
                last_used: Some(model.clone()),
                next: Some(model),
            }),
            permission_preset: settings.permission_preset,
            ..SessionUsage::default()
        })
    }

    async fn prompt_with_operation_id(
        &self,
        _session: &SessionKey,
        _text: &str,
        _attachments: &[agi_protocol::domain::PromptAttachment],
        _mode: PromptMode,
        operation_id: &str,
    ) -> Result<PromptAcceptance, agi_engine::EngineError> {
        self.prompt_calls.fetch_add(1, Ordering::SeqCst);
        let settings = self
            .settings
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let receipt = PromptTurnReceipt {
            request_id: operation_id.to_string(),
            message_id: format!("message-{operation_id}"),
            turn: Some(1),
            turn_id: Some("turn-1".to_string()),
            config: PromptTurnConfig {
                provider: settings.model.as_ref().map(|model| model.provider.clone()),
                model: settings.model.as_ref().map(|model| model.model.clone()),
                reasoning_effort: settings
                    .model
                    .as_ref()
                    .and_then(|model| model.reasoning_effort.clone()),
                permission: settings.permission_preset,
            },
            turn_ended: false,
            end_reason: None,
        };
        *self
            .prompt_receipt
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(receipt);
        Ok(PromptAcceptance {
            request_id: operation_id.to_string(),
        })
    }

    async fn prompt_turn_observation(
        &self,
        _session: &SessionKey,
        request_id: &str,
    ) -> Result<PromptTurnObservation, agi_engine::EngineError> {
        if self.id != EngineId::Dsh {
            return Err(agi_engine::EngineError::Unsupported {
                engine: self.id,
                feature: "PROMPT_TURN_RECEIPT",
            });
        }
        match self
            .prompt_receipt
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .filter(|receipt| receipt.request_id == request_id)
        {
            Some(receipt) => Ok(PromptTurnObservation::Observed { receipt }),
            None => Ok(PromptTurnObservation::Unknown {
                request_id: request_id.to_string(),
            }),
        }
    }

    async fn read_frozen_settings(
        &self,
        _session: &SessionKey,
    ) -> Result<FrozenPromptSettings, agi_engine::EngineError> {
        if !matches!(
            self.id,
            EngineId::Codex | EngineId::Claude | EngineId::Antigravity
        ) || self.frozen_unavailable.load(Ordering::SeqCst)
        {
            return Err(agi_engine::EngineError::Unsupported {
                engine: self.id,
                feature: "FROZEN_PROMPT_SETTINGS",
            });
        }
        let settings = self
            .settings
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let model = settings
            .model
            .ok_or_else(|| agi_engine::EngineError::upstream("fixture has no frozen model"))?;
        Ok(FrozenPromptSettings {
            provider: model.provider,
            model: model.model,
            reasoning_effort: model.reasoning_effort,
            permission: settings
                .permission_preset
                .unwrap_or_else(|| "codex-permission".to_string()),
            approval_policy: json!("on-request"),
        })
    }

    async fn prompt_with_frozen_settings(
        &self,
        _session: &SessionKey,
        _text: &str,
        _attachments: &[agi_protocol::domain::PromptAttachment],
        _mode: PromptMode,
        operation_id: &str,
        settings: &FrozenPromptSettings,
    ) -> Result<PromptEngineTurnReceipt, agi_engine::EngineError> {
        if !matches!(
            self.id,
            EngineId::Codex | EngineId::Claude | EngineId::Antigravity
        ) || self.frozen_unavailable.load(Ordering::SeqCst)
        {
            return Err(agi_engine::EngineError::Unsupported {
                engine: self.id,
                feature: "FROZEN_PROMPT_SETTINGS",
            });
        }
        self.prompt_calls.fetch_add(1, Ordering::SeqCst);
        *self
            .frozen_prompt
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(settings.clone());
        if self.id == EngineId::Claude && self.frozen_prompt_ambiguous.swap(false, Ordering::SeqCst)
        {
            return Err(agi_engine::EngineError::Upstream {
                code: "CLAUDE_FROZEN_TRANSCRIPT_UNCONFIRMED".to_string(),
                message: "fixture could not confirm the transcript row".to_string(),
                details: None,
            });
        }
        let receipt = PromptEngineTurnReceipt {
            request_id: operation_id.to_string(),
            message_id: format!("message-{operation_id}"),
            turn_id: format!("turn-{operation_id}"),
            turn_ended: false,
        };
        *self
            .engine_prompt_receipt
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(receipt.clone());
        Ok(receipt)
    }

    async fn apply_frozen_settings(
        &self,
        _session: &SessionKey,
        settings: &FrozenPromptSettings,
    ) -> Result<FrozenPromptSettings, agi_engine::EngineError> {
        if !matches!(
            self.id,
            EngineId::Codex | EngineId::Claude | EngineId::Antigravity
        ) || self.frozen_unavailable.load(Ordering::SeqCst)
        {
            return Err(agi_engine::EngineError::Unsupported {
                engine: self.id,
                feature: "FROZEN_SETTINGS_APPLY",
            });
        }
        if self
            .frozen_settings_unknown
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(agi_engine::EngineError::Upstream {
                code: "CODEX_SETTINGS_OUTCOME_UNKNOWN".to_string(),
                message: "fixture unknown settings outcome".to_string(),
                details: None,
            });
        }
        let mut current = self
            .settings
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        current.model = Some(ModelSelection {
            provider: settings.provider.clone(),
            model: settings.model.clone(),
            reasoning_effort: settings.reasoning_effort.clone(),
        });
        current.permission_preset = Some(settings.permission.clone());
        Ok(settings.clone())
    }

    async fn prompt_engine_turn_receipt(
        &self,
        _session: &SessionKey,
        request_id: &str,
    ) -> Result<Option<PromptEngineTurnReceipt>, agi_engine::EngineError> {
        Ok(self
            .engine_prompt_receipt
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .filter(|receipt| receipt.request_id == request_id))
    }

    fn subscribe(&self) -> broadcast::Receiver<EngineEvent> {
        self.events.subscribe()
    }
}

/// A server over three fake agents and a temporary roster.
async fn start() -> (
    Arc<MizarServer>,
    Arc<DeviceStore>,
    Arc<Core>,
    Vec<Arc<Fake>>,
    tempfile::TempDir,
) {
    let dir = tempfile::tempdir().unwrap();
    let store = DeviceStore::open(dir.path().join("devices.json"), "test-host").unwrap();
    let fakes: Vec<Arc<Fake>> = EngineId::all().into_iter().map(Fake::new).collect();
    let engines: Vec<Arc<dyn Engine>> = fakes
        .iter()
        .map(|fake| Arc::clone(fake) as Arc<dyn Engine>)
        .collect();
    let core = Core::new(engines);
    core.start().await;
    let server = MizarServer::new(Arc::clone(&core), Arc::clone(&store), "/tmp/dsh-home");
    server.bind(0).await.unwrap();
    (server, store, core, fakes, dir)
}

/// One HTTP request, reading exactly the declared body.
async fn http(port: u16, method: &str, path: &str, body: &str) -> (u16, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    stream.flush().await.unwrap();

    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut header_end = None;
    loop {
        let read = stream.read(&mut chunk).await.unwrap();
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if header_end.is_none() {
            if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
                header_end = Some(position + 4);
            }
        }
        if let Some(end) = header_end {
            let head = String::from_utf8_lossy(&buffer[..end]).to_string();
            let length: usize = head
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse().ok())?
                })
                .unwrap_or(0);
            if buffer.len() >= end + length {
                let status = head
                    .split_whitespace()
                    .nth(1)
                    .and_then(|code| code.parse().ok())
                    .unwrap_or(0);
                let body = String::from_utf8_lossy(&buffer[end..end + length]).to_string();
                return (status, body);
            }
        }
    }
    (0, String::new())
}

/// The phone measures the link with `ping`, so the host has to answer it --
/// and answer it with a clock, which is all the phone reads.
#[tokio::test]
async fn ping_is_answered_with_the_hosts_clock() {
    let (server, store, _core, _fakes, _dir) = start().await;
    let issued = store.issue("iPhone", None).unwrap();
    let (mut socket, _) = connect(server.port(), &issued.token, None).await;

    let value = call(&mut socket, "ping", json!({})).await;
    assert_eq!(value["type"], "ok");
    let time = value["result"]["time"].as_f64().unwrap();
    // Milliseconds since the epoch, so somewhere past 2020 and not in the
    // future by more than a minute.
    assert!(time > 1_577_836_800_000.0, "time was {time}");
}

#[tokio::test]
async fn host_info_names_the_agents_the_computer_serves() {
    let (server, store, _core, _fakes, _dir) = start().await;
    let issued = store.issue("iPhone", None).unwrap();
    let (mut socket, _) = connect(server.port(), &issued.token, None).await;

    let value = call(&mut socket, "host.info", json!({})).await;
    let engines = value["result"]["engines"].as_array().unwrap();
    let ids: Vec<&str> = engines
        .iter()
        .map(|engine| engine["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        vec!["dsh", "claude", "codex", "opencode", "grok", "antigravity"]
    );
    for engine in engines {
        assert!(engine.get("engaged").is_some(), "{engine}");
        assert!(engine.get("available").is_some(), "{engine}");
        assert!(engine.get("configured").is_some(), "{engine}");
        assert!(engine.get("attachments").is_some(), "{engine}");
    }
    // A phone that did not choose is told so, rather than being handed a filter
    // it never asked for.
    assert_eq!(value["result"]["engine"], Value::Null);

    let advertised = value["result"]["plugin"]["capabilities"]
        .as_array()
        .expect("plugin.capabilities[]");
    for capability in [
        "ios.bootstrap.v1",
        "agent.capabilities.v1",
        "session.catalog.v1",
        "session.settings.v1",
        "session.queue.v1",
    ] {
        assert!(
            advertised.iter().any(|item| item == capability),
            "missing {capability}: {value}"
        );
    }
    assert!(
        advertised.iter().any(|item| item == "session.create.v1"),
        "an unscoped connection can name engineId for durable create: {value}"
    );

    let missing_engine = call(
        &mut socket,
        "session.create",
        json!({ "operationId": "missing-engine" }),
    )
    .await;
    assert_eq!(missing_engine["type"], "error", "{missing_engine}");
    assert_eq!(
        missing_engine["code"], "MALFORMED_FRAME",
        "{missing_engine}"
    );
    // A Claude CLI session has a real frozen settings boundary, so the host
    // advertises it rather than treating the agent as read-only. Claude Desktop
    // sessions still refuse it, which the dedicated applicability test covers.
    let claude_settings = call(
        &mut socket,
        "session.settings.get",
        json!({ "sessionId": "claude:session-1" }),
    )
    .await;
    assert_eq!(claude_settings["type"], "ok", "{claude_settings}");
    assert_eq!(
        claude_settings["result"]["configuration"]["model"]["model"], "claude-model",
        "{claude_settings}"
    );

    let dsh = engines
        .iter()
        .find(|engine| engine["id"] == "dsh")
        .expect("DSH engine");
    assert_eq!(dsh["connected"], true);
    assert_eq!(dsh["capabilities"]["workspaces"]["supported"], true);
    assert_eq!(dsh["capabilities"]["sessions"]["supported"], true);
    assert_eq!(dsh["capabilities"]["stats"]["supported"], true);
    assert_eq!(dsh["capabilities"]["models"]["supported"], true);
    assert_eq!(dsh["capabilities"]["reasoningEffort"]["supported"], true);
    assert_eq!(dsh["capabilities"]["permissions"]["supported"], true);
    let claude = engines
        .iter()
        .find(|engine| engine["id"] == "claude")
        .expect("Claude engine");
    assert_eq!(claude["capabilities"]["settings"]["supported"], true);
    assert_eq!(claude["capabilities"]["queue"]["supported"], true);
    let codex = engines
        .iter()
        .find(|engine| engine["id"] == "codex")
        .expect("Codex engine");
    assert_eq!(codex["capabilities"]["settings"]["supported"], true);
    assert_eq!(codex["capabilities"]["queue"]["supported"], true);
    let antigravity = engines
        .iter()
        .find(|engine| engine["id"] == "antigravity")
        .expect("Antigravity engine");
    assert_eq!(antigravity["capabilities"]["settings"]["supported"], true);
    assert_eq!(antigravity["capabilities"]["queue"]["supported"], true);
}

/// A current desktop must not look old just because the one session a probe
/// happened to read cannot answer settings today.
///
/// iOS maps a missing `session.settings.v1` to "Update AGI Mizar", so coupling
/// that method bit to the current engine answer made a current build show the
/// update page whenever its sessions were Claude Desktop / GUI threads without a
/// frozen settings boundary. The per-engine `capabilities.settings.supported`
/// already carries the honest answer for this agent.
#[tokio::test]
async fn host_info_declares_settings_methods_even_when_no_session_can_answer_them() {
    let dir = tempfile::tempdir().unwrap();
    let store = DeviceStore::open(dir.path().join("devices.json"), "test-host").unwrap();
    let fake = Fake::new(EngineId::Claude);
    fake.frozen_unavailable.store(true, Ordering::SeqCst);
    let core = Core::new(vec![Arc::clone(&fake) as Arc<dyn Engine>]);
    core.start().await;
    let server = MizarServer::new(Arc::clone(&core), Arc::clone(&store), "/tmp/dsh-home");
    server.bind(0).await.unwrap();

    let issued = store
        .issue("iPhone", Some("account:acct-1:phone-1:claude".to_string()))
        .unwrap();
    let (mut socket, _) = connect(server.port(), &issued.token, None).await;
    let info = call(&mut socket, "host.info", json!({})).await;

    let advertised = info["result"]["plugin"]["capabilities"]
        .as_array()
        .expect("plugin.capabilities[]");
    for capability in ["session.settings.v1", "session.queue.v1"] {
        assert!(
            advertised.iter().any(|item| item == capability),
            "a current host must still declare {capability}: {info}"
        );
    }
    let claude = info["result"]["engines"]
        .as_array()
        .unwrap()
        .iter()
        .find(|engine| engine["id"] == "claude")
        .expect("Claude engine");
    assert_eq!(claude["capabilities"]["settings"]["supported"], false);
    assert_eq!(claude["capabilities"]["queue"]["supported"], false);
}

#[tokio::test]
async fn bootstrap_engine_scopes_all_five_reads_without_merging_agents() {
    let (server, store, _core, _fakes, _dir) = start().await;
    let issued = store.issue("iPhone", None).unwrap();
    let (mut socket, _) = connect(server.port(), &issued.token, None).await;

    let sessions = call(
        &mut socket,
        "session.list",
        json!({ "bootstrapEngine": "codex" }),
    )
    .await;
    let ids: Vec<&str> = sessions["result"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["sessionId"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["codex:session-1"]);

    let workspaces = call(
        &mut socket,
        "workspace.list",
        json!({ "bootstrapEngine": "codex" }),
    )
    .await;
    let engines: Vec<&str> = workspaces["result"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["engine"].as_str().unwrap())
        .collect();
    assert_eq!(engines, ["codex"]);

    let models = call(
        &mut socket,
        "model.catalog",
        json!({ "bootstrapEngine": "codex" }),
    )
    .await;
    assert_eq!(
        models["result"]["providers"][0]["id"], "codex-provider",
        "{models}"
    );
    assert_eq!(models["result"]["providers"].as_array().unwrap().len(), 1);

    let permissions = call(
        &mut socket,
        "permissions.catalog",
        json!({ "bootstrapEngine": "codex" }),
    )
    .await;
    let options: Vec<&str> = permissions["result"]["options"]
        .as_array()
        .unwrap()
        .iter()
        .map(|option| option["value"].as_str().unwrap())
        .collect();
    assert_eq!(options, ["codex-permission", "read-only"]);

    let usage = call(
        &mut socket,
        "usage.overview",
        json!({ "bootstrapEngine": "codex" }),
    )
    .await;
    assert_eq!(usage["result"]["sessions"], 1, "{usage}");
    assert_eq!(
        usage["result"]["days"][0]["models"][0]["model"], "codex-usage",
        "{usage}"
    );

    let scoped = store
        .issue("iPhone", Some("account:acct-1:phone-1:dsh".to_string()))
        .unwrap();
    let (mut scoped_socket, _) = connect(server.port(), &scoped.token, None).await;
    let conflict = call(
        &mut scoped_socket,
        "session.list",
        json!({ "bootstrapEngine": "codex" }),
    )
    .await;
    assert_eq!(conflict["type"], "error", "{conflict}");
    assert_eq!(conflict["code"], "MALFORMED_FRAME", "{conflict}");
}

#[tokio::test]
async fn a_dsh_phone_receives_silent_and_explicit_codex_presence_changes() {
    let (server, store, core, fakes, _dir) = start().await;
    let issued = store.issue("iPhone", None).unwrap();
    // Pairing without a token-level engine makes the scope come from hello.
    let (mut socket, welcome) = connect(server.port(), &issued.token, Some("dsh")).await;
    assert_eq!(welcome["type"], "welcome", "{welcome}");

    let codex = Arc::clone(&fakes[2]);
    core.set_engine_configured(EngineId::Codex, true);
    // Changing these fields sends no EngineEvent. The host-level comparison is
    // the only thing that can tell the phone.
    codex.set_connected_silently(false, Some("silent Codex offline"));

    let offline = next_engine_status(&mut socket, "codex").await;
    assert_engine_status(&offline, "codex", false, false, "silent Codex offline");

    codex.set_connected_silently(true, Some("silent Codex online"));
    let online = next_engine_status(&mut socket, "codex").await;
    assert_engine_status(&online, "codex", true, true, "silent Codex online");

    // The next host scan sees the same process fact. A stable bridge must not
    // produce another phone-wide frame.
    expect_no_engine_status(&mut socket, "codex", Duration::from_millis(2_500)).await;

    codex.set_connected_silently(false, Some("silent Codex offline again"));
    let offline_again = next_engine_status(&mut socket, "codex").await;
    assert_engine_status(
        &offline_again,
        "codex",
        false,
        false,
        "silent Codex offline again",
    );

    // The adapter's explicit edge remains immediate and retains the same wire
    // shape. A DSH-scoped phone still hears Codex status, but not its sessions.
    codex.publish_status(true, "explicit Codex online");
    let explicit = next_engine_status(&mut socket, "codex").await;
    assert_engine_status(&explicit, "codex", true, true, "explicit Codex online");
}

#[tokio::test]
async fn settings_apply_waits_for_idle_and_queue_fails_closed() {
    let (server, store, _core, fakes, _dir) = start().await;
    let issued = store
        .issue("iPhone", Some("account:acct-1:phone-1:dsh".to_string()))
        .unwrap();
    let (mut socket, _) = connect(server.port(), &issued.token, None).await;

    let initial = call(
        &mut socket,
        "session.settings.get",
        json!({ "sessionId": "dsh:session-1" }),
    )
    .await;
    assert_eq!(initial["type"], "ok", "{initial}");
    let old_revision = initial["result"]["revision"]
        .as_str()
        .expect("revision is a lossless string")
        .to_string();

    let target = json!({
        "model": {
            "provider": "dsh-provider",
            "model": "dsh-model",
            "reasoningEffort": "high",
        },
        "permissionPreset": "read-only",
    });
    fakes[0].set_running(true);
    tokio::time::sleep(Duration::from_millis(20)).await;
    let applied = call(
        &mut socket,
        "session.settings.apply",
        json!({
            "operationId": "settings-once",
            "sessionId": "dsh:session-1",
            "expectedRevision": old_revision,
            "configuration": target.clone(),
        }),
    )
    .await;
    assert_eq!(applied["type"], "ok", "{applied}");
    assert_eq!(applied["result"]["status"], "running", "{applied}");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        fakes[0].model_set_calls.load(Ordering::SeqCst),
        0,
        "settings must wait for the running turn"
    );

    fakes[0].set_running(false);
    let mut settings = Value::Null;
    for _ in 0..50 {
        let status = call(
            &mut socket,
            "session.operation.status",
            json!({
                "operationId": "settings-once",
                "sessionId": "dsh:session-1",
            }),
        )
        .await;
        if status["result"]["status"] == "completed" {
            settings = status;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(settings["result"]["status"], "completed", "{settings}");
    assert_eq!(fakes[0].model_set_calls.load(Ordering::SeqCst), 1);
    assert_eq!(fakes[0].permission_set_calls.load(Ordering::SeqCst), 1);

    let replay_apply = call(
        &mut socket,
        "session.settings.apply",
        json!({
            "operationId": "settings-once",
            "sessionId": "dsh:session-1",
            "expectedRevision": old_revision,
            "configuration": target.clone(),
        }),
    )
    .await;
    assert_eq!(replay_apply["type"], "ok", "{replay_apply}");
    assert_eq!(replay_apply["result"]["status"], "completed");

    let current = call(
        &mut socket,
        "session.settings.get",
        json!({ "sessionId": "dsh:session-1" }),
    )
    .await;
    assert_eq!(
        current["result"]["configuration"]["model"]["model"],
        "dsh-model"
    );
    assert_eq!(
        current["result"]["configuration"]["model"]["reasoningEffort"],
        "high"
    );
    assert_eq!(
        current["result"]["configuration"]["permissionPreset"],
        "read-only"
    );
    let revision = current["result"]["revision"].as_str().unwrap();
    let configuration = current["result"]["configuration"].clone();

    let dispatched = call(
        &mut socket,
        "session.queue.dispatch",
        json!({
            "operationId": "queue-once",
            "sessionId": "dsh:session-1",
            "expectedRevision": revision,
            "configuration": configuration.clone(),
            "text": "queued once",
        }),
    )
    .await;
    assert_eq!(dispatched["type"], "error", "{dispatched}");
    assert_eq!(dispatched["code"], "QUEUE_UNAVAILABLE", "{dispatched}");
    assert_eq!(fakes[0].prompt_calls.load(Ordering::SeqCst), 0);

    fakes[0]
        .set_model_with_effort(
            &SessionKey::new(EngineId::Dsh, "session-1"),
            "dsh-provider/dsh-model",
            Some("medium"),
        )
        .await
        .unwrap();
    fakes[0]
        .set_permission(
            &SessionKey::new(EngineId::Dsh, "session-1"),
            "dsh-permission",
        )
        .await
        .unwrap();
    let moved = call(
        &mut socket,
        "session.settings.get",
        json!({ "sessionId": "dsh:session-1" }),
    )
    .await;
    let moved_revision = moved["result"]["revision"].as_str().unwrap();
    assert_ne!(moved_revision, revision);

    // A→B→A must retain a new monotonic revision.
    fakes[0]
        .set_permission(&SessionKey::new(EngineId::Dsh, "session-1"), "read-only")
        .await
        .unwrap();
    let returned = call(
        &mut socket,
        "session.settings.get",
        json!({ "sessionId": "dsh:session-1" }),
    )
    .await;
    assert_ne!(returned["result"]["revision"], moved_revision);
    assert_ne!(returned["result"]["revision"], revision);

    let other_device = store
        .issue("iPhone", Some("account:acct-1:phone-2:dsh".to_string()))
        .unwrap();
    let (mut other_socket, _) = connect(server.port(), &other_device.token, None).await;
    let stale = call(
        &mut other_socket,
        "session.settings.apply",
        json!({
            "operationId": "settings-stale",
            "sessionId": "dsh:session-1",
            "expectedRevision": old_revision,
            "configuration": target,
        }),
    )
    .await;
    assert_eq!(stale["type"], "error", "{stale}");
    assert_eq!(stale["code"], "SETTINGS_CONFLICT", "{stale}");
}

#[tokio::test]
async fn queue_dispatch_fails_closed_without_frozen_turn_config() {
    let (server, store, _core, fakes, _dir) = start().await;
    let issued = store
        .issue("iPhone", Some("account:acct-1:phone-1:dsh".to_string()))
        .unwrap();
    let (mut socket, _) = connect(server.port(), &issued.token, None).await;
    let current = call(
        &mut socket,
        "session.settings.get",
        json!({ "sessionId": "dsh:session-1" }),
    )
    .await;
    let revision = current["result"]["revision"].clone();
    let configuration = current["result"]["configuration"].clone();
    let dispatch = call(
        &mut socket,
        "session.queue.dispatch",
        json!({
            "operationId": "ambiguous-prompt",
            "sessionId": "dsh:session-1",
            "expectedRevision": revision,
            "configuration": configuration,
            "text": "possibly handed off",
        }),
    )
    .await;
    assert_eq!(dispatch["type"], "error", "{dispatch}");
    assert_eq!(dispatch["code"], "QUEUE_UNAVAILABLE", "{dispatch}");
    assert_eq!(fakes[0].prompt_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn codex_cli_queue_waits_for_idle_and_freezes_the_turn_config() {
    let (server, store, _core, fakes, _dir) = start().await;
    let issued = store
        .issue("iPhone", Some("account:acct-1:phone-1:codex".to_string()))
        .unwrap();
    let (mut socket, _) = connect(server.port(), &issued.token, None).await;
    let current = call(
        &mut socket,
        "session.settings.get",
        json!({ "sessionId": "codex:session-1" }),
    )
    .await;
    let target = json!({
        "model": {
            "provider": "codex-provider",
            "model": "codex-model-2",
            "reasoningEffort": "high",
        },
        "permissionPreset": "read-only",
    });
    let applied = call(
        &mut socket,
        "session.settings.apply",
        json!({
            "operationId": "codex-settings-once",
            "sessionId": "codex:session-1",
            "expectedRevision": current["result"]["revision"],
            "configuration": target,
        }),
    )
    .await;
    assert_eq!(applied["type"], "ok", "{applied}");
    let mut settled = Value::Null;
    for _ in 0..50 {
        let status = call(
            &mut socket,
            "session.operation.status",
            json!({
                "operationId": "codex-settings-once",
                "sessionId": "codex:session-1",
            }),
        )
        .await;
        if status["result"]["status"] == "completed" {
            settled = status;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(settled["result"]["status"], "completed", "{settled}");
    let current = call(
        &mut socket,
        "session.settings.get",
        json!({ "sessionId": "codex:session-1" }),
    )
    .await;
    let revision = current["result"]["revision"].clone();
    let configuration = current["result"]["configuration"].clone();
    let mut wrong_provider = configuration.clone();
    wrong_provider["model"]["provider"] = json!("silently-coerced-provider");
    let rejected = call(
        &mut socket,
        "session.queue.dispatch",
        json!({
            "operationId": "codex-wrong-provider",
            "sessionId": "codex:session-1",
            "expectedRevision": revision,
            "configuration": wrong_provider,
            "text": "must not run",
        }),
    )
    .await;
    assert_eq!(rejected["type"], "error", "{rejected}");
    assert_eq!(rejected["code"], "SETTINGS_CONFLICT", "{rejected}");
    assert_eq!(fakes[2].prompt_calls.load(Ordering::SeqCst), 0);

    fakes[2].set_running(true);
    tokio::time::sleep(Duration::from_millis(20)).await;
    let dispatch = call(
        &mut socket,
        "session.queue.dispatch",
        json!({
            "operationId": "codex-queue-once",
            "sessionId": "codex:session-1",
            "expectedRevision": revision,
            "configuration": configuration.clone(),
            "text": "queued after the busy turn",
        }),
    );
    let (dispatched, ()) = tokio::join!(dispatch, async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        fakes[2].set_running(false);
    });
    assert_eq!(dispatched["type"], "ok", "{dispatched}");
    assert_eq!(dispatched["result"]["status"], "running");
    assert_eq!(dispatched["result"]["requestId"], "codex-queue-once");
    assert_eq!(fakes[2].prompt_calls.load(Ordering::SeqCst), 1);
    let frozen = fakes[2]
        .frozen_prompt
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
        .expect("frozen settings");
    assert_eq!(frozen.provider, "codex-provider");
    assert_eq!(frozen.model, "codex-model-2");
    assert_eq!(frozen.reasoning_effort.as_deref(), Some("high"));
    assert_eq!(frozen.permission, "read-only");

    let replay = call(
        &mut socket,
        "session.queue.dispatch",
        json!({
            "operationId": "codex-queue-once",
            "sessionId": "codex:session-1",
            "expectedRevision": revision,
            "configuration": configuration,
            "text": "queued after the busy turn",
        }),
    )
    .await;
    assert_eq!(replay["type"], "ok", "{replay}");
    assert_eq!(
        fakes[2].prompt_calls.load(Ordering::SeqCst),
        1,
        "the durable operation id prevents a second Codex turn"
    );
}

/// The Claude CLI frozen boundary is the second supported queue path.
///
/// Claude has no live settings endpoint, so apply stores the next-turn choices
/// at the adapter boundary; the queue then freezes exactly those values into the
/// one stream-json frame whose client UUID is derived from the operation id.
#[tokio::test]
async fn claude_cli_settings_wait_for_idle_and_queue_freezes_the_turn_config() {
    let (server, store, _core, fakes, _dir) = start().await;
    let issued = store
        .issue("iPhone", Some("account:acct-1:phone-1:claude".to_string()))
        .unwrap();
    let (mut socket, _) = connect(server.port(), &issued.token, None).await;

    let initial = call(
        &mut socket,
        "session.settings.get",
        json!({ "sessionId": "claude:session-1" }),
    )
    .await;
    assert_eq!(initial["type"], "ok", "{initial}");
    let old_revision = initial["result"]["revision"]
        .as_str()
        .expect("a lossless decimal revision")
        .to_string();
    assert!(
        old_revision.chars().all(|digit| digit.is_ascii_digit()),
        "revision must stay a decimal string: {initial}"
    );

    let target = json!({
        "model": {
            "provider": "claude-provider",
            "model": "claude-model-2",
            "reasoningEffort": "high",
        },
        "permissionPreset": "read-only",
    });
    fakes[1].set_running(true);
    tokio::time::sleep(Duration::from_millis(20)).await;
    let applied = call(
        &mut socket,
        "session.settings.apply",
        json!({
            "operationId": "claude-settings-once",
            "sessionId": "claude:session-1",
            "expectedRevision": old_revision,
            "configuration": target,
        }),
    )
    .await;
    assert_eq!(applied["type"], "ok", "{applied}");
    assert_eq!(applied["result"]["status"], "running", "{applied}");
    tokio::time::sleep(Duration::from_millis(100)).await;
    let pending = call(
        &mut socket,
        "session.operation.status",
        json!({
            "operationId": "claude-settings-once",
            "sessionId": "claude:session-1",
        }),
    )
    .await;
    assert_ne!(
        pending["result"]["status"], "completed",
        "settings must wait for the running turn: {pending}"
    );

    fakes[1].set_running(false);
    let mut settled = Value::Null;
    for _ in 0..50 {
        let status = call(
            &mut socket,
            "session.operation.status",
            json!({
                "operationId": "claude-settings-once",
                "sessionId": "claude:session-1",
            }),
        )
        .await;
        if status["result"]["status"] == "completed" {
            settled = status;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(settled["result"]["status"], "completed", "{settled}");

    let current = call(
        &mut socket,
        "session.settings.get",
        json!({ "sessionId": "claude:session-1" }),
    )
    .await;
    assert_eq!(
        current["result"]["configuration"]["model"]["model"], "claude-model-2",
        "{current}"
    );
    assert_eq!(
        current["result"]["configuration"]["model"]["reasoningEffort"], "high",
        "{current}"
    );
    assert_eq!(
        current["result"]["configuration"]["permissionPreset"], "read-only",
        "{current}"
    );
    let revision = current["result"]["revision"].clone();
    let configuration = current["result"]["configuration"].clone();

    // A stale expected revision is a conflict, not a second write.
    let stale = call(
        &mut socket,
        "session.settings.apply",
        json!({
            "operationId": "claude-settings-stale",
            "sessionId": "claude:session-1",
            "expectedRevision": old_revision,
            "configuration": target,
        }),
    )
    .await;
    assert_eq!(stale["type"], "error", "{stale}");
    assert_eq!(stale["code"], "SETTINGS_CONFLICT", "{stale}");

    // The queue checks the same revision, so a stale snapshot cannot dispatch.
    let stale_dispatch = call(
        &mut socket,
        "session.queue.dispatch",
        json!({
            "operationId": "claude-queue-stale",
            "sessionId": "claude:session-1",
            "expectedRevision": old_revision,
            "configuration": configuration.clone(),
            "text": "stale snapshot",
        }),
    )
    .await;
    assert_eq!(stale_dispatch["type"], "error", "{stale_dispatch}");
    assert_eq!(
        stale_dispatch["code"], "SETTINGS_CONFLICT",
        "{stale_dispatch}"
    );
    assert_eq!(fakes[1].prompt_calls.load(Ordering::SeqCst), 0);

    fakes[1].set_running(true);
    tokio::time::sleep(Duration::from_millis(20)).await;
    let dispatch = call(
        &mut socket,
        "session.queue.dispatch",
        json!({
            "operationId": "claude-queue-once",
            "sessionId": "claude:session-1",
            "expectedRevision": revision,
            "configuration": configuration.clone(),
            "text": "queued after the busy turn",
        }),
    );
    let (dispatched, ()) = tokio::join!(dispatch, async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        fakes[1].set_running(false);
    });
    assert_eq!(dispatched["type"], "ok", "{dispatched}");
    assert_eq!(dispatched["result"]["status"], "running", "{dispatched}");
    assert_eq!(dispatched["result"]["requestId"], "claude-queue-once");
    assert!(
        dispatched["result"]["turnId"]
            .as_str()
            .is_some_and(|id| id.starts_with("turn-claude-queue-once")),
        "the native turn identity is distinct from the request id: {dispatched}"
    );
    assert_eq!(fakes[1].prompt_calls.load(Ordering::SeqCst), 1);
    let frozen = fakes[1]
        .frozen_prompt
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
        .expect("frozen settings");
    assert_eq!(frozen.provider, "claude-provider");
    assert_eq!(frozen.model, "claude-model-2");
    assert_eq!(frozen.reasoning_effort.as_deref(), Some("high"));
    assert_eq!(frozen.permission, "read-only");

    let replay = call(
        &mut socket,
        "session.queue.dispatch",
        json!({
            "operationId": "claude-queue-once",
            "sessionId": "claude:session-1",
            "expectedRevision": revision,
            "configuration": configuration,
            "text": "queued after the busy turn",
        }),
    )
    .await;
    assert_eq!(replay["type"], "ok", "{replay}");
    assert_eq!(
        fakes[1].prompt_calls.load(Ordering::SeqCst),
        1,
        "the durable operation id prevents a second Claude child"
    );
}

/// A Claude submission whose result cannot be confirmed stays query-only. The
/// retry must resolve the same operation, not launch another child.
#[tokio::test]
async fn ambiguous_claude_queue_outcome_stays_query_only_without_a_second_child() {
    let (server, store, _core, fakes, _dir) = start().await;
    let issued = store
        .issue("iPhone", Some("account:acct-1:phone-1:claude".to_string()))
        .unwrap();
    let (mut socket, _) = connect(server.port(), &issued.token, None).await;
    let current = call(
        &mut socket,
        "session.settings.get",
        json!({ "sessionId": "claude:session-1" }),
    )
    .await;
    let revision = current["result"]["revision"].clone();
    let configuration = current["result"]["configuration"].clone();
    fakes[1]
        .frozen_prompt_ambiguous
        .store(true, Ordering::SeqCst);
    let request = json!({
        "operationId": "claude-queue-ambiguous",
        "sessionId": "claude:session-1",
        "expectedRevision": revision,
        "configuration": configuration,
        "text": "possibly handed off",
    });
    let first = call(&mut socket, "session.queue.dispatch", request.clone()).await;
    assert_eq!(first["type"], "ok", "{first}");
    assert_eq!(first["result"]["status"], "unknown", "{first}");
    assert_eq!(first["result"]["retryable"], false, "{first}");
    assert_eq!(fakes[1].prompt_calls.load(Ordering::SeqCst), 1);

    let retry = call(&mut socket, "session.queue.dispatch", request).await;
    assert_eq!(retry["type"], "ok", "{retry}");
    assert_eq!(retry["result"]["status"], "unknown", "{retry}");
    assert_eq!(
        fakes[1].prompt_calls.load(Ordering::SeqCst),
        1,
        "an ambiguous Claude turn must not start a second child"
    );
}

/// Without a frozen boundary for this exact session the host refuses both
/// settings and the queue; the legacy prompt path is never used as a fallback.
#[tokio::test]
async fn claude_unavailable_frozen_contract_fails_closed() {
    let (server, store, _core, fakes, _dir) = start().await;
    fakes[1].frozen_unavailable.store(true, Ordering::SeqCst);
    let issued = store
        .issue("iPhone", Some("account:acct-1:phone-1:claude".to_string()))
        .unwrap();
    let (mut socket, _) = connect(server.port(), &issued.token, None).await;

    let info = call(&mut socket, "host.info", json!({})).await;
    let claude = info["result"]["engines"]
        .as_array()
        .unwrap()
        .iter()
        .find(|engine| engine["id"] == "claude")
        .expect("Claude engine");
    assert_eq!(claude["capabilities"]["settings"]["supported"], false);
    assert_eq!(claude["capabilities"]["queue"]["supported"], false);

    let settings = call(
        &mut socket,
        "session.settings.get",
        json!({ "sessionId": "claude:session-1" }),
    )
    .await;
    assert_eq!(settings["type"], "error", "{settings}");
    assert_eq!(settings["code"], "SETTINGS_UNSUPPORTED", "{settings}");

    let dispatch = call(
        &mut socket,
        "session.queue.dispatch",
        json!({
            "operationId": "claude-queue-unavailable",
            "sessionId": "claude:session-1",
            "expectedRevision": "0",
            "configuration": {
                "model": {
                    "provider": "claude-provider",
                    "model": "claude-model",
                    "reasoningEffort": "medium",
                },
                "permissionPreset": "claude-permission",
            },
            "text": "must not fall back",
        }),
    )
    .await;
    assert_eq!(dispatch["type"], "error", "{dispatch}");
    assert_eq!(dispatch["code"], "QUEUE_UNAVAILABLE", "{dispatch}");
    assert_eq!(fakes[1].prompt_calls.load(Ordering::SeqCst), 0);
}

/// A token scoped to one agent cannot name another agent's session, even with
/// an otherwise valid settings or queue request.
#[tokio::test]
async fn claude_settings_and_queue_reject_another_agents_session_scope() {
    let (server, store, _core, _fakes, _dir) = start().await;
    let issued = store
        .issue("iPhone", Some("account:acct-1:phone-1:codex".to_string()))
        .unwrap();
    let (mut socket, _) = connect(server.port(), &issued.token, None).await;

    let settings = call(
        &mut socket,
        "session.settings.get",
        json!({ "sessionId": "claude:session-1" }),
    )
    .await;
    assert_eq!(settings["type"], "error", "{settings}");
    assert_eq!(settings["code"], "MALFORMED_FRAME", "{settings}");

    let dispatch = call(
        &mut socket,
        "session.queue.dispatch",
        json!({
            "operationId": "claude-wrong-scope",
            "sessionId": "claude:session-1",
            "expectedRevision": "0",
            "configuration": {},
            "text": "wrong scope",
        }),
    )
    .await;
    assert_eq!(dispatch["type"], "error", "{dispatch}");
    assert_eq!(dispatch["code"], "MALFORMED_FRAME", "{dispatch}");
}

#[tokio::test]
async fn ambiguous_codex_settings_outcome_stays_running_and_query_only() {
    let (server, store, _core, fakes, _dir) = start().await;
    let issued = store
        .issue("iPhone", Some("account:acct-1:phone-1:codex".to_string()))
        .unwrap();
    let (mut socket, _) = connect(server.port(), &issued.token, None).await;
    let current = call(
        &mut socket,
        "session.settings.get",
        json!({ "sessionId": "codex:session-1" }),
    )
    .await;
    let target = json!({
        "model": {
            "provider": "codex-provider",
            "model": "codex-model-ambiguous",
            "reasoningEffort": "high",
        },
        "permissionPreset": "read-only",
    });
    fakes[2]
        .frozen_settings_unknown
        .store(true, Ordering::SeqCst);
    let applied = call(
        &mut socket,
        "session.settings.apply",
        json!({
            "operationId": "codex-settings-ambiguous",
            "sessionId": "codex:session-1",
            "expectedRevision": current["result"]["revision"],
            "configuration": target,
        }),
    )
    .await;
    assert_eq!(applied["type"], "ok", "{applied}");
    tokio::time::sleep(Duration::from_millis(150)).await;
    let status = call(
        &mut socket,
        "session.operation.status",
        json!({
            "operationId": "codex-settings-ambiguous",
            "sessionId": "codex:session-1",
        }),
    )
    .await;
    assert_eq!(status["result"]["status"], "running", "{status}");
    assert!(status["result"].get("failureCode").is_none(), "{status}");
}

#[tokio::test]
async fn durable_session_create_replays_across_token_rotation_and_server_reopen() {
    let (server, store, core, fakes, _dir) = start().await;
    let marker = "account:acct-1:phone-1:dsh";
    let first = store.issue("iPhone", Some(marker.to_string())).unwrap();
    let (mut socket, _) = connect(server.port(), &first.token, None).await;

    let info = call(&mut socket, "host.info", json!({})).await;
    assert!(
        info["result"]["plugin"]["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .any(|capability| capability == "session.create.v1"),
        "{info}"
    );

    let created = call(
        &mut socket,
        "session.create",
        json!({
            "cwd": "/tmp/dsh-project",
            "operationId": "create-once",
        }),
    )
    .await;
    assert_eq!(created["type"], "ok", "{created}");
    assert_eq!(created["result"]["status"], "completed");
    assert_eq!(created["result"]["sessionId"], "dsh:peer-created");
    assert_eq!(fakes[0].create_calls.load(Ordering::SeqCst), 1);

    let conflicting = call(
        &mut socket,
        "session.create",
        json!({
            "cwd": "/tmp/another-project",
            "operationId": "create-once",
        }),
    )
    .await;
    assert_eq!(conflicting["type"], "error", "{conflicting}");
    assert_eq!(conflicting["code"], "MALFORMED_FRAME", "{conflicting}");
    assert_eq!(fakes[0].create_calls.load(Ordering::SeqCst), 1);

    // A rotated token for the same official phone keeps the ledger identity.
    let rotated = store.issue("iPhone", Some(marker.to_string())).unwrap();
    let (mut rotated_socket, _) = connect(server.port(), &rotated.token, None).await;
    let status = call(
        &mut rotated_socket,
        "session.operation.status",
        json!({ "operationId": "create-once" }),
    )
    .await;
    assert_eq!(status["result"]["status"], "completed", "{status}");
    assert_eq!(status["result"]["sessionId"], "dsh:peer-created");

    // A fresh server opens the same ledger beside the same roster file.
    let reopened = MizarServer::new(Arc::clone(&core), Arc::clone(&store), "/tmp/dsh-home");
    reopened.bind(0).await.unwrap();
    let (mut reopened_socket, _) = connect(reopened.port(), &rotated.token, None).await;
    let replay = call(
        &mut reopened_socket,
        "session.create",
        json!({
            "cwd": "/tmp/dsh-project",
            "operationId": "create-once",
        }),
    )
    .await;
    assert_eq!(replay["type"], "ok", "{replay}");
    assert_eq!(replay["result"]["sessionId"], "dsh:peer-created");
    assert_eq!(
        fakes[0].create_calls.load(Ordering::SeqCst),
        1,
        "the same operation id must cross the external create boundary once"
    );
}

#[tokio::test]
async fn durable_session_create_uses_and_replays_a_planned_session_id() {
    let (server, store, core, fakes, _dir) = start().await;
    let marker = "account:acct-1:phone-1:dsh";
    let first = store.issue("iPhone", Some(marker.to_string())).unwrap();
    let (mut socket, _) = connect(server.port(), &first.token, None).await;

    let request = json!({
        "cwd": "/tmp/dsh-project",
        "operationId": "planned-create",
        "sessionId": "planned-session",
    });
    let created = call(&mut socket, "session.create", request.clone()).await;
    assert_eq!(created["type"], "ok", "{created}");
    assert_eq!(created["result"]["status"], "completed", "{created}");
    assert_eq!(created["result"]["sessionId"], "dsh:planned-session");
    assert_eq!(
        fakes[0].create_with_session_id_calls.load(Ordering::SeqCst),
        1
    );
    assert_eq!(
        fakes[0].create_calls.load(Ordering::SeqCst),
        0,
        "a planned create must never fall back to a minted identity"
    );

    // The same operation on the same server replays without crossing the
    // engine boundary a second time.
    let replay = call(&mut socket, "session.create", request.clone()).await;
    assert_eq!(replay["type"], "ok", "{replay}");
    assert_eq!(replay["result"]["sessionId"], "dsh:planned-session");
    assert_eq!(
        fakes[0].create_with_session_id_calls.load(Ordering::SeqCst),
        1
    );

    // A rotated token for the same official phone keeps the ledger identity.
    let rotated = store.issue("iPhone", Some(marker.to_string())).unwrap();
    let (mut rotated_socket, _) = connect(server.port(), &rotated.token, None).await;
    let status = call(
        &mut rotated_socket,
        "session.operation.status",
        json!({ "operationId": "planned-create" }),
    )
    .await;
    assert_eq!(status["result"]["status"], "completed", "{status}");
    assert_eq!(status["result"]["sessionId"], "dsh:planned-session");

    // A fresh server opens the same ledger beside the same roster file and
    // replays with the caller's original identity.
    let reopened = MizarServer::new(Arc::clone(&core), Arc::clone(&store), "/tmp/dsh-home");
    reopened.bind(0).await.unwrap();
    let (mut reopened_socket, _) = connect(reopened.port(), &rotated.token, None).await;
    let replay = call(&mut reopened_socket, "session.create", request).await;
    assert_eq!(replay["type"], "ok", "{replay}");
    assert_eq!(replay["result"]["status"], "completed", "{replay}");
    assert_eq!(replay["result"]["sessionId"], "dsh:planned-session");
    assert_eq!(
        fakes[0].create_with_session_id_calls.load(Ordering::SeqCst),
        1,
        "a reopened ledger must replay the planned identity"
    );
}

#[tokio::test]
async fn durable_session_create_conflicts_when_the_planned_id_or_cwd_changes() {
    let (server, store, _core, fakes, _dir) = start().await;
    let issued = store
        .issue("iPhone", Some("account:acct-1:phone-1:dsh".to_string()))
        .unwrap();
    let (mut socket, _) = connect(server.port(), &issued.token, None).await;

    let created = call(
        &mut socket,
        "session.create",
        json!({
            "cwd": "/tmp/dsh-project",
            "operationId": "planned-conflict",
            "sessionId": "planned-a",
        }),
    )
    .await;
    assert_eq!(created["type"], "ok", "{created}");
    assert_eq!(created["result"]["sessionId"], "dsh:planned-a");

    let changed_id = call(
        &mut socket,
        "session.create",
        json!({
            "cwd": "/tmp/dsh-project",
            "operationId": "planned-conflict",
            "sessionId": "planned-b",
        }),
    )
    .await;
    assert_eq!(changed_id["type"], "error", "{changed_id}");
    assert_eq!(changed_id["code"], "MALFORMED_FRAME", "{changed_id}");

    let changed_cwd = call(
        &mut socket,
        "session.create",
        json!({
            "cwd": "/tmp/another-project",
            "operationId": "planned-conflict",
            "sessionId": "planned-a",
        }),
    )
    .await;
    assert_eq!(changed_cwd["type"], "error", "{changed_cwd}");
    assert_eq!(changed_cwd["code"], "MALFORMED_FRAME", "{changed_cwd}");
    assert_eq!(
        fakes[0].create_with_session_id_calls.load(Ordering::SeqCst),
        1
    );
}

#[tokio::test]
async fn durable_session_create_rejects_a_mismatched_engine_identity() {
    let (server, store, _core, fakes, _dir) = start().await;
    let issued = store
        .issue("iPhone", Some("account:acct-1:phone-1:dsh".to_string()))
        .unwrap();
    let (mut socket, _) = connect(server.port(), &issued.token, None).await;

    fakes[0]
        .create_identity_mismatch
        .store(true, Ordering::SeqCst);
    let created = call(
        &mut socket,
        "session.create",
        json!({
            "cwd": "/tmp/dsh-project",
            "operationId": "planned-mismatch",
            "sessionId": "planned-strict",
        }),
    )
    .await;
    assert_eq!(created["type"], "error", "{created}");
    assert_eq!(created["code"], "REMOTE_ERROR", "{created}");
    assert!(
        created["message"]
            .as_str()
            .unwrap_or_default()
            .contains("instead of the planned"),
        "{created}"
    );

    let status = call(
        &mut socket,
        "session.operation.status",
        json!({ "operationId": "planned-mismatch" }),
    )
    .await;
    assert_eq!(status["result"]["status"], "failed", "{status}");
    assert!(status["result"].get("sessionId").is_none(), "{status}");
    assert_eq!(
        fakes[0].create_with_session_id_calls.load(Ordering::SeqCst),
        1
    );
}

#[tokio::test]
async fn durable_session_create_rejects_invalid_planned_ids() {
    let (server, store, _core, fakes, _dir) = start().await;
    let issued = store
        .issue("iPhone", Some("account:acct-1:phone-1:dsh".to_string()))
        .unwrap();
    let (mut socket, _) = connect(server.port(), &issued.token, None).await;

    for (index, case) in [
        json!({ "operationId": "bad-blank", "sessionId": "" }),
        json!({ "operationId": "bad-space", "sessionId": "   " }),
        json!({ "operationId": "bad-type", "sessionId": 7 }),
        json!({ "operationId": "bad-prefix", "sessionId": "dsh:planned" }),
    ]
    .into_iter()
    .enumerate()
    {
        let rejected = call(&mut socket, "session.create", case).await;
        assert_eq!(rejected["type"], "error", "case {index}: {rejected}");
        assert_eq!(
            rejected["code"], "MALFORMED_FRAME",
            "case {index}: {rejected}"
        );
    }
    assert_eq!(
        fakes[0].create_with_session_id_calls.load(Ordering::SeqCst),
        0
    );
    assert_eq!(fakes[0].create_calls.load(Ordering::SeqCst), 0);

    // Without a durable operation there is nowhere to replay the identity, so
    // the host refuses instead of silently minting a different session.
    let unscoped = call(
        &mut socket,
        "session.create",
        json!({ "sessionId": "planned-without-operation" }),
    )
    .await;
    assert_eq!(unscoped["type"], "error", "{unscoped}");
    assert_eq!(unscoped["code"], "MALFORMED_FRAME", "{unscoped}");
}

#[tokio::test]
async fn durable_session_create_without_a_planned_id_keeps_the_minted_path() {
    let (server, store, _core, fakes, _dir) = start().await;
    let issued = store
        .issue("iPhone", Some("account:acct-1:phone-1:dsh".to_string()))
        .unwrap();
    let (mut socket, _) = connect(server.port(), &issued.token, None).await;

    let created = call(
        &mut socket,
        "session.create",
        json!({ "operationId": "minted-create" }),
    )
    .await;
    assert_eq!(created["type"], "ok", "{created}");
    assert_eq!(created["result"]["status"], "completed", "{created}");
    assert_eq!(created["result"]["sessionId"], "dsh:peer-created");
    assert_eq!(fakes[0].create_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        fakes[0].create_with_session_id_calls.load(Ordering::SeqCst),
        0
    );
}

#[tokio::test]
async fn planned_session_create_on_an_unsupported_adapter_fails_explicitly() {
    let (server, store, _core, fakes, _dir) = start().await;
    let issued = store.issue("iPhone", None).unwrap();
    let (mut socket, _) = connect(server.port(), &issued.token, None).await;

    let created = call(
        &mut socket,
        "session.create",
        json!({
            "operationId": "codex-planned",
            "engineId": "codex",
            "sessionId": "planned-codex",
        }),
    )
    .await;
    assert_eq!(created["type"], "error", "{created}");
    assert_eq!(created["code"], "REMOTE_ERROR", "{created}");
    assert!(
        created["message"]
            .as_str()
            .unwrap_or_default()
            .contains("create_with_session_id"),
        "{created}"
    );
    assert_eq!(
        fakes[2].create_with_session_id_calls.load(Ordering::SeqCst),
        1,
        "the server must ask the adapter, not fall back to create"
    );
    assert_eq!(
        fakes[2].create_calls.load(Ordering::SeqCst),
        0,
        "an unsupported planned create must not mint a session"
    );

    let status = call(
        &mut socket,
        "session.operation.status",
        json!({ "operationId": "codex-planned", "engineId": "codex" }),
    )
    .await;
    assert_eq!(status["result"]["status"], "failed", "{status}");
}

#[tokio::test]
async fn self_hosted_unscoped_create_names_and_recovers_an_exact_engine() {
    let (server, store, _core, fakes, _dir) = start().await;
    let issued = store.issue("iPhone", None).unwrap();
    let (mut socket, _) = connect(server.port(), &issued.token, None).await;

    let info = call(&mut socket, "host.info", json!({})).await;
    assert!(
        info["result"]["plugin"]["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .any(|capability| capability == "session.create.v1"),
        "{info}"
    );
    let created = call(
        &mut socket,
        "session.create",
        json!({
            "cwd": "/tmp/codex-project",
            "operationId": "unscoped-create",
            "engineId": "codex",
        }),
    )
    .await;
    assert_eq!(created["type"], "ok", "{created}");
    assert_eq!(created["result"]["sessionId"], "codex:peer-created");
    assert_eq!(fakes[2].create_calls.load(Ordering::SeqCst), 1);

    let recovered = call(
        &mut socket,
        "session.operation.status",
        json!({
            "operationId": "unscoped-create",
            "engineId": "codex",
        }),
    )
    .await;
    assert_eq!(recovered["result"]["status"], "completed", "{recovered}");
    assert_eq!(recovered["result"]["sessionId"], "codex:peer-created");

    let scoped = store
        .issue("iPhone", Some("account:acct-1:phone-1:dsh".to_string()))
        .unwrap();
    let (mut scoped_socket, _) = connect(server.port(), &scoped.token, None).await;
    let mismatch = call(
        &mut scoped_socket,
        "session.create",
        json!({
            "operationId": "wrong-engine",
            "engineId": "codex",
        }),
    )
    .await;
    assert_eq!(mismatch["type"], "error", "{mismatch}");
    assert_eq!(mismatch["code"], "MALFORMED_FRAME", "{mismatch}");
}

#[tokio::test]
async fn operation_status_does_not_cross_account_or_agent_scopes() {
    let (server, store, _core, _fakes, _dir) = start().await;
    let owner = store
        .issue("iPhone", Some("account:acct-1:phone-1:dsh".to_string()))
        .unwrap();
    let (mut owner_socket, _) = connect(server.port(), &owner.token, None).await;
    let created = call(
        &mut owner_socket,
        "session.create",
        json!({ "operationId": "private-create" }),
    )
    .await;
    assert_eq!(created["type"], "ok", "{created}");

    let other_account = store
        .issue("iPhone", Some("account:acct-2:phone-2:dsh".to_string()))
        .unwrap();
    let (mut other_account_socket, _) = connect(server.port(), &other_account.token, None).await;
    let hidden = call(
        &mut other_account_socket,
        "session.operation.status",
        json!({ "operationId": "private-create" }),
    )
    .await;
    assert_eq!(hidden["result"]["status"], "unknown", "{hidden}");
    assert!(hidden["result"].get("sessionId").is_none());

    let other_agent = store
        .issue("iPhone", Some("account:acct-1:phone-1:codex".to_string()))
        .unwrap();
    let (mut other_agent_socket, _) = connect(server.port(), &other_agent.token, None).await;
    let hidden = call(
        &mut other_agent_socket,
        "session.operation.status",
        json!({ "operationId": "private-create" }),
    )
    .await;
    assert_eq!(hidden["result"]["status"], "unknown", "{hidden}");
    assert!(hidden["result"].get("sessionId").is_none());
}

#[tokio::test]
async fn missing_operation_is_unknown_and_a_ledger_read_error_is_not_unreceived() {
    let (server, store, _core, _fakes, _dir) = start().await;
    let issued = store
        .issue("iPhone", Some("account:acct-1:phone-1:dsh".to_string()))
        .unwrap();
    let (mut socket, _) = connect(server.port(), &issued.token, None).await;
    let missing = call(
        &mut socket,
        "session.operation.status",
        json!({ "operationId": "never-recorded" }),
    )
    .await;
    assert_eq!(missing["type"], "ok", "{missing}");
    assert_eq!(missing["result"]["status"], "unknown");

    let (corrupt_server, corrupt_store, _core, _fakes, dir) = start().await;
    std::fs::write(dir.path().join("operation-ledger.json"), b"not json").unwrap();
    let issued = corrupt_store
        .issue("iPhone", Some("account:acct-1:phone-1:dsh".to_string()))
        .unwrap();
    let (mut corrupt_socket, _) = connect(corrupt_server.port(), &issued.token, None).await;
    let unreadable = call(
        &mut corrupt_socket,
        "session.operation.status",
        json!({ "operationId": "never-recorded" }),
    )
    .await;
    assert_eq!(unreadable["type"], "error", "{unreadable}");
    assert_eq!(unreadable["code"], "REMOTE_ERROR", "{unreadable}");
}

#[tokio::test]
async fn a_session_row_carries_the_title_model_and_context_ring() {
    // The phone's history sync used to fetch every row's title, model and
    // context with one `session.stats` request each -- 342 sessions meant 342
    // round trips over the relay for three fields the host already had. They
    // ride on the list now, so this pins all three (and that a field the host
    // cannot say stays `null` rather than becoming a made-up zero).
    let (server, store, _core, _fakes, _dir) = start().await;
    let issued = store.issue("iPhone", None).unwrap();
    let (mut socket, _) = connect(server.port(), &issued.token, None).await;

    let sessions = call(&mut socket, "session.list", json!({})).await;
    let items = sessions["result"]["items"].as_array().unwrap();
    let dsh = items
        .iter()
        .find(|row| row["sessionId"] == "dsh:session-1")
        .expect("DSH's session is listed");
    assert_eq!(dsh["title"], "dsh conversation");
    assert_eq!(dsh["model"], "dsh-model");
    assert_eq!(dsh["context"]["window"], 128_000);
    // `pressureTokens`, not the domain type's `used`: this is the same spelling
    // `session.messages` and `session.stats` already put on the wire, and the
    // phone's `ContextPressure` decodes it.
    assert_eq!(dsh["context"]["pressureTokens"], 32_000);
    assert_eq!(dsh["context"]["percent"], 25);
}

#[tokio::test]
async fn session_catalog_is_incremental_without_changing_the_legacy_full_list() {
    let (server, store, core, fakes, _dir) = start().await;
    let issued = store.issue("iPhone", None).unwrap();
    let (mut socket, _) = connect(server.port(), &issued.token, Some("codex")).await;

    let first = call(&mut socket, "session.catalog", json!({})).await;
    assert_eq!(first["type"], "ok", "{first}");
    assert_eq!(first["result"]["complete"], true);
    assert_eq!(first["result"]["reset"], true);
    assert_eq!(first["result"]["items"][0]["sessionId"], "codex:session-1");
    assert_eq!(
        first["result"]["workspaceItems"][0]["workspaceId"],
        "codex:ws-codex"
    );
    let cursor = first["result"]["cursor"].as_str().unwrap().to_string();

    let unchanged = call(&mut socket, "session.catalog", json!({ "cursor": cursor })).await;
    assert_eq!(unchanged["result"]["reset"], false);
    assert!(unchanged["result"]["items"].as_array().unwrap().is_empty());
    assert!(unchanged["result"]["workspaceItems"]
        .as_array()
        .unwrap()
        .is_empty());
    assert_eq!(
        fakes[2].workspace_calls.load(Ordering::SeqCst),
        1,
        "an unchanged running poll should reuse the recent workspace baseline"
    );

    let full = call(&mut socket, "session.list", json!({})).await;
    assert_eq!(full["result"]["items"][0]["sessionId"], "codex:session-1");

    fakes[2].remove_session();
    for _ in 0..50 {
        if !core
            .snapshot()
            .sessions
            .iter()
            .any(|session| session.key.engine == EngineId::Codex)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let delta = call(
        &mut socket,
        "session.catalog",
        json!({ "cursor": unchanged["result"]["cursor"] }),
    )
    .await;
    assert_eq!(delta["result"]["complete"], true);
    assert_eq!(delta["result"]["reset"], false);
    assert_eq!(
        delta["result"]["retiredSessionIds"],
        json!(["codex:session-1"])
    );
}

#[tokio::test]
async fn a_cursor_cannot_cross_device_or_engine_scope() {
    let (server, store, _core, _fakes, _dir) = start().await;
    let first_device = store.issue("iPhone A", None).unwrap();
    let second_device = store.issue("iPhone B", None).unwrap();
    let (mut first, _) = connect(server.port(), &first_device.token, Some("codex")).await;
    let (mut second, _) = connect(server.port(), &second_device.token, Some("codex")).await;
    let (mut dsh, _) = connect(server.port(), &first_device.token, Some("dsh")).await;

    let baseline = call(&mut first, "session.catalog", json!({})).await;
    let cursor = baseline["result"]["cursor"].as_str().unwrap();

    let other_device = call(&mut second, "session.catalog", json!({ "cursor": cursor })).await;
    assert_eq!(other_device["result"]["reset"], true, "{other_device}");
    assert_eq!(
        other_device["result"]["items"][0]["sessionId"],
        "codex:session-1"
    );

    let other_engine = call(&mut dsh, "session.catalog", json!({ "cursor": cursor })).await;
    assert_eq!(other_engine["result"]["reset"], true, "{other_engine}");
    assert_eq!(
        other_engine["result"]["items"][0]["sessionId"],
        "dsh:session-1"
    );
}

#[tokio::test]
async fn peer_authorization_changes_invalidate_the_cursor_namespace() {
    use agi_core::RemotePrefs;

    let (server, store, core, _fakes, _dir) = start().await;
    core.set_remote_prefs(RemotePrefs {
        enabled: true,
        allow_lan: true,
        allow_wan: true,
        allow_all_workspaces: false,
        auto_archive: true,
        workspaces: vec!["/tmp/codex-project".to_string()],
        blocked: Vec::new(),
    });
    let issued = store
        .issue("Peer", Some("peer:acct-1:peer-1:codex".to_string()))
        .unwrap();
    let (mut first, _) = connect(server.port(), &issued.token, Some("codex")).await;
    let baseline = call(&mut first, "session.catalog", json!({})).await;
    let cursor = baseline["result"]["cursor"].as_str().unwrap().to_string();

    core.set_remote_prefs(RemotePrefs {
        enabled: true,
        allow_lan: true,
        allow_wan: true,
        allow_all_workspaces: false,
        auto_archive: true,
        workspaces: vec!["/tmp/claude-project".to_string()],
        blocked: Vec::new(),
    });
    let (mut second, _) = connect(server.port(), &issued.token, Some("codex")).await;
    let after = call(&mut second, "session.catalog", json!({ "cursor": cursor })).await;
    assert_eq!(after["result"]["reset"], true, "{after}");
}

#[tokio::test]
async fn an_incomplete_workspace_read_does_not_create_an_empty_baseline() {
    let (server, store, _core, fakes, _dir) = start().await;
    fakes[2].workspace_fails.store(true, Ordering::SeqCst);
    let issued = store.issue("iPhone", None).unwrap();
    let (mut socket, _) = connect(server.port(), &issued.token, Some("codex")).await;

    let catalog = call(&mut socket, "session.catalog", json!({})).await;
    assert_eq!(catalog["type"], "ok", "{catalog}");
    assert_eq!(catalog["result"]["complete"], false);
    assert_eq!(catalog["result"]["reset"], false);
    assert!(catalog["result"].get("cursor").is_none());
    assert!(catalog["result"]["items"].as_array().unwrap().is_empty());
    assert!(catalog["result"]["retiredSessionIds"]
        .as_array()
        .unwrap()
        .is_empty());

    // The legacy full method remains independent and still returns the row.
    let full = call(&mut socket, "session.list", json!({})).await;
    assert_eq!(full["result"]["items"][0]["sessionId"], "codex:session-1");
}

#[tokio::test]
async fn an_omitted_catalog_payload_is_a_fresh_read_with_content_revision() {
    let (server, store, core, fakes, _dir) = start().await;
    let issued = store.issue("iPhone", None).unwrap();
    let key = SessionKey::new(EngineId::Codex, "session-1");

    // Two records at the same seq: the second is a retained body replacement,
    // which is the only thing that mints a revision. Emit before connecting so
    // the state channel's binary frames do not arrive in the middle of a call.
    fakes[2].record(1, 1, RecordKind::AssistantMessage, Some("first"));
    fakes[2].record(1, 1, RecordKind::AssistantMessage, Some("corrected"));
    let revision = wait_for_revision(&core, &key).await;
    let (mut socket, _) = connect(server.port(), &issued.token, Some("codex")).await;

    // No `payload` key at all: the frame parser turns that into null, and the
    // catalog must read it as an ordinary fresh read.
    let catalog = call_without_payload(&mut socket, "session.catalog").await;
    assert_eq!(catalog["type"], "ok", "{catalog}");
    assert_eq!(catalog["result"]["complete"], true);
    assert_eq!(catalog["result"]["reset"], true);
    assert_eq!(
        catalog["result"]["items"][0]["sessionId"],
        "codex:session-1"
    );
    assert_eq!(catalog["result"]["items"][0]["contentRevision"], revision);

    // An explicit null payload means the same thing.
    let null = call(&mut socket, "session.catalog", json!(null)).await;
    assert_eq!(null["result"]["reset"], true, "{null}");
    assert_eq!(null["result"]["items"][0]["contentRevision"], revision);

    // A non-object, non-null payload is still a malformed frame, not a fresh
    // read: only omission and null are allowed to mean "no cursor".
    let bad = call(
        &mut socket,
        "session.catalog",
        json!(["not", "an", "object"]),
    )
    .await;
    assert_eq!(bad["type"], "error", "{bad}");
    assert_eq!(bad["code"], "MALFORMED_FRAME", "{bad}");
}

#[tokio::test]
async fn a_same_seq_body_replacement_reemits_only_that_catalog_row() {
    let (server, store, core, fakes, _dir) = start().await;
    let issued = store.issue("iPhone", None).unwrap();
    let key = SessionKey::new(EngineId::Codex, "session-1");

    fakes[2].record(1, 1, RecordKind::AssistantMessage, Some("first"));
    fakes[2].record(1, 1, RecordKind::AssistantMessage, Some("second"));
    let first_revision = wait_for_revision(&core, &key).await;
    let (mut socket, _) = connect(server.port(), &issued.token, Some("codex")).await;

    let baseline = call(&mut socket, "session.catalog", json!({})).await;
    assert_eq!(baseline["result"]["reset"], true, "{baseline}");
    assert_eq!(
        baseline["result"]["items"][0]["contentRevision"],
        first_revision
    );
    let cursor = baseline["result"]["cursor"].as_str().unwrap().to_string();

    let unchanged = call(&mut socket, "session.catalog", json!({ "cursor": cursor })).await;
    assert_eq!(unchanged["result"]["reset"], false, "{unchanged}");
    assert!(
        unchanged["result"]["items"].as_array().unwrap().is_empty(),
        "{unchanged}"
    );

    // The summary row does not move; only the retained body identity does.
    fakes[2].record(1, 1, RecordKind::AssistantMessage, Some("third"));
    let second_revision = wait_for_new_revision(&core, &key, &first_revision).await;

    let delta = call(&mut socket, "session.catalog", json!({ "cursor": cursor })).await;
    assert_eq!(delta["result"]["complete"], true, "{delta}");
    assert_eq!(delta["result"]["reset"], false, "{delta}");
    assert_eq!(
        delta["result"]["items"].as_array().unwrap().len(),
        1,
        "only the affected session row should be re-emitted: {delta}"
    );
    assert_eq!(delta["result"]["items"][0]["sessionId"], "codex:session-1");
    assert_eq!(
        delta["result"]["items"][0]["contentRevision"],
        second_revision
    );
    assert_ne!(second_revision, first_revision);
    assert!(delta["result"]["retiredSessionIds"]
        .as_array()
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn session_messages_publishes_a_stable_content_revision_and_keeps_after_seq() {
    let (server, store, core, fakes, _dir) = start().await;
    let issued = store.issue("iPhone", None).unwrap();
    let key = SessionKey::new(EngineId::Codex, "session-1");

    fakes[2].record(1, 1, RecordKind::AssistantMessage, Some("first"));
    fakes[2].record(1, 1, RecordKind::AssistantMessage, Some("corrected"));
    let revision = wait_for_revision(&core, &key).await;
    let (mut socket, _) = connect(server.port(), &issued.token, Some("codex")).await;

    let page = call(
        &mut socket,
        "session.messages",
        json!({ "sessionId": "codex:session-1" }),
    )
    .await;
    assert_eq!(page["type"], "ok", "{page}");
    assert_eq!(page["result"]["contentRevision"], revision);
    assert_eq!(page["result"]["records"].as_array().unwrap().len(), 3);

    // AfterSeq semantics are untouched: a delta still contains only records
    // newer than the named position, with no duplicate or rewind.
    let delta = call(
        &mut socket,
        "session.messages",
        json!({ "sessionId": "codex:session-1", "afterSeq": 1 }),
    )
    .await;
    assert_eq!(delta["type"], "ok", "{delta}");
    assert_eq!(delta["result"]["contentRevision"], revision);
    let seqs: Vec<i64> = delta["result"]["records"]
        .as_array()
        .unwrap()
        .iter()
        .map(|envelope| envelope["event"]["seq"].as_i64().unwrap())
        .collect();
    assert_eq!(seqs, [2, 3]);
}

#[tokio::test]
async fn an_unknown_content_revision_is_never_claimed() {
    let (server, store, _core, _fakes, _dir) = start().await;
    let issued = store.issue("iPhone", None).unwrap();
    let (mut socket, _) = connect(server.port(), &issued.token, Some("codex")).await;

    // No same-seq replacement happened, so Core has no retained identity.
    let page = call(
        &mut socket,
        "session.messages",
        json!({ "sessionId": "codex:session-1" }),
    )
    .await;
    assert!(page["result"].get("contentRevision").is_none(), "{page}");

    let catalog = call(&mut socket, "session.catalog", json!({})).await;
    assert!(
        catalog["result"]["items"][0]
            .get("contentRevision")
            .is_none(),
        "{catalog}"
    );

    // The legacy full list stays exactly as it was: no additive token there.
    let legacy = call(&mut socket, "session.list", json!({})).await;
    assert!(
        legacy["result"]["items"][0]
            .get("contentRevision")
            .is_none(),
        "{legacy}"
    );
}

#[tokio::test]
async fn session_sync_answers_a_batch_and_names_what_it_left_out() {
    // The phone's history sync asks one frame for a window of sessions. What
    // has to hold: the row's `updatedAt` plus a numeric `afterSeq` is enough to
    // answer `unchanged` without a read, a batch that is full names the rest in
    // `remaining` instead of dropping them, and a page comes back in the same
    // shape `session.messages` uses (so the phone's merge code is one code path,
    // not two).
    let (server, store, _core, _fakes, _dir) = start().await;
    let issued = store.issue("iPhone", None).unwrap();
    let (mut socket, _) = connect(server.port(), &issued.token, None).await;

    let sync = call(
        &mut socket,
        "session.sync",
        json!({
            "maxItems": 1,
            "items": [
                {"sessionId": "dsh:session-1", "updatedAt": 1_700_000_000_000_i64, "afterSeq": 10},
                {"sessionId": "claude:session-1", "updatedAt": 0, "afterSeq": 0},
                {"sessionId": "codex:session-1", "updatedAt": 0, "afterSeq": 0},
            ]
        }),
    )
    .await;
    let items = sync["result"]["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "the batch was capped at one item: {sync}");
    assert_eq!(items[0]["sessionId"], "dsh:session-1");
    assert_eq!(items[0]["unchanged"], true);
    let remaining: Vec<&str> = sync["result"]["remaining"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(remaining, vec!["claude:session-1", "codex:session-1"]);

    // A second round asks for the two that were left; each comes back as a page.
    let sync = call(
        &mut socket,
        "session.sync",
        json!({
            "items": [
                {"sessionId": "claude:session-1", "updatedAt": 0, "afterSeq": 0},
                {"sessionId": "codex:session-1", "updatedAt": 0, "afterSeq": 0},
            ]
        }),
    )
    .await;
    let items = sync["result"]["items"].as_array().unwrap();
    assert_eq!(items.len(), 2, "both pages ride in one frame: {sync}");
    for item in items {
        assert!(item["messages"].is_object(), "no page: {item}");
        assert_eq!(
            item["messages"]["records"].as_array().map(Vec::len),
            Some(3),
            "the fake transcript has three records: {item}"
        );
        // `session.sync` deliberately carries no stats: the title and model ride
        // on `session.list`, and a stats call per session is the plugin work this
        // method exists to remove.
        assert!(
            item.get("stats").is_none(),
            "a batch must not pay for stats: {item}"
        );
    }
    assert_eq!(sync["result"]["remaining"], json!([]));
}

#[tokio::test]
async fn session_sync_reports_one_scoped_session_without_losing_the_rest() {
    // A batch is also a place where scope can be widened by accident: asking for
    // another agent's session must fail *that item* and leave the others alone.
    let (server, store, _core, _fakes, _dir) = start().await;
    let issued = store
        .issue("iPhone", Some("account:acct-1:phone-1:dsh".to_string()))
        .unwrap();
    let (mut socket, _) = connect(server.port(), &issued.token, None).await;

    let sync = call(
        &mut socket,
        "session.sync",
        json!({
            "items": [
                {"sessionId": "dsh:session-1", "updatedAt": 0, "afterSeq": 0},
                {"sessionId": "claude:session-1", "updatedAt": 0, "afterSeq": 0},
            ]
        }),
    )
    .await;
    let items = sync["result"]["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert!(items[0]["messages"].is_object(), "DSH's page: {sync}");
    assert_eq!(items[1]["sessionId"], "claude:session-1");
    assert_eq!(items[1]["error"]["code"], "MALFORMED_FRAME");
    assert!(items[1].get("messages").is_none());
}

#[tokio::test]
async fn a_delta_read_returns_only_what_is_new() {
    // `afterSeq` is the phone saying what it already holds. Ignoring it made
    // every incremental sync of a changed session pay for the newest page to
    // receive the one record that was new -- and, worse, made `hasMore` claim
    // older history on every such read.
    let (server, store, _core, _fakes, _dir) = start().await;
    let issued = store.issue("iPhone", None).unwrap();
    let (mut socket, _) = connect(server.port(), &issued.token, None).await;

    // The fake session has records 1, 2 and 3.
    let full = call(
        &mut socket,
        "session.messages",
        json!({ "sessionId": "dsh:session-1", "maxMessages": 200 }),
    )
    .await;
    assert_eq!(full["result"]["records"].as_array().unwrap().len(), 3);
    assert_eq!(full["result"]["asOfSeq"], 3);

    let delta = call(
        &mut socket,
        "session.messages",
        json!({ "sessionId": "dsh:session-1", "maxMessages": 200, "afterSeq": 2 }),
    )
    .await;
    let records = delta["result"]["records"].as_array().unwrap();
    assert_eq!(records.len(), 1, "only seq 3 is new: {delta}");
    assert_eq!(records[0]["event"]["seq"], 3);
    // The log cut still moves: a delta with something new must not make the
    // phone's stored `throughSeq` go backwards.
    assert_eq!(delta["result"]["asOfSeq"], 3);
    // A delta does not claim older history; the phone's own backfill tracks it.
    assert_eq!(delta["result"]["hasMore"], false);

    // Nothing new is an empty page, not an error, and the cut survives it.
    let empty = call(
        &mut socket,
        "session.messages",
        json!({ "sessionId": "dsh:session-1", "maxMessages": 200, "afterSeq": 3 }),
    )
    .await;
    assert_eq!(empty["result"]["records"].as_array().unwrap().len(), 0);
    assert_eq!(empty["result"]["asOfSeq"], 3);

    // Explicit `null` is "I hold nothing" (a reinstall), not "no claim".
    let all = call(
        &mut socket,
        "session.messages",
        json!({ "sessionId": "dsh:session-1", "maxMessages": 200, "afterSeq": null }),
    )
    .await;
    assert_eq!(all["result"]["records"].as_array().unwrap().len(), 3);
}

#[tokio::test]
async fn a_phone_that_registers_live_activity_is_marked_reachable() {
    // A backgrounded phone has no socket, but a running session still reaches
    // it through its lock screen. The roster records the capability when the
    // phone registers a live-activity token, and the window pairs it with
    // "something is running" before it draws the lamp.
    let (server, store, _core, _fakes, _dir) = start().await;
    let issued = store
        .issue("iPhone", Some("iPhone17,1".to_string()))
        .unwrap();
    let (mut socket, _) = connect(server.port(), &issued.token, None).await;

    let answer = call(
        &mut socket,
        "push.register",
        json!({
            "token": "push-token",
            "platform": "ios",
            "liveActivityToken": "live-token",
        }),
    )
    .await;
    assert_eq!(
        answer["type"], "ok",
        "registration was not accepted: {answer}"
    );
    let views = agi_core::DeviceStatusSource::device_views(&*server);
    assert!(
        views.iter().any(|view| view.live_activity),
        "the registration must reach the roster: {views:?}"
    );

    let answer = call(&mut socket, "push.unregister", json!({})).await;
    assert_eq!(answer["type"], "ok", "{answer}");
    let views = agi_core::DeviceStatusSource::device_views(&*server);
    assert!(
        views.iter().all(|view| !view.live_activity),
        "unregistering must put the lamp out: {views:?}"
    );
}

#[tokio::test]
async fn two_phones_with_the_same_name_show_their_models() {
    // One iPhone and one iPad both named "iPhone" used to be two identical
    // rows. The hardware is what tells them apart, and it is only worth
    // showing when the name alone cannot.
    let (server, store, _core, _fakes, _dir) = start().await;
    let first = store
        .issue("iPhone", Some("account:acct:phone-1:dsh".to_string()))
        .unwrap();
    store.describe(&first.device.id, "iPhone17,1").unwrap();
    let second = store
        .issue("iPhone", Some("account:acct:phone-2:dsh".to_string()))
        .unwrap();
    store.describe(&second.device.id, "iPhone18,1").unwrap();

    let views = agi_core::DeviceStatusSource::device_views(&*server);
    let names: Vec<&str> = views.iter().map(|view| view.name.as_str()).collect();
    assert_eq!(
        names,
        vec!["iPhone (iPhone17,1)", "iPhone (iPhone18,1)"],
        "{views:?}"
    );
}

#[tokio::test]
async fn a_generic_name_is_corrected_by_the_hardware() {
    // Before the app reported the idiom, an iPad paired as "iPhone". The name
    // is what the person reads, so the model has to be able to overrule the
    // generic name -- but not a name the person chose.
    let (server, store, _core, _fakes, _dir) = start().await;
    let ipad = store
        .issue("iPhone", Some("account:acct:phone-1:dsh".to_string()))
        .unwrap();
    store.describe(&ipad.device.id, "iPad13,18").unwrap();
    let named = store
        .issue("Studio iPad", Some("account:acct:phone-2:dsh".to_string()))
        .unwrap();
    store.describe(&named.device.id, "iPhone17,1").unwrap();

    let views = agi_core::DeviceStatusSource::device_views(&*server);
    let names: Vec<&str> = views.iter().map(|view| view.name.as_str()).collect();
    assert_eq!(names, vec!["iPad", "Studio iPad"], "{views:?}");
}

#[tokio::test]
async fn the_same_phone_paired_twice_merges_before_it_reconnects() {
    // The iPhone was paired locally months ago and through its account later.
    // The account record only learns the hardware when the phone next says
    // hello; until then the local record's model is the only thing that knows
    // this is one phone, and the list must not show it twice.
    let (server, store, _core, _fakes, _dir) = start().await;
    store
        .issue("iPhone", Some("iPhone17,1".to_string()))
        .unwrap();
    let account = store
        .issue("iPhone", Some("account:acct:phone-1:dsh".to_string()))
        .unwrap();

    let views = agi_core::DeviceStatusSource::device_views(&*server);
    assert_eq!(views.len(), 1, "{views:?}");
    assert_eq!(views[0].name, "iPhone");
    assert_eq!(views[0].model.as_deref(), Some("iPhone17,1"));
    assert_eq!(
        views[0].id, account.device.id,
        "the account record stays canonical"
    );
}

#[tokio::test]
async fn the_device_list_shows_phones_not_this_computer() {
    // The tray listed every live record in the roster: the computer's own
    // account device (named after the Mac), the same iPhone twice (paired
    // locally once, then through its account), and an iPad stuck as "Phone"
    // because the relay that minted its token had no name for it. The list
    // should be one row per phone, named for what the phone says it is.
    let (server, store, _core, _fakes, _dir) = start().await;
    let host_name = store.host_name();
    // Signing in provisions a device for this computer itself.
    store
        .issue(&host_name, Some("account:acct:self:dsh".to_string()))
        .unwrap();
    // The same iPhone, first paired locally, then through its account.
    store
        .issue("iPhone", Some("iPhone17,1".to_string()))
        .unwrap();
    let linked = store
        .issue("iPhone", Some("account:acct:phone-1:dsh".to_string()))
        .unwrap();
    store.describe(&linked.device.id, "iPhone17,1").unwrap();
    // The iPad's token came from a relay that did not know its name.
    let ipad = store
        .issue("Phone", Some("account:acct:phone-2:dsh".to_string()))
        .unwrap();
    store.describe(&ipad.device.id, "iPad13,18").unwrap();

    let views = agi_core::DeviceStatusSource::device_views(&*server);
    let names: Vec<&str> = views.iter().map(|view| view.name.as_str()).collect();
    assert_eq!(names, vec!["iPhone", "iPad"], "{views:?}");
    assert!(
        views.iter().all(|view| view.name != host_name),
        "the computer itself is not a phone: {views:?}"
    );
    // The merged row kept the account-backed id: a later rotation revokes the
    // local pairing's token, and the account record is the one that stays live.
    let iphone = views.iter().find(|view| view.name == "iPhone").unwrap();
    assert_eq!(iphone.id, linked.device.id);
    assert_eq!(iphone.model.as_deref(), Some("iPhone17,1"));
}

#[tokio::test]
async fn a_renamed_computer_is_still_not_a_phone() {
    // The roster's `hostName` is from first launch; the account provisioned this
    // computer under the name it had when it signed in. After a rename the two
    // spellings differ, and the computer itself came back as a phone row. The
    // machine's current name is filtered too, not just the stored one.
    let (server, store, _core, _fakes, _dir) = start().await;
    store
        .issue(
            &agi_platform::host_name(),
            Some("account:acct:self:dsh".to_string()),
        )
        .unwrap();
    store
        .issue("iPhone", Some("iPhone17,1".to_string()))
        .unwrap();

    let views = agi_core::DeviceStatusSource::device_views(&*server);
    let names: Vec<&str> = views.iter().map(|view| view.name.as_str()).collect();
    assert_eq!(names, vec!["iPhone"], "{views:?}");
}

#[tokio::test]
async fn a_diagnostic_pairing_is_not_a_phone() {
    // A pairing test drives the real `/pair` route with its own name and model,
    // and its token stays live in the roster afterwards. The tray drew every
    // live record as a phone, so a one-off probe left a third row ("Diag")
    // beside the iPhone and the iPad that the account actually has.
    let (server, store, _core, _fakes, _dir) = start().await;
    let probe = store.issue("Diag", Some("diag".to_string())).unwrap();
    store.describe(&probe.device.id, "diag").unwrap();
    store
        .issue("iPhone", Some("iPhone17,1".to_string()))
        .unwrap();

    let views = agi_core::DeviceStatusSource::device_views(&*server);
    let names: Vec<&str> = views.iter().map(|view| view.name.as_str()).collect();
    assert_eq!(names, vec!["iPhone"], "{views:?}");
}

#[tokio::test]
async fn another_computers_peer_token_is_not_a_phone() {
    // Same roster, same live token: a peer token minted for a remote computer
    // is not a phone, whatever name that computer has.
    let (server, store, _core, _fakes, _dir) = start().await;
    let peer = store
        .issue(
            "VM-0-12-opencloudo",
            Some("peer:acct:peer-1:dsh".to_string()),
        )
        .unwrap();
    store.describe(&peer.device.id, "agi-peer").unwrap();

    let views = agi_core::DeviceStatusSource::device_views(&*server);
    assert!(views.is_empty(), "{views:?}");
}

#[tokio::test]
async fn a_phone_this_host_cannot_name_still_shows() {
    // The filter is what a record denies being, not what it proves: Android
    // reports a marketing model (`Pixel 8`) and a person may rename any phone,
    // so an unrecognised model has to stay in the list.
    let (server, store, _core, _fakes, _dir) = start().await;
    store.issue("Android", Some("Pixel 8".to_string())).unwrap();

    let views = agi_core::DeviceStatusSource::device_views(&*server);
    let names: Vec<&str> = views.iter().map(|view| view.name.as_str()).collect();
    assert_eq!(names, vec!["Android"], "{views:?}");
}

#[tokio::test]
async fn an_unscoped_phone_sees_the_legacy_agents() {
    // The older contract: a token with no marker is "the owner's phone", and it
    // saw the three lists before there was a choice to make. OpenCode is opt-in,
    // so an old build that cannot name it keeps the three it knows.
    let (server, store, _core, _fakes, _dir) = start().await;
    let issued = store.issue("iPhone", None).unwrap();
    let (mut socket, _) = connect(server.port(), &issued.token, None).await;

    let sessions = call(&mut socket, "session.list", json!({})).await;
    assert_eq!(
        sessions["result"]["items"].as_array().unwrap().len(),
        3,
        "an unscoped connection lists the legacy agents: {sessions}"
    );

    let workspaces = call(&mut socket, "workspace.list", json!({})).await;
    assert_eq!(
        workspaces["type"], "ok",
        "workspace.list failed: {workspaces}"
    );
    let rows = workspaces["result"]["items"].as_array().unwrap();
    assert_eq!(rows.len(), 3, "one workspace per agent: {workspaces}");
    assert_eq!(workspaces["result"]["complete"], true);
}

#[tokio::test]
async fn a_paired_phone_can_ask_for_the_antigravity_agent_on_the_socket() {
    let (server, store, _core, _fakes, _dir) = start().await;
    let issued = store.issue("iPhone", None).unwrap();
    let (mut socket, _) = connect(server.port(), &issued.token, Some("antigravity")).await;

    let sessions = call(&mut socket, "session.list", json!({})).await;
    let items = sessions["result"]["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "only Antigravity's session: {sessions}");
    assert!(items[0]["sessionId"]
        .as_str()
        .unwrap()
        .starts_with("antigravity:"));

    let workspaces = call(&mut socket, "workspace.list", json!({})).await;
    assert_eq!(
        workspaces["type"], "ok",
        "workspace.list failed: {workspaces}"
    );
    let rows = workspaces["result"]["items"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["engine"], "antigravity");
}

#[tokio::test]
async fn a_token_scoped_to_one_agent_sees_only_that_agent() {
    // What the account flow mints: `account:<account>:<phone>:<engine>`.
    let (server, store, _core, _fakes, _dir) = start().await;
    let issued = store
        .issue("iPhone", Some("account:acct-1:phone-1:dsh".to_string()))
        .unwrap();
    let (mut socket, _) = connect(server.port(), &issued.token, None).await;

    let sessions = call(&mut socket, "session.list", json!({})).await;
    let items = sessions["result"]["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "only DSH's session: {sessions}");
    assert!(items[0]["sessionId"].as_str().unwrap().starts_with("dsh:"));

    // The bug this file exists for: two folders from two other agents, drawn
    // under DSH's as empty headings.
    let workspaces = call(&mut socket, "workspace.list", json!({})).await;
    assert_eq!(
        workspaces["type"], "ok",
        "workspace.list failed: {workspaces}"
    );
    let rows = workspaces["result"]["items"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "only DSH's workspace: {workspaces}");
    assert_eq!(rows[0]["workspaceId"], "dsh:ws-dsh");
    assert_eq!(rows[0]["engine"], "dsh");
    assert_eq!(rows[0]["title"], "dsh project");
    assert_eq!(rows[0]["sessionIds"], json!(["dsh:session-1"]));
    assert_eq!(workspaces["result"]["complete"], true);
}

#[tokio::test]
async fn a_paired_phone_can_ask_for_an_agent_on_the_socket() {
    // A phone that paired by scanning a code has a plain token. It names the
    // agent in `hello` because there is no relay brokering a scoped one.
    let (server, store, _core, _fakes, _dir) = start().await;
    let issued = store.issue("iPhone", None).unwrap();
    let (mut socket, _) = connect(server.port(), &issued.token, Some("claude")).await;

    let sessions = call(&mut socket, "session.list", json!({})).await;
    let items = sessions["result"]["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "only Claude's session: {sessions}");
    assert!(items[0]["sessionId"]
        .as_str()
        .unwrap()
        .starts_with("claude:"));

    let workspaces = call(&mut socket, "workspace.list", json!({})).await;
    assert_eq!(
        workspaces["type"], "ok",
        "workspace.list failed: {workspaces}"
    );
    let rows = workspaces["result"]["items"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["engine"], "claude");

    // And the connection says which agent it ended up bound to.
    let info = call(&mut socket, "host.info", json!({})).await;
    assert_eq!(info["result"]["engine"], "claude");
}

#[tokio::test]
async fn a_scoped_token_cannot_be_widened_by_the_hello() {
    // The promise is about what leaves the machine: a phone holding a DSH-scoped
    // token must not reach Claude by asking for it at handshake time.
    let (server, store, _core, _fakes, _dir) = start().await;
    let issued = store
        .issue("iPhone", Some("account:acct-1:phone-1:dsh".to_string()))
        .unwrap();
    let (mut socket, _) = connect(server.port(), &issued.token, Some("claude")).await;

    let sessions = call(&mut socket, "session.list", json!({})).await;
    let items = sessions["result"]["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "the token's choice wins: {sessions}");
    assert!(items[0]["sessionId"].as_str().unwrap().starts_with("dsh:"));
}

#[tokio::test]
async fn another_agents_session_cannot_be_read_by_naming_it() {
    let (server, store, _core, _fakes, _dir) = start().await;
    let issued = store
        .issue("iPhone", Some("account:acct-1:phone-1:dsh".to_string()))
        .unwrap();
    let (mut socket, _) = connect(server.port(), &issued.token, None).await;

    // A session that exists on this machine, and an id the phone could have
    // read off an older, unscoped connection.
    let refused = call(
        &mut socket,
        "session.messages",
        json!({ "sessionId": "codex:session-1", "maxMessages": 10 }),
    )
    .await;
    assert_eq!(
        refused["type"], "error",
        "another agent's transcript must not be served: {refused}"
    );

    // The same call for its own agent is answered.
    let served = call(
        &mut socket,
        "session.messages",
        json!({ "sessionId": "dsh:session-1", "maxMessages": 10 }),
    )
    .await;
    assert_eq!(served["type"], "ok", "own agent stays readable: {served}");
}

/// A phone that was away while a turn ran asks for what it missed.
///
/// The state channel only carries what is happening now, so this is the only way
/// back to the intervals that came and went while the socket was down.
#[tokio::test]
async fn a_turn_that_streamed_is_replayed_to_a_phone_that_missed_it() {
    let (server, store, core, fakes, _dir) = start().await;
    let dsh = &fakes[0];
    dsh.record(1, 3, RecordKind::TurnStart, None);
    dsh.record(2, 3, RecordKind::ToolCall, None);
    dsh.record(3, 3, RecordKind::AssistantMessage, Some("我先看一下…"));
    dsh.record(4, 3, RecordKind::ToolCall, None);
    dsh.record(5, 3, RecordKind::AssistantMessage, Some("改好了。"));

    // The kernel ingests engine events on its own task.
    let key = SessionKey::new(EngineId::Dsh, "session-1");
    for _ in 0..50 {
        if core
            .stream_of(&key)
            .is_some_and(|replay| replay.entries.len() == 5)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let issued = store.issue("iPhone", None).unwrap();
    let (mut socket, _) = connect(server.port(), &issued.token, None).await;
    let answered = call(
        &mut socket,
        "session.stream",
        json!({ "sessionId": "dsh:session-1" }),
    )
    .await;

    assert_eq!(answered["type"], "ok", "{answered}");
    let result = &answered["result"];
    assert_eq!(result["sessionId"], "dsh:session-1");
    assert_eq!(result["turn"], 3);
    // The state on the wire now, not the state the turn ended in.
    assert_eq!(result["state"], 5, "narration is code 5");
    assert_eq!(result["truncated"], false);

    let entries = result["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 5, "{result}");
    assert_eq!(entries[0]["state"], 1, "the turn opened thinking");
    assert_eq!(entries[1]["state"], 2, "then a tool ran");
    assert_eq!(entries[2]["text"], "我先看一下…");
    assert_eq!(entries[4]["text"], "改好了。");
    // Intervals are handed back oldest first, which is the order to draw them in.
    let intervals: Vec<u64> = entries
        .iter()
        .map(|entry| entry["interval"].as_u64().unwrap())
        .collect();
    assert!(
        intervals.windows(2).all(|pair| pair[0] < pair[1]),
        "{intervals:?}"
    );
    assert!(
        entries.iter().all(|entry| entry["final"] == false),
        "the turn is still running"
    );
}

/// A session that never ran a turn has nothing to replay, and saying so is not
/// an error: every session that predates this build is that case.
#[tokio::test]
async fn a_session_with_no_journal_replays_empty() {
    let (server, store, _core, _fakes, _dir) = start().await;
    let issued = store.issue("iPhone", None).unwrap();
    let (mut socket, _) = connect(server.port(), &issued.token, None).await;

    let answered = call(
        &mut socket,
        "session.stream",
        json!({ "sessionId": "dsh:session-1" }),
    )
    .await;
    assert_eq!(answered["type"], "ok", "{answered}");
    assert_eq!(answered["result"]["entries"].as_array().unwrap().len(), 0);
    assert_eq!(answered["result"]["state"], 0, "idle");
    assert_eq!(answered["result"]["truncated"], false);
    assert_eq!(answered["result"]["turn"], Value::Null);

    // No session id at all is a broken frame, the same as every other
    // per-session method.
    let broken = call(&mut socket, "session.stream", json!({})).await;
    assert_eq!(broken["type"], "error", "{broken}");
    assert_eq!(broken["code"], "MALFORMED_FRAME");
}

#[tokio::test]
async fn another_agents_stream_cannot_be_replayed_by_naming_it() {
    let (server, store, _core, _fakes, _dir) = start().await;
    let issued = store
        .issue("iPhone", Some("account:acct-1:phone-1:dsh".to_string()))
        .unwrap();
    let (mut socket, _) = connect(server.port(), &issued.token, None).await;

    let refused = call(
        &mut socket,
        "session.stream",
        json!({ "sessionId": "codex:session-1" }),
    )
    .await;
    assert_eq!(
        refused["type"], "error",
        "another agent's turn must not be replayed: {refused}"
    );

    // The same call for its own agent is answered.
    let served = call(
        &mut socket,
        "session.stream",
        json!({ "sessionId": "dsh:session-1" }),
    )
    .await;
    assert_eq!(served["type"], "ok", "own agent stays readable: {served}");
}

#[tokio::test]
async fn another_agents_approval_is_not_listed_nor_answerable() {
    let (server, store, core, fakes, _dir) = start().await;
    for (index, fake) in fakes.iter().enumerate() {
        fake.ask(Interaction {
            id: format!("approval-{index}"),
            session: Some(SessionKey::new(fake.id, "session-1")),
            kind: agi_protocol::domain::InteractionKind::Approval,
            title: "bash".to_string(),
            detail: Some(format!("from {}", fake.id.as_str())),
            requested_at: 1,
            questions: Vec::new(),
        });
    }
    // The kernel ingests engine events on its own task.
    for _ in 0..50 {
        if core.snapshot().interactions.len() == fakes.len() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        core.snapshot().interactions.len(),
        fakes.len(),
        "the fakes never landed"
    );

    let issued = store
        .issue("iPhone", Some("account:acct-1:phone-1:dsh".to_string()))
        .unwrap();
    let (mut socket, _) = connect(server.port(), &issued.token, None).await;

    let pending = call(&mut socket, "interactions.pending", json!({})).await;
    assert_eq!(pending["type"], "ok", "pending failed: {pending}");
    let approvals = pending["result"]["approvals"].as_array().unwrap();
    assert_eq!(approvals.len(), 1, "only DSH's approval: {pending}");
    assert_eq!(approvals[0]["sessionId"], "dsh:session-1");

    // Answering one that was never listed is refused, so an approval cannot
    // land on the wrong agent's turn.
    let refused = call(
        &mut socket,
        "approval.answer",
        json!({ "requestId": "approval-1", "outcome": "rejected" }),
    )
    .await;
    assert_eq!(
        refused["type"], "error",
        "another agent's approval must not be answerable: {refused}"
    );
}

/// Open the phone socket and complete the handshake, optionally asking for an
/// agent.
async fn connect(
    port: u16,
    token: &str,
    engine: Option<&str>,
) -> (
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>,
    Value,
) {
    let (mut socket, _) = connect_async(format!("ws://127.0.0.1:{port}/mizar/v1/ws"))
        .await
        .unwrap();
    let mut hello = json!({
        "v": 1, "type": "hello", "id": "h1",
        "payload": { "token": token, "appVersion": "0.1.0" }
    });
    if let Some(engine) = engine {
        hello["engine"] = json!(engine);
    }
    socket.send(Message::Text(hello.to_string())).await.unwrap();

    let welcome = next(&mut socket).await;
    (socket, welcome)
}

async fn next_engine_status(
    socket: &mut tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>,
    engine: &str,
) -> Value {
    tokio::time::timeout(Duration::from_secs(6), async {
        loop {
            let message = socket
                .next()
                .await
                .expect("the phone socket closed")
                .unwrap();
            let Message::Text(text) = message else {
                continue;
            };
            let value: Value = serde_json::from_str(&text).unwrap();
            if value["type"] == "event"
                && value["event"] == "engine_status"
                && value["data"]["status"]["engine"] == engine
            {
                return value;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no engine_status frame for {engine}"))
}

async fn expect_no_engine_status(
    socket: &mut tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>,
    engine: &str,
    duration: Duration,
) {
    let deadline = tokio::time::Instant::now() + duration;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return;
        }
        let message = match tokio::time::timeout(remaining, socket.next()).await {
            Err(_) => return,
            Ok(Some(Ok(message))) => message,
            Ok(Some(Err(error))) => panic!("the phone socket failed: {error}"),
            Ok(None) => panic!("the phone socket closed"),
        };
        let Message::Text(text) = message else {
            continue;
        };
        let value: Value = serde_json::from_str(&text).unwrap();
        assert!(
            !(value["type"] == "event"
                && value["event"] == "engine_status"
                && value["data"]["status"]["engine"] == engine),
            "a stable {engine} status was repeated: {value}"
        );
    }
}

fn assert_engine_status(event: &Value, engine: &str, connected: bool, engaged: bool, detail: &str) {
    assert_eq!(event["type"], "event", "{event}");
    assert_eq!(event["event"], "engine_status", "{event}");
    assert!(event.get("id").is_none(), "{event}");
    let status = &event["data"]["status"];
    assert!(status.get("id").is_none(), "{event}");
    assert_eq!(status["engine"], engine, "{event}");
    assert_eq!(status["connected"], connected, "{event}");
    assert_eq!(status["engaged"], engaged, "{event}");
    assert_eq!(status["configured"], true, "{event}");
    assert_eq!(status["available"], true, "{event}");
    assert_eq!(status["detail"], detail, "{event}");
}

/// One call, answered.
async fn call(
    socket: &mut tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>,
    method: &str,
    payload: Value,
) -> Value {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let id = format!("m{}", NEXT.fetch_add(1, Ordering::Relaxed));
    socket
        .send(Message::Text(
            json!({ "v": 1, "type": method, "id": id, "payload": payload }).to_string(),
        ))
        .await
        .unwrap();
    loop {
        let value = next(socket).await;
        if value.get("id").and_then(Value::as_str) == Some(&id) {
            return value;
        }
        // An event (an approval, a state notice) is not this call's answer.
    }
}

/// Read one frame.
async fn next(
    socket: &mut tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>,
) -> Value {
    let message = tokio::time::timeout(Duration::from_secs(3), socket.next())
        .await
        .expect("the host sent nothing")
        .expect("the socket closed")
        .unwrap();
    serde_json::from_str(&message.into_text().unwrap()).unwrap()
}

/// One call whose frame has no `payload` key at all.
///
/// The catalog treats an omitted payload like `{}`; the only way to prove that
/// is to omit the key rather than send `null`.
async fn call_without_payload(
    socket: &mut tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>,
    method: &str,
) -> Value {
    let id = "m-no-payload";
    socket
        .send(Message::Text(
            json!({ "v": 1, "type": method, "id": id }).to_string(),
        ))
        .await
        .unwrap();
    loop {
        let value = next(socket).await;
        if value.get("id").and_then(Value::as_str) == Some(id) {
            return value;
        }
    }
}

/// Wait until Core has retained a same-seq replacement for one session.
async fn wait_for_revision(core: &Core, key: &SessionKey) -> String {
    for _ in 0..200 {
        if let Some(revision) = core.session_history_revision(key) {
            return revision;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("core never retained a history revision for {key}");
}

/// Wait for a replacement token that differs from a previously observed one.
async fn wait_for_new_revision(core: &Core, key: &SessionKey, previous: &str) -> String {
    for _ in 0..200 {
        if let Some(revision) = core.session_history_revision(key) {
            if revision != previous {
                return revision;
            }
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("core never retained a new history revision for {key}");
}

#[tokio::test]
async fn the_hello_probe_still_answers_for_a_phone_that_has_not_paired() {
    // The picker reads this before it can open a socket, so it must keep
    // answering without a token.
    let (server, _store, _core, _fakes, _dir) = start().await;
    let (status, body) = http(server.port(), "GET", "/mizar/v1/hello", "").await;
    assert_eq!(status, 200);
    let value: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(value["hostName"], "test-host");
}

/// A peer is confined to the sessions it created and the operator's workspaces.
#[tokio::test]
async fn a_peer_only_sees_its_own_sessions_and_allowed_workspaces() {
    use agi_core::RemotePrefs;

    let (server, store, core, fakes, dir) = start().await;
    server.load_peer_sessions(dir.path().join("peer-sessions.json"));
    core.set_remote_prefs(RemotePrefs {
        enabled: true,
        allow_lan: true,
        allow_wan: true,
        allow_all_workspaces: false,
        auto_archive: true,
        workspaces: vec!["/tmp/dsh-project".to_string()],
        blocked: Vec::new(),
    });
    let issued = store
        .issue("Peer", Some("peer:acct-1:peer-1:dsh".to_string()))
        .unwrap();
    let (mut socket, _) = connect(server.port(), &issued.token, None).await;

    // The host has DSH's session-1, but the peer did not create it.
    let sessions = call(&mut socket, "session.list", json!({})).await;
    assert_eq!(
        sessions["result"]["items"].as_array().unwrap().len(),
        0,
        "a new peer owns nothing: {sessions}"
    );
    let refused = call(
        &mut socket,
        "session.messages",
        json!({ "sessionId": "dsh:session-1" }),
    )
    .await;
    assert_eq!(refused["type"], "error", "another session must be refused");

    // A path outside the allowlist is refused before the engine is touched.
    let outside = call(
        &mut socket,
        "session.create",
        json!({ "cwd": "/tmp/not-allowed" }),
    )
    .await;
    assert_eq!(outside["type"], "error");
    assert_eq!(outside["code"], "WORKSPACE_NOT_ALLOWED");

    // The allowlisted path creates a session the peer now owns.
    let created = call(
        &mut socket,
        "session.create",
        json!({ "cwd": "/tmp/dsh-project" }),
    )
    .await;
    assert_eq!(
        created["type"], "ok",
        "the allowed workspace creates: {created}"
    );
    let owned = created["result"]["sessionId"].as_str().unwrap().to_string();
    let served = call(
        &mut socket,
        "session.messages",
        json!({ "sessionId": owned }),
    )
    .await;
    assert_eq!(
        served["type"], "ok",
        "the peer's own session stays readable"
    );

    // Another agent's approval is not this peer's to see; one on its own
    // session is.
    fakes[0].ask(Interaction {
        id: "approval-other".to_string(),
        session: Some(SessionKey::new(EngineId::Dsh, "session-1")),
        kind: agi_protocol::domain::InteractionKind::Approval,
        title: "bash".to_string(),
        detail: Some("another session".to_string()),
        requested_at: 1,
        questions: Vec::new(),
    });
    let owned_key: SessionKey = owned.parse().unwrap();
    fakes[0].ask(Interaction {
        id: "approval-owned".to_string(),
        session: Some(owned_key),
        kind: agi_protocol::domain::InteractionKind::Approval,
        title: "bash".to_string(),
        detail: Some("my session".to_string()),
        requested_at: 2,
        questions: Vec::new(),
    });
    for _ in 0..50 {
        if core.snapshot().interactions.len() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let pending = call(&mut socket, "interactions.pending", json!({})).await;
    assert_eq!(pending["type"], "ok", "pending failed: {pending}");
    let approvals = pending["result"]["approvals"].as_array().unwrap();
    assert_eq!(
        approvals.len(),
        1,
        "only the peer's own approval: {pending}"
    );
    assert_eq!(approvals[0]["requestId"], "approval-owned");

    // The ownership map is on disk for a restart.
    let saved = std::fs::read_to_string(dir.path().join("peer-sessions.json")).unwrap();
    assert!(saved.contains(&owned), "peer ownership survives: {saved}");

    let workspaces = call(&mut socket, "workspace.list", json!({})).await;
    assert_eq!(
        workspaces["type"], "ok",
        "workspace.list failed: {workspaces}"
    );
    let rows = workspaces["result"]["items"]
        .as_array()
        .unwrap_or_else(|| panic!("workspace.list shape: {workspaces}"));
    assert_eq!(
        rows.len(),
        1,
        "only the allowed DSH workspace: {workspaces}"
    );
    assert_eq!(rows[0]["path"], "/tmp/dsh-project");
    assert!(
        rows[0].get("sessionIds").is_none(),
        "peer must not see other sessions"
    );
}

/// The whole path, through the real relay.
///
/// This is the only test in the crate that starts another process: the relay is
/// a Node program, and the phone reaches the computer through it exactly the way
/// the app does -- upgrade, binary/JSON `ws-msg` framing, the local listener,
/// and back. A stand-in relay would prove the desktop's side of the protocol and
/// nothing about the relay's, which is where the transfer's real cost lives.
///
/// Ignored by default because it needs `cd dsh-relay && npm run build` and a
/// `node` on PATH; run it with:
///
///     cargo test -p agi-mizar --test agent_scope -- --ignored a_phone_reaches
#[tokio::test]
#[ignore = "needs the relay built (cd dsh-relay && npm run build) and node on PATH"]
async fn a_phone_reaches_the_host_through_the_real_relay() {
    use std::process::Stdio;
    use tokio::process::Command;

    let (server, store, _core, _fakes, _dir) = start().await;
    let issued = store.issue("iPhone", None).unwrap();

    // `MIZAR_E2E_RELAY_URL` runs the same test through a deployed relay (the
    // production one, for a release check); without it, a throwaway relay is
    // started from `dsh-relay/lib`.
    let deployed = std::env::var("MIZAR_E2E_RELAY_URL").ok();
    let mut relay = None;
    let base = match deployed {
        Some(url) => url.trim_end_matches('/').to_string(),
        None => {
            // A free port for the relay: bind, read, release. The race is
            // theoretical on a test machine and a fixed port would collide with
            // a developer's own relay.
            let probe = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let relay_port = probe.local_addr().unwrap().port();
            drop(probe);

            let relay_dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../../dsh-relay");
            assert!(
                std::path::Path::new(relay_dir)
                    .join("lib/index.js")
                    .exists(),
                "build the relay first: cd dsh-relay && npm run build"
            );
            relay = Some(
                Command::new("node")
                    .arg("lib/index.js")
                    .current_dir(relay_dir)
                    .env("MIZAR_RELAY_HOST", "127.0.0.1")
                    .env("MIZAR_RELAY_PORT", relay_port.to_string())
                    .env("MIZAR_RELAY_PROBE_PORT", "0")
                    .env("MIZAR_RELAY_STUN_PORT", "0")
                    .env("MIZAR_RELAY_TRUST_PROXY", "0")
                    .env("MIZAR_RELAY_REQUEST_TIMEOUT", "10000")
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .kill_on_drop(true)
                    .spawn()
                    .expect("node could not start the relay"),
            );

            // Wait for the listener. A successful connect is the whole
            // readiness signal: the relay binds before it serves anything.
            let mut ready = false;
            for _ in 0..100 {
                if tokio::net::TcpStream::connect(("127.0.0.1", relay_port))
                    .await
                    .is_ok()
                {
                    ready = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            assert!(ready, "the relay never started listening");
            format!("http://127.0.0.1:{relay_port}")
        }
    };

    // The desktop dials the relay; the relay tells it the room.
    let client = agi_mizar::RelayClient::new(base, "e2e-tunnel-token-0123456789", server.port());
    tokio::spawn({
        let client = Arc::clone(&client);
        async move { client.run().await }
    });
    let mut phone_base = None;
    for _ in 0..100 {
        if let Some(base) = client.phone_base_url() {
            phone_base = Some(base);
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let phone_base = phone_base.expect("the tunnel never joined a room");
    let url = format!(
        "{}/mizar/v1/ws",
        phone_base
            .replacen("https://", "wss://", 1)
            .replacen("http://", "ws://", 1)
    );

    let (mut phone, _) = connect_to(&url).await;
    phone
        .send(Message::Text(
            json!({ "v": 1, "type": "hello", "id": "h1", "token": issued.token }).to_string(),
        ))
        .await
        .unwrap();
    let welcome = read_json(&mut phone).await;
    assert_eq!(welcome["type"], "welcome", "handshake failed: {welcome}");

    // One batched read, through the relay, answered by the real server.
    phone
        .send(Message::Text(
            json!({
                "v": 1, "type": "session.sync", "id": "s1",
                "payload": {
                    "items": [
                        { "sessionId": "dsh:session-1", "updatedAt": 0, "afterSeq": 0 },
                        { "sessionId": "claude:session-1", "updatedAt": 0, "afterSeq": 0 }
                    ]
                }
            })
            .to_string(),
        ))
        .await
        .unwrap();
    let answer = read_json(&mut phone).await;
    assert_eq!(
        answer["type"], "ok",
        "session.sync failed through the relay: {answer}"
    );
    assert_eq!(
        answer["result"]["items"].as_array().map(Vec::len),
        Some(2),
        "both pages should ride in one frame: {answer}"
    );
    for item in answer["result"]["items"].as_array().unwrap() {
        assert!(item["messages"].is_object(), "no page for {item}");
    }

    // A burst of batched reads. Before 0.3.7 the relay priced every bridged
    // frame as a request -- 300 a minute with a burst of 50 -- and dropped
    // everything past the burst without telling the phone, so forty syncs (eighty
    // frames) would have hung. This is the regression that must not come back.
    for index in 0..40 {
        phone
            .send(Message::Text(
                json!({
                    "v": 1, "type": "session.sync", "id": format!("burst-{index}"),
                    "payload": {
                        "items": [
                            { "sessionId": "dsh:session-1", "updatedAt": 0, "afterSeq": 0 }
                        ]
                    }
                })
                .to_string(),
            ))
            .await
            .unwrap();
    }
    for index in 0..40 {
        let answer = read_json(&mut phone).await;
        assert_eq!(
            answer["type"], "ok",
            "burst frame {index} was dropped: {answer}"
        );
    }

    if let Some(mut relay) = relay {
        let _ = relay.kill().await;
    }
}

/// Puts the three engine-home variables back when it is dropped.
struct Homes(Vec<(&'static str, Option<std::ffi::OsString>)>);

impl Homes {
    fn capture(keys: [&'static str; 3]) -> Self {
        Self(
            keys.into_iter()
                .map(|key| (key, std::env::var_os(key)))
                .collect(),
        )
    }
}

impl Drop for Homes {
    fn drop(&mut self) {
        for (key, value) in &self.0 {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
    }
}

/// The skill table the phone's command palette draws.
///
/// The scan resolves the three engine homes through `agi_platform`, so this test
/// points `DSH_HOME` / `CLAUDE_CONFIG_DIR` / `CODEX_HOME` at a temporary
/// directory (nothing else in this binary reads them, and [`Homes`] restores
/// them even when an assertion fails) and drives the real WebSocket.
#[tokio::test]
async fn a_phone_syncs_the_skill_table_incrementally() {
    let (server, store, _core, _fakes, _dir) = start().await;
    let homes = tempfile::tempdir().unwrap();
    let _homes = Homes::capture(["DSH_HOME", "CLAUDE_CONFIG_DIR", "CODEX_HOME"]);
    for (engine, key) in [
        (EngineId::Dsh, "DSH_HOME"),
        (EngineId::Claude, "CLAUDE_CONFIG_DIR"),
        (EngineId::Codex, "CODEX_HOME"),
    ] {
        let home = homes.path().join(engine.as_str());
        let directory = home.join("skills").join(format!("{engine}-skill"));
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(
            directory.join("SKILL.md"),
            format!("---\nname: {engine}-skill\ndescription: installed for {engine}\n---\n"),
        )
        .unwrap();
        std::env::set_var(key, home);
    }

    let issued = store.issue("iPhone", None).unwrap();
    let (mut socket, welcome) = connect(server.port(), &issued.token, None).await;
    assert_eq!(welcome["type"], "welcome");

    // The capability is what tells the phone to ask at all.
    let info = call(&mut socket, "host.info", json!({})).await;
    let capabilities = info["result"]["plugin"]["capabilities"]
        .as_array()
        .expect("capabilities[]");
    assert!(
        capabilities
            .iter()
            .any(|capability| capability == "agent.skills.v1"),
        "{info}"
    );

    let catalog = call(&mut socket, "skill.catalog", json!({})).await;
    assert_eq!(catalog["type"], "ok", "{catalog}");
    let answer = &catalog["result"];
    let ids: Vec<&str> = answer["skills"]
        .as_array()
        .expect("skills[]")
        .iter()
        .map(|skill| skill["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        ["claude-skill", "codex-skill", "dsh-skill"],
        "{catalog}"
    );
    assert_eq!(answer["complete"], true);
    assert_eq!(answer["truncated"], false);
    assert_eq!(answer["removed"].as_array().map(Vec::len), Some(0));
    let engines: Vec<&str> = answer["engines"]
        .as_array()
        .expect("engines[]")
        .iter()
        .map(|engine| engine["id"].as_str().unwrap())
        .collect();
    assert_eq!(engines, ["dsh", "claude", "codex"]);
    assert!(answer["scannedAt"].as_u64().unwrap() > 1_577_836_800_000);

    // The row the palette draws.
    let dsh = answer["skills"]
        .as_array()
        .unwrap()
        .iter()
        .find(|skill| skill["id"] == "dsh-skill")
        .expect("the DSH skill");
    assert_eq!(dsh["name"], "dsh-skill");
    assert_eq!(dsh["description"], "installed for dsh");
    assert_eq!(dsh["engine"], "dsh");
    assert_eq!(dsh["fingerprint"].as_str().unwrap().len(), 16);

    // What the phone now holds is not sent again.
    let known: Vec<Value> = answer["skills"]
        .as_array()
        .unwrap()
        .iter()
        .map(|skill| json!({ "id": skill["id"], "fingerprint": skill["fingerprint"] }))
        .collect();
    let quiet = call(&mut socket, "skill.catalog", json!({ "known": known })).await;
    assert_eq!(
        quiet["result"]["skills"].as_array().map(Vec::len),
        Some(0),
        "an unchanged table is an empty delta: {quiet}"
    );
    assert_eq!(quiet["result"]["complete"], true);

    // A phone that chose an agent sees that agent's skills and no other, but is
    // still told the host implements the method: the capability is not scoped.
    let scoped = store.issue("iPhone", None).unwrap();
    let (mut scoped_socket, _) = connect(server.port(), &scoped.token, Some("claude")).await;
    let scoped_info = call(&mut scoped_socket, "host.info", json!({})).await;
    assert!(
        scoped_info["result"]["plugin"]["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .any(|capability| capability == "agent.skills.v1"),
        "{scoped_info}"
    );
    let scoped_catalog = call(&mut scoped_socket, "skill.catalog", json!({})).await;
    let scoped_engines: Vec<&str> = scoped_catalog["result"]["engines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|engine| engine["id"].as_str().unwrap())
        .collect();
    assert_eq!(scoped_engines, ["claude"]);
    let scoped_ids: Vec<&str> = scoped_catalog["result"]["skills"]
        .as_array()
        .unwrap()
        .iter()
        .map(|skill| skill["id"].as_str().unwrap())
        .collect();
    assert_eq!(scoped_ids, ["claude-skill"]);
}

/// Connect a phone WebSocket to a URL.
async fn connect_to(
    url: &str,
) -> (
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    tokio_tungstenite::tungstenite::handshake::client::Response,
) {
    connect_async(url)
        .await
        .expect("the phone could not reach the relay")
}

/// Read one JSON frame from a phone socket, with a deadline.
async fn read_json(
    socket: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
) -> Value {
    let message = tokio::time::timeout(Duration::from_secs(10), socket.next())
        .await
        .expect("the relay answered nothing")
        .expect("the phone socket closed")
        .unwrap();
    serde_json::from_str(&message.into_text().unwrap()).unwrap()
}
