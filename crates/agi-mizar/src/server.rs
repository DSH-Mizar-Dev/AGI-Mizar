//! The phone-facing server: pairing, devices, and the Mizar v1 WebSocket.
//!
//! Three routes, exactly as the protocol says:
//!
//! | route | auth | job |
//! |---|---|---|
//! | `GET /mizar/v1/hello` | none | "is this address dialable, and whose is it" |
//! | `POST /mizar/v1/pair` | none, one shot | a code for a device token |
//! | `GET /mizar/v1/ws` | device token in the first frame | everything else |
//!
//! ### Why `hello` and `pair` are unauthenticated
//!
//! Because a phone that has never paired has no credential yet. The exposure is
//! bounded on purpose: `hello` reveals a host id and a name, `pair` needs a code
//! that exists for five minutes, is single use, and is rate limited. Nothing else
//! answers without a token.
//!
//! ### What this build does not implement
//!
//! `NOT_IMPLEMENTED` is a real answer, not a stub: the protocol says a client
//! seeing it knows the host is older than it. Methods that need machinery this
//! build does not have yet — uploads, file preview, workspace listing, activity,
//! relay switching, push registration — say so instead of pretending.

mod operation_service;
mod session_service;

use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use agi_core::Core;
use agi_engine::{EngineError, PromptMode, PromptTurnObservation, MAX_SLICE_BYTES};
use agi_engine::{FrozenPromptSettings, PromptEngineTurnReceipt, PromptTurnReceipt};
use agi_protocol::domain::{
    AttachmentKind, Balance, InteractionKind, Record, RecordKind, Session, SessionKey, Wallet,
};
use agi_protocol::engine::{EngineId, ReadCapabilities, ReadCapability};
use agi_protocol::settings::SessionSettingsConfiguration;
use agi_protocol::usage::UsageContext;
use agi_protocol::SessionState;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::{future::join_all, SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::sync::{broadcast, mpsc};

use crate::catalog::{CatalogProjection, CatalogResult, CatalogScope, SessionCatalog};
use crate::frames::{
    envelope_seq, narrative_locale_of, record_to_envelope, trim_page_bytes, ClientFrame, ErrorCode,
    Hello, ServerFrame, SessionRow, SessionRowContext, WelcomeInput, HTTP_PREFIX, PAGE_BYTES_MAX,
    PROTOCOL_VERSION, WS_PATH,
};
use crate::operation_ledger::{
    request_fingerprint, OperationKind, OperationRecord, OperationScope, OperationStatus,
};
use crate::pairing::{self, PairingCode};
use crate::relay::RelayClient;
use crate::store::{Device, DeviceAccess, DeviceStore};

use operation_service::{OperationService, OperationServiceError};
use session_service::{SessionService, SettingsError};

/// How many pairing attempts a minute are allowed.
const PAIR_ATTEMPTS_PER_MINUTE: usize = 5;

/// Discovery answers a phone's first-run question without letting one stalled
/// adapter hold the whole `host.info` frame open.
const READ_CAPABILITY_TIMEOUT: Duration = Duration::from_millis(750);

/// The path a phone dials to exchange direct-path candidates.
///
/// Not under `HTTP_PREFIX`: this is MizarNet's channel, not Mizar v1's, and a
/// future version of one must not drag the other along.
const NET_SIGNAL_PATH: &str = "/mizar-net/signal";

/// The live pairing code, if one was issued and has not been used.
struct ActiveCode {
    code: PairingCode,
}

/// The Mizar server.
pub struct MizarServer {
    core: Arc<Core>,
    store: Arc<DeviceStore>,
    /// The DSH home, reported in `host.info` and `welcome`.
    home: String,
    code: Mutex<Option<ActiveCode>>,
    attempts: Mutex<VecDeque<Instant>>,
    port: AtomicU16,
    activity_revision: AtomicU64,
    /// The tunnel, when one is configured.
    relay: Mutex<Option<Arc<RelayClient>>>,
    /// Notices every connected phone receives: today, that the tunnel moved.
    notices: broadcast::Sender<Value>,
    /// Roster ids that were just revoked.
    ///
    /// A revocation happens on the window's thread (or the relay's), while the
    /// socket that has to be closed belongs to `serve_peer`'s task. A broadcast
    /// is the one-way signal between them: every open connection listens, and
    /// the one whose device id matches sends its last frame and leaves.
    revoked: broadcast::Sender<String>,
    /// Devices whose app is on screen: they see an approval already, so waking
    /// them for it is noise. Presence is host-local, never sent to the relay.
    foreground: Mutex<std::collections::HashSet<String>>,
    /// The client that talks to the relay's push API.
    http: reqwest::Client,
    /// Devices with a socket open right now, and how many each has. A phone
    /// that reconnects before its old socket is reaped must not read as offline
    /// in between, so this counts rather than flags.
    live: Mutex<std::collections::HashMap<String, usize>>,
    /// Files a phone is sending, staged until a prompt names them.
    uploads: std::sync::Arc<crate::uploads::UploadStore>,
    /// The account this computer is signed in to, kept current by the boot
    /// sequence from the account events the window already publishes.
    ///
    /// A copy rather than a call through to the kernel because the check runs on
    /// the socket's path: the answer must be available without taking a lock the
    /// window might hold.
    account: Mutex<Option<String>>,
    /// The direct path, when the boot sequence has bound one.
    ///
    /// `None` on a host with no tunnel: a punch needs a room to exchange
    /// candidates in, so without a relay there is nothing to advertise and the
    /// phone's route plan correctly has no `.p2p` in it.
    direct: Mutex<Option<DirectPath>>,
    /// Sessions each peer created, by `peer:<account>:<device>`.
    ///
    /// The peer token proves the account, not the ownership rule: without this
    /// map a peer could name any session id and read another conversation.
    peer_sessions: Mutex<std::collections::HashMap<String, std::collections::BTreeSet<String>>>,
    /// Where the peer ownership map is kept, once boot points us at it.
    peer_sessions_path: Mutex<Option<std::path::PathBuf>>,
    activity_clocks: Mutex<std::collections::HashMap<String, (u32, i64)>>,
    /// The offline mailbox's sending half, once the listener starts.
    ///
    /// Created in `bind` rather than `new` because it needs this server (for the
    /// tunnel) and the core's state subscription, both of which only exist after
    /// the listener is about to serve.
    stash: Mutex<Option<Arc<crate::stash::StashManager>>>,
    /// Durable phone-originated operation keys, beside the device roster.
    operations: Arc<OperationService>,
    sessions: Arc<SessionService>,
    catalog: SessionCatalog,
}

/// Where the direct path listens, and the name a phone dials it by.
struct DirectPath {
    /// The base64url Ed25519 public key, derived from the tunnel secret.
    endpoint_id: String,
    /// Where the engine can be reached, kept current by the engine itself.
    reach: crate::net::engine::Reach,
    /// Where to ask for an acceptor-side punch.
    ///
    /// The engine owns the UDP socket; this channel is the only way the
    /// signaling handler can make it send from that socket.
    punches: mpsc::Sender<crate::net::engine::PunchTarget>,
}

/// Keeps the live count honest however the socket ends.
struct LiveSocket {
    server: Arc<MizarServer>,
    device: String,
}

impl LiveSocket {
    fn open(server: Arc<MizarServer>, device: String) -> Self {
        *server
            .live
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entry(device.clone())
            .or_insert(0) += 1;
        // A phone is listening. This is the only signal the kernel has that
        // anything out there will read a verdict, and it is what buys the judge
        // its lease -- see `Core::phone_attached`.
        server.core.phone_attached();
        // Reconnecting stops the mailbox immediately: a phone that is back gets
        // everything from `session.stream`, and a stale bundle would only be a
        // second, older copy.
        server.stash_attached(&device);
        Self { server, device }
    }
}

impl Drop for LiveSocket {
    fn drop(&mut self) {
        self.server.core.phone_detached();
        let last = {
            let mut live = self
                .server
                .live
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match live.get_mut(&self.device) {
                Some(count) if *count > 1 => {
                    *count -= 1;
                    false
                }
                _ => {
                    live.remove(&self.device);
                    true
                }
            }
        };
        // This is a synchronous `Drop`, so the signal must be a channel send
        // (never an await or a spawn): the manager task owns the network and the
        // debounce clock.
        if last {
            self.server.stash_detached(&self.device);
        }
    }
}

/// Retires a read-only token on every disconnect path.
struct BootstrapReadSocket {
    store: Arc<DeviceStore>,
    device: String,
}

impl Drop for BootstrapReadSocket {
    fn drop(&mut self) {
        let _ = self.store.revoke(&self.device);
    }
}

/// The models a pairing client uses when it is not a phone.
///
/// `/pair` believes whatever name and model the caller sends, which is what lets
/// the host checks drive the real pairing route: `mizarkit` pairs as
/// `hostCheck`/`jvm`, the P0 spike as `p0-spike`, and a one-off probe on this Mac
/// left a `Diag`/`diag` record behind. Those tokens are live in the roster for
/// good, and the tray drew every live record as a phone — the probe sat beside
/// the real iPhone and iPad as a third device for a day.
const NOT_A_PHONE: &[&str] = &["diag", "jvm", "p0-spike"];

/// Whether a roster record is a phone rather than a credential this host minted
/// for something else.
///
/// The roster is a credential store, not a device directory: account sign-in,
/// peer tokens and pairing tests all write records to it, so "live token" does
/// not mean "phone". This test is what a record *denies* being, not what it
/// proves: iOS and Android both report hardware this host cannot enumerate
/// (`iPhone17,1`, `Pixel 8`), so an unrecognised model has to count as a phone
/// or real phones would disappear from the list.
fn is_a_phone(device: &Device) -> bool {
    for value in [device.model.as_deref(), device.hardware.as_deref()] {
        let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) else {
            continue;
        };
        // Peer tokens are minted by this host for another computer, and the peer
        // path writes its own hardware marker. The name filter above catches the
        // computer this roster belongs to; this catches the others.
        if value.starts_with("peer:")
            || value.starts_with("bootstrap-read:")
            || value.eq_ignore_ascii_case("agi-peer")
        {
            return false;
        }
        // A computer, under whatever name it signed in with: the account device
        // record says `Mac`/`Windows`/`Linux` in the model.
        if ["Mac", "Windows", "Linux"]
            .iter()
            .any(|platform| value.starts_with(platform))
        {
            return false;
        }
        // A pairing test or a diagnostic client, which is the `Diag` case.
        if NOT_A_PHONE
            .iter()
            .any(|marker| value.eq_ignore_ascii_case(marker))
        {
            return false;
        }
        if value.starts_with("JVM ") {
            return false;
        }
    }
    true
}

fn bootstrap_read_method_allowed(device: &Device, method: &str) -> bool {
    if device
        .model
        .as_deref()
        .and_then(crate::relay::engine_of_marker)
        == Some(crate::relay::BOOTSTRAP_DISCOVERY_ENGINE)
    {
        return method == "host.info";
    }
    matches!(
        method,
        "host.info"
            | "session.list"
            | "session.catalog"
            | "workspace.list"
            | "usage.overview"
            | "model.catalog"
            | "permissions.catalog"
    )
}

/// Whether a catalog read depends on DSH's live directory.
///
/// An unscoped phone still sees Claude and Codex on a machine where DSH was
/// never configured. Only an explicit DSH scope or a hosted, configured DSH can
/// make DSH availability a completeness requirement.
fn catalog_requires_dsh(scope: Option<EngineId>, hosted: bool, configured: bool) -> bool {
    scope == Some(EngineId::Dsh) || (scope.is_none() && hosted && configured)
}

impl agi_core::DeviceStatusSource for MizarServer {
    fn device_views(&self) -> Vec<agi_protocol::api::DeviceView> {
        let live = self
            .live
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let host_name = self.store.host_name();
        // The roster's `hostName` is written once, at first launch; the account
        // record this computer was provisioned under may carry the machine's
        // name as it was later (a rename between the two writes is ordinary on
        // Windows), or as it is now. Both spellings are filtered, because the
        // one this missed is the computer appearing in the tray as a phone.
        let platform_name = agi_platform::host_name();
        let mut rows: Vec<(String, Option<String>, bool, agi_protocol::api::DeviceView)> =
            Vec::new();
        for device in self
            .store
            .devices()
            .into_iter()
            .filter(|device| device.is_live())
        {
            // Signing in to an account also provisions a device for this
            // computer itself -- the same roster file, a name that is the host
            // name. It is the machine the tray belongs to, not a phone, and
            // showing it there is how a Mac ended up beside two iPhones.
            if device.name == host_name || device.name == platform_name {
                continue;
            }
            // A live token is not a phone: this roster also holds peer tokens and
            // the records pairing tests leave behind. Only what a phone could be
            // belongs in the list.
            if !is_a_phone(&device) {
                continue;
            }
            // `model` is the provisioning marker for account devices; the
            // hardware the phone reported in its hello is what a person can
            // read. Older records and phones that never reconnected fall back
            // to the local pairing's hardware model.
            let hardware = device.hardware.clone().or_else(|| {
                device
                    .model
                    .clone()
                    .filter(|model| !model.starts_with("account:") && !model.starts_with("peer:"))
            });
            // A record minted through a relay that had no name is called
            // "Phone", and before the app learned to ask, an iPad paired as
            // "iPhone" too. The hardware is the only thing that can say what it
            // actually is; keep a name the person chose.
            let generic = matches!(device.name.trim(), "" | "Phone" | "iPhone" | "iPad");
            let label = if generic {
                match hardware.as_deref() {
                    Some(model) if model.starts_with("iPad") => "iPad".to_string(),
                    Some(model) if model.starts_with("iPhone") => "iPhone".to_string(),
                    Some(model) if model.starts_with("Mac") => "Mac".to_string(),
                    _ => device.name.clone(),
                }
            } else {
                device.name.clone()
            };
            let online = live.get(&device.id).copied().unwrap_or(0) > 0;
            let register_live_activity = device.live_activity_at.is_some();
            let account_backed = device
                .model
                .as_deref()
                .is_some_and(|model| model.starts_with("account:"));
            match rows.iter_mut().find(|(name, known, _, _)| {
                // Same name and the same hardware, or one side that has not
                // reported hardware yet: the local pairing carries the model
                // the account record only learns when the phone reconnects, and
                // waiting for that reconnect left the same phone twice in the
                // list. Contradicting models (two different iPhones) stay apart.
                *name == label
                    && match (known.as_ref(), hardware.as_ref()) {
                        (Some(known), Some(hardware)) => known == hardware,
                        _ => true,
                    }
            }) {
                Some((_, known, existing_account, existing)) => {
                    // The same phone paired locally and through its account is
                    // one row. Prefer the account record's id: that is the one
                    // that still authenticates after a token rotation.
                    existing.online |= online;
                    existing.live_activity |= register_live_activity;
                    existing.last_seen_ms = existing.last_seen_ms.max(device.last_seen_at);
                    if known.is_none() {
                        *known = hardware.clone();
                        existing.model = hardware;
                    }
                    if account_backed && !*existing_account {
                        existing.id = device.id;
                        *existing_account = true;
                    }
                }
                None => rows.push((
                    label.clone(),
                    hardware.clone(),
                    account_backed,
                    agi_protocol::api::DeviceView {
                        online,
                        live_activity: register_live_activity,
                        last_seen_ms: device.last_seen_at,
                        id: device.id,
                        name: label,
                        model: hardware,
                    },
                )),
            }
        }
        // Two devices can honestly share a name -- two iPhones are the obvious
        // case. Show the hardware only then, so one iPhone does not become
        // "iPhone (iPhone17,1)" for no reason.
        let mut names: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        for (name, _, _, _) in &rows {
            *names.entry(name.clone()).or_default() += 1;
        }
        rows.into_iter()
            .map(|(label, hardware, _, mut view)| {
                if names.get(&label).copied().unwrap_or(0) > 1 {
                    if let Some(hardware) = hardware {
                        view.name = format!("{label} ({hardware})");
                    }
                }
                view
            })
            .collect()
    }

    /// Revoke one roster entry and close its sockets.
    ///
    /// The roster write and the disconnect are one operation from the caller's
    /// point of view: a token that is revoked but still has a socket open would
    /// keep reading this computer's sessions until it happened to reconnect.
    fn revoke_device(&self, id: &str) -> bool {
        let revoked = self.store.revoke(id).unwrap_or(false);
        if revoked {
            self.announce_revoked(id);
        }
        revoked
    }

    /// Revoke every token this account minted for one device.
    ///
    /// Both markers are matched (`account:` for a phone, `peer:` for another
    /// computer), because the same device id can arrive under either kind.
    fn revoke_account_device(&self, account: &str, device: &str) -> usize {
        let revoked = crate::relay::revoke_device_tokens(&self.store, account, device);
        for id in &revoked {
            self.announce_revoked(id);
        }
        revoked.len()
    }
}

impl MizarServer {
    /// Tell every socket that one device's token is gone.
    ///
    /// A send with no receiver is not an error: no phone is connected, so there
    /// is nothing to close.
    fn announce_revoked(&self, id: &str) {
        let _ = self.revoked.send(id.to_string());
    }
}

impl agi_core::RelayStatusSource for MizarServer {
    fn relay_status(&self) -> agi_core::RelayStatus {
        let relay = self
            .relay
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        match relay {
            Some(relay) => agi_core::RelayStatus {
                connected: relay.is_connected(),
                room: relay.current_room(),
                url: Some(relay.base().to_string()),
            },
            None => agi_core::RelayStatus::default(),
        }
    }
}

fn read_capability<T>(result: Result<T, EngineError>) -> Option<ReadCapability> {
    match result {
        Ok(_) => Some(ReadCapability { supported: true }),
        Err(EngineError::Unsupported { .. }) => Some(ReadCapability { supported: false }),
        Err(_) => None,
    }
}

async fn probe_read<T>(
    future: impl std::future::Future<Output = Result<T, EngineError>>,
) -> Option<ReadCapability> {
    match tokio::time::timeout(READ_CAPABILITY_TIMEOUT, future).await {
        Ok(result) => read_capability(result),
        Err(_) => None,
    }
}

async fn probe_model_capabilities(
    engine: &dyn agi_engine::Engine,
) -> (Option<ReadCapability>, Option<ReadCapability>) {
    match tokio::time::timeout(READ_CAPABILITY_TIMEOUT, engine.model_catalog()).await {
        Ok(Ok(catalog)) => {
            let models = Some(ReadCapability { supported: true });
            let reasoning_effort = catalog
                .providers
                .iter()
                .flat_map(|provider| &provider.models)
                .any(|model| !model.efforts.is_empty());
            (
                models,
                Some(ReadCapability {
                    supported: reasoning_effort,
                }),
            )
        }
        Ok(Err(EngineError::Unsupported { .. })) => (
            Some(ReadCapability { supported: false }),
            Some(ReadCapability { supported: false }),
        ),
        Ok(Err(_)) | Err(_) => (None, None),
    }
}

async fn probe_settings_capability(
    engine: &dyn agi_engine::Engine,
    session: &SessionKey,
) -> Option<ReadCapability> {
    // DSH's authority is its live projection; the CLI adapters prove their
    // boundary by returning a frozen settings snapshot for this exact session.
    // A Claude Desktop session that is mid-turn refuses with a typed error;
    // Unsupported means this session cannot offer the boundary at all.
    if engine.id() == EngineId::Dsh {
        return match tokio::time::timeout(READ_CAPABILITY_TIMEOUT, engine.usage(session)).await {
            Ok(Ok(usage)) => (usage.model.is_some() || usage.permission_preset.is_some())
                .then_some(ReadCapability { supported: true }),
            Ok(Err(EngineError::Unsupported { .. })) => Some(ReadCapability { supported: false }),
            Ok(Err(_)) | Err(_) => None,
        };
    }
    if !matches!(
        engine.id(),
        EngineId::Claude
            | EngineId::Codex
            | EngineId::Opencode
            | EngineId::Grok
            | EngineId::Antigravity
    ) {
        return Some(ReadCapability { supported: false });
    }
    match tokio::time::timeout(
        READ_CAPABILITY_TIMEOUT,
        engine.read_frozen_settings(session),
    )
    .await
    {
        Ok(Ok(_)) => Some(ReadCapability { supported: true }),
        Ok(Err(EngineError::Unsupported { .. })) => Some(ReadCapability { supported: false }),
        Ok(Err(_)) | Err(_) => None,
    }
}

async fn probe_queue_capability(
    engine: &dyn agi_engine::Engine,
    session: &SessionKey,
) -> Option<ReadCapability> {
    // A queue needs both the frozen settings boundary and the frozen turn
    // submission that consumes it. DSH has the former only as a read refusal
    // and no per-turn configuration on `session/prompt`, so it stays closed.
    if !matches!(
        engine.id(),
        EngineId::Claude
            | EngineId::Codex
            | EngineId::Opencode
            | EngineId::Grok
            | EngineId::Antigravity
    ) {
        return Some(ReadCapability { supported: false });
    }
    match tokio::time::timeout(
        READ_CAPABILITY_TIMEOUT,
        engine.read_frozen_settings(session),
    )
    .await
    {
        Ok(Ok(_)) => Some(ReadCapability { supported: true }),
        Ok(Err(EngineError::Unsupported { .. })) => Some(ReadCapability { supported: false }),
        Ok(Err(_)) | Err(_) => None,
    }
}

enum DurablePromptObservation {
    Journal(PromptTurnReceipt),
    Engine(PromptEngineTurnReceipt),
    Unknown,
}

async fn observe_prompt(
    engine: &dyn agi_engine::Engine,
    session: &SessionKey,
    request_id: &str,
) -> Result<DurablePromptObservation, EngineError> {
    let (journal, engine_turn) = tokio::join!(
        engine.prompt_turn_observation(session, request_id),
        engine.prompt_engine_turn_receipt(session, request_id),
    );
    let mut journal_supported = true;
    match journal {
        Ok(PromptTurnObservation::Observed { receipt }) => {
            return Ok(DurablePromptObservation::Journal(receipt));
        }
        Ok(PromptTurnObservation::Unknown { .. }) => {}
        Err(EngineError::Unsupported { .. }) => journal_supported = false,
        Err(error) => return Err(error),
    }
    match engine_turn {
        Ok(Some(receipt)) => Ok(DurablePromptObservation::Engine(receipt)),
        Ok(None) => Ok(DurablePromptObservation::Unknown),
        Err(EngineError::Unsupported { .. }) if journal_supported => {
            Ok(DurablePromptObservation::Unknown)
        }
        Err(EngineError::Unsupported { .. }) => Err(EngineError::Unsupported {
            engine: engine.id(),
            feature: "PROMPT_TURN_RECEIPT",
        }),
        Err(error) => Err(error),
    }
}

async fn probe_read_capabilities(
    engine: &dyn agi_engine::Engine,
    session: Option<&SessionKey>,
) -> ReadCapabilities {
    if !engine.status().0 {
        return ReadCapabilities::default();
    }

    let (workspaces, sessions, stats, (models, reasoning_effort), permissions, settings, queue) = tokio::join!(
        probe_read(engine.workspaces()),
        probe_read(engine.sessions()),
        probe_read(engine.usage_history()),
        probe_model_capabilities(engine),
        probe_read(engine.permission_catalog()),
        async {
            match session {
                Some(session) => probe_settings_capability(engine, session).await,
                None => None,
            }
        },
        async {
            match session {
                Some(session) => probe_queue_capability(engine, session).await,
                None => None,
            }
        },
    );

    ReadCapabilities {
        workspaces,
        sessions,
        stats,
        models,
        reasoning_effort,
        permissions,
        settings,
        queue,
    }
}

/// Checks a caller-owned planned session identity.
///
/// The wire's `sessionId` is normally an `engine:id` [`SessionKey`], and that
/// engine prefix is advisory: it tells a reader which adapter owns the string
/// and is added by the host, never sent to an engine. A planned id is the
/// engine's own raw identity, so accepting a prefixed value here would ask the
/// engine to create a session literally named `dsh:...` and then fail the
/// exact-identity check on the way back.
fn validate_planned_session_id(value: &str) -> Result<(), &'static str> {
    if value.trim().is_empty() {
        return Err("session.create sessionId must not be blank");
    }
    if value.chars().any(char::is_control) {
        return Err("session.create sessionId must not contain control characters");
    }
    if value.contains(':') {
        return Err("session.create sessionId must be a raw engine id without an engine prefix");
    }
    Ok(())
}

fn stable_operation_identity(device: &Device) -> Result<(Option<String>, String), ()> {
    if let Some(marker) = device
        .model
        .as_deref()
        .filter(|marker| marker.starts_with("account:"))
    {
        let parts: Vec<&str> = marker.split(':').collect();
        if !matches!(parts.len(), 3 | 4)
            || parts[1].is_empty()
            || parts[2].is_empty()
            || parts.get(3).is_some_and(|engine| engine.is_empty())
        {
            return Err(());
        }
        return Ok((Some(parts[1].to_string()), format!("phone:{}", parts[2])));
    }
    if let Some(marker) = device
        .model
        .as_deref()
        .filter(|marker| marker.starts_with("peer:"))
    {
        let parts: Vec<&str> = marker.split(':').collect();
        if !matches!(parts.len(), 3 | 4)
            || parts[1].is_empty()
            || parts[2].is_empty()
            || parts.get(3).is_some_and(|engine| engine.is_empty())
        {
            return Err(());
        }
        return Ok((Some(parts[1].to_string()), format!("peer:{}", parts[2])));
    }
    Ok((None, format!("device:{}", device.id)))
}

fn operation_status_view(record: &OperationRecord) -> Value {
    let status = match record.status {
        OperationStatus::Reserved => "reserved",
        OperationStatus::Accepted => "accepted",
        OperationStatus::Enqueued => "enqueued",
        OperationStatus::Running => "running",
        OperationStatus::Completed => "completed",
        OperationStatus::Failed => "failed",
    };
    let mut view = json!({
        "operationId": record.operation_id,
        "operationKind": record.kind,
        "status": status,
    });
    // The phone decodes this as a string, the same way it sends
    // `expectedRevision`. A JSON number fails the whole receipt, and the
    // queue then stays on "result unknown" after the turn has finished.
    if let Some(revision) = record.accepted_revision {
        view["acceptedRevision"] = json!(revision.to_string());
    }
    if let Some(result_id) = &record.result_id {
        match record.kind {
            OperationKind::SessionCreate => view["sessionId"] = json!(result_id),
            OperationKind::SessionSettings => view["revision"] = json!(result_id),
            OperationKind::QueueDispatch => {
                view["requestId"] = json!(record.operation_id);
                view["messageId"] = json!(result_id);
            }
        }
    }
    if let Some(failure_code) = &record.failure_code {
        view["failureCode"] = json!(failure_code);
    }
    if let Some(receipt) = &record.turn_receipt {
        view["requestId"] = json!(receipt.request_id);
        view["messageId"] = json!(receipt.message_id);
        view["turn"] = json!(receipt.turn);
        view["turnId"] = json!(receipt.turn_id);
        view["config"] = json!(receipt.config);
        view["turnEnded"] = json!(receipt.turn_ended);
        view["endReason"] = json!(receipt.end_reason);
    }
    if let Some(receipt) = &record.engine_turn_receipt {
        view["requestId"] = json!(receipt.request_id);
        view["messageId"] = json!(receipt.message_id);
        view["turnId"] = json!(receipt.turn_id);
        view["turnEnded"] = json!(receipt.turn_ended);
    }
    view
}

impl MizarServer {
    /// Build the server over a kernel and a device roster.
    pub fn new(core: Arc<Core>, store: Arc<DeviceStore>, home: impl Into<String>) -> Arc<Self> {
        let operation_path = store.path().with_file_name("operation-ledger.json");
        let settings_path = store.path().with_file_name("session-settings.json");
        Arc::new(Self {
            core,
            store,
            home: home.into(),
            code: Mutex::new(None),
            attempts: Mutex::new(VecDeque::new()),
            port: AtomicU16::new(0),
            activity_revision: AtomicU64::new(0),
            relay: Mutex::new(None),
            notices: broadcast::channel(16).0,
            revoked: broadcast::channel(16).0,
            foreground: Mutex::new(std::collections::HashSet::new()),
            live: Mutex::new(std::collections::HashMap::new()),
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(10))
                .build()
                .unwrap_or_else(|_| reqwest::Client::new()),
            uploads: Arc::new(upload_store()),
            account: Mutex::new(None),
            direct: Mutex::new(None),
            peer_sessions: Mutex::new(std::collections::HashMap::new()),
            peer_sessions_path: Mutex::new(None),
            activity_clocks: Mutex::new(std::collections::HashMap::new()),
            stash: Mutex::new(None),
            operations: Arc::new(OperationService::new(operation_path)),
            sessions: Arc::new(SessionService::new(settings_path)),
            catalog: SessionCatalog::default(),
        })
    }

    fn code(&self) -> MutexGuard<'_, Option<ActiveCode>> {
        self.code
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn attempts(&self) -> MutexGuard<'_, VecDeque<Instant>> {
        self.attempts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Attach a tunnel, so `host.info` can tell a phone where to find it from
    /// another network.
    pub fn attach_relay(&self, relay: Arc<RelayClient>) {
        *self
            .relay
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(relay);
    }

    /// The relays a phone may ask this host to move between.
    ///
    /// The list is the phone's too (`RelayTier`): a host that accepted an
    /// arbitrary origin would become a way to point a phone's traffic anywhere.
    const SELECTABLE_RELAYS: [&'static str; 3] = [
        "https://dshmizar.shirazu-nagisa.com",
        "https://dshmizar-1.shirazu-nagisa.com",
        // The account-gated relay on the old port: no anonymous traffic. Kept
        // selectable because a pairing made before 0.9.9 may still name it.
        "https://dshmizar-1.shirazu-nagisa.com:8443",
    ];

    /// Move the tunnel to another public relay, or to the self-hosted one this
    /// install is configured for.
    ///
    /// The secret does not change, and the room derives from it, so every
    /// pairing survives the move: phones keep the same room on a new origin.
    fn switch_relay(&self, url: &str) -> Result<Value, &'static str> {
        let base = url.trim_end_matches('/');
        // A host dialling an experimental relay stays there. Every phone asks
        // the host it is talking to for the public origin its tier names, and
        // answering that here would carry this install off the experiment and
        // onto production -- into rooms the operator never meant to open, with
        // the mailbox and every other feature that follows the tunnel. The
        // phone keeps the room it was paired with instead; the host keeps the
        // origin the marker put it on.
        if developer_relay_pins(developer_relay().as_deref(), base) {
            return Err(
                "relay.set: this host is in developer mode; it stays on its experimental relay",
            );
        }
        // A self-hosted install has exactly one additional origin it may be
        // pointed at: the one its operator stored. Accepting an arbitrary URL
        // would turn this host into a way to send a phone's traffic anywhere.
        let server = self.core.server_prefs();
        let configured_self_hosted = server.is_self_hosted()
            && !server.origin_trimmed().is_empty()
            && server.origin_trimmed() == base;
        if !Self::SELECTABLE_RELAYS.contains(&base) && !configured_self_hosted {
            return Err("relay.set: that is not one of the public relays");
        }
        let mut guard = self
            .relay
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(current) = guard.as_ref().cloned() else {
            return Err("relay.set: this host has no tunnel to move");
        };
        let room = current.current_room();
        let base_url = room.as_ref().map(|room| format!("{}/r/{room}", base));
        if current.base() == base {
            return Ok(json!({ "url": base, "room": room, "baseURL": base_url }));
        }

        current.stop();
        let next = current.rebased(base);
        let running = Arc::clone(&next);
        tokio::spawn(async move { running.run().await });
        *guard = Some(next);
        Ok(json!({ "url": base, "room": room, "baseURL": base_url }))
    }

    /// The tunnel facts a phone reads, when a tunnel is configured.
    fn relay_facts(&self) -> Value {
        let guard = self
            .relay
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(relay) = guard.as_ref() else {
            return Value::Null;
        };
        json!({
            "url": relay.base(),
            "room": relay.current_room(),
            "baseURL": relay.phone_base_url(),
        })
    }

    /// The port the listener took.
    pub fn port(&self) -> u16 {
        self.port.load(Ordering::Relaxed)
    }

    /// Issue a fresh pairing code, replacing any previous one.
    ///
    /// Replacing rather than accumulating is deliberate: two live codes are two
    /// things that can leak, and the operator only ever shows one.
    pub fn issue_code(&self) -> PairingCode {
        let code = pairing::generate(pairing::now_ms());
        *self.code() = Some(ActiveCode { code: code.clone() });
        code
    }

    /// Every address a phone could dial, `host:port`, best first.
    pub fn addresses(&self) -> Vec<String> {
        let port = self.port();
        let mut addresses: Vec<String> = crate::store::local_addresses()
            .into_iter()
            .map(|address| format!("{address}:{port}"))
            .collect();
        // Loopback last, and only as a fallback: a phone cannot dial it, but a
        // simulator on this machine can.
        addresses.push(format!("127.0.0.1:{port}"));
        addresses
    }

    /// The tunnel's base URL for this room, when one is known.
    ///
    /// A self-hosted install spells the stored origin itself rather than
    /// trusting whatever the attached client was last dialled with: the tunnel
    /// can be mid-move after a server switch, and a QR that names the official
    /// relay would send a phone (or the other computer) to the wrong server.
    fn relay_base_url(&self) -> Option<String> {
        let guard = self
            .relay
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let relay = guard.as_ref()?;
        pairing_relay_base(
            &self.core.server_prefs(),
            relay.base(),
            relay.current_room().as_deref(),
        )
    }

    /// The `mizar://pair?...` URI for a code, using the address a phone can reach.
    ///
    /// Two routes when there are two: the LAN address a phone on this network
    /// can dial, and the relay room that works from anywhere else.
    pub fn pairing_uri(&self, code: &PairingCode) -> String {
        let host = self
            .addresses()
            .into_iter()
            .next()
            .unwrap_or_else(|| format!("127.0.0.1:{}", self.port()));
        let relay = self.relay_base_url();
        crate::frames::pairing_uri(
            &host,
            relay.as_deref(),
            &code.display,
            &self.store.host_name(),
        )
    }

    /// The code to show a phone, its URI, and a QR of that URI.
    ///
    /// `refresh` issues a new code; otherwise the one already showing is reused,
    /// because a window that re-renders must not invalidate the code somebody is
    /// in the middle of typing.
    pub fn pairing_view(&self, refresh: bool) -> agi_protocol::api::PairingView {
        let code = if refresh {
            self.issue_code()
        } else {
            // Drop the lock before issuing: `issue_code` takes the same one, and
            // a `unwrap_or_else` reached while the guard is still alive waits on
            // a mutex this very thread holds. That froze the server the first
            // time the window asked again after a code had been used.
            let showing = self.code().as_ref().map(|active| active.code.clone());
            match showing {
                Some(code) => code,
                None => self.issue_code(),
            }
        };
        let uri = self.pairing_uri(&code);
        let svg = qrcode::QrCode::new(uri.as_bytes()).ok().map(|qr| {
            qr.render::<qrcode::render::svg::Color>()
                .min_dimensions(180, 180)
                .dark_color(qrcode::render::svg::Color("#1c1c1e"))
                .light_color(qrcode::render::svg::Color("#ffffff"))
                .build()
        });

        agi_protocol::api::PairingView {
            code: code.display.clone(),
            uri,
            addresses: self.addresses(),
            svg,
            expires_at: code.expires_at,
        }
    }

    /// Record the account this computer is signed in to.
    ///
    /// `None` when signed out. Called by the boot sequence on every account
    /// change, which is also what makes a sign-out take effect on the next
    /// connection rather than the next launch.
    pub fn set_account_user(&self, user_id: Option<String>) {
        *self
            .account
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = user_id;
    }

    /// Why this phone may not talk to this computer, when it may not.
    ///
    /// The one question neither the pairing code nor the device token answers:
    /// a phone signed in to one account and a computer signed in to another are
    /// two different people, however the code travelled. Both sides have to have
    /// said; a phone or a computer that is signed out is left as it was, because
    /// making "signed out" mean "refused" would strand every pairing made before
    /// accounts existed.
    ///
    /// - Parameter phone: the account id from the phone's hello, when it sent one.
    /// - Returns: a sentence for the log and the phone, or `None` when allowed.
    fn account_mismatch(&self, phone: Option<&str>) -> Option<String> {
        let phone = phone.map(str::trim).filter(|id| !id.is_empty())?;
        let desktop = self
            .account
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .filter(|id| !id.is_empty())?;
        if phone == desktop {
            return None;
        }
        Some("this computer is signed in to a different account than this phone".to_string())
    }

    /// Attach the direct path, once its UDP socket is bound.
    ///
    /// Called by the boot sequence, which is the only thing that knows the tunnel
    /// secret the identity is derived from, and which owns the socket.
    ///
    /// - Parameters:
    ///   - endpoint_id: the base64url public key a phone's ticket names.
    ///   - port: the UDP port the engine bound.
    pub fn attach_direct_path(
        &self,
        endpoint_id: impl Into<String>,
        reach: crate::net::engine::Reach,
        punches: mpsc::Sender<crate::net::engine::PunchTarget>,
    ) {
        *self
            .direct
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(DirectPath {
            endpoint_id: endpoint_id.into(),
            reach,
            punches,
        });
    }

    /// Ask the engine to open a way back to the phone that just signalled.
    ///
    /// A phone behind a restricted NAT cannot start the conversation: its
    /// hello reaches this machine only after this machine has sent to the
    /// address the phone's signaling hello named. Sending is all this does;
    /// the engine's ticker repeats it for a few rounds and gives up quietly.
    fn punch_to(&self, endpoint_id: &str, candidates: Vec<std::net::SocketAddr>) {
        let Some(punches) = self
            .direct
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .map(|path| path.punches.clone())
        else {
            return;
        };
        let target = crate::net::engine::PunchTarget {
            endpoint_id: endpoint_id.to_string(),
            candidates,
        };
        if punches.try_send(target).is_err() {
            tracing::debug!("p2p: the engine is not taking another punch target");
        }
    }

    /// The direct path's name, when one is listening.
    ///
    /// What `host.info` carries and what a phone turns into a `.p2p` route.
    /// `None` — absent on the wire — means this host has no direct path, which a
    /// phone reads as "there is nothing to punch to".
    pub fn net_endpoint_id(&self) -> Option<String> {
        self.direct
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .map(|path| path.endpoint_id.clone())
    }

    /// What the direct path currently knows, for `host.info`.
    ///
    /// `netEndpointId` is the only field a phone needed; this object is the
    /// diagnosis: whether an outside address was learned, whether a gateway
    /// forwarded a port, and the exact candidates a punch would try. It is
    /// additive, so a phone that does not know it ignores it.
    fn p2p_facts(&self) -> Value {
        let guard = self
            .direct
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(path) = guard.as_ref() else {
            return Value::Null;
        };
        let candidates: Vec<Value> = path
            .reach
            .candidates()
            .iter()
            .map(|candidate| candidate.to_json())
            .collect();
        json!({
            "endpointId": path.endpoint_id,
            "candidates": candidates,
            "stun": path.reach.reflexive().is_some(),
            "mapped": path.reach.mapped().is_some(),
        })
    }

    /// The candidate list, for the tests that pin its shape.
    ///
    /// Public and `doc(hidden)` because an integration test is another crate:
    /// the alternative is a test that re-implements the formula and therefore
    /// checks nothing.
    #[doc(hidden)]
    pub fn net_candidates_for_tests(&self) -> Vec<Value> {
        self.net_candidates()
    }

    /// Where this computer can be reached directly, best first.
    ///
    /// Host addresses first, then the outside address a STUN server last saw.
    ///
    /// The reflexive candidate is what makes a punch possible from another
    /// network at all, and the engine re-asks every fifteen seconds so the NAT
    /// mapping behind it stays open.
    fn net_candidates(&self) -> Vec<Value> {
        let Some(reach) = self
            .direct
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .map(|path| path.reach.clone())
        else {
            return Vec::new();
        };
        reach
            .candidates()
            .iter()
            .map(crate::net::engine::Candidate::to_json)
            .collect()
    }

    /// Publish a card, for the test that pins what the relay receives.
    ///
    /// `doc(hidden)` rather than private because an integration test is another
    /// crate, and re-implementing the body in the test would check nothing.
    #[doc(hidden)]
    pub async fn publish_card_for_tests(&self, card: &crate::activity::Card) -> bool {
        self.publish_card(card).await
    }

    /// Publish the same card as a heartbeat, for the stale-date test.
    #[doc(hidden)]
    pub async fn publish_card_heartbeat_for_tests(&self, card: &crate::activity::Card) -> bool {
        self.publish_card_with(card, true).await
    }

    /// Publish a turn-end notification, for the same reason.
    #[doc(hidden)]
    pub async fn publish_turn_end_for_tests(&self, session: &SessionKey, title: &str, end: bool) {
        self.core.mark_bridged_finish_for_tests(session);
        self.publish_turn_end(session, title, end, "completed")
            .await;
    }

    /// Exercise the gate without marking a bridge.
    #[doc(hidden)]
    pub async fn publish_turn_end_unbridged_for_tests(
        &self,
        session: &SessionKey,
        title: &str,
        end: bool,
    ) {
        self.publish_turn_end(session, title, end, "completed")
            .await;
    }

    /// Wake the phones about one interaction, for the test that pins the
    /// approval/question push.
    ///
    /// The interaction path had no test at all, which is how it kept excluding a
    /// phone that had merely *said* it was on screen while every neighbouring
    /// push had already dropped that exclusion.
    #[doc(hidden)]
    pub async fn notify_interaction_for_tests(
        &self,
        interaction: &agi_protocol::domain::Interaction,
    ) {
        self.notify_interaction(interaction).await;
    }

    /// Mark a device's presence for the push-path integration test.
    #[doc(hidden)]
    pub fn set_foreground_for_tests(&self, device_id: &str, foreground: bool) {
        let mut known = self
            .foreground
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if foreground {
            known.insert(device_id.to_string());
        } else {
            known.remove(device_id);
        }
    }

    /// Run one authenticated LAN connection.
    ///
    /// Noise and the account certificate have already proven the peer; this
    /// method mints a short-lived local token with the same `peer:<account>:
    /// <device>:dsh` marker the WAN path uses, sends it over the encrypted
    /// session, and then hands the byte stream to the ordinary Mizar peer loop.
    /// The token is revoked when the session ends, so a captured LAN transcript
    /// cannot be replayed as a bearer token.
    pub async fn serve_lan(
        self: Arc<Self>,
        remote: agi_lan::RemoteDevice,
        session: agi_lan::LanSession,
    ) -> anyhow::Result<()> {
        let prefs = self.core.remote_prefs();
        if !prefs.enabled || !prefs.allow_lan {
            anyhow::bail!("LAN peers are disabled on this computer");
        }
        if prefs
            .blocked
            .iter()
            .any(|blocked| blocked == &remote.device_id)
        {
            anyhow::bail!("this device is blocked on this computer");
        }
        let marker = format!("peer:{}:{}:dsh", remote.account_id, remote.device_id);
        let issued = self
            .store
            .issue(&format!("LAN peer {}", remote.name), Some(marker))
            .map_err(|error| anyhow::anyhow!("issuing the LAN token: {error}"))?;
        let token_frame = json!({
            "v": 1,
            "type": "lan.session",
            "token": issued.token,
        });
        if let Err(error) = session
            .send(
                serde_json::to_vec(&token_frame)
                    .unwrap_or_default()
                    .as_slice(),
            )
            .await
        {
            let _ = self.store.revoke(&issued.device.id);
            return Err(anyhow::anyhow!("sending the LAN token: {error}"));
        }

        let session = Arc::new(session);
        let (inbound_tx, inbound_rx) = mpsc::channel::<String>(64);
        let (outbound_tx, mut outbound_rx) = mpsc::channel::<Vec<u8>>(64);
        let peer_name = remote.device_id.clone();
        let peer_task = tokio::spawn(serve_peer(
            Arc::clone(&self),
            peer_name,
            Peer {
                inbound: inbound_rx,
                outbound: outbound_tx,
            },
        ));

        let reader_session = Arc::clone(&session);
        let reader = tokio::spawn(async move {
            loop {
                match reader_session.recv().await {
                    Ok(bytes) => {
                        let Ok(text) = String::from_utf8(bytes) else {
                            continue;
                        };
                        if inbound_tx.send(text).await.is_err() {
                            return;
                        }
                    }
                    Err(_) => return,
                }
            }
        });
        let writer_session = Arc::clone(&session);
        let writer = tokio::spawn(async move {
            while let Some(bytes) = outbound_rx.recv().await {
                if writer_session.send(&bytes).await.is_err() {
                    return;
                }
            }
        });

        let _ = peer_task.await;
        reader.abort();
        writer.abort();
        let _ = self.store.revoke(&issued.device.id);
        Ok(())
    }

    /// Run one punched connection: the same handshake and methods as a socket.
    ///
    /// Public because the accept loop lives in the boot sequence, which owns the
    /// engine. Everything below this call is transport-agnostic.
    pub async fn serve_punched(self: &Arc<Self>, stream: crate::net::engine::Stream) {
        serve_punched(Arc::clone(self), stream).await;
    }

    /// Bind the listener and start serving.
    ///
    /// `port` of `0` asks the OS for a free one; the default is the protocol's
    /// 19392, which is where a paired phone will look first.
    pub async fn bind(self: &Arc<Self>, port: u16) -> anyhow::Result<tokio::task::JoinHandle<()>> {
        // The mailbox starts with the listener. A retry on a busy port calls
        // `bind` again; that must not spawn a second manager.
        if self.stash().is_none() {
            let stash = crate::stash::StashManager::start(self);
            *self
                .stash
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(stash);
            // A revocation clears the device's mailbox on the relay. The roster
            // cannot reach the tunnel, so the hook is installed here, once.
            let weak = Arc::downgrade(self);
            self.store
                .set_revoke_hook(Some(Arc::new(move |device_id: &str| {
                    if let Some(server) = weak.upgrade() {
                        server.stash_revoked(device_id);
                    }
                })));
        }
        let router = Router::new()
            .route(&format!("{HTTP_PREFIX}/hello"), get(hello))
            .route(&format!("{HTTP_PREFIX}/pair"), post(pair))
            .route(WS_PATH, get(upgrade))
            // The side channel a punch needs. Reached through the relay's room
            // like every other path, which is why it lives beside them.
            .route(NET_SIGNAL_PATH, get(signal))
            .with_state(Arc::clone(self));

        // A phone can reach the host from the LAN by default; a headless Linux
        // install sets MIZAR_BIND=127.0.0.1 because its phones arrive through
        // the relay and nothing needs to listen on a public interface.
        let bind = std::env::var("MIZAR_BIND").unwrap_or_else(|_| "0.0.0.0".to_string());
        let listener = tokio::net::TcpListener::bind((bind.as_str(), port)).await?;
        let bound = listener.local_addr()?.port();
        self.port.store(bound, Ordering::Relaxed);

        // One listener for the whole host. A phone that is asleep still needs
        // to know the agent is blocked, and that must not depend on a socket
        // being open at the time.
        {
            let server = Arc::clone(self);
            let mut events = server.core.subscribe();
            tokio::spawn(async move {
                loop {
                    match events.recv().await {
                        Ok(agi_protocol::api::ApiEvent::InteractionRequested { interaction }) => {
                            server.notify_interaction(&interaction).await;
                        }
                        Ok(_) => {}
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(_) => return,
                    }
                }
            });
        }

        // The island. A row starts on a session event and ends on a verdict.
        // A narrative focus change is a third source: the same card goes out
        // again, throttled, so the relay can ride one low-priority update
        // instead of a push per record.
        {
            let server = Arc::clone(self);
            let mut events = server.core.subscribe();
            let mut states = server.core.subscribe_states();
            let mut narratives = server.core.subscribe_narrative();
            tokio::spawn(async move {
                let mut tracker = crate::activity::Tracker::default();
                let mut focus_throttles =
                    std::collections::HashMap::<SessionKey, agi_layout::FocusThrottle>::new();
                let mut published_focus = std::collections::HashMap::<SessionKey, String>::new();
                // Start with one reconciliation owed: a session may already be
                // running when this process starts, before any SessionUpdated
                // event has reached this loop. The first tick publishes that
                // card; subsequent ticks only run after a failed publish.
                let mut retry = true;
                let mut reconcile = tokio::time::interval(std::time::Duration::from_secs(10));
                reconcile.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                let mut registrations = tokio::time::interval(std::time::Duration::from_secs(60));
                registrations.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                let mut previous_audience: Vec<(String, Option<String>)> = Vec::new();
                loop {
                    tokio::select! {
                        _ = registrations.tick() => {
                            for body in server.store.push_registrations() {
                                if let Ok(answer) = server.relay_post("/push/v1/register", body).await {
                                    if activity_snapshot_needed(&answer) {
                                        retry = true;
                                    }
                                }
                            }
                            // The card has no other periodic writer. A 60-second
                            // republish is what refreshes iOS's `stale-date`;
                            // the relay skips it for Android.
                            let card = tracker.card();
                            if !card.is_empty() {
                                retry = !server.publish_card_with(&card, true).await;
                            }
                            // The lamp is allowed to go out while the computer
                            // is idle: a hook install removed with no turn
                            // running has no engine event of its own.
                            server.core.publish_engine_statuses();
                        }
                        _ = reconcile.tick() => {
                            let mut audience: Vec<_> = server.store.devices().into_iter().filter(|device| device.is_live()).map(|device| (device.id, device.model)).collect();
                            audience.sort();
                            if audience != previous_audience { retry = true; previous_audience = audience; }
                            // A safety net for an approval event the broadcast
                            // missed: the snapshot is the authority, and a
                            // change there is worth one push. Rows are not
                            // compared here because `running_since` moves with
                            // every session update; a row change has its own
                            // event.
                            let card = server.current_card().unwrap_or_default();
                            let known = tracker.card();
                                // `updated_at` can move during one turn, so
                                // compare the stable row identity and status,
                                // plus pending requests, while preserving the
                                // tracker's original runningSince.
                                let changed = card.rows.len() != known.rows.len()
                                    || card.rows.iter().zip(&known.rows).any(|(next, old)| {
                                        next.session_id != old.session_id
                                            || next.title != old.title
                                            || next.status != old.status
                                            || next.running_since != old.running_since
                                    })
                                    || card.approvals != known.approvals
                                    || card.pending != known.pending;
                            if retry || changed {
                                tracker.reconcile_authoritative(&card);
                                retry = !server.publish_card(&tracker.card()).await;
                            }
                        }
                        event = events.recv() => match event {
                            Ok(agi_protocol::api::ApiEvent::SessionUpdated { session }) => {
                                if !session.running {
                                    if let Some(card) = server.current_card() {
                                        if card.rows.iter().any(|row| row.session_id == session.key.to_string()) {
                                            tracker.reconcile_authoritative(&card);
                                            retry = !server.publish_card(&tracker.card()).await;
                                            continue;
                                        }
                                    }
                                    // Do not rely only on the state machine's terminal
                                    // frame to finish the card. A missed terminal frame
                                    // used to leave the island up until the app was
                                    // opened; the session list's running flag is the
                                    // durable second source.
                                    if !server
                                        .finish_card(&mut tracker, &session.key, true, "completed")
                                        .await
                                    {
                                        retry = true;
                                    }
                                    continue;
                                }
                                if let Some(card) = server.current_card() {
                                    let previous = tracker.card();
                                    tracker.reconcile_authoritative(&card);
                                    if tracker.card() != previous {
                                        retry = !server.publish_card(&tracker.card()).await;
                                    }
                                }
                            }
                            Ok(agi_protocol::api::ApiEvent::SessionRemoved { session }) => {
                                // An archived or vanished session: take it off the
                                // card, but "a turn finished" would be a claim
                                // nobody made.
                                if !server
                                    .finish_card(&mut tracker, &session, false, "completed")
                                    .await
                                {
                                    retry = true;
                                }
                            }
                            Ok(agi_protocol::api::ApiEvent::InteractionRequested { interaction: _ }) => {
                                if let Some(card) = server.current_card() {
                                    tracker.reconcile_authoritative(&card);
                                    retry = !server.publish_card(&tracker.card()).await;
                                }
                            }
                            Ok(agi_protocol::api::ApiEvent::InteractionResolved { id }) => {
                                let _ = tracker.approval_resolved(&id);
                                let card = server.current_card().unwrap_or_default();
                                tracker.reconcile_authoritative(&card);
                                retry = !server.publish_card(&tracker.card()).await;
                            }
                            Ok(_) => {}
                            Err(broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(_) => return,
                        },
                        frame = states.recv() => match frame {
                            Ok((session, bytes)) => {
                                let Ok(frame) = agi_protocol::state_frame::StateFrame::decode(&bytes)
                                else {
                                    continue;
                                };
                                if frame.state.kind() != agi_protocol::session_state::StateKind::Terminal {
                                    continue;
                                }
                                let reason = if frame.state == agi_protocol::session_state::SessionState::Completed {
                                    "completed"
                                } else {
                                    "interrupted"
                                };
                                if !server
                                    .finish_card(&mut tracker, &session, true, reason)
                                    .await
                                {
                                    retry = true;
                                }
                            }
                            Err(broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(_) => return,
                        },
                        narrative = narratives.recv() => match narrative {
                            Ok(agi_layout::NarrativeEvent::Update(update)) => {
                                let Ok(session) = update.session_id.parse::<SessionKey>() else {
                                    continue;
                                };
                                let on_card = tracker
                                    .card()
                                    .rows
                                    .iter()
                                    .any(|row| row.session_id == update.session_id);
                                if !narrative_focus_due(
                                    &mut focus_throttles,
                                    &mut published_focus,
                                    &session,
                                    &update.segment,
                                    on_card,
                                    activity_now(),
                                ) {
                                    continue;
                                }
                                retry = !server.publish_card(&tracker.card()).await;
                            }
                            Ok(_) => {}
                            Err(broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(_) => return,
                        },
                    }
                }
            });
        }

        Ok(tokio::spawn(async move {
            // With peer addresses: "the phone says it cannot connect" is
            // otherwise indistinguishable from "nothing arrived", and a request
            // replayed by the tunnel comes from 127.0.0.1 while a phone on this
            // network comes from its own address.
            let service = router.into_make_service_with_connect_info::<SocketAddr>();
            if let Err(error) = axum::serve(listener, service).await {
                tracing::error!("mizar listener stopped: {error}");
            }
        }))
    }

    /// Whether a pairing attempt is allowed right now.
    fn allow_attempt(&self) -> bool {
        let now = Instant::now();
        let mut attempts = self.attempts();
        while attempts
            .front()
            .is_some_and(|at| now.duration_since(*at) > Duration::from_secs(60))
        {
            attempts.pop_front();
        }
        if attempts.len() >= PAIR_ATTEMPTS_PER_MINUTE {
            return false;
        }
        attempts.push_back(now);
        true
    }

    /// The agent this phone connected for, when it said.
    ///
    /// A token minted through the account flow carries the choice, so a phone
    /// that picked "DSH" cannot see the Claude or Codex sessions at all -- the
    /// filter lives here, not in the phone's view code, because "only that
    /// agent's content" is a promise about what leaves this machine.
    fn engine_scope(device: &crate::store::Device) -> Option<agi_protocol::engine::EngineId> {
        let engine = crate::relay::engine_of_marker(device.model.as_deref()?)?;
        agi_protocol::engine::EngineId::parse(engine)
    }

    /// The agent one connection is bound to, if any.
    ///
    /// Two ways to have chosen one, and the order matters. A token minted by the
    /// relay carries the choice because it has to survive the reconnect the relay
    /// brokers; it wins, always, or a phone holding a DSH-scoped token could ask
    /// for Claude at `hello` and read another agent's conversations. A phone that
    /// paired by scanning a code has an unscoped token, so the choice rides on
    /// the socket instead.
    ///
    /// `None` means "all three", which is what every phone did before choosing
    /// was possible; an unscoped connection is not an error, it is the older
    /// contract, and this file keeps honouring it.
    pub(crate) fn connection_scope(
        device: &crate::store::Device,
        hello: Option<&Hello>,
    ) -> Option<agi_protocol::engine::EngineId> {
        let asked = hello
            .and_then(|hello| hello.engine.as_deref())
            .and_then(agi_protocol::engine::EngineId::parse);
        Self::engine_scope(device).or(asked)
    }

    /// The engines this connection may see, in the order the host tries them.
    ///
    /// One for a phone that chose an agent, all three for the older contract.
    /// Every per-engine answer is built from this rather than from the literal
    /// list, which is how `workspace.list` came to draw the other two agents'
    /// folders on a phone that had asked for one.
    fn visible_engines(
        scope: Option<agi_protocol::engine::EngineId>,
    ) -> Vec<agi_protocol::engine::EngineId> {
        match scope {
            Some(engine) => vec![engine],
            // OpenCode and Grok are opt-in engines: a phone that has not chosen
            // one (including an old build that does not know the name) must not
            // see its sessions in a merged legacy list. `host.info.engines`
            // still lists them so a picker can offer them; choosing one scopes
            // the connection and this function then returns it.
            None => agi_protocol::engine::EngineId::all()
                .into_iter()
                .filter(|engine| {
                    !matches!(
                        engine,
                        agi_protocol::engine::EngineId::Opencode
                            | agi_protocol::engine::EngineId::Grok
                            | agi_protocol::engine::EngineId::Antigravity
                    )
                })
                .collect(),
        }
    }

    /// Whether a session is one this connection may read.
    ///
    /// An unscoped token is the legacy "owner's phone" connection. It keeps the
    /// three engines it could name before OpenCode existed; an OpenCode session
    /// is visible only after the phone chooses OpenCode and the connection is
    /// scoped to it. `host.info.engines` still lists OpenCode for the picker.
    fn in_scope(scope: Option<agi_protocol::engine::EngineId>, session: &SessionKey) -> bool {
        match scope {
            Some(engine) => session.engine == engine,
            None => !matches!(
                session.engine,
                agi_protocol::engine::EngineId::Opencode
                    | agi_protocol::engine::EngineId::Grok
                    | agi_protocol::engine::EngineId::Antigravity
            ),
        }
    }

    /// Optional scope for one first-screen read.
    ///
    /// A self-hosted scanner token may have no token-level engine. Bootstrap
    /// lets that authenticated phone name one per read. A token that already
    /// carries an engine is authoritative and the payload cannot widen it.
    fn bootstrap_scope(
        &self,
        scope: Option<EngineId>,
        frame: &ClientFrame,
    ) -> Result<Option<EngineId>, &'static str> {
        self.payload_engine_scope(scope, frame, "bootstrapEngine")
    }

    fn operation_engine_scope(
        &self,
        scope: Option<EngineId>,
        frame: &ClientFrame,
    ) -> Result<Option<EngineId>, &'static str> {
        self.payload_engine_scope(scope, frame, "engineId")
    }

    fn payload_engine_scope(
        &self,
        scope: Option<EngineId>,
        frame: &ClientFrame,
        field: &'static str,
    ) -> Result<Option<EngineId>, &'static str> {
        let Some(engine) = frame.payload.get(field) else {
            return Ok(scope);
        };
        let Some(engine) = engine.as_str().and_then(EngineId::parse) else {
            return Err("the requested engine is not supported");
        };
        if self.core.engine(engine).is_none() {
            return Err("the requested engine is not hosted on this computer");
        }
        if scope.is_some_and(|authenticated| authenticated != engine) {
            return Err("the requested engine conflicts with the authenticated engine scope");
        }
        Ok(Some(engine))
    }

    /// The exact durable operation scope this authenticated connection can use.
    fn operation_scope(
        &self,
        device: &Device,
        scope: Option<EngineId>,
        session: Option<&SessionKey>,
    ) -> Result<OperationScope, ()> {
        let server_prefs = self.core.server_prefs();
        let server = if server_prefs.is_self_hosted() {
            let origin = agi_core::relay_probe::normalize_origin(server_prefs.origin_trimmed())
                .map_err(|_| ())?;
            format!("self-hosted:{origin}")
        } else {
            "official".to_string()
        };
        let (account, stable_device) = stable_operation_identity(device)?;
        let engine = session.map(|session| session.engine).or(scope).ok_or(())?;
        if self.core.engine(engine).is_none() {
            return Err(());
        }
        Ok(OperationScope::new(
            server,
            account,
            stable_device,
            engine.as_str(),
            session.map(ToString::to_string),
        ))
    }

    fn operation_error(id: String, error: OperationServiceError) -> ServerFrame {
        match error {
            OperationServiceError::Invalid => ServerFrame::error(
                Some(id),
                ErrorCode::MalformedFrame,
                "the operation id or request is invalid",
            ),
            OperationServiceError::Conflict => ServerFrame::error(
                Some(id),
                ErrorCode::MalformedFrame,
                "the operation id was already used for a different request",
            ),
            OperationServiceError::Unavailable | OperationServiceError::Inconsistent => {
                ServerFrame::error(
                    Some(id),
                    ErrorCode::RemoteError,
                    "the desktop could not read or persist the operation state",
                )
            }
        }
    }

    fn settings_error(id: String, error: SettingsError) -> ServerFrame {
        match error {
            SettingsError::Unavailable => ServerFrame::error(
                Some(id),
                ErrorCode::SettingsUnavailable,
                "the engine could not provide authoritative session settings",
            ),
            SettingsError::Unsupported => ServerFrame::error(
                Some(id),
                ErrorCode::SettingsUnsupported,
                "this agent does not expose authoritative session settings",
            ),
            SettingsError::Conflict => ServerFrame::error(
                Some(id),
                ErrorCode::SettingsConflict,
                "the session settings changed before this operation was applied",
            ),
            SettingsError::NotApplied | SettingsError::Partial => ServerFrame::error(
                Some(id),
                ErrorCode::SettingsUnavailable,
                "the engine did not atomically confirm the requested settings",
            ),
            SettingsError::Ambiguous => ServerFrame::error(
                Some(id),
                ErrorCode::SettingsUnavailable,
                "the engine settings write has an unknown outcome",
            ),
        }
    }

    fn settings_failure_code(error: SettingsError) -> &'static str {
        match error {
            SettingsError::Unavailable | SettingsError::NotApplied | SettingsError::Partial => {
                "SETTINGS_UNAVAILABLE"
            }
            SettingsError::Unsupported => "SETTINGS_UNSUPPORTED",
            SettingsError::Conflict => "SETTINGS_CONFLICT",
            SettingsError::Ambiguous => "SETTINGS_OUTCOME_UNKNOWN",
        }
    }

    fn prompt_delivery_is_ambiguous(error: &EngineError) -> bool {
        match error {
            EngineError::NotConnected { .. } | EngineError::Timeout(_) => true,
            EngineError::Upstream { code, .. } => matches!(
                code.as_str(),
                // Generic transport failures.
                "NOT_CONNECTED" | "REMOTE_ERROR" | "TIMEOUT" | "LINK_CLOSED" | "CLOSED"
                    // Claude: every code emitted after the child may have read
                    // the frame. A retry must observe the original operation id
                    // rather than starting a second child.
                    | "CLAUDE_FROZEN_OPERATION_PENDING"
                    | "CLAUDE_FROZEN_TURN_UNAVAILABLE"
                    | "CLAUDE_FROZEN_TRANSCRIPT_UNCONFIRMED"
                    | "CLAUDE_FROZEN_TURN_MISMATCH"
                    | "CLAUDE_FROZEN_UPSTREAM_EXIT"
            ),
            EngineError::Unsupported { .. } | EngineError::UnknownSession(_) => false,
        }
    }

    /// One Mizar method call.
    async fn call(
        &self,
        device: &crate::store::Device,
        scope: Option<agi_protocol::engine::EngineId>,
        frame: &ClientFrame,
    ) -> ServerFrame {
        let id = frame.id.clone().unwrap_or_default();
        if device.access == DeviceAccess::BootstrapRead
            && !bootstrap_read_method_allowed(device, &frame.kind)
        {
            return ServerFrame::error(
                Some(id),
                ErrorCode::Unauthenticated,
                "this token is limited to read-only onboarding methods",
            );
        }

        match frame.kind.as_str() {
            // The cheapest frame the phone can ask for, and the only one that
            // answers without touching the store: a round trip measured with it
            // is the link, not this machine's work. Answered before any method
            // lookup for the same reason -- see the phone's `measureLatency`.
            "ping" => {
                let time = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|since| since.as_millis() as f64)
                    .unwrap_or_default();
                ServerFrame::ok(id, json!({ "time": time }))
            }
            "host.info" => {
                let addresses = self.addresses();
                // What this host can do beyond the base protocol. The app gates
                // a feature on the capability rather than on a probe: without
                // it, the balance card says the host does not support balance
                // and never asks.
                //
                // The wallet belongs to DSH, so a phone scoped to another agent
                // is not offered it: a card that can only say "unsupported" is
                // worse than no card. Skills are this machine's own disk and do
                // not depend on the agent the phone chose, so that bit is
                // unconditional.
                let mut capabilities: Vec<&str> = Vec::new();
                if self.core.engine(EngineId::Dsh).is_some()
                    && scope.is_none_or(|engine| engine == EngineId::Dsh)
                {
                    capabilities.push("deepseek.balance.v1");
                }
                capabilities.push("agent.skills.v1");
                // The repository is on this machine's disk, not the agent's:
                // every engine's sessions have a working directory, so this bit
                // is unconditional too.
                capabilities.push("workspace.git.v1");
                capabilities.push("workspace.gitDetail.v1");
                // The composer can have this machine's model service rewrite a
                // draft before it is sent. The method exists on every engine,
                // but only one whose product owns a model service can answer it
                // (`ENHANCE_UNSUPPORTED` otherwise), so the bit is advertised
                // unconditionally: what it promises is "this host knows the
                // method", which is what the app feature-detects.
                capabilities.push("session.promptEnhance.v1");
                // Which agents this computer serves, so the phone can ask which
                // one to open instead of having to guess from a merged list. The
                // keys are the wire names `EngineId::parse` accepts.
                let session_snapshot = self.core.snapshot().sessions;
                let available: Vec<_> = agi_protocol::engine::EngineId::all()
                    .into_iter()
                    .filter_map(|engine_id| {
                        self.core.engine(engine_id).map(|engine| {
                            let session = session_snapshot
                                .iter()
                                .find(|session| session.key.engine == engine_id)
                                .map(|session| session.key.clone());
                            (engine_id, engine, session)
                        })
                    })
                    .collect();
                let (probes, operations_ready) = tokio::join!(
                    join_all(available.into_iter().map(
                        |(engine_id, engine, session)| async move {
                            let status = self.core.status_of(engine_id);
                            let capabilities =
                                probe_read_capabilities(engine.as_ref(), session.as_ref()).await;
                            (engine_id, status, capabilities)
                        }
                    )),
                    self.operations.ready(),
                );
                let engines: Vec<Value> = probes
                    .into_iter()
                    .map(|(engine_id, status, read_capabilities)| {
                        let status = status.unwrap_or_else(|| agi_protocol::api::EngineStatus {
                            engine: engine_id,
                            connected: false,
                            available: false,
                            configured: false,
                            engaged: false,
                            capabilities: agi_protocol::engine::Capabilities::default(),
                            detail: Some("this agent is not hosted".to_string()),
                            sessions: 0,
                        });
                        json!({
                        "id": engine_id.as_str(),
                        "label": engine_id.label(),
                        "connected": status.connected,
                        "engaged": status.engaged,
                        "available": status.available,
                        "configured": status.configured,
                        "attachments": status.capabilities.attachments,
                        "detail": status.detail,
                        "capabilities": read_capabilities,
                        })
                    })
                    .collect();
                // These bits describe methods this host implements. The
                // per-engine fields above carry the actual current answers, so
                // an agent whose session cannot answer settings today is
                // represented by `capabilities.settings.supported: false`, not
                // by withholding the host method and pretending this desktop is
                // old. Withholding it made iOS show "update AGI Mizar" on a
                // current build whenever no session happened to support it.
                capabilities.push("ios.bootstrap.v1");
                capabilities.push("narrative.v1");
                capabilities.push("delegation.portal.v1");
                capabilities.push("agent.capabilities.v1");
                capabilities.push("session.catalog.v1");
                capabilities.push("session.settings.v1");
                capabilities.push("session.queue.v1");
                if operations_ready
                    && EngineId::all()
                        .into_iter()
                        .any(|engine| self.core.engine(engine).is_some())
                {
                    capabilities.push("session.create.v1");
                }
                ServerFrame::ok(
                    id,
                    json!({
                        "hostId": self.store.host_id(),
                        "hostName": self.store.host_name(),
                        "home": self.home,
                        "protocolVersion": PROTOCOL_VERSION,
                        "addresses": addresses,
                        "desktop": { "os": os_name(), "client": "AGI Mizar" },
                        "engines": engines,
                        "remote": remote_view(&self.core.remote_prefs()),
                        // What this connection is bound to. Absent on a phone
                        // that did not choose, which is also what an older host
                        // says -- so the phone reads "no answer" and "no choice"
                        // as the same thing and does not invent a filter.
                        "engine": scope.map(|engine| engine.as_str()),
                        // Built above, beside `addresses`: the same list the
                        // app reads to decide what to offer this connection.
                        "plugin": {
                            "id": "dsh-mizar",
                            "capabilities": capabilities,
                        },
                        // `null` when no tunnel is configured, which the phone
                        // reads as "there is no relay route".
                        "relay": self.relay_facts(),
                        // The direct path's key, or `null` when this host has
                        // none. A phone that sees it grows a `.p2p` route; one
                        // that sees `null` keeps the two it had.
                        "netEndpointId": self.net_endpoint_id(),
                        // Additive diagnosis: candidates, STUN and a gateway
                        // mapping, all in one place a log or a test can read.
                        "p2p": self.p2p_facts(),
                    }),
                )
            }

            "session.list" => {
                let effective_scope = match self.bootstrap_scope(scope, frame) {
                    Ok(scope) => scope,
                    Err(message) => {
                        return ServerFrame::error(Some(id), ErrorCode::MalformedFrame, message)
                    }
                };
                // A client asking for the list is the moment to make it
                // current: the store only moves on engine events, and an
                // archive made in DSH's own GUI emits none. One persistence
                // read per reader is the price of "refresh" being true.
                if effective_scope.is_none_or(|engine| engine == EngineId::Dsh) {
                    self.core.refresh_sessions(EngineId::Dsh).await;
                }
                let snapshot = self.core.snapshot();
                let activity = self.current_card().unwrap_or_default();
                let items: Vec<SessionRow> = snapshot
                    .sessions
                    .iter()
                    .filter(|session| {
                        Self::in_scope(effective_scope, &session.key)
                            && self.peer_owns(device, &session.key)
                    })
                    .map(|session| {
                        session_row(
                            session,
                            &activity.rows,
                            None,
                            self.core.delegation_provenance(&session.key),
                        )
                    })
                    .collect();
                ServerFrame::ok(id, json!({ "items": items }))
            }

            // An incremental directory for clients that can retain cursors.
            // The old full methods stay below, byte-for-byte compatible, so a
            // phone that has not learned this method keeps working.
            "session.catalog" => {
                // An omitted payload is the same fresh read as `{}`: the
                // method only takes an optional cursor, so a phone that has
                // nothing to resume sends no object at all. Null is its wire
                // spelling for an omitted payload. Anything else is a client
                // bug and stays rejected.
                let cursor = match &frame.payload {
                    Value::Null => None,
                    Value::Object(payload) => match payload.get("cursor") {
                        None | Some(Value::Null) => None,
                        Some(Value::String(cursor)) if !cursor.is_empty() => Some(cursor.as_str()),
                        Some(_) => {
                            return ServerFrame::error(
                                Some(id),
                                ErrorCode::MalformedFrame,
                                "session.catalog cursor must be a non-empty string",
                            )
                        }
                    },
                    _ => {
                        return ServerFrame::error(
                            Some(id),
                            ErrorCode::MalformedFrame,
                            "session.catalog payload must be an object or null",
                        )
                    }
                };
                let stamped_scope = self.catalog_scope(device, scope);
                let ticket = self.catalog.begin(&stamped_scope);
                let effective_scope = stamped_scope.engine;

                let mut complete = true;
                for engine_id in Self::visible_engines(effective_scope) {
                    let Some(engine) = self.core.engine(engine_id) else {
                        complete &= effective_scope != Some(engine_id);
                        continue;
                    };
                    let status = self.core.status_of(engine_id);
                    let configured = status.as_ref().is_some_and(|status| status.configured);
                    let connected = engine.status().0;
                    let explicitly_scoped = effective_scope == Some(engine_id);
                    if explicitly_scoped && !connected {
                        complete = false;
                    }
                    if engine_id == EngineId::Dsh
                        && !connected
                        && (explicitly_scoped || (effective_scope.is_none() && configured))
                    {
                        complete = false;
                    }
                }
                let refresh_dsh = catalog_requires_dsh(
                    effective_scope,
                    self.core.engine(EngineId::Dsh).is_some(),
                    self.core
                        .status_of(EngineId::Dsh)
                        .is_some_and(|status| status.configured),
                );
                if refresh_dsh {
                    complete &= self.core.refresh_sessions(EngineId::Dsh).await;
                }
                if !complete {
                    return ServerFrame::ok(
                        id,
                        serde_json::to_value(CatalogResult::incomplete()).unwrap(),
                    );
                }

                let activity = self.current_card().unwrap_or_default();
                let snapshot = self.core.snapshot();
                let sessions: Vec<Value> = snapshot
                    .sessions
                    .iter()
                    .filter(|session| {
                        Self::in_scope(effective_scope, &session.key)
                            && self.peer_owns(device, &session.key)
                    })
                    .filter_map(|session| {
                        // A catalog row builds from projections only and never
                        // reads a transcript body, so there is nothing to pair a
                        // before/after read against: publish the one Core
                        // retained token this row construction observes. A
                        // staged `session.messages` validates its own token.
                        let revision = self.core.session_history_revision(&session.key);
                        let row = session_row(
                            session,
                            &activity.rows,
                            revision,
                            self.core.delegation_provenance(&session.key),
                        );
                        serde_json::to_value(row).ok()
                    })
                    .collect();
                let visible_session_ids: std::collections::HashSet<String> = sessions
                    .iter()
                    .filter_map(|row| row.get("sessionId").and_then(Value::as_str))
                    .map(str::to_string)
                    .collect();

                let peer = Self::peer_key(device).is_some();
                let (workspaces, workspace_scanned_at) = if let Some((workspaces, scanned_at)) =
                    self.catalog.reusable_workspaces(
                        &stamped_scope,
                        cursor,
                        &sessions,
                        Duration::from_secs(15),
                    ) {
                    (workspaces, scanned_at)
                } else {
                    let mut workspaces = Vec::new();
                    for engine_id in Self::visible_engines(effective_scope) {
                        let Some(engine) = self.core.engine(engine_id) else {
                            continue;
                        };
                        if effective_scope.is_none()
                            && !self
                                .core
                                .status_of(engine_id)
                                .is_some_and(|status| status.configured)
                        {
                            continue;
                        }
                        match engine.workspaces().await {
                            Ok(spaces) => {
                                for (index, space) in spaces.into_iter().enumerate() {
                                    let mut row = workspace_row(engine_id, index, space);
                                    if peer {
                                        if let Some(ids) =
                                            row.get_mut("sessionIds").and_then(Value::as_array_mut)
                                        {
                                            ids.retain(|id| {
                                                id.as_str().is_some_and(|id| {
                                                    visible_session_ids.contains(id)
                                                })
                                            });
                                        }
                                    }
                                    workspaces.push(row);
                                }
                            }
                            Err(error) if error.code() == "UNSUPPORTED" => {}
                            Err(_) => {
                                return ServerFrame::ok(
                                    id,
                                    serde_json::to_value(CatalogResult::incomplete()).unwrap(),
                                )
                            }
                        }
                    }
                    if peer && !self.core.remote_prefs().allow_all_workspaces {
                        let allowed = self.core.remote_prefs().workspaces;
                        workspaces.retain(|row| {
                            row.get("path").and_then(Value::as_str).is_some_and(|path| {
                                allowed.iter().any(|candidate| {
                                    candidate.trim_end_matches('/') == path.trim_end_matches('/')
                                })
                            })
                        });
                    }
                    (workspaces, Instant::now())
                };

                if !self.catalog_scope_is_current(device, effective_scope, &stamped_scope) {
                    return ServerFrame::ok(
                        id,
                        serde_json::to_value(CatalogResult::incomplete()).unwrap(),
                    );
                }

                let projection = match CatalogProjection::new(sessions, workspaces) {
                    Ok(projection) => projection,
                    Err(message) => {
                        return ServerFrame::error(Some(id), ErrorCode::Internal, message)
                    }
                };
                let result = self.catalog.commit(
                    &stamped_scope,
                    ticket,
                    cursor,
                    projection,
                    workspace_scanned_at,
                );
                match serde_json::to_value(result) {
                    Ok(value) => ServerFrame::ok(id, value),
                    Err(error) => ServerFrame::error(
                        Some(id),
                        ErrorCode::Internal,
                        format!("could not encode session.catalog: {error}"),
                    ),
                }
            }

            "session.narrative" => {
                let Some(key) = self.scoped_session_of(device, scope, frame) else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::MalformedFrame,
                        "session.narrative needs a sessionId",
                    );
                };
                let listed = self
                    .core
                    .snapshot()
                    .sessions
                    .iter()
                    .any(|session| session.key == key);
                if !listed && !self.known_delegated_child(&key) {
                    return ServerFrame::error(Some(id), ErrorCode::RemoteError, "UNKNOWN_SESSION");
                }
                let cached = self.core.retained_records(&key);
                let records = if !cached.is_empty() {
                    cached
                } else if let Some(engine) = self.core.engine(key.engine) {
                    match engine.records(&key, 400, None).await {
                        Ok(page) => page,
                        Err(error) => {
                            tracing::debug!(
                                "session.narrative records for {key} were not read: {error}"
                            );
                            Vec::new()
                        }
                    }
                } else {
                    Vec::new()
                };
                self.core.reconcile_narrative_with_records(&key, &records);
                match serde_json::to_value(self.core.narrative_snapshot(&key)) {
                    Ok(value) => ServerFrame::ok(id, value),
                    Err(error) => ServerFrame::error(
                        Some(id),
                        ErrorCode::Internal,
                        format!("could not encode session.narrative: {error}"),
                    ),
                }
            }

            "session.messages" => {
                let Some(key) = self.scoped_session_of(device, scope, frame) else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::MalformedFrame,
                        "session.messages needs a sessionId",
                    );
                };
                let before = frame.payload.get("beforeSeq").and_then(Value::as_i64);
                let limit = frame
                    .payload
                    .get("maxMessages")
                    .and_then(Value::as_u64)
                    .map(|value| value.clamp(1, 400) as usize)
                    .unwrap_or(200);

                let Some(engine) = self.core.engine(key.engine) else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::RemoteError,
                        format!("no engine for {}", key.engine),
                    );
                };
                // What the phone already holds. `null` is an explicit "nothing"
                // (a reinstall), and an absent key is "no claim" -- the host's
                // own memory, which this host has none of, so it answers with
                // the newest page. A numeric position filters the page: without
                // it every incremental sync of a changed session paid for the
                // newest two hundred raw records to receive the three that were
                // new.
                let after = frame.payload.get("afterSeq");
                let after_seq: Option<i64> = match after {
                    None => None,
                    Some(Value::Null) => Some(-1),
                    Some(value) => value
                        .as_i64()
                        .or_else(|| value.as_f64().map(|number| number as i64)),
                };
                // A numeric position is a delta: the phone is asking for what is
                // new, and `hasMore` describes older history it already tracks.
                let delta = after_seq.is_some_and(|position| position >= 0);
                let mut context = self
                    .core
                    .snapshot()
                    .sessions
                    .iter()
                    .find(|session| session.key == key)
                    .and_then(|session| session.context)
                    .map(|pressure| {
                        json!({
                            "window": pressure.window,
                            "pressureTokens": pressure.used,
                            "projectedTokens": pressure.used,
                            // An integer: the app decodes this as `Int`, and a
                            // fractional one makes the whole page fail to decode
                            // rather than merely draw oddly.
                            "percent": pressure.percent.round().clamp(0.0, 100.0) as u64,
                        })
                    })
                    .unwrap_or(Value::Null);

                // Read the body token before the page so a same-seq replacement
                // that lands during the read can be detected. It is not part
                // of the page and must not turn an unchanged read into a
                // different answer.
                let revision_before = self.core.session_history_revision(&key);
                match engine.records(&key, limit, before).await {
                    Ok(mut records) => {
                        // The snapshot's context is folded from the projections
                        // and does not move when a compaction rewrites the
                        // history until the next projection arrives. That left
                        // the phone showing the pre-compaction percentage after
                        // a manual refresh while `session.stats` (which asks
                        // DSH directly) already said 9%. The one page that
                        // carries the compaction divider is exactly the page
                        // that must also refresh the context from the engine.
                        let compacted = records.iter().any(|record| {
                            record.kind == RecordKind::Notice
                                && record.text.as_deref().is_some_and(|text| {
                                    text.to_ascii_lowercase().contains("compact")
                                })
                        });
                        if compacted {
                            if let Ok(usage) = engine.usage(&key).await {
                                if let Some(fresh) = usage.context {
                                    if let (
                                        Some(window),
                                        Some(pressure),
                                        Some(projected),
                                        Some(percent),
                                    ) = (
                                        fresh.window,
                                        fresh.pressure_tokens,
                                        fresh.projected_tokens,
                                        fresh.percent,
                                    ) {
                                        context = json!({
                                            "window": window,
                                            "pressureTokens": pressure,
                                            "projectedTokens": projected,
                                            "percent": percent,
                                        });
                                    }
                                }
                            }
                        }
                        // The log cut is the newest record the engine returned,
                        // taken before the delta filter: a delta with nothing
                        // new must still report where the log stands, or the
                        // phone's stored `throughSeq` would go backwards.
                        let as_of = records.last().map(|record| record.seq).unwrap_or(0);
                        let page_was_full = records.len() >= limit;
                        if let Some(position) = after_seq {
                            records.retain(|record| record.seq > position);
                        }
                        // The oldest *raw* position, not the oldest record the
                        // phone can draw. DSH's page may be mostly tool calls,
                        // which are deliberately not on the phone wire; without
                        // this cursor the client cannot ask for the next page
                        // after one that projects to nothing.
                        let mut oldest_raw = records.first().map(|record| record.seq);
                        // `records[]` is a list of *envelopes*, not of bare
                        // events: `{"type":"event","event":{…}}`, the shape the
                        // golden fixture pins. The
                        // phones tolerate a flat event (`event ?? raw`), which is
                        // how this drifted without anyone noticing.
                        let mut records_out: Vec<Value> =
                            records.iter().filter_map(record_to_envelope).collect();
                        // The phone's turn cards and Files page read deliverables
                        // from `turn/end.mizarDeliverables`, but the shared Record
                        // model carries no raw event extras and the synthesized
                        // turn/end had dropped the plugin's key. Recover the
                        // present calls from the same page and put them back.
                        attach_turn_deliverables(&mut records_out, &records);
                        // What each turn cost, hung on its own `turn/end` -- the
                        // one place the phone reads it, and the one place it was
                        // always empty. An engine that cannot say answers with an
                        // empty map, so the footer falls back to its own words
                        // rather than to a number nobody counted.
                        //
                        // Only when this page actually carries a finished turn:
                        // `turn_usage` is a second page read through the engine
                        // (a `session/follow` open plus one fetch), and paying it
                        // for a page of prompts mid-turn was the single largest
                        // host cost of a history sync -- 342 sessions meant 342
                        // extra engine reads whose answers had nowhere to hang.
                        if records
                            .iter()
                            .any(|record| record.kind == RecordKind::TurnEnd)
                        {
                            if let Ok(totals) = engine.turn_usage(&key).await {
                                attach_turn_usage(&mut records_out, &totals);
                            }
                        }
                        // One frame has to carry the page: the relay drops an
                        // oversized frame without telling anyone and iOS closes
                        // the socket above a mebibyte, so a page that would not
                        // fit is cut at its oldest end here and `hasMore` sends
                        // the phone back for the rest.
                        let (records_out, trimmed) = trim_page_bytes(records_out, PAGE_BYTES_MAX);
                        if trimmed > 0 {
                            // The cursor now names the first record that
                            // actually shipped, not the one that was cut.
                            oldest_raw = records_out.first().and_then(envelope_seq).or(oldest_raw);
                            tracing::debug!(
                                "mizar: trimmed {trimmed} record(s) from a {key} page to fit one frame"
                            );
                        }
                        // A same-seq body replacement adds no record, so the
                        // page above cannot show it on its own. Publish the
                        // token only when it was known before the read and
                        // still names the same body after the successful stage;
                        // a token that moved mid-read is not a claim about this
                        // page. Absence is "unknown", never "unchanged".
                        let revision_after = self.core.session_history_revision(&key);
                        let content_revision = match (&revision_before, &revision_after) {
                            (Some(before), Some(after)) if before == after => Some(after.clone()),
                            _ => None,
                        };
                        let mut result = json!({
                            "sessionId": key.to_string(),
                            "asOfSeq": as_of,
                            "oldestRawSeq": oldest_raw,
                            "records": records_out,
                            // A delta page is not the head of history:
                            // whether older records exist is a fact the
                            // phone's own backfill already tracks, and
                            // overwriting it here made every incremental
                            // sync claim there was more to fetch.
                            "hasMore": !delta && (page_was_full || trimmed > 0),
                            // The phone merges this into its cached usage frame;
                            // `null` means "this host cannot say", not zero.
                            "context": context,
                        });
                        if let Some(revision) = content_revision {
                            result["contentRevision"] = json!(revision);
                        }
                        attach_narrative(&mut result, &self.core, &key);
                        ServerFrame::ok(id, result)
                    }
                    Err(error) => {
                        if error.code() == "UNKNOWN_SESSION" && self.known_delegated_child(&key) {
                            return self
                                .archived_messages(id, &key, before, after_seq, limit, delta);
                        }
                        ServerFrame::error(
                            Some(id),
                            ErrorCode::from_engine(error.code()),
                            error.to_string(),
                        )
                    }
                }
            }

            // The turn's streamed intervals, replayed. The live state channel
            // only carries what is happening now, so a phone that was disconnected
            // mid-turn came back to an empty interval and a hole where the
            // conversation should be. This hands the whole turn back.
            "session.stream" => {
                let Some(key) = self.scoped_session_of(device, scope, frame) else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::MalformedFrame,
                        "session.stream needs a sessionId",
                    );
                };
                let replay = self.core.stream_of(&key);
                let (turn, state, interval, text_seq, truncated, entries) = match replay {
                    Some(replay) => (
                        replay.turn.map(Value::from).unwrap_or(Value::Null),
                        json!(replay.state.code()),
                        json!(replay.interval),
                        json!(replay.text_seq),
                        json!(replay.truncated),
                        replay.entries,
                    ),
                    // A session that never ran a turn on this host has nothing to
                    // replay. That is an empty answer, not an error: the phone's
                    // older sessions are exactly this case, and a refusal would
                    // make it fall back for no reason.
                    None => (
                        Value::Null,
                        json!(SessionState::Idle.code()),
                        json!(0),
                        json!(0),
                        json!(false),
                        Vec::new(),
                    ),
                };
                let entries: Vec<Value> = entries
                    .into_iter()
                    .map(|entry| {
                        json!({
                            "interval": entry.interval,
                            "state": entry.state.code(),
                            "text": entry.text,
                            "final": entry.final_,
                        })
                    })
                    .collect();
                ServerFrame::ok(
                    id,
                    json!({
                        "sessionId": key.to_string(),
                        "turn": turn,
                        "state": state,
                        "interval": interval,
                        "textSeq": text_seq,
                        "truncated": truncated,
                        "entries": entries,
                    }),
                )
            }

            // The phone's title, usage panel, model row and permission badge all
            // come from this one frame; the old plugin answered it straight from
            // `session/projections`, and this does the same through the engine.
            "session.stats" => {
                let Some(key) = self.scoped_session_of(device, scope, frame) else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::MalformedFrame,
                        "session.stats needs a sessionId",
                    );
                };
                let Some(engine) = self.core.engine(key.engine) else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::RemoteError,
                        format!("no engine for {}", key.engine),
                    );
                };
                let mut usage = match engine.usage(&key).await {
                    Ok(usage) => usage,
                    Err(error) => {
                        // An empty frame is the right answer — the app keeps what
                        // it has — but silence would hide a projection that
                        // stopped answering, which is how the first version of
                        // this feature went unnoticed for months.
                        tracing::warn!(
                            "mizar: session.stats could not read projections for {key} — {error}"
                        );
                        Default::default()
                    }
                };
                // Whatever the engine could not project, the host already knows:
                // the aggregate it keeps for the window has a title and a context
                // reading for every session it lists.
                if let Some(session) = self
                    .core
                    .snapshot()
                    .sessions
                    .iter()
                    .find(|session| session.key == key)
                {
                    if usage.title.is_none() {
                        usage.title = session.title.clone();
                    }
                    if usage.context.is_none() {
                        // `used` is the pressure reading, not the projected one;
                        // repeating it in both fields would make the app draw the
                        // same number twice.
                        usage.context = session.context.map(|pressure| UsageContext {
                            window: Some(pressure.window),
                            pressure_tokens: Some(pressure.used),
                            projected_tokens: None,
                            percent: Some(pressure.percent.round().clamp(0.0, 100.0) as u64),
                            breakdown: None,
                        });
                    }
                }
                ServerFrame::ok(
                    id,
                    json!({
                        "sessionId": key.to_string(),
                        "asOfSeq": Value::Null,
                        "stats": usage,
                    }),
                )
            }

            // The phone's goal and plan cards. Both values come from the session
            // projections, so an engine without them answers two nulls rather
            // than an error: the cards simply stay hidden, which is what an old
            // desktop or another agent product should look like.
            "session.goalPlan" => {
                let Some(key) = self.scoped_session_of(device, scope, frame) else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::MalformedFrame,
                        "session.goalPlan needs a sessionId",
                    );
                };
                let Some(engine) = self.core.engine(key.engine) else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::RemoteError,
                        format!("no engine for {}", key.engine),
                    );
                };
                match engine.goal_plan(&key).await {
                    Ok(goal_plan) => ServerFrame::ok(
                        id,
                        json!({
                            "sessionId": key.to_string(),
                            "goal": goal_plan.goal,
                            "plan": goal_plan.plan,
                        }),
                    ),
                    Err(error) => ServerFrame::error(
                        Some(id),
                        ErrorCode::from_engine(error.code()),
                        error.to_string(),
                    ),
                }
            }

            // The phone's background-task list. Same scope rules as the goal
            // card: a missing id, a session this connection cannot see, and an
            // engine this host does not run are the same three failures, and an
            // engine with no job log answers an empty `tasks` array.
            "session.backgroundTasks" => {
                let Some(key) = self.scoped_session_of(device, scope, frame) else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::MalformedFrame,
                        "session.backgroundTasks needs a sessionId",
                    );
                };
                let Some(engine) = self.core.engine(key.engine) else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::RemoteError,
                        format!("no engine for {}", key.engine),
                    );
                };
                match engine.background_tasks(&key).await {
                    Ok(tasks) => ServerFrame::ok(
                        id,
                        json!({
                            "sessionId": key.to_string(),
                            "tasks": tasks,
                        }),
                    ),
                    Err(error) => ServerFrame::error(
                        Some(id),
                        ErrorCode::from_engine(error.code()),
                        error.to_string(),
                    ),
                }
            }

            // The composer's Git pill: how much is uncommitted in the directory
            // this session works in. Read-only and additive; a session whose
            // directory holds no repository answers `null`, while a Git that ran
            // and failed answers an error so the phone keeps what it drew.
            //
            // The directory comes from the host's own record, never from the
            // frame: the payload is read for a session id and nothing else, so a
            // client cannot point this at a repository it was not given.
            "session.workspaceGit" => {
                let Some(key) = self.scoped_session_of(device, scope, frame) else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::MalformedFrame,
                        "session.workspaceGit needs a sessionId",
                    );
                };
                let Some(engine) = self.core.engine(key.engine) else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::RemoteError,
                        format!("no engine for {}", key.engine),
                    );
                };
                let answer = match engine.session_cwd(&key).await {
                    Ok(cwd) => crate::git::summarize(&cwd).await,
                    Err(error) => {
                        // An adapter that cannot name a working directory has
                        // nothing to draw; that is not a failed Git read, and
                        // making it one would flash an error on every refresh.
                        tracing::debug!(
                            "mizar: session.workspaceGit has no cwd for {key} — {error}"
                        );
                        Ok(None)
                    }
                };
                match answer {
                    Ok(git) => ServerFrame::ok(
                        id,
                        json!({
                            "sessionId": key.to_string(),
                            "git": git.map(crate::git::GitSummary::to_json),
                        }),
                    ),
                    Err(error) => ServerFrame::error(Some(id), ErrorCode::RemoteError, error),
                }
            }

            // The same session-scoped Git read as `session.workspaceGit`, with
            // per-file detail. Still read-only and never handed a path from the
            // frame.
            "session.workspaceGitDetail" => {
                let Some(key) = self.scoped_session_of(device, scope, frame) else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::MalformedFrame,
                        "session.workspaceGitDetail needs a sessionId",
                    );
                };
                let Some(engine) = self.core.engine(key.engine) else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::RemoteError,
                        format!("no engine for {}", key.engine),
                    );
                };
                let answer = match engine.session_cwd(&key).await {
                    Ok(cwd) => crate::git::detail(&cwd).await,
                    Err(error) => {
                        tracing::debug!(
                            "mizar: session.workspaceGitDetail has no cwd for {key} — {error}"
                        );
                        Ok(None)
                    }
                };
                match answer {
                    Ok(detail) => ServerFrame::ok(
                        id,
                        json!({
                            "sessionId": key.to_string(),
                            "detail": detail.map(|detail| detail.to_json()),
                        }),
                    ),
                    Err(error) => ServerFrame::error(Some(id), ErrorCode::RemoteError, error),
                }
            }

            // One file's unified diff inside this session's repository. The
            // relative path is validated before Git is asked anything; the
            // repository root still comes from the session's own cwd.
            "session.workspaceGitDiff" => {
                let Some(key) = self.scoped_session_of(device, scope, frame) else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::MalformedFrame,
                        "session.workspaceGitDiff needs a sessionId",
                    );
                };
                let Some(path) = frame.payload.get("path").and_then(Value::as_str) else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::MalformedFrame,
                        "session.workspaceGitDiff needs a path",
                    );
                };
                if !crate::git::validate_relative_path(path) {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::MalformedFrame,
                        "session.workspaceGitDiff needs a relative path",
                    );
                }
                let Some(engine) = self.core.engine(key.engine) else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::RemoteError,
                        format!("no engine for {}", key.engine),
                    );
                };
                let answer = match engine.session_cwd(&key).await {
                    Ok(cwd) => crate::git::file_diff(&cwd, path).await,
                    Err(error) => {
                        tracing::debug!(
                            "mizar: session.workspaceGitDiff has no cwd for {key} — {error}"
                        );
                        Ok(None)
                    }
                };
                match answer {
                    Ok(diff) => ServerFrame::ok(
                        id,
                        json!({
                            "sessionId": key.to_string(),
                            "diff": diff.map(|diff| diff.to_json()),
                        }),
                    ),
                    Err(error) => ServerFrame::error(Some(id), ErrorCode::RemoteError, error),
                }
            }

            // The composer's rewrite: the phone's draft goes to this machine's
            // model service and comes back as text. It names a session for the
            // same reason every other method does — scoping and peer ownership —
            // but it is a one-shot completion: no turn starts and nothing is
            // written to the log.
            //
            // The draft and the instructions are the operator's words. They are
            // passed through and never logged, and the only machine they reach
            // beyond this one is the model provider the session would use for a
            // normal turn.
            "session.enhancePrompt" => {
                let Some(key) = self.scoped_session_of(device, scope, frame) else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::MalformedFrame,
                        "session.enhancePrompt needs a sessionId",
                    );
                };
                // Trimmed, and refused when blank: a rewrite with no words to
                // rewrite (or no instructions to rewrite them by) would spend a
                // model call to answer nothing.
                let field = |name: &str| {
                    frame
                        .payload
                        .get(name)
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|text| !text.is_empty())
                        .map(str::to_string)
                };
                let (Some(provider), Some(model), Some(system), Some(draft)) = (
                    field("provider"),
                    field("model"),
                    field("system"),
                    field("draft"),
                ) else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::MalformedFrame,
                        "session.enhancePrompt needs provider, model, system and draft",
                    );
                };
                // The phone asks for a budget; the host bounds it, so a client
                // cannot make one rewrite cost an unbounded number of tokens.
                // Absent means the app's default.
                let max_tokens = frame
                    .payload
                    .get("maxTokens")
                    .and_then(Value::as_u64)
                    .map(|value| value.clamp(64, 2048))
                    .unwrap_or(1024) as u32;
                let Some(engine) = self.core.engine(key.engine) else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::RemoteError,
                        format!("no engine for {}", key.engine),
                    );
                };
                // The phone names the model the session is on; the route that
                // serves it is the host's. A provider id from an older catalog
                // (or from the session's cached row) would otherwise answer
                // NO_ADAPTER while another route serves the same model -- the
                // rewrite would fail on a distinction the operator never made.
                let provider = match engine.model_catalog().await {
                    Ok(catalog) => {
                        resolved_provider(&catalog, &provider, &model).unwrap_or(provider)
                    }
                    Err(_) => provider,
                };
                match engine
                    .enhance(&key, &provider, &model, &system, &draft, max_tokens)
                    .await
                {
                    Ok(text) => ServerFrame::ok(id, json!({ "text": text })),
                    Err(error) => ServerFrame::error(
                        Some(id),
                        ErrorCode::from_engine(error.code()),
                        error.to_string(),
                    ),
                }
            }

            // The phone groups its session list by workspace. Membership is the
            // host's, not something the phone can derive: a session started in a
            // bare directory belongs to no workspace, and two spellings of one
            // directory are one workspace only because DSH says so.
            //
            // One engine's list, not three: this is the answer that was merged
            // for every phone, so a phone that had picked DSH was shown Claude's
            // and Codex's folders as empty headings under its own workspaces —
            // "手机上有许多不属于 dsh 的工作区". The scope is the same one
            // `session.list` uses, so the two halves of one screen cannot
            // disagree about which agent is being looked at.
            "workspace.list" => {
                let effective_scope = match self.bootstrap_scope(scope, frame) {
                    Ok(scope) => scope,
                    Err(message) => {
                        return ServerFrame::error(Some(id), ErrorCode::MalformedFrame, message)
                    }
                };
                let mut items = Vec::new();
                let mut complete = true;
                for engine_id in Self::visible_engines(effective_scope) {
                    let Some(engine) = self.core.engine(engine_id) else {
                        continue;
                    };
                    match engine.workspaces().await {
                        Ok(spaces) => {
                            for (index, space) in spaces.into_iter().enumerate() {
                                items.push(workspace_row(engine_id, index, space));
                            }
                        }
                        // An engine that cannot answer is not an engine with no
                        // workspaces; the phone keeps what it had. But an engine
                        // with no workspace concept at all (Claude, Codex) is
                        // not a failure to read the list either.
                        Err(error) if error.code() != "UNSUPPORTED" => complete = false,
                        Err(_) => {}
                    }
                }
                if Self::peer_key(device).is_some() {
                    let prefs = self.core.remote_prefs();
                    if !prefs.allow_all_workspaces {
                        let allowed = prefs.workspaces;
                        items.retain(|row| {
                            row.get("path").and_then(Value::as_str).is_some_and(|path| {
                                allowed.iter().any(|candidate| {
                                    candidate.trim_end_matches('/') == path.trim_end_matches('/')
                                })
                            })
                        });
                    }
                    // A peer must not learn which sessions its operator has in
                    // these folders; it only needs the paths it may use.
                    for row in &mut items {
                        if let Some(object) = row.as_object_mut() {
                            object.remove("sessionIds");
                        }
                    }
                }
                ServerFrame::ok(id, json!({ "items": items, "complete": complete }))
            }

            // What the model picker draws. The phone's catalog is per host, and
            // an unscoped connection on a host that fronts three engines gets
            // the merged list; the default route comes from the first engine
            // that names one.
            "model.catalog" => {
                let effective_scope = match self.bootstrap_scope(scope, frame) {
                    Ok(scope) => scope,
                    Err(message) => {
                        return ServerFrame::error(Some(id), ErrorCode::MalformedFrame, message)
                    }
                };
                let mut catalog = agi_protocol::catalog::ModelCatalog::default();
                // An engine with no catalog concept is not a failure; one that
                // broke is. An empty answer would be cached by the app until the
                // next connection, while an error is retried when the picker
                // opens.
                let mut broken = false;
                for engine_id in Self::visible_engines(effective_scope) {
                    let Some(engine) = self.core.engine(engine_id) else {
                        continue;
                    };
                    match engine.model_catalog().await {
                        Ok(next) => {
                            if catalog.default.is_none() {
                                catalog.default = next.default;
                            }
                            catalog.providers.extend(next.providers);
                            catalog.failures.extend(next.failures);
                        }
                        // An engine with no catalog concept is not a failure to
                        // report; one that broke is worth a line.
                        Err(error) if error.code() != "UNSUPPORTED" => {
                            broken = true;
                            tracing::warn!(
                                "mizar: model.catalog from {} failed — {error}",
                                engine_id.as_str()
                            );
                        }
                        Err(_) => {}
                    }
                }
                if broken && catalog.providers.is_empty() && catalog.default.is_none() {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::RemoteError,
                        "no engine could list its models",
                    );
                }
                ServerFrame::ok(id, serde_json::to_value(catalog).unwrap_or(Value::Null))
            }

            // What the phone's command palette lists, as a delta. Two rules
            // matter here:
            //
            // - the engine set is the same one `host.info` reports and the same
            //   one this connection is allowed to see, so a phone that chose
            //   DSH never learns what the other two agents have installed;
            // - a scan that could not finish is an answer, not an error: the
            //   phone keeps its cache and retries, and an error frame would
            //   cost it the palette entirely.
            "skill.catalog" => {
                let request: agi_protocol::skills::SkillCatalogRequest =
                    serde_json::from_value(frame.payload.clone()).unwrap_or_default();
                let mut roots = Vec::new();
                for engine_id in Self::visible_engines(scope) {
                    if self.core.engine(engine_id).is_none() {
                        continue;
                    }
                    roots.push((engine_id, skill_home(engine_id)));
                }
                let answer = crate::skills::catalog(&roots, &request);
                ServerFrame::ok(id, serde_json::to_value(answer).unwrap_or(Value::Null))
            }

            // What the operator's account is worth. The phone sends the client
            // metadata the provider wants and decodes one of four statuses; the
            // credential itself never crosses this wire, in either direction.
            "account.balance" => {
                let client = frame.payload.get("client");
                let version = client
                    .and_then(|entry| entry.get("version"))
                    .and_then(Value::as_str);
                let locale = client
                    .and_then(|entry| entry.get("locale"))
                    .and_then(Value::as_str);
                let offset = client
                    .and_then(|entry| entry.get("timezoneOffsetSeconds"))
                    .and_then(Value::as_i64);
                match (version, locale, offset) {
                    (Some(version), Some(locale), Some(offset))
                        if version.len() <= 100
                            && locale.len() <= 100
                            && offset.unsigned_abs() <= 86_400 => {}
                    _ => {
                        return ServerFrame::error(
                            Some(id),
                            ErrorCode::MalformedFrame,
                            "account.balance: invalid client metadata",
                        );
                    }
                }

                let Some(engine) = self.core.engine(EngineId::Dsh) else {
                    return ServerFrame::ok(id, json!({ "status": "unsupported" }));
                };
                match engine.balance().await {
                    Ok(Balance::Ready {
                        wallets,
                        bonus,
                        top_up_url,
                    }) => {
                        // Only the official provider's own page is offered: a
                        // configurable platform is not necessarily that platform.
                        if top_up_url.as_deref() != Some(OFFICIAL_TOP_UP) {
                            return ServerFrame::ok(id, json!({ "status": "unsupported" }));
                        }
                        let (Some(paid), Some(bonus)) =
                            (wallet_rows(&wallets, true), wallet_rows(&bonus, false))
                        else {
                            return ServerFrame::ok(id, json!({ "status": "unavailable" }));
                        };
                        ServerFrame::ok(
                            id,
                            json!({
                                "status": "ready",
                                "wallets": paid,
                                "bonusWallets": bonus,
                                "topUpURL": OFFICIAL_TOP_UP,
                            }),
                        )
                    }
                    Ok(Balance::SignedOut) => {
                        ServerFrame::ok(id, json!({ "status": "signed-out" }))
                    }
                    Ok(Balance::Unavailable) => {
                        ServerFrame::ok(id, json!({ "status": "unavailable" }))
                    }
                    // No provider at all is a capability answer; a provider that
                    // failed to answer is a transient one, and the app keeps
                    // "unsupported" for the life of a connection.
                    Ok(Balance::Unsupported) => {
                        ServerFrame::ok(id, json!({ "status": "unsupported" }))
                    }
                    Err(error) => {
                        tracing::warn!("mizar: account.balance failed — {error}");
                        ServerFrame::ok(id, json!({ "status": "unavailable" }))
                    }
                }
            }

            // What the permission picker draws. Presets are an engine's own, and
            // the switch goes to the session's engine, so the first engine that
            // answers wins rather than merging two vocabularies.
            "permissions.catalog" => {
                let effective_scope = match self.bootstrap_scope(scope, frame) {
                    Ok(scope) => scope,
                    Err(message) => {
                        return ServerFrame::error(Some(id), ErrorCode::MalformedFrame, message)
                    }
                };
                for engine_id in Self::visible_engines(effective_scope) {
                    let Some(engine) = self.core.engine(engine_id) else {
                        continue;
                    };
                    if let Ok(catalog) = engine.permission_catalog().await {
                        return ServerFrame::ok(
                            id,
                            serde_json::to_value(catalog).unwrap_or(Value::Null),
                        );
                    }
                }
                ServerFrame::error(
                    Some(id),
                    ErrorCode::RemoteError,
                    "no engine could list its permission presets",
                )
            }

            // Query one durable operation in the authenticated connection's
            // exact account/device/engine/session scope. A miss is unknown, not
            // "never received"; cross-scope ids deliberately look the same as a
            // miss so a phone cannot probe another account's work.
            "session.operation.status" => {
                let operation_id = match frame.payload.get("operationId") {
                    Some(Value::String(operation_id)) => operation_id.clone(),
                    _ => {
                        return ServerFrame::error(
                            Some(id),
                            ErrorCode::MalformedFrame,
                            "session.operation.status needs operationId",
                        )
                    }
                };
                let requested_scope = match self.operation_engine_scope(scope, frame) {
                    Ok(scope) => scope,
                    Err(message) => {
                        return ServerFrame::error(Some(id), ErrorCode::MalformedFrame, message)
                    }
                };
                let session = match frame.payload.get("sessionId") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(text)) => match text.parse::<SessionKey>() {
                        Ok(key)
                            if Self::in_scope(scope, &key)
                                && requested_scope.is_none_or(|engine| engine == key.engine)
                                && self.peer_owns(device, &key)
                                && self
                                    .core
                                    .snapshot()
                                    .sessions
                                    .iter()
                                    .any(|session| session.key == key) =>
                        {
                            Some(key)
                        }
                        _ => {
                            return ServerFrame::ok(
                                id,
                                json!({ "operationId": operation_id, "status": "unknown" }),
                            )
                        }
                    },
                    Some(_) => {
                        return ServerFrame::error(
                            Some(id),
                            ErrorCode::MalformedFrame,
                            "session.operation.status sessionId must be a string",
                        )
                    }
                };
                let scope_for_operation = session
                    .as_ref()
                    .map(|session| session.engine)
                    .or(requested_scope);
                let operation_scope =
                    match self.operation_scope(device, scope_for_operation, session.as_ref()) {
                        Ok(scope) => scope,
                        Err(()) => {
                            return ServerFrame::error(
                                Some(id),
                                ErrorCode::MalformedFrame,
                                "session.operation.status needs an exact engine or visible session",
                            )
                        }
                    };
                match self
                    .operations
                    .status(&operation_scope, &operation_id)
                    .await
                {
                    Ok(Some(record)) if record.kind == OperationKind::QueueDispatch => {
                        let session = record
                            .scope
                            .session
                            .as_deref()
                            .and_then(|session| session.parse::<SessionKey>().ok());
                        let Some(session_key) = session else {
                            return ServerFrame::error(
                                Some(id),
                                ErrorCode::RemoteError,
                                "the queue operation has no valid session scope",
                            );
                        };
                        let Some(engine) = self.core.engine(session_key.engine) else {
                            return ServerFrame::error(
                                Some(id),
                                ErrorCode::RemoteError,
                                "the queue operation's engine is unavailable",
                            );
                        };
                        match observe_prompt(engine.as_ref(), &session_key, &operation_id).await {
                            Ok(DurablePromptObservation::Journal(receipt)) => {
                                match self
                                    .operations
                                    .record_turn_receipt(&operation_scope, &operation_id, receipt)
                                    .await
                                {
                                    Ok(record) => {
                                        ServerFrame::ok(id, operation_status_view(&record))
                                    }
                                    Err(error) => Self::operation_error(id, error),
                                }
                            }
                            Ok(DurablePromptObservation::Engine(receipt)) => {
                                match self
                                    .operations
                                    .record_engine_turn_receipt(
                                        &operation_scope,
                                        &operation_id,
                                        receipt,
                                    )
                                    .await
                                {
                                    Ok(record) => {
                                        ServerFrame::ok(id, operation_status_view(&record))
                                    }
                                    Err(error) => Self::operation_error(id, error),
                                }
                            }
                            Ok(DurablePromptObservation::Unknown) => {
                                let mut view = operation_status_view(&record);
                                view["requestId"] = json!(operation_id);
                                ServerFrame::ok(id, view)
                            }
                            Err(error) => ServerFrame::error(
                                Some(id),
                                ErrorCode::from_engine(error.code()),
                                error.to_string(),
                            ),
                        }
                    }
                    Ok(Some(record)) => ServerFrame::ok(id, operation_status_view(&record)),
                    Ok(None) => ServerFrame::ok(
                        id,
                        json!({ "operationId": operation_id, "status": "unknown" }),
                    ),
                    Err(error) => Self::operation_error(id, error),
                }
            }

            // Start a session. Without an operation id this keeps the legacy
            // first-engine-wins behaviour. A durable operation requires one
            // authenticated engine scope so its id can never drift to another
            // account, device, server, or agent.
            "session.create" => {
                let cwd = match frame.payload.get("cwd") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(cwd)) => Some(cwd.as_str()),
                    Some(_) => {
                        return ServerFrame::error(
                            Some(id),
                            ErrorCode::MalformedFrame,
                            "session.create cwd must be a string",
                        )
                    }
                };
                let peer = Self::peer_key(device).is_some();
                if peer && !cwd.is_some_and(|path| self.core.remote_workspace_allowed(path)) {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::WorkspaceNotAllowed,
                        "a peer may only start work in the operator's remote workspaces",
                    );
                }

                let planned_session_id = match frame.payload.get("sessionId") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(session_id)) => {
                        if let Err(message) = validate_planned_session_id(session_id) {
                            return ServerFrame::error(
                                Some(id),
                                ErrorCode::MalformedFrame,
                                message,
                            );
                        }
                        Some(session_id.clone())
                    }
                    Some(_) => {
                        return ServerFrame::error(
                            Some(id),
                            ErrorCode::MalformedFrame,
                            "session.create sessionId must be a string",
                        )
                    }
                };

                let operation_id = match frame.payload.get("operationId") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(operation_id)) => Some(operation_id.clone()),
                    Some(_) => {
                        return ServerFrame::error(
                            Some(id),
                            ErrorCode::MalformedFrame,
                            "session.create operationId must be a string",
                        )
                    }
                };

                if operation_id.is_none() && planned_session_id.is_some() {
                    // A planned identity is only meaningful beside the durable
                    // operation that owns it: without a ledger key the next
                    // retry has nothing to replay and would ask the engine to
                    // create a second session under the same name.
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::MalformedFrame,
                        "session.create sessionId requires an operationId",
                    );
                }

                let provenance = match frame.payload.get("provenance") {
                    None | Some(Value::Null) => None,
                    Some(value) => {
                        match serde_json::from_value::<agi_protocol::DelegationProvenance>(
                            value.clone(),
                        ) {
                            Ok(provenance) => Some(provenance),
                            Err(_) => {
                                return ServerFrame::error(
                                    Some(id),
                                    ErrorCode::MalformedFrame,
                                    "session.create provenance is not a delegation provenance",
                                )
                            }
                        }
                    }
                };

                if let Some(operation_id) = operation_id {
                    let requested_scope = match self.operation_engine_scope(scope, frame) {
                        Ok(scope) => scope,
                        Err(message) => {
                            return ServerFrame::error(Some(id), ErrorCode::MalformedFrame, message)
                        }
                    };
                    let operation_scope = match self.operation_scope(device, requested_scope, None)
                    {
                        Ok(scope) => scope,
                        Err(()) => {
                            return ServerFrame::error(
                                Some(id),
                                ErrorCode::MalformedFrame,
                                "session.create operationId needs an exact engine scope",
                            )
                        }
                    };
                    // The planned identity is part of the request's meaning:
                    // the same operation must never replay under a different
                    // caller-owned session, and an absent field keeps the
                    // exact fingerprint older ledgers already hold.
                    let mut canonical = json!({
                        "kind": "session.create",
                        "cwd": cwd,
                    });
                    if let Some(session_id) = planned_session_id.as_deref() {
                        canonical["sessionId"] = json!(session_id);
                    }
                    let fingerprint = request_fingerprint(
                        &serde_json::to_vec(&canonical).expect("the create fingerprint is JSON"),
                    );
                    let begun = match self
                        .operations
                        .begin_create(operation_scope.clone(), operation_id.clone(), fingerprint)
                        .await
                    {
                        Ok(begun) => begun,
                        Err(error) => return Self::operation_error(id, error),
                    };

                    match begun.record.status {
                        OperationStatus::Completed => {
                            let Some(result_id) = begun.record.result_id else {
                                return ServerFrame::error(
                                    Some(id),
                                    ErrorCode::RemoteError,
                                    "the completed session operation has no session id",
                                );
                            };
                            let Ok(key) = result_id.parse::<SessionKey>() else {
                                return ServerFrame::error(
                                    Some(id),
                                    ErrorCode::RemoteError,
                                    "the completed session operation has an invalid session id",
                                );
                            };
                            self.remember_created(device, &key, provenance.as_ref());
                            return ServerFrame::ok(
                                id,
                                json!({
                                    "sessionId": key.to_string(),
                                    "operationId": operation_id,
                                    "status": "completed",
                                }),
                            );
                        }
                        OperationStatus::Failed => {
                            let failure_code = begun
                                .record
                                .failure_code
                                .as_deref()
                                .unwrap_or("REMOTE_ERROR");
                            return ServerFrame::error(
                                Some(id),
                                ErrorCode::from_engine(failure_code),
                                format!("session.create previously failed: {failure_code}"),
                            );
                        }
                        OperationStatus::Running
                        | OperationStatus::Enqueued
                        | OperationStatus::Reserved
                        | OperationStatus::Accepted
                            if !begun.execute =>
                        {
                            return ServerFrame::ok(
                                id,
                                json!({
                                    "accepted": true,
                                    "operationId": operation_id,
                                    "status": "running",
                                }),
                            );
                        }
                        OperationStatus::Running => {}
                        OperationStatus::Enqueued
                        | OperationStatus::Reserved
                        | OperationStatus::Accepted => {
                            return ServerFrame::error(
                                Some(id),
                                ErrorCode::RemoteError,
                                "the session operation could not advance safely",
                            )
                        }
                    }

                    let engine_id = EngineId::parse(&operation_scope.engine).ok_or_else(|| {
                        ServerFrame::error(
                            Some(id.clone()),
                            ErrorCode::RemoteError,
                            "the session operation has an invalid engine",
                        )
                    });
                    let engine_id = match engine_id {
                        Ok(engine_id) => engine_id,
                        Err(error) => return error,
                    };
                    let Some(engine) = self.core.engine(engine_id) else {
                        return ServerFrame::error(
                            Some(id),
                            ErrorCode::RemoteError,
                            "the session operation's engine is unavailable",
                        );
                    };
                    let created = match planned_session_id.as_deref() {
                        Some(planned) => match engine.create_with_session_id(cwd, planned).await {
                            Ok(key) => {
                                // The adapter owns this contract, but the ledger
                                // must never record a completed operation whose
                                // identity is not the one the caller planned.
                                if key.engine != engine_id || key.id != planned {
                                    let message = format!(
                                        "the engine created {key} instead of the planned {engine_id}:{planned}"
                                    );
                                    if let Err(ledger_error) = self
                                        .operations
                                        .fail(
                                            &operation_scope,
                                            &operation_id,
                                            "SESSION_IDENTITY_MISMATCH",
                                        )
                                        .await
                                    {
                                        return Self::operation_error(id, ledger_error);
                                    }
                                    return ServerFrame::error(
                                        Some(id),
                                        ErrorCode::RemoteError,
                                        message,
                                    );
                                }
                                Ok(key)
                            }
                            Err(error) => Err(error),
                        },
                        None => engine.create(cwd).await,
                    };
                    return match created {
                        Ok(key) => {
                            let result_id = key.to_string();
                            if let Err(error) = self
                                .operations
                                .complete(&operation_scope, &operation_id, result_id.clone())
                                .await
                            {
                                return Self::operation_error(id, error);
                            }
                            self.remember_created(device, &key, provenance.as_ref());
                            ServerFrame::ok(
                                id,
                                json!({
                                    "sessionId": result_id,
                                    "operationId": operation_id,
                                    "status": "completed",
                                }),
                            )
                        }
                        Err(error) => {
                            if let Err(ledger_error) = self
                                .operations
                                .fail(&operation_scope, &operation_id, error.code())
                                .await
                            {
                                return Self::operation_error(id, ledger_error);
                            }
                            ServerFrame::error(
                                Some(id),
                                ErrorCode::from_engine(error.code()),
                                error.to_string(),
                            )
                        }
                    };
                }

                let mut last: Option<ServerFrame> = None;
                for engine_id in Self::visible_engines(scope) {
                    let Some(engine) = self.core.engine(engine_id) else {
                        continue;
                    };
                    match engine.create(cwd).await {
                        Ok(key) => {
                            self.remember_created(device, &key, provenance.as_ref());
                            return ServerFrame::ok(id, json!({ "sessionId": key.to_string() }));
                        }
                        Err(error) => {
                            last = Some(ServerFrame::error(
                                Some(id.clone()),
                                ErrorCode::from_engine(error.code()),
                                error.to_string(),
                            ))
                        }
                    }
                }
                last.unwrap_or_else(|| {
                    ServerFrame::error(
                        Some(id),
                        ErrorCode::RemoteError,
                        "no engine can start a session",
                    )
                })
            }

            "session.archive" => {
                let Some(key) = self.scoped_session_of(device, scope, frame) else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::MalformedFrame,
                        "session.archive needs a sessionId",
                    );
                };
                let Some(engine) = self.core.engine(key.engine) else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::RemoteError,
                        format!("no engine for {}", key.engine),
                    );
                };
                let stop = frame
                    .payload
                    .get("stopActivity")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                match engine.archive(&key, stop).await {
                    Ok(()) => ServerFrame::ok(id, json!({ "archived": true })),
                    Err(error) => ServerFrame::error(
                        Some(id),
                        ErrorCode::from_engine(error.code()),
                        error.to_string(),
                    ),
                }
            }

            // The running turn's one-line process rows. The phone polls this a
            // couple of times a second while a turn runs, and clears the feed
            // when the host says no turn is running.
            // What the phone's home page charts: the last weeks of work, one
            // row per day that had any. The kernel already folds the engines
            // together (a date two agents worked on is one row), so this is a
            // pass-through rather than a second accumulation.
            "usage.overview" => {
                let effective_scope = match self.bootstrap_scope(scope, frame) {
                    Ok(scope) => scope,
                    Err(message) => {
                        return ServerFrame::error(Some(id), ErrorCode::MalformedFrame, message)
                    }
                };
                if let Some(engine_id) = effective_scope {
                    let Some(engine) = self.core.engine(engine_id) else {
                        return ServerFrame::error(
                            Some(id),
                            ErrorCode::RemoteError,
                            "the requested engine is unavailable",
                        );
                    };
                    let days = match engine.usage_history().await {
                        Ok(days) => days,
                        Err(error) => {
                            return ServerFrame::error(
                                Some(id),
                                ErrorCode::from_engine(error.code()),
                                error.to_string(),
                            )
                        }
                    };
                    let sessions = self
                        .core
                        .snapshot()
                        .sessions
                        .into_iter()
                        .filter(|session| {
                            session.key.engine == engine_id && session.parent.is_none()
                        })
                        .count() as u64;
                    let overview = agi_protocol::api::UsageOverview { sessions, days };
                    return ServerFrame::ok(
                        id,
                        serde_json::to_value(overview).unwrap_or(Value::Null),
                    );
                }
                let response = self
                    .core
                    .dispatch(agi_protocol::api::Command::UsageOverview)
                    .await;
                match (response.ok, response.value, response.error) {
                    (true, Some(value), _) => ServerFrame::ok(id, value),
                    (_, _, Some(error)) => ServerFrame::error(
                        Some(id),
                        ErrorCode::from_engine(&error.code),
                        error.message,
                    ),
                    _ => ServerFrame::error(
                        Some(id),
                        ErrorCode::RemoteError,
                        "usage.overview answered nothing",
                    ),
                }
            }
            "session.activity" => {
                let Some(key) = self.scoped_session_of(device, scope, frame) else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::MalformedFrame,
                        "session.activity needs a sessionId",
                    );
                };
                let Some(engine) = self.core.engine(key.engine) else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::RemoteError,
                        format!("no engine for {}", key.engine),
                    );
                };
                let limit = frame
                    .payload
                    .get("maxEntries")
                    .and_then(Value::as_u64)
                    .map(|value| value.clamp(1, 400) as usize)
                    .unwrap_or(120);
                let running = self
                    .core
                    .snapshot()
                    .sessions
                    .iter()
                    .find(|session| session.key == key)
                    .map(|session| session.running)
                    .unwrap_or(false);
                match engine.activity(&key, limit).await {
                    Ok(entries) => {
                        // Only the turn that is running: the feed is "what now",
                        // and a finished turn's rows were cleared the moment it
                        // ended.
                        let turn = if running {
                            entries.last().and_then(|entry| entry.turn)
                        } else {
                            None
                        };
                        let visible: Vec<_> = match turn {
                            Some(turn) => entries
                                .iter()
                                .filter(|entry| entry.turn == Some(turn))
                                .collect(),
                            None => Vec::new(),
                        };
                        let rows: Vec<Value> = visible
                            .iter()
                            .map(|entry| {
                                json!({
                                    "id": entry.id,
                                    "seq": entry.seq,
                                    "at": entry.at,
                                    "kind": entry.kind,
                                    "title": entry.title,
                                    "text": entry.text,
                                })
                            })
                            .collect();
                        ServerFrame::ok(
                            id,
                            json!({
                                "sessionId": key.to_string(),
                                "asOfSeq": Value::Null,
                                "turn": turn,
                                "entries": rows,
                                "hasMore": visible.len() >= limit,
                                "oldestSeq": visible.first().map(|entry| entry.seq),
                            }),
                        )
                    }
                    Err(error) => ServerFrame::error(
                        Some(id),
                        ErrorCode::from_engine(error.code()),
                        error.to_string(),
                    ),
                }
            }

            // The phone's preview page: what a path is, then the bytes a slice
            // at a time. The fence lives in the engine, shared by all three
            // adapters, and the code it refuses with is passed through so the
            // app can tell "not yours" from "not there".
            "file.stat" => {
                let Some(key) = self.scoped_session_of(device, scope, frame) else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::MalformedFrame,
                        "file.stat needs a sessionId",
                    );
                };
                let Some(path) = frame.payload.get("path").and_then(Value::as_str) else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::MalformedFrame,
                        "file.stat needs a path",
                    );
                };
                let Some(engine) = self.core.engine(key.engine) else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::RemoteError,
                        format!("no engine for {}", key.engine),
                    );
                };
                match engine.file_stat(&key, path).await {
                    Ok(stat) => ServerFrame::ok(
                        id,
                        json!({
                            "path": stat.path,
                            "name": stat.name,
                            "byteSize": stat.byte_size,
                            "modifiedAt": stat.modified_at,
                            "mediaType": stat.media_type,
                            "previewable": stat.previewable,
                        }),
                    ),
                    Err(error) => ServerFrame::error(
                        Some(id),
                        ErrorCode::from_engine(error.code()),
                        error.to_string(),
                    ),
                }
            }

            "file.read" => {
                let Some(key) = self.scoped_session_of(device, scope, frame) else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::MalformedFrame,
                        "file.read needs a sessionId",
                    );
                };
                let Some(path) = frame.payload.get("path").and_then(Value::as_str) else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::MalformedFrame,
                        "file.read needs a path",
                    );
                };
                let offset = match frame.payload.get("offset") {
                    None | Some(Value::Null) => 0,
                    Some(value) => match value.as_u64() {
                        Some(offset) => offset,
                        None => {
                            return ServerFrame::error(
                                Some(id),
                                ErrorCode::MalformedFrame,
                                "file.read: offset must be a non-negative integer",
                            );
                        }
                    },
                };
                let length = frame
                    .payload
                    .get("length")
                    .and_then(Value::as_u64)
                    .unwrap_or(MAX_SLICE_BYTES)
                    .clamp(1, MAX_SLICE_BYTES);
                let Some(engine) = self.core.engine(key.engine) else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::RemoteError,
                        format!("no engine for {}", key.engine),
                    );
                };
                match engine.file_slice(&key, path, offset, length).await {
                    Ok(slice) => ServerFrame::ok(
                        id,
                        json!({
                            "offset": slice.offset,
                            "length": slice.length,
                            "byteSize": slice.byte_size,
                            "data": crate::relay::base64(&slice.data),
                            "eof": slice.eof,
                        }),
                    ),
                    Err(error) => ServerFrame::error(
                        Some(id),
                        ErrorCode::from_engine(error.code()),
                        error.to_string(),
                    ),
                }
            }

            // Branch a conversation at one completed turn boundary. The phone
            // only offers boundaries it read from the transcript; the host still
            // refuses anything that is not a turn end.
            "session.fork" => {
                let Some(key) = self.scoped_session_of(device, scope, frame) else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::MalformedFrame,
                        "session.fork needs a sessionId",
                    );
                };
                let Some(at) = frame.payload.get("atSeq").and_then(Value::as_i64) else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::MalformedFrame,
                        "session.fork needs an atSeq",
                    );
                };
                let Some(engine) = self.core.engine(key.engine) else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::RemoteError,
                        format!("no engine for {}", key.engine),
                    );
                };
                match engine.fork(&key, at).await {
                    Ok(forked) => ServerFrame::ok(id, json!({ "sessionId": forked.to_string() })),
                    Err(error) => ServerFrame::error(
                        Some(id),
                        ErrorCode::from_engine(error.code()),
                        error.to_string(),
                    ),
                }
            }

            // Move the tunnel between the two public relays. The phone asks
            // because its account's tier decides which relay it belongs on.
            "relay.set" => {
                let Some(url) = frame.payload.get("url").and_then(Value::as_str) else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::MalformedFrame,
                        "relay.set needs a url",
                    );
                };
                match self.switch_relay(url) {
                    Ok(facts) => {
                        // Everybody else on this host is told where it went, so
                        // a phone redials instead of finding out on next failure.
                        let _ = self.notices.send(facts.clone());
                        ServerFrame::ok(id, facts)
                    }
                    Err(message) => {
                        ServerFrame::error(Some(id), ErrorCode::MalformedFrame, message)
                    }
                }
            }

            // Attachments arrive in four calls: where to put them, the bytes a
            // chunk at a time, a record a prompt can name, or a clean abort.
            "upload.begin" => {
                let Some(session) = frame
                    .payload
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::MalformedFrame,
                        "upload.begin needs a sessionId",
                    );
                };
                let Some(kind) = frame
                    .payload
                    .get("kind")
                    .and_then(Value::as_str)
                    .and_then(AttachmentKind::parse)
                else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::MalformedFrame,
                        "upload.begin needs a kind of image or file",
                    );
                };
                let Some(name) = frame.payload.get("name").and_then(Value::as_str) else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::MalformedFrame,
                        "upload.begin needs a name",
                    );
                };
                let Some(byte_size) = frame.payload.get("byteSize").and_then(Value::as_u64) else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::MalformedFrame,
                        "upload.begin needs a byteSize",
                    );
                };
                let media_type = frame
                    .payload
                    .get("mediaType")
                    .and_then(Value::as_str)
                    .unwrap_or("application/octet-stream");
                match self.uploads.begin(
                    &device.id,
                    crate::uploads::BeginRequest {
                        session,
                        kind,
                        name: name.to_string(),
                        media_type: media_type.to_string(),
                        byte_size,
                    },
                ) {
                    Ok(begin) => ServerFrame::ok(
                        id,
                        json!({ "uploadId": begin.upload_id, "chunkBytes": begin.chunk_bytes }),
                    ),
                    Err(error) => upload_error(Some(id), error),
                }
            }

            "upload.chunk" => {
                let Some(upload_id) = frame.payload.get("uploadId").and_then(Value::as_str) else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::MalformedFrame,
                        "upload.chunk needs an uploadId",
                    );
                };
                let Some(index) = frame.payload.get("index").and_then(Value::as_u64) else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::MalformedFrame,
                        "upload.chunk needs an index",
                    );
                };
                let Some(data) = frame.payload.get("data").and_then(Value::as_str) else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::MalformedFrame,
                        "upload.chunk needs data",
                    );
                };
                let Some(bytes) = crate::relay::unbase64(data) else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::MalformedFrame,
                        "upload.chunk: data is not base64",
                    );
                };
                match self.uploads.chunk(&device.id, upload_id, index, &bytes) {
                    Ok(received) => ServerFrame::ok(id, json!({ "received": received })),
                    Err(error) => upload_error(Some(id), error),
                }
            }

            "upload.finish" => {
                let Some(upload_id) = frame.payload.get("uploadId").and_then(Value::as_str) else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::MalformedFrame,
                        "upload.finish needs an uploadId",
                    );
                };
                match self.uploads.finish(&device.id, upload_id) {
                    Ok(record) => {
                        ServerFrame::ok(id, serde_json::to_value(record).unwrap_or(Value::Null))
                    }
                    Err(error) => upload_error(Some(id), error),
                }
            }

            "upload.abort" => {
                let Some(upload_id) = frame.payload.get("uploadId").and_then(Value::as_str) else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::MalformedFrame,
                        "upload.abort needs an uploadId",
                    );
                };
                // Saying "aborted" for an id that was never ours is how a client
                // comes to believe it cleaned something up.
                if self.uploads.abort(&device.id, upload_id) {
                    ServerFrame::ok(id, json!({ "aborted": true }))
                } else {
                    ServerFrame::error(
                        Some(id),
                        ErrorCode::UploadUnknown,
                        "upload.abort: no such upload",
                    )
                }
            }

            // The limits, for a client that would rather ask than assume.
            "upload.capabilities" => ServerFrame::ok(
                id,
                json!({
                    "chunkBytes": crate::uploads::CHUNK_BYTES,
                    "imageBytes": crate::uploads::IMAGE_BYTES,
                    "fileBytes": crate::uploads::FILE_BYTES,
                    "promptBytes": crate::uploads::PROMPT_BYTES,
                    "attachments": crate::uploads::PROMPT_ATTACHMENTS,
                    "images": crate::uploads::PROMPT_ATTACHMENTS,
                    "expiresSeconds": crate::uploads::UPLOAD_TTL_MS / 1000,
                    "imageMediaTypes": crate::uploads::IMAGE_MEDIA_TYPES,
                    "sha256": false,
                }),
            ),

            "session.prompt" => {
                let Some(key) = self.scoped_session_of(device, scope, frame) else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::MalformedFrame,
                        "session.prompt needs a sessionId",
                    );
                };
                let text = frame
                    .payload
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let attachment_ids: Vec<String> = frame
                    .payload
                    .get("attachmentIds")
                    .and_then(Value::as_array)
                    .map(|rows| {
                        rows.iter()
                            .filter_map(|row| row.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
                if text.trim().is_empty() && attachment_ids.is_empty() {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::MalformedFrame,
                        "session.prompt needs text or an attachment",
                    );
                }
                let Some(engine) = self.core.engine(key.engine) else {
                    return ServerFrame::error(Some(id), ErrorCode::RemoteError, "no such engine");
                };
                let _guard = self.sessions.lock_session(&key).await;
                // Resolved before the engine sees them: ownership, session and
                // expiry are checked here, and the record is spent by this call.
                let attachments = if attachment_ids.is_empty() {
                    Vec::new()
                } else {
                    match self.uploads.resolve_for_prompt(
                        &device.id,
                        &key.to_string(),
                        &attachment_ids,
                    ) {
                        Ok(attachments) => attachments,
                        Err(error) => return upload_error(Some(id), error),
                    }
                };
                if !attachments.is_empty() && !engine.supports_attachments() {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::AttachmentUnsupported,
                        "this engine cannot carry an attachment",
                    );
                }
                let request_id = frame
                    .payload
                    .get("requestId")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
                match engine.prompt_with(&key, text, &attachments).await {
                    Ok(()) => {
                        // Only now is the attachment spent: a refusal above leaves
                        // it in place for the retry the client is allowed to make.
                        if !attachment_ids.is_empty() {
                            self.uploads
                                .consume(&device.id, &key.to_string(), &attachment_ids);
                        }
                        ServerFrame::ok(id, json!({ "accepted": true, "requestId": request_id }))
                    }
                    Err(error) => ServerFrame::error(
                        Some(id),
                        ErrorCode::from_engine(error.code()),
                        error.to_string(),
                    ),
                }
            }

            "session.queue.dispatch" => {
                let Some(key) = self.scoped_session_of(device, scope, frame) else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::MalformedFrame,
                        "session.queue.dispatch needs a sessionId",
                    );
                };
                let Some(operation_id) = frame
                    .payload
                    .get("operationId")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::MalformedFrame,
                        "session.queue.dispatch needs operationId",
                    );
                };
                let Some(expected_revision) = frame
                    .payload
                    .get("expectedRevision")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::MalformedFrame,
                        "session.queue.dispatch needs expectedRevision as a string",
                    );
                };
                let Some(configuration) =
                    frame
                        .payload
                        .get("configuration")
                        .cloned()
                        .and_then(|value| {
                            serde_json::from_value::<SessionSettingsConfiguration>(value).ok()
                        })
                else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::MalformedFrame,
                        "session.queue.dispatch needs frozen configuration",
                    );
                };
                let text = frame
                    .payload
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let attachment_ids: Vec<String> = frame
                    .payload
                    .get("attachmentIds")
                    .and_then(Value::as_array)
                    .map(|rows| {
                        rows.iter()
                            .filter_map(|row| row.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
                if text.trim().is_empty() && attachment_ids.is_empty() {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::MalformedFrame,
                        "session.queue.dispatch needs text or an attachment",
                    );
                }
                let mode = match frame
                    .payload
                    .get("mode")
                    .and_then(Value::as_str)
                    .unwrap_or("queue")
                {
                    "queue" => PromptMode::Queue,
                    "steer" => PromptMode::Steer,
                    _ => {
                        return ServerFrame::error(
                            Some(id),
                            ErrorCode::MalformedFrame,
                            "session.queue.dispatch mode must be queue or steer",
                        )
                    }
                };
                let operation_scope = match self.operation_scope(device, scope, Some(&key)) {
                    Ok(scope) => scope,
                    Err(()) => {
                        return ServerFrame::error(
                            Some(id),
                            ErrorCode::MalformedFrame,
                            "session.queue.dispatch needs an exact session scope",
                        )
                    }
                };
                let fingerprint = request_fingerprint(
                    &serde_json::to_vec(&json!({
                        "kind": "session.queue.dispatch",
                        "expectedRevision": expected_revision,
                        "configuration": configuration,
                        "text": text,
                        "attachmentIds": attachment_ids,
                        "mode": mode.as_str(),
                    }))
                    .expect("the dispatch fingerprint is JSON"),
                );
                let _guard = self.sessions.lock_session(&key).await;
                let existing = match self
                    .operations
                    .status(&operation_scope, &operation_id)
                    .await
                {
                    Ok(existing) => existing,
                    Err(error) => return Self::operation_error(id, error),
                };
                if let Some(record) = existing {
                    if record.kind != OperationKind::QueueDispatch
                        || record.request_fingerprint != fingerprint
                    {
                        return Self::operation_error(id, OperationServiceError::Conflict);
                    }
                    match record.status {
                        OperationStatus::Completed => {
                            return ServerFrame::ok(id, operation_status_view(&record));
                        }
                        OperationStatus::Failed => {
                            return ServerFrame::error(
                                Some(id),
                                ErrorCode::from_engine(
                                    record.failure_code.as_deref().unwrap_or("REMOTE_ERROR"),
                                ),
                                "session.queue.dispatch previously failed",
                            );
                        }
                        OperationStatus::Enqueued | OperationStatus::Running => {
                            let Some(engine) = self.core.engine(key.engine) else {
                                return ServerFrame::error(
                                    Some(id),
                                    ErrorCode::RemoteError,
                                    "no such engine",
                                );
                            };
                            return match observe_prompt(engine.as_ref(), &key, &operation_id).await
                            {
                                Ok(DurablePromptObservation::Journal(receipt)) => {
                                    match self
                                        .operations
                                        .record_turn_receipt(
                                            &operation_scope,
                                            &operation_id,
                                            receipt,
                                        )
                                        .await
                                    {
                                        Ok(record) => {
                                            ServerFrame::ok(id, operation_status_view(&record))
                                        }
                                        Err(error) => Self::operation_error(id, error),
                                    }
                                }
                                Ok(DurablePromptObservation::Engine(receipt)) => {
                                    match self
                                        .operations
                                        .record_engine_turn_receipt(
                                            &operation_scope,
                                            &operation_id,
                                            receipt,
                                        )
                                        .await
                                    {
                                        Ok(record) => {
                                            ServerFrame::ok(id, operation_status_view(&record))
                                        }
                                        Err(error) => Self::operation_error(id, error),
                                    }
                                }
                                Ok(DurablePromptObservation::Unknown) => {
                                    let mut view = operation_status_view(&record);
                                    view["requestId"] = json!(operation_id);
                                    ServerFrame::ok(id, view)
                                }
                                Err(error) => ServerFrame::ok(
                                    id,
                                    json!({
                                        "operationId": operation_id,
                                        "status": "unknown",
                                        "requestId": operation_id,
                                        "observationError": error.code(),
                                    }),
                                ),
                            };
                        }
                        OperationStatus::Reserved => {}
                        OperationStatus::Accepted => {
                            return ServerFrame::ok(
                                id,
                                json!({
                                    "operationId": operation_id,
                                    "requestId": operation_id,
                                    "status": "unknown",
                                }),
                            )
                        }
                    }
                }
                if self.core.engine(key.engine).is_none() {
                    return ServerFrame::error(Some(id), ErrorCode::RemoteError, "no such engine");
                }
                // Only a CLI adapter whose frozen settings boundary answers for
                // this exact session may enter the queue. DSH has no per-turn
                // frozen configuration on `session/prompt`; a Claude Desktop
                // session that is actively running a turn refuses the boundary.
                // In both cases the phone gets a refusal, never the legacy
                // prompt path.
                if key.engine == EngineId::Dsh {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::QueueUnavailable,
                        "this agent has no proven frozen turn configuration boundary",
                    );
                }
                if key.engine == EngineId::Claude {
                    if mode != PromptMode::Queue {
                        return ServerFrame::error(
                            Some(id),
                            ErrorCode::QueueUnavailable,
                            "the Claude CLI frozen boundary supports queue mode only",
                        );
                    }
                    let Some(engine) = self.core.engine(key.engine) else {
                        return ServerFrame::error(
                            Some(id),
                            ErrorCode::RemoteError,
                            "no such engine",
                        );
                    };
                    match engine.read_frozen_settings(&key).await {
                        Ok(_) => {}
                        Err(EngineError::Unsupported { .. }) => {
                            return ServerFrame::error(
                                Some(id),
                                ErrorCode::QueueUnavailable,
                                "this Claude session has no applicable frozen turn contract",
                            )
                        }
                        Err(error) => {
                            return ServerFrame::error(
                                Some(id),
                                ErrorCode::from_engine(error.code()),
                                error.to_string(),
                            )
                        }
                    }
                }
                let begun = match self
                    .operations
                    .begin(
                        operation_scope.clone(),
                        OperationKind::QueueDispatch,
                        operation_id.clone(),
                        fingerprint,
                        0,
                    )
                    .await
                {
                    Ok(begun) => begun,
                    Err(error) => return Self::operation_error(id, error),
                };
                if !begun.execute {
                    return ServerFrame::ok(
                        id,
                        json!({
                            "operationId": operation_id,
                            "requestId": operation_id,
                            "status": "unknown",
                        }),
                    );
                }
                if let Err(error) = self.sessions.wait_until_idle(&self.core, &key).await {
                    let _ = self
                        .operations
                        .fail(
                            &operation_scope,
                            &operation_id,
                            MizarServer::settings_failure_code(error),
                        )
                        .await;
                    return Self::settings_error(id, error);
                }
                let current = match self
                    .sessions
                    .read_settings(&self.core, &key, &operation_scope)
                    .await
                {
                    Ok(settings) => settings,
                    Err(error) => return Self::settings_error(id, error),
                };
                if current.revision != expected_revision || current.configuration != configuration {
                    let _ = self
                        .operations
                        .fail(&operation_scope, &operation_id, "SETTINGS_CONFLICT")
                        .await;
                    return Self::settings_error(id, SettingsError::Conflict);
                }
                let Some(engine) = self.core.engine(key.engine) else {
                    return ServerFrame::error(Some(id), ErrorCode::RemoteError, "no such engine");
                };
                let attachments = if attachment_ids.is_empty() {
                    Vec::new()
                } else {
                    match self.uploads.resolve_for_prompt(
                        &device.id,
                        &key.to_string(),
                        &attachment_ids,
                    ) {
                        Ok(attachments) => attachments,
                        Err(error) => {
                            let _ = self
                                .operations
                                .fail(&operation_scope, &operation_id, "ATTACHMENT_UNAVAILABLE")
                                .await;
                            return upload_error(Some(id), error);
                        }
                    }
                };
                if !attachments.is_empty() && !engine.supports_attachments() {
                    let _ = self
                        .operations
                        .fail(&operation_scope, &operation_id, "ATTACHMENT_UNSUPPORTED")
                        .await;
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::AttachmentUnsupported,
                        "this engine cannot carry an attachment",
                    );
                }
                if matches!(key.engine, EngineId::Codex | EngineId::Claude) {
                    let label = match key.engine {
                        EngineId::Claude => "Claude Code",
                        _ => "Codex",
                    };
                    let code_prefix = match key.engine {
                        EngineId::Claude => "CLAUDE",
                        _ => "CODEX",
                    };
                    let live = match engine.read_frozen_settings(&key).await {
                        Ok(settings) => settings,
                        Err(error) => {
                            if Self::prompt_delivery_is_ambiguous(&error) {
                                return ServerFrame::ok(
                                    id,
                                    json!({
                                        "operationId": operation_id,
                                        "requestId": operation_id,
                                        "status": "unknown",
                                    }),
                                );
                            }
                            if key.engine == EngineId::Claude
                                && matches!(error, EngineError::Unsupported { .. })
                            {
                                let _ = self
                                    .operations
                                    .fail(&operation_scope, &operation_id, "QUEUE_UNAVAILABLE")
                                    .await;
                                return ServerFrame::error(
                                    Some(id),
                                    ErrorCode::QueueUnavailable,
                                    "this Claude session has no applicable frozen turn contract",
                                );
                            }
                            let _ = self
                                .operations
                                .fail(&operation_scope, &operation_id, error.code())
                                .await;
                            return ServerFrame::error(
                                Some(id),
                                ErrorCode::from_engine(error.code()),
                                error.to_string(),
                            );
                        }
                    };
                    let Some(model) = configuration.model.as_ref() else {
                        let _ = self
                            .operations
                            .fail(
                                &operation_scope,
                                &operation_id,
                                &format!("{code_prefix}_FROZEN_MODEL_REQUIRED"),
                            )
                            .await;
                        return ServerFrame::error(
                            Some(id),
                            ErrorCode::MalformedFrame,
                            format!("{label} queueing needs a frozen model"),
                        );
                    };
                    let Some(permission) = configuration.permission_preset.as_deref() else {
                        let _ = self
                            .operations
                            .fail(
                                &operation_scope,
                                &operation_id,
                                &format!("{code_prefix}_FROZEN_PERMISSION_REQUIRED"),
                            )
                            .await;
                        return ServerFrame::error(
                            Some(id),
                            ErrorCode::MalformedFrame,
                            format!("{label} queueing needs a frozen permission profile"),
                        );
                    };
                    if model.provider != live.provider {
                        let _ = self
                            .operations
                            .fail(
                                &operation_scope,
                                &operation_id,
                                &format!("{code_prefix}_FROZEN_PROVIDER_CHANGED"),
                            )
                            .await;
                        return Self::settings_error(id, SettingsError::Conflict);
                    }
                    let frozen = FrozenPromptSettings {
                        provider: live.provider,
                        model: model.model.clone(),
                        reasoning_effort: model.reasoning_effort.clone(),
                        permission: permission.to_string(),
                        approval_policy: live.approval_policy,
                    };
                    return match engine
                        .prompt_with_frozen_settings(
                            &key,
                            text,
                            &attachments,
                            mode,
                            &operation_id,
                            &frozen,
                        )
                        .await
                    {
                        Ok(receipt) => {
                            if !attachment_ids.is_empty() {
                                self.uploads
                                    .consume(&device.id, &key.to_string(), &attachment_ids);
                            }
                            if let Err(error) = self
                                .operations
                                .mark_enqueued(
                                    &operation_scope,
                                    &operation_id,
                                    receipt.request_id.clone(),
                                )
                                .await
                            {
                                return Self::operation_error(id, error);
                            }
                            match self
                                .operations
                                .record_engine_turn_receipt(
                                    &operation_scope,
                                    &operation_id,
                                    receipt,
                                )
                                .await
                            {
                                Ok(record) => ServerFrame::ok(id, operation_status_view(&record)),
                                Err(error) => Self::operation_error(id, error),
                            }
                        }
                        Err(error) if Self::prompt_delivery_is_ambiguous(&error) => {
                            ServerFrame::ok(
                                id,
                                json!({
                                    "operationId": operation_id,
                                    "requestId": operation_id,
                                    "status": "unknown",
                                    "retryable": false,
                                }),
                            )
                        }
                        Err(error) => {
                            let _ = self
                                .operations
                                .fail(&operation_scope, &operation_id, error.code())
                                .await;
                            ServerFrame::error(
                                Some(id),
                                ErrorCode::from_engine(error.code()),
                                error.to_string(),
                            )
                        }
                    };
                }
                match engine
                    .prompt_with_operation_id(&key, text, &attachments, mode, &operation_id)
                    .await
                {
                    Ok(acceptance) => {
                        if !attachment_ids.is_empty() {
                            self.uploads
                                .consume(&device.id, &key.to_string(), &attachment_ids);
                        }
                        if let Err(error) = self
                            .operations
                            .mark_enqueued(
                                &operation_scope,
                                &operation_id,
                                acceptance.request_id.clone(),
                            )
                            .await
                        {
                            return Self::operation_error(id, error);
                        }
                        match observe_prompt(engine.as_ref(), &key, &acceptance.request_id).await {
                            Ok(DurablePromptObservation::Journal(receipt)) => {
                                match self
                                    .operations
                                    .record_turn_receipt(&operation_scope, &operation_id, receipt)
                                    .await
                                {
                                    Ok(record) => {
                                        ServerFrame::ok(id, operation_status_view(&record))
                                    }
                                    Err(error) => Self::operation_error(id, error),
                                }
                            }
                            Ok(DurablePromptObservation::Engine(receipt)) => {
                                match self
                                    .operations
                                    .record_engine_turn_receipt(
                                        &operation_scope,
                                        &operation_id,
                                        receipt,
                                    )
                                    .await
                                {
                                    Ok(record) => {
                                        ServerFrame::ok(id, operation_status_view(&record))
                                    }
                                    Err(error) => Self::operation_error(id, error),
                                }
                            }
                            Ok(DurablePromptObservation::Unknown) => ServerFrame::ok(
                                id,
                                json!({
                                    "accepted": true,
                                    "operationId": operation_id,
                                    "requestId": acceptance.request_id,
                                    "status": "running",
                                }),
                            ),
                            Err(error) => ServerFrame::ok(
                                id,
                                json!({
                                    "accepted": true,
                                    "operationId": operation_id,
                                    "requestId": acceptance.request_id,
                                    "status": "running",
                                    "observationError": error.code(),
                                }),
                            ),
                        }
                    }
                    Err(error) if Self::prompt_delivery_is_ambiguous(&error) => ServerFrame::ok(
                        id,
                        json!({
                            "operationId": operation_id,
                            "requestId": operation_id,
                            "status": "unknown",
                            "retryable": false,
                        }),
                    ),
                    Err(error) => {
                        if let Err(ledger_error) = self
                            .operations
                            .fail(&operation_scope, &operation_id, error.code())
                            .await
                        {
                            return Self::operation_error(id, ledger_error);
                        }
                        ServerFrame::error(
                            Some(id),
                            ErrorCode::from_engine(error.code()),
                            error.to_string(),
                        )
                    }
                }
            }

            "session.cancel" => {
                let Some(key) = self.scoped_session_of(device, scope, frame) else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::MalformedFrame,
                        "session.cancel needs a sessionId",
                    );
                };
                let Some(engine) = self.core.engine(key.engine) else {
                    return ServerFrame::error(Some(id), ErrorCode::RemoteError, "no such engine");
                };
                match engine.cancel(&key).await {
                    Ok(()) => ServerFrame::ok(id, json!({ "accepted": true })),
                    Err(error) => ServerFrame::error(
                        Some(id),
                        ErrorCode::from_engine(error.code()),
                        error.to_string(),
                    ),
                }
            }

            "session.compact" => {
                let Some(key) = self.scoped_session_of(device, scope, frame) else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::MalformedFrame,
                        "session.compact needs a sessionId",
                    );
                };
                let Some(engine) = self.core.engine(key.engine) else {
                    return ServerFrame::error(Some(id), ErrorCode::RemoteError, "no such engine");
                };
                match engine.compact(&key).await {
                    Ok(()) => ServerFrame::ok(id, json!({ "compacted": true })),
                    Err(error) => ServerFrame::error(
                        Some(id),
                        ErrorCode::from_engine(error.code()),
                        error.to_string(),
                    ),
                }
            }

            "interactions.pending" => {
                let snapshot = self.core.snapshot();
                // Only the approvals and questions of the agent this phone
                // asked for. An approval it cannot act on is not harmless: it
                // is a decision waiting for somebody who is looking at a
                // different agent's work, and this was the second thing that
                // leaked after the session list was filtered.
                let visible = |interaction: &agi_protocol::domain::Interaction| {
                    let Some(key) = interaction.session.as_ref() else {
                        // A peer cannot answer an interaction that names no
                        // session; a phone keeps the old unscoped allowance.
                        return Self::peer_key(device).is_none();
                    };
                    Self::in_scope(scope, key) && self.peer_owns(device, key)
                };
                let approvals: Vec<Value> = snapshot
                    .interactions
                    .iter()
                    .filter(|interaction| visible(interaction))
                    .filter(|interaction| interaction.kind == InteractionKind::Approval)
                    .map(|interaction| {
                        json!({
                            "requestId": interaction.id,
                            "sessionId": interaction.session.as_ref().map(|key| key.to_string()),
                            "toolName": interaction.title,
                            "callId": Value::Null,
                            "reason": interaction.detail,
                            "displayReason": Value::Null,
                            "requestedAt": interaction.requested_at,
                            "risk": approval_risk(interaction).0,
                            "riskReason": approval_risk(interaction).1,
                        })
                    })
                    .collect();
                let questions: Vec<Value> = snapshot
                    .interactions
                    .iter()
                    .filter(|interaction| visible(interaction))
                    .filter(|interaction| interaction.kind == InteractionKind::Question)
                    .map(|interaction| {
                        json!({
                            "callId": interaction.id,
                            "sessionId": interaction.session.as_ref().map(|key| key.to_string()),
                            "requestedAt": interaction.requested_at,
                            "questions": interaction
                                .questions
                                .iter()
                                .map(|question| json!({
                                    "id": question.id,
                                    "question": question.text,
                                    "header": question.header,
                                    "detail": question.detail,
                                    "multiSelect": question.multi_select,
                                    "options": question
                                        .options
                                        .iter()
                                        .map(|label| json!({ "label": label }))
                                        .collect::<Vec<_>>(),
                                }))
                                .collect::<Vec<_>>(),
                        })
                    })
                    .collect();
                ServerFrame::ok(
                    id,
                    json!({ "approvals": approvals, "questions": questions }),
                )
            }

            "approval.answer" => {
                let Some(request_id) = frame.payload.get("requestId").and_then(Value::as_str)
                else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::MalformedFrame,
                        "approval.answer needs requestId",
                    );
                };
                let outcome = frame
                    .payload
                    .get("outcome")
                    .and_then(Value::as_str)
                    .unwrap_or("rejected")
                    .to_string();

                if self.answers_another_agent(device, scope, request_id) {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::RemoteError,
                        "no such approval on this connection",
                    );
                }

                // The kernel already maps an interaction id to the engine that
                // asked; resolving it here would be a second copy of that table.
                let command = agi_protocol::api::Command::Answer {
                    id: request_id.to_string(),
                    outcome: Some(outcome),
                    answers: None,
                };
                let response = self.core.dispatch(command).await;
                match (response.ok, response.error) {
                    (true, _) => ServerFrame::ok(id, json!({ "accepted": true })),
                    (false, Some(error)) => ServerFrame::error(
                        Some(id),
                        ErrorCode::from_engine(&error.code),
                        error.message,
                    ),
                    _ => ServerFrame::error(Some(id), ErrorCode::Internal, "the answer failed"),
                }
            }

            "question.answer" => {
                let Some(call_id) = frame.payload.get("callId").and_then(Value::as_str) else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::MalformedFrame,
                        "question.answer needs callId",
                    );
                };
                let answers = frame
                    .payload
                    .get("answers")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                if self.answers_another_agent(device, scope, call_id) {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::RemoteError,
                        "no such question on this connection",
                    );
                }
                let command = agi_protocol::api::Command::Answer {
                    id: call_id.to_string(),
                    outcome: None,
                    answers: Some(answers),
                };
                let response = self.core.dispatch(command).await;
                match (response.ok, response.error) {
                    (true, _) => ServerFrame::ok(id, json!({ "accepted": true })),
                    (false, Some(error)) => ServerFrame::error(
                        Some(id),
                        ErrorCode::from_engine(&error.code),
                        error.message,
                    ),
                    _ => ServerFrame::error(Some(id), ErrorCode::Internal, "the answer failed"),
                }
            }

            "session.settings.get" => {
                let Some(key) = self.scoped_session_of(device, scope, frame) else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::MalformedFrame,
                        "session.settings.get needs a sessionId",
                    );
                };
                let operation_scope = match self.operation_scope(device, scope, Some(&key)) {
                    Ok(scope) => scope,
                    Err(()) => {
                        return ServerFrame::error(
                            Some(id),
                            ErrorCode::MalformedFrame,
                            "session.settings.get needs an exact session scope",
                        )
                    }
                };
                let _guard = self.sessions.lock_session(&key).await;
                match self
                    .sessions
                    .read_settings(&self.core, &key, &operation_scope)
                    .await
                {
                    Ok(settings) => {
                        ServerFrame::ok(id, serde_json::to_value(settings).unwrap_or(Value::Null))
                    }
                    Err(error) => Self::settings_error(id, error),
                }
            }

            "session.settings.apply" => {
                let Some(key) = self.scoped_session_of(device, scope, frame) else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::MalformedFrame,
                        "session.settings.apply needs a sessionId",
                    );
                };
                let Some(operation_id) = frame
                    .payload
                    .get("operationId")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::MalformedFrame,
                        "session.settings.apply needs operationId",
                    );
                };
                let Some(expected_revision) = frame
                    .payload
                    .get("expectedRevision")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::MalformedFrame,
                        "session.settings.apply needs expectedRevision as a string",
                    );
                };
                let Some(configuration) =
                    frame
                        .payload
                        .get("configuration")
                        .cloned()
                        .and_then(|value| {
                            serde_json::from_value::<SessionSettingsConfiguration>(value).ok()
                        })
                else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::MalformedFrame,
                        "session.settings.apply needs a valid configuration",
                    );
                };
                let operation_scope = match self.operation_scope(device, scope, Some(&key)) {
                    Ok(scope) => scope,
                    Err(()) => {
                        return ServerFrame::error(
                            Some(id),
                            ErrorCode::MalformedFrame,
                            "session.settings.apply needs an exact session scope",
                        )
                    }
                };
                let fingerprint = request_fingerprint(
                    &serde_json::to_vec(&json!({
                        "kind": "session.settings.apply",
                        "expectedRevision": expected_revision,
                        "configuration": configuration,
                    }))
                    .expect("the settings fingerprint is JSON"),
                );
                let _guard = self.sessions.lock_session(&key).await;
                let existing = match self
                    .operations
                    .status(&operation_scope, &operation_id)
                    .await
                {
                    Ok(existing) => existing,
                    Err(error) => return Self::operation_error(id, error),
                };
                if let Some(record) = &existing {
                    if record.kind != OperationKind::SessionSettings
                        || record.request_fingerprint != fingerprint
                    {
                        return Self::operation_error(id, OperationServiceError::Conflict);
                    }
                    match record.status {
                        OperationStatus::Completed => {
                            return ServerFrame::ok(id, operation_status_view(record));
                        }
                        OperationStatus::Failed => {
                            let code = record
                                .failure_code
                                .as_deref()
                                .unwrap_or("SETTINGS_UNAVAILABLE");
                            let error = match code {
                                "SETTINGS_CONFLICT" => SettingsError::Conflict,
                                "SETTINGS_UNSUPPORTED" => SettingsError::Unsupported,
                                _ => SettingsError::Unavailable,
                            };
                            return Self::settings_error(id, error);
                        }
                        OperationStatus::Running | OperationStatus::Enqueued => {
                            return ServerFrame::ok(
                                id,
                                json!({
                                    "accepted": true,
                                    "operationId": operation_id,
                                    "sessionId": key.to_string(),
                                    "status": "running",
                                }),
                            );
                        }
                        OperationStatus::Reserved | OperationStatus::Accepted => {}
                    }
                }
                let current = match self
                    .sessions
                    .read_settings(&self.core, &key, &operation_scope)
                    .await
                {
                    Ok(settings) => settings,
                    Err(error) => return Self::settings_error(id, error),
                };
                if current.revision != expected_revision {
                    return Self::settings_error(id, SettingsError::Conflict);
                }
                let begun = match self
                    .operations
                    .begin(
                        operation_scope.clone(),
                        OperationKind::SessionSettings,
                        operation_id.clone(),
                        fingerprint,
                        0,
                    )
                    .await
                {
                    Ok(begun) => begun,
                    Err(error) => return Self::operation_error(id, error),
                };
                match begun.record.status {
                    OperationStatus::Completed => {
                        let revision = begun.record.result_id.unwrap_or_default();
                        return ServerFrame::ok(
                            id,
                            json!({
                                "operationId": operation_id,
                                "sessionId": key.to_string(),
                                "status": "completed",
                                "revision": revision,
                            }),
                        );
                    }
                    OperationStatus::Failed => {
                        let code = begun
                            .record
                            .failure_code
                            .as_deref()
                            .unwrap_or("SETTINGS_UNAVAILABLE");
                        let error = match code {
                            "SETTINGS_CONFLICT" => SettingsError::Conflict,
                            "SETTINGS_UNSUPPORTED" => SettingsError::Unsupported,
                            _ => SettingsError::Unavailable,
                        };
                        return Self::settings_error(id, error);
                    }
                    OperationStatus::Running
                    | OperationStatus::Enqueued
                    | OperationStatus::Accepted
                    | OperationStatus::Reserved
                        if !begun.execute =>
                    {
                        return ServerFrame::ok(
                            id,
                            json!({
                                "accepted": true,
                                "operationId": operation_id,
                                "sessionId": key.to_string(),
                                "status": "running",
                            }),
                        );
                    }
                    OperationStatus::Running => {}
                    OperationStatus::Enqueued
                    | OperationStatus::Reserved
                    | OperationStatus::Accepted => {
                        return ServerFrame::error(
                            Some(id),
                            ErrorCode::RemoteError,
                            "the settings operation could not advance safely",
                        )
                    }
                }

                let core = Arc::clone(&self.core);
                let sessions = Arc::clone(&self.sessions);
                let operations = Arc::clone(&self.operations);
                let background_scope = operation_scope.clone();
                let background_id = operation_id.clone();
                let background_key = key.clone();
                tokio::spawn(async move {
                    let _guard = _guard;
                    let result = async {
                        sessions.wait_until_idle(&core, &background_key).await?;
                        sessions
                            .apply(
                                &core,
                                &background_key,
                                &background_scope,
                                &expected_revision,
                                configuration,
                            )
                            .await
                    }
                    .await;
                    match result {
                        Ok(settings) => {
                            if let Err(error) = operations
                                .complete(&background_scope, &background_id, settings.revision)
                                .await
                            {
                                tracing::warn!(
                                    "mizar: could not persist applied settings {background_id}: {error:?}"
                                );
                            }
                        }
                        Err(SettingsError::Ambiguous) => {
                            tracing::warn!(
                                "mizar: settings operation {background_id} has an unknown outcome; it remains query-only"
                            );
                        }
                        Err(error) => {
                            let code = MizarServer::settings_failure_code(error);
                            if let Err(ledger_error) = operations
                                .fail(&background_scope, &background_id, code)
                                .await
                            {
                                tracing::warn!(
                                    "mizar: could not persist failed settings {background_id}: {ledger_error:?}"
                                );
                            }
                        }
                    }
                });
                ServerFrame::ok(
                    id,
                    json!({
                        "accepted": true,
                        "operationId": operation_id,
                        "sessionId": key.to_string(),
                        "status": "running",
                    }),
                )
            }

            "session.model.set" => {
                let Some(key) = self.scoped_session_of(device, scope, frame) else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::MalformedFrame,
                        "session.model.set needs a sessionId",
                    );
                };
                let (Some(provider), Some(model)) = (
                    frame.payload.get("provider").and_then(Value::as_str),
                    frame.payload.get("model").and_then(Value::as_str),
                ) else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::MalformedFrame,
                        "session.model.set needs provider and model",
                    );
                };
                let Some(engine) = self.core.engine(key.engine) else {
                    return ServerFrame::error(Some(id), ErrorCode::RemoteError, "no such engine");
                };
                let _guard = self.sessions.lock_session(&key).await;
                // DSH selects by provider *and* model; Codex and Claude Code
                // take the model alone. The phone always sends both, so the
                // join happens here rather than in three adapters.
                let name = if key.engine == agi_protocol::engine::EngineId::Dsh {
                    format!("{provider}/{model}")
                } else {
                    model.to_string()
                };
                let effort = frame.payload.get("reasoningEffort").and_then(Value::as_str);
                match engine.set_model_with_effort(&key, &name, effort).await {
                    Ok(()) => ServerFrame::ok(
                        id,
                        json!({
                            "sessionId": key.to_string(),
                            "selected": {
                                "provider": provider,
                                "model": model,
                                "reasoningEffort": frame.payload.get("reasoningEffort").cloned(),
                            }
                        }),
                    ),
                    Err(error) => ServerFrame::error(
                        Some(id),
                        ErrorCode::from_engine(error.code()),
                        error.to_string(),
                    ),
                }
            }

            "session.permission.set" => {
                let Some(key) = self.scoped_session_of(device, scope, frame) else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::MalformedFrame,
                        "session.permission.set needs a sessionId",
                    );
                };
                let Some(preset) = frame.payload.get("preset").and_then(Value::as_str) else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::MalformedFrame,
                        "session.permission.set needs preset",
                    );
                };
                let Some(engine) = self.core.engine(key.engine) else {
                    return ServerFrame::error(Some(id), ErrorCode::RemoteError, "no such engine");
                };
                let _guard = self.sessions.lock_session(&key).await;
                match engine.set_permission(&key, preset).await {
                    Ok(()) => {
                        ServerFrame::ok(id, json!({ "commandResult": { "kind": "success" } }))
                    }
                    Err(error) => ServerFrame::error(
                        Some(id),
                        ErrorCode::from_engine(error.code()),
                        error.to_string(),
                    ),
                }
            }

            // Where this phone's notifications go. The plugin cannot talk to
            // Apple — the signing key lives on the relay — so its job is to tell
            // the relay what happened and who this device is.
            "push.register" => {
                let Some(token) = frame.payload.get("token").and_then(Value::as_str) else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::MalformedFrame,
                        "push.register needs a token",
                    );
                };
                let body = push_registration_body(&device.id, &frame.payload, token);
                if let Some(locale) = frame.payload.get("locale").and_then(Value::as_str) {
                    if let Err(error) = self.store.set_locale(&device.id, locale) {
                        tracing::warn!("mizar: could not record the phone's language: {error}");
                    }
                }
                // The roster's second kind of reachable: a phone with a
                // live-activity token can be followed on its lock screen while
                // the app is suspended. Record the capability here; whether it
                // is drawn lit still depends on a session actually running.
                let carries_live_activity = ["liveActivityToken", "liveActivityStartToken"]
                    .iter()
                    .any(|field| frame.payload.get(*field).is_some());
                if carries_live_activity {
                    if let Err(error) = self.store.set_live_activity(&device.id, true) {
                        tracing::warn!("mizar: could not record live activity: {error}");
                    }
                }
                match self.relay_post("/push/v1/register", body.clone()).await {
                    Ok(answer) => {
                        let registered = answer.get("ok").and_then(Value::as_bool).unwrap_or(false);
                        if registered {
                            if let Err(error) = self.store.cache_push_registration(&device.id, body)
                            {
                                tracing::warn!("mizar: could not cache push registration: {error}");
                            }
                            // The phone may have registered after a session
                            // started. A start that was sent before this token
                            // existed is gone; publish the current card now so
                            // the relay can use the start token immediately.
                            self.publish_current_card().await;
                        }
                        ServerFrame::ok(id, json!({ "registered": registered }))
                    }
                    Err(error) => {
                        tracing::warn!("mizar: push.register was not carried — {error}");
                        ServerFrame::ok(id, json!({ "registered": false }))
                    }
                }
            }

            "push.unregister" => {
                let _ = self.store.forget_push_registration(&device.id);
                if let Err(error) = self.store.set_live_activity(&device.id, false) {
                    tracing::warn!("mizar: could not clear live activity: {error}");
                }
                match self
                    .relay_post("/push/v1/unregister", json!({ "deviceId": device.id }))
                    .await
                {
                    Ok(answer) => ServerFrame::ok(
                        id,
                        json!({ "unregistered": answer.get("ok").and_then(Value::as_bool).unwrap_or(false) }),
                    ),
                    Err(error) => {
                        tracing::warn!("mizar: push.unregister was not carried — {error}");
                        ServerFrame::ok(id, json!({ "unregistered": false }))
                    }
                }
            }

            // Host-local bookkeeping: a phone that is on screen sees the
            // approval already, so it is left out of the wake-up. This never
            // reaches the relay.
            "push.presence" => {
                let Some(foreground) = frame.payload.get("foreground").and_then(Value::as_bool)
                else {
                    return ServerFrame::error(
                        Some(id),
                        ErrorCode::MalformedFrame,
                        "push.presence needs a foreground flag",
                    );
                };
                {
                    let mut known = self
                        .foreground
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if foreground {
                        known.insert(device.id.clone());
                    } else {
                        known.remove(&device.id);
                    }
                }
                ServerFrame::ok(id, json!({ "accepted": true }))
            }

            // A batch of conversation reads in one round trip.
            //
            // The history sync used to spend one request per session, then two
            // (messages + stats) per session; on a phone over the relay that is
            // the whole cost of the button, because each request is a public
            // round trip through two hops. This answers up to `maxItems` of them
            // from one frame, stops before the answer would be too large to
            // carry, and names the rest in `remaining` rather than dropping them.
            //
            // It does **not** include `session.stats`. The title and model now
            // ride on `session.list` rows, and a stats call per session is
            // exactly the plugin work this method exists to remove.
            //
            // Each item is re-dispatched through the same match the single-call
            // methods use, so scope, peer ownership, the delivery ledger and the
            // envelope shape cannot drift between the two paths.
            "session.sync" => {
                // Room under the relay's 900 KiB frame cap for the envelope and
                // the host's own fields. The phone asks for less when it knows
                // better; this is the default for a client that does not.
                let max_bytes = frame
                    .payload
                    .get("maxBytes")
                    .and_then(Value::as_u64)
                    .map(|value| value.clamp(16 * 1024, 800 * 1024) as usize)
                    .unwrap_or(600 * 1024);
                let max_items = frame
                    .payload
                    .get("maxItems")
                    .and_then(Value::as_u64)
                    .map(|value| value.clamp(1, 64) as usize)
                    .unwrap_or(32);
                let items = frame
                    .payload
                    .get("items")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();

                // One snapshot for the whole batch, not one per item: the row's
                // `updatedAt` is the only thing the skip decision needs, and a
                // phone that sends thirty items must not make the host clone the
                // session list thirty times.
                let updated: std::collections::HashMap<String, i64> = self
                    .core
                    .snapshot()
                    .sessions
                    .into_iter()
                    .map(|session| (session.key.to_string(), session.updated_at))
                    .collect();

                let mut answered: Vec<Value> = Vec::new();
                let mut remaining: Vec<Value> = Vec::new();
                let mut used = 0usize;
                for (index, item) in items.iter().enumerate() {
                    let Some(session_id) = item.get("sessionId").and_then(Value::as_str) else {
                        continue;
                    };
                    if answered.len() >= max_items {
                        remaining.extend(items[index..].iter().filter_map(|rest| {
                            rest.get("sessionId")
                                .and_then(Value::as_str)
                                .map(|id| json!(id))
                        }));
                        break;
                    }

                    // A numeric `afterSeq` is the phone saying what it already
                    // holds, and it is the only thing that makes the row's
                    // timestamp meaningful: with no cursor the phone may have
                    // been reinstalled and hold nothing it can vouch for.
                    let has_watermark = item.get("afterSeq").is_some_and(|value| value.is_number());
                    let client_updated = item
                        .get("updatedAt")
                        .and_then(Value::as_f64)
                        .map(|value| value as i64);
                    if has_watermark
                        && client_updated.is_some_and(|seen| {
                            updated.get(session_id).is_some_and(|row| *row <= seen)
                        })
                    {
                        answered.push(json!({ "sessionId": session_id, "unchanged": true }));
                        continue;
                    }

                    let mut messages_payload = json!({ "sessionId": session_id });
                    for key in ["afterSeq", "beforeSeq", "maxMessages", "parentSessionId"] {
                        if let Some(value) = item.get(key) {
                            messages_payload[key] = value.clone();
                        }
                    }
                    let messages_frame = ClientFrame::method(
                        format!("{id}#{index}"),
                        "session.messages",
                        messages_payload,
                    );
                    // Boxed because `call` is the function this arm lives in:
                    // the recursion is one level deep and never re-enters
                    // `session.sync`, so the indirection is the whole cost.
                    let messages = Box::pin(self.call(device, scope, &messages_frame)).await;

                    let messages = match messages {
                        ServerFrame::Ok { result, .. } => result,
                        ServerFrame::Error { code, message, .. } => {
                            // One session that cannot be read must not discard
                            // the pages that could, and the phone needs to know
                            // *which* one failed so it can retry that one on the
                            // path that knows how to reconnect.
                            answered.push(json!({
                                "sessionId": session_id,
                                "error": { "code": code, "message": message },
                            }));
                            continue;
                        }
                        _ => continue,
                    };

                    let entry = json!({ "sessionId": session_id, "messages": messages });
                    let size = entry.to_string().len();
                    // The first item always goes, even over budget: a single
                    // conversation larger than the whole batch would otherwise
                    // be named in `remaining` for ever.
                    if !answered.is_empty() && used + size > max_bytes {
                        remaining.extend(items[index..].iter().filter_map(|rest| {
                            rest.get("sessionId")
                                .and_then(Value::as_str)
                                .map(|id| json!(id))
                        }));
                        break;
                    }
                    used += size;
                    answered.push(entry);
                }

                ServerFrame::ok(
                    id,
                    json!({
                        "items": answered,
                        "remaining": remaining,
                    }),
                )
            }

            // Everything else is a method this build has not grown yet. Saying so
            // is what lets the phone tell "older host" from "broken host".
            other => ServerFrame::error(
                Some(id),
                ErrorCode::NotImplemented,
                format!("{other} is not implemented by this host"),
            ),
        }
    }

    /// The relay's origin and room, when a tunnel and a room are known.
    pub(crate) fn relay_place(&self) -> Option<(String, String)> {
        let guard = self
            .relay
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let relay = guard.as_ref()?;
        let room = relay.current_room().filter(|room| !room.is_empty())?;
        Some((relay.base().to_string(), room))
    }

    /// The kernel, for the mailbox's journal snapshot.
    pub(crate) fn core(&self) -> &Arc<Core> {
        &self.core
    }

    /// The roster snapshot the mailbox reads.
    pub(crate) fn roster(&self) -> Vec<Device> {
        self.store.devices()
    }

    /// This computer's stable id, for the bundle's `hostId`.
    pub(crate) fn host_id(&self) -> String {
        self.store.host_id()
    }

    /// Whether this device may see one session's journal.
    ///
    /// The mailbox must not hand a scoped phone another agent's conversation,
    /// and a peer token must not carry sessions it did not create. This is the
    /// same rule `session.stream` applies, reused rather than restated.
    pub(crate) fn session_visible_to(&self, device: &Device, session: &SessionKey) -> bool {
        Self::in_scope(Self::connection_scope(device, None), session)
            && self.peer_owns(device, session)
    }

    /// Device ids that currently have at least one open `LiveSocket`.
    pub(crate) fn stash_live_socket_devices(&self) -> std::collections::HashSet<String> {
        self.live
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .filter(|(_, count)| **count > 0)
            .map(|(device_id, _)| device_id.clone())
            .collect()
    }

    /// Tell the mailbox a phone is back.
    pub(crate) fn stash_attached(&self, device_id: &str) {
        if let Some(stash) = self.stash() {
            stash.attached(device_id);
        }
    }

    /// Tell the mailbox a device's last socket closed.
    pub(crate) fn stash_detached(&self, device_id: &str) {
        if let Some(stash) = self.stash() {
            stash.detached(device_id);
        }
    }

    /// A revoked device's mailbox is dropped from the relay.
    pub(crate) fn stash_revoked(&self, device_id: &str) {
        if let Some(stash) = self.stash() {
            stash.revoke_device(device_id.to_string());
        }
    }

    fn stash(&self) -> Option<Arc<crate::stash::StashManager>> {
        self.stash
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Send one request to the relay with this tunnel's credential.
    ///
    /// Same origin and Bearer as [`Self::relay_post`], but the caller owns the
    /// method, headers and raw body: the mailbox PUT carries ciphertext, not
    /// JSON, and needs the status code so 404/405 can be told apart from a
    /// transient failure. A non-2xx answer is returned rather than turned into
    /// an error for that reason.
    pub(crate) async fn relay_request(
        &self,
        method: reqwest::Method,
        path: &str,
        headers: &[(&str, String)],
        body: Option<Vec<u8>>,
    ) -> Result<(u16, Vec<u8>), String> {
        let (base, token) = {
            let guard = self
                .relay
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(relay) = guard.as_ref() else {
                return Err("this host has no tunnel".to_string());
            };
            let Some(base) = relay.phone_base_url() else {
                return Err("this host has no relay room".to_string());
            };
            (base, relay.token().to_string())
        };
        let url = format!("{}{path}", base.trim_end_matches('/'));
        let mut request = self.http.request(method, url).bearer_auth(token);
        for (name, value) in headers {
            request = request.header(*name, value);
        }
        if let Some(body) = body {
            request = request.body(body);
        }
        let response = request.send().await.map_err(|error| error.to_string())?;
        let status = response.status().as_u16();
        let body = response
            .bytes()
            .await
            .map_err(|error| error.to_string())?
            .to_vec();
        Ok((status, body))
    }

    /// POST to the relay's API with this tunnel's credential.
    ///
    /// The credential is read out of the lock before the await: holding a
    /// `std::sync::Mutex` across one is how a server stops answering.
    async fn relay_post(&self, path: &str, body: Value) -> Result<Value, String> {
        let (base, token) = {
            let guard = self
                .relay
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(relay) = guard.as_ref() else {
                return Err("this host has no tunnel".to_string());
            };
            (relay.base().to_string(), relay.token().to_string())
        };
        let url = format!("{}{path}", base.trim_end_matches('/'));
        let response = self
            .http
            .post(url)
            .bearer_auth(token)
            .json(&body)
            .send()
            .await
            .map_err(|error| error.to_string())?;
        if !response.status().is_success() {
            return Err(format!("the relay answered {}", response.status()));
        }
        response
            .json::<Value>()
            .await
            .map_err(|error| error.to_string())
    }

    /// Wake every phone about an approval or a question.
    ///
    /// Do not exclude a device just because presence says it is on screen. The
    /// same rule as [`Self::publish_card`], and it was learned the same way: the
    /// report is asynchronous, and iOS suspends the process between the scene
    /// change and the `push.presence` call. A phone that went to the lock screen
    /// seconds after its last report keeps the host believing it is on screen,
    /// so an approval or a question raised in that window reached **no** phone:
    /// the excluded one was asleep, and it was the only one. The agent then
    /// waited on a card nobody could see until the operator opened the app,
    /// found the turn stuck and cancelled it.
    ///
    /// An interaction is one push, sent once, so there is no later reminder to
    /// fix this up. A device that really is looking at the card gets a banner it
    /// does not need -- a small cost the phone itself can pay, because it knows
    /// what is on its own screen (`PushController.willPresent`) -- while a
    /// suppressed wake-up is an operator who never learns the agent is blocked.
    async fn notify_interaction(&self, interaction: &agi_protocol::domain::Interaction) {
        let zh = self.store.prefers_chinese();
        let (kind, title, body) = match interaction.kind {
            InteractionKind::Approval => (
                "approval",
                if zh {
                    "需要审批"
                } else {
                    "Approval needed"
                }
                .to_string(),
                interaction.title.clone(),
            ),
            _ => {
                let question = interaction
                    .questions
                    .first()
                    .map(|question| {
                        question
                            .options
                            .first()
                            .map(|_| question.text.clone())
                            .unwrap_or_else(|| question.text.clone())
                    })
                    .unwrap_or_else(|| interaction.title.clone());
                (
                    "question",
                    if zh {
                        "Agent 向你提问"
                    } else {
                        "The agent asked a question"
                    }
                    .to_string(),
                    question,
                )
            }
        };
        // A notification is about an agent this app is driving. A global
        // Claude Code `PreToolUse` from an unrelated process has no AGI Mizar
        // lifecycle marker and must not wake the phone.
        let Some(session_key) = interaction.session.as_ref() else {
            return;
        };
        if !self.core.session_bridged(session_key) {
            tracing::debug!(
                "mizar: no notification for {} — its session is not bridged",
                interaction.id
            );
            return;
        }
        let session = Some(session_key.to_string());
        // Which computer, and which conversation on it. The phone may be paired
        // with several hosts and this banner has to answer "who is blocked?"
        // before it is opened: without the host name every approval from every
        // machine looked like the same opaque "需要审批". The session title is
        // read from the same snapshot the window draws, so a title the operator
        // has just seen on the desktop is the one on the Lock Screen. A session
        // the snapshot has not seen (or one still untitled) degrades to the
        // host alone -- the banner still names a machine, which is the part
        // that was missing.
        let host_name = self.store.host_name();
        let host_id = self.store.host_id();
        let session_title = interaction.session.as_ref().and_then(|key| {
            let snapshot = self.core.snapshot();
            snapshot
                .sessions
                .iter()
                .find(|session| &session.key == key)
                .and_then(|session| session.title.clone())
        });
        let subtitle = notification_subtitle(&host_name, session_title.as_deref());
        let revision = self.activity_revision.fetch_add(1, Ordering::Relaxed);
        let mut body = json!({
            "kind": kind,
            "title": title,
            "body": body,
            "sessionId": session,
            "threadId": session,
            "hostId": host_id,
            "hostName": host_name,
            "subtitle": subtitle,
            "eventId": format!("alert:{host_id}:{}", interaction.id),
            "sentAt": activity_now(),
            "revision": revision,
            "allowedDeviceIds": self.android_recipient_audience(Some(session_key)),
            "iosAllowedDeviceIds": self.ios_recipient_audience(Some(session_key)),
            // The same approval may be announced more than once (a retry, a
            // replay after a relay restart). APNs replaces a notification with
            // the same collapse id instead of stacking a second banner for a
            // decision that is still exactly one decision.
            "collapseId": interaction.id,
            "timeSensitive": true,
            // Empty rather than `foreground_devices()`: see the note above. The
            // relay reads an empty list as "every registered device".
            "exceptDeviceIds": Vec::<String>::new(),
        });
        match interaction.kind {
            InteractionKind::Approval => {
                body["requestId"] = json!(interaction.id);
            }
            InteractionKind::Question => {
                body["callId"] = json!(interaction.id);
            }
        }
        if let Err(error) = self.relay_post("/push/v1/notify", body).await {
            // A phone that cannot be woken is a worse app, not a broken host.
            tracing::debug!("mizar: no notification for {kind} — {error}");
        }
    }

    /// The card the computer would draw right now, from the latest snapshot.
    ///
    /// This is the resynchronisation path for a phone that registered its push
    /// address after a session had already started: the original start push
    /// happened before the relay could address this install. It is also how the
    /// event loop learns about rows and approvals that were already pending when
    /// the loop started -- see `Tracker::reconcile`.
    ///
    /// Approvals are read even when no turn is running: an approval-only card is
    /// a valid card, and the old early return on `rows.is_empty()` meant a
    /// reconciliation could never publish (or remove) one.
    fn current_card(&self) -> Option<crate::activity::Card> {
        let snapshot = self.core.snapshot();
        let mut card = crate::activity::snapshot_card(&snapshot.sessions, &snapshot.interactions);
        let mut clocks = self
            .activity_clocks
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        clocks.retain(|id, _| card.rows.iter().any(|row| row.session_id == *id));
        for row in &mut card.rows {
            let turns = snapshot
                .sessions
                .iter()
                .find(|session| session.key.to_string() == row.session_id)
                .map(|session| session.turns)
                .unwrap_or(0);
            let clock = clocks
                .entry(row.session_id.clone())
                .or_insert((turns, row.running_since));
            if clock.0 != turns {
                *clock = (turns, row.running_since);
            }
            row.running_since = clock.1;
        }
        (!card.is_empty()).then_some(card)
    }

    /// Publish the card for whatever is running right now.
    ///
    /// The resynchronisation path for a phone that registered its push address
    /// after a session had already started, and for the activity loop's first
    /// tick. The snapshot is read once; an empty card is still published so the
    /// relay can reconcile this host with snapshots from the other computers.
    async fn publish_current_card(&self) -> bool {
        match self.current_card() {
            Some(card) => self.publish_card(&card).await,
            None => self.publish_card(&crate::activity::Card::default()).await,
        }
    }

    /// Devices that may receive an Android event for one session.
    ///
    /// The relay filters activity rows by device id, and the alert path uses the
    /// same audience. Both checks have to happen here because the relay cannot
    /// infer an engine-scoped token or a peer's session ownership.
    fn android_recipient_audience(&self, session: Option<&SessionKey>) -> Vec<String> {
        let Some(session) = session else {
            return Vec::new();
        };
        self.store
            .devices()
            .into_iter()
            .filter(|device| {
                device.is_live()
                    && Self::in_scope(Self::engine_scope(device), session)
                    && self.peer_owns(device, session)
            })
            .map(|device| device.id)
            .collect()
    }

    /// The iOS audience for one session.
    ///
    /// The host's roster does not carry a platform, so this is the same
    /// engine-scope/peer filter as Android; the relay applies it only to iOS
    /// devices and keeps Android on the old field. Keeping the two fields
    /// separate is what lets Android stay untouched while iOS gets the scoped
    /// audience.
    fn ios_recipient_audience(&self, session: Option<&SessionKey>) -> Vec<String> {
        self.android_recipient_audience(session)
    }

    /// Publish what the island should say.
    ///
    /// Always `phase: "start"`, which the relay turns into an update on a phone
    /// that already has a card. That is what lets this computer stay ignorant of
    /// which phones are showing one -- the relay already knows, because a card
    /// reports its own token.
    async fn publish_card(&self, card: &crate::activity::Card) -> bool {
        self.publish_card_with(card, false).await
    }

    /// Publish one snapshot, optionally as a heartbeat.
    ///
    /// A heartbeat is the same authoritative card with `heartbeat: true`: the
    /// relay uses it to refresh iOS's `stale-date`, while Android's Live Update
    /// skips it so the existing Android mechanism does not gain a 60-second
    /// update stream.
    async fn publish_card_with(&self, card: &crate::activity::Card, heartbeat: bool) -> bool {
        // Empty is an authoritative snapshot of this host. The relay ends
        // the unified activity only after all registered hosts are empty.
        // Do not exclude a device just because presence says it is on screen.
        // That report is asynchronous and can be stale after the app is
        // suspended; excluding it is how a session started on the desktop never
        // gets a card on the phone. The relay turns a start into an update when
        // the phone has already reported its own card, so including every device
        // is also what prevents a second card rather than what causes one.
        let sent_at = activity_now();
        let revision = self.activity_revision.fetch_add(1, Ordering::Relaxed);
        let mut stamped = card.clone();
        for row in &mut stamped.rows {
            if let Ok(key) = row.session_id.parse::<SessionKey>() {
                row.focus = self.core.active_focus(&key);
            }
        }
        let mut body = crate::activity::activity_body(
            &stamped,
            &[],
            &self.store.host_id(),
            &self.store.host_name(),
            sent_at,
        );
        // Push must obey the same token scope and peer ownership as reads.
        // A UI-selected engine is not an authorization boundary; the stored
        // token marker is. The relay filters this audience per room/device.
        body["revision"] = json!(revision);
        body["eventId"] = json!(format!(
            "activity:{}:{sent_at}:{revision}",
            self.store.host_id()
        ));
        // A capability marker for the relay: only a host that sends this is
        // promising the 60-second heartbeat that keeps the stale date fresh.
        // Without it an older desktop's card must keep its old no-stale
        // behaviour rather than turning offline after three minutes.
        body["staleAfter"] = json!(180);
        if heartbeat {
            body["heartbeat"] = json!(true);
        }
        let devices = self.store.devices();
        for field in ["rows", "approvals"] {
            if let Some(items) = body.get_mut(field).and_then(Value::as_array_mut) {
                for item in items {
                    let key = item
                        .get("sessionId")
                        .and_then(Value::as_str)
                        .and_then(|id| id.parse::<SessionKey>().ok());
                    let audience: Vec<String> = devices
                        .iter()
                        .filter(|device| {
                            device.is_live()
                                && key.as_ref().is_some_and(|key| {
                                    Self::in_scope(Self::engine_scope(device), key)
                                        && self.peer_owns(device, key)
                                })
                        })
                        .map(|device| device.id.clone())
                        .collect();
                    item["allowedDeviceIds"] = json!(audience);
                }
            }
        }
        match self.relay_post("/push/v1/activity", body).await {
            Ok(answer) => {
                // `sent` is the relay's APNs tally. A start whose transport
                // failed is not a card; keep it eligible for the activity
                // loop's periodic retry rather than waiting for the next turn.
                // `dropped` matters too: an end addressed to a retired activity
                // token is dropped, and treating that as success is how a card
                // stayed on the Lock Screen with no further request to fix it.
                let sent = answer.get("sent").and_then(Value::as_u64).unwrap_or(0);
                let failed = answer.get("failed").and_then(Value::as_u64);
                let dropped = answer.get("dropped").and_then(Value::as_u64).unwrap_or(0);
                sent > 0 || (failed == Some(0) && dropped == 0)
            }
            Err(error) => {
                // A phone that cannot be reached is a worse app, not a broken host.
                tracing::debug!("mizar: no live activity update — {error}");
                false
            }
        }
    }

    /// Take a session off the card, and say the turn finished.
    ///
    /// The two facts are one call when the card is now empty: `endLiveActivity`
    /// is what brings the island down, and a separate request would be a second
    /// chance to deliver half of a pair that is only true together.
    ///
    /// - Parameters:
    ///   - tracker: the card being edited.
    ///   - session: the session whose turn ended.
    ///   - tell: whether to send the notification at all.
    /// - Returns: whether the updated card reached the relay. A caller that gets
    ///   `false` must keep `retry` set: the activity loop's next reconciliation
    ///   is then the second publication, and the relay's end is not lost to one
    ///   failed request. With no card to publish (the tracker never knew the
    ///   session) this is `true`: there is nothing left to retry.
    async fn finish_card(
        &self,
        tracker: &mut crate::activity::Tracker,
        session: &SessionKey,
        tell: bool,
        reason: &str,
    ) -> bool {
        let title = tracker.title_of(session).unwrap_or_default();
        let Some(card) = tracker.finished(session) else {
            return true;
        };
        let published = self.publish_card(&card).await;
        if tell {
            self.publish_turn_end(session, &title, card.is_empty(), reason)
                .await;
        }
        published
    }

    /// One turn-end notification, and the end of the card when nothing is left.
    async fn publish_turn_end(&self, session: &SessionKey, title: &str, end: bool, reason: &str) {
        // The completion is a fact about the turn, not about the moment it
        // ended: Claude's lifecycle marker may already be gone. `take` is once,
        // so a repeated finish cannot ring twice.
        if !self.core.take_bridged_finish(session) {
            tracing::debug!(
                "mizar: no turn_end notification for {session} — the turn was not bridged"
            );
            return;
        }
        self.publish_turn_end_body(session, title, end, reason)
            .await;
    }

    async fn publish_turn_end_body(
        &self,
        session: &SessionKey,
        title: &str,
        end: bool,
        reason: &str,
    ) {
        // A foreground phone draws its own card, but the presence report can be
        // stale: iOS suspends the process between the scene change and the
        // `push.presence` call. Excluding such a phone from the **end** push is
        // how a Live Activity stays on the Lock Screen until the app is opened.
        // The end frame must reach every device; only a normal turn-end alert is
        // suppressed for devices that are already looking at the screen.
        let except = if end {
            Vec::new()
        } else {
            self.foreground_devices()
        };
        let summary = self.core.latest_summary(session);
        let mut body = crate::activity::turn_end_body(
            title,
            session,
            end,
            &except,
            self.store.prefers_chinese(),
            &self.store.host_id(),
            &self.store.host_name(),
            summary.as_deref(),
        );
        let sent_at = activity_now();
        let revision = self.activity_revision.fetch_add(1, Ordering::Relaxed);
        let host_id = self.store.host_id();
        body["snapshotVersion"] = json!(2);
        body["sentAt"] = json!(sent_at);
        body["revision"] = json!(revision);
        body["reason"] = json!(reason);
        body["eventId"] = json!(format!("turn:{}:{session}:{sent_at}:{revision}", host_id));
        body["allowedDeviceIds"] = json!(self.android_recipient_audience(Some(session)));
        body["iosAllowedDeviceIds"] = json!(self.ios_recipient_audience(Some(session)));
        if let Err(error) = self.relay_post("/push/v1/notify", body).await {
            tracing::debug!("mizar: no turn-end notification — {error}");
        }
    }

    /// The devices whose app is on screen.
    ///
    /// They draw their own card from their own state, so a start sent to one of
    /// them is a second card on the Lock Screen. This is the list that keeps
    /// that from happening.
    fn foreground_devices(&self) -> Vec<String> {
        self.foreground
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .cloned()
            .collect()
    }

    /// The session a frame names, if it names a valid one.
    fn session_of(&self, frame: &ClientFrame) -> Option<SessionKey> {
        frame
            .payload
            .get("sessionId")
            .and_then(Value::as_str)
            .and_then(|text| text.parse().ok())
    }

    /// Whether an interaction belongs to an agent this connection cannot see.
    ///
    /// An id this host does not know answers `false`: it may be one the phone
    /// is answering late, and the kernel's own "no such request" is the right
    /// answer for it. Only a request that exists *and* is another agent's is
    /// refused here.
    fn answers_another_agent(
        &self,
        device: &crate::store::Device,
        scope: Option<agi_protocol::engine::EngineId>,
        id: &str,
    ) -> bool {
        self.core
            .snapshot()
            .interactions
            .iter()
            .find(|interaction| interaction.id == id)
            .is_some_and(|interaction| match interaction.session.as_ref() {
                Some(key) => !Self::in_scope(scope, key) || !self.peer_owns(device, key),
                None => Self::peer_key(device).is_some(),
            })
    }

    /// The session this frame names, when this connection may see it.
    ///
    /// The scope is checked here rather than in each arm because it has to hold
    /// for all of them: a phone that asked for DSH must not reach a Claude
    /// transcript by naming its id, and the id is guessable enough (a date and a
    /// slug) that "the list did not show it" is not a boundary.
    ///
    /// Out of scope answers exactly like a session that does not exist. A
    /// refusal that distinguishes the two would let a phone enumerate the other
    /// agents this machine is running, which is the half of the promise the
    /// filter is for.
    fn scoped_session_of(
        &self,
        device: &crate::store::Device,
        scope: Option<agi_protocol::engine::EngineId>,
        frame: &ClientFrame,
    ) -> Option<SessionKey> {
        let key = self.session_of(frame)?;
        (Self::in_scope(scope, &key) && self.peer_owns(device, &key)).then_some(key)
    }

    /// The stable peer identity a device marker carries, if it is a peer.
    fn peer_key(device: &crate::store::Device) -> Option<String> {
        crate::relay::peer_identity_of_marker(device.model.as_deref()?)
    }

    /// Whether this device may touch one session.
    ///
    /// Phones keep the old engine-scope rule; a peer is additionally confined to
    /// the sessions it created.
    pub(crate) fn peer_owns(&self, device: &crate::store::Device, key: &SessionKey) -> bool {
        let Some(peer) = Self::peer_key(device) else {
            return true;
        };
        self.peer_sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&peer)
            .is_some_and(|sessions| sessions.contains(&key.to_string()))
    }

    fn session_is_running(&self, key: &SessionKey) -> bool {
        self.core
            .snapshot()
            .sessions
            .iter()
            .find(|session| &session.key == key)
            .is_some_and(|session| session.running)
    }

    /// The cursor namespace for one authenticated connection.
    ///
    /// A peer's namespace includes its current remote permission set. Revoking
    /// the device changes the token identity, and changing which workspaces the
    /// peer may use changes this subject even if the same token reconnects.
    fn catalog_scope(
        &self,
        device: &crate::store::Device,
        engine: Option<EngineId>,
    ) -> CatalogScope {
        let mut subject = format!("{:?}:{}", device.access, device.id);
        if let Some(peer) = Self::peer_key(device) {
            let prefs = self.core.remote_prefs();
            subject.push_str(&format!(
                "|peer:{peer}|enabled:{}|lan:{}|wan:{}|all:{}|blocked:{}|workspaces:{}",
                prefs.enabled,
                prefs.allow_lan,
                prefs.allow_wan,
                prefs.allow_all_workspaces,
                prefs.blocked.join("\u{1f}"),
                prefs.workspaces.join("\u{1f}")
            ));
        }
        CatalogScope { engine, subject }
    }

    /// Authorization can move while a large workspace read is in flight.
    fn catalog_scope_is_current(
        &self,
        device: &crate::store::Device,
        engine: Option<EngineId>,
        stamped: &CatalogScope,
    ) -> bool {
        let live = self
            .store
            .devices()
            .iter()
            .any(|candidate| candidate.id == device.id && candidate.is_live());
        live && self.catalog_scope(device, engine) == *stamped
    }

    /// Remember one session a peer created.
    pub fn load_peer_sessions(&self, path: std::path::PathBuf) {
        let sessions = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| {
                serde_json::from_str::<std::collections::HashMap<String, Vec<String>>>(&text).ok()
            })
            .unwrap_or_default()
            .into_iter()
            .map(|(peer, sessions)| (peer, sessions.into_iter().collect()))
            .collect();
        *self
            .peer_sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = sessions;
        *self
            .peer_sessions_path
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(path);
    }

    fn remember_created(
        &self,
        device: &crate::store::Device,
        key: &SessionKey,
        provenance: Option<&agi_protocol::DelegationProvenance>,
    ) {
        if let Some(provenance) = provenance {
            self.core
                .record_delegation_provenance(key, provenance.clone());
        }
        self.record_peer_session(device, key);
    }

    /// A session the host can still read after `auto_archive` took it off the list.
    ///
    /// Provenance is the durable identity for a phone. A peer also counts when
    /// any ownership set still names the id, which is how a delegated child
    /// survives the caller's restart.
    fn known_delegated_child(&self, key: &SessionKey) -> bool {
        if self.core.delegation_provenance(key).is_some() {
            return true;
        }
        let id = key.to_string();
        self.peer_sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values()
            .any(|sessions| sessions.contains(&id))
    }

    fn archived_messages(
        &self,
        id: String,
        key: &SessionKey,
        before: Option<i64>,
        after_seq: Option<i64>,
        limit: usize,
        delta: bool,
    ) -> ServerFrame {
        let mut records = self.core.retained_records(key);
        if let Some(before) = before {
            records.retain(|record| record.seq < before);
        }
        if records.len() > limit {
            let skip = records.len() - limit;
            records = records.split_off(skip);
        }
        let as_of = records.last().map(|record| record.seq).unwrap_or(0);
        let page_was_full = records.len() >= limit;
        if let Some(position) = after_seq {
            records.retain(|record| record.seq > position);
        }
        let oldest_raw = records.first().map(|record| record.seq);
        let records_out: Vec<Value> = records.iter().filter_map(record_to_envelope).collect();
        let mut result = json!({
            "sessionId": key.to_string(),
            "asOfSeq": as_of,
            "oldestRawSeq": oldest_raw,
            "records": records_out,
            "hasMore": !delta && page_was_full,
            "context": Value::Null,
        });
        attach_narrative(&mut result, &self.core, key);
        ServerFrame::ok(id, result)
    }

    fn record_peer_session(&self, device: &crate::store::Device, key: &SessionKey) {
        let Some(peer) = Self::peer_key(device) else {
            return;
        };
        self.peer_sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entry(peer)
            .or_default()
            .insert(key.to_string());
        self.save_peer_sessions();
    }

    fn save_peer_sessions(&self) {
        let Some(path) = self
            .peer_sessions_path
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
        else {
            return;
        };
        let sessions: std::collections::HashMap<String, Vec<String>> = self
            .peer_sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .map(|(peer, sessions)| (peer.clone(), sessions.iter().cloned().collect()))
            .collect();
        let Ok(bytes) = serde_json::to_vec_pretty(&sessions) else {
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let temp = path.with_extension("json.tmp");
        if std::fs::write(&temp, &bytes).is_err() {
            return;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o600));
        }
        let _ = std::fs::rename(&temp, &path);
    }
}

/// The origin the implicit developer mode pins this install to, if any.
///
/// Same inputs as the tunnel decision in `agi-boot`: the `MIZAR_DEV_RELAY`
/// override first, then the `developer-relay` marker in the data directory.
/// Resolved through `agi_core::developer` so "what counts as the mode being on"
/// has one answer for the dial, the mailbox and this refusal.
fn developer_relay() -> Option<String> {
    agi_core::developer::developer_relay(
        &agi_platform::data_dir(),
        std::env::var(agi_core::developer::DEVELOPER_RELAY_ENV)
            .ok()
            .as_deref(),
    )
}

/// Whether a relay move would take this host off its experimental relay.
///
/// Pure so the rule can be tested without a process-wide environment variable:
/// this crate's tests run in parallel, and the marker file belongs to the real
/// data directory.
fn developer_relay_pins(developer: Option<&str>, requested: &str) -> bool {
    let Some(developer) = developer else {
        return false;
    };
    developer.trim_end_matches('/') != requested.trim_end_matches('/')
}

/// One phone-facing session row.
///
/// Both the legacy full list and the incremental catalog use this function so
/// a cursor delta cannot drift from the complete method's field semantics.
/// `content_revision` is only set by the catalog: the legacy method keeps its
/// exact wire shape.
/// The wire id of a session's parent.
///
/// Engines report a parent in their own namespace (`s-e2e-main`), while the
/// row itself goes out under the canonical `engine:id` key (`dsh:s-e2e-main`).
/// Phones match a child against the open conversation by exact id, so sending
/// the raw parent hid a delegated child's subagents chip. Normalizing here also
/// keeps iOS and Android on one contract: already-canonical values are left
/// untouched, so a future engine can report a cross-engine parent verbatim.
fn canonical_parent_id(engine: EngineId, parent: &str) -> String {
    let (prefix, rest) = match parent.split_once(':') {
        Some((prefix, rest)) => (prefix, rest),
        None => return format!("{}:{parent}", engine.as_str()),
    };
    if !rest.is_empty() && EngineId::parse(prefix).is_some() {
        parent.to_string()
    } else {
        format!("{}:{parent}", engine.as_str())
    }
}

fn session_row(
    session: &Session,
    activity: &[crate::activity::Row],
    content_revision: Option<String>,
    provenance: Option<agi_protocol::DelegationProvenance>,
) -> SessionRow {
    SessionRow {
        session_id: session.key.to_string(),
        updated_at: session.updated_at,
        turn_started_at: activity
            .iter()
            .find(|row| row.session_id == session.key.to_string())
            .map(|row| row.running_since),
        running: session.running,
        blank: session.title.is_none() && session.turns == 0,
        agent_available: true,
        cwd: session.cwd.clone(),
        parent_session_id: session
            .parent
            .as_deref()
            .map(|parent| canonical_parent_id(session.key.engine, parent)),
        origin: session.origin.clone(),
        engine: session.key.engine.as_str().to_string(),
        source: session.source.clone(),
        title: session.title.clone(),
        model: session.model.clone(),
        context: session.context.map(|pressure| SessionRowContext {
            window: pressure.window,
            pressure_tokens: pressure.used,
            percent: pressure.percent.round().clamp(0.0, 100.0) as u64,
        }),
        content_revision,
        provenance,
    }
}

fn attach_narrative(result: &mut Value, core: &Core, key: &SessionKey) {
    let snapshot = core.narrative_snapshot(key);
    result["narratives"] = serde_json::to_value(&snapshot.segments).unwrap_or_else(|_| json!([]));
    if let Some(provenance) = snapshot.provenance {
        if let Ok(value) = serde_json::to_value(provenance) {
            result["provenance"] = value;
        }
    }
}

/// One phone-facing workspace row, including DSH's membership ids.
fn workspace_row(engine: EngineId, index: usize, space: agi_protocol::domain::Workspace) -> Value {
    let local = if space.id.is_empty() {
        index.to_string()
    } else {
        space.id.clone()
    };
    let title = space
        .name
        .filter(|name| !name.is_empty())
        .or_else(|| {
            space
                .path
                .rsplit('/')
                .find(|part| !part.is_empty())
                .map(str::to_string)
        })
        .unwrap_or_else(|| space.path.clone());
    let mut row = json!({
        "workspaceId": format!("{}:{local}", engine.as_str()),
        "path": space.path,
        "title": title,
        "engine": engine.as_str(),
    });
    if let Some(ids) = membership(engine, space.session_ids) {
        row["sessionIds"] = json!(ids);
    }
    row
}

/// Membership spelled the way the session list spells ids.
///
/// The registry stores bare `session-…` ids; every id this host sends the phone
/// carries its engine prefix. A workspace list that skipped the prefix made the
/// phone's set intersection empty, so every session was drawn as unassigned.
fn membership(engine: EngineId, ids: Option<Vec<String>>) -> Option<Vec<String>> {
    let ids = ids?;
    let prefix = format!("{}:", engine.as_str());
    Some(
        ids.into_iter()
            .map(|session| {
                if session.starts_with(&prefix) {
                    session
                } else {
                    format!("{prefix}{session}")
                }
            })
            .collect(),
    )
}

/// The error frame for one refused upload call.
fn upload_error(id: Option<String>, error: crate::uploads::UploadError) -> ServerFrame {
    let code = match error.code {
        "UPLOAD_UNKNOWN" => ErrorCode::UploadUnknown,
        "UPLOAD_BAD_CHUNK" => ErrorCode::UploadBadChunk,
        "UPLOAD_TOO_LARGE" | "UPLOAD_LIMITED" => ErrorCode::UploadTooLarge,
        "UPLOAD_INCOMPLETE" => ErrorCode::UploadIncomplete,
        "ATTACHMENT_UNKNOWN" => ErrorCode::AttachmentUnknown,
        "ATTACHMENT_TOO_LARGE" => ErrorCode::AttachmentTooLarge,
        "ATTACHMENT_UNSUPPORTED" => ErrorCode::AttachmentUnsupported,
        "ATTACHMENT_FAILED" | "UPLOAD_FAILED" => ErrorCode::AttachmentFailed,
        _ => ErrorCode::MalformedFrame,
    };
    ServerFrame::error(id, code, error.message)
}

/// Open the staging area beside the device roster.
fn upload_store() -> crate::uploads::UploadStore {
    let root = crate::store::default_store_path()
        .parent()
        .map(|home| home.join("uploads"))
        .unwrap_or_else(|| std::env::temp_dir().join("agi-mizar-uploads"));
    crate::uploads::UploadStore::open(root).unwrap_or_else(|_| {
        crate::uploads::UploadStore::open(std::env::temp_dir().join("agi-mizar-uploads"))
            .expect("the staging area has to exist somewhere")
    })
}

/// The provider's own top-up page, and the only one this host will name.
const OFFICIAL_TOP_UP: &str = "https://platform.deepseek.com/top_up";

/// Whether a string is a monetary amount the app will also accept.
///
/// The grammar is the app's own — `-?digits[.digits]` or `-.digits`, with an
/// optional exponent — because a value this side calls money and the app
/// refuses becomes a failed balance card rather than an unavailable one. In
/// particular `+1` and a padded `" 1 "` are not amounts.
fn is_money(text: &str) -> bool {
    let bytes = text.as_bytes();
    if bytes.is_empty() || bytes.len() > 256 {
        return false;
    }
    let mut index = 0;
    if bytes[index] == b'-' {
        index += 1;
    }
    let integer_start = index;
    while index < bytes.len() && bytes[index].is_ascii_digit() {
        index += 1;
    }
    let integer_digits = index - integer_start;

    let mut fractional_digits = 0;
    if index < bytes.len() && bytes[index] == b'.' {
        index += 1;
        let fraction_start = index;
        while index < bytes.len() && bytes[index].is_ascii_digit() {
            index += 1;
        }
        fractional_digits = index - fraction_start;
    }
    if integer_digits == 0 && fractional_digits == 0 {
        return false;
    }

    if index < bytes.len() && (bytes[index] == b'e' || bytes[index] == b'E') {
        index += 1;
        if index < bytes.len() && (bytes[index] == b'+' || bytes[index] == b'-') {
            index += 1;
        }
        let exponent_start = index;
        while index < bytes.len() && bytes[index].is_ascii_digit() {
            index += 1;
        }
        if index == exponent_start {
            return false;
        }
    }
    index == bytes.len()
}

/// The wallets in the shape the app decodes, or `None` when the provider sent
/// something the app must not draw.
///
/// The rules are the plugin's: only the two currencies the build knows, no
/// duplicates, at least one paid wallet, and amounts short enough and numeric
/// enough to be money rather than prose.
fn wallet_rows(wallets: &[Wallet], required: bool) -> Option<Vec<Value>> {
    if required && wallets.is_empty() {
        return None;
    }
    let mut seen: Vec<&str> = Vec::new();
    let mut rows = Vec::new();
    for wallet in wallets {
        if !matches!(wallet.currency.as_str(), "CNY" | "USD") {
            return None;
        }
        if seen.contains(&wallet.currency.as_str()) {
            return None;
        }
        let amount = wallet.amount.as_str();
        if !is_money(amount) {
            return None;
        }
        seen.push(wallet.currency.as_str());
        rows.push(json!({ "currency": wallet.currency, "balance": amount }));
    }
    Some(rows)
}

/// `GET /mizar/v1/hello` — unauthenticated, reveals identity only.
/// What a peer is allowed to learn before it has authenticated.
///
/// A disabled host reports the switch, not the catalogue: the workspace paths
/// are the operator's projects, and `hello` is unauthenticated.
fn remote_view(prefs: &agi_core::RemotePrefs) -> Value {
    if !prefs.enabled {
        return json!({
            "enabled": false,
            "allowLan": false,
            "allowWan": false,
            "allowAllWorkspaces": false,
            "workspaces": [],
        });
    }
    json!({
        "enabled": true,
        "allowLan": prefs.allow_lan,
        "allowWan": prefs.allow_wan,
        "allowAllWorkspaces": prefs.allow_all_workspaces,
        "workspaces": if prefs.allow_all_workspaces { Vec::<String>::new() } else { prefs.workspaces.clone() },
    })
}

async fn hello(
    State(server): State<Arc<MizarServer>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
) -> Response {
    tracing::info!("mizar: hello from {peer}");
    // Which agents this computer serves. Asked before a token exists, because
    // the choice is made before pairing: a phone that has just scanned a code
    // should be able to ask "which agent?" without opening a socket first, and
    // one that paired long ago can ask the same question while the computer is
    // reachable but its token is not being used yet.
    let engines: Vec<Value> = EngineId::all()
        .into_iter()
        .filter_map(|engine_id| {
            server.core.engine(engine_id)?;
            let status = server.core.status_of(engine_id)?;
            Some(json!({
                "id": engine_id.as_str(),
                "label": engine_id.label(),
                "connected": status.connected,
                "engaged": status.engaged,
                "available": status.available,
                "configured": status.configured,
                "detail": status.detail,
            }))
        })
        .collect();
    Json(json!({
        "hostId": server.store.host_id(),
        "hostName": server.store.host_name(),
        "home": server.home,
        "protocolVersion": PROTOCOL_VERSION,
        // The app's identity probe decodes these two, and a host that omits
        // them reads as unreachable to its route planner.
        "pairingOpen": server.code().is_some(),
        "paired": !server.store.devices().is_empty(),
        "engines": engines,
        "remote": remote_view(&server.core.remote_prefs()),
    }))
    .into_response()
}

/// The relay address a pairing URI should carry, if any.
///
/// `attached` is the origin the tunnel client is on and `room` what the relay
/// assigned. Official installs take that answer as given (it is a public relay
/// both sides know). A self-hosted install uses the origin the operator stored,
/// so a stale attached client cannot put the official relay in its own QR.
fn pairing_relay_base(
    server: &agi_core::ServerPrefs,
    attached: &str,
    room: Option<&str>,
) -> Option<String> {
    let room = room?;
    if room.is_empty() {
        return None;
    }
    let base = if server.is_self_hosted() {
        let origin = server.origin_trimmed();
        if origin.is_empty() {
            return None;
        }
        origin
    } else {
        attached.trim_end_matches('/')
    };
    if base.is_empty() {
        return None;
    }
    Some(format!("{base}/r/{room}"))
}

/// The longest device id a peer may claim in its pairing request.
const PEER_DEVICE_ID_MAX: usize = 64;

/// The device id a peer's token marker will carry.
///
/// Only a request that said `peer: true` reaches this, and it takes the id the
/// caller typed — sanitised — so the marker is this machine's identity for that
/// caller rather than something the caller spelled to look like somebody else.
/// Anything outside `[A-Za-z0-9._-]{1,64}` becomes a fresh random id: the
/// pairing still succeeds, but nobody can choose to impersonate another peer.
fn sanitize_peer_device_id(raw: Option<&str>) -> String {
    let candidate = raw.map(str::trim).unwrap_or_default();
    let acceptable = !candidate.is_empty()
        && candidate.len() <= PEER_DEVICE_ID_MAX
        && candidate.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-')
        });
    if acceptable {
        candidate.to_string()
    } else {
        uuid::Uuid::new_v4().to_string()
    }
}

/// The marker a self-hosted peer token carries.
///
/// `peer:selfhost:<caller device id>:dsh`. The relay's peer identity parser
/// (`peer_identity_of_marker`) keeps `peer:selfhost:<id>`, which is what confines
/// the connection to the sessions it created.
fn self_hosted_peer_marker(device_id: &str) -> String {
    format!("peer:selfhost:{device_id}:dsh")
}

/// The `model` a pairing request should record.
///
/// A peer's marker is built here from `peer: true` and the caller's `deviceId`;
/// a `deviceModel` the caller sent is ignored for peers, so a request cannot
/// hand itself somebody else's marker. Every other request keeps the old
/// behaviour exactly: whatever `deviceModel` it sent.
fn pairing_model(
    peer: bool,
    device_id: Option<&str>,
    device_model: Option<&str>,
) -> Option<String> {
    if peer {
        return Some(self_hosted_peer_marker(&sanitize_peer_device_id(device_id)));
    }
    device_model.map(str::to_string)
}

/// `POST /mizar/v1/pair` — a code for a token, once.
async fn pair(
    State(server): State<Arc<MizarServer>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Json(body): Json<Value>,
) -> Response {
    tracing::info!("mizar: a phone at {peer} is trying to pair");
    let version = body
        .get("protocolVersion")
        .and_then(Value::as_u64)
        .unwrap_or(PROTOCOL_VERSION as u64);
    if version != PROTOCOL_VERSION as u64 {
        return frame_response(ServerFrame::error(
            None,
            ErrorCode::ProtocolVersionMismatch,
            format!("this host speaks protocol {PROTOCOL_VERSION}"),
        ));
    }

    if !server.allow_attempt() {
        return frame_response(ServerFrame::error(
            None,
            ErrorCode::RateLimited,
            "too many pairing attempts; wait a minute",
        ));
    }

    let Some(supplied) = body.get("code").and_then(Value::as_str) else {
        return frame_response(ServerFrame::error(
            None,
            ErrorCode::PairingCodeInvalid,
            "no code supplied",
        ));
    };
    let Some(canonical) = pairing::normalise(supplied) else {
        return frame_response(ServerFrame::error(
            None,
            ErrorCode::PairingCodeInvalid,
            "that is not a pairing code",
        ));
    };

    let accepted = {
        let mut slot = server.code();
        match slot.as_ref() {
            None => Err(ErrorCode::PairingCodeUnknown),
            Some(active) if !pairing::constant_time_eq(&active.code.canonical, &canonical) => {
                Err(ErrorCode::PairingCodeUnknown)
            }
            Some(active) if pairing::now_ms() > active.code.expires_at => {
                // Expired codes are cleared: keeping them alive would let a
                // retry succeed after the operator has been told to reissue.
                *slot = None;
                Err(ErrorCode::PairingCodeExpired)
            }
            Some(_) => {
                // Single use: consuming it here means two phones racing for the
                // same code cannot both win.
                *slot = None;
                Ok(())
            }
        }
    };

    if let Err(code) = accepted {
        tracing::warn!("mizar: pairing refused for {peer} — {code:?}");
        return frame_response(ServerFrame::error(None, code, code_message(code)));
    }

    // A computer asking for a peer token says so; anything else is a phone and
    // keeps the old shape byte for byte. The flag is honoured only on a
    // self-hosted install: an official relay has a paid gate in front of peer
    // tokens, and a code typed on the LAN must not be able to bypass it.
    let peer = body.get("peer").and_then(Value::as_bool).unwrap_or(false)
        && !server.core.accounts_enabled();
    let name = body
        .get("deviceName")
        .and_then(Value::as_str)
        .unwrap_or(if peer { "Computer" } else { "Phone" });
    let model = pairing_model(
        peer,
        body.get("deviceId").and_then(Value::as_str),
        body.get("deviceModel").and_then(Value::as_str),
    );

    match server.store.issue(name, model) {
        Ok(issued) => {
            tracing::info!("mizar: paired {} from {peer}", issued.device.name);
            Json(json!({
                "deviceToken": issued.token,
                "deviceId": issued.device.id,
                "hostId": server.store.host_id(),
                "hostName": server.store.host_name(),
                "protocolVersion": PROTOCOL_VERSION,
            }))
            .into_response()
        }
        Err(error) => frame_response(ServerFrame::error(
            None,
            ErrorCode::Internal,
            format!("could not record the device: {error}"),
        )),
    }
}

/// The message that goes with a pairing failure code.
fn code_message(code: ErrorCode) -> &'static str {
    match code {
        ErrorCode::PairingCodeUnknown => "that code is not the one this computer is showing",
        ErrorCode::PairingCodeExpired => "that code has expired; ask the computer for a new one",
        _ => "that code cannot be used",
    }
}

/// `GET /mizar/v1/ws` — the phone's socket.
async fn upgrade(
    State(server): State<Arc<MizarServer>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    ws: WebSocketUpgrade,
) -> Response {
    tracing::info!("mizar: a socket is being opened by {peer}");
    ws.on_upgrade(move |socket| serve_socket(server, peer, socket))
}

/// One connection's two halves, whatever is carrying them.
///
/// A phone reaches this server over a WebSocket — on the LAN, or bridged through
/// the relay's room — or over a punched UDP path. The frames are identical, so
/// everything below the transport is written against this pair of channels and
/// never against axum's `WebSocket`.
struct Peer {
    inbound: tokio::sync::mpsc::Receiver<String>,
    outbound: tokio::sync::mpsc::Sender<Vec<u8>>,
}

/// `GET /mizar-net/signal` — where a punch begins.
///
/// The phone announces itself with its endpoint key, its candidates and the
/// device token the Mizar handshake uses. This host stays silent until the token
/// verifies: the endpoint sits on the machine's whole network, and a stranger
/// must not be told where this computer is.
async fn signal(
    State(server): State<Arc<MizarServer>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    ws: WebSocketUpgrade,
) -> Response {
    ws.on_upgrade(move |socket| serve_signal(server, peer, socket))
}

/// The signaling conversation, once the socket is upgraded.
/// The addresses in a phone's signaling hello that this engine can send to.
///
/// The relay kind is skipped: it is a URL, and the engine only punches over the
/// same UDP socket the candidates belong to. Host and server-reflexive
/// addresses are the two that matter. A malformed candidate is dropped rather
/// than failing the hello -- an old or partially understood app must still be
/// able to announce the addresses it does have.
fn phone_candidates(value: &Value) -> Vec<std::net::SocketAddr> {
    let mut out: Vec<std::net::SocketAddr> = Vec::new();
    let Some(candidates) = value.get("candidates").and_then(Value::as_array) else {
        return out;
    };
    for candidate in candidates {
        let kind = candidate.get("kind").and_then(Value::as_str).unwrap_or("");
        if kind == "relay" {
            continue;
        }
        let Some(address) = candidate.get("address").and_then(Value::as_str) else {
            continue;
        };
        let Some(port) = candidate.get("port").and_then(Value::as_u64) else {
            continue;
        };
        let Ok(port) = u16::try_from(port) else {
            continue;
        };
        let text = if address.contains(':') {
            format!("[{address}]:{port}")
        } else {
            format!("{address}:{port}")
        };
        let Ok(address) = text.parse::<std::net::SocketAddr>() else {
            continue;
        };
        if !is_routable_punch_address(address) {
            continue;
        }
        if !out.contains(&address) {
            out.push(address);
        }
        if out.len() >= 8 {
            break;
        }
    }
    out
}

/// Whether a candidate is worth sending a punch to.
///
/// Loopback and the IPv4/IPv6 link-local ranges are the phone's own interfaces
/// (AWDL, a stale self-assigned address). A datagram to one of those either
/// never leaves the machine or lands on a peer-to-peer link that is not the
/// network path being tested; the reflexive candidate is the one that carries
/// the conversation across a NAT.
fn is_routable_punch_address(address: std::net::SocketAddr) -> bool {
    match address.ip() {
        std::net::IpAddr::V4(v4) => {
            !v4.is_loopback() && !v4.is_unspecified() && !v4.is_link_local()
        }
        std::net::IpAddr::V6(v6) => {
            !v6.is_loopback() && !v6.is_unspecified() && !v6.is_unicast_link_local()
        }
    }
}

async fn serve_signal(server: Arc<MizarServer>, peer: SocketAddr, mut socket: WebSocket) {
    let Some(endpoint_id) = server.net_endpoint_id() else {
        // A host with no direct path has nothing to say. Closing is the honest
        // answer: the phone falls back to the route it already had.
        let _ = socket.send(Message::Close(None)).await;
        return;
    };

    // The first frame must be the phone's hello, and it must carry a token this
    // host issued.
    let Some(Ok(Message::Text(first))) = socket.recv().await else {
        return;
    };
    let Ok(value) = serde_json::from_str::<Value>(&first) else {
        tracing::debug!("p2p: a signal channel from {peer} sent something that is not JSON");
        return;
    };
    if value.get("type").and_then(Value::as_str) != Some("hello") {
        tracing::debug!("p2p: a signal channel from {peer} did not start with a hello");
        return;
    }
    let Some(token) = value.get("token").and_then(Value::as_str) else {
        tracing::debug!("p2p: a signal channel from {peer} carried no device token");
        return;
    };
    let Some(device) = server.store.authenticate(token) else {
        tracing::warn!(
            "p2p: a signal channel from {peer} presented a token this host does not know"
        );
        return;
    };
    if device.access != DeviceAccess::Full {
        tracing::warn!("p2p: a read-only token attempted to open the signal channel");
        return;
    }
    let phone_endpoint = value
        .get("endpointId")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let phone_candidate_count = value
        .get("candidates")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    tracing::info!(
        "p2p: signal hello from {peer} · {phone_candidate_count} candidate(s) · {}…",
        &phone_endpoint[..phone_endpoint.len().min(8)]
    );
    let reachable = phone_candidates(&value);
    if !phone_endpoint.is_empty() && !reachable.is_empty() {
        server.punch_to(phone_endpoint, reachable);
    }

    let answer = json!({
        "v": 1,
        "type": "hello",
        "endpointId": endpoint_id,
        "candidates": server.net_candidates(),
    });
    if socket
        .send(Message::Text(answer.to_string()))
        .await
        .is_err()
    {
        return;
    }
    tracing::info!("p2p: signaled {peer}");

    // Keep the channel open. A phone that changed networks re-announces itself
    // on the same socket rather than opening a second one.
    while let Some(Ok(message)) = socket.recv().await {
        let Message::Text(text) = message else {
            if matches!(message, Message::Close(_)) {
                break;
            }
            continue;
        };
        let Ok(value) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        match value.get("type").and_then(Value::as_str) {
            Some("hello") => {
                let phone_endpoint = value
                    .get("endpointId")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let reachable = phone_candidates(&value);
                if !phone_endpoint.is_empty() && !reachable.is_empty() {
                    server.punch_to(phone_endpoint, reachable);
                }
                let answer = json!({
                    "v": 1,
                    "type": "hello",
                    "endpointId": server.net_endpoint_id(),
                    "candidates": server.net_candidates(),
                });
                if socket
                    .send(Message::Text(answer.to_string()))
                    .await
                    .is_err()
                {
                    break;
                }
            }
            Some("bye") => break,
            // Candidates from the phone are not used by an acceptor: the punch
            // is answered at the datagram's source, which is the address that
            // actually works.
            _ => {}
        }
    }
}

/// Run one phone connection over a WebSocket.
///
/// The socket is adapted to a [`Peer`] by two small tasks — one reading text in,
/// one writing frames out — and everything that matters happens in
/// [`serve_peer`]. The two kinds of frame are told apart by their first byte: a
/// state-channel frame starts with `0x53` ('S'), and every JSON frame starts
/// with `{`.
async fn serve_socket(server: Arc<MizarServer>, peer: SocketAddr, socket: WebSocket) {
    let (mut sink, mut stream) = socket.split();
    let (text_tx, text_rx) = tokio::sync::mpsc::channel::<String>(64);
    let (bytes_tx, mut bytes_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);

    let reader = tokio::spawn(async move {
        'reading: while let Some(message) = stream.next().await {
            match message {
                Ok(Message::Text(text)) => {
                    if text_tx.send(text).await.is_err() {
                        break 'reading;
                    }
                }
                Ok(Message::Close(_)) | Err(_) => break 'reading,
                // Binary from a phone is the on-device kernel's dialect, not this
                // socket's, and a ping is answered by the HTTP layer.
                _ => {}
            }
        }
    });
    let writer = tokio::spawn(async move {
        while let Some(bytes) = bytes_rx.recv().await {
            let message = if bytes.first() == Some(&agi_protocol::state_frame::MAGIC) {
                Message::Binary(bytes)
            } else {
                match String::from_utf8(bytes) {
                    Ok(text) => Message::Text(text),
                    // A frame that is not UTF-8 is not JSON and not a state
                    // frame; nothing downstream could read it.
                    Err(_) => continue,
                }
            };
            if sink.send(message).await.is_err() {
                break;
            }
        }
    });

    serve_peer(
        server,
        peer.to_string(),
        Peer {
            inbound: text_rx,
            outbound: bytes_tx,
        },
    )
    .await;
    reader.abort();
    let _ = writer.await;
}

/// Run one phone connection over a punched UDP path.
///
/// The phone sends bare Mizar frames on this path — no HTTP upgrade, no WebSocket
/// framing — so the only thing it shares with the socket path is what is below
/// them: the same handshake, the same methods, the same event forwarders.
async fn serve_punched(server: Arc<MizarServer>, stream: crate::net::engine::Stream) {
    let description = format!("p2p {}", stream.describe());
    let (sender, mut receiver) = stream.split();
    let (text_tx, text_rx) = tokio::sync::mpsc::channel::<String>(64);
    let (bytes_tx, mut bytes_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);

    let reader = tokio::spawn(async move {
        while let Some(message) = receiver.receive().await {
            match String::from_utf8(message) {
                Ok(text) => {
                    if text_tx.send(text).await.is_err() {
                        break;
                    }
                }
                Err(_) => tracing::debug!("mizar: a direct-path message was not UTF-8"),
            }
        }
    });
    let writer = tokio::spawn(async move {
        while let Some(bytes) = bytes_rx.recv().await {
            if sender.send(bytes).await.is_err() {
                break;
            }
        }
    });

    serve_peer(
        server,
        description,
        Peer {
            inbound: text_rx,
            outbound: bytes_tx,
        },
    )
    .await;
    reader.abort();
    let _ = writer.await;
}

/// Run one phone connection.
///
/// The handshake, the state channel, the interaction forwarder and the method
/// loop are all here, and all of them are transport-agnostic. The only thing a
/// caller supplies is a [`Peer`]: text frames in, frame bytes out.
/// The device id behind a peer token, from its `peer:<account>:<device>:<engine>`
/// marker. Phone tokens have no peer identity and are not covered by the
/// remote-device blocklist.
fn peer_device_id(device: &crate::store::Device) -> Option<String> {
    let marker = device.model.as_deref()?;
    let identity = crate::relay::peer_identity_of_marker(marker)?;
    identity.rsplit(':').next().map(str::to_string)
}

async fn serve_peer(server: Arc<MizarServer>, peer: String, connection: Peer) {
    let Peer {
        mut inbound,
        outbound: out,
    } = connection;

    // Subscribed before the handshake, not after it: a revocation that lands
    // between `authenticate` and the method loop must still close this socket,
    // and a receiver that existed first cannot miss it.
    let mut device_revoked = server.revoked.subscribe();

    // The handshake is the only frame allowed to be unauthenticated.
    // Bounded: a LAN client (this path has no relay deadline) that opens a
    // socket and says nothing would otherwise hold a connection -- and the
    // pairing rate limiter behind it -- for as long as it likes.
    let first = match tokio::time::timeout(Duration::from_secs(20), inbound.recv()).await {
        Ok(Some(first)) => first,
        Ok(None) | Err(_) => {
            tracing::warn!("mizar: {peer} connected and sent no hello");
            return;
        }
    };
    let Some(frame) = ClientFrame::parse(&first) else {
        tracing::warn!("mizar: {peer} opened a connection with a frame that is not JSON");
        let _ = send(
            &out,
            ServerFrame::error(
                None,
                ErrorCode::MalformedFrame,
                "the first frame must be a hello",
            ),
        )
        .await;
        return;
    };
    let Some(hello) = frame.hello() else {
        tracing::warn!("mizar: {peer} did not start with hello");
        let _ = send(
            &out,
            ServerFrame::error(None, ErrorCode::Unauthenticated, "send hello first"),
        )
        .await;
        return;
    };
    let Some(device) = server.store.authenticate(&hello.token) else {
        tracing::warn!("mizar: {peer} presented a token this host does not know");
        let _ = send(
            &out,
            ServerFrame::error(
                None,
                ErrorCode::DeviceRevoked,
                "this device is not paired, or was revoked",
            ),
        )
        .await;
        return;
    };

    if device.access == DeviceAccess::BootstrapRead {
        if let Some(reason) = server.account_mismatch(hello.account_id.as_deref()) {
            let _ = send(
                &out,
                ServerFrame::error(None, ErrorCode::Unauthenticated, reason),
            )
            .await;
            return;
        }
        apply_hello_locale(&server.core, hello.locale.as_deref());
        let _bootstrap_read = BootstrapReadSocket {
            store: Arc::clone(&server.store),
            device: device.id.clone(),
        };
        let _ = send(
            &out,
            ServerFrame::welcome(WelcomeInput {
                host_id: server.store.host_id(),
                host_name: server.store.host_name(),
                home: server.home.clone(),
                device_id: device.id.clone(),
            }),
        )
        .await;
        let scope = MizarServer::connection_scope(&device, Some(&hello));
        while let Some(text) = inbound.recv().await {
            let Some(current) = server.store.lookup(&hello.token) else {
                let _ = send(
                    &out,
                    ServerFrame::error(
                        None,
                        ErrorCode::DeviceRevoked,
                        "the read-only bootstrap token expired",
                    ),
                )
                .await;
                return;
            };
            if current.access != DeviceAccess::BootstrapRead || current.expires_at.is_none() {
                let _ = send(
                    &out,
                    ServerFrame::error(
                        None,
                        ErrorCode::Unauthenticated,
                        "the read-only bootstrap token is no longer valid",
                    ),
                )
                .await;
                return;
            }
            let Some(frame) = ClientFrame::parse(&text) else {
                continue;
            };
            if frame.kind == "hello" {
                continue;
            }
            if !bootstrap_read_method_allowed(&device, &frame.kind) {
                let _ = send(
                    &out,
                    ServerFrame::error(
                        frame.id.clone(),
                        ErrorCode::Unauthenticated,
                        "this token is limited to read-only onboarding methods",
                    ),
                )
                .await;
                return;
            }
            let answer = server.call(&device, scope, &frame).await;
            if send(&out, answer).await.is_err() {
                return;
            }
        }
        return;
    }

    // The offline mailbox is opt-in from the phone's side. A phone that names
    // `stash.v1` gets a pull credential derived from the token it just proved;
    // a phone that does not gets none, so the host never PUTs a bundle that
    // client could not read. The token itself is still in scope here and is
    // never written down -- only this digest is.
    if hello
        .capabilities
        .iter()
        .any(|capability| capability == crate::stash::CAPABILITY)
    {
        if let Some((_, room)) = server.relay_place() {
            let cred = crate::stash::derive_cred(&crate::store::hash_token(&hello.token), &room);
            if let Err(error) = server.store.set_stash_cred(&device.id, Some(cred)) {
                tracing::warn!("mizar: could not record the stash credential: {error}");
            }
        }
    } else if let Err(error) = server.store.set_stash_cred(&device.id, None) {
        tracing::warn!("mizar: could not clear the stash credential: {error}");
    }

    if peer_device_id(&device).is_some_and(|id| server.core.peer_is_blocked(&id)) {
        tracing::warn!("mizar: {peer} is blocked on this computer");
        let _ = send(
            &out,
            ServerFrame::error(
                None,
                ErrorCode::Unauthenticated,
                "this device is blocked on this computer",
            ),
        )
        .await;
        return;
    }

    // A self-hosted relay has no paid gate in front of its rooms, so the host
    // is where "this computer does not accept remote agents" is enforced for a
    // peer token. Official installs are untouched: their relay already refuses
    // an unpermitted peer, and this adds no second opinion.
    if MizarServer::peer_key(&device).is_some()
        && !server.core.accounts_enabled()
        && !server.core.remote_prefs().enabled
    {
        tracing::warn!(
            "mizar: {peer} presented a peer token, but remote agents are off on this computer"
        );
        let _ = send(
            &out,
            ServerFrame::error(
                None,
                ErrorCode::Unauthenticated,
                "this computer does not accept remote agents; turn it on in Settings → Remote Agent",
            ),
        )
        .await;
        return;
    }

    tracing::info!(
        "mizar: {} connected from {peer} ({})",
        device.name,
        hello.app_version.as_deref().unwrap_or("unknown version")
    );
    // Remember the hardware for the roster. The provisioning marker in `model`
    // cannot be overwritten, and without this the list had no way to tell an
    // iPhone from an iPad -- or to name a "Phone" record minted by a relay that
    // did not know the name.
    if let Some(hardware) = hello.device_model.as_deref() {
        if let Err(error) = server.store.describe(&device.id, hardware) {
            tracing::warn!("mizar: could not record the device model: {error}");
        }
    }

    // A different account is a different operator. Refused before the welcome,
    // so nothing about this computer's sessions reaches the phone.
    if let Some(reason) = server.account_mismatch(hello.account_id.as_deref()) {
        tracing::warn!("mizar: {peer} was refused — {reason}");
        let _ = send(
            &out,
            ServerFrame::error(None, ErrorCode::Unauthenticated, reason),
        )
        .await;
        return;
    }

    apply_hello_locale(&server.core, hello.locale.as_deref());

    // Held until this function returns, which is when the connection is done.
    let _live = LiveSocket::open(Arc::clone(&server), device.id.clone());

    let _ = send(
        &out,
        ServerFrame::welcome(WelcomeInput {
            host_id: server.store.host_id(),
            host_name: server.store.host_name(),
            home: server.home.clone(),
            device_id: device.id.clone(),
        }),
    )
    .await;

    // The agent this connection is bound to, from the token or from the hello
    // that opened it. Every per-agent answer below is filtered by it.
    let scope = MizarServer::connection_scope(&device, Some(&hello));

    // The phone's live session stream. Binary state frames used to ride this
    // socket; the phone now follows `narrative.update` and `narrative.answer`,
    // still limited to the agent this connection asked for and to the sessions
    // a peer is allowed to see. The desktop window keeps its own `ApiEvent`
    // socket, so a narrative frame never lands there.
    let narrative_task = {
        let out = out.clone();
        let state_server = Arc::clone(&server);
        let state_device = device.clone();
        let mut narratives = server.core.subscribe_narrative();
        tokio::spawn(async move {
            loop {
                match narratives.recv().await {
                    Ok(event) => {
                        let (session_id, frame) = match event {
                            agi_layout::NarrativeEvent::Update(update) => {
                                let session_id = update.session_id.clone();
                                let Ok(data) = serde_json::to_value(&*update) else {
                                    continue;
                                };
                                (session_id, ServerFrame::event("narrative.update", data))
                            }
                            agi_layout::NarrativeEvent::Answer(answer) => {
                                let session_id = answer.session_id.clone();
                                let Ok(data) = serde_json::to_value(&answer) else {
                                    continue;
                                };
                                (session_id, ServerFrame::event("narrative.answer", data))
                            }
                        };
                        let Ok(session) = session_id.parse::<SessionKey>() else {
                            continue;
                        };
                        if scope.is_some_and(|engine| session.engine != engine)
                            || !state_server.peer_owns(&state_device, &session)
                        {
                            continue;
                        }
                        if send(&out, frame).await.is_err() {
                            return;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => return,
                }
            }
        })
    };

    // Interaction notifications, so an approval reaches the phone without a poll.
    let mut events = server.core.subscribe();
    let forwarder = {
        let out = out.clone();
        let forward_server = Arc::clone(&server);
        let forward_device = device.clone();
        tokio::spawn(async move {
            let mut wakes = WakeCoalescer::default();
            loop {
                let due = wakes.next_due();
                tokio::select! {
                    event = events.recv() => {
                        match event {
                            Ok(event) => {
                                // The session list is a live surface too. Without this
                                // a session started on the desktop only reached the
                                // phone on the next manual refresh: the phone's poll is
                                // about a running turn, and a new row is not one.
                                let changed = match &event {
                                    agi_protocol::api::ApiEvent::SessionUpdated { session } => {
                                        let key = &session.key;
                                        (MizarServer::in_scope(scope, key)
                                            && forward_server.peer_owns(&forward_device, key))
                                        .then_some((key.clone(), Some(session.running)))
                                    }
                                    agi_protocol::api::ApiEvent::SessionRemoved { session } => {
                                        (MizarServer::in_scope(scope, session)
                                            && forward_server.peer_owns(&forward_device, session))
                                        .then_some((session.clone(), None))
                                    }
                                    agi_protocol::api::ApiEvent::RecordAppended { session, record } => {
                                        session_wake_from_record(
                                            scope,
                                            forward_server.peer_owns(&forward_device, session),
                                            session,
                                            record,
                                            forward_server.session_is_running(session),
                                        )
                                        .map(|wake| (session.clone(), Some(wake.running)))
                                    }
                                    _ => None,
                                };
                                if let Some((key, running)) = changed {
                                    match running {
                                        Some(running) => {
                                            let immediate = match &event {
                                                agi_protocol::api::ApiEvent::RecordAppended { record, .. } => {
                                                    record_wakes_immediately(record.kind)
                                                }
                                                _ => true,
                                            };
                                            let wake = SessionWake {
                                                session_id: key.to_string(),
                                                running,
                                                immediate,
                                            };
                                            if !dispatch_wake(&mut wakes, &out, wake).await {
                                                return;
                                            }
                                        }
                                        None => {
                                            let session_id = key.to_string();
                                            wakes.forget(&session_id);
                                            let data = json!({
                                                "sessionId": session_id,
                                                "removed": true,
                                            });
                                            if send(&out, ServerFrame::event("session.changed", data))
                                                .await
                                                .is_err()
                                            {
                                                return;
                                            }
                                        }
                                    }
                                    continue;
                                }
                                if !interaction_in_scope(&forward_server, &forward_device, &event, scope) {
                                    continue;
                                }
                                if let Some(frame) = interaction_event(&event) {
                                    if send(&out, frame).await.is_err() {
                                        return;
                                    }
                                }
                            }
                            Err(broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(_) => return,
                        }
                    }
                    _ = sleep_until_wake(due), if due.is_some() => {
                        for (session_id, running) in wakes.take_due(Instant::now()) {
                            let data = json!({
                                "sessionId": session_id,
                                "running": running,
                            });
                            if send(&out, ServerFrame::event("session.changed", data))
                                .await
                                .is_err()
                            {
                                return;
                            }
                        }
                    }
                }
            }
        })
    };

    // Host notices: today the only one is the tunnel moving, and a phone that is
    // not told would keep dialling the old relay until something failed.
    let mut notices = server.notices.subscribe();
    let notifier = {
        let out = out.clone();
        tokio::spawn(async move {
            loop {
                match notices.recv().await {
                    Ok(data) => {
                        if send(&out, ServerFrame::event("relay.changed", data))
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => return,
                }
            }
        })
    };

    let mut prefs_changed = server.core.subscribe_remote_prefs();
    loop {
        let text = tokio::select! {
            text = inbound.recv() => match text {
                Some(text) => text,
                None => break,
            },
            changed = prefs_changed.recv() => {
                // A policy change wakes an idle connection; blocking must not
                // wait for the peer's next frame.
                if changed.is_ok()
                    && peer_device_id(&device)
                        .is_some_and(|id| server.core.peer_is_blocked(&id))
                {
                    tracing::warn!("mizar: {} became blocked; closing the socket", device.name);
                    let _ = send(
                        &out,
                        ServerFrame::error(
                            None,
                            ErrorCode::Unauthenticated,
                            "this device is blocked on this computer",
                        ),
                    )
                    .await;
                    break;
                }
                continue;
            }
            revoked = device_revoked.recv() => {
                let gone = match revoked {
                    Ok(id) if id == device.id => true,
                    // Another device's row: this connection keeps its token.
                    Ok(_) => false,
                    // A slow receiver lost the id that mattered. The roster is
                    // the authority, so ask it rather than keep a dead token.
                    Err(broadcast::error::RecvError::Lagged(_)) => !server
                        .store
                        .devices()
                        .iter()
                        .any(|entry| entry.id == device.id && entry.is_live()),
                    Err(_) => break,
                };
                if gone {
                    tracing::warn!("mizar: {} was revoked; closing the socket", device.name);
                    let _ = send(
                        &out,
                        ServerFrame::error(
                            None,
                            ErrorCode::DeviceRevoked,
                            "this device is not paired, or was revoked",
                        ),
                    )
                    .await;
                    break;
                }
                continue;
            }
        };
        // Per-frame checks still matter: the broadcast can lag or coalesce.
        if peer_device_id(&device).is_some_and(|id| server.core.peer_is_blocked(&id)) {
            tracing::warn!("mizar: {} became blocked; closing the socket", device.name);
            let _ = send(
                &out,
                ServerFrame::error(
                    None,
                    ErrorCode::Unauthenticated,
                    "this device is blocked on this computer",
                ),
            )
            .await;
            break;
        }
        let Some(frame) = ClientFrame::parse(&text) else {
            continue;
        };
        // A second hello on a live connection is a client bug, not a re-handshake.
        if frame.kind == "hello" {
            continue;
        }
        let answer = server.call(&device, scope, &frame).await;
        if send(&out, answer).await.is_err() {
            break;
        }
    }

    narrative_task.abort();
    forwarder.abort();
    notifier.abort();
    drop(out);
    tracing::info!("mizar: {} disconnected", device.name);
}

/// Ordinary body updates for one session collapse inside this window.
const SESSION_CHANGE_COALESCE: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WakeAction {
    Send,
    Defer,
}

struct SessionWake {
    session_id: String,
    running: bool,
    immediate: bool,
}

#[derive(Default)]
struct WakeCoalescer {
    last_sent: HashMap<String, Instant>,
    pending: HashMap<String, (bool, Instant)>,
}

impl WakeCoalescer {
    fn next_due(&self) -> Option<Instant> {
        self.pending.values().map(|(_, due)| *due).min()
    }

    fn forget(&mut self, session_id: &str) {
        self.last_sent.remove(session_id);
        self.pending.remove(session_id);
    }

    fn mark_sent(&mut self, session_id: &str, now: Instant) {
        self.last_sent.insert(session_id.to_string(), now);
        self.pending.remove(session_id);
    }

    fn push(&mut self, wake: SessionWake, now: Instant) -> WakeAction {
        if wake.immediate {
            self.mark_sent(&wake.session_id, now);
            return WakeAction::Send;
        }
        if let Some(last) = self.last_sent.get(&wake.session_id) {
            let due = *last + SESSION_CHANGE_COALESCE;
            if now < due {
                self.pending.insert(wake.session_id, (wake.running, due));
                return WakeAction::Defer;
            }
        }
        self.mark_sent(&wake.session_id, now);
        WakeAction::Send
    }

    fn take_due(&mut self, now: Instant) -> Vec<(String, bool)> {
        let due: Vec<String> = self
            .pending
            .iter()
            .filter(|(_, (_, at))| *at <= now)
            .map(|(id, _)| id.clone())
            .collect();
        let mut out = Vec::new();
        for id in due {
            if let Some((running, _)) = self.pending.remove(&id) {
                self.last_sent.insert(id.clone(), now);
                out.push((id, running));
            }
        }
        out
    }
}

fn record_wakes_phone(kind: RecordKind) -> bool {
    matches!(
        kind,
        RecordKind::TurnStart
            | RecordKind::UserMessage
            | RecordKind::AssistantMessage
            | RecordKind::TurnEnd
            | RecordKind::Notice
    )
}

fn record_wakes_immediately(kind: RecordKind) -> bool {
    matches!(
        kind,
        RecordKind::TurnStart | RecordKind::UserMessage | RecordKind::TurnEnd
    )
}

fn session_wake_from_record(
    scope: Option<EngineId>,
    peer_owns: bool,
    session: &SessionKey,
    record: &Record,
    running: bool,
) -> Option<SessionWake> {
    if !MizarServer::in_scope(scope, session) || !peer_owns || !record_wakes_phone(record.kind) {
        return None;
    }
    Some(SessionWake {
        session_id: session.to_string(),
        running,
        immediate: record_wakes_immediately(record.kind),
    })
}

async fn dispatch_wake(
    wakes: &mut WakeCoalescer,
    out: &tokio::sync::mpsc::Sender<Vec<u8>>,
    wake: SessionWake,
) -> bool {
    let session_id = wake.session_id.clone();
    let running = wake.running;
    if wakes.push(wake, Instant::now()) == WakeAction::Defer {
        return true;
    }
    let data = json!({
        "sessionId": session_id,
        "running": running,
    });
    send(out, ServerFrame::event("session.changed", data))
        .await
        .is_ok()
}

async fn sleep_until_wake(due: Option<Instant>) {
    match due {
        Some(due) => tokio::time::sleep_until(due.into()).await,
        None => std::future::pending::<()>().await,
    }
}

/// Write one frame to the connection's writer task.
async fn send(
    out: &tokio::sync::mpsc::Sender<Vec<u8>>,
    frame: ServerFrame,
) -> Result<(), tokio::sync::mpsc::error::SendError<Vec<u8>>> {
    let text = serde_json::to_string(&frame).unwrap_or_else(|_| "{}".to_string());
    out.send(text.into_bytes()).await
}

/// Whether an event is one this connection should hear about.
///
/// Only interactions are filtered here, because they are the only events this
/// socket forwards and the only ones that carry another agent's work. A
/// question from an agent the phone is not driving would draw a prompt it
/// cannot answer usefully, and an approval it answers lands on the wrong
/// agent's turn.
fn interaction_in_scope(
    server: &MizarServer,
    device: &crate::store::Device,
    event: &agi_protocol::api::ApiEvent,
    scope: Option<agi_protocol::engine::EngineId>,
) -> bool {
    use agi_protocol::api::ApiEvent;
    let key = match event {
        ApiEvent::InteractionRequested { interaction } => interaction.session.as_ref(),
        // A resolution carries no session: the phone only ever hears about
        // requests it was told about, and dropping it would leave a sheet open
        // over a request that is gone.
        _ => return true,
    };
    key.is_none_or(|key| MizarServer::in_scope(scope, key) && server.peer_owns(device, key))
}

/// Classify one approval for the parent model.
///
/// This is deliberately conservative and title-based: a tool this host does not
/// recognise is high risk. Build/test/lint commands are low; anything that
/// installs, escalates, reaches the network, or writes outside a workspace is
/// high. A peer may only auto-answer the low tier.
fn approval_risk(interaction: &agi_protocol::domain::Interaction) -> (&'static str, &'static str) {
    let title = interaction.title.to_lowercase();
    if matches!(
        title.as_str(),
        "read" | "list" | "glob" | "grep" | "edit" | "write" | "apply_patch" | "multiedit"
    ) {
        return ("low", "workspace read or edit");
    }
    if matches!(
        title.as_str(),
        "bash" | "shell" | "exec" | "run" | "command"
    ) {
        let detail = interaction.detail.as_deref().unwrap_or("").to_lowercase();
        let destructive = [
            "sudo",
            "rm -rf",
            "mkfs",
            "dd if=",
            "shutdown",
            "reboot",
            "chmod",
            "chown",
            "curl ",
            "wget ",
            "ssh ",
            "scp ",
            "git push",
            "npm install",
            "pnpm add",
            "brew ",
            "pip install",
            "> /",
            "/etc/",
            "~/.ssh",
            "security ",
        ];
        if destructive.iter().any(|needle| detail.contains(needle)) {
            return (
                "high",
                "destructive, privileged, network or install command",
            );
        }
        let routine = [
            "cargo test",
            "cargo build",
            "cargo check",
            "cargo clippy",
            "cargo fmt",
            "npm test",
            "npm run test",
            "pnpm test",
            "pnpm run test",
            "git status",
            "git diff",
            "ls ",
            "rg ",
            "grep ",
            "cat ",
            "sed -n",
        ];
        if routine.iter().any(|needle| detail.contains(needle)) {
            return ("low", "routine build, test or read command");
        }
        return ("high", "unrecognised shell command");
    }
    if title.contains("fetch") || title.contains("browser") || title.contains("web") {
        return ("high", "network egress");
    }
    ("high", "tool is not on the low-risk list")
}

/// Translate one kernel event into the frame the phone understands.
fn interaction_event(event: &agi_protocol::api::ApiEvent) -> Option<ServerFrame> {
    use agi_protocol::api::ApiEvent;
    match event {
        ApiEvent::InteractionRequested { interaction } => match interaction.kind {
            InteractionKind::Approval => Some(ServerFrame::event(
                "approval.request",
                json!({
                    "requestId": interaction.id,
                    "sessionId": interaction.session.as_ref().map(|key| key.to_string()),
                    "toolName": interaction.title,
                    "callId": Value::Null,
                    "reason": interaction.detail,
                    "displayReason": Value::Null,
                    "requestedAt": interaction.requested_at,
                }),
            )),
            // Questions are not modelled yet; the count still moves.
            InteractionKind::Question => Some(ServerFrame::event(
                "interactions.changed",
                json!({ "approvals": 0, "questions": 1 }),
            )),
        },
        ApiEvent::InteractionResolved { id } => Some(ServerFrame::event(
            "approval.resolved",
            json!({ "requestId": id, "outcome": "answered" }),
        )),
        // The phone's Agent picker needs the bridge lamp to move without
        // waiting for a session list. The desktop already publishes this event
        // on every connect/disconnect/turn edge.
        ApiEvent::EngineStatus { status } => Some(ServerFrame::event(
            "engine_status",
            json!({ "status": status }),
        )),
        _ => None,
    }
}

/// Adopt the phone's language when the hello names one this host speaks.
///
/// An absent or unknown tag leaves the language already in force. A machine
/// created before this handshake keeps the language it was built with.
fn apply_hello_locale(core: &Core, locale: Option<&str>) {
    if let Some(locale) = locale.and_then(narrative_locale_of) {
        core.set_narrative_locale(locale);
    }
}

/// Whether a narrative update should publish the live-activity card again.
///
/// An unchanged focus never spends the throttle. A denied throttle does not
/// remember the focus, so a later event can try again. An ended segment, an
/// empty focus, or a session that is not on the card publishes nothing.
fn narrative_focus_due(
    throttles: &mut std::collections::HashMap<SessionKey, agi_layout::FocusThrottle>,
    published: &mut std::collections::HashMap<SessionKey, String>,
    session: &SessionKey,
    segment: &agi_protocol::TurnNarrativeSegment,
    on_card: bool,
    now_ms: i64,
) -> bool {
    if !on_card {
        return false;
    }
    let ended = segment.ended_at.is_some()
        || matches!(
            segment.phase,
            agi_protocol::NarrativePhase::Completed
                | agi_protocol::NarrativePhase::Interrupted
                | agi_protocol::NarrativePhase::Stalled
        );
    if ended {
        return false;
    }
    let focus = segment.focus.trim();
    if focus.is_empty() {
        return false;
    }
    if published
        .get(session)
        .is_some_and(|current| current == focus)
    {
        return false;
    }
    let kind = segment
        .items
        .last()
        .map(|item| item.kind)
        .unwrap_or(agi_protocol::NarrativeActionKind::Tool);
    let category = agi_layout::focus_category(segment.phase, kind);
    let allowed = throttles
        .entry(session.clone())
        .or_default()
        .should_request(now_ms, category);
    if !allowed {
        return false;
    }
    published.insert(session.clone(), focus.to_string());
    true
}

/// Epoch milliseconds, for a card row's clock.
///
/// The phone ticks from this instant, so it has to be wall-clock and not a
/// monotonic reading: the two processes are on different clocks and the value
/// crosses a process boundary.
fn activity_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_millis() as i64)
        .unwrap_or_default()
}

/// How much of a notification's second line a banner can be trusted to show.
///
/// APNs itself will accept far more, but the phone draws a fixed number of
/// lines: past roughly two lines of CJK text the beginning is all that is
/// visible, and letting a runaway session title fill the payload would also
/// drop the tool name out of the visible body. Counting `chars` and not bytes
/// matters -- a Chinese title is three bytes per character, so a byte cap would
/// silently cut a Chinese subtitle to a third of its length.
const NOTIFICATION_SUBTITLE_MAX_CHARS: usize = 120;

/// The line under the headline: which computer, and which conversation.
///
/// Session titles are engine free text. They may contain a newline (a pasted
/// prompt, a multi-line summary), and a bare newline in an APNs subtitle is
/// either folded into one unreadable run or honoured as a line break that eats
/// the rest of the banner. So every control character and every whitespace run
/// is flattened to a single space first, and the result is clipped to
/// [`NOTIFICATION_SUBTITLE_MAX_CHARS`] with an ellipsis rather than cut in the
/// middle of a sentence. An empty or missing title yields the host name alone:
/// a dangling "host · " separator reads like a rendering bug.
fn notification_subtitle(host: &str, title: Option<&str>) -> String {
    let raw = match title.map(str::trim).filter(|title| !title.is_empty()) {
        Some(title) => format!("{host} · {title}"),
        None => host.to_string(),
    };
    // CJK titles are not word-separated; there is no separator to preserve.
    // One space per run is all a banner needs.
    let mut flat = String::with_capacity(raw.len());
    let mut pending_space = false;
    for character in raw.chars() {
        if character.is_whitespace() || character.is_control() {
            pending_space = !flat.is_empty();
            continue;
        }
        if pending_space {
            flat.push(' ');
            pending_space = false;
        }
        flat.push(character);
    }
    // `char_indices` gives the byte offset of the first character past the
    // cap, which is what slicing a UTF-8 string needs.
    match flat.char_indices().nth(NOTIFICATION_SUBTITLE_MAX_CHARS) {
        Some((end, _)) => {
            let mut clipped: String = flat[..end].chars().collect();
            clipped.pop();
            clipped.push('…');
            clipped
        }
        None => flat,
    }
}

/// Notification kinds a phone is allowed to switch off.
///
/// The same three the host emits today. A phone that mutes something else is
/// ignored rather than refused: the list is a preference, and a preference the
/// host cannot read is not a reason to stop telling this phone anything at all.
const MUTED_KINDS: [&str; 3] = ["approval", "question", "turn_end"];

/// Longest mute entry, in characters.
const MUTED_KIND_MAX_CHARS: usize = 32;

/// Mute entries one registration may carry.
///
/// Three kinds exist; the cap, like the one on the relay, leaves room for a few
/// more without letting a hostile body grow a registration the host replays to
/// the relay on every reconnect.
const MUTED_KINDS_MAX: usize = 8;

/// Narrow the kinds a phone switched off on itself.
///
/// The phone cannot enforce this itself: iOS draws a banner for a backgrounded
/// app without asking it, so the setting only has effect if it reaches the
/// sender -- here, and then the relay. The relay is deliberately told only
/// strings, so this is the side that knows which kinds exist; anything a phone
/// invents is dropped rather than forwarded, because the relay honours whatever
/// it is given for as long as the registration lives.
///
/// `None` means the phone said nothing, and the field stays out of the body --
/// that is every phone built before the setting existed. `Some` (possibly empty)
/// means it did say something and nothing survived the narrowing, which is a
/// registration the relay stores as "no mutes".
fn muted_kinds_of(payload: &Value) -> Option<Vec<String>> {
    let field = payload.get("mutedKinds")?;
    let mut kinds: Vec<String> = Vec::new();
    for entry in field.as_array().into_iter().flatten() {
        let Some(kind) = entry.as_str() else {
            continue;
        };
        let kind = kind.trim();
        if kind.is_empty() || kind.chars().count() > MUTED_KIND_MAX_CHARS {
            continue;
        }
        if !MUTED_KINDS.contains(&kind) || kinds.iter().any(|kept| kept == kind) {
            continue;
        }
        kinds.push(kind.to_string());
        if kinds.len() >= MUTED_KINDS_MAX {
            break;
        }
    }
    Some(kinds)
}

fn push_registration_body(device_id: &str, payload: &Value, token: &str) -> Value {
    let platform = payload
        .get("platform")
        .and_then(Value::as_str)
        .unwrap_or("ios");
    let mut body = json!({
        "deviceId": device_id,
        "token": token,
        "platform": platform,
    });
    for field in [
        "environment",
        "locale",
        "deviceClass",
        "liveActivityToken",
        "liveActivityStartToken",
        "liveActivityVersion",
        "liveActivityTokenObservedAt",
    ] {
        if let Some(value) = payload.get(field) {
            body[field] = value.clone();
        }
    }
    // Older relays ignore this unknown field. Older Android apps omit it and
    // keep the legacy notification+data wire; an unknown future version is
    // deliberately not relayed as if it meant v1.
    if platform == "android" && payload.get("androidPushVersion").and_then(Value::as_u64) == Some(1)
    {
        body["androidPushVersion"] = json!(1);
    }
    // Narrowed here rather than whitelisted like the fields above: the relay
    // stores this body and replays it on every reconnect, so whatever passes
    // this point becomes a rule the operator cannot change except from the phone.
    if let Some(kinds) = muted_kinds_of(payload) {
        body["mutedKinds"] = json!(kinds);
    }
    body
}

fn activity_snapshot_needed(answer: &Value) -> bool {
    answer
        .get("activitySnapshotNeeded")
        .and_then(Value::as_bool)
        == Some(true)
}

/// The OS name the phone displays.
fn os_name() -> &'static str {
    if cfg!(target_os = "macos") {
        "macOS"
    } else if cfg!(target_os = "windows") {
        "Windows"
    } else {
        "Linux"
    }
}

/// Where an agent keeps the profile its `skills/` directory lives under.
///
/// The same three roots every installer in this workspace writes to, resolved
/// through [`agi_platform`] so a user who moved `DSH_HOME` or `CLAUDE_CONFIG_DIR`
/// still gets the skills their agent actually reads.
fn skill_home(engine: EngineId) -> std::path::PathBuf {
    match engine {
        EngineId::Dsh => agi_platform::dsh_home(),
        EngineId::Claude => agi_platform::claude_home(),
        EngineId::Codex => agi_platform::codex_home(),
        EngineId::Opencode => agi_platform::opencode_home(),
        EngineId::Grok => agi_platform::grok_home(),
        EngineId::Antigravity => agi_platform::antigravity_skills_home(),
    }
}

/// Wrap a frame as an HTTP response body.
fn frame_response(frame: ServerFrame) -> Response {
    Json(serde_json::to_value(frame).unwrap_or(Value::Null)).into_response()
}

impl agi_core::PairingSource for MizarServer {
    fn pairing_view(&self, refresh: bool) -> agi_protocol::api::PairingView {
        MizarServer::pairing_view(self, refresh)
    }
}

/// Attach `present` tool calls to their own turn's `turn/end` as
/// `mizarDeliverables`, the shape both phones already parse.
///
/// Mirrors the DSH Link plugin's `deliverables.ts`: `present` arguments are a
/// JSON string with a `files` array of `{path, description?}`; paths stay as
/// written (relative to cwd), duplicates keep their latest description, and at
/// most eight survive the cut. A turn with no present call stays untouched.
fn attach_turn_deliverables(records: &mut [Value], page: &[Record]) {
    let mut by_turn: std::collections::HashMap<u32, Vec<(String, Option<String>)>> =
        std::collections::HashMap::new();
    for record in page {
        if record.kind != RecordKind::ToolCall {
            continue;
        }
        let Some(tool) = record.tool.as_ref() else {
            continue;
        };
        if !tool.name.contains("present") {
            continue;
        }
        let Some(arguments) = tool.arguments.as_deref() else {
            continue;
        };
        let Ok(parsed) = serde_json::from_str::<Value>(arguments) else {
            continue;
        };
        let Some(files) = parsed.get("files").and_then(Value::as_array) else {
            continue;
        };
        let turn = record.turn.unwrap_or(0);
        let entries = by_turn.entry(turn).or_default();
        for entry in files {
            let Some(path) = entry.get("path").and_then(Value::as_str) else {
                continue;
            };
            let description = entry
                .get("description")
                .and_then(Value::as_str)
                .map(str::to_string);
            if let Some(existing) = entries.iter_mut().find(|(known, _)| known == path) {
                existing.1 = description;
            } else if entries.len() < 8 {
                entries.push((path.to_string(), description));
            }
        }
    }
    if by_turn.is_empty() {
        return;
    }
    for envelope in records {
        let Some(event) = envelope.get_mut("event") else {
            continue;
        };
        if event.get("type").and_then(Value::as_str) != Some("turn/end") {
            continue;
        }
        let Some(data) = event.get_mut("data") else {
            continue;
        };
        let Some(turn) = data.get("turn").and_then(Value::as_u64) else {
            continue;
        };
        let Some(entries) = by_turn.get(&(turn as u32)) else {
            continue;
        };
        let files: Vec<Value> = entries
            .iter()
            .map(|(path, description)| {
                let mut file = serde_json::Map::new();
                file.insert("path".into(), json!(path));
                if let Some(description) = description {
                    file.insert("description".into(), json!(description));
                }
                Value::Object(file)
            })
            .collect();
        data["mizarDeliverables"] = Value::Array(files);
    }
}

/// Attach each turn's cost to its own `turn/end` event, inside the envelope.
///
/// The phone reads the conversation footer from `event.data.mizarTokenUsage`, so
/// the number belongs on the event, not on the envelope that carries it. A turn
/// the engine cannot account for is left without the key, and the footer keeps
/// its own words.
fn attach_turn_usage(records: &mut [Value], totals: &std::collections::HashMap<u32, u64>) {
    for envelope in records {
        let Some(event) = envelope.get_mut("event") else {
            continue;
        };
        if event.get("type").and_then(Value::as_str) != Some("turn/end") {
            continue;
        }
        let Some(data) = event.get_mut("data") else {
            continue;
        };
        let Some(turn) = data.get("turn").and_then(Value::as_u64) else {
            continue;
        };
        if let Some(total) = totals.get(&(turn as u32)) {
            data["mizarTokenUsage"] = json!({ "totalTokens": total });
        }
    }
}

/// The provider the host can actually reach for `model`.
///
/// A phone may send a provider id that is no longer registered (the account
/// catalog moved) or the session row's own guess. When the named provider does
/// not offer the model, the catalog's default route is preferred, then any
/// provider that lists the model. `None` means "keep what was asked for", so an
/// unknown model still reaches the engine's own NO_ADAPTER answer.
fn resolved_provider(
    catalog: &agi_protocol::catalog::ModelCatalog,
    provider: &str,
    model: &str,
) -> Option<String> {
    let offers = |id: &str| {
        catalog
            .providers
            .iter()
            .any(|group| group.id == id && group.models.iter().any(|option| option.id == model))
    };
    if offers(provider) {
        return None;
    }
    if let Some(default) = catalog.default.as_ref() {
        if default.model == model && offers(&default.provider) {
            return Some(default.provider.clone());
        }
    }
    catalog
        .providers
        .iter()
        .find(|group| group.models.iter().any(|option| option.id == model))
        .map(|group| group.id.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_rows_canonicalize_raw_parent_ids() {
        let mut child = Session::bare(SessionKey::new(EngineId::Dsh, "s-child"), 1);
        child.parent = Some("s-parent".into());
        child.origin = Some("subagent".into());
        let row = session_row(&child, &[], None, None);
        assert_eq!(row.session_id, "dsh:s-child");
        assert_eq!(row.parent_session_id.as_deref(), Some("dsh:s-parent"));

        child.parent = Some("dsh:s-parent".into());
        let already = session_row(&child, &[], None, None);
        assert_eq!(already.parent_session_id.as_deref(), Some("dsh:s-parent"));

        child.parent = Some("claude:s-parent".into());
        let cross_engine = session_row(&child, &[], None, None);
        assert_eq!(
            cross_engine.parent_session_id.as_deref(),
            Some("claude:s-parent")
        );

        let top = session_row(
            &Session::bare(SessionKey::new(EngineId::Dsh, "s-top"), 2),
            &[],
            None,
            None,
        );
        assert_eq!(top.parent_session_id, None);
    }

    #[test]
    fn an_unconfigured_dsh_does_not_gate_an_unscoped_catalog() {
        assert!(!catalog_requires_dsh(None, false, false));
        assert!(!catalog_requires_dsh(None, true, false));
        assert!(catalog_requires_dsh(None, true, true));
        assert!(catalog_requires_dsh(Some(EngineId::Dsh), false, false));
        assert!(!catalog_requires_dsh(Some(EngineId::Codex), true, true));
    }

    #[test]
    fn operation_status_revision_is_text() {
        let record = OperationRecord {
            operation_id: "op-1".into(),
            scope: OperationScope::new("srv", None, "dev", "grok", Some("s".into())),
            kind: OperationKind::QueueDispatch,
            request_fingerprint: "f".repeat(64),
            expected_revision: 0,
            status: OperationStatus::Completed,
            accepted_revision: Some(0),
            engine_request_id: Some("op-1".into()),
            turn_receipt: None,
            engine_turn_receipt: None,
            result_id: Some("turn".into()),
            failure_code: None,
            reserved_at_ms: 1,
            updated_at_ms: 2,
        };
        let view = operation_status_view(&record);
        assert_eq!(view["acceptedRevision"], json!("0"));
        assert_eq!(view["status"], json!("completed"));
        assert!(view.get("acceptedRevision").unwrap().is_string());
    }

    #[test]
    fn bootstrap_read_allowlist_is_exactly_the_scoped_reads() {
        let dir = tempfile::tempdir().unwrap();
        let store = DeviceStore::open(dir.path().join("devices.json"), "host").unwrap();
        let full = store
            .issue_bootstrap_read(
                "Phone",
                Some("bootstrap-read:u1:phone:dsh".to_string()),
                crate::pairing::now_ms() + 60_000,
            )
            .unwrap();
        let device = store.lookup(&full.token).unwrap();
        for method in [
            "host.info",
            "session.list",
            "session.catalog",
            "workspace.list",
            "usage.overview",
            "model.catalog",
            "permissions.catalog",
        ] {
            assert!(bootstrap_read_method_allowed(&device, method));
        }
        for method in [
            "session.prompt",
            "session.cancel",
            "workspace.create",
            "model.catalog.set",
            "push.register",
        ] {
            assert!(!bootstrap_read_method_allowed(&device, method));
        }
    }

    #[test]
    fn bootstrap_discovery_can_read_only_host_info() {
        let dir = tempfile::tempdir().unwrap();
        let store = DeviceStore::open(dir.path().join("devices.json"), "host").unwrap();
        let discovery = store
            .issue_bootstrap_read(
                "Phone",
                Some("bootstrap-read:u1:phone:discovery".to_string()),
                crate::pairing::now_ms() + 60_000,
            )
            .unwrap();
        let device = store.lookup(&discovery.token).unwrap();

        assert!(bootstrap_read_method_allowed(&device, "host.info"));
        for method in [
            "session.list",
            "session.catalog",
            "workspace.list",
            "usage.overview",
            "model.catalog",
            "permissions.catalog",
            "session.prompt",
        ] {
            assert!(!bootstrap_read_method_allowed(&device, method));
        }
    }

    #[test]
    fn bootstrap_read_guard_revokes_the_token_when_the_socket_ends() {
        let dir = tempfile::tempdir().unwrap();
        let store = DeviceStore::open(dir.path().join("devices.json"), "host").unwrap();
        let issued = store
            .issue_bootstrap_read(
                "Phone",
                Some("bootstrap-read:u1:phone:dsh".to_string()),
                crate::pairing::now_ms() + 60_000,
            )
            .unwrap();
        {
            let _guard = BootstrapReadSocket {
                store: Arc::clone(&store),
                device: issued.device.id.clone(),
            };
            assert!(store.lookup(&issued.token).is_some());
        }
        assert!(store.lookup(&issued.token).is_none());
    }

    #[test]
    fn read_capabilities_keep_refusal_separate_from_transient_failure() {
        assert_eq!(
            read_capability::<()>(Ok(())),
            Some(ReadCapability { supported: true })
        );
        assert_eq!(
            read_capability::<()>(Err(EngineError::Unsupported {
                engine: EngineId::Claude,
                feature: "models",
            })),
            Some(ReadCapability { supported: false })
        );
        assert_eq!(
            read_capability::<()>(Err(EngineError::NotConnected {
                engine: EngineId::Dsh,
            })),
            None
        );
        assert_eq!(
            read_capability::<()>(Err(EngineError::upstream("read failed"))),
            None
        );
    }

    #[test]
    fn read_capability_wire_omits_unknown_fields() {
        let capabilities = ReadCapabilities {
            workspaces: Some(ReadCapability { supported: true }),
            sessions: None,
            stats: Some(ReadCapability { supported: false }),
            models: Some(ReadCapability { supported: true }),
            reasoning_effort: Some(ReadCapability { supported: false }),
            permissions: None,
            settings: None,
            queue: None,
        };
        assert_eq!(
            serde_json::to_value(capabilities).unwrap(),
            json!({
                "workspaces": { "supported": true },
                "stats": { "supported": false },
                "models": { "supported": true },
                "reasoningEffort": { "supported": false },
            })
        );
    }

    fn wallet(currency: &str, amount: &str) -> Wallet {
        Wallet {
            currency: currency.to_string(),
            amount: amount.to_string(),
        }
    }

    #[test]
    fn push_registration_forwards_v2_and_leaves_legacy_version_absent() {
        let legacy = push_registration_body("phone", &json!({ "token": "apns" }), "apns");
        assert!(legacy.get("liveActivityVersion").is_none());
        assert_eq!(legacy["platform"], "ios");

        let v2 = push_registration_body(
            "phone",
            &json!({ "token": "apns", "liveActivityVersion": 2 }),
            "apns",
        );
        assert_eq!(v2["liveActivityVersion"], 2);

        let android = push_registration_body(
            "phone",
            &json!({
                "token": "fcm",
                "platform": "android",
                "androidPushVersion": 1,
            }),
            "fcm",
        );
        assert_eq!(android["androidPushVersion"], 1);

        for unsupported in [json!(2), json!("1"), json!(true)] {
            let body = push_registration_body(
                "phone",
                &json!({
                    "token": "fcm",
                    "platform": "android",
                    "androidPushVersion": unsupported,
                }),
                "fcm",
            );
            assert!(body.get("androidPushVersion").is_none(), "{body}");
        }
    }

    #[test]
    fn push_registration_keeps_only_the_mutes_the_relay_can_act_on() {
        // Trimmed, deduplicated, and limited to kinds this host actually emits:
        // anything else in the list would be listened to by the relay for the
        // life of the registration without ever matching a notification.
        let body = push_registration_body(
            "phone",
            &json!({
                "token": "apns",
                "mutedKinds": ["approval", " approval ", "invented", "turn_end", 7, null, "   "],
            }),
            "apns",
        );
        assert_eq!(body["mutedKinds"], json!(["approval", "turn_end"]));

        // A list that cannot be read is not a reason to refuse the phone. The
        // key is present and empty rather than absent, so the relay's stored row
        // says "it sent a list nobody could use" instead of looking like a phone
        // built before the setting existed.
        for broken in [
            json!("approval"),
            json!({ "approval": true }),
            json!(7),
            json!(null),
        ] {
            let body = push_registration_body(
                "phone",
                &json!({ "token": "apns", "mutedKinds": broken }),
                "apns",
            );
            assert_eq!(body["mutedKinds"], json!([]), "{broken}");
        }

        // Silence is silence: an old phone sends no field, and adding an empty
        // one would be a body the relay has to interpret for no reason.
        let legacy = push_registration_body("phone", &json!({ "token": "apns" }), "apns");
        assert!(legacy.get("mutedKinds").is_none());

        // Bounded like the relay bounds it, so a body cannot grow unbounded from
        // here even if a phone sends thousands of entries.
        let many: Vec<Value> = (0..51)
            .map(|index| json!(format!("kind-{index}")))
            .collect();
        let body = push_registration_body(
            "phone",
            &json!({ "token": "apns", "mutedKinds": many }),
            "apns",
        );
        // Every entry above is unknown to this host, so nothing survives -- and
        // the registration still goes out.
        assert_eq!(body["mutedKinds"], json!([]));
        assert_eq!(body["token"], "apns");
    }

    #[test]
    fn registration_replay_requests_a_snapshot_only_when_relay_says_so() {
        assert!(activity_snapshot_needed(
            &json!({ "ok": true, "activitySnapshotNeeded": true })
        ));
        assert!(!activity_snapshot_needed(
            &json!({ "ok": true, "activitySnapshotNeeded": false })
        ));
        assert!(!activity_snapshot_needed(&json!({ "ok": true })));
        assert!(!activity_snapshot_needed(&json!({
            "ok": true,
            "activitySnapshotNeeded": "true"
        })));
    }

    #[test]
    fn workspace_membership_is_spelled_like_the_session_list() {
        // The registry stores bare ids; the phone compares them with the ids
        // `session.list` returned. Without the prefix nothing ever matches.
        let ids = membership(
            EngineId::Dsh,
            Some(vec!["session-1".to_string(), "dsh:session-2".to_string()]),
        )
        .unwrap();
        assert_eq!(ids, vec!["dsh:session-1", "dsh:session-2"]);
        // "nothing filed here" is an answer; "did not say" is not.
        assert_eq!(
            membership(EngineId::Dsh, Some(Vec::new())).unwrap().len(),
            0
        );
        assert!(membership(EngineId::Dsh, None).is_none());
    }

    #[test]
    fn approval_risk_is_conservative_but_not_all_bash() {
        let mut interaction = agi_protocol::domain::Interaction {
            id: "a".to_string(),
            session: None,
            kind: InteractionKind::Approval,
            title: "bash".to_string(),
            detail: Some("cargo test -p agi-core".to_string()),
            requested_at: 0,
            questions: Vec::new(),
        };
        assert_eq!(approval_risk(&interaction).0, "low");
        interaction.detail = Some("sudo rm -rf /".to_string());
        assert_eq!(approval_risk(&interaction).0, "high");
        interaction.title = "read".to_string();
        interaction.detail = None;
        assert_eq!(approval_risk(&interaction).0, "low");
        interaction.title = "unknown-tool".to_string();
        assert_eq!(approval_risk(&interaction).0, "high");
    }

    #[test]
    fn turn_usage_lands_inside_the_event_envelope() {
        // `records[]` elements are envelopes; the footer reads
        // `event.data.mizarTokenUsage`. Attaching the number to the envelope
        // itself would be exactly the flat shape the golden fixture rejects.
        let mut records = vec![
            json!({
                "type": "event",
                "event": {
                    "type": "turn/end", "seq": 24, "time": 0,
                    "data": { "turn": 1, "reason": { "kind": "success" } }
                }
            }),
            json!({
                "type": "event",
                "event": {
                    "type": "turn/start", "seq": 12, "time": 0,
                    "data": { "turn": 1 }
                }
            }),
        ];
        let totals = std::collections::HashMap::from([(1u32, 1234u64)]);
        attach_turn_usage(&mut records, &totals);
        assert_eq!(
            records[0]["event"]["data"]["mizarTokenUsage"]["totalTokens"],
            1234
        );
        assert!(records[0].get("mizarTokenUsage").is_none());
        assert!(records[0].get("data").is_none());
        // A turn the engine cannot account for keeps no key at all.
        assert!(records[1]["event"]["data"].get("mizarTokenUsage").is_none());
    }

    #[test]
    fn present_calls_return_to_their_own_turn_end() {
        let mut call = sample_record(10, RecordKind::ToolCall, "");
        call.turn = Some(2);
        call.tool = Some(agi_protocol::ToolInfo {
            call_id: "c1".into(),
            name: "present".into(),
            arguments: Some(
                json!({
                    "files": [
                        { "path": "README.md", "description": "first" },
                        { "path": "docs/report.pdf" }
                    ]
                })
                .to_string(),
            ),
            output: None,
        });
        let mut second = call.clone();
        second.seq = 11;
        second.tool = Some(agi_protocol::ToolInfo {
            call_id: "c2".into(),
            name: "present".into(),
            arguments: Some(
                json!({
                    "files": [ { "path": "README.md", "description": "latest" } ]
                })
                .to_string(),
            ),
            output: None,
        });
        let page = vec![call, second];
        let mut records = vec![
            record_to_envelope(&sample_record(12, RecordKind::TurnEnd, "completed")).unwrap(),
            record_to_envelope(&sample_record(13, RecordKind::TurnEnd, "completed")).unwrap(),
        ];
        records[0]["event"]["data"]["turn"] = json!(2);
        records[1]["event"]["data"]["turn"] = json!(3);
        attach_turn_deliverables(&mut records, &page);
        assert_eq!(
            records[0]["event"]["data"]["mizarDeliverables"],
            json!([
                { "path": "README.md", "description": "latest" },
                { "path": "docs/report.pdf" }
            ])
        );
        assert!(records[1]["event"]["data"]
            .get("mizarDeliverables")
            .is_none());
    }

    #[test]
    fn wallets_are_drawn_only_when_they_are_money() {
        let paid = vec![wallet("CNY", "9.86578102")];
        let rows = wallet_rows(&paid, true).unwrap();
        assert_eq!(rows[0]["balance"], "9.86578102");

        // A currency the build does not know is not drawn as a number.
        assert!(wallet_rows(&[wallet("EUR", "1.00")], true).is_none());
        // Two rows for one currency is ambiguous, not additive.
        assert!(wallet_rows(&[wallet("CNY", "1"), wallet("CNY", "2")], true).is_none());
        // Prose is not a balance.
        assert!(wallet_rows(&[wallet("CNY", "about ten")], true).is_none());
        assert!(wallet_rows(&[wallet("CNY", "NaN")], true).is_none());
        assert!(wallet_rows(&[wallet("CNY", "Infinity")], true).is_none());
        assert!(wallet_rows(&[wallet("CNY", "")], true).is_none());
        // The app's own grammar: no leading plus, no padding.
        assert!(wallet_rows(&[wallet("CNY", "+1")], true).is_none());
        assert!(wallet_rows(&[wallet("CNY", " 9.86 ")], true).is_none());
        // What the app does accept.
        for amount in ["1", "-1", ".5", "5.", "1e5", "1E+5", "9.86578102"] {
            assert!(
                wallet_rows(&[wallet("CNY", amount)], true).is_some(),
                "{amount} should be accepted"
            );
        }
        assert!(wallet_rows(&[wallet("CNY", &"9".repeat(257))], true).is_none());
        // A paid wallet is required; bonus wallets are optional.
        assert!(wallet_rows(&[], true).is_none());
        assert_eq!(wallet_rows(&[], false), Some(Vec::new()));
    }

    #[test]
    fn os_names_are_display_names() {
        assert!(["macOS", "Windows", "Linux"].contains(&os_name()));
    }

    #[test]
    fn an_approval_event_carries_the_fields_the_phone_reads() {
        let event = agi_protocol::api::ApiEvent::InteractionRequested {
            interaction: agi_protocol::domain::Interaction {
                id: "a1".to_string(),
                session: Some(SessionKey::new(agi_protocol::engine::EngineId::Dsh, "s1")),
                kind: InteractionKind::Approval,
                title: "bash".to_string(),
                detail: Some("rm -rf build".to_string()),
                requested_at: 1,
                questions: Vec::new(),
            },
        };
        let frame = interaction_event(&event).unwrap();
        let value = serde_json::to_value(frame).unwrap();
        assert_eq!(value["event"], "approval.request");
        assert_eq!(value["data"]["requestId"], "a1");
        assert_eq!(value["data"]["toolName"], "bash");
        assert_eq!(value["data"]["sessionId"], "dsh:s1");
    }

    /// A peer's marker is the host's to build, from the flag and the id; a
    /// `deviceModel` the caller sends is not consulted.
    #[test]
    fn a_peer_pairing_builds_its_marker_and_ignores_the_client_model() {
        assert_eq!(
            pairing_model(true, Some("caller-1"), Some("phone:acct:1")),
            Some("peer:selfhost:caller-1:dsh".to_string())
        );
        // No id at all still pairs, under a fresh random one.
        let marker = pairing_model(true, None, Some("iPhone17,1")).unwrap();
        let id = marker
            .strip_prefix("peer:selfhost:")
            .and_then(|rest| rest.strip_suffix(":dsh"))
            .unwrap();
        assert_eq!(id.len(), 36, "a UUID, not a client-chosen marker: {marker}");

        // An id outside the allowed alphabet is replaced, not escaped: a caller
        // must not be able to spell a marker that reads as another peer.
        let marker = pairing_model(true, Some("bad id:/x"), None).unwrap();
        assert!(marker.starts_with("peer:selfhost:"));
        assert!(marker.ends_with(":dsh"));
        assert!(!marker.contains("bad id"));

        assert_eq!(sanitize_peer_device_id(Some("A.b_c-1")), "A.b_c-1");
        assert_eq!(sanitize_peer_device_id(Some("  spaced  ")), "spaced");
        assert_eq!(sanitize_peer_device_id(Some("two words")).len(), 36);
        assert_eq!(sanitize_peer_device_id(Some("")).len(), 36);
        assert_eq!(sanitize_peer_device_id(Some(&"x".repeat(65))).len(), 36);
        assert_eq!(sanitize_peer_device_id(Some(&"x".repeat(64))).len(), 64);
    }

    /// The phone route is byte-for-byte what it was: the caller's model is
    /// stored, or nothing is.
    #[test]
    fn a_phone_pairing_keeps_the_model_it_sent() {
        assert_eq!(
            pairing_model(false, Some("caller-1"), Some("iPhone17,1")),
            Some("iPhone17,1".to_string())
        );
        assert_eq!(pairing_model(false, Some("caller-1"), None), None);
        assert_eq!(pairing_model(false, None, Some("")), Some(String::new()));
    }

    /// A host on an experimental relay must not be talked onto the public one.
    ///
    /// The phone asks for whatever origin its tier names, so every pairing made
    /// against a lab host carries that request. Answering it would move the
    /// tunnel, and the mailbox with it, onto production.
    #[test]
    fn a_developer_relay_host_refuses_a_public_move() {
        assert!(developer_relay_pins(
            Some("http://127.0.0.1:8791"),
            "https://dshmizar-1.shirazu-nagisa.com"
        ));
        assert!(developer_relay_pins(
            Some("https://dshmizar-1.shirazu-nagisa.com/lab"),
            "https://dshmizar-1.shirazu-nagisa.com"
        ));
        // A host that is not in developer mode is free to move.
        assert!(!developer_relay_pins(
            None,
            "https://dshmizar-1.shirazu-nagisa.com"
        ));
        // Asked for the relay it is already on, the marker pins nothing.
        assert!(!developer_relay_pins(
            Some("http://127.0.0.1:8791/"),
            "http://127.0.0.1:8791"
        ));
    }

    /// The QR a self-hosted install draws must name its own relay, not the
    /// public one the tunnel client may still be attached to.
    #[test]
    fn a_self_hosted_pairing_uri_names_the_stored_origin() {
        let self_hosted = agi_core::ServerPrefs {
            mode: "selfHosted".to_string(),
            origin: "https://relay.example.com".to_string(),
            pin: String::new(),
        };
        assert_eq!(
            pairing_relay_base(
                &self_hosted,
                "https://dshmizar.shirazu-nagisa.com",
                Some("ROOM")
            ),
            Some("https://relay.example.com/r/ROOM".to_string())
        );
        // No room yet is no relay half: a URL a phone cannot dial is worse than
        // the LAN-only URI the card already falls back to.
        assert_eq!(
            pairing_relay_base(&self_hosted, "https://relay.example.com", None),
            None
        );
        assert_eq!(
            pairing_relay_base(&self_hosted, "https://relay.example.com", Some("")),
            None
        );
        // A self-hosted choice with no origin never falls back to the official
        // relay, even while a tunnel to it is still attached.
        let unset = agi_core::ServerPrefs {
            mode: "selfHosted".to_string(),
            origin: String::new(),
            pin: String::new(),
        };
        assert_eq!(
            pairing_relay_base(&unset, "https://dshmizar.shirazu-nagisa.com", Some("ROOM")),
            None
        );

        // Official installs keep taking the attached relay as the answer.
        let official = agi_core::ServerPrefs::default();
        assert_eq!(
            pairing_relay_base(
                &official,
                "https://dshmizar.shirazu-nagisa.com/",
                Some("ROOM")
            ),
            Some("https://dshmizar.shirazu-nagisa.com/r/ROOM".to_string())
        );
    }

    /// The lock-screen line must name the computer even when the session has
    /// no title: the bug this fixes was banners that could have come from any
    /// machine, and "Mac mini · " would merely look broken.
    #[test]
    fn a_notification_subtitle_names_the_host_and_flattens_the_session_title() {
        assert_eq!(
            notification_subtitle("Mac mini", Some(" Refactor the parser ")),
            "Mac mini · Refactor the parser"
        );
        assert_eq!(notification_subtitle("Mac mini", None), "Mac mini");
        assert_eq!(notification_subtitle("Mac mini", Some("  ")), "Mac mini");
        // Newlines and tabs are free text from an engine, not something an APNs
        // subtitle can draw; they become one space.
        assert_eq!(
            notification_subtitle("Mac mini", Some("line one\n\tline two")),
            "Mac mini · line one line two"
        );
    }

    #[test]
    fn a_notification_subtitle_stops_at_120_characters_without_splitting_one() {
        let title = "审".repeat(500);
        let subtitle = notification_subtitle("主机", Some(&title));
        assert_eq!(subtitle.chars().count(), 120);
        assert!(subtitle.starts_with("主机 · 审"));
        assert!(subtitle.ends_with('…'));
        // No newline survived the cap either.
        assert!(!subtitle.contains('\n'));
    }

    fn wake_record(kind: RecordKind) -> Record {
        Record::message(1, 1_000, Some(1), kind, "hello".to_string())
    }

    #[test]
    fn a_visible_record_wakes_the_phone_and_a_foreign_engine_does_not() {
        let opencode = SessionKey::new(EngineId::Opencode, "ses_1");
        let dsh = SessionKey::new(EngineId::Dsh, "ses_1");
        for kind in [
            RecordKind::UserMessage,
            RecordKind::AssistantMessage,
            RecordKind::TurnEnd,
            RecordKind::TurnStart,
            RecordKind::Notice,
        ] {
            let wake = session_wake_from_record(
                Some(EngineId::Opencode),
                true,
                &opencode,
                &wake_record(kind),
                true,
            )
            .expect("in-scope record wakes the phone");
            assert_eq!(wake.session_id, opencode.to_string());
            assert!(wake.running);
            assert_eq!(
                wake.immediate,
                matches!(
                    kind,
                    RecordKind::UserMessage | RecordKind::TurnStart | RecordKind::TurnEnd
                )
            );
        }
        assert!(session_wake_from_record(
            Some(EngineId::Dsh),
            true,
            &opencode,
            &wake_record(RecordKind::UserMessage),
            true,
        )
        .is_none());
        assert!(session_wake_from_record(
            Some(EngineId::Opencode),
            false,
            &opencode,
            &wake_record(RecordKind::AssistantMessage),
            true,
        )
        .is_none());
        assert!(session_wake_from_record(
            None,
            true,
            &opencode,
            &wake_record(RecordKind::TurnEnd),
            false,
        )
        .is_none());
        assert!(session_wake_from_record(
            Some(EngineId::Opencode),
            true,
            &dsh,
            &wake_record(RecordKind::UserMessage),
            true,
        )
        .is_none());
        assert!(session_wake_from_record(
            Some(EngineId::Opencode),
            true,
            &opencode,
            &wake_record(RecordKind::ToolCall),
            true,
        )
        .is_none());
        let dsh_wake = session_wake_from_record(
            Some(EngineId::Dsh),
            true,
            &dsh,
            &wake_record(RecordKind::UserMessage),
            false,
        )
        .expect("the scoped engine still wakes");
        assert!(!dsh_wake.running);
        assert!(dsh_wake.immediate);
    }

    #[test]
    fn assistant_refreshes_coalesce_and_turn_boundaries_do_not() {
        let start = Instant::now();
        let mut wakes = WakeCoalescer::default();
        let assistant = SessionWake {
            session_id: "opencode:ses_1".to_string(),
            running: true,
            immediate: false,
        };
        assert_eq!(wakes.push(assistant, start), WakeAction::Send);
        let grown = SessionWake {
            session_id: "opencode:ses_1".to_string(),
            running: true,
            immediate: false,
        };
        assert_eq!(
            wakes.push(grown, start + Duration::from_millis(100)),
            WakeAction::Defer
        );
        assert!(wakes
            .take_due(start + Duration::from_millis(200))
            .is_empty());
        let flushed = wakes.take_due(start + Duration::from_millis(250));
        assert_eq!(flushed, vec![("opencode:ses_1".to_string(), true)]);

        let user = SessionWake {
            session_id: "opencode:ses_1".to_string(),
            running: true,
            immediate: true,
        };
        assert_eq!(
            wakes.push(user, start + Duration::from_millis(260)),
            WakeAction::Send
        );
        let turn_end = SessionWake {
            session_id: "opencode:ses_1".to_string(),
            running: false,
            immediate: true,
        };
        assert_eq!(
            wakes.push(turn_end, start + Duration::from_millis(270)),
            WakeAction::Send
        );
    }

    use agi_engine::{Answer, Engine, EngineEvent};
    use async_trait::async_trait;

    struct Scripted {
        next: AtomicU64,
        sessions: Mutex<Vec<Session>>,
        records: Mutex<std::collections::HashMap<SessionKey, Vec<agi_protocol::Record>>>,
        archived: Mutex<std::collections::HashSet<SessionKey>>,
        events: broadcast::Sender<EngineEvent>,
    }

    impl Scripted {
        fn new() -> Arc<Self> {
            let (events, _) = broadcast::channel(64);
            Arc::new(Self {
                next: AtomicU64::new(1),
                sessions: Mutex::new(Vec::new()),
                records: Mutex::new(std::collections::HashMap::new()),
                archived: Mutex::new(std::collections::HashSet::new()),
                events,
            })
        }

        fn append(&self, session: SessionKey, record: agi_protocol::Record) {
            self.records
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .entry(session.clone())
                .or_default()
                .push(record.clone());
            let _ = self
                .events
                .send(EngineEvent::RecordAppended { session, record });
        }

        fn insert_session(&self, session: Session) {
            self.sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(session);
        }

        /// Put a record where `records()` can read it without telling the kernel.
        fn stage(&self, session: SessionKey, record: agi_protocol::Record) {
            self.records
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .entry(session)
                .or_default()
                .push(record);
        }

        fn archive(&self, session: SessionKey) {
            self.sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .retain(|item| item.key != session);
            self.archived
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(session.clone());
            let _ = self.events.send(EngineEvent::SessionRemoved(session));
        }
    }

    #[async_trait]
    impl Engine for Scripted {
        fn id(&self) -> EngineId {
            EngineId::Dsh
        }

        fn capabilities(&self) -> agi_protocol::Capabilities {
            agi_protocol::Capabilities {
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
            (true, None)
        }

        async fn sessions(&self) -> Result<Vec<Session>, agi_engine::EngineError> {
            Ok(self
                .sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone())
        }

        async fn records(
            &self,
            session: &SessionKey,
            limit: usize,
            before: Option<i64>,
        ) -> Result<Vec<agi_protocol::Record>, agi_engine::EngineError> {
            if self
                .archived
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .contains(session)
            {
                return Err(agi_engine::EngineError::UnknownSession(session.clone()));
            }
            let known = self
                .sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .iter()
                .any(|item| item.key == *session);
            if !known {
                return Err(agi_engine::EngineError::UnknownSession(session.clone()));
            }
            let mut page = self
                .records
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(session)
                .cloned()
                .unwrap_or_default();
            if let Some(before) = before {
                page.retain(|record| record.seq < before);
            }
            if page.len() > limit {
                page = page.split_off(page.len() - limit);
            }
            Ok(page)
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

        async fn answer(&self, _id: &str, _answer: Answer) -> Result<(), agi_engine::EngineError> {
            Ok(())
        }

        async fn set_model(
            &self,
            _session: &SessionKey,
            _model: &str,
        ) -> Result<(), agi_engine::EngineError> {
            Ok(())
        }

        async fn set_permission(
            &self,
            _session: &SessionKey,
            _preset: &str,
        ) -> Result<(), agi_engine::EngineError> {
            Ok(())
        }

        fn subscribe(&self) -> broadcast::Receiver<EngineEvent> {
            self.events.subscribe()
        }

        async fn create(&self, _cwd: Option<&str>) -> Result<SessionKey, agi_engine::EngineError> {
            let id = self.next.fetch_add(1, Ordering::Relaxed);
            let key = SessionKey::new(EngineId::Dsh, format!("s{id}"));
            self.sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(Session::bare(key.clone(), 1));
            Ok(key)
        }

        async fn background_tasks(
            &self,
            session: &SessionKey,
        ) -> Result<Vec<agi_engine::BackgroundTask>, agi_engine::EngineError> {
            let known = self
                .sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .iter()
                .any(|item| item.key == *session);
            if !known {
                return Err(agi_engine::EngineError::UnknownSession(session.clone()));
            }
            Ok(vec![agi_engine::BackgroundTask {
                id: "job-1".to_string(),
                kind: "bash".to_string(),
                label: "npm test".to_string(),
                status: agi_engine::BackgroundTaskStatus::Running,
                started_at: 1_700_000_000_000,
                finished_at: None,
                detail: None,
                exit_code: None,
            }])
        }
    }

    fn sample_record(seq: i64, kind: RecordKind, text: &str) -> agi_protocol::Record {
        agi_protocol::Record {
            seq,
            time: seq * 1_000,
            turn: Some(1),
            step: None,
            kind,
            text: Some(text.to_string()),
            tool: None,
        }
    }

    fn provenance(id: &str) -> Value {
        serde_json::to_value(agi_protocol::DelegationProvenance {
            delegation_id: id.to_string(),
            route: "lan".into(),
            caller_host_id: "host-1".into(),
            caller_host_name: "Studio".into(),
            caller_engine: "dsh".into(),
            caller_session_id: "dsh:parent".into(),
            caller_title: Some("Parent".into()),
            prompt_preview: Some("修一下".into()),
        })
        .unwrap()
    }

    fn ok_result(frame: ServerFrame) -> Value {
        match frame {
            ServerFrame::Ok { result, .. } => result,
            other => panic!("expected ok, got {other:?}"),
        }
    }

    async fn until(label: &str, mut ready: impl FnMut() -> bool) {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while !ready() {
            if tokio::time::Instant::now() >= deadline {
                panic!("{label}");
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    fn focus_segment(
        phase: agi_protocol::NarrativePhase,
        focus: &str,
        ended: bool,
        kind: agi_protocol::NarrativeActionKind,
    ) -> agi_protocol::TurnNarrativeSegment {
        agi_protocol::TurnNarrativeSegment {
            segment_id: "seg".into(),
            turn: Some(1),
            anchor_seq: None,
            phase,
            focus: focus.into(),
            summary: None,
            started_at: 1,
            ended_at: ended.then_some(2),
            thinking: None,
            items: vec![agi_protocol::NarrativeAction {
                id: "a".into(),
                kind,
                status: agi_protocol::NarrativeActionStatus::Running,
                present_text: focus.into(),
                past_text: focus.into(),
                target: None,
                file_path: None,
                file_ext: None,
                line_range: None,
                added_lines: None,
                deleted_lines: None,
                started_at: 1,
                ended_at: None,
                long_running: false,
                delegation: None,
                children: Vec::new(),
                needs_gloss: false,
            }],
        }
    }

    #[test]
    fn a_focus_only_activity_update_is_throttled_until_the_stage_or_the_clock_moves() {
        use agi_protocol::{NarrativeActionKind, NarrativePhase};
        let session = SessionKey::new(EngineId::Dsh, "s");
        let mut throttles = std::collections::HashMap::new();
        let mut published = std::collections::HashMap::new();
        let ask =
            |throttles: &mut std::collections::HashMap<SessionKey, agi_layout::FocusThrottle>,
             published: &mut std::collections::HashMap<SessionKey, String>,
             segment: &agi_protocol::TurnNarrativeSegment,
             on_card: bool,
             now: i64| {
                narrative_focus_due(throttles, published, &session, segment, on_card, now)
            };
        let empty = focus_segment(
            NarrativePhase::Running,
            "",
            false,
            NarrativeActionKind::Read,
        );
        let completed = focus_segment(
            NarrativePhase::Completed,
            "done",
            false,
            NarrativeActionKind::Read,
        );
        let ended = focus_segment(
            NarrativePhase::Running,
            "reading",
            true,
            NarrativeActionKind::Read,
        );
        let off_card = focus_segment(
            NarrativePhase::Running,
            "reading",
            false,
            NarrativeActionKind::Read,
        );
        let reading = focus_segment(
            NarrativePhase::Running,
            "reading",
            false,
            NarrativeActionKind::Read,
        );
        let reading_more = focus_segment(
            NarrativePhase::Running,
            "reading more",
            false,
            NarrativeActionKind::Read,
        );
        let command = focus_segment(
            NarrativePhase::Running,
            "running a command",
            false,
            NarrativeActionKind::Command,
        );
        assert!(!ask(&mut throttles, &mut published, &empty, true, 1_000));
        assert!(!ask(
            &mut throttles,
            &mut published,
            &completed,
            true,
            1_000
        ));
        assert!(!ask(&mut throttles, &mut published, &ended, true, 1_000));
        assert!(!ask(
            &mut throttles,
            &mut published,
            &off_card,
            false,
            1_000
        ));
        assert!(ask(&mut throttles, &mut published, &reading, true, 1_000));
        for _ in 0..6 {
            assert!(
                !ask(&mut throttles, &mut published, &reading, true, 1_000),
                "an unchanged focus must not spend the throttle"
            );
        }
        assert!(
            !ask(&mut throttles, &mut published, &reading_more, true, 1_000),
            "inside one stage the relay is not published again immediately"
        );
        assert_eq!(published.get(&session).map(String::as_str), Some("reading"));
        assert!(ask(
            &mut throttles,
            &mut published,
            &reading_more,
            true,
            9_000
        ));
        assert!(ask(&mut throttles, &mut published, &command, true, 9_000));
    }

    #[tokio::test]
    async fn hello_locale_selects_the_language_of_machines_created_afterwards() {
        assert_eq!(
            narrative_locale_of("zh-Hans"),
            Some(agi_protocol::NarrativeLocale::Zh)
        );
        assert_eq!(
            narrative_locale_of("en-US"),
            Some(agi_protocol::NarrativeLocale::En)
        );
        assert_eq!(
            narrative_locale_of(" EN_GB "),
            Some(agi_protocol::NarrativeLocale::En)
        );
        assert_eq!(narrative_locale_of("fr"), None);
        let hello = ClientFrame::parse(r#"{"v":1,"type":"hello","token":"t","locale":"zh-Hans"}"#)
            .unwrap()
            .hello()
            .unwrap();
        assert_eq!(hello.locale.as_deref(), Some("zh-Hans"));

        let engine = Scripted::new();
        let core = Core::new(vec![Arc::clone(&engine) as Arc<dyn Engine>]);
        core.start().await;
        apply_hello_locale(&core, Some("en-US"));
        let english = engine.create(None).await.unwrap();
        engine.append(
            english.clone(),
            sample_record(1, RecordKind::UserMessage, "fix the tests"),
        );
        until("english focus", || {
            core.narrative_snapshot(&english)
                .segments
                .iter()
                .any(|segment| segment.focus == "Understanding your request…")
        })
        .await;

        apply_hello_locale(&core, Some("fr"));
        let ignored = engine.create(None).await.unwrap();
        engine.append(
            ignored.clone(),
            sample_record(1, RecordKind::UserMessage, "encore"),
        );
        until("unknown locale keeps english", || {
            core.narrative_snapshot(&ignored)
                .segments
                .iter()
                .any(|segment| segment.focus == "Understanding your request…")
        })
        .await;

        apply_hello_locale(&core, Some("zh-Hans"));
        let chinese = engine.create(None).await.unwrap();
        engine.append(
            chinese.clone(),
            sample_record(1, RecordKind::UserMessage, "修一下"),
        );
        until("chinese focus", || {
            core.narrative_snapshot(&chinese)
                .segments
                .iter()
                .any(|segment| segment.focus == "正在理解你的请求…")
        })
        .await;
        assert!(
            core.narrative_snapshot(&english)
                .segments
                .iter()
                .any(|segment| segment.focus == "Understanding your request…"),
            "a machine built before the locale change keeps its language"
        );
    }

    #[tokio::test]
    async fn a_delegated_session_keeps_its_narrative_after_it_leaves_the_list() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Scripted::new();
        let core = Core::new(vec![Arc::clone(&engine) as Arc<dyn Engine>]);
        core.load_preferences(dir.path().join("preferences.json"));
        core.set_remote_prefs(agi_core::RemotePrefs {
            enabled: true,
            ..agi_core::RemotePrefs::default()
        });
        core.start().await;
        let store = DeviceStore::open(dir.path().join("devices.json"), "Studio").unwrap();
        let phone = store.issue("Phone", Some("iPhone".into())).unwrap().device;
        let peer = store
            .issue("Peer", Some("peer:acct:dev:dsh".into()))
            .unwrap()
            .device;
        let other = store
            .issue("Other", Some("peer:acct:other:dsh".into()))
            .unwrap()
            .device;
        let server = MizarServer::new(Arc::clone(&core), store, "/tmp/work");

        let info = ok_result(
            server
                .call(
                    &phone,
                    None,
                    &ClientFrame::method("h", "host.info", json!({})),
                )
                .await,
        );
        let capabilities = info["plugin"]["capabilities"].as_array().unwrap();
        assert!(capabilities.iter().any(|item| item == "narrative.v1"));
        assert!(capabilities
            .iter()
            .any(|item| item == "delegation.portal.v1"));

        let malformed = server
            .call(
                &phone,
                Some(EngineId::Dsh),
                &ClientFrame::method(
                    "bad",
                    "session.create",
                    json!({ "provenance": { "delegationId": "nope" } }),
                ),
            )
            .await;
        match malformed {
            ServerFrame::Error { code, message, .. } => {
                assert_eq!(code, "MALFORMED_FRAME");
                assert!(message.contains("provenance"), "{message}");
            }
            other => panic!("malformed provenance should fail, got {other:?}"),
        }

        let created = ok_result(
            server
                .call(
                    &phone,
                    Some(EngineId::Dsh),
                    &ClientFrame::method(
                        "c",
                        "session.create",
                        json!({ "provenance": provenance("phone-1") }),
                    ),
                )
                .await,
        );
        let phone_id = created["sessionId"].as_str().unwrap().to_string();
        let phone_key: SessionKey = phone_id.parse().unwrap();
        assert_eq!(
            core.delegation_provenance(&phone_key)
                .unwrap()
                .delegation_id,
            "phone-1"
        );
        assert!(!server.peer_owns(&peer, &phone_key));

        let peer_created = ok_result(
            server
                .call(
                    &peer,
                    Some(EngineId::Dsh),
                    &ClientFrame::method(
                        "p",
                        "session.create",
                        json!({
                            "cwd": "/tmp/work",
                            "provenance": provenance("peer-1"),
                        }),
                    ),
                )
                .await,
        );
        let peer_id = peer_created["sessionId"].as_str().unwrap().to_string();
        let peer_key: SessionKey = peer_id.parse().unwrap();
        assert!(server.peer_owns(&peer, &peer_key));
        assert!(!server.peer_owns(&other, &peer_key));
        assert_eq!(
            core.delegation_provenance(&peer_key).unwrap().delegation_id,
            "peer-1"
        );

        engine.append(
            phone_key.clone(),
            sample_record(1, RecordKind::UserMessage, "修一下"),
        );
        engine.append(
            phone_key.clone(),
            sample_record(2, RecordKind::AssistantMessage, "改好了"),
        );
        until("narrative segments", || {
            !core.narrative_snapshot(&phone_key).segments.is_empty()
        })
        .await;

        let listed = ok_result(
            server
                .call(
                    &phone,
                    Some(EngineId::Dsh),
                    &ClientFrame::method("list", "session.list", json!({})),
                )
                .await,
        );
        let row = listed["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["sessionId"] == phone_id)
            .expect("the created session is listed");
        assert_eq!(row["provenance"]["delegationId"], "phone-1");

        let narrative = ok_result(
            server
                .call(
                    &phone,
                    Some(EngineId::Dsh),
                    &ClientFrame::method(
                        "n",
                        "session.narrative",
                        json!({ "sessionId": phone_id }),
                    ),
                )
                .await,
        );
        assert_eq!(narrative["sessionId"], phone_id);
        assert!(!narrative["segments"].as_array().unwrap().is_empty());
        assert_eq!(narrative["provenance"]["delegationId"], "phone-1");

        let messages = ok_result(
            server
                .call(
                    &phone,
                    Some(EngineId::Dsh),
                    &ClientFrame::method("m", "session.messages", json!({ "sessionId": phone_id })),
                )
                .await,
        );
        let rendered = serde_json::to_string(&messages).unwrap();
        assert!(rendered.contains("修一下"), "{rendered}");
        assert!(!messages["narratives"].as_array().unwrap().is_empty());
        assert_eq!(messages["provenance"]["delegationId"], "phone-1");

        engine.archive(phone_key.clone());
        until("session leaves the live list", || {
            !core
                .snapshot()
                .sessions
                .iter()
                .any(|session| session.key == phone_key)
        })
        .await;

        let archived_narrative = ok_result(
            server
                .call(
                    &phone,
                    Some(EngineId::Dsh),
                    &ClientFrame::method(
                        "n2",
                        "session.narrative",
                        json!({ "sessionId": phone_id }),
                    ),
                )
                .await,
        );
        assert!(!archived_narrative["segments"]
            .as_array()
            .unwrap()
            .is_empty());
        assert_eq!(archived_narrative["provenance"]["delegationId"], "phone-1");

        let archived_messages = ok_result(
            server
                .call(
                    &phone,
                    Some(EngineId::Dsh),
                    &ClientFrame::method(
                        "m2",
                        "session.messages",
                        json!({ "sessionId": phone_id }),
                    ),
                )
                .await,
        );
        let archived_rendered = serde_json::to_string(&archived_messages).unwrap();
        assert!(archived_rendered.contains("修一下"), "{archived_rendered}");
        assert!(!archived_messages["narratives"]
            .as_array()
            .unwrap()
            .is_empty());
        assert_eq!(archived_messages["provenance"]["delegationId"], "phone-1");

        let after = ok_result(
            server
                .call(
                    &phone,
                    Some(EngineId::Dsh),
                    &ClientFrame::method("list2", "session.list", json!({})),
                )
                .await,
        );
        assert!(after["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["sessionId"] != phone_id));

        let missing = server
            .call(
                &phone,
                Some(EngineId::Dsh),
                &ClientFrame::method(
                    "gone",
                    "session.narrative",
                    json!({ "sessionId": "dsh:missing" }),
                ),
            )
            .await;
        match missing {
            ServerFrame::Error { code, message, .. } => {
                assert_eq!(code, "REMOTE_ERROR");
                assert_eq!(message, "UNKNOWN_SESSION");
            }
            other => panic!("an unknown session should fail, got {other:?}"),
        }
        let missing_messages = server
            .call(
                &phone,
                Some(EngineId::Dsh),
                &ClientFrame::method(
                    "gone-m",
                    "session.messages",
                    json!({ "sessionId": "dsh:missing" }),
                ),
            )
            .await;
        assert!(
            matches!(missing_messages, ServerFrame::Error { .. }),
            "a random id is still an error, got {missing_messages:?}"
        );
    }

    #[tokio::test]
    async fn session_narrative_heals_a_corrupt_snapshot_before_the_cache_has_records() {
        use agi_protocol::{
            NarrativeAction, NarrativeActionKind, NarrativeActionStatus, NarrativeActiveAnswer,
            NarrativePhase, NarrativeThinking, SessionNarrativeSnapshot, TurnNarrativeSegment,
        };

        let dir = tempfile::tempdir().unwrap();
        let engine = Scripted::new();
        let key = SessionKey::new(EngineId::Dsh, "ses_d67391b83ffddal2IkO4E8AvG9");
        engine.insert_session(Session::bare(key.clone(), 1));
        let prefix = "截至 **22:53";
        let mut full = String::from(prefix);
        while full.chars().count() < 425 {
            full.push('答');
        }
        let user = agi_protocol::Record {
            seq: 450,
            time: 45_000,
            turn: Some(45),
            step: None,
            kind: RecordKind::UserMessage,
            text: Some("现在几点".to_string()),
            tool: None,
        };
        let assistant = agi_protocol::Record {
            seq: 453,
            time: 45_300,
            turn: Some(45),
            step: None,
            kind: RecordKind::AssistantMessage,
            text: Some(full.clone()),
            tool: None,
        };
        let turn_end = agi_protocol::Record {
            seq: 454,
            time: 45_400,
            turn: Some(45),
            step: None,
            kind: RecordKind::TurnEnd,
            text: Some("success".to_string()),
            tool: None,
        };
        engine.stage(key.clone(), user);
        engine.stage(
            key.clone(),
            agi_protocol::Record {
                seq: 451,
                time: 45_100,
                turn: Some(45),
                step: None,
                kind: RecordKind::ToolCall,
                text: None,
                tool: Some(agi_protocol::domain::ToolInfo {
                    call_id: "c1".to_string(),
                    name: "bash".to_string(),
                    arguments: Some(r#"{"command":"date"}"#.to_string()),
                    output: None,
                }),
            },
        );
        engine.stage(key.clone(), assistant);
        engine.stage(key.clone(), turn_end);

        let core = Core::new(vec![Arc::clone(&engine) as Arc<dyn Engine>]);
        core.load_preferences(dir.path().join("preferences.json"));
        core.start().await;
        assert!(
            core.snapshot()
                .sessions
                .iter()
                .any(|session| session.key == key),
            "the idle session is listed before the narrative read"
        );
        assert!(core.retained_records(&key).is_empty());

        let snapshot = SessionNarrativeSnapshot {
            session_id: key.to_string(),
            revision: 4,
            segments: vec![
                TurnNarrativeSegment {
                    segment_id: "turn-9-seg-0".to_string(),
                    turn: Some(9),
                    anchor_seq: Some(90),
                    phase: NarrativePhase::Running,
                    focus: "正在执行".to_string(),
                    summary: None,
                    started_at: 9_000,
                    ended_at: None,
                    thinking: Some(NarrativeThinking {
                        active: true,
                        started_at: Some(9_000),
                        elapsed_ms: None,
                    }),
                    items: vec![NarrativeAction {
                        id: "act-cmd".to_string(),
                        kind: NarrativeActionKind::Command,
                        status: NarrativeActionStatus::Running,
                        present_text: "正在执行 date".to_string(),
                        past_text: "已执行 date".to_string(),
                        target: None,
                        file_path: None,
                        file_ext: None,
                        line_range: None,
                        added_lines: None,
                        deleted_lines: None,
                        started_at: 9_100,
                        ended_at: None,
                        long_running: true,
                        delegation: None,
                        children: Vec::new(),
                        needs_gloss: false,
                    }],
                },
                TurnNarrativeSegment {
                    segment_id: "turn-45-seg-0".to_string(),
                    turn: Some(45),
                    anchor_seq: None,
                    phase: NarrativePhase::Running,
                    focus: "正在回答".to_string(),
                    summary: None,
                    started_at: 45_000,
                    ended_at: None,
                    thinking: Some(NarrativeThinking {
                        active: true,
                        started_at: Some(45_000),
                        elapsed_ms: None,
                    }),
                    items: Vec::new(),
                },
            ],
            active_answer: Some(NarrativeActiveAnswer {
                segment_id: "turn-45-seg-0".to_string(),
                turn: Some(45),
                text: prefix.to_string(),
                final_: true,
            }),
            provenance: None,
        };
        core.narrative_store()
            .save_snapshot(&key, &snapshot)
            .unwrap();

        let store = DeviceStore::open(dir.path().join("devices.json"), "Studio").unwrap();
        let phone = store.issue("Phone", Some("iPhone".into())).unwrap().device;
        let server = MizarServer::new(Arc::clone(&core), store, "/tmp/work");
        let narrative = ok_result(
            server
                .call(
                    &phone,
                    Some(EngineId::Dsh),
                    &ClientFrame::method(
                        "n",
                        "session.narrative",
                        json!({ "sessionId": key.to_string() }),
                    ),
                )
                .await,
        );
        assert_eq!(narrative["activeAnswer"]["text"], json!(full));
        assert_eq!(narrative["activeAnswer"]["final"], json!(true));
        let segments = narrative["segments"].as_array().unwrap();
        assert!(segments.iter().all(|segment| {
            !matches!(
                segment["phase"].as_str(),
                Some("starting" | "running" | "waiting_approval" | "waiting_user")
            )
        }));
        assert!(segments
            .iter()
            .all(|segment| !segment["anchorSeq"].is_null()));
        assert_eq!(segments[1]["anchorSeq"], json!(450));
        let stored = core.narrative_store().load_snapshot(&key).unwrap();
        assert_eq!(stored.revision, 5);
        assert_eq!(stored.active_answer.unwrap().text, full);

        let again = ok_result(
            server
                .call(
                    &phone,
                    Some(EngineId::Dsh),
                    &ClientFrame::method(
                        "n2",
                        "session.narrative",
                        json!({ "sessionId": key.to_string() }),
                    ),
                )
                .await,
        );
        assert_eq!(again["revision"], json!(5));
    }

    #[tokio::test]
    async fn session_background_tasks_returns_the_job_list_and_refuses_a_bad_session() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Scripted::new();
        let core = Core::new(vec![Arc::clone(&engine) as Arc<dyn Engine>]);
        core.start().await;
        let store = DeviceStore::open(dir.path().join("devices.json"), "Studio").unwrap();
        let phone = store.issue("Phone", Some("iPhone".into())).unwrap().device;
        let peer = store
            .issue("Peer", Some("peer:acct:dev:dsh".into()))
            .unwrap()
            .device;
        let server = MizarServer::new(Arc::clone(&core), store, "/tmp/work");

        let missing_id = server
            .call(
                &phone,
                Some(EngineId::Dsh),
                &ClientFrame::method("bad", "session.backgroundTasks", json!({})),
            )
            .await;
        match missing_id {
            ServerFrame::Error { code, message, .. } => {
                assert_eq!(code, "MALFORMED_FRAME");
                assert!(message.contains("sessionId"), "{message}");
            }
            other => panic!("a frame with no session id should fail, got {other:?}"),
        }

        let created = ok_result(
            server
                .call(
                    &phone,
                    Some(EngineId::Dsh),
                    &ClientFrame::method(
                        "c",
                        "session.create",
                        json!({ "provenance": provenance("phone-1") }),
                    ),
                )
                .await,
        );
        let session_id = created["sessionId"].as_str().unwrap();

        let listed = ok_result(
            server
                .call(
                    &phone,
                    Some(EngineId::Dsh),
                    &ClientFrame::method(
                        "jobs",
                        "session.backgroundTasks",
                        json!({ "sessionId": session_id }),
                    ),
                )
                .await,
        );
        assert_eq!(listed["sessionId"], session_id);
        let tasks = listed["tasks"].as_array().unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0]["id"], "job-1");
        assert_eq!(tasks[0]["kind"], "bash");
        assert_eq!(tasks[0]["label"], "npm test");
        assert_eq!(tasks[0]["status"], "running");
        assert_eq!(tasks[0]["startedAt"], 1_700_000_000_000i64);
        assert!(tasks[0]["finishedAt"].is_null());
        assert!(tasks[0]["detail"].is_null());
        assert!(tasks[0]["exitCode"].is_null());

        let unknown = server
            .call(
                &phone,
                Some(EngineId::Dsh),
                &ClientFrame::method(
                    "gone",
                    "session.backgroundTasks",
                    json!({ "sessionId": "dsh:missing" }),
                ),
            )
            .await;
        match unknown {
            ServerFrame::Error { code, message, .. } => {
                assert_eq!(code, "REMOTE_ERROR");
                assert!(message.contains("unknown session"), "{message}");
            }
            other => panic!("an unknown session should fail, got {other:?}"),
        }

        let foreign = server
            .call(
                &peer,
                Some(EngineId::Dsh),
                &ClientFrame::method(
                    "peer",
                    "session.backgroundTasks",
                    json!({ "sessionId": session_id }),
                ),
            )
            .await;
        match foreign {
            ServerFrame::Error { code, .. } => assert_eq!(code, "MALFORMED_FRAME"),
            other => panic!("a peer that does not own the session should fail, got {other:?}"),
        }

        let wrong_scope = server
            .call(
                &phone,
                Some(EngineId::Claude),
                &ClientFrame::method(
                    "scope",
                    "session.backgroundTasks",
                    json!({ "sessionId": session_id }),
                ),
            )
            .await;
        match wrong_scope {
            ServerFrame::Error { code, .. } => assert_eq!(code, "MALFORMED_FRAME"),
            other => panic!("a Claude-scoped connection should not read DSH, got {other:?}"),
        }

        let no_engine = server
            .call(
                &phone,
                None,
                &ClientFrame::method(
                    "engine",
                    "session.backgroundTasks",
                    json!({ "sessionId": "claude:abc" }),
                ),
            )
            .await;
        match no_engine {
            ServerFrame::Error { code, message, .. } => {
                assert_eq!(code, "REMOTE_ERROR");
                assert!(message.contains("no engine"), "{message}");
            }
            other => panic!("a missing engine should fail, got {other:?}"),
        }
    }
}
