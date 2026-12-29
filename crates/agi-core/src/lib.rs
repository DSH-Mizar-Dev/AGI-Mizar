//! The kernel.
//!
//! Holds one of each engine, keeps the state every client reads, and answers the
//! local API. It owns no transport and no window: the HTTP server lives in
//! [`server`], the DSH link socket is handed to the adapter, and a Tauri shell
//! would embed this same [`Core`] behind a window.
//!
//! ### Why state is aggregated here
//!
//! Three engines update at three different rates through three mechanisms. A
//! client that had to ask each one separately would need three code paths, three
//! failure modes and three notions of "latest". The kernel subscribes to all of
//! them once, keeps one ordered view, and pushes one event stream — so the UI has
//! exactly one source of truth and one place to be wrong.
//!
//! ### What is deliberately not here
//!
//! No full session-log persistence. The kernel is a live view of what the
//! engines report; the session logs are the engines' own durable record, and a
//! second copy would be a second truth. The exceptions belong to this app: the
//! window's preferences, the narrative-judge settings, and the light narrative
//! snapshots (wording and delegation provenance, never raw tool output).

// Tests sit next to the code they exercise, which occasionally puts a helper
// below a `mod tests`; clippy's default order is not this file's order.
#![allow(clippy::items_after_test_module)]

pub mod account;
pub mod app_icons;
#[cfg(target_os = "macos")]
pub mod computer_use;
#[cfg(target_os = "macos")]
pub mod computer_use_enrollment;
#[cfg(target_os = "macos")]
mod computer_use_events;
#[cfg(target_os = "macos")]
mod computer_use_peer;
pub mod dataset;
pub mod dependencies;
pub mod developer;
pub mod endpoint;
pub mod local_agent;
pub mod models;
mod narrative_hub;
pub mod narrative_store;
pub mod narrator_prefs;
pub mod peer;
pub mod plugin;
pub mod relay_probe;
pub mod remote;
pub mod remote_health;
pub mod server;
pub mod tools;

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use agi_engine::{Engine, EngineError, EngineEvent};
use agi_layout::model::{Backend, LabelMap, ModelManifest};
use agi_layout::{facts_from_turn, Item, JournalEntry, Layout, LayoutService, Live, StateMachine};
pub use agi_protocol::api::AppUpdateView as UpdateInfoDto;
use agi_protocol::api::{
    ApiError, ApiEvent, Command, CommandResponse, DshPluginView, EngineStatus, ModelCheckView,
    OnboardingView, RemotePeerView, SelfHostDesktopsView, ServerView, SkippedUpdates,
    StateSnapshot, UsageOverview, DSH_PLUGIN_MIN_VERSION,
};
pub use agi_protocol::api::{AppUpdateView, ReleaseNoteEntry};
use agi_protocol::domain::{Interaction, Record, RecordKind, Session, SessionKey};
use agi_protocol::engine::EngineId;
use agi_protocol::state_frame::HEARTBEAT_MS;
use agi_protocol::{SessionState, StateFrame};
use models::{ModelEvent, ModelService};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::broadcast;

/// How many events a slow subscriber may fall behind before it is told it missed
/// some. A window that lags is better than a window that blocks the kernel.
const EVENT_BUFFER: usize = 1_024;

/// Records kept per session in the aggregated view.
const MAX_RECORDS: usize = 2_000;

/// How often the background task asks npm for a new `dsh-mizar`.
///
/// Six hours: a plugin release is not a security patch, and every launch already
/// checks once. The number is small enough that a laptop left open for a day
/// notices, large enough that a window polled every five seconds never does.
const DSH_PLUGIN_CHECK_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);

/// How often a local Mizarllm install checks for a newer model.
const MODEL_CHECK_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);

/// How often the host compares bridge health that has no engine event.
///
/// Two seconds is one poll of the process-presence cache, not one process scan:
/// opening or closing Codex/Claude changes a fact no adapter may announce, and
/// the phone should see it before its next manual refresh.
const ENGINE_STATUS_CHECK_INTERVAL: Duration = Duration::from_secs(2);

/// The last bridge-health snapshot the host pushed or seeded.
///
/// `initialized` is separate from an empty map so a late-mounted engine is a
/// real change after the first scan, while the first scan itself is quiet.
#[derive(Default)]
struct EngineStatusWatch {
    initialized: bool,
    statuses: HashMap<EngineId, EngineStatus>,
}

fn same_engine_presence(left: &EngineStatus, right: &EngineStatus) -> bool {
    left.engine == right.engine
        && left.connected == right.connected
        && left.available == right.available
        && left.configured == right.configured
        && left.engaged == right.engaged
        && left.capabilities == right.capabilities
        && left.detail == right.detail
}

/// Epoch milliseconds, for the plugin view's "last checked".
fn epoch_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0)
}

/// The state every client reads.
#[derive(Default)]
struct Store {
    sessions: BTreeMap<SessionKey, Session>,
    records: HashMap<SessionKey, VecDeque<Record>>,
    /// Opaque per-session history identities for callers that need to notice
    /// a same-seq record replacement without re-reading every message.
    ///
    /// A random value rather than a reset-prone counter keeps comparisons safe
    /// across Core restarts. The value is minted when a different retained
    /// record replaces a sequence already in `records`, and later ordinary
    /// appends leave it in place.
    history_revisions: HashMap<SessionKey, String>,
    interactions: BTreeMap<String, Interaction>,
    /// Which engine asked for each interaction, so an answer goes to the right
    /// adapter. An interaction carries its session only when the engine had one.
    interaction_engine: HashMap<String, EngineId>,
}

/// The kernel.
/// What the window remembers between launches.
///
/// The page's origin changes with the kernel's port, so the browser's own
/// storage cannot hold this; it lives beside the device roster instead.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Preferences {
    #[serde(default = "default_theme")]
    pub theme: String,
    #[serde(default = "default_accent")]
    pub accent: String,
    /// Whether the first-run guide has been completed.
    #[serde(default)]
    pub onboarding: Onboarding,
    /// Which agents the operator said yes to.
    #[serde(default)]
    pub engines: EnginePrefs,
    /// Whether this install shares its turns to improve Mizarllm.
    #[serde(default)]
    pub dataset: DatasetPrefs,
    /// Whether this computer accepts remote peers, and where they may work.
    #[serde(default)]
    pub remote: RemotePrefs,
    /// Which relay this install talks to: the official service or the
    /// operator's own. Missing from an old file means the official service.
    #[serde(default)]
    pub server: ServerPrefs,
    /// Switches for the built-in tools the toolbox lists.
    #[serde(default)]
    pub tools: tools::ToolPrefs,
    #[serde(default)]
    pub skipped_updates: SkippedUpdates,
}

/// The guide revision this build ships.
///
/// A stored `onboarding.done` is only "done" when it was written at this
/// version: the 0.2.0 build inserts the server step and changes which steps a
/// self-hosted install walks, so an older guide is replayed with the settings
/// that are already stored.
pub const GUIDE_VERSION: &str = "0.2.0";

/// Which relay this install talks to.
///
/// `mode` is a string rather than an enum so a file written by a newer build
/// still loads here: an unknown mode is treated as official (the safe default)
/// instead of failing the whole preference file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerPrefs {
    /// `official` or `selfHosted`.
    #[serde(default = "default_server_mode")]
    pub mode: String,
    /// The self-hosted origin, `https://host[:port]`; empty in official mode.
    #[serde(default)]
    pub origin: String,
    /// The server PIN for the desktop list. Never returned by the API.
    #[serde(default)]
    pub pin: String,
}

impl Default for ServerPrefs {
    fn default() -> Self {
        Self {
            mode: default_server_mode(),
            origin: String::new(),
            pin: String::new(),
        }
    }
}

impl ServerPrefs {
    /// Whether this install talks to a relay the operator runs.
    pub fn is_self_hosted(&self) -> bool {
        self.mode == "selfHosted"
    }

    /// The stored origin without a trailing slash, for comparisons.
    pub fn origin_trimmed(&self) -> &str {
        self.origin.trim().trim_end_matches('/')
    }
}

fn default_server_mode() -> String {
    "official".to_string()
}

/// One computer this install may delegate to.
///
/// The two routes name it differently: the account calls it a device id, the
/// self-hosted peer list calls it the host-issued peer id. Both are opaque to
/// the call sites below, which only need to find it and ask whether it is up.
struct PeerTarget {
    device_id: String,
    name: String,
    online: bool,
}

/// One LAN peer seen in the last few seconds.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LanPeer {
    pub device_id: String,
    pub name: String,
    pub address: String,
    pub port: u16,
    pub certificate_fingerprint: String,
    pub last_seen_ms: i64,
}

/// How long a beacon keeps a LAN peer "online".
const LAN_PEER_TTL_MS: i64 = 20_000;

/// What this computer allows a same-account peer to do.
///
/// The master switch is still off for an install that never opted in, so a
/// machine upgrading into this build does not start accepting remote work on
/// its own. Once the operator turns it on, every DSH workspace is open by
/// default: a rebuild replaces the app bundle (and on Windows can reset the
/// preference file), and a peer that was mid-session must not lose the ability
/// to reach the workspace it was already using. Operators who want a narrow
/// list turn this off and fill in `workspaces`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemotePrefs {
    /// The master switch for accepting peer work.
    #[serde(default)]
    pub enabled: bool,
    /// Whether a peer on the same LAN may connect (free).
    #[serde(default)]
    pub allow_lan: bool,
    /// Whether a peer through the relay may connect (paid).
    #[serde(default)]
    pub allow_wan: bool,
    /// Whether every DSH workspace is open to a peer, ignoring `workspaces`.
    ///
    /// Missing from an old file means the same as a fresh install: open once
    /// remote work is enabled. A file that explicitly says `false` is honored.
    #[serde(default = "default_true")]
    pub allow_all_workspaces: bool,
    /// Whether a subagent session this computer delegated is archived once its
    /// task settles.
    ///
    /// On for a fresh install *and* for a file that predates the switch: the
    /// point of the option is that nobody has to discover it to stop collecting
    /// one session per delegated task, and an existing operator who updates
    /// asked for the same behaviour. A stored `false` is honoured.
    #[serde(default = "default_true")]
    pub auto_archive: bool,
    /// Workspace paths a peer may start a session in.
    #[serde(default)]
    pub workspaces: Vec<String>,
    /// Devices explicitly refused, even when their token is valid.
    #[serde(default)]
    pub blocked: Vec<String>,
}

impl Default for RemotePrefs {
    fn default() -> Self {
        Self {
            enabled: false,
            allow_lan: false,
            allow_wan: false,
            allow_all_workspaces: true,
            auto_archive: true,
            workspaces: Vec::new(),
            blocked: Vec::new(),
        }
    }
}

/// What the operator chose about anonymous session sharing.
///
/// Off by default for every install that never saw the guide step: an existing
/// machine upgrading into this build must not start uploading because a field
/// defaulted the wrong way.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DatasetPrefs {
    /// The operator's answer. The guide writes `true` when the (pre-ticked)
    /// switch is left on, and the settings page can turn it off later.
    #[serde(default)]
    pub enabled: bool,
    /// Which version of the consent copy they saw; `0` means never asked.
    #[serde(default)]
    pub policy_version: u32,
    /// When the answer last changed, epoch milliseconds.
    #[serde(default)]
    pub since: Option<i64>,
    /// Random per-install id, never derived from the account. It keys the
    /// pseudonym of every session and is the only way two uploaded turns can be
    /// known to belong to the same session.
    #[serde(default)]
    pub install_id: String,
    /// Project names (the last path component) never shared.
    #[serde(default)]
    pub excluded_projects: Vec<String>,
    /// Engine-scoped session ids whose history has already been walked.
    #[serde(default)]
    pub backfilled: Vec<String>,
}

/// The guide's own state.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Onboarding {
    #[serde(default)]
    pub done: bool,
    /// The guide revision that was completed. Missing means a build that
    /// predates the field, which is exactly the case that has to replay.
    #[serde(rename = "guideVersion", default)]
    pub guide_version: String,
}

impl Onboarding {
    /// Whether the stored answer was written by the guide this build ships.
    pub fn is_complete(&self) -> bool {
        self.done && self.guide_version == GUIDE_VERSION
    }
}

/// Which agents were configured, by the guide or from an agent page.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EnginePrefs {
    #[serde(default)]
    pub dsh: bool,
    #[serde(default)]
    pub claude: bool,
    #[serde(default)]
    pub codex: bool,
    #[serde(default)]
    pub opencode: bool,
    #[serde(default)]
    pub grok: bool,
    #[serde(default)]
    pub antigravity: bool,
}

impl EnginePrefs {
    fn get(&self, engine: EngineId) -> bool {
        match engine {
            EngineId::Dsh => self.dsh,
            EngineId::Claude => self.claude,
            EngineId::Codex => self.codex,
            EngineId::Opencode => self.opencode,
            EngineId::Grok => self.grok,
            EngineId::Antigravity => self.antigravity,
        }
    }

    fn set(&mut self, engine: EngineId, enabled: bool) {
        match engine {
            EngineId::Dsh => self.dsh = enabled,
            EngineId::Claude => self.claude = enabled,
            EngineId::Codex => self.codex = enabled,
            EngineId::Opencode => self.opencode = enabled,
            EngineId::Grok => self.grok = enabled,
            EngineId::Antigravity => self.antigravity = enabled,
        }
    }
}

/// A setting whose absence should open the feature rather than close it.
fn default_true() -> bool {
    true
}

fn default_theme() -> String {
    "system".to_string()
}

fn default_accent() -> String {
    "mizar".to_string()
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            theme: default_theme(),
            accent: default_accent(),
            onboarding: Onboarding::default(),
            engines: EnginePrefs::default(),
            dataset: DatasetPrefs::default(),
            remote: RemotePrefs::default(),
            server: ServerPrefs::default(),
            tools: tools::ToolPrefs::default(),
            skipped_updates: SkippedUpdates::default(),
        }
    }
}

/// Read a preference file, when there is one this build can parse.
///
/// Public because the window decides its tunnel target before the kernel boots:
/// both callers must read the same file with the same tolerances (a file from a
/// newer build must not take the app down).
pub fn read_preferences(path: &std::path::Path) -> Option<Preferences> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str::<Preferences>(&text).ok()
}

/// Normalise a workspace path for the remote-policy comparison.
///
/// A delegating peer spells the same directory the way its own platform does:
/// Windows accepts both separators and is case-insensitive, macOS may hand back
/// a path with or without the trailing slash. Comparing the raw strings means a
/// legitimate delegation is refused as "not in the allowlist", so separators
/// are folded, trailing separators dropped, and (on Windows) the case folded.
fn normalize_workspace(path: &str) -> String {
    let mut normalised = path.replace('\\', "/");
    while normalised.len() > 1 && normalised.ends_with('/') {
        normalised.pop();
    }
    if cfg!(windows) {
        normalised = normalised.to_lowercase();
    }
    normalised
}

/// Run the `agi-remote` installer next to this executable, without a shell.
pub(crate) fn run_remote_installer(
    uninstall: bool,
    profile: Option<&str>,
    dry_run: bool,
    agents: Option<&str>,
) -> CommandResponse {
    let path = std::env::var("AGI_REMOTE_BIN")
        .ok()
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::current_exe()
                .ok()
                .and_then(|exe| find_remote_installer(&exe))
        })
        .filter(|path| path.is_file());
    let Some(path) = path else {
        return CommandResponse::error(
            "REMOTE_INSTALLER_MISSING",
            "agi-remote is not beside this app; install it first or set AGI_REMOTE_BIN",
        );
    };
    let mut command = agi_platform::std_command(path);
    // Pin the DSH home the kernel reads onto the installer. A GUI launch on
    // Windows has no HOME, so without this the two could resolve different
    // profiles; `agi_platform::dsh_home()` is the same resolution the kernel's
    // plugin reader uses.
    command.env("DSH_HOME", agi_platform::dsh_home());
    command.arg(if uninstall { "uninstall" } else { "install" });
    if let Some(profile) = profile {
        command.arg("--profile").arg(profile);
    }
    // Narrowing the run matters for the automatic repair: it must fix the
    // agent whose entry went stale, not re-create one somebody removed.
    if let Some(agents) = agents {
        command.arg("--agents").arg(agents);
    }
    if dry_run {
        command.arg("--dry-run");
    }
    match command.output() {
        Ok(output) => {
            let stdout = String::from_utf8_lossy(&output.stdout).to_string();
            let stderr = String::from_utf8_lossy(&output.stderr).to_string();
            if output.status.success() {
                CommandResponse::ok(json!({ "stdout": stdout, "stderr": stderr }))
            } else {
                CommandResponse::error(
                    "REMOTE_INSTALLER_FAILED",
                    format!("{}{}", stdout, stderr).trim().to_string(),
                )
            }
        }
        Err(error) => CommandResponse::error("REMOTE_INSTALLER_FAILED", error.to_string()),
    }
}

/// Find the `agi-remote` sidecar beside a packaged app.
///
/// The sidecar is staged in three layouts, all of which are checked:
/// - next to the executable (a dev `cargo build` puts it beside `agi-mizar.exe`);
/// - under `bin/` (the Windows bundler maps `resources/bin` there);
/// - under `../Resources/bin` (the macOS `.app` bundle layout).
pub(crate) fn find_remote_installer(exe: &std::path::Path) -> Option<std::path::PathBuf> {
    let parent = exe.parent()?;
    [
        parent.join("agi-remote"),
        parent.join("agi-remote.exe"),
        parent.join("bin/agi-remote"),
        parent.join("bin/agi-remote.exe"),
        parent.join("../Resources/bin/agi-remote"),
        parent.join("../Resources/bin/agi-remote.exe"),
        parent.join("../Resources/agi-remote"),
        parent.join("../Resources/agi-remote.exe"),
    ]
    .into_iter()
    .find(|path| path.is_file())
    // `agi_platform::canonicalize` is `dunce` on Windows: it resolves the same
    // way but leaves out the `\\?\` verbatim prefix, which would otherwise be
    // shown to the operator in the dependency report and written into the
    // `cordis.patch.yml` that the same value is compared against.
    .and_then(|path| agi_platform::canonicalize(&path).ok().or(Some(path)))
}

/// Whether a theme name is one this window can paint.
pub fn valid_theme(theme: &str) -> bool {
    // `oled` is a window theme, not a system one: the kernel only stores it so
    // the next launch paints the same window.
    matches!(theme, "system" | "light" | "dark" | "oled")
}

/// Whether an accent name is one this window can paint.
pub fn valid_accent(accent: &str) -> bool {
    matches!(
        accent,
        "mizar" | "indigo" | "emerald" | "coral" | "graphite"
    )
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ShellSettingsDto {
    pub launch_at_login: bool,
    pub show_dock_icon: bool,
    pub tray_menu_only: bool,
    pub available: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ShellSettingsPatchDto {
    #[serde(default)]
    pub launch_at_login: Option<bool>,
    #[serde(default)]
    pub show_dock_icon: Option<bool>,
    #[serde(default)]
    pub tray_menu_only: Option<bool>,
}

#[async_trait::async_trait]
pub trait ShellBridge: Send + Sync {
    async fn settings(&self) -> Result<ShellSettingsDto, String>;
    async fn update_settings(
        &self,
        patch: ShellSettingsPatchDto,
    ) -> Result<ShellSettingsDto, String>;
    async fn update_info(&self) -> UpdateInfoDto;
    async fn check_updates(&self) -> UpdateInfoDto;
    async fn install_update(&self) -> Result<(), String>;
}

pub type AppearanceObserver = Arc<dyn Fn(&str, &str) + Send + Sync>;

/// Installs the Claude Code hooks, from whatever knows where the shim is.
type HookInstaller = Arc<dyn Fn() -> Result<(), String> + Send + Sync>;

/// Looks for agents again, given the ones already hosted.
type RescanFn =
    Arc<dyn Fn(&[EngineId]) -> (Vec<Arc<dyn Engine>>, HashMap<EngineId, String>) + Send + Sync>;

/// One turn's streamed intervals, as a phone that missed them can read them back.
///
/// The live state channel is "what now"; this is "what happened", so a phone that
/// was disconnected while the turn ran can rebuild the turn instead of finding an
/// empty interval and a hole in the conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamReplay {
    /// The turn these intervals belong to, if one has started.
    pub turn: Option<u32>,
    /// The state on the wire now.
    pub state: SessionState,
    /// The interval on the wire now.
    pub interval: u32,
    /// Bytes the current interval has emitted.
    pub text_seq: u32,
    /// Every interval of the turn, oldest first.
    pub entries: Vec<JournalEntry>,
    /// Whether the oldest intervals were dropped to stay within budget.
    pub truncated: bool,
}

pub struct Core {
    engines: Vec<Arc<dyn Engine>>,
    store: RwLock<Store>,
    events: broadcast::Sender<ApiEvent>,
    version: String,
    /// The phone server, when this build has one. Attached after construction
    /// because it needs the kernel it serves.
    pairing: RwLock<Option<Arc<dyn PairingSource>>>,
    /// The phone roster, attached the same way and for the same reason.
    devices: RwLock<Option<Arc<dyn DeviceStatusSource>>>,
    preferences: RwLock<Preferences>,
    /// Where preferences are written, once a launch tells us.
    preferences_path: RwLock<Option<PathBuf>>,
    /// Application icons for the Computer Use surfaces, supplied by the window
    /// because the AppKit lookup belongs on its main thread.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    icon_provider: std::sync::OnceLock<app_icons::IconDataUriProvider>,
    shell_bridge: RwLock<Option<Arc<dyn ShellBridge>>>,
    appearance_observer: RwLock<Option<AppearanceObserver>>,
    /// The relay account this window is signed in to.
    account: account::AccountService,
    /// Delegations to same-account peers.
    remote: Arc<remote::RemoteManager>,
    /// The computers this machine paired with on a self-hosted relay.
    peers: peer::PeerStore,
    /// This machine's LAN keypair, created lazily and kept for the process.
    lan_identity: RwLock<Option<Arc<agi_lan::DeviceIdentity>>>,
    /// The account CA certificate for this LAN identity, after a fetch.
    lan_certificate: RwLock<Option<account::LanCertificateAnswer>>,
    /// Fires when the remote-peer policy changes, so live peer sockets can
    /// notice a block without waiting for their next frame.
    remote_prefs_changed: broadcast::Sender<()>,
    /// Fires when the relay choice changes, so boot can rebuild the tunnel.
    server_prefs_changed: broadcast::Sender<()>,
    /// What the last connectivity check said about the stored server's PIN.
    server_pin_required: RwLock<Option<bool>>,
    /// LAN peers seen by the beacon listener, by device id.
    lan_peers: RwLock<HashMap<String, LanPeer>>,
    /// Where the LAN certificate is cached, once boot points us at it.
    lan_certificate_path: RwLock<Option<std::path::PathBuf>>,
    /// The tunnel's own state, when this build dials a relay.
    relay_status: RwLock<Option<Arc<dyn RelayStatusSource>>>,
    /// Turn-completion judge, when this build has a model sidecar.
    ///
    /// Shadow mode by default: results are recorded and logged but nothing is
    /// published to clients until the UI asks for them.
    layout: RwLock<Option<Arc<LayoutService>>>,
    /// Judgements by `(session, turn)`, so a late result can be read back.
    layouts: Arc<Mutex<HashMap<(SessionKey, u32), Layout>>>,
    /// The model directory, the downloader and the sidecar, as one thing.
    model_service: Arc<ModelService>,
    app_update: RwLock<Option<AppUpdateView>>,
    model_check: RwLock<Option<ModelCheckView>>,
    /// The active model, when one is.
    manifest: RwLock<Option<ModelManifest>>,
    /// What each session is doing, and the interval it is on.
    states: Arc<Mutex<HashMap<SessionKey, StateMachine>>>,
    /// Sessions whose current turn began on a healthy bridge.
    ///
    /// A completion notification is a fact about the turn, not about the moment
    /// it ended: Claude's lifecycle marker may already be gone by the time the
    /// session update says `running = false`. This set records the answer at
    /// the start.
    bridged_turns: Mutex<HashSet<SessionKey>>,
    /// Turns that finished while their bridge was healthy, waiting for the
    /// phone server to take the notification decision.
    bridged_finishes: Mutex<HashSet<SessionKey>>,
    /// Host-level bridge-health baseline for silent process/config changes.
    engine_status_watch: Mutex<EngineStatusWatch>,
    /// Whether the one host-level status watcher has started.
    engine_status_watch_started: std::sync::atomic::AtomicBool,
    /// The state channel: encoded frames, one per state change or heartbeat.
    frames: broadcast::Sender<(SessionKey, Vec<u8>)>,
    /// Engines this installation knows about but could not host, and why.
    ///
    /// An agent that was never installed and one that is installed but silent
    /// are different problems; only the second is worth a reconnect.
    unavailable: RwLock<HashMap<EngineId, String>>,
    /// Engines discovered after launch, because the operator installed one
    /// while the window was open.
    late: RwLock<HashMap<EngineId, Arc<dyn Engine>>>,
    /// Installs the Claude Code hooks. The boot sequence owns this because the
    /// shim's path is a packaging fact, not a kernel one.
    claude_hooks: RwLock<Option<HookInstaller>>,
    /// Re-runs discovery. Installed by the boot sequence, which is the only
    /// thing that knows where an agent's binary might be.
    rescan: RwLock<Option<RescanFn>>,
    /// Whether the heartbeat task has been started.
    ///
    /// Starting it inside `new()` is not reliable: the kernel is constructed on
    /// the main thread, before any runtime context exists, so the ticker silently
    /// never spawns. The first emitted frame comes from the engine's async loop,
    /// which is a runtime, and that is where it starts.
    heartbeat_started: Arc<std::sync::atomic::AtomicBool>,
    /// How many phone sockets are open right now.
    ///
    /// Not "how many phones are paired": a phone in a pocket has a token and no
    /// socket, and the judge is bought with sockets. The count is what the lease
    /// in [`Core::phone_attached`] is made of.
    phone_sockets: Arc<std::sync::atomic::AtomicUsize>,
    /// When the phone count last moved.
    ///
    /// The clock the idle release measures from. Read only while the count is
    /// zero, so a phone that never arrives costs one comparison.
    phone_last_seen: Mutex<Instant>,
    /// Whether the task that watches for an idle desktop is already running.
    lease_guard: std::sync::atomic::AtomicBool,
    /// Anonymous dataset sharing: the spool, the ledger, and the wake-up signal.
    dataset: dataset::Dataset,
    /// The DSH helper plugin's last known version, and npm's answer.
    ///
    /// Kept in the kernel rather than read on every snapshot: a window polls the
    /// snapshot every five seconds, and a registry request on that cadence would
    /// be both slow and rude. The watcher and the explicit check write it.
    dsh_plugin: RwLock<DshPluginView>,
    /// One npm check or install at a time.
    ///
    /// A background check landing during a one-click update would otherwise
    /// overwrite the view with the version that is half installed.
    plugin_lock: tokio::sync::Mutex<()>,
    /// The desktop-only Computer Use broker, fully closed until a trusted
    /// desktop adapter starts it.
    #[cfg(target_os = "macos")]
    computer_use: computer_use::ComputerUseHost,
    /// The desktop shell's enable/disable path, registered once at startup.
    ///
    /// `agi-core` owns the transaction and the fail-closed rule; the shell owns
    /// TCC prompting, the broker's DSH enrollment, and the one-time native
    /// confirmation. Headless builds leave these empty and the switch degrades
    /// to the dependency check.
    computer_use_setup: RwLock<Option<tools::ComputerUseSetupHook>>,
    computer_use_teardown: RwLock<Option<tools::ComputerUseTeardownHook>>,
    computer_use_confirm: RwLock<Option<tools::ComputerUseConfirmHook>>,
    /// Why the last enable attempt fell back to off, shown on the toolbox row.
    computer_use_last_error: RwLock<Option<String>>,
    /// Three-tier narrative judge settings. The cloud key stays in that file.
    narrator_prefs: narrator_prefs::NarratorPrefsStore,
    /// Per-session narrative snapshots and delegation provenance.
    narrative_store: Arc<narrative_store::NarrativeStore>,
    /// Live narrative machines. The phone reads this channel, not state frames.
    narrative: Arc<narrative_hub::NarrativeHub>,
}

/// How long a desktop may sit with no phone attached before the judge is let go.
///
/// Five minutes: long enough that a phone switching networks or a laptop lid
/// closing and opening does not throw the model away and reload several hundred
/// megabytes, short enough that a machine somebody walked away from is not
/// holding a sidecar all night.
pub const PHONE_IDLE_RELEASE: Duration = Duration::from_secs(300);

/// The refusal every account-shaped command answers on a self-hosted relay.
const ACCOUNTS_OFF: &str = "this server is self-hosted; accounts are off";

/// Who asked for a delegation, when the caller can say.
///
/// Explicit fields win. The environment is the fallback for a tool process
/// that was not given flags. A running session with a tool still in flight is
/// the last resort, filled in by [`Core::resolve_caller`].
#[derive(Debug, Clone, Default)]
pub struct CallerHint {
    pub session_id: Option<String>,
    pub engine: Option<String>,
    pub title: Option<String>,
}

impl CallerHint {
    /// `caller_session` / `callerSession` and the engine and title beside them.
    pub fn from_command_payload(payload: &Value) -> Self {
        Self {
            session_id: payload_string(payload, &["caller_session", "callerSession"]),
            engine: payload_string(payload, &["caller_engine", "callerEngine"]),
            title: payload_string(payload, &["caller_title", "callerTitle"]),
        }
    }

    /// `AGI_MIZAR_CALLER_SESSION_ID`, `AGI_MIZAR_CALLER_ENGINE`, `AGI_MIZAR_CALLER_TITLE`.
    pub fn from_env() -> Self {
        Self {
            session_id: env_text("AGI_MIZAR_CALLER_SESSION_ID"),
            engine: env_text("AGI_MIZAR_CALLER_ENGINE"),
            title: env_text("AGI_MIZAR_CALLER_TITLE"),
        }
    }
}

fn payload_string(payload: &Value, names: &[&str]) -> Option<String> {
    names.iter().find_map(|name| {
        payload
            .get(*name)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_string)
    })
}

fn env_text(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

impl Core {
    /// Build a kernel over the given engines.
    /// Install the window's icon provider (idempotent; the first one wins).
    pub fn install_icon_provider(&self, provider: app_icons::IconDataUriProvider) {
        let _ = self.icon_provider.set(provider);
    }

    pub fn install_shell_bridge(&self, bridge: Arc<dyn ShellBridge>) {
        *self
            .shell_bridge
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(bridge);
    }

    pub fn install_appearance_observer(&self, observer: AppearanceObserver) {
        *self
            .appearance_observer
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(observer);
    }

    pub fn shell_bridge(&self) -> Option<Arc<dyn ShellBridge>> {
        self.shell_bridge
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// One `data:` URI for this bundle id, or `None` when there is no icon.
    ///
    /// Without an installed provider the plain AppKit path is used, which is
    /// what tests and a headless build see.
    pub fn app_icon_data_uri(&self, bundle_id: &str) -> Option<String> {
        match self.icon_provider.get() {
            Some(provider) => provider(bundle_id),
            None => app_icons::computer_use_app_icon_data_uri(bundle_id),
        }
    }

    pub fn new(engines: Vec<Arc<dyn Engine>>) -> Arc<Self> {
        Self::build(engines, ModelService::open(models_dir()))
    }

    /// A kernel whose models live in a directory the test just built.
    ///
    /// `MIZAR_MODEL_DIR` is process-wide, and these tests run in parallel.
    /// Pointing the service at a private directory is how two tests install
    /// different weights without racing.
    #[cfg(test)]
    fn with_model_service(
        engines: Vec<Arc<dyn Engine>>,
        model_service: Arc<ModelService>,
    ) -> Arc<Self> {
        Self::build(engines, model_service)
    }

    fn build(engines: Vec<Arc<dyn Engine>>, model_service: Arc<ModelService>) -> Arc<Self> {
        let (events, _) = broadcast::channel(EVENT_BUFFER);
        let (frame_tx, _) = broadcast::channel(EVENT_BUFFER);
        let (remote_prefs_changed, _) = broadcast::channel(8);
        let (server_prefs_changed, _) = broadcast::channel(8);
        // The judge is **not** built here. A launch with nobody listening has no
        // reason to hold a model, and the sidecar it starts is the largest thing
        // this process owns. `phone_attached` installs it, `release_judge_if_idle`
        // lets it go.
        let manifest = layout_from(&model_service);
        let narrative_store = Arc::new(narrative_store::NarrativeStore::new());
        let narrative = narrative_hub::NarrativeHub::new(Arc::clone(&narrative_store));
        let core = Arc::new(Self {
            engines,
            store: RwLock::new(Store::default()),
            events,
            version: env!("CARGO_PKG_VERSION").to_string(),
            pairing: RwLock::new(None),
            devices: RwLock::new(None),
            preferences: RwLock::new(Preferences::default()),
            preferences_path: RwLock::new(None),
            icon_provider: std::sync::OnceLock::new(),
            shell_bridge: RwLock::new(None),
            appearance_observer: RwLock::new(None),
            account: account::AccountService::new(account_base()),
            remote: remote::RemoteManager::new(),
            peers: peer::PeerStore::new(),
            lan_identity: RwLock::new(None),
            lan_certificate: RwLock::new(None),
            remote_prefs_changed: remote_prefs_changed.clone(),
            server_prefs_changed,
            server_pin_required: RwLock::new(None),
            lan_peers: RwLock::new(HashMap::new()),
            lan_certificate_path: RwLock::new(None),
            relay_status: RwLock::new(None),
            layout: RwLock::new(None),
            layouts: Arc::new(Mutex::new(HashMap::new())),
            model_service: Arc::clone(&model_service),
            app_update: RwLock::new(None),
            model_check: RwLock::new(None),
            manifest: RwLock::new(manifest),
            states: Arc::new(Mutex::new(HashMap::new())),
            bridged_turns: Mutex::new(HashSet::new()),
            bridged_finishes: Mutex::new(HashSet::new()),
            engine_status_watch: Mutex::new(EngineStatusWatch::default()),
            engine_status_watch_started: std::sync::atomic::AtomicBool::new(false),
            frames: frame_tx.clone(),
            unavailable: RwLock::new(HashMap::new()),
            late: RwLock::new(HashMap::new()),
            claude_hooks: RwLock::new(None),
            rescan: RwLock::new(None),
            heartbeat_started: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            phone_sockets: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            phone_last_seen: Mutex::new(Instant::now()),
            lease_guard: std::sync::atomic::AtomicBool::new(false),
            dataset: dataset::Dataset::default(),
            dsh_plugin: RwLock::new(plugin::initial_view()),
            plugin_lock: tokio::sync::Mutex::new(()),
            #[cfg(target_os = "macos")]
            computer_use: computer_use::ComputerUseHost::new(),
            computer_use_setup: RwLock::new(None),
            computer_use_teardown: RwLock::new(None),
            computer_use_confirm: RwLock::new(None),
            computer_use_last_error: RwLock::new(None),
            narrator_prefs: narrator_prefs::NarratorPrefsStore::new(),
            narrative_store,
            narrative: Arc::clone(&narrative),
        });
        narrative.bind_owner(Arc::downgrade(&core));
        {
            let hub = Arc::clone(&narrative);
            core.remote.set_portal_sink(Arc::new(move |update| {
                hub.on_portal(update);
            }));
        }
        // Agent interconnect's local half: the DSH this kernel hosts, attached
        // as a delegation target. It resolves the engine per call, so an agent
        // discovered after launch is picked up without a second registration.
        core.remote
            .set_local_agent(local_agent::LocalDsh::new(Arc::downgrade(&core)));
        core
    }

    /// A phone opened a socket: install the judge and hold it.
    ///
    /// The only moment the judge is built. Called from the phone server's socket
    /// lifecycle, which is the one place that knows a device is actually
    /// listening rather than merely paired.
    pub fn phone_attached(self: &Arc<Self>) {
        self.phone_sockets
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        *self
            .phone_last_seen
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Instant::now();
        self.install_judge();
        self.start_lease_guard();
    }

    /// A phone's socket closed. The judge stays until the lease runs out.
    pub fn phone_detached(&self) {
        let mut count = self
            .phone_sockets
            .load(std::sync::atomic::Ordering::Acquire);
        while count > 0 {
            match self.phone_sockets.compare_exchange(
                count,
                count - 1,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(actual) => count = actual,
            }
        }
        *self
            .phone_last_seen
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Instant::now();
    }

    /// How many phone sockets are open, for diagnostics and tests.
    pub fn phones_attached(&self) -> usize {
        self.phone_sockets
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Whether any session is running right now.
    ///
    /// Read from the store rather than from the state machines: `running` is the
    /// engine's own summary and it is what the activity rows and the phone's
    /// session list are both drawn from, so the two cannot disagree.
    pub fn any_running(&self) -> bool {
        self.store_read()
            .sessions
            .values()
            .any(|session| session.running)
    }

    /// Whether a judge is installed right now.
    pub fn has_judge(&self) -> bool {
        self.layout
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_some()
    }

    /// Install the judge if a model is installed and none is up.
    ///
    /// Idempotent, and deliberately does not start the sidecar: that happens on
    /// the first verdict, so a phone that connects and says nothing costs an
    /// `Arc` rather than a process.
    fn install_judge(&self) -> bool {
        if self.has_judge() {
            return false;
        }
        // An explicit URL still wins over an installed model, exactly as it did
        // when this was built at launch.
        if let Some(manifest) = env_manifest() {
            let judge = manifest.judge();
            *self
                .layout
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) =
                Some(Arc::new(LayoutService::new(judge)));
            tracing::info!(model = %manifest.id, "layout: started from MIZAR_LAYOUT_URL");
            return true;
        }
        let Some(manifest) = self.model_service.manifest() else {
            return false;
        };
        let judge = Arc::new(models::SidecarJudge::new(Arc::clone(&self.model_service)));
        *self
            .layout
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) =
            Some(Arc::new(LayoutService::new(judge)));
        *self
            .manifest
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(manifest.clone());
        tracing::info!(model = %manifest.id, "layout: started, a phone is attached");
        true
    }

    /// Let the judge go when no phone has been attached for `idle_for`.
    ///
    /// Returns whether this call released anything, so a caller (or a test) can
    /// tell "nothing to do" from "the model was dropped". Stopping the sidecar
    /// only when something was actually released is what keeps a race between
    /// two callers from killing a sidecar the other one just started.
    pub async fn release_judge_if_idle(&self, idle_for: Duration) -> bool {
        if self.phones_attached() != 0 {
            return false;
        }
        // A turn that is still running is a reason to keep the judge even with
        // nobody on a socket: the verdict is what ends the row on a phone's Live
        // Activity, and a phone in a pocket is exactly the case the island exists
        // for. The lease is about "nobody is listening *and* nothing is
        // happening", not about sockets alone.
        if self.any_running() {
            return false;
        }
        let idle = self
            .phone_last_seen
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .elapsed();
        if idle < idle_for {
            return false;
        }
        let released = self
            .layout
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
            .is_some();
        if released {
            self.model_service.stop_sidecar().await;
            tracing::info!(
                idle_seconds = idle.as_secs(),
                "layout: released, no phone has been attached"
            );
        }
        released
    }

    /// Watch for an idle desktop, once per process.
    ///
    /// Skipped when there is no runtime to spawn on, and the "already started"
    /// flag is set only after a task exists: a kernel constructed on the Tauri
    /// main thread (or in a unit test) has no reactor, and a flag set there
    /// would stop the guard from ever starting on the async side.
    fn start_lease_guard(self: &Arc<Self>) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        if self
            .lease_guard
            .swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            return;
        }
        let core = Arc::clone(self);
        handle.spawn(async move {
            loop {
                // A quarter of the leash, so the release lands between five and
                // five and a quarter minutes rather than up to ten.
                tokio::time::sleep(PHONE_IDLE_RELEASE / 4).await;
                core.release_judge_if_idle(PHONE_IDLE_RELEASE).await;
            }
        });
    }

    /// Install a judge that needs no model, for the lease tests.
    #[cfg(test)]
    fn install_test_judge(&self) {
        let judge = Arc::new(agi_layout::RuleJudge);
        *self
            .layout
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) =
            Some(Arc::new(LayoutService::new(judge)));
    }

    /// Attach the tunnel's state, so the window can show whether it is up.
    pub fn attach_relay_status(&self, source: Arc<dyn RelayStatusSource>) {
        *self
            .relay_status
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(source);
    }

    /// Attach the phone server, so the window can show a pairing code.
    pub fn attach_devices(&self, source: Arc<dyn DeviceStatusSource>) {
        *self
            .devices
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(source);
    }

    /// The phones, or none when nothing composed them (tests, the daemon).
    pub fn device_views(&self) -> Vec<agi_protocol::api::DeviceView> {
        self.devices
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .map(|source| source.device_views())
            .unwrap_or_default()
    }

    /// Drop one roster device and every connection it holds.
    ///
    /// A build with no phone server answers `false`, which is the honest
    /// answer: there is no roster here to remove anything from.
    pub fn revoke_device(&self, id: &str) -> bool {
        let source = self
            .devices
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        source.is_some_and(|source| source.revoke_device(id))
    }

    /// Drop every token this account minted for one device.
    pub fn revoke_account_device(&self, account: &str, device: &str) -> usize {
        let source = self
            .devices
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        source
            .map(|source| source.revoke_account_device(account, device))
            .unwrap_or(0)
    }

    pub fn attach_pairing(&self, source: Arc<dyn PairingSource>) {
        *self
            .pairing
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(source);
    }

    /// Read the stored preferences, then remember where to write them.
    pub fn load_preferences(&self, path: PathBuf) {
        if let Ok(text) = std::fs::read_to_string(&path) {
            if let Ok(mut stored) = serde_json::from_str::<Preferences>(&text) {
                if valid_theme(&stored.theme) {
                    if !valid_accent(&stored.accent) {
                        stored.accent = default_accent();
                    }
                    *self
                        .preferences
                        .write()
                        .unwrap_or_else(|poisoned| poisoned.into_inner()) = stored;
                }
            }
        }
        *self
            .preferences_path
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(path.clone());
        self.remote
            .set_auto_archive(self.remote_prefs().auto_archive);
        if let Some(dir) = path.parent() {
            self.narrator_prefs.bind(dir.join("narrator-prefs.json"));
            self.narrative_store.bind(dir.join("narratives"));
        }
        self.model_service
            .select_for_tier(self.narrator_prefs.prefer_lite());
        self.sync_layout();
    }

    /// The narrative-judge settings, including the builder Desktop-D3B calls.
    pub fn narrator_prefs(&self) -> &narrator_prefs::NarratorPrefsStore {
        &self.narrator_prefs
    }

    pub fn skipped_updates(&self) -> SkippedUpdates {
        self.preferences
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .skipped_updates
            .clone()
    }

    pub fn skip_updates(
        &self,
        app: Option<String>,
        model: Option<String>,
        dsh_plugin: Option<String>,
    ) -> SkippedUpdates {
        let skipped = {
            let mut preferences = self
                .preferences
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let merge = |stored: &mut Option<String>, incoming: Option<String>| {
                if let Some(version) = incoming
                    .map(|value| value.trim().to_string())
                    .filter(|version| !version.is_empty())
                {
                    *stored = Some(version);
                }
            };
            merge(&mut preferences.skipped_updates.app, app);
            merge(&mut preferences.skipped_updates.model, model);
            merge(&mut preferences.skipped_updates.dsh_plugin, dsh_plugin);
            preferences.skipped_updates.clone()
        };
        self.save_preferences();
        self.publish(ApiEvent::SkippedUpdatesChanged {
            skipped: skipped.clone(),
        });
        skipped
    }

    pub fn set_app_update(&self, update: AppUpdateView) {
        *self
            .app_update
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(update.clone());
        self.publish(ApiEvent::AppUpdateChanged { update });
    }

    pub async fn refresh_model_check(&self) -> ModelCheckView {
        let check = self.model_service.check().await;
        *self
            .model_check
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(check.clone());
        self.publish(ApiEvent::ModelCheckChanged {
            check: check.clone(),
        });
        check
    }

    /// Narrative snapshots and delegation provenance for one install.
    pub fn narrative_store(&self) -> &narrative_store::NarrativeStore {
        &self.narrative_store
    }

    /// Base URL of a sidecar that is already answering, without starting one.
    pub fn narrator_sidecar_endpoint(&self) -> Option<String> {
        self.model_service.runtime_endpoint()
    }

    /// The local narrative sidecar, starting it when a phone holds the lease.
    ///
    /// An idle desktop, a cloud tier, and a v1 model stay on the rule narrator.
    /// The start happens before the per-request timeout, so a cold `llama-server`
    /// does not eat the inference budget.
    pub async fn ensure_narrator_sidecar_endpoint(&self) -> Option<String> {
        if let Some(endpoint) = self.model_service.runtime_endpoint() {
            return Some(endpoint);
        }
        if !self.narrator_prefs.is_local_tier() || !self.has_judge() {
            return None;
        }
        let active = self.active_model()?;
        if !(active.supports("narrative.v2.1") || active.supports("narrative.v2")) {
            return None;
        }
        match self.model_service.ensure_endpoint().await {
            Ok(endpoint) => Some(endpoint),
            Err(error) => {
                tracing::warn!(
                    model = %active.id,
                    "narrative: could not start local sidecar: {error}"
                );
                None
            }
        }
    }

    /// Where a caller hears that a delegation learned, or archived, its target.
    ///
    /// The narrative hub stays on the chain: replacing the sink must not stop
    /// the caller's process row from learning the target session.
    pub fn set_delegation_portal_sink(&self, sink: remote::PortalSink) {
        let hub = Arc::clone(&self.narrative);
        self.remote.set_portal_sink(Arc::new(move |update| {
            hub.on_portal(update);
            sink(update);
        }));
    }

    /// Live narrative updates and answers for the phone.
    pub fn subscribe_narrative(&self) -> broadcast::Receiver<agi_layout::NarrativeEvent> {
        self.narrative.subscribe()
    }

    /// The narrative snapshot for one session, including a restored history.
    pub fn narrative_snapshot(
        &self,
        session: &SessionKey,
    ) -> agi_protocol::SessionNarrativeSnapshot {
        self.narrative.snapshot(session)
    }

    /// Close zombie narrative rows for one session from the records already cached.
    pub fn reconcile_narrative(&self, session: &SessionKey) {
        let (running, pending, records) = {
            let store = self.store_read();
            let running = store.sessions.get(session).is_some_and(|item| item.running);
            let pending = store
                .interactions
                .values()
                .any(|interaction| interaction.session.as_ref() == Some(session));
            let records: Vec<Record> = store
                .records
                .get(session)
                .map(|records| records.iter().cloned().collect())
                .unwrap_or_default();
            (running, pending, records)
        };
        let pending_work = self.has_pending_work(session, &records);
        self.narrative
            .reconcile_session(session, running, pending, pending_work, &records);
    }

    /// Same repair as [`Self::reconcile_narrative`], using `records` instead of the cache.
    ///
    /// The first `session.narrative` after a restart often has an empty cache
    /// and a snapshot that was saved by an older build. The page the engine
    /// just returned is what makes that repair possible.
    pub fn reconcile_narrative_with_records(&self, session: &SessionKey, records: &[Record]) {
        let (running, pending) = {
            let store = self.store_read();
            let running = store.sessions.get(session).is_some_and(|item| item.running);
            let pending = store
                .interactions
                .values()
                .any(|interaction| interaction.session.as_ref() == Some(session));
            (running, pending)
        };
        let pending_work = self.has_pending_work(session, records);
        self.narrative
            .reconcile_session(session, running, pending, pending_work, records);
    }

    /// The open segment's macro line, when it has one.
    pub fn active_focus(&self, session: &SessionKey) -> Option<String> {
        self.narrative.active_focus(session)
    }

    /// The newest past-tense turn summary.
    pub fn latest_summary(&self, session: &SessionKey) -> Option<String> {
        self.narrative.latest_summary(session)
    }

    /// The language new narrative machines speak. Machines already running keep
    /// the language they were created with.
    pub fn set_narrative_locale(&self, locale: agi_protocol::NarrativeLocale) {
        self.narrative.set_locale(locale);
    }

    /// Remember where a session was delegated from, and keep it across restarts.
    pub fn record_delegation_provenance(
        &self,
        session: &SessionKey,
        provenance: agi_protocol::DelegationProvenance,
    ) {
        self.narrative.record_provenance(session, provenance);
    }

    /// Where `session` was delegated from, when this install knows.
    pub fn delegation_provenance(
        &self,
        session: &SessionKey,
    ) -> Option<agi_protocol::DelegationProvenance> {
        self.narrative.provenance(session)
    }

    /// Records still readable after a delegated child left the live list.
    ///
    /// The live bucket wins while the session is still aggregated. After
    /// `SessionRemoved` the hub keeps the copy for a session that has provenance.
    pub fn retained_records(&self, session: &SessionKey) -> Vec<Record> {
        let live: Vec<Record> = self
            .store_read()
            .records
            .get(session)
            .map(|records| records.iter().cloned().collect())
            .unwrap_or_default();
        if !live.is_empty() {
            return live;
        }
        self.narrative.archived_records(session)
    }

    /// Read the account file and point the service at it.
    pub fn load_account(&self, path: PathBuf) {
        self.account.load(path);
    }

    /// Read the delegation records from disk.
    pub fn load_remote(&self, path: PathBuf) {
        self.remote.load(path);
    }

    /// Read the self-hosted peers this machine paired with.
    ///
    /// A missing or corrupt file becomes an empty list: a crashed write must not
    /// keep the window from opening, and the next pairing rewrites it.
    pub fn load_peers(&self, path: PathBuf) {
        self.peers.load(path);
    }

    /// Point the delegation audit at its JSONL file.
    pub fn set_remote_audit_path(&self, path: PathBuf) {
        self.remote.set_audit_path(path);
    }

    /// Install the sink that wakes DSH when a remote delegation settles.
    pub fn set_remote_notice_sink(&self, sink: remote::NoticeSink) {
        self.remote.set_notice_sink(sink);
    }

    /// Refresh the account profile from the relay, for tests and explicit UI refreshes.
    pub async fn refresh_account(
        &self,
    ) -> Result<Option<agi_protocol::account::AccountUser>, String> {
        if !self.accounts_enabled() {
            return Err(ACCOUNTS_OFF.to_string());
        }
        self.account
            .refresh()
            .await
            .map_err(|error| format!("{}: {}", error.code, error.message))
    }

    /// The account this window is signed in to, when it is.
    ///
    /// A self-hosted install has no account service, so a token left over from
    /// a previous official server is not an account this server can use.
    pub fn account_user(&self) -> Option<agi_protocol::account::AccountUser> {
        if !self.accounts_enabled() {
            return None;
        }
        self.account.user()
    }

    /// The session and device id the tunnel presents, when signed in.
    pub fn relay_account(&self) -> Option<(String, String)> {
        if !self.accounts_enabled() {
            return None;
        }
        self.account.session()
    }

    /// Whether the tunnel is up, for the remote check and anything else that
    /// needs to know before it promises the paid route.
    pub fn relay_connected(&self) -> bool {
        self.relay_status
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .is_some_and(|source| source.relay_status().connected)
    }

    /// Follow sign-ins and sign-outs.
    pub fn subscribe_account(&self) -> tokio::sync::broadcast::Receiver<account::AccountEvent> {
        self.account.subscribe()
    }

    /// Refresh the account in the background, at launch.
    pub fn refresh_account_in_background(self: &Arc<Self>) {
        if !self.accounts_enabled() {
            return;
        }
        let core = Arc::clone(self);
        tokio::spawn(async move {
            if let Err(error) = core.account.refresh().await {
                tracing::debug!("account: could not refresh at launch — {error:?}");
            }
        });
    }

    /// The appearance the window should start with.
    pub fn theme(&self) -> String {
        self.preferences
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .theme
            .clone()
    }

    /// Remember the appearance for the next launch.
    pub fn set_theme(&self, theme: &str) {
        if !valid_theme(theme) {
            return;
        }
        let path = {
            let mut preferences = self
                .preferences
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if preferences.theme == theme {
                return;
            }
            preferences.theme = theme.to_string();
            self.preferences_path
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        };
        if path.is_some() {
            self.save_preferences();
        }
        self.notify_appearance_observer();
    }

    /// The accent colour the window should start with.
    pub fn accent(&self) -> String {
        self.preferences
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .accent
            .clone()
    }

    fn notify_appearance_observer(&self) {
        let (theme, accent) = {
            let preferences = self
                .preferences
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (preferences.theme.clone(), preferences.accent.clone())
        };
        if let Some(observer) = self
            .appearance_observer
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
        {
            observer(&theme, &accent);
        }
    }

    /// Remember the accent colour for the next launch.
    pub fn set_accent(&self, accent: &str) {
        if !valid_accent(accent) {
            return;
        }
        let path = {
            let mut preferences = self
                .preferences
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if preferences.accent == accent {
                return;
            }
            preferences.accent = accent.to_string();
            self.preferences_path
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        };
        if path.is_some() {
            self.save_preferences();
        }
        self.notify_appearance_observer();
    }

    /// Whether the first-run guide has been completed for this build.
    ///
    /// A stored `done` from an older guide does not count: the server step and
    /// the self-hosted flow arrived in 0.2.0, so anybody who finished before it
    /// sees the guide again with their settings already filled in.
    pub fn onboarding_done(&self) -> bool {
        self.preferences
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .onboarding
            .is_complete()
    }

    /// The stored `done` flag, ignoring the guide version.
    ///
    /// Boot uses this to tell "never guided on this machine" (an install that
    /// predates the guide, which is grandfathered) from "finished an older
    /// guide" (which has to replay).
    pub fn onboarding_finished(&self) -> bool {
        self.preferences
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .onboarding
            .done
    }

    /// Remember that the guide finished, or re-arm it from the settings page.
    ///
    /// Finishing stamps the current [`GUIDE_VERSION`]: that is what makes a
    /// later release able to insert a step and have the guide replay once.
    pub fn set_onboarding_done(&self, done: bool) -> bool {
        {
            let mut preferences = self
                .preferences
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let onboarding = &mut preferences.onboarding;
            if done {
                if onboarding.is_complete() {
                    return true;
                }
                onboarding.done = true;
                onboarding.guide_version = GUIDE_VERSION.to_string();
            } else {
                if !onboarding.done && onboarding.guide_version.is_empty() {
                    return false;
                }
                onboarding.done = false;
            }
        }
        self.save_preferences();
        done
    }

    /// Whether the visible/implicit Developer Mode is on.
    ///
    /// The marker file and `MIZAR_DEV_RELAY` are the same source of truth the
    /// boot relay resolver uses, so the switch and a hand-written marker cannot
    /// disagree.
    pub fn developer_mode(&self) -> bool {
        developer::developer_relay(
            &agi_platform::data_dir(),
            std::env::var(developer::DEVELOPER_RELAY_ENV)
                .ok()
                .as_deref(),
        )
        .is_some()
    }

    /// Turn Developer Mode on or off and notify the tunnel watcher.
    ///
    /// Returns the state after the write. An environment override still wins,
    /// so turning the switch off under `MIZAR_DEV_RELAY` reports `true`; the
    /// window can then explain that the environment pinned it.
    pub fn set_developer_mode(&self, enabled: bool) -> Result<bool, String> {
        developer::write_marker(&agi_platform::data_dir(), enabled)
            .map_err(|error| format!("could not write the developer relay marker: {error}"))?;
        let actual = self.developer_mode();
        // The marker is above the stored server in the relay ladder. Boot listens
        // to this same channel, re-reads the marker, and moves the tunnel.
        let _ = self.server_prefs_changed.send(());
        Ok(actual)
    }

    /// Which relay this install talks to.
    pub fn server_prefs(&self) -> ServerPrefs {
        self.preferences
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .server
            .clone()
    }

    /// What the window is allowed to know about the server choice.
    ///
    /// The PIN never crosses this boundary; `hasPin` is enough for the settings
    /// page to say one is stored.
    pub fn server_view(&self) -> ServerView {
        let server = self.server_prefs();
        ServerView {
            mode: if server.is_self_hosted() {
                "selfHosted".to_string()
            } else {
                "official".to_string()
            },
            origin: server.origin_trimmed().to_string(),
            has_pin: !server.pin.trim().is_empty(),
            pin_required: *self
                .server_pin_required
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        }
    }

    /// Whether the relay's account service may be used at all.
    ///
    /// A self-hosted relay runs no `/account/v1` and this install must not ask
    /// one: every account entry point looks at this first, so "no requests" is a
    /// property of the kernel rather than of each caller.
    pub fn accounts_enabled(&self) -> bool {
        !self.server_prefs().is_self_hosted()
    }

    /// Replace the relay choice, normalising the origin on the way in.
    ///
    /// Returns the view the window should draw. An unchanged choice is a no-op,
    /// and a self-hosted choice with an unusable origin is refused rather than
    /// stored: the tunnel would otherwise be pointed at nothing on the next
    /// launch.
    pub fn set_server_prefs(&self, next: ServerPrefs) -> Result<ServerView, String> {
        let mode = match next.mode.trim() {
            "official" => "official",
            "selfHosted" => "selfHosted",
            other => return Err(format!("unknown server mode {other:?}")),
        };
        let mut normalized = ServerPrefs {
            mode: mode.to_string(),
            origin: next.origin.trim().to_string(),
            pin: next.pin.trim().to_string(),
        };
        if normalized.is_self_hosted() {
            normalized.origin = relay_probe::normalize_origin(&normalized.origin)?;
        }
        let origin_changed = {
            let preferences = self
                .preferences
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            preferences.server.origin_trimmed() != normalized.origin_trimmed()
        };
        let unchanged = {
            let mut preferences = self
                .preferences
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if preferences.server == normalized {
                true
            } else {
                preferences.server = normalized;
                false
            }
        };
        // The view is read back only after the guard is gone. Calling
        // `server_view()` inside the block above — as 0.2.0 did — takes the read
        // lock from the thread that already holds the write lock, and a
        // `std::sync::RwLock` does not hand it back: the launch stopped between
        // "core configured" and the first engine, with no log, no panic and no
        // window. Every fresh install took that path, because a missing
        // `preferences.json` compares equal to the default the caller passes in.
        if unchanged {
            return Ok(self.server_view());
        }
        // A different server knows nothing about the old PIN requirement; the
        // same server's answer stays until a new check replaces it.
        if origin_changed {
            *self
                .server_pin_required
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        }
        self.save_preferences();
        let _ = self.server_prefs_changed.send(());
        Ok(self.server_view())
    }

    /// Watch server-choice changes; boot rebuilds the tunnel from this.
    pub fn subscribe_server_prefs(&self) -> broadcast::Receiver<()> {
        self.server_prefs_changed.subscribe()
    }

    /// Remember what a successful check said about the stored server.
    fn remember_pin_requirement(&self, origin: &str, required: bool) {
        let server = self.server_prefs();
        if server.origin_trimmed() != origin.trim_end_matches('/') {
            return;
        }
        *self
            .server_pin_required
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(required);
    }

    /// Whether an agent was configured, by the guide or from its page.
    pub fn engine_configured(&self, engine: EngineId) -> bool {
        self.preferences
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .engines
            .get(engine)
    }

    /// Remember an agent's configured flag.
    pub fn set_engine_configured(&self, engine: EngineId, enabled: bool) {
        {
            let mut preferences = self
                .preferences
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if preferences.engines.get(engine) == enabled {
                return;
            }
            preferences.engines.set(engine, enabled);
        }
        self.save_preferences();
    }

    /// Remember one LAN beacon, if it belongs to this account and LAN is on.
    pub fn record_lan_beacon(&self, beacon: &agi_lan::LanBeacon, from: std::net::SocketAddr) {
        self.record_lan_beacon_ip(beacon, from.ip());
    }

    /// Same, for mDNS, which reports an address without a socket.
    pub fn record_lan_beacon_ip(&self, beacon: &agi_lan::LanBeacon, ip: std::net::IpAddr) {
        if !self.accounts_enabled() {
            return;
        }
        let prefs = self.remote_prefs();
        if !prefs.enabled || !prefs.allow_lan {
            return;
        }
        let Some(account) = self.account.user_id() else {
            return;
        };
        if !beacon.matches_account(&account)
            || beacon.device_id == self.account.device_id().unwrap_or_default()
        {
            return;
        }
        let peer = LanPeer {
            device_id: beacon.device_id.clone(),
            name: beacon.name.clone(),
            address: ip.to_string(),
            port: beacon.port,
            certificate_fingerprint: beacon.certificate_fingerprint.clone(),
            last_seen_ms: agi_lan::now_ms(),
        };
        self.lan_peers
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(peer.device_id.clone(), peer);
    }

    /// LAN peers whose beacon is still fresh.
    pub fn lan_peers(&self) -> Vec<LanPeer> {
        let now = agi_lan::now_ms();
        self.lan_peers
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .retain(|_, peer| now - peer.last_seen_ms <= LAN_PEER_TTL_MS);
        self.lan_peers
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values()
            .cloned()
            .collect()
    }

    /// Load a cached certificate, verify it against this identity, and keep it.
    pub fn load_lan_certificate(&self, path: std::path::PathBuf) {
        *self
            .lan_certificate_path
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(path.clone());
        let Ok(text) = std::fs::read_to_string(&path) else {
            return;
        };
        let Ok(answer) = serde_json::from_str::<account::LanCertificateAnswer>(&text) else {
            return;
        };
        let Ok(identity) = self.lan_identity() else {
            return;
        };
        if self.verify_lan_certificate(&answer, &identity).is_err() {
            return;
        }
        *self
            .lan_certificate
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(answer);
    }

    fn verify_lan_certificate(
        &self,
        answer: &account::LanCertificateAnswer,
        identity: &agi_lan::DeviceIdentity,
    ) -> Result<(), String> {
        let public = identity.public();
        if answer
            .body
            .ed25519_key()
            .map_err(|error| error.to_string())?
            != public.ed25519
            || answer
                .body
                .x25519_key()
                .map_err(|error| error.to_string())?
                != public.x25519
        {
            return Err("the certificate is for different device keys".to_string());
        }
        let ca = agi_lan::decode_public_key(&answer.ca_public_key)
            .map_err(|error| format!("the relay's CA key is malformed: {error}"))?;
        let certificate = agi_lan::DeviceCertificate {
            body: answer.body.clone(),
            signature: answer.signature.clone(),
        };
        certificate
            .verify(
                &ca,
                &answer.body.account_id,
                &answer.body.device_id,
                agi_lan::now_ms(),
            )
            .map_err(|error| format!("the relay's certificate is not valid: {error}"))
    }

    fn save_lan_certificate(&self) {
        let path = self
            .lan_certificate_path
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let Some(path) = path else {
            return;
        };
        let answer = self
            .lan_certificate
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let Some(answer) = answer else {
            return;
        };
        let Ok(bytes) = serde_json::to_vec_pretty(&answer) else {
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

    fn lan_identity(&self) -> Result<Arc<agi_lan::DeviceIdentity>, String> {
        if let Some(identity) = self
            .lan_identity
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
        {
            return Ok(identity);
        }
        let identity = Arc::new(
            agi_lan::DeviceIdentity::load_or_create(agi_lan::default_identity_path())
                .map_err(|error| error.to_string())?,
        );
        *self
            .lan_identity
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Arc::clone(&identity));
        Ok(identity)
    }

    /// The public LAN identity and certificate status, for a settings page.
    pub fn lan_status(&self) -> Result<Value, String> {
        let identity = self.lan_identity()?;
        let public = identity.public();
        let certificate = self
            .lan_certificate
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        Ok(json!({
            "deviceId": self.account.device_id(),
            "ed25519Public": agi_lan::public_key_b64(public.ed25519),
            "x25519Public": agi_lan::public_key_b64(public.x25519),
            "certificate": certificate.as_ref().map(|answer| &answer.body),
            "caPublicKey": certificate.as_ref().map(|answer| &answer.ca_public_key),
            "path": agi_lan::default_identity_path(),
        }))
    }

    /// Fetch or renew the account CA certificate and verify it locally.
    pub async fn refresh_lan_certificate(&self) -> Result<Value, String> {
        if !self.accounts_enabled() {
            return Err(ACCOUNTS_OFF.to_string());
        }
        let identity = self.lan_identity()?;
        let public = identity.public();
        let answer = self
            .account
            .lan_certificate(
                &agi_lan::public_key_b64(public.ed25519),
                &agi_lan::public_key_b64(public.x25519),
            )
            .await
            .map_err(|error| format!("{}: {}", error.code, error.message))?;
        self.verify_lan_certificate(&answer, &identity)?;
        *self
            .lan_certificate
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(answer);
        self.save_lan_certificate();
        self.lan_status()
    }

    /// The credentials a LAN listener/client needs, fetched on demand.
    pub async fn lan_credentials(&self) -> Result<agi_lan::LanCredentials, String> {
        // The LAN identity is issued by the account CA, which a self-hosted
        // relay does not run. Refusing here keeps boot's listener loop from
        // asking `/account/v1/lan/certificate` on a server that has no account
        // service.
        if !self.accounts_enabled() {
            return Err(ACCOUNTS_OFF.to_string());
        }
        let prefs = self.remote_prefs();
        if !prefs.enabled || !prefs.allow_lan {
            return Err("LAN peers are disabled on this computer".to_string());
        }
        let account_id = self
            .account
            .user_id()
            .ok_or_else(|| "sign in to the account first".to_string())?;
        let identity = self.lan_identity()?;
        let needs_certificate = {
            let certificate = self
                .lan_certificate
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            certificate
                .as_ref()
                .is_none_or(|answer| answer.body.expires_at <= agi_lan::now_ms())
        };
        if needs_certificate {
            self.refresh_lan_certificate().await?;
        }
        let answer = self
            .lan_certificate
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .ok_or_else(|| "the account did not issue a LAN certificate".to_string())?;
        let ca_public =
            agi_lan::decode_public_key(&answer.ca_public_key).map_err(|error| error.to_string())?;
        Ok(agi_lan::LanCredentials {
            identity,
            certificate: agi_lan::DeviceCertificate {
                body: answer.body,
                signature: answer.signature,
            },
            trust: agi_lan::LanTrust {
                ca_public,
                account_id,
            },
        })
    }

    /// The account CA public key, when a certificate has been fetched.
    pub fn lan_ca_public(&self) -> Option<[u8; 32]> {
        self.lan_certificate
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .and_then(|answer| agi_lan::decode_public_key(&answer.ca_public_key).ok())
    }

    /// Whether the operator refused this device id.
    pub fn peer_is_blocked(&self, device_id: &str) -> bool {
        self.remote_prefs()
            .blocked
            .iter()
            .any(|blocked| blocked == device_id)
    }

    /// What this computer allows a same-account peer to do.
    pub fn remote_prefs(&self) -> RemotePrefs {
        self.preferences
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remote
            .clone()
    }

    /// The built-in tools' switches.
    pub fn preferences_tool_prefs(&self) -> tools::ToolPrefs {
        self.preferences
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .tools
            .clone()
    }

    /// Replace the remote-peer policy; no-op when nothing changed.
    pub fn set_remote_prefs(&self, next: RemotePrefs) {
        {
            let mut preferences = self
                .preferences
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if preferences.remote == next {
                return;
            }
            preferences.remote = next;
        }
        self.save_preferences();
        // The delegation manager reads the switch at settlement, so a task that
        // is already running follows the newest answer.
        self.remote
            .set_auto_archive(self.remote_prefs().auto_archive);
        let _ = self.remote_prefs_changed.send(());
    }

    /// Watch remote-policy changes; used by live peer sockets to close promptly.
    pub fn subscribe_remote_prefs(&self) -> broadcast::Receiver<()> {
        self.remote_prefs_changed.subscribe()
    }

    /// Whether the remote policy would accept this exact workspace path.
    pub fn remote_workspace_allowed(&self, path: &str) -> bool {
        let prefs = self.remote_prefs();
        if !prefs.enabled {
            return false;
        }
        if prefs.allow_all_workspaces {
            return true;
        }
        let requested = normalize_workspace(path);
        prefs
            .workspaces
            .iter()
            .any(|candidate| normalize_workspace(candidate) == requested)
    }

    /// Write the preference file the way the endpoint file is written: private,
    /// and atomically, so a crash mid-write cannot leave half a JSON file where
    /// the next launch expects its settings.
    fn save_preferences(&self) {
        let path = self
            .preferences_path
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let Some(path) = path else {
            return;
        };
        let stored = self
            .preferences
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let bytes = serde_json::to_vec_pretty(&stored).unwrap_or_default();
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

    /// The version reported in every snapshot.
    pub fn version(&self) -> &str {
        &self.version
    }

    /// Subscribe to the API event stream.
    pub fn subscribe(&self) -> broadcast::Receiver<ApiEvent> {
        self.events.subscribe()
    }

    /// The engine with this id, if it is hosted.
    pub fn engine(&self, id: EngineId) -> Option<Arc<dyn Engine>> {
        if let Some(engine) = self.engines.iter().find(|engine| engine.id() == id) {
            return Some(Arc::clone(engine));
        }
        self.late
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&id)
            .cloned()
    }

    /// Whether this engine currently has a standing bridge to AGI Mizar.
    ///
    /// An engine that is not hosted answers `true`: it cannot produce an
    /// interaction in the first place, and old hosts/tests without an engine
    /// still need the notification path to behave as it did.
    pub fn engine_bridged(&self, id: EngineId) -> bool {
        self.engine(id)
            .map(|engine| engine.bridge_attached().0)
            .unwrap_or(true)
    }

    /// Whether one session belongs to a bridge this app is driving.
    pub fn session_bridged(&self, session: &SessionKey) -> bool {
        self.engine(session.engine)
            .map(|engine| engine.session_bridged(session))
            .unwrap_or(true)
    }

    /// Take the "this finished turn was bridged" fact, once.
    ///
    /// The phone server calls this before publishing a completion notification.
    /// A terminal state frame can arrive before the session update, so the
    /// start-time set is also a valid source.
    pub fn take_bridged_finish(&self, session: &SessionKey) -> bool {
        if self
            .bridged_finishes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(session)
        {
            return true;
        }
        self.bridged_turns
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(session)
    }

    /// Mark a completion as bridged for tests that exercise the notification body.
    pub fn mark_bridged_finish_for_tests(&self, session: &SessionKey) {
        self.bridged_finishes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(session.clone());
    }

    /// The engine status as the lamp and `host.info` read it.
    pub fn status_of(&self, id: EngineId) -> Option<EngineStatus> {
        self.status_of_impl(id)
    }

    /// Re-announce every hosted engine's bridge state.
    ///
    /// Used by the phone server's 60-second maintenance tick: a hook install
    /// removed while the computer is idle has no engine event to announce it,
    /// and the lamp must not stay lit forever.
    pub fn publish_engine_statuses(&self) {
        let mut watch = self
            .engine_status_watch
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let statuses = self.current_engine_statuses();
        watch.initialized = true;
        watch.statuses = statuses
            .iter()
            .cloned()
            .map(|status| (status.engine, status))
            .collect();
        for status in statuses {
            self.publish(ApiEvent::EngineStatus { status });
        }
    }

    /// Publish only bridge-health facts that changed since the previous scan.
    ///
    /// Session counts are deliberately not compared: `SessionUpdated` owns that
    /// surface, and including the count would turn every new conversation into
    /// another phone-wide status frame. The first scan is a quiet baseline.
    fn publish_changed_engine_statuses(&self) {
        let mut watch = self
            .engine_status_watch
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let statuses = self.current_engine_statuses();
        let mut changed = Vec::new();
        if watch.initialized {
            let present: HashSet<EngineId> = statuses.iter().map(|status| status.engine).collect();
            watch.statuses.retain(|engine, _| present.contains(engine));
            for status in &statuses {
                let differs = watch
                    .statuses
                    .get(&status.engine)
                    .is_none_or(|previous| !same_engine_presence(previous, status));
                if differs {
                    watch.statuses.insert(status.engine, status.clone());
                    changed.push(status.clone());
                }
            }
        } else {
            watch.statuses = statuses
                .iter()
                .cloned()
                .map(|status| (status.engine, status))
                .collect();
            watch.initialized = true;
        }
        for status in changed {
            self.publish(ApiEvent::EngineStatus { status });
        }
    }

    fn current_engine_statuses(&self) -> Vec<EngineStatus> {
        EngineId::all()
            .into_iter()
            .filter_map(|id| self.status_of(id))
            .collect()
    }

    /// Re-read one engine's session list into the store.
    ///
    /// The store a client reads is updated by engine events, and an archive
    /// made in the engine's own UI emits none this kernel can see. Asking the
    /// engine again is what makes a client's "refresh" mean what it says; the
    /// caller throttles it because a large list costs a persistence read.
    ///
    /// @param id - which engine to re-read.
    /// @returns whether the engine answered.
    pub async fn refresh_sessions(&self, id: EngineId) -> bool {
        let Some(engine) = self.engine(id) else {
            return false;
        };
        let Ok(sessions) = engine.sessions().await else {
            return false;
        };
        let keep: HashSet<SessionKey> =
            sessions.iter().map(|session| session.key.clone()).collect();
        {
            let mut store = self.store_write();
            // Replace, not merge: a row the engine no longer lists is gone
            // (archived, deleted, or its engine stopped), and merging is
            // exactly how it used to stay on screen forever.
            store
                .sessions
                .retain(|key, _| key.engine != id || keep.contains(key));
            for session in sessions {
                store.sessions.insert(session.key.clone(), session);
            }
        }
        true
    }

    /// Which agents this machine does not have, and why.
    pub fn set_unavailable(&self, entries: Vec<(EngineId, String)>) {
        let mut slot = self
            .unavailable
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        slot.clear();
        for (id, reason) in entries {
            slot.insert(id, reason);
        }
    }

    /// Hand the kernel the hook installer, so the guide can run it.
    pub fn set_claude_hooks(&self, install: HookInstaller) {
        *self
            .claude_hooks
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(install);
    }

    /// Run the hook installer, if this build has one.
    fn install_claude_hooks(&self) -> Result<(), String> {
        let install = self
            .claude_hooks
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        match install {
            Some(install) => install(),
            None => Err("this build cannot install the Claude Code hooks".to_string()),
        }
    }

    /// The DSH helper plugin's last known state.
    pub fn dsh_plugin_view(&self) -> DshPluginView {
        self.dsh_plugin
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Re-read the installed plugin and, when asked, npm's newest release.
    ///
    /// The installed half is a file read and always happens, so a repair that
    /// just finished is visible immediately. The network half is optional: the
    /// background watcher and the explicit check ask for it, while a snapshot
    /// rebuild does not.
    pub async fn refresh_dsh_plugin(&self, force: bool) -> DshPluginView {
        let _one_at_a_time = self.plugin_lock.lock().await;
        let home = plugin::dsh_home();
        let installed =
            plugin::installed_version(&home.join("profiles").join(plugin::profile_name(&home)));
        let current = self.dsh_plugin_view();
        let (latest, error, last_checked) = if force {
            match plugin::latest_version().await {
                Ok(latest) => (Some(latest), None, Some(epoch_ms())),
                Err(reason) => (None, Some(reason), current.last_checked),
            }
        } else {
            (current.latest, current.error, current.last_checked)
        };
        let view = plugin::view(installed, latest, error, last_checked);
        *self
            .dsh_plugin
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = view.clone();
        self.publish(ApiEvent::DshPluginChanged {
            plugin: view.clone(),
        });
        view
    }

    /// Install or update `dsh-mizar`, optionally pinning a version.
    ///
    /// `None` means "whatever npm says is newest", which is what the update
    /// popup asks for. A repair passes the version it already decided on, so a
    /// second registry answer cannot change what it is about to install. A
    /// target older than the installed one is replaced by the installed one:
    /// this button repairs and updates, it never downgrades.
    pub async fn install_dsh_plugin(
        &self,
        version: Option<String>,
    ) -> Result<DshPluginView, String> {
        let _one_at_a_time = self.plugin_lock.lock().await;
        let current = self.dsh_plugin_view();
        let mut fetched: Option<String> = None;
        let requested = match version {
            Some(version) => version,
            None => match current.latest.clone() {
                Some(latest) => latest,
                None => {
                    let latest = plugin::latest_version().await?;
                    fetched = Some(latest.clone());
                    latest
                }
            },
        };
        let target = match current.installed.as_deref() {
            Some(installed) if plugin::release_is_newer(installed, &requested) => {
                installed.to_string()
            }
            _ => requested,
        };
        if plugin::release_is_newer(DSH_PLUGIN_MIN_VERSION, &target) {
            return Err(format!(
                "npm 上的 {target} 低于本应用要求的 {}，暂时不能自动安装",
                DSH_PLUGIN_MIN_VERSION
            ));
        }

        plugin::install(&target).await?;
        let home = plugin::dsh_home();
        let installed =
            plugin::installed_version(&home.join("profiles").join(plugin::profile_name(&home)));
        let latest = fetched.or(current.latest);
        let view = plugin::view(installed, latest, None, Some(epoch_ms()));
        *self
            .dsh_plugin
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = view.clone();
        self.publish(ApiEvent::DshPluginChanged {
            plugin: view.clone(),
        });
        Ok(view)
    }

    /// Start the once-at-launch and every-few-hours plugin check.
    ///
    /// Lives here but is started by the boot sequence rather than by
    /// [`Core::start`]: a test kernel has no registry to ask and no window to
    /// pop a dialog in, and `cargo test` must not depend on npm being reachable.
    pub fn start_dsh_plugin_watch(self: &Arc<Self>) {
        let core = Arc::clone(self);
        tokio::spawn(async move {
            // Let the window draw before the first request competes with the
            // boot traffic; four seconds is under a person's patience for a
            // popup and over the burst of session listings.
            tokio::time::sleep(Duration::from_secs(4)).await;
            loop {
                if core
                    .status_of(EngineId::Dsh)
                    .is_some_and(|status| status.available)
                {
                    core.refresh_dsh_plugin(true).await;
                }
                tokio::time::sleep(DSH_PLUGIN_CHECK_INTERVAL).await;
            }
        });
    }

    pub fn start_model_update_watch(self: &Arc<Self>) {
        let core = Arc::clone(self);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(8)).await;
            loop {
                if core
                    .model_service
                    .should_auto_check(core.narrator_prefs().view().tier)
                {
                    core.refresh_model_check().await;
                }
                tokio::time::sleep(MODEL_CHECK_INTERVAL).await;
            }
        });
    }

    /// Hand the kernel a way to look for agents again.
    pub fn set_rescan(&self, rescan: RescanFn) {
        *self
            .rescan
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(rescan);
    }

    /// Look for every agent again, host the ones that appeared, and say what is
    /// still missing.
    pub fn rescan_engines(&self) -> Vec<EngineStatus> {
        let rescan = self
            .rescan
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(rescan) = rescan {
            let mut already: Vec<EngineId> =
                self.engines.iter().map(|engine| engine.id()).collect();
            already.extend(
                self.late
                    .read()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .keys()
                    .copied(),
            );
            let (hosted, missing) = rescan(&already);
            {
                let mut slot = self
                    .late
                    .write()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                for engine in hosted {
                    slot.insert(engine.id(), engine);
                }
            }
            self.set_unavailable(missing.into_iter().collect());
        }
        EngineId::all()
            .into_iter()
            .filter_map(|id| self.status_of(id))
            .collect()
    }

    /// Start listening to every engine and seed the store from what they know.
    ///
    /// Called once, after construction, because it needs the async runtime. A
    /// failure to list one engine is logged and does not stop the others: a
    /// kernel where Codex is unavailable should still show DSH.
    pub async fn start(self: &Arc<Self>) {
        // Model changes are the kernel's to publish: the downloader and the
        // sidecar only know their own state.
        {
            let mut models = self.model_service.subscribe();
            let core = Arc::clone(self);
            tokio::spawn(async move {
                while let Ok(event) = models.recv().await {
                    match event {
                        ModelEvent::Progress(download) => {
                            core.publish(ApiEvent::ModelProgress { download })
                        }
                        ModelEvent::Changed(model) => {
                            // Refresh the manifest. The judge is installed only
                            // while a phone holds the lease; a download that
                            // finishes on an idle desktop must not take one.
                            core.sync_layout();
                            core.publish(ApiEvent::ModelChanged { model: *model })
                        }
                    }
                }
            });
        }

        for engine in &self.engines {
            let id = engine.id();
            tracing::debug!("{id}: listing sessions");

            match engine.sessions().await {
                Ok(sessions) => {
                    let mut store = self.store_write();
                    for session in sessions {
                        store.sessions.insert(session.key.clone(), session);
                    }
                }
                Err(error) => {
                    tracing::debug!("{id}: no session list yet — {error}");
                }
            }

            let mut events = engine.subscribe();
            let core = Arc::clone(self);
            tokio::spawn(async move {
                loop {
                    match events.recv().await {
                        Ok(event) => core.on_engine_event(id, event),
                        // Lagging means events were dropped; the store is still
                        // correct for anything a client can re-read, so keep
                        // going rather than tearing the subscription down.
                        Err(broadcast::error::RecvError::Lagged(skipped)) => {
                            tracing::warn!("{id}: fell {skipped} events behind");
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            });
        }

        // The dataset uploader and the one-year backfill. It is a single task,
        // asleep most of the time: consent is off by default, and a machine
        // that never opted in should pay one timer, not a thread.
        dataset::spawn(Arc::downgrade(self));

        // Some bridge facts change outside every adapter's event stream: the
        // operator opens or closes Codex/Claude, or enables an agent after its
        // plugin was already attached. Seed once, then compare on the host.
        self.start_engine_status_watch().await;
    }

    /// Start the one host-level watcher for bridge changes with no event.
    async fn start_engine_status_watch(self: &Arc<Self>) {
        if self
            .engine_status_watch_started
            .swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            return;
        }

        // The first read establishes the baseline and publishes nothing. It
        // runs off the async worker because process presence scans the OS table.
        let core = Arc::clone(self);
        if let Err(error) =
            tokio::task::spawn_blocking(move || core.publish_changed_engine_statuses()).await
        {
            tracing::warn!("engine status baseline stopped: {error}");
            return;
        }

        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut every = tokio::time::interval(ENGINE_STATUS_CHECK_INTERVAL);
            every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            // `interval` ticks once immediately. The baseline above was that
            // read; consume this one so the next scan is one full interval out.
            every.tick().await;
            loop {
                every.tick().await;
                let Some(core) = weak.upgrade() else {
                    return;
                };
                let scan = Arc::clone(&core);
                drop(core);
                // `status_of` consults cached process presence, but the scan
                // still belongs on the blocking pool rather than a runtime
                // worker. The weak owner above prevents a lost window from
                // keeping the kernel alive forever.
                if let Err(error) =
                    tokio::task::spawn_blocking(move || scan.publish_changed_engine_statuses())
                        .await
                {
                    tracing::warn!("engine status watcher stopped: {error}");
                    return;
                }
            }
        });
    }

    fn store_read(&self) -> std::sync::RwLockReadGuard<'_, Store> {
        self.store
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Read back the judgement for one turn, if the shadow judge has produced one.
    pub fn layout_of(&self, session: &SessionKey, turn: u32) -> Option<Layout> {
        self.layouts
            .lock()
            .ok()?
            .get(&(session.clone(), turn))
            .cloned()
    }

    /// Feed one record into a session's state machine and emit what it says.
    fn advance(&self, session: &SessionKey, record: &Record) {
        let mut frames: Vec<StateFrame> = Vec::new();
        {
            let Ok(mut map) = self.states.lock() else {
                return;
            };
            let machine = map.entry(session.clone()).or_insert_with(StateMachine::new);

            if record.kind == RecordKind::TurnStart {
                // A turn start is not a live signal: it also resets what the
                // session has streamed this turn, which is what the journal
                // replays to a phone that was away.
                match record.turn {
                    Some(turn) => frames.extend(machine.on_turn_start(turn)),
                    // An engine that does not number its turns gives nothing to
                    // key the reset on; the old live-signal behaviour stands.
                    None => frames.extend(machine.on_live(Live::Thinking)),
                }
            } else if record.kind == RecordKind::AssistantMessage {
                if let Some(text) = record.text.as_deref() {
                    frames.extend(machine.on_text(text));
                }
            } else if let Some(live) = live_of(record) {
                if let Some(frame) = machine.on_live(live) {
                    frames.push(frame);
                }
            }
        }
        self.emit(session, frames);
    }

    /// Announce a finished turn's resulting state.
    fn settle(
        &self,
        session: &SessionKey,
        facts: &agi_layout::Facts,
        verdict: Option<agi_layout::State>,
    ) {
        let frames = {
            let Ok(mut map) = self.states.lock() else {
                return;
            };
            let machine = map.entry(session.clone()).or_insert_with(StateMachine::new);
            machine.on_turn_end(facts, verdict)
        };
        self.emit(session, frames);
    }

    /// Send frames to whoever is listening, and to the log.
    fn emit(&self, session: &SessionKey, frames: Vec<StateFrame>) {
        if !frames.is_empty()
            && !self
                .heartbeat_started
                .swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            start_heartbeat(self.states.clone(), self.frames.clone());
        }
        for frame in frames {
            tracing::debug!(
                session = %session.id,
                state = frame.state.text(),
                interval = frame.interval,
                bytes = agi_protocol::state_frame::HEADER_LEN + frame.text.len(),
                "state frame"
            );
            let _ = self.frames.send((session.clone(), frame.encode()));
        }
    }

    /// Subscribe to encoded state frames, one per state change or heartbeat.
    ///
    /// The transport is not wired yet: this is the seam the sync channel will
    /// read from, and the reason the kernel never touches the wire itself.
    pub fn subscribe_states(&self) -> broadcast::Receiver<(SessionKey, Vec<u8>)> {
        self.frames.subscribe()
    }

    /// The state a session is in, for the desktop UI.
    pub fn session_state(&self, session: &SessionKey) -> Option<(SessionState, u32)> {
        let map = self.states.lock().ok()?;
        let machine = map.get(session)?;
        Some((machine.state(), machine.interval()))
    }

    /// What this session has streamed in the current turn, for a phone that was
    /// away while it happened.
    ///
    /// The live channel only carries what is happening now, so a phone that
    /// disconnected mid-turn comes back to an empty interval and no way to learn
    /// what it missed. This is the turn's journal: every interval it opened, in
    /// order, with the text each one carried.
    ///
    /// `None` when the session never ran a turn here (an old session, or one
    /// that only exists on the engine side) -- which is "nothing to replay", not
    /// an error.
    pub fn stream_of(&self, session: &SessionKey) -> Option<StreamReplay> {
        let map = self.states.lock().ok()?;
        let machine = map.get(session)?;
        Some(StreamReplay {
            turn: machine.turn(),
            state: machine.state(),
            interval: machine.interval(),
            text_seq: machine.text_seq(),
            entries: machine.journal().to_vec(),
            truncated: machine.truncated(),
        })
    }

    /// Every session this host has a state machine for, with its journal.
    ///
    /// One lock for the whole map rather than a `stream_of` call per session:
    /// the offline mailbox assembles a bundle from all of them, and a session
    /// that starts mid-assembly must not appear twice or change shape between
    /// two lookups.
    pub fn stream_snapshot(&self) -> Vec<(SessionKey, StreamReplay)> {
        let Ok(map) = self.states.lock() else {
            return Vec::new();
        };
        map.iter()
            .map(|(session, machine)| {
                (
                    session.clone(),
                    StreamReplay {
                        turn: machine.turn(),
                        state: machine.state(),
                        interval: machine.interval(),
                        text_seq: machine.text_seq(),
                        entries: machine.journal().to_vec(),
                        truncated: machine.truncated(),
                    },
                )
            })
            .collect()
    }

    /// The opaque history revision for one session.
    ///
    /// Catalog readers can include this value in a row or projection comparison
    /// so a same-seq body replacement changes the published row even when the
    /// session summary and highest sequence did not move. `None` means Core has
    /// not seen a same-seq replacement for the session since this process
    /// started.
    pub fn session_history_revision(&self, session: &SessionKey) -> Option<String> {
        self.store_read().history_revisions.get(session).cloned()
    }

    /// The desktop-only Computer Use host. A caller may start it, read its
    /// snapshot, subscribe to events, and issue host controls locally.
    #[cfg(target_os = "macos")]
    pub fn computer_use(&self) -> &computer_use::ComputerUseHost {
        &self.computer_use
    }

    /// Configure the Computer Use host with the same boot token DSH received.
    ///
    /// This is called by boot before any host start. It rejects empty tokens and
    /// does not generate a fallback.
    #[cfg(target_os = "macos")]
    pub fn configure_computer_use_tool_execution_proof_verifier(
        &self,
        plugin_token: &str,
    ) -> Result<(), &'static str> {
        self.computer_use
            .configure_dsh_tool_execution_proof_verifier(plugin_token)
    }

    /// Start the desktop Computer Use host only while the public toolbox switch
    /// is on. The preference is checked under the host lifecycle lock so a
    /// concurrent switch-off either prevents the start or revokes it before the
    /// tool-switch command acknowledges.
    #[cfg(target_os = "macos")]
    pub async fn start_computer_use_host(
        self: &Arc<Self>,
        options: computer_use::StartOptions,
    ) -> Result<computer_use::RuntimeInfo, computer_use::ComputerUseStartError> {
        let info = self
            .computer_use
            .start_if(options, || self.preferences_tool_prefs().computer_use)
            .await?;
        self.spawn_computer_use_watch();
        Ok(info)
    }

    /// Watch the broker the host already started. Frame events stay on the
    /// preview path; a tool or approval edge is what the narrative row needs.
    #[cfg(target_os = "macos")]
    fn spawn_computer_use_watch(self: &Arc<Self>) {
        if let Some(previous) = self.narrative.take_computer_watch() {
            previous.abort();
        }
        let Ok(mut subscription) = self.computer_use.subscribe() else {
            return;
        };
        let core = Arc::clone(self);
        let handle = tokio::spawn(async move {
            loop {
                match subscription.recv().await {
                    Ok(event) => {
                        let interesting = matches!(
                            event.event,
                            agi_computer_use::protocol::BridgeEventKind::ToolProgress { .. }
                                | agi_computer_use::protocol::BridgeEventKind::ToolCompleted { .. }
                                | agi_computer_use::protocol::BridgeEventKind::ApprovalRequested { .. }
                        );
                        if interesting {
                            core.note_computer_use_activity();
                        }
                    }
                    Err(_) => return,
                }
            }
        });
        self.narrative.set_computer_watch(handle);
    }

    #[cfg(target_os = "macos")]
    fn note_computer_use_activity(&self) {
        let Ok(Some(snapshot)) = self.computer_use.activity_snapshot() else {
            return;
        };
        for activity in snapshot.activities {
            let session = activity.identity.session_id.parse().unwrap_or_else(|_| {
                SessionKey::new(EngineId::Dsh, activity.identity.session_id.clone())
            });
            let app = activity
                .app_bundle_id
                .clone()
                .filter(|id| !id.is_empty())
                .unwrap_or_else(|| activity.tool.clone());
            let summary = activity
                .message
                .clone()
                .filter(|text| !text.is_empty())
                .unwrap_or_else(|| activity.tool.clone());
            let done = matches!(
                activity.phase,
                agi_computer_use::DshCallPhase::Completed
                    | agi_computer_use::DshCallPhase::Failed
                    | agi_computer_use::DshCallPhase::Takeover
            );
            let failed = activity.phase == agi_computer_use::DshCallPhase::Failed;
            self.narrative
                .on_computer_use(&session, &app, &summary, done, failed);
        }
    }

    /// Revoke the host this Core owns and wait for the broker to shut down.
    /// Calling this while no host is running is a successful no-op.
    #[cfg(target_os = "macos")]
    pub async fn revoke_computer_use_host(
        &self,
        reason: &str,
    ) -> Result<(), agi_computer_use::CuaError> {
        self.computer_use.shutdown_with_reason(reason).await
    }

    /// Register the desktop shell's Computer Use hooks.
    ///
    /// Called once, after the kernel exists and before the window can reach the
    /// toolbox. Keeping the hooks opaque is what lets `agi-core` stay UI-free:
    /// only the shell may show the native confirmation or touch DSH profiles.
    pub fn set_computer_use_hooks(
        &self,
        setup: Option<tools::ComputerUseSetupHook>,
        teardown: Option<tools::ComputerUseTeardownHook>,
        confirm: Option<tools::ComputerUseConfirmHook>,
    ) {
        *self
            .computer_use_setup
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = setup;
        *self
            .computer_use_teardown
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = teardown;
        *self
            .computer_use_confirm
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = confirm;
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn computer_use_setup_hook(&self) -> Option<tools::ComputerUseSetupHook> {
        self.computer_use_setup
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn computer_use_teardown_hook(&self) -> Option<tools::ComputerUseTeardownHook> {
        self.computer_use_teardown
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// The shell's native confirmation, if any. Only macOS installs one today,
    /// but the reader is platform-neutral: `SetToolEnabled` asks for it on
    /// every platform and a headless build simply gets `None`.
    pub(crate) fn computer_use_confirm_hook(&self) -> Option<tools::ComputerUseConfirmHook> {
        self.computer_use_confirm
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub(crate) fn set_computer_use_last_error(&self, message: Option<String>) {
        *self
            .computer_use_last_error
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = message;
    }

    /// Why the last Computer Use enable attempt fell back to off, if any.
    pub fn computer_use_last_error(&self) -> Option<String> {
        self.computer_use_last_error
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Startup reconciliation: an already-enabled switch must be usable after a
    /// restart without anyone opening the settings page.
    ///
    /// This runs the same fail-closed transaction as the switch (never the
    /// native confirmation, which belongs to a person flipping the switch). It
    /// returns immediately when the switch is off, and a failure turns the
    /// switch off so the toolbox cannot claim "on" while nothing is prepared.
    pub async fn reconcile_computer_use(&self) -> Result<(), String> {
        if !self.preferences_tool_prefs().computer_use {
            return Ok(());
        }
        tools::set_enabled(self, tools::COMPUTER_USE, true)
            .await
            .map(|_rows| ())
            .map_err(|error| {
                tracing::warn!("computer use startup reconciliation failed: {error}");
                error
            })
    }

    /// The model service, for the dispatch layer and the snapshot.
    pub fn models(&self) -> &Arc<ModelService> {
        &self.model_service
    }

    /// Switch models while the app runs.
    ///
    /// A swapped model is a file plus one call: no restart, no rebuild, no
    /// phone-side change. The judge is rebuilt because it holds the service, not
    /// the manifest.
    pub fn activate_model(&self, id: &str) -> Result<ModelManifest, String> {
        let manifest = self.model_service.activate(id)?;
        self.rebuild_layout(&manifest);
        Ok(manifest)
    }

    /// Re-read the model the service holds and, when a phone holds the lease,
    /// install (or remove) the judge.
    ///
    /// Called when a download finishes and when the window switches models: the
    /// judge is built from the service, so the port is not frozen at launch.
    /// The manifest is refreshed either way. The layout is not: a desktop with
    /// no phone and no judge must stay that way, or a model event would buy
    /// the lease back the moment it was released.
    fn sync_layout(&self) {
        let from_env = env_manifest();
        let manifest = from_env.clone().or_else(|| self.model_service.manifest());
        if let Ok(mut slot) = self.manifest.write() {
            *slot = manifest.clone();
        }
        let Some(manifest) = manifest else {
            if let Ok(mut slot) = self.layout.write() {
                *slot = None;
            }
            return;
        };
        if !(self.has_judge() || self.phones_attached() > 0) {
            return;
        }
        let judge: Arc<dyn agi_layout::Judge> = if from_env.is_some() {
            manifest.judge()
        } else {
            Arc::new(models::SidecarJudge::new(Arc::clone(&self.model_service)))
        };
        if let Ok(mut slot) = self.layout.write() {
            *slot = Some(Arc::new(LayoutService::new(judge)));
        }
    }

    fn rebuild_layout(&self, manifest: &ModelManifest) {
        let judge = Arc::new(models::SidecarJudge::new(Arc::clone(&self.model_service)));
        if let Ok(mut slot) = self.layout.write() {
            *slot = Some(Arc::new(LayoutService::new(judge)));
        }
        if let Ok(mut slot) = self.manifest.write() {
            *slot = Some(manifest.clone());
        }
        tracing::info!(model = %manifest.id, version = %manifest.version, "layout: model switched");
    }

    /// The model currently answering, if any.
    pub fn active_model(&self) -> Option<ModelManifest> {
        self.manifest.read().ok().and_then(|m| m.clone())
    }

    /// Judge a finished turn without blocking the event loop.
    ///
    /// Shadow mode: the answer lands in `layouts` and in the log, and nothing is
    /// pushed to clients. Promotion to the wire is a deliberate, separate change.
    fn judge_turn(self: &Arc<Self>, session: SessionKey, turn: Option<u32>, records: Vec<Record>) {
        // The judge's *presence* is the lease: `phone_attached` installs it, and
        // `release_judge_if_idle` takes it away after five minutes with nobody
        // listening and nothing running. Re-checking the socket count here would
        // stop the verdict a sleeping phone's Live Activity is waiting for --
        // the one moment the island is the only thing the operator can see.
        let Some(service) = self.layout.read().ok().and_then(|l| l.clone()) else {
            return;
        };
        let Some(turn) = turn else {
            return;
        };
        // One verdict per (session, turn): the DSH path can call here twice
        // (a live `turn/end` record and the fallback for engines that do not
        // emit records), and a second judgement would only re-announce a state
        // the phone already has.
        if self
            .layouts
            .lock()
            .map(|map| map.contains_key(&(session.clone(), turn)))
            .unwrap_or(false)
        {
            return;
        }
        let facts = self.facts_for(&session, turn, &records);
        let store = self.layouts.clone();
        let core = Arc::clone(self);
        tokio::spawn(async move {
            let started = std::time::Instant::now();
            let layout = service.judge_turn(Some(turn), &facts).await;
            // The turn's verdict becomes the session's state; the frames go out
            // through the same channel as every live signal.
            core.settle(&session, &facts, Some(layout.state));
            tracing::debug!(
                session = %session.id,
                turn,
                state = layout.state.as_str(),
                source = ?layout.source,
                elapsed_ms = started.elapsed().as_millis() as u64,
                "layout judged"
            );
            if let Ok(mut map) = store.lock() {
                map.insert((session, turn), layout);
            }
        });
    }

    /// Judge a turn that just finished on an engine that does not emit records.
    ///
    /// The state channel is built on [`EngineEvent::RecordAppended`], and only the
    /// DSH adapter produces that: its plugin forwards every projected event.
    /// Claude Code and Codex are read back from their own logs or app-server, so
    /// no record ever arrives and the judge used to be reachable only on DSH.
    /// This turns the session's `running: true -> false` transition into the same
    /// question, by asking the engine for its newest records. DSH keeps the
    /// event-driven path (and is skipped here) so the Mac behaviour does not
    /// change.
    fn judge_finished_turn(self: &Arc<Self>, session: SessionKey) {
        let core = Arc::clone(self);
        tokio::spawn(async move {
            let Some(engine) = core.engine(session.engine) else {
                return;
            };
            let Ok(records) = engine.records(&session, 200, None).await else {
                return;
            };
            let Some((turn, slice)) = last_finished_turn(&records) else {
                return;
            };
            // The dataset capture happens before the judge, and independently of
            // it: a machine with no model still has turns worth sharing.
            let facts = core.facts_for(&session, turn, &slice);
            core.capture_dataset_turn(&session, &facts, &slice);
            core.judge_turn(session, Some(turn), slice);
        });
    }

    /// The judge's view of a turn, including what can still wake the model.
    ///
    /// [`facts_from_records`] only reads the log; a subagent or a remote
    /// delegation is not a record in the parent's log, so it has to be added
    /// here where the kernel can see the session store and the delegation
    /// manager.
    fn facts_for(&self, session: &SessionKey, turn: u32, records: &[Record]) -> agi_layout::Facts {
        let mut facts = facts_from_records(session, turn, records);
        self.add_waiting(session, records, &mut facts);
        facts
    }

    /// Add the local children and remote delegations a turn is waiting on.
    ///
    /// The structural gate exits before the judge model is asked, so an empty
    /// list here is not a small inaccuracy: the turn looks finished. A turn
    /// that ended right after `remote_delegate` would then re-announce its last
    /// narration as `stream_final` while the remote agent is still working.
    ///
    /// - A local subagent is a session of its own (`origin: "subagent"`); a
    ///   running child whose parent is this session is proof the parent waits.
    /// - A remote delegation is a tool call, not a session. The sidecar prints
    ///   `AGI_MIZAR_DELEGATION <id>` in the result, and the record is still
    ///   `Running` until it settles.
    /// - A background job started in this turn writes its start in the tool
    ///   result and its settlement as a notice; the pair says whether it is
    ///   still running.
    fn add_waiting(&self, session: &SessionKey, records: &[Record], facts: &mut agi_layout::Facts) {
        {
            let store = self.store_read();
            let mut children: Vec<&Session> = store
                .sessions
                .values()
                .filter(|child| {
                    child.running
                        && child.origin.as_deref() == Some("subagent")
                        && child.parent.as_deref() == Some(session.raw())
                })
                .collect();
            children.sort_by(|a, b| a.key.id.cmp(&b.key.id));
            for child in children {
                facts.subagents.push(format!("本机子代理 {}", child.key.id));
            }
        }

        // A background job started in this turn is the same promise: its
        // settlement notice will wake the model. Only this turn's records are
        // read, so a dev server left running by an earlier turn does not keep
        // every later turn open.
        for job in active_jobs(records.iter()) {
            facts.jobs.push(format!("后台任务 {job}"));
        }

        for id in delegated_ids(records) {
            let Some(delegation) = self.remote.get(&id) else {
                continue;
            };
            if delegation.state.is_active() {
                facts
                    .subagents
                    .push(format!("远程子代理 {}（{id}）", delegation.peer_name));
            }
        }
    }

    fn has_pending_work(&self, session: &SessionKey, records: &[Record]) -> bool {
        let mut facts = agi_layout::Facts::default();
        self.add_waiting(session, records, &mut facts);
        !facts.subagents.is_empty() || !facts.jobs.is_empty()
    }

    fn store_write(&self) -> std::sync::RwLockWriteGuard<'_, Store> {
        self.store
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn publish(&self, event: ApiEvent) {
        // No subscribers is the normal state before a window opens.
        let _ = self.events.send(event);
    }

    /// Fold one engine event into the store and announce it.
    fn on_engine_event(self: &Arc<Self>, engine: EngineId, event: EngineEvent) {
        match event {
            EngineEvent::SessionUpdated(session) => {
                // A turn that just stopped is the end-of-turn signal for the
                // engines that do not stream records (Claude Code, Codex).
                let was_running = self
                    .store
                    .read()
                    .ok()
                    .and_then(|store| store.sessions.get(&session.key).map(|old| old.running))
                    .unwrap_or(false);
                let finished = was_running && !session.running;
                let now_running = session.running;
                let key = session.key.clone();
                let parent_to_reconcile =
                    if finished && session.origin.as_deref() == Some("subagent") {
                        session
                            .parent
                            .as_deref()
                            .map(|parent| parent_session_key(session.key.engine, parent))
                    } else {
                        None
                    };
                let started_bridged =
                    !was_running && now_running && self.session_bridged(&session.key);
                {
                    let mut store = self.store_write();
                    store.sessions.insert(session.key.clone(), session.clone());
                }
                if started_bridged {
                    self.bridged_turns
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .insert(key.clone());
                }
                if finished
                    && self
                        .bridged_turns
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .remove(&key)
                {
                    self.bridged_finishes
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .insert(key.clone());
                }
                self.publish(ApiEvent::SessionUpdated { session });
                if !now_running {
                    self.reconcile_narrative(&key);
                }
                if let Some(parent) = parent_to_reconcile {
                    self.reconcile_narrative(&parent);
                }
                // The lamp is the persistent bridge, but a session edge is still
                // a cheap moment to re-announce it (and a Claude child starting
                // or stopping can mean the bridge's own health moved).
                if was_running != now_running {
                    if let Some(status) = self.status_of(engine) {
                        self.publish(ApiEvent::EngineStatus { status });
                    }
                }
                // DSH and OpenCode report the same finish through
                // `RecordAppended`, which already runs the judge; asking twice
                // would judge one turn twice. Claude Code and Codex only have
                // the running edge.
                if finished
                    && !matches!(
                        key.engine,
                        EngineId::Dsh | EngineId::Opencode | EngineId::Grok | EngineId::Antigravity
                    )
                {
                    self.judge_finished_turn(key);
                }
            }
            EngineEvent::SessionRemoved(key) => {
                let parent_to_reconcile = {
                    let mut store = self.store_write();
                    let removed = store.sessions.remove(&key);
                    let parent = removed
                        .as_ref()
                        .filter(|session| session.origin.as_deref() == Some("subagent"))
                        .and_then(|session| {
                            session
                                .parent
                                .as_deref()
                                .map(|parent| parent_session_key(session.key.engine, parent))
                        });
                    let retain = self.narrative.retains(&key);
                    if retain {
                        if let Some(records) = store.records.remove(&key) {
                            self.narrative.archive_records(&key, records);
                        }
                    } else {
                        store.records.remove(&key);
                    }
                    store.history_revisions.remove(&key);
                    parent
                };
                self.bridged_turns
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .remove(&key);
                self.bridged_finishes
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .remove(&key);
                self.publish(ApiEvent::SessionRemoved { session: key });
                if let Some(parent) = parent_to_reconcile {
                    self.reconcile_narrative(&parent);
                }
                // An archived session may have been the only running one.
                if let Some(status) = self.status_of(engine) {
                    self.publish(ApiEvent::EngineStatus { status });
                }
            }
            EngineEvent::RecordAppended { session, record } => {
                let (outcome, turn_slice, current_session) = {
                    let mut store = self.store_write();
                    let (outcome, turn_slice) = {
                        let bucket = store.records.entry(session.clone()).or_default();
                        let outcome = retain_record(bucket, &record);
                        let turn_slice = if matches!(
                            outcome,
                            RetainedRecord::NewBody | RetainedRecord::ForwardAppend
                        ) && record.kind == RecordKind::TurnEnd
                        {
                            Some((turn_records(bucket, record.turn), record.turn))
                        } else {
                            None
                        };
                        (outcome, turn_slice)
                    };
                    let current_session = if outcome == RetainedRecord::ReplacedBody {
                        let _ = store
                            .history_revisions
                            .insert(session.clone(), uuid::Uuid::new_v4().to_string());
                        store.sessions.get(&session).cloned()
                    } else {
                        None
                    };
                    (outcome, turn_slice, current_session)
                };
                match outcome {
                    RetainedRecord::Duplicate => {}
                    RetainedRecord::ReplacedBody => {
                        // The canonical body changed, but this is not a new
                        // append. Re-running state, dataset and settlement work
                        // here would make one engine record look like two turns.
                        // The narrative answer is the exception: a replaced
                        // assistant body is the same message growing, and the
                        // phone is still showing the truncated one.
                        if record.kind == RecordKind::AssistantMessage {
                            self.narrative.on_replaced_record(&session, &record);
                        }
                        self.publish(ApiEvent::RecordAppended { session, record });
                        if let Some(session) = current_session {
                            // Existing clients already treat this event as the
                            // signal to rediscover a session row.
                            self.publish(ApiEvent::SessionUpdated { session });
                        }
                    }
                    RetainedRecord::NewBody | RetainedRecord::ForwardAppend => {
                        self.advance(&session, &record);
                        let narrative_facts = if let Some((slice, turn)) = turn_slice {
                            // Structure settles the turn immediately, so a session never
                            // stays stuck in "thinking" when no model is configured. A
                            // model verdict can correct it a moment later; an agreeing
                            // verdict sends nothing.
                            let facts = self.facts_for(&session, turn.unwrap_or(0), &slice);
                            self.capture_dataset_turn(&session, &facts, &slice);
                            self.settle(&session, &facts, None);
                            self.judge_turn(session.clone(), turn, slice);
                            Some(facts)
                        } else {
                            None
                        };
                        self.narrative
                            .on_record(&session, &record, narrative_facts.as_ref());
                        self.publish(ApiEvent::RecordAppended { session, record });
                    }
                }
            }
            EngineEvent::InteractionRequested(interaction) => {
                {
                    let mut store = self.store_write();
                    store
                        .interaction_engine
                        .insert(interaction.id.clone(), engine);
                    store
                        .interactions
                        .insert(interaction.id.clone(), interaction.clone());
                }
                if let Some(session) = interaction.session.clone() {
                    self.narrative.on_interaction_requested(
                        &session,
                        interaction.kind,
                        interaction.detail.as_deref(),
                    );
                }
                self.publish(ApiEvent::InteractionRequested { interaction });
            }
            EngineEvent::InteractionResolved { id } => {
                let session = self
                    .store_read()
                    .interactions
                    .get(&id)
                    .and_then(|interaction| interaction.session.clone());
                {
                    let mut store = self.store_write();
                    store.interactions.remove(&id);
                    store.interaction_engine.remove(&id);
                }
                if let Some(session) = session {
                    self.narrative.on_interaction_resolved(&session);
                }
                self.publish(ApiEvent::InteractionResolved { id });
            }
            EngineEvent::StatusChanged { .. } => {
                // The status is read from the engine itself rather than carried
                // in the event, so a reconnect cannot publish a stale detail.
                let mut watch = self
                    .engine_status_watch
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if let Some(status) = self.status_of(engine) {
                    watch.statuses.insert(engine, status.clone());
                    if !status.engaged {
                        // Only an explicit bridge edge retires in-flight turn
                        // starts. A periodic observation is read-only and must
                        // not change completion-notification semantics.
                        self.bridged_turns
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .retain(|key| key.engine != engine);
                    }
                    self.publish(ApiEvent::EngineStatus { status });
                }
            }
            EngineEvent::Notice { level, message } => {
                self.publish(ApiEvent::Notice { level, message });
            }
        }
    }

    /// One engine's status, as the engine switch draws it.
    fn status_of_impl(&self, id: EngineId) -> Option<EngineStatus> {
        let configured = self.engine_configured(id);
        let missing = self
            .unavailable
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&id)
            .cloned();
        let sessions = {
            let store = self.store_read();
            store.sessions.keys().filter(|key| key.engine == id).count()
        };

        match self.engine(id) {
            Some(engine) => {
                let (connected, detail) = engine.status();
                let (bridged, bridge_detail) = engine.bridge_attached();
                Some(EngineStatus {
                    engine: id,
                    connected,
                    // Hosted is not the same as installed: Claude's engine runs
                    // against transcripts even when its CLI is nowhere.
                    available: missing.is_none(),
                    configured,
                    // The lamp answers "is this agent bridged and ready to be
                    // started?", not "is a turn running right now". DSH answers
                    // with its plugin socket, Codex with its app-server, Claude
                    // with the hook installation and endpoint.
                    engaged: configured && bridged,
                    capabilities: engine.capabilities(),
                    detail: if bridged {
                        detail
                    } else {
                        bridge_detail.or(detail)
                    },
                    sessions,
                })
            }
            // Known but not hosted: say so instead of dropping the row. The
            // window has to be able to tell "not installed" from "installed and
            // quiet", and only this row carries that answer.
            None => {
                let reason = missing?;
                Some(EngineStatus {
                    engine: id,
                    connected: false,
                    available: false,
                    configured,
                    engaged: false,
                    capabilities: agi_protocol::engine::Capabilities::default(),
                    detail: Some(reason),
                    sessions,
                })
            }
        }
    }

    /// Everything a freshly opened window needs.
    pub fn snapshot(&self) -> StateSnapshot {
        // `status_of` takes the store read lock itself. Taking it here first
        // makes that a recursive read; once a writer is queued, the second read
        // waits behind it while the first is still held, and every caller of
        // snapshot blocks. Compute the engine rows before taking the guard.
        let engines = EngineId::all()
            .into_iter()
            .filter_map(|id| self.status_of(id))
            .collect();
        let store = self.store_read();

        let mut sessions: Vec<Session> = store.sessions.values().cloned().collect();
        // Newest first, which is the only order a session list is ever read in.
        sessions.sort_by_key(|session| std::cmp::Reverse(session.updated_at));

        StateSnapshot {
            version: self.version.clone(),
            // The spelling the window shows and the relay records. Every client
            // asks the same seam rather than guessing from `cfg!(...)`.
            platform: agi_platform::platform().to_string(),
            theme: self.theme(),
            engines,
            sessions,
            interactions: store.interactions.values().cloned().collect(),
            onboarding: OnboardingView {
                done: self.onboarding_done(),
            },
            model: self.model_service.state(),
            devices: self.device_views(),
            dataset: dataset::view(self),
            server: self.server_view(),
            dsh_plugin: self.dsh_plugin_view(),
            tools: tools::views(self),
            narrator: self.narrator_prefs.view(),
            app_update: self
                .app_update
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone(),
            model_check: self
                .model_check
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone(),
            skipped_updates: self.skipped_updates(),
        }
    }

    /// Every day of work, across every engine, as the home page charts it.
    ///
    /// Asked of all three adapters at once: each one folds its own store (two
    /// file scans and a link fold), and doing them one after another makes the
    /// window wait for the sum of the three.
    ///
    /// An engine that cannot answer — a machine that has never run Codex, an
    /// adapter that has no usage records — is skipped rather than failing the
    /// command. A year of Claude Code history is worth showing on a host where
    /// Codex is not installed, and the alternative is an error panel instead of
    /// two working charts.
    async fn usage_overview(&self) -> CommandResponse {
        let answers = futures_util::future::join_all(
            self.engines
                .iter()
                .map(|engine| async move { (engine.id(), engine.usage_history().await) }),
        )
        .await;

        // One accumulator for the three, so a date that two engines worked on is
        // one row rather than two rows the window has to add up itself.
        let mut days = agi_engine::UsageDays::new();
        for (id, answer) in answers {
            match answer {
                Ok(found) => days.merge(found),
                Err(error) => tracing::debug!("{id}: no usage history — {error}"),
            }
        }

        CommandResponse::ok(UsageOverview {
            sessions: self.counted_sessions(),
            days: days.finish(),
        })
    }

    /// Top-level sessions across every engine.
    ///
    /// Archived sessions are not in the store at all: archiving is answered by
    /// the engine withdrawing the session (`EngineEvent::SessionRemoved`), so
    /// being in the snapshot *is* being unarchived. A delegated child — a
    /// subagent, a fork's source — is not a session the operator started, and
    /// counting it would inflate the number they read as "how much have I been
    /// working".
    fn counted_sessions(&self) -> u64 {
        self.snapshot()
            .sessions
            .iter()
            // A delegated child and a codex fork are both conversations the
            // operator did not start; the dashboard counts the ones they did.
            .filter(|session| !matches!(session.origin.as_deref(), Some("subagent") | Some("fork")))
            .count() as u64
    }

    /// The rows a peer may see, without the target's session ids.
    ///
    /// The target already strips these for a real peer, but a relay that still
    /// issues a phone token would not; dropping them here keeps the options
    /// response about paths, not about unrelated sessions.
    fn remote_workspace_rows(workspaces: &Value) -> Vec<Value> {
        workspaces
            .get("items")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .cloned()
                    .map(|mut row| {
                        if let Some(object) = row.as_object_mut() {
                            object.remove("sessionIds");
                        }
                        row
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Whether this install talks to a relay the operator runs.
    fn self_hosted(&self) -> bool {
        self.server_prefs().is_self_hosted()
    }

    /// This machine's own device id, as a peer pairing presents it.
    ///
    /// A self-hosted install with no account file still has an id generated at
    /// launch; a build that never loaded the account file (tests, a daemon)
    /// gets a fresh one rather than an empty string the target would reject.
    fn local_device_id(&self) -> String {
        self.account
            .device_id()
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string())
    }

    /// One computer this install may delegate to, as both directory kinds
    /// describe it.
    fn peer_directory_self_hosted(&self) -> Vec<PeerTarget> {
        let origin = self.server_prefs().origin_trimmed().to_string();
        peer::on_origin(self.peers.list(), &origin)
            .into_iter()
            .map(|record| PeerTarget {
                device_id: record.id,
                name: record.name,
                online: true,
            })
            .collect()
    }

    /// The computers this install may delegate to, on whichever server it is on.
    ///
    /// Official: the account's desktops, with the relay deciding whether each is
    /// online. Self-hosted: the local peer list for the configured server, every
    /// one of them online (the relay room is the route, so the connection is
    /// what proves liveness). The error type is the `(code, message)` the old
    /// call sites already returned, so their answers stay byte-identical.
    async fn peer_directory(&self) -> Result<Vec<PeerTarget>, (String, String)> {
        if self.self_hosted() {
            return Ok(self.peer_directory_self_hosted());
        }
        match self.account.desktops().await {
            Ok(desktops) => Ok(desktops
                .into_iter()
                .map(|desktop| PeerTarget {
                    device_id: desktop.device_id,
                    name: desktop.name,
                    online: desktop.online,
                })
                .collect()),
            Err(error) => Err((error.code, error.message)),
        }
    }

    /// The credentials one peer is dialled with.
    ///
    /// Official: the relay brokers a peer token for a same-account desktop.
    /// Self-hosted: the token obtained with the pairing code is the whole
    /// credential, so `account_session` is empty and the account id is the
    /// constant the relay does not check. The token only ever travels inside
    /// [`agi_peer::Credentials`], never in a response or a log line.
    async fn connect_peer(
        &self,
        peer_id: &str,
        engine: &str,
    ) -> Result<agi_peer::Credentials, (String, String)> {
        if self.self_hosted() {
            let origin = self.server_prefs().origin_trimmed().to_string();
            let Some(record) = peer::on_origin(self.peers.list(), &origin)
                .into_iter()
                .find(|record| record.id == peer_id)
            else {
                return Err((
                    "REMOTE_PEER_UNKNOWN".to_string(),
                    "that computer is not in this machine's peer list".to_string(),
                ));
            };
            // The marker and the engine were fixed when the code was typed;
            // `engine` only picks the agent for the official route.
            let _ = engine;
            return Ok(peer::credentials(&record, &self.version));
        }
        let connection = match self.account.connect(peer_id, engine).await {
            Ok(connection) => connection,
            Err(error) => return Err((error.code, error.message)),
        };
        Ok(agi_peer::Credentials {
            base: connection.base,
            room: connection.room,
            account_session: connection.account_session,
            device_id: connection.device_id,
            account_id: connection.account_id,
            peer_token: connection.token,
            app_version: self.version.clone(),
        })
    }

    /// The "not a peer of mine" answer, worded for the server in use.
    fn peer_unknown_response(&self) -> CommandResponse {
        if self.self_hosted() {
            CommandResponse::error(
                "REMOTE_PEER_UNKNOWN",
                "that computer is not in this machine's peer list",
            )
        } else {
            CommandResponse::error(
                "REMOTE_PEER_UNKNOWN",
                "that computer is not on this account",
            )
        }
    }

    /// The "it is not connected" answer, worded for the server in use.
    fn peer_offline_response(&self) -> CommandResponse {
        if self.self_hosted() {
            CommandResponse::error(
                "REMOTE_PEER_OFFLINE",
                "that computer is not connected to your server",
            )
        } else {
            CommandResponse::error(
                "REMOTE_PEER_OFFLINE",
                "that computer is not connected to the relay",
            )
        }
    }

    /// The computers online on this install's own relay.
    ///
    /// The list is a value with an optional error, not a failed command: the
    /// window draws the reason next to the (empty) list, and the classification
    /// is what its copy branches on.
    async fn selfhost_desktops(&self) -> CommandResponse {
        if !self.self_hosted() {
            return CommandResponse::error(
                "NOT_SELF_HOSTED",
                "this install talks to the official server; its computers come from the account",
            );
        }
        let server = self.server_prefs();
        let origin = server.origin_trimmed().to_string();
        if origin.is_empty() {
            return CommandResponse::ok(SelfHostDesktopsView {
                desktops: Vec::new(),
                error: Some(ApiError {
                    code: "NO_SERVER".to_string(),
                    message: "this install has no self-hosted server address".to_string(),
                }),
            });
        }
        match peer::desktops(&origin, &server.pin).await {
            Ok(desktops) => CommandResponse::ok(SelfHostDesktopsView {
                desktops,
                error: None,
            }),
            Err(error) => CommandResponse::ok(SelfHostDesktopsView {
                desktops: Vec::new(),
                error: Some(ApiError {
                    code: error.code,
                    message: error.message,
                }),
            }),
        }
    }

    /// Pair with one computer on this install's own relay.
    async fn peer_pair(&self, room: String, code: String) -> CommandResponse {
        if !self.self_hosted() {
            return CommandResponse::error(
                "NOT_SELF_HOSTED",
                "pairing by code is for a self-hosted server; the official service pairs through the account",
            );
        }
        let origin = self.server_prefs().origin_trimmed().to_string();
        if origin.is_empty() {
            return CommandResponse::error(
                "NO_SERVER",
                "this install has no self-hosted server address",
            );
        }
        let device_id = self.local_device_id();
        match peer::pair(
            &origin,
            &room,
            &code,
            &agi_platform::host_name(),
            &device_id,
        )
        .await
        {
            Ok(record) => {
                // The view is built before the record moves into the store; it
                // carries no token, so it is safe to hand to the window.
                let view: RemotePeerView = record.view();
                match self.peers.upsert(record) {
                    Ok(()) => CommandResponse::ok(json!({ "peer": view })),
                    Err(error) => CommandResponse::error(
                        "PEER_STORE_FAILED",
                        format!("the pairing worked, but this machine could not store it: {error}"),
                    ),
                }
            }
            Err(error) => CommandResponse::error(error.code, error.message),
        }
    }

    /// The peers list for a self-hosted install, in the shape the official
    /// desktop list uses (`deviceId`, `name`, `online`, `routes`), plus the
    /// fields this route adds (`origin`, `route`).
    fn remote_peers_self_hosted(&self) -> CommandResponse {
        let origin = self.server_prefs().origin_trimmed().to_string();
        let peers: Vec<Value> = peer::on_origin(self.peers.list(), &origin)
            .into_iter()
            .map(|record| {
                json!({
                    "id": record.id,
                    "deviceId": record.id,
                    "name": record.name,
                    "origin": record.origin,
                    "room": record.room,
                    "online": true,
                    "route": "selfhost",
                    "routes": ["selfhost"],
                    "model": "",
                    "platform": "",
                })
            })
            .collect();
        CommandResponse::ok(json!({
            "thisDeviceId": self.local_device_id(),
            "peers": peers,
        }))
    }

    /// The official peer list: the account's desktops plus the LAN beacons.
    ///
    /// Kept as its own function so the self-hosted branch can answer from the
    /// local peer file without duplicating (or drifting from) this one.
    async fn remote_peers_official(&self) -> CommandResponse {
        match self.account.desktops().await {
            Ok(desktops) => {
                let mut peers = Vec::with_capacity(desktops.len());
                for desktop in desktops
                    .into_iter()
                    .filter(|desktop| !desktop.device_id.is_empty())
                {
                    let hello = match (&desktop.room, desktop.online) {
                        (Some(room), true) => self.account.probe(room).await.ok(),
                        _ => None,
                    };
                    let remote = hello
                        .as_ref()
                        .and_then(|value| value.get("remote"))
                        .cloned()
                        .unwrap_or_else(|| json!({ "enabled": false }));
                    peers.push(json!({
                        "deviceId": desktop.device_id,
                        "name": desktop.name,
                        "model": desktop.model,
                        "platform": desktop.platform,
                        "online": desktop.online,
                        "room": desktop.room,
                        "routes": if desktop.online { vec!["wan"] } else { Vec::<&str>::new() },
                        "remote": remote,
                    }));
                }
                for lan in self.lan_peers() {
                    let address = format!("{}:{}", lan.address, lan.port);
                    if let Some(existing) = peers.iter_mut().find(|peer| {
                        peer.get("deviceId").and_then(Value::as_str) == Some(lan.device_id.as_str())
                    }) {
                        existing["routes"] = json!(["wan", "lan"]);
                        existing["lanAddress"] = json!(address);
                        continue;
                    }
                    peers.push(json!({
                        "deviceId": lan.device_id,
                        "name": lan.name,
                        "model": "",
                        "platform": "",
                        "online": true,
                        "room": Value::Null,
                        "lanAddress": address,
                        "routes": ["lan"],
                        "remote": {
                            "enabled": true,
                            "allowLan": true,
                            "allowWan": false,
                            "workspaces": [],
                        },
                    }));
                }
                CommandResponse::ok(json!({
                    "thisDeviceId": self.account.device_id(),
                    "peers": peers,
                }))
            }
            Err(error) => CommandResponse::error(error.code, error.message),
        }
    }

    /// What this computer's own DSH offers a delegated task.
    ///
    /// The local twin of [`Self::remote_options`], answered from the running
    /// engine instead of a peer frame: the calling agent needs the same three
    /// lists (workspaces, permission presets, model routes) to make one informed
    /// choice, and the same shape lets one skill read both.
    async fn local_options(&self) -> CommandResponse {
        let Some(engine) = self.engine(EngineId::Dsh) else {
            return CommandResponse::ok(json!({
                "agent": EngineId::Dsh.as_str(),
                "available": false,
                "reason": "this build has no DSH engine attached",
                "workspaces": [],
                "permissions": Value::Null,
                "models": Value::Null,
                "autoArchive": self.remote_prefs().auto_archive,
            }));
        };
        let (connected, detail) = engine.status();
        // A directory the engine cannot list is not a failed answer: the caller
        // can still start in a path it already knows.
        let workspaces: Vec<Value> = engine
            .workspaces()
            .await
            .unwrap_or_default()
            .into_iter()
            .enumerate()
            .map(|(index, space)| {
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
                            .rsplit(['/', '\\'])
                            .find(|part| !part.is_empty())
                            .map(str::to_string)
                    })
                    .unwrap_or_else(|| space.path.clone());
                json!({
                    "workspaceId": format!("{}:{local}", EngineId::Dsh.as_str()),
                    "path": space.path,
                    "title": title,
                    "engine": EngineId::Dsh.as_str(),
                })
            })
            .collect();
        let permissions = engine
            .permission_catalog()
            .await
            .ok()
            .and_then(|catalog| serde_json::to_value(catalog).ok())
            .unwrap_or(Value::Null);
        let models = engine
            .model_catalog()
            .await
            .ok()
            .and_then(|catalog| serde_json::to_value(catalog).ok())
            .unwrap_or(Value::Null);
        CommandResponse::ok(json!({
            "agent": EngineId::Dsh.as_str(),
            "available": connected,
            "reason": detail,
            "workspaces": workspaces,
            "permissions": permissions,
            "models": models,
            "autoArchive": self.remote_prefs().auto_archive,
        }))
    }

    /// Ask a peer what it permits before the conversation chooses a workspace
    /// and a permission preset.
    async fn remote_options(&self, peer: String) -> CommandResponse {
        // A LAN beacon and the certificate behind it are account facts; on a
        // self-hosted relay every peer goes through the operator's room.
        if self.accounts_enabled() && self.remote_prefs().allow_lan {
            if let Some(lan) = self
                .lan_peers()
                .into_iter()
                .find(|candidate| candidate.device_id == peer)
            {
                let credentials = self.lan_credentials().await.ok();
                let address = format!("{}:{}", lan.address, lan.port)
                    .parse::<std::net::SocketAddr>()
                    .ok();
                if let (Some(credentials), Some(address)) = (credentials, address) {
                    if let Ok(client) =
                        agi_lan::LanMizarClient::connect(address, &credentials).await
                    {
                        let workspaces = client.workspaces().await;
                        let permissions = client.permissions().await;
                        let models = client.models().await;
                        if let (Ok(workspaces), Ok(permissions), Ok(models)) =
                            (workspaces, permissions, models)
                        {
                            return CommandResponse::ok(json!({
                                "peer": peer,
                                "route": "lan",
                                "workspaces": Self::remote_workspace_rows(&workspaces),
                                "permissions": permissions,
                                "models": models,
                            }));
                        }
                    }
                }
            }
        }

        let directory = match self.peer_directory().await {
            Ok(directory) => directory,
            Err((code, message)) => return CommandResponse::error(code, message),
        };
        let Some(target) = directory
            .into_iter()
            .find(|candidate| candidate.device_id == peer)
        else {
            return self.peer_unknown_response();
        };
        if !target.online {
            return self.peer_offline_response();
        }
        let credentials = match self.connect_peer(&peer, "dsh").await {
            Ok(credentials) => credentials,
            Err((code, message)) => return CommandResponse::error(code, message),
        };
        let client = match agi_peer::PeerClient::connect(credentials).await {
            Ok(client) => client,
            Err(error) => {
                return CommandResponse::error("REMOTE_OPTIONS_FAILED", error.to_string())
            }
        };
        let workspaces = match client.workspaces().await {
            Ok(workspaces) => workspaces,
            Err(error) => {
                return CommandResponse::error("REMOTE_OPTIONS_FAILED", error.to_string())
            }
        };
        let permissions = match client.permissions().await {
            Ok(permissions) => permissions,
            Err(error) => {
                return CommandResponse::error("REMOTE_OPTIONS_FAILED", error.to_string())
            }
        };
        let models = match client.models().await {
            Ok(models) => models,
            Err(error) => {
                return CommandResponse::error("REMOTE_OPTIONS_FAILED", error.to_string())
            }
        };
        CommandResponse::ok(json!({
            "peer": peer,
            "route": "wan",
            "workspaces": Self::remote_workspace_rows(&workspaces),
            "permissions": permissions,
            "models": models,
        }))
    }

    /// The launch for a new delegation, with the caller filled in.
    fn delegation_launch(
        &self,
        cwd: Option<String>,
        permission: Option<String>,
        provider: Option<String>,
        model: Option<String>,
        reasoning_effort: Option<String>,
        caller: &CallerHint,
    ) -> remote::RemoteLaunch {
        self.remember_delegation_host();
        let caller = self.resolve_caller(caller.clone());
        remote::RemoteLaunch {
            cwd,
            permission,
            provider,
            model,
            reasoning_effort,
            caller_session_id: caller.session_id,
            caller_engine: caller.engine,
            caller_title: caller.title,
        }
    }

    /// A follow-up keeps the caller recorded on the delegation it continues.
    fn continued_launch(
        &self,
        record: &remote::Delegation,
        cwd: Option<String>,
    ) -> remote::RemoteLaunch {
        self.remember_delegation_host();
        let caller = if record.caller_session_id.is_some() {
            CallerHint {
                session_id: record.caller_session_id.clone(),
                engine: record.caller_engine.clone(),
                title: record.caller_title.clone(),
            }
        } else {
            self.resolve_caller(CallerHint::default())
        };
        remote::RemoteLaunch {
            cwd,
            caller_session_id: caller.session_id,
            caller_engine: caller.engine,
            caller_title: caller.title,
            ..remote::RemoteLaunch::default()
        }
    }

    fn remember_delegation_host(&self) {
        self.remote.remember_host(
            self.account.device_id().unwrap_or_default(),
            agi_platform::host_name(),
        );
    }

    /// Explicit hint, then the process environment, then a running tool call.
    fn resolve_caller(&self, explicit: CallerHint) -> CallerHint {
        let from_env = CallerHint::from_env();
        let inferred = self.infer_running_tool_caller();
        let mut hint = CallerHint {
            session_id: explicit.session_id.or(from_env.session_id).or_else(|| {
                inferred
                    .as_ref()
                    .and_then(|caller| caller.session_id.clone())
            }),
            engine: explicit
                .engine
                .or(from_env.engine)
                .or_else(|| inferred.as_ref().and_then(|caller| caller.engine.clone())),
            title: explicit
                .title
                .or(from_env.title)
                .or_else(|| inferred.as_ref().and_then(|caller| caller.title.clone())),
        };
        if hint.engine.is_none() {
            if let Some(session) = hint.session_id.as_deref() {
                if let Ok(key) = session.parse::<SessionKey>() {
                    hint.engine = Some(key.engine.as_str().to_string());
                }
            }
        }
        if hint.title.is_none() {
            if let Some(session) = hint.session_id.as_deref() {
                if let Ok(key) = session.parse::<SessionKey>() {
                    let store = self.store_read();
                    hint.title = store
                        .sessions
                        .get(&key)
                        .and_then(|found| found.title.clone());
                }
            }
        }
        hint
    }

    /// The newest running session that still has a tool call without a result.
    fn infer_running_tool_caller(&self) -> Option<CallerHint> {
        let store = self.store_read();
        let mut best: Option<&Session> = None;
        for session in store.sessions.values() {
            if !session.running {
                continue;
            }
            let Some(records) = store.records.get(&session.key) else {
                continue;
            };
            if !tool_in_flight(records) {
                continue;
            }
            best = Some(match best {
                Some(current) if current.updated_at >= session.updated_at => current,
                _ => session,
            });
        }
        best.map(|session| CallerHint {
            session_id: Some(session.key.to_string()),
            engine: Some(session.key.engine.as_str().to_string()),
            title: session.title.clone(),
        })
    }

    /// Run one command.
    pub async fn dispatch(&self, command: Command) -> CommandResponse {
        self.dispatch_with_caller(command, CallerHint::default())
            .await
    }

    /// [`Self::dispatch`] with an explicit caller for `remote_delegate` / `local_delegate`.
    ///
    /// The HTTP server fills `caller` from the command body. Flags and the
    /// `AGI_MIZAR_CALLER_*` environment are already resolved by the time they
    /// arrive here; an empty hint still checks that environment, then the
    /// session that is running a tool right now.
    pub async fn dispatch_with_caller(
        &self,
        command: Command,
        caller: CallerHint,
    ) -> CommandResponse {
        if command.needs_account() && !self.accounts_enabled() {
            return CommandResponse::error("ACCOUNTS_DISABLED", ACCOUNTS_OFF);
        }
        match command {
            Command::State => CommandResponse::ok(self.snapshot()),
            Command::RelayStatus => {
                let status = self
                    .relay_status
                    .read()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .as_ref()
                    .map(|source| source.relay_status())
                    .unwrap_or_default();
                CommandResponse::ok(json!({
                    "connected": status.connected,
                    "room": status.room,
                    "url": status.url,
                }))
            }
            Command::ServerPrefs => CommandResponse::ok(self.server_view()),
            Command::DeveloperMode => {
                CommandResponse::ok(json!({ "enabled": self.developer_mode() }))
            }
            Command::SetDeveloperMode { enabled } => match self.set_developer_mode(enabled) {
                Ok(enabled) => CommandResponse::ok(json!({ "enabled": enabled })),
                Err(message) => CommandResponse::error("DEVELOPER_MODE_UNWRITABLE", message),
            },
            Command::SetServerPrefs { mode, origin, pin } => {
                let mut next = self.server_prefs();
                next.mode = mode;
                next.origin = origin;
                // `None` means "the window did not touch the PIN field", which
                // must not erase the stored one; `Some("")` is how it clears it.
                if let Some(pin) = pin {
                    next.pin = pin;
                }
                match self.set_server_prefs(next) {
                    Ok(view) => CommandResponse::ok(view),
                    Err(message) => CommandResponse::error("INVALID_SERVER", message),
                }
            }
            Command::ServerProbe { origin, pin } => {
                let result = relay_probe::probe(&origin, pin.as_deref().unwrap_or("")).await;
                if result.ok {
                    if let Ok(normalized) = relay_probe::normalize_origin(&origin) {
                        self.remember_pin_requirement(&normalized, result.pin_required);
                    }
                }
                // The result carries its own `ok`: a failed check is a fact the
                // guide draws, not an API error the window has to parse.
                CommandResponse::ok(result)
            }
            Command::SelfHostDesktops => self.selfhost_desktops().await,
            Command::PeerPair { room, code } => self.peer_pair(room, code).await,
            Command::PeerForget { id } => {
                // Local only: the target still holds the token until the
                // operator removes this machine there.
                let removed = self.peers.remove(&id);
                CommandResponse::ok(json!({ "removed": removed }))
            }
            Command::DeviceForget { id } => {
                // Local only: the roster is this computer's, and a phone that
                // was provisioned here loses its connection with its token.
                let removed = self.revoke_device(&id);
                CommandResponse::ok(json!({ "removed": removed }))
            }
            Command::AccountDeviceRemove { device_id } => {
                // The account id is read before the call: a successful removal
                // may be followed by a refused session (the caller removed
                // itself, or the session expired), and the tokens minted for
                // that account still have to go.
                let account = self.account.user_id();
                match self.account.remove_device(&device_id).await {
                    Ok(user) => {
                        let account = user.as_ref().map(|user| user.id.clone()).or(account);
                        if let Some(account) = account {
                            self.revoke_account_device(&account, &device_id);
                        }
                        CommandResponse::ok(json!({ "removed": true, "user": user }))
                    }
                    Err(error) => CommandResponse::error(error.code, error.message),
                }
            }
            Command::Account => {
                // A reading from the relay is better than a cached one, but a
                // launch with no network must still draw the last known account.
                match self.account.refresh().await {
                    Ok(Some(user)) => CommandResponse::ok(json!({ "user": user })),
                    Ok(None) => CommandResponse::ok(json!({ "user": Value::Null })),
                    Err(error) if self.account.signed_in() => {
                        let cached = self.account.user();
                        if cached.is_some() {
                            tracing::debug!("account: serving the last reading — {error:?}");
                            CommandResponse::ok(json!({ "user": cached }))
                        } else {
                            CommandResponse::error(error.code, error.message)
                        }
                    }
                    Err(error) => CommandResponse::error(error.code, error.message),
                }
            }
            Command::AccountLogin {
                identifier,
                password,
            } => match self.account.login(&identifier, &password).await {
                Ok(user) => CommandResponse::ok(json!({ "user": user })),
                Err(error) => CommandResponse::error(error.code, error.message),
            },
            Command::AccountGithubStart => match self.account.github_start().await {
                Ok((url, state)) => {
                    CommandResponse::ok(json!({ "authorizeUrl": url, "state": state }))
                }
                Err(error) => CommandResponse::error(error.code, error.message),
            },
            Command::AccountGithubExchange { handoff } => {
                match self.account.github_exchange(&handoff).await {
                    Ok(user) => CommandResponse::ok(json!({ "user": user })),
                    Err(error) => CommandResponse::error(error.code, error.message),
                }
            }
            Command::AccountAppleStart => match self.account.apple_start().await {
                Ok((url, state)) => {
                    CommandResponse::ok(json!({ "authorizeUrl": url, "state": state }))
                }
                Err(error) => CommandResponse::error(error.code, error.message),
            },
            Command::AccountAppleExchange { handoff } => {
                match self.account.apple_exchange(&handoff).await {
                    Ok(user) => CommandResponse::ok(json!({ "user": user })),
                    Err(error) => CommandResponse::error(error.code, error.message),
                }
            }
            Command::AccountAppleAwait { state } => match self.account.apple_await(&state).await {
                Ok(user) => CommandResponse::ok(json!({ "user": user })),
                Err(error) => CommandResponse::error(error.code, error.message),
            },
            Command::AccountGithubAwait { state } => {
                match self.account.github_await(&state).await {
                    Ok(user) => CommandResponse::ok(json!({ "user": user })),
                    Err(error) => CommandResponse::error(error.code, error.message),
                }
            }
            Command::OpenExternal { url } => {
                if !url.starts_with("https://") {
                    CommandResponse::error("MALFORMED_FRAME", "only https URLs are opened")
                } else {
                    // The opener is a platform fact — `open`, `start`, or
                    // `xdg-open` — and everything above this line stays
                    // platform-free. Until this was a seam, every non-macOS
                    // build answered "no opener" and the sign-in buttons died.
                    match agi_platform::open_url(&url) {
                        Ok(()) => CommandResponse::ok(json!({ "opened": true })),
                        Err(error) => {
                            CommandResponse::error("OPEN_FAILED", format!("the browser: {error}"))
                        }
                    }
                }
            }
            Command::AccountDesktops => match self.account.desktops().await {
                Ok(desktops) => CommandResponse::ok(json!({ "desktops": desktops })),
                Err(error) => CommandResponse::error(error.code, error.message),
            },
            Command::LanIdentity => match self.lan_status() {
                Ok(value) => CommandResponse::ok(value),
                Err(message) => CommandResponse::error("LAN_IDENTITY_FAILED", message),
            },
            Command::LanCertificate => match self.refresh_lan_certificate().await {
                Ok(value) => CommandResponse::ok(value),
                Err(message) => CommandResponse::error("LAN_CERTIFICATE_FAILED", message),
            },
            Command::RemoteTargetSettings => CommandResponse::ok(self.remote_prefs()),
            Command::SetRemoteTargetSettings {
                enabled,
                allow_lan,
                allow_wan,
                allow_all_workspaces,
                auto_archive,
                workspaces,
                blocked,
            } => {
                self.set_remote_prefs(RemotePrefs {
                    enabled,
                    allow_lan,
                    allow_wan,
                    allow_all_workspaces,
                    auto_archive,
                    workspaces,
                    blocked,
                });
                CommandResponse::ok(self.remote_prefs())
            }
            Command::RemotePeers => {
                if self.self_hosted() {
                    self.remote_peers_self_hosted()
                } else {
                    self.remote_peers_official().await
                }
            }
            Command::RemoteOptions { peer } => self.remote_options(peer).await,
            Command::RemoteDelegate {
                peer,
                cwd,
                permission,
                provider,
                model,
                reasoning_effort,
                prompt,
            } => {
                // A beacon seen recently is the free LAN route; use it before
                // asking the relay for a token. A self-hosted install has no
                // account certificate behind it, so every route is the room.
                if self.accounts_enabled() && self.remote_prefs().allow_lan {
                    if let Some(lan) = self
                        .lan_peers()
                        .into_iter()
                        .find(|candidate| candidate.device_id == peer)
                    {
                        // A fresh beacon is the free path, but a bad certificate
                        // or address must not strand the delegation: fall
                        // through to the relay below instead of returning here.
                        let lan_credentials = self.lan_credentials().await.ok();
                        let lan_address = format!("{}:{}", lan.address, lan.port)
                            .parse::<std::net::SocketAddr>()
                            .ok();
                        if let (Some(credentials), Some(address)) = (lan_credentials, lan_address) {
                            // A handshake costs one round trip and turns a stale
                            // beacon into a WAN fallback instead of a delegation
                            // that fails after it is recorded.
                            if agi_lan::LanMizarClient::connect(address, &credentials)
                                .await
                                .is_ok()
                            {
                                let reference = remote::PeerRef {
                                    device_id: lan.device_id,
                                    name: lan.name,
                                };
                                let launch = self.delegation_launch(
                                    cwd.clone(),
                                    permission.clone(),
                                    provider.clone(),
                                    model.clone(),
                                    reasoning_effort.clone(),
                                    &caller,
                                );
                                if let Ok(record) = self.remote.start_lan_with_options(
                                    reference,
                                    address,
                                    credentials,
                                    launch,
                                    prompt.clone(),
                                ) {
                                    return CommandResponse::ok(json!({ "delegation": record }));
                                }
                            }
                        }
                    }
                }
                let directory = match self.peer_directory().await {
                    Ok(directory) => directory,
                    Err((code, message)) => return CommandResponse::error(code, message),
                };
                let Some(target) = directory
                    .into_iter()
                    .find(|candidate| candidate.device_id == peer)
                else {
                    return self.peer_unknown_response();
                };
                if !target.online {
                    return self.peer_offline_response();
                }
                let credentials = match self.connect_peer(&peer, "dsh").await {
                    Ok(credentials) => credentials,
                    Err((code, message)) => return CommandResponse::error(code, message),
                };
                let reference = remote::PeerRef {
                    device_id: target.device_id,
                    name: target.name,
                };
                let launch = self.delegation_launch(
                    cwd,
                    permission,
                    provider,
                    model,
                    reasoning_effort,
                    &caller,
                );
                match self
                    .remote
                    .start_with_options(reference, credentials, launch, prompt)
                {
                    Ok(record) => CommandResponse::ok(json!({ "delegation": record })),
                    Err(message) => CommandResponse::error("REMOTE_START_FAILED", message),
                }
            }
            Command::RemoteAudit => CommandResponse::ok(json!({
                "events": self.remote.audit(100),
            })),
            Command::RemoteHealth { repair } => {
                CommandResponse::ok(remote_health::check(self, repair))
            }
            Command::RemoteLogs => {
                let (path, text) = remote_health::log_text(self);
                CommandResponse::ok(json!({ "path": path, "text": text }))
            }
            Command::RemoteInstall { profile, dry_run } => {
                run_remote_installer(false, profile.as_deref(), dry_run, None)
            }
            Command::RemoteUninstall { profile, dry_run } => {
                run_remote_installer(true, profile.as_deref(), dry_run, None)
            }
            Command::RemoteDelegations => {
                CommandResponse::ok(json!({ "delegations": self.remote.list() }))
            }
            Command::RemoteResult { id } => match self.remote.get(&id) {
                Some(record) => CommandResponse::ok(json!({
                    "delegation": record,
                    "finalText": record.final_text,
                })),
                None => CommandResponse::error("REMOTE_UNKNOWN", "no such delegation"),
            },
            Command::RemoteCancel { id } => {
                if self.remote.get(&id).is_none() {
                    return CommandResponse::error("REMOTE_UNKNOWN", "no such delegation");
                }
                let cancelled = self.remote.cancel(&id);
                CommandResponse::ok(json!({ "cancelled": cancelled }))
            }
            Command::RemoteAnswer {
                id,
                approval,
                outcome,
            } => {
                if !matches!(outcome.as_str(), "allowed-once" | "rejected") {
                    return CommandResponse::error(
                        "MALFORMED_FRAME",
                        "remote approval outcome must be allowed-once or rejected",
                    );
                }
                let Some(record) = self.remote.get(&id) else {
                    return CommandResponse::error("REMOTE_UNKNOWN", "no such delegation");
                };
                let Some(pending) = record.approval else {
                    return CommandResponse::error(
                        "REMOTE_NO_APPROVAL",
                        "that delegation is not waiting on an approval",
                    );
                };
                if pending.request_id != approval {
                    return CommandResponse::error(
                        "REMOTE_APPROVAL_UNKNOWN",
                        "that approval is not the one this delegation is waiting on",
                    );
                }
                if pending.risk != "low" {
                    return CommandResponse::error(
                        "HUMAN_REQUIRED",
                        "a high-risk approval must be answered on the remote computer",
                    );
                }
                let credentials = match self.connect_peer(&record.peer, "dsh").await {
                    Ok(credentials) => credentials,
                    Err((code, message)) => return CommandResponse::error(code, message),
                };
                let client = match agi_peer::PeerClient::connect(credentials).await {
                    Ok(client) => client,
                    Err(error) => {
                        return CommandResponse::error("REMOTE_FAILED", error.to_string())
                    }
                };
                if let Err(error) = client.answer_approval(&approval, &outcome).await {
                    return CommandResponse::error("REMOTE_FAILED", error.to_string());
                }
                self.remote.clear_approval(&id, &outcome);
                CommandResponse::ok(json!({ "accepted": true }))
            }
            Command::RemoteSend { id, message } => {
                if message.trim().is_empty() {
                    return CommandResponse::error("MALFORMED_FRAME", "the follow-up is empty");
                }
                let Some(record) = self.remote.get(&id) else {
                    return CommandResponse::error("REMOTE_UNKNOWN", "no such delegation");
                };
                let Some(session) = record.session_id.clone() else {
                    return CommandResponse::error(
                        "REMOTE_NO_SESSION",
                        "that delegation has no remote session yet",
                    );
                };
                // A session archived at settle is hidden from its agent's list;
                // continuing it would run a turn whose answer never comes back.
                // Refusing is the honest answer, and starting a new delegation is
                // what the caller should do next.
                if record.archived {
                    return CommandResponse::error(
                        "REMOTE_SESSION_ARCHIVED",
                        "that delegation's session was archived when its task finished; \
                         start a new delegation, or turn auto-archive off to keep sessions",
                    );
                }
                let reference = remote::PeerRef {
                    device_id: record.peer.clone(),
                    name: record.peer_name.clone(),
                };
                let cwd = record.cwd.clone();
                let started = if record.route == remote::ROUTE_LOCAL {
                    self.remote.start_local(
                        self.continued_launch(&record, cwd),
                        message,
                        Some(session),
                    )
                } else if record.route == "lan" {
                    let Some(address) = record.address else {
                        return CommandResponse::error(
                            "REMOTE_NO_SESSION",
                            "that LAN delegation did not record its address",
                        );
                    };
                    let credentials = match self.lan_credentials().await {
                        Ok(credentials) => credentials,
                        Err(error) => return CommandResponse::error("LAN_UNAVAILABLE", error),
                    };
                    self.remote.start_lan_with_session(
                        reference,
                        address,
                        credentials,
                        self.continued_launch(&record, cwd),
                        message,
                        session,
                    )
                } else {
                    let directory = match self.peer_directory().await {
                        Ok(directory) => directory,
                        Err((code, message)) => return CommandResponse::error(code, message),
                    };
                    let Some(target) = directory
                        .into_iter()
                        .find(|candidate| candidate.device_id == record.peer)
                    else {
                        return self.peer_unknown_response();
                    };
                    if !target.online {
                        return self.peer_offline_response();
                    }
                    let credentials = match self.connect_peer(&record.peer, "dsh").await {
                        Ok(credentials) => credentials,
                        Err((code, message)) => return CommandResponse::error(code, message),
                    };
                    self.remote.start_with_session(
                        reference,
                        credentials,
                        self.continued_launch(&record, cwd),
                        message,
                        session,
                    )
                };
                match started {
                    Ok(next) => CommandResponse::ok(json!({
                        "delegation": next,
                        "continuedFrom": id,
                    })),
                    Err(message) => CommandResponse::error("REMOTE_START_FAILED", message),
                }
            }
            Command::LocalOptions => self.local_options().await,
            Command::LocalDelegate {
                cwd,
                permission,
                provider,
                model,
                reasoning_effort,
                prompt,
            } => {
                let launch = self.delegation_launch(
                    cwd,
                    permission,
                    provider,
                    model,
                    reasoning_effort,
                    &caller,
                );
                match self.remote.start_local(launch, prompt, None) {
                    Ok(record) => CommandResponse::ok(json!({ "delegation": record })),
                    Err(message) => CommandResponse::error("LOCAL_START_FAILED", message),
                }
            }
            Command::LocalSend { id, message } => {
                if message.trim().is_empty() {
                    return CommandResponse::error("MALFORMED_FRAME", "the follow-up is empty");
                }
                let Some(record) = self.remote.get(&id) else {
                    return CommandResponse::error("REMOTE_UNKNOWN", "no such delegation");
                };
                if record.route != remote::ROUTE_LOCAL {
                    return CommandResponse::error(
                        "REMOTE_NOT_LOCAL",
                        "that delegation did not run on this computer",
                    );
                }
                let Some(session) = record.session_id.clone() else {
                    return CommandResponse::error(
                        "REMOTE_NO_SESSION",
                        "that delegation has no local session yet",
                    );
                };
                if record.archived {
                    return CommandResponse::error(
                        "REMOTE_SESSION_ARCHIVED",
                        "that delegation's session was archived when its task finished; \
                         start a new delegation, or turn auto-archive off to keep sessions",
                    );
                }
                let mut launch = self.continued_launch(&record, record.cwd.clone());
                launch.permission = record.permission.clone();
                launch.provider = record.provider.clone();
                launch.model = record.model.clone();
                launch.reasoning_effort = record.reasoning_effort.clone();
                match self.remote.start_local(launch, message, Some(session)) {
                    Ok(next) => CommandResponse::ok(json!({
                        "delegation": next,
                        "continuedFrom": id,
                    })),
                    Err(message) => CommandResponse::error("LOCAL_START_FAILED", message),
                }
            }
            Command::AccountLogout => match self.account.logout().await {
                Ok(()) => CommandResponse::done(),
                Err(error) => CommandResponse::error(error.code, error.message),
            },
            Command::SetTheme { theme } => {
                if !valid_theme(&theme) {
                    return CommandResponse::error("MALFORMED_FRAME", "unknown theme");
                }
                self.set_theme(&theme);
                CommandResponse::done()
            }
            Command::SetAccent { accent } => {
                if !valid_accent(&accent) {
                    return CommandResponse::error("MALFORMED_FRAME", "unknown accent");
                }
                self.set_accent(&accent);
                CommandResponse::done()
            }
            Command::SetNarratorPrefs {
                tier,
                cloud_endpoint,
                cloud_model,
                cloud_api_key,
            } => {
                match self
                    .narrator_prefs
                    .update(tier, cloud_endpoint, cloud_model, cloud_api_key)
                {
                    Ok(narrator) => {
                        match narrator.tier {
                            agi_protocol::NarratorTier::Mizarllm => {
                                self.model_service.select_for_tier_async(false).await;
                                self.sync_layout();
                            }
                            agi_protocol::NarratorTier::MizarllmLite => {
                                self.model_service.select_for_tier_async(true).await;
                                self.sync_layout();
                            }
                            agi_protocol::NarratorTier::Cloud => {
                                self.model_service.stop_sidecar().await;
                            }
                        }
                        self.publish(ApiEvent::NarratorPrefsChanged {
                            narrator: narrator.clone(),
                        });
                        CommandResponse::ok(narrator)
                    }
                    Err(message) => CommandResponse::error("NARRATOR_PREFS_FAILED", message),
                }
            }
            Command::Reconnect { engine: id } => {
                let Some(engine) = self.engine(id) else {
                    return CommandResponse::error("UNKNOWN_ENGINE", "no such engine");
                };
                match engine.reconnect().await {
                    Ok(()) => CommandResponse::done(),
                    Err(error) => failure(error),
                }
            }
            Command::UsageOverview => self.usage_overview().await,
            Command::Activity { session, limit } => {
                let Some(engine) = self.engine(session.engine) else {
                    return CommandResponse::error("UNKNOWN_ENGINE", "no such engine");
                };
                match engine.activity(&session, limit.unwrap_or(120)).await {
                    Ok(entries) => CommandResponse::ok(entries),
                    Err(error) => failure(error),
                }
            }
            Command::Stats { session } => {
                let Some(engine) = self.engine(session.engine) else {
                    return CommandResponse::error("UNKNOWN_ENGINE", "no such engine");
                };
                match engine.stats(&session).await {
                    Ok(stats) => CommandResponse::ok(stats),
                    Err(error) => failure(error),
                }
            }
            Command::Deliverables { session } => {
                let Some(engine) = self.engine(session.engine) else {
                    return CommandResponse::error("UNKNOWN_ENGINE", "no such engine");
                };
                match engine.deliverables(&session).await {
                    Ok(files) => CommandResponse::ok(files),
                    Err(error) => failure(error),
                }
            }
            Command::Models { engine: id } => {
                let Some(engine) = self.engine(id) else {
                    return CommandResponse::error("UNKNOWN_ENGINE", "no such engine");
                };
                match engine.models().await {
                    Ok(models) => CommandResponse::ok(models),
                    Err(error) => failure(error),
                }
            }
            Command::Permissions { engine: id } => {
                let Some(engine) = self.engine(id) else {
                    return CommandResponse::error("UNKNOWN_ENGINE", "no such engine");
                };
                match engine.permissions().await {
                    Ok(presets) => CommandResponse::ok(presets),
                    Err(error) => failure(error),
                }
            }
            Command::Create { engine: id, cwd } => {
                let Some(engine) = self.engine(id) else {
                    return CommandResponse::error("UNKNOWN_ENGINE", "no such engine");
                };
                match engine.create(cwd.as_deref()).await {
                    Ok(session) => CommandResponse::ok(session),
                    Err(error) => failure(error),
                }
            }
            Command::Rename { session, title } => {
                let Some(engine) = self.engine(session.engine) else {
                    return CommandResponse::error("UNKNOWN_ENGINE", "no such engine");
                };
                match engine.rename(&session, &title).await {
                    Ok(()) => CommandResponse::done(),
                    Err(error) => failure(error),
                }
            }
            Command::Archive {
                session,
                stop_activity,
            } => {
                let Some(engine) = self.engine(session.engine) else {
                    return CommandResponse::error("UNKNOWN_ENGINE", "no such engine");
                };
                match engine
                    .archive(&session, stop_activity.unwrap_or(false))
                    .await
                {
                    Ok(()) => CommandResponse::done(),
                    Err(error) => failure(error),
                }
            }
            Command::Workspaces { engine: id } => {
                let Some(engine) = self.engine(id) else {
                    return CommandResponse::error("UNKNOWN_ENGINE", "no such engine");
                };
                match engine.workspaces().await {
                    Ok(workspaces) => CommandResponse::ok(workspaces),
                    Err(error) => failure(error),
                }
            }
            Command::Balance { engine: id } => {
                let Some(engine) = self.engine(id) else {
                    return CommandResponse::error("UNKNOWN_ENGINE", "no such engine");
                };
                match engine.balance().await {
                    Ok(balance) => CommandResponse::ok(balance),
                    Err(error) => failure(error),
                }
            }
            Command::ReadFile { session, path } => {
                let Some(engine) = self.engine(session.engine) else {
                    return CommandResponse::error("UNKNOWN_ENGINE", "no such engine");
                };
                match engine.read_file(&session, &path).await {
                    Ok(preview) => CommandResponse::ok(preview),
                    Err(error) => failure(error),
                }
            }
            Command::Pairing { refresh } => {
                let source = self
                    .pairing
                    .read()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .clone();
                match source {
                    Some(source) => CommandResponse::ok(source.pairing_view(refresh)),
                    None => CommandResponse::error(
                        "NO_PAIRING",
                        "this build has no phone server to pair with",
                    ),
                }
            }
            Command::ModelState => CommandResponse::ok(self.model_service.state()),
            Command::ModelCheck => CommandResponse::ok(self.refresh_model_check().await),
            Command::SkipUpdates {
                app,
                model,
                dsh_plugin,
            } => CommandResponse::ok(self.skip_updates(app, model, dsh_plugin)),
            Command::ModelDownload { version } => {
                match self.model_service.start_download(Some(version)) {
                    Ok(started) => CommandResponse::ok(started),
                    Err(error) => CommandResponse::error("MODEL_DOWNLOAD_REFUSED", error),
                }
            }
            Command::ModelCancel => CommandResponse::ok(self.model_service.cancel()),
            Command::ModelActivate { id } => match self.activate_model(&id) {
                Ok(manifest) => CommandResponse::ok(manifest.id),
                Err(error) => CommandResponse::error("MODEL_ACTIVATE_FAILED", error),
            },
            Command::ModelRemove { version } => match self.model_service.remove(&version) {
                Ok(()) => CommandResponse::done(),
                Err(error) => CommandResponse::error("MODEL_REMOVE_FAILED", error),
            },
            Command::ModelRollback => match self.model_service.rollback() {
                Ok(manifest) => CommandResponse::ok(manifest.version),
                Err(error) => CommandResponse::error("MODEL_ROLLBACK_FAILED", error),
            },
            Command::EngineRescan => CommandResponse::ok(self.rescan_engines()),
            Command::EngineConfigure { engine, enabled } => {
                // The dependency first, the flag second: a flag that says
                // "configured" while the hooks failed turns the agent page's
                // one-click fix into a lie.
                if enabled && engine == EngineId::Claude {
                    if let Err(error) = self.install_claude_hooks() {
                        tracing::warn!("hooks: {error}");
                        return CommandResponse::error("HOOKS_NOT_INSTALLED", error);
                    }
                }
                self.set_engine_configured(engine, enabled);
                CommandResponse::ok(self.engine_configured(engine))
            }
            Command::Dependencies { engine } => {
                CommandResponse::ok(dependencies::check(self, engine))
            }
            Command::DependenciesRepair { engine } => {
                CommandResponse::ok(dependencies::repair(self, engine).await)
            }
            Command::Tools => CommandResponse::ok(tools::views(self)),
            Command::SetToolEnabled { tool, enabled } => {
                // One native confirmation, and only on the first enable. The
                // closure lives in the desktop shell; a headless build has none
                // and therefore confirms nothing.
                if tool == tools::COMPUTER_USE
                    && enabled
                    && tools::computer_use_available()
                    && !self.preferences_tool_prefs().computer_use
                {
                    if let Some(confirm) = self.computer_use_confirm_hook() {
                        match confirm().await {
                            Ok(true) => {}
                            Ok(false) => {
                                return CommandResponse::error(
                                    "TOOL_NOT_SET",
                                    "用户未确认启用 computer use",
                                )
                            }
                            Err(error) => {
                                return CommandResponse::error(
                                    "TOOL_NOT_SET",
                                    format!("原生确认失败：{error}"),
                                )
                            }
                        }
                    }
                }
                match tools::set_enabled(self, &tool, enabled).await {
                    Ok(rows) => CommandResponse::ok(rows),
                    Err(error) => CommandResponse::error("TOOL_NOT_SET", error),
                }
            }
            Command::ToolDependencies { tool, fix } => {
                let answer = if fix {
                    tools::ensure(self, &tool).await
                } else {
                    tools::check(self, &tool)
                };
                match answer {
                    Ok(report) => CommandResponse::ok(report),
                    Err(error) => CommandResponse::error("TOOL_UNKNOWN", error),
                }
            }
            Command::ToolPermissionPane { tool, item } => {
                match tools::permission_pane(&tool, item.as_deref()) {
                    Some(url) => match agi_platform::open_url(url) {
                        Ok(()) => CommandResponse::ok(serde_json::json!({ "opened": true })),
                        Err(error) => CommandResponse::error(
                            "OPEN_FAILED",
                            format!("the settings pane: {error}"),
                        ),
                    },
                    None => CommandResponse::error(
                        "TOOL_NO_PANE",
                        "这个工具没有需要单独授权的系统设置".to_string(),
                    ),
                }
            }
            Command::DshPluginCheck => CommandResponse::ok(self.refresh_dsh_plugin(true).await),
            Command::DshPluginUpdate => match self.install_dsh_plugin(None).await {
                Ok(view) => CommandResponse::ok(view),
                Err(error) => CommandResponse::error("DSH_PLUGIN_UPDATE_FAILED", error),
            },
            Command::OnboardingComplete => CommandResponse::ok(self.set_onboarding_done(true)),
            Command::OnboardingReset => CommandResponse::ok(self.set_onboarding_done(false)),
            Command::DatasetShare { enabled } => {
                CommandResponse::ok(dataset::set_enabled(self, enabled))
            }
            Command::DatasetExclude { projects } => {
                CommandResponse::ok(dataset::set_excluded(self, projects))
            }
            Command::Ping => CommandResponse::done(),
            Command::Messages {
                session,
                limit,
                before,
            } => {
                let engine = match self.engine(session.engine) {
                    Some(engine) => engine,
                    None => return CommandResponse::error("UNKNOWN_ENGINE", "no such engine"),
                };
                match engine.records(&session, limit.unwrap_or(200), before).await {
                    Ok(records) => CommandResponse::ok(records),
                    Err(error) => failure(error),
                }
            }
            Command::Prompt { session, text } => {
                let engine = match self.engine(session.engine) {
                    Some(engine) => engine,
                    None => return CommandResponse::error("UNKNOWN_ENGINE", "no such engine"),
                };
                match engine.prompt(&session, &text).await {
                    Ok(()) => CommandResponse::done(),
                    Err(error) => failure(error),
                }
            }
            Command::Steer { session, text } => {
                let engine = match self.engine(session.engine) {
                    Some(engine) => engine,
                    None => return CommandResponse::error("UNKNOWN_ENGINE", "no such engine"),
                };
                match engine.steer(&session, &text).await {
                    Ok(()) => CommandResponse::done(),
                    Err(error) => failure(error),
                }
            }
            Command::Fork { session, at_seq } => {
                let engine = match self.engine(session.engine) {
                    Some(engine) => engine,
                    None => return CommandResponse::error("UNKNOWN_ENGINE", "no such engine"),
                };
                match engine.fork(&session, at_seq).await {
                    Ok(key) => CommandResponse::ok(key),
                    Err(error) => failure(error),
                }
            }
            Command::Cancel { session } => {
                let engine = match self.engine(session.engine) {
                    Some(engine) => engine,
                    None => return CommandResponse::error("UNKNOWN_ENGINE", "no such engine"),
                };
                match engine.cancel(&session).await {
                    Ok(()) => CommandResponse::done(),
                    Err(error) => failure(error),
                }
            }
            Command::Compact { session } => {
                let engine = match self.engine(session.engine) {
                    Some(engine) => engine,
                    None => return CommandResponse::error("UNKNOWN_ENGINE", "no such engine"),
                };
                match engine.compact(&session).await {
                    Ok(()) => CommandResponse::done(),
                    Err(error) => failure(error),
                }
            }
            Command::Answer {
                id,
                outcome,
                answers,
            } => {
                let engine_id = self.store_read().interaction_engine.get(&id).copied();
                let Some(engine_id) = engine_id else {
                    return CommandResponse::error(
                        "UNKNOWN_INTERACTION",
                        "nothing is waiting on that id",
                    );
                };
                let Some(engine) = self.engine(engine_id) else {
                    return CommandResponse::error("UNKNOWN_ENGINE", "no such engine");
                };
                let answer = agi_engine::Answer { outcome, answers };
                match engine.answer(&id, answer).await {
                    Ok(()) => CommandResponse::done(),
                    Err(error) => failure(error),
                }
            }
            Command::SetModel { session, model } => {
                let engine = match self.engine(session.engine) {
                    Some(engine) => engine,
                    None => return CommandResponse::error("UNKNOWN_ENGINE", "no such engine"),
                };
                match engine.set_model(&session, &model).await {
                    Ok(()) => CommandResponse::done(),
                    Err(error) => failure(error),
                }
            }
            Command::SetPermission { session, preset } => {
                let engine = match self.engine(session.engine) {
                    Some(engine) => engine,
                    None => return CommandResponse::error("UNKNOWN_ENGINE", "no such engine"),
                };
                match engine.set_permission(&session, &preset).await {
                    Ok(()) => CommandResponse::done(),
                    Err(error) => failure(error),
                }
            }
        }
    }
}

/// Something that can issue a pairing code.
///
/// A trait rather than a direct call because the phone server depends on the
/// kernel, not the other way round: the kernel asks whoever is composed, and a
/// build without a phone server simply has nobody to ask.
/// The paired phones, for anything outside the window that lists them.
pub trait DeviceStatusSource: Send + Sync {
    /// Every phone that may connect, with whether it is connected now.
    fn device_views(&self) -> Vec<agi_protocol::api::DeviceView>;

    /// Revoke one roster entry and close its live connections.
    ///
    /// The default answers `false`: a build that composes no phone server (a
    /// test, a daemon without one) has nothing to revoke, and the window then
    /// says so instead of claiming a deletion that never happened.
    fn revoke_device(&self, _id: &str) -> bool {
        false
    }

    /// Revoke every token this account minted for one device, and close their
    /// connections. Returns how many were revoked.
    ///
    /// A device may hold a phone token (`account:<user>:<device>`) and a peer
    /// token (`peer:<user>:<device>`), each maybe scoped to an engine; removing
    /// the device has to kill all of them, which is why matching lives here
    /// rather than in the account client.
    fn revoke_account_device(&self, _account: &str, _device: &str) -> usize {
        0
    }
}

pub trait PairingSource: Send + Sync {
    /// The code to show, refreshed when asked.
    fn pairing_view(&self, refresh: bool) -> agi_protocol::api::PairingView;
}

/// What the window needs to know about the tunnel.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RelayStatus {
    pub connected: bool,
    /// The room the relay assigned, once it has.
    pub room: Option<String>,
    /// The relay origin this tunnel is on, when one is configured.
    pub url: Option<String>,
}

/// A tunnel that can say whether it is up.
pub trait RelayStatusSource: Send + Sync {
    fn relay_status(&self) -> RelayStatus;
}

/// Where the account service lives: the official relay unless a launch says
/// otherwise.
fn account_base() -> String {
    std::env::var("AGI_ACCOUNT_URL")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| account::OFFICIAL_ACCOUNT_URL.to_string())
}

/// Turn an engine failure into the API's error shape.
fn failure(error: EngineError) -> CommandResponse {
    CommandResponse::error(error.code(), error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use agi_engine::Answer;
    use agi_protocol::api::{ModelUsage, UsageDay};
    use agi_protocol::engine::Capabilities;
    use async_trait::async_trait;

    /// An unchanged server choice has to come back, not hang.
    ///
    /// The window reads `preferences.json` before boot and passes the result
    /// into the kernel, so a machine that has never run this build sends the
    /// default — which compares equal to the default the kernel loaded. That
    /// branch used to answer `server_view()` from inside the write guard, and
    /// `server_view` reads the same lock: one thread waiting on itself, no
    /// panic, no log, no window. It is the first launch of every install.
    #[test]
    fn an_unchanged_server_choice_returns_instead_of_deadlocking() {
        let core = Core::new(Vec::new());
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let answer = core
                .set_server_prefs(ServerPrefs::default())
                .map(|view| view.mode);
            let _ = sender.send(answer);
        });
        let answer = receiver
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("set_server_prefs deadlocked on an unchanged choice");
        assert_eq!(answer.expect("the default choice is valid"), "official");
    }

    #[tokio::test]
    async fn update_preferences_and_checks_are_persisted_and_snapshotted() {
        let dir = tempfile::tempdir().unwrap();
        let model_service = ModelService::open(dir.path().join("models"));
        model_service.route_sources(Vec::new());
        let core = Core::with_model_service(Vec::new(), model_service);
        let preferences_path = dir.path().join("preferences.json");
        core.load_preferences(preferences_path.clone());
        let mut events = core.subscribe();

        let first = core.skip_updates(Some("0.4.2".into()), None, None);
        assert_eq!(first.app.as_deref(), Some("0.4.2"));
        let merged = core.skip_updates(None, Some("0.5.0".into()), None);
        assert_eq!(merged.app.as_deref(), Some("0.4.2"));
        assert_eq!(merged.model.as_deref(), Some("0.5.0"));
        let persisted = read_preferences(&preferences_path).expect("preferences were saved");
        assert_eq!(persisted.skipped_updates, merged);

        assert!(matches!(
            events.recv().await.unwrap(),
            ApiEvent::SkippedUpdatesChanged { skipped } if skipped.app.as_deref() == Some("0.4.2")
        ));
        assert!(matches!(
            events.recv().await.unwrap(),
            ApiEvent::SkippedUpdatesChanged { skipped } if skipped.model.as_deref() == Some("0.5.0")
        ));

        core.set_app_update(AppUpdateView {
            current: "0.4.0".into(),
            latest: Some("0.4.3".into()),
            available: true,
            installable: true,
            supported: true,
            ..Default::default()
        });
        let check = core.refresh_model_check().await;
        assert!(check.last_checked.is_some());
        let snapshot = core.snapshot();
        assert_eq!(
            snapshot
                .app_update
                .as_ref()
                .and_then(|update| update.latest.as_deref()),
            Some("0.4.3")
        );
        assert_eq!(
            snapshot
                .model_check
                .as_ref()
                .and_then(|model| model.last_checked),
            check.last_checked
        );
        assert_eq!(snapshot.skipped_updates, merged);

        assert!(matches!(
            events.recv().await.unwrap(),
            ApiEvent::AppUpdateChanged { update } if update.latest.as_deref() == Some("0.4.3")
        ));
        assert!(matches!(
            events.recv().await.unwrap(),
            ApiEvent::ModelCheckChanged { check: changed } if changed.last_checked == check.last_checked
        ));
    }

    /// An adapter that answers from memory, so the kernel's own logic is what
    /// these tests exercise.
    struct Fake {
        id: EngineId,
        sessions: Vec<Session>,
        /// `None` means this adapter cannot say — what a machine without the
        /// product installed does.
        usage: Option<Vec<UsageDay>>,
        events: broadcast::Sender<EngineEvent>,
        bridge: std::sync::atomic::AtomicBool,
    }

    impl Fake {
        fn new(id: EngineId, sessions: Vec<Session>, usage: Option<Vec<UsageDay>>) -> Arc<Self> {
            let (events, _) = broadcast::channel(8);
            Arc::new(Self {
                id,
                sessions,
                usage,
                events,
                bridge: std::sync::atomic::AtomicBool::new(true),
            })
        }

        fn set_bridged(&self, bridged: bool) {
            self.bridge
                .store(bridged, std::sync::atomic::Ordering::Relaxed);
        }

        fn emit(&self, event: EngineEvent) {
            let _ = self.events.send(event);
        }
    }

    #[test]
    fn a_launch_with_nobody_listening_holds_no_judge() {
        let core = Core::new(Vec::new());
        assert!(
            !core.has_judge(),
            "the judge is bought by a phone socket, not by a launch"
        );
        assert_eq!(core.phones_attached(), 0);
    }

    #[test]
    fn the_phone_count_is_a_count_and_never_goes_negative() {
        let core = Core::new(Vec::new());
        core.phone_attached();
        core.phone_attached();
        assert_eq!(core.phones_attached(), 2, "two sockets are two leases");
        core.phone_detached();
        assert_eq!(core.phones_attached(), 1);
        core.phone_detached();
        core.phone_detached();
        assert_eq!(core.phones_attached(), 0, "an extra detach is not -1");
    }

    #[tokio::test]
    async fn an_idle_desktop_lets_the_judge_go() {
        let core = Core::new(Vec::new());
        core.install_test_judge();
        // A phone that is still attached is never idle, whatever the clock says.
        core.phone_attached();
        assert!(!core.release_judge_if_idle(Duration::ZERO).await);

        core.phone_detached();
        assert!(
            core.release_judge_if_idle(Duration::ZERO).await,
            "once nothing is attached the model is the desktop's to give back"
        );
        assert!(!core.has_judge());
        assert!(
            !core.release_judge_if_idle(Duration::ZERO).await,
            "releasing nothing twice must not kill a sidecar somebody restarted"
        );
    }

    #[tokio::test]
    async fn a_running_turn_keeps_the_judge_while_the_phone_is_asleep() {
        let core = Core::new(Vec::new());
        core.install_test_judge();
        {
            let mut store = core.store_write();
            let mut session = Session::bare(SessionKey::new(EngineId::Dsh, "s-1"), 0);
            session.running = true;
            store.sessions.insert(session.key.clone(), session);
        }

        // No socket is open -- the phone is in a pocket -- and the turn is still
        // running. The verdict is what takes the row off the island, so the judge
        // stays even though nobody is listening right now.
        assert_eq!(core.phones_attached(), 0);
        assert!(core.any_running());
        assert!(!core.release_judge_if_idle(Duration::ZERO).await);
        assert!(core.has_judge());

        // Once the turn is over the same call lets it go.
        {
            let mut store = core.store_write();
            for session in store.sessions.values_mut() {
                session.running = false;
            }
        }
        assert!(core.release_judge_if_idle(Duration::ZERO).await);
        assert!(!core.has_judge());
    }

    #[tokio::test]
    async fn a_phone_that_comes_back_installs_the_judge_again() {
        let core = Core::new(Vec::new());
        core.install_test_judge();
        core.phone_detached();
        assert!(core.release_judge_if_idle(Duration::ZERO).await);
        assert!(!core.has_judge());

        // The manifest is what a phone-less desktop kept; on a machine with no
        // model installed there is nothing to rebuild, and that is not a failure.
        core.phone_attached();
        assert_eq!(core.phones_attached(), 1);
    }

    #[test]
    fn a_turn_that_streamed_can_be_read_back_for_replay() {
        let core = Core::new(Vec::new());
        let key = SessionKey::new(EngineId::Dsh, "s-1");
        assert!(
            core.stream_of(&key).is_none(),
            "a session that never ran has nothing to replay, and that is not an error"
        );

        core.advance(&key, &record(1, 4, RecordKind::TurnStart, None));
        core.advance(
            &key,
            &record(2, 4, RecordKind::AssistantMessage, Some("我先看一下…")),
        );

        let replay = core.stream_of(&key).expect("the turn is on record");
        assert_eq!(replay.turn, Some(4));
        assert_eq!(replay.state, SessionState::StreamNarration);
        assert_eq!(replay.interval, 2);
        assert_eq!(replay.text_seq, "我先看一下…".len() as u32);
        assert!(!replay.truncated);
        assert_eq!(replay.entries.len(), 2);
        assert_eq!(replay.entries[0].state, SessionState::Thinking);
        assert_eq!(replay.entries[1].state, SessionState::StreamNarration);
        assert_eq!(replay.entries[1].text, "我先看一下…");

        // A new turn starts the replay over instead of appending to it.
        core.advance(&key, &record(3, 5, RecordKind::TurnStart, None));
        let next = core.stream_of(&key).unwrap();
        assert_eq!(next.turn, Some(5));
        assert_eq!(next.entries.len(), 1, "{:?}", next.entries);
        assert_eq!(next.entries[0].state, SessionState::Thinking);
    }

    #[test]
    fn an_identical_retained_record_does_not_create_another_history_revision() {
        let core = Core::new(Vec::new());
        let key = SessionKey::new(EngineId::Dsh, "s-history-duplicate");
        let first = record(1, 1, RecordKind::AssistantMessage, Some("one"));

        core.on_engine_event(
            EngineId::Dsh,
            EngineEvent::RecordAppended {
                session: key.clone(),
                record: first.clone(),
            },
        );
        assert!(
            core.session_history_revision(&key).is_none(),
            "an ordinary first append is not a replacement signal"
        );

        core.on_engine_event(
            EngineId::Dsh,
            EngineEvent::RecordAppended {
                session: key.clone(),
                record: first,
            },
        );

        assert!(core.session_history_revision(&key).is_none());
        let store = core.store_read();
        assert_eq!(store.records.get(&key).unwrap().len(), 1);
        assert_eq!(
            store.records.get(&key).unwrap()[0].text.as_deref(),
            Some("one")
        );
    }

    #[test]
    fn history_revision_replacement_updates_the_body_without_replaying_append_effects() {
        let core = Core::new(Vec::new());
        let key = SessionKey::new(EngineId::Dsh, "s-history-replacement");
        let first = record(1, 1, RecordKind::AssistantMessage, Some("old"));
        core.on_engine_event(
            EngineId::Dsh,
            EngineEvent::RecordAppended {
                session: key.clone(),
                record: first,
            },
        );
        let current = Session::bare(key.clone(), 1);
        core.on_engine_event(EngineId::Dsh, EngineEvent::SessionUpdated(current.clone()));
        let mut events = core.subscribe();
        let streamed_before = core.stream_of(&key).unwrap();

        let replacement = record(1, 1, RecordKind::AssistantMessage, Some("corrected"));
        core.on_engine_event(
            EngineId::Dsh,
            EngineEvent::RecordAppended {
                session: key.clone(),
                record: replacement.clone(),
            },
        );

        assert!(core.session_history_revision(&key).is_some());
        match events.try_recv().expect("the replacement record event") {
            ApiEvent::RecordAppended {
                session: event_session,
                record: event_record,
            } => {
                assert_eq!(event_session, key);
                assert_eq!(event_record, replacement);
            }
            other => panic!("unexpected replacement event: {other:?}"),
        }
        match events.try_recv().expect("the replacement session event") {
            ApiEvent::SessionUpdated { session } => assert_eq!(session, current),
            other => panic!("unexpected replacement event: {other:?}"),
        }
        let store = core.store_read();
        let retained = store.records.get(&key).unwrap();
        assert_eq!(retained.len(), 1);
        assert_eq!(&retained[0], &replacement);
        drop(store);
        assert_eq!(
            core.stream_of(&key).unwrap(),
            streamed_before,
            "replacement changed canonical storage, not the live append journal"
        );
    }

    #[test]
    fn ordinary_appends_do_not_mint_a_history_revision_until_a_replacement() {
        let core = Core::new(Vec::new());
        let key = SessionKey::new(EngineId::Dsh, "s-history-append");
        core.on_engine_event(
            EngineId::Dsh,
            EngineEvent::RecordAppended {
                session: key.clone(),
                record: record(1, 1, RecordKind::AssistantMessage, Some("one")),
            },
        );
        assert!(core.session_history_revision(&key).is_none());

        core.on_engine_event(
            EngineId::Dsh,
            EngineEvent::RecordAppended {
                session: key.clone(),
                record: record(2, 1, RecordKind::AssistantMessage, Some("two")),
            },
        );
        assert!(core.session_history_revision(&key).is_none());

        core.on_engine_event(
            EngineId::Dsh,
            EngineEvent::RecordAppended {
                session: key.clone(),
                record: record(2, 1, RecordKind::AssistantMessage, Some("two corrected")),
            },
        );
        let revision = core
            .session_history_revision(&key)
            .expect("a replacement mints the first revision");
        core.on_engine_event(
            EngineId::Dsh,
            EngineEvent::RecordAppended {
                session: key.clone(),
                record: record(3, 1, RecordKind::AssistantMessage, Some("three")),
            },
        );

        assert_eq!(core.session_history_revision(&key), Some(revision));
        assert_eq!(core.store_read().records.get(&key).unwrap().len(), 3);
    }

    #[test]
    fn history_revisions_do_not_repeat_across_core_lifetimes() {
        let key = SessionKey::new(EngineId::Dsh, "s-history-restart");
        let first = record(1, 1, RecordKind::AssistantMessage, Some("same"));
        let one = Core::new(Vec::new());
        let two = Core::new(Vec::new());
        for core in [&one, &two] {
            core.on_engine_event(
                EngineId::Dsh,
                EngineEvent::RecordAppended {
                    session: key.clone(),
                    record: first.clone(),
                },
            );
            core.on_engine_event(
                EngineId::Dsh,
                EngineEvent::RecordAppended {
                    session: key.clone(),
                    record: record(1, 1, RecordKind::AssistantMessage, Some("changed")),
                },
            );
        }

        let first = one.session_history_revision(&key).unwrap();
        let second = two.session_history_revision(&key).unwrap();
        assert_ne!(first, second);
    }

    #[test]
    fn removing_a_session_retires_its_history_revision() {
        let core = Core::new(Vec::new());
        let key = SessionKey::new(EngineId::Dsh, "s-history-removed");
        core.on_engine_event(
            EngineId::Dsh,
            EngineEvent::RecordAppended {
                session: key.clone(),
                record: record(1, 1, RecordKind::AssistantMessage, Some("gone")),
            },
        );
        core.on_engine_event(
            EngineId::Dsh,
            EngineEvent::RecordAppended {
                session: key.clone(),
                record: record(1, 1, RecordKind::AssistantMessage, Some("gone corrected")),
            },
        );
        assert!(core.session_history_revision(&key).is_some());

        core.on_engine_event(EngineId::Dsh, EngineEvent::SessionRemoved(key.clone()));

        assert!(core.session_history_revision(&key).is_none());
        assert!(!core.store_read().records.contains_key(&key));
    }

    #[test]
    fn the_lamp_is_bridged_even_with_no_turn_running() {
        let core = Core::new(vec![
            Fake::new(EngineId::Codex, Vec::new(), None) as Arc<dyn Engine>
        ]);
        // Not enabled here: even a bridged adapter must not light up.
        let idle = core.status_of(EngineId::Codex).unwrap();
        assert!(idle.connected, "the fake adapter can take a prompt");
        assert!(!idle.engaged, "but the operator never switched it on");

        core.set_engine_configured(EngineId::Codex, true);
        let idle = core.status_of(EngineId::Codex).unwrap();
        assert!(idle.connected);
        assert!(
            idle.engaged,
            "a standing bridge is the lamp's evidence, not a running turn"
        );

        // DSH answers the same way: its plugin is the standing link.
        let dsh = Core::new(vec![
            Fake::new(EngineId::Dsh, Vec::new(), None) as Arc<dyn Engine>
        ]);
        dsh.set_engine_configured(EngineId::Dsh, true);
        let attached = dsh.status_of(EngineId::Dsh).unwrap();
        assert!(attached.connected);
        assert!(attached.engaged);
    }

    #[test]
    fn a_completion_is_bridged_only_when_the_turn_started_bridged() {
        let fake = Fake::new(EngineId::Dsh, Vec::new(), None);
        let core = Core::new(vec![fake.clone() as Arc<dyn Engine>]);
        core.set_engine_configured(EngineId::Dsh, true);
        let key = SessionKey::new(EngineId::Dsh, "s-bridge");

        let mut start = Session::bare(key.clone(), 0);
        start.running = true;
        let mut finish = Session::bare(key.clone(), 0);
        finish.running = false;

        // A turn that began before the bridge existed is not a bridged turn.
        fake.set_bridged(false);
        core.on_engine_event(EngineId::Dsh, EngineEvent::SessionUpdated(start.clone()));
        core.on_engine_event(EngineId::Dsh, EngineEvent::SessionUpdated(finish.clone()));
        assert!(!core.take_bridged_finish(&key));

        // The same turn, now started while the bridge is attached, counts once.
        fake.set_bridged(true);
        core.on_engine_event(EngineId::Dsh, EngineEvent::SessionUpdated(start));
        core.on_engine_event(EngineId::Dsh, EngineEvent::SessionUpdated(finish));
        assert!(core.take_bridged_finish(&key));
        assert!(!core.take_bridged_finish(&key), "the fact is consumed once");
    }

    #[test]
    fn a_silent_status_observation_does_not_retire_completion_eligibility() {
        let fake = Fake::new(EngineId::Claude, Vec::new(), None);
        let core = Core::new(vec![fake.clone() as Arc<dyn Engine>]);
        let key = SessionKey::new(EngineId::Claude, "s-silent-bridge");
        core.set_engine_configured(EngineId::Claude, true);
        core.publish_changed_engine_statuses();

        let mut running = Session::bare(key.clone(), 0);
        running.running = true;
        core.on_engine_event(
            EngineId::Claude,
            EngineEvent::SessionUpdated(running.clone()),
        );
        fake.set_bridged(false);
        core.publish_changed_engine_statuses();
        assert!(
            core.take_bridged_finish(&key),
            "a process-presence poll is read-only for notification semantics"
        );

        fake.set_bridged(true);
        core.on_engine_event(EngineId::Claude, EngineEvent::SessionUpdated(running));
        fake.set_bridged(false);
        core.on_engine_event(
            EngineId::Claude,
            EngineEvent::StatusChanged {
                connected: false,
                detail: Some("explicit disconnect".to_string()),
            },
        );
        assert!(
            !core.take_bridged_finish(&key),
            "an explicit disconnect still retires an in-flight completion"
        );
    }

    #[tokio::test]
    async fn a_healthy_codex_link_is_not_reconnected_by_the_dependency_button() {
        let core = Core::new(vec![
            Fake::new(EngineId::Codex, Vec::new(), None) as Arc<dyn Engine>
        ]);
        let report = crate::dependencies::repair(&core, EngineId::Codex).await;
        assert!(report.ok, "{:?}", report.items);
        assert!(report.changed.is_empty(), "{:?}", report.changed);
        assert!(report.error.is_none(), "{:?}", report.error);
    }

    #[test]
    fn the_packaged_sidecar_is_found_below_resources_bin() {
        let dir = tempfile::tempdir().unwrap();
        let macos = dir.path().join("Contents/MacOS");
        let resources = dir.path().join("Contents/Resources/bin");
        std::fs::create_dir_all(&macos).unwrap();
        std::fs::create_dir_all(&resources).unwrap();
        let exe = macos.join("AGI Mizar");
        std::fs::write(&exe, b"app").unwrap();
        let sidecar = resources.join("agi-remote");
        std::fs::write(&sidecar, b"sidecar").unwrap();
        // The same resolver the report and the YAML entry spell the path with:
        // `dunce` on Windows, so no `\\?\` prefix reaches either surface.
        assert_eq!(
            find_remote_installer(&exe),
            Some(agi_platform::canonicalize(&sidecar).unwrap())
        );
    }

    #[test]
    fn remote_prefs_are_off_by_default_and_survive_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("preferences.json");
        let core = Core::new(Vec::new());
        core.load_preferences(path.clone());
        assert!(
            !core.remote_prefs().enabled,
            "a new install accepts no peers"
        );
        core.set_remote_prefs(RemotePrefs {
            enabled: true,
            allow_lan: true,
            allow_wan: false,
            allow_all_workspaces: false,
            auto_archive: true,
            workspaces: vec!["/tmp/remote".to_string()],
            blocked: Vec::new(),
        });
        assert!(core.remote_workspace_allowed("/tmp/remote/"));
        assert!(!core.remote_workspace_allowed("/tmp/other"));
        core.set_remote_prefs(RemotePrefs {
            enabled: true,
            allow_lan: true,
            allow_wan: false,
            allow_all_workspaces: true,
            auto_archive: true,
            workspaces: Vec::new(),
            blocked: Vec::new(),
        });
        assert!(core.remote_workspace_allowed("/tmp/anything"));
        assert!(core.remote_workspace_allowed("C:\\Users\\anywhere"));
        // The same directory, spelled the way another platform would: Windows
        // separators, a trailing separator, and (on Windows) different case.
        if cfg!(windows) {
            assert!(core.remote_workspace_allowed("\\tmp\\remote\\"));
            assert!(core.remote_workspace_allowed("/TMP/REMOTE"));
        } else {
            assert!(core.remote_workspace_allowed("/tmp/remote"));
        }

        let again = Core::new(Vec::new());
        again.load_preferences(path);
        assert_eq!(again.remote_prefs(), core.remote_prefs());
    }

    /// A self-hosted install has no account to list computers from; the peers
    /// it paired with are the directory, and the token must never appear in the
    /// answer the window reads.
    #[tokio::test]
    async fn a_self_hosted_install_lists_the_peers_it_paired_with() {
        let dir = tempfile::tempdir().unwrap();
        let core = Core::new(Vec::new());
        core.load_preferences(dir.path().join("preferences.json"));
        core.set_server_prefs(ServerPrefs {
            mode: "selfHosted".to_string(),
            origin: "https://relay.example.com".to_string(),
            pin: String::new(),
        })
        .unwrap();

        let peers_path = dir.path().join("peers.json");
        std::fs::write(
            &peers_path,
            serde_json::to_vec(&serde_json::json!([
                {
                    "id": "host-issued",
                    "name": "Studio Mac",
                    "origin": "https://relay.example.com",
                    "room": "ROOM00000001",
                    "deviceId": "this-device",
                    "token": "mz_secret",
                    "pairedAt": 1_700_000_000_000i64
                },
                {
                    "id": "elsewhere",
                    "name": "Other Mac",
                    "origin": "https://other.example.com",
                    "room": "ROOM00000002",
                    "deviceId": "this-device",
                    "token": "mz_other",
                    "pairedAt": 1_700_000_000_001i64
                }
            ]))
            .unwrap(),
        )
        .unwrap();
        core.load_peers(peers_path);
        assert_eq!(core.peers.list().len(), 2, "both are on disk");

        let answer = core.dispatch(Command::RemotePeers).await;
        assert!(answer.ok, "the list failed: {:?}", answer.error);
        let value = answer.value.unwrap();
        let peers = value["peers"].as_array().unwrap();
        assert_eq!(peers.len(), 1, "only this server's peer is listed: {value}");
        assert_eq!(peers[0]["id"], "host-issued");
        assert_eq!(peers[0]["deviceId"], "host-issued");
        assert_eq!(peers[0]["name"], "Studio Mac");
        assert_eq!(peers[0]["origin"], "https://relay.example.com");
        assert_eq!(peers[0]["online"], true);
        assert_eq!(peers[0]["route"], "selfhost");
        assert_eq!(peers[0]["routes"][0], "selfhost");
        let wire = serde_json::to_string(&value).unwrap();
        assert!(!wire.contains("mz_secret"), "the token leaked: {wire}");
        assert!(!wire.contains("mz_other"));
        assert!(!value["thisDeviceId"].as_str().unwrap().is_empty());

        // An id from another server is not a peer of this one.
        let unknown = core
            .dispatch(Command::RemoteOptions {
                peer: "elsewhere".to_string(),
            })
            .await;
        assert!(!unknown.ok);
        assert_eq!(unknown.error.unwrap().code, "REMOTE_PEER_UNKNOWN");

        // Forgetting is local and idempotent.
        let forgotten = core
            .dispatch(Command::PeerForget {
                id: "host-issued".to_string(),
            })
            .await;
        assert_eq!(forgotten.value.unwrap()["removed"], true);
        let again = core
            .dispatch(Command::PeerForget {
                id: "host-issued".to_string(),
            })
            .await;
        assert_eq!(again.value.unwrap()["removed"], false);
        let empty = core.dispatch(Command::RemotePeers).await;
        assert_eq!(empty.value.unwrap()["peers"].as_array().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn the_self_hosted_pairing_commands_refuse_an_official_install() {
        let dir = tempfile::tempdir().unwrap();
        let core = Core::new(Vec::new());
        core.load_preferences(dir.path().join("preferences.json"));
        core.load_peers(dir.path().join("peers.json"));

        let list = core.dispatch(Command::SelfHostDesktops).await;
        assert!(!list.ok);
        assert_eq!(list.error.unwrap().code, "NOT_SELF_HOSTED");

        let pair = core
            .dispatch(Command::PeerPair {
                room: "ROOM00000001".to_string(),
                code: "K7QP-3M2X".to_string(),
            })
            .await;
        assert!(!pair.ok);
        assert_eq!(pair.error.unwrap().code, "NOT_SELF_HOSTED");
    }

    #[test]
    fn open_all_workspaces_is_the_default_but_an_explicit_no_wins() {
        let defaults = RemotePrefs::default();
        assert!(!defaults.enabled, "remote work is still opt-in");
        assert!(defaults.allow_all_workspaces);

        // A preference file from before the field existed gets the new
        // default, so a rebuild cannot silently narrow a running peer.
        let missing: RemotePrefs = serde_json::from_str("{}").unwrap();
        assert!(missing.allow_all_workspaces);

        // An operator who explicitly chose a whitelist keeps it.
        let explicit: RemotePrefs =
            serde_json::from_str(r#"{"allowAllWorkspaces":false}"#).unwrap();
        assert!(!explicit.allow_all_workspaces);
    }

    #[test]
    fn the_remote_installer_is_found_in_the_bundle_layout() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join(if cfg!(windows) {
            "AGI Mizar.exe"
        } else {
            "AGI Mizar"
        });
        std::fs::write(&app, b"app").unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let remote = bin.join(if cfg!(windows) {
            "agi-remote.exe"
        } else {
            "agi-remote"
        });
        std::fs::write(&remote, b"remote").unwrap();
        let found = find_remote_installer(&app).expect("the sidecar under bin/ is found");
        assert_eq!(found.file_name(), remote.file_name());
    }

    #[test]
    fn the_theme_is_remembered_between_launches() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("preferences.json");
        let core = Core::new(Vec::new());
        core.load_preferences(path.clone());
        assert_eq!(core.theme(), "system");

        core.set_theme("dark");
        assert_eq!(core.theme(), "dark");

        // A second launch reads what the first one wrote.
        let again = Core::new(Vec::new());
        again.load_preferences(path);
        assert_eq!(again.theme(), "dark");

        // A name this window cannot paint is refused rather than stored.
        core.set_theme("neon");
        assert_eq!(core.theme(), "dark");
    }

    #[test]
    fn the_accent_is_remembered_between_launches_and_rejects_unknown_values() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("preferences.json");
        let core = Core::new(Vec::new());
        core.load_preferences(path.clone());
        assert_eq!(core.accent(), "mizar");

        core.set_accent("emerald");
        assert_eq!(core.accent(), "emerald");

        let again = Core::new(Vec::new());
        again.load_preferences(path);
        assert_eq!(again.accent(), "emerald");

        core.set_accent("neon");
        assert_eq!(core.accent(), "emerald");
        assert_eq!(
            serde_json::from_value::<Preferences>(json!({ "theme": "dark" }))
                .unwrap()
                .accent,
            "mizar"
        );
    }

    #[test]
    fn appearance_observer_receives_valid_theme_and_accent() {
        let core = Core::new(Vec::new());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_observer = Arc::clone(&seen);
        core.install_appearance_observer(Arc::new(move |theme, accent| {
            seen_observer
                .lock()
                .unwrap()
                .push((theme.to_string(), accent.to_string()));
        }));
        core.set_theme("dark");
        core.set_accent("emerald");
        assert_eq!(
            *seen.lock().unwrap(),
            vec![
                ("dark".to_string(), "mizar".to_string()),
                ("dark".to_string(), "emerald".to_string())
            ]
        );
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
            (true, None)
        }

        fn bridge_attached(&self) -> (bool, Option<String>) {
            (self.bridge.load(std::sync::atomic::Ordering::Relaxed), None)
        }

        async fn sessions(&self) -> Result<Vec<Session>, EngineError> {
            Ok(self.sessions.clone())
        }

        async fn records(
            &self,
            _session: &SessionKey,
            _limit: usize,
            _before: Option<i64>,
        ) -> Result<Vec<Record>, EngineError> {
            Ok(Vec::new())
        }

        async fn prompt(&self, _session: &SessionKey, _text: &str) -> Result<(), EngineError> {
            Ok(())
        }

        async fn cancel(&self, _session: &SessionKey) -> Result<(), EngineError> {
            Ok(())
        }

        async fn answer(&self, _id: &str, _answer: Answer) -> Result<(), EngineError> {
            Ok(())
        }

        async fn set_model(&self, _session: &SessionKey, _model: &str) -> Result<(), EngineError> {
            Ok(())
        }

        async fn set_permission(
            &self,
            _session: &SessionKey,
            _preset: &str,
        ) -> Result<(), EngineError> {
            Ok(())
        }

        async fn usage_history(&self) -> Result<Vec<UsageDay>, EngineError> {
            match &self.usage {
                Some(days) => Ok(days.clone()),
                None => Err(self.unsupported("USAGE_UNSUPPORTED")),
            }
        }

        fn subscribe(&self) -> broadcast::Receiver<EngineEvent> {
            self.events.subscribe()
        }
    }

    fn session(engine: EngineId, id: &str, origin: Option<&str>) -> Session {
        Session {
            origin: origin.map(str::to_string),
            ..Session::bare(SessionKey::new(engine, id), 0)
        }
    }

    /// One record of a turn, as an engine would hand it to the kernel.
    fn record(seq: i64, turn: u32, kind: RecordKind, text: Option<&str>) -> Record {
        Record {
            seq,
            time: seq * 1_000,
            turn: Some(turn),
            step: None,
            kind,
            text: text.map(str::to_string),
            tool: None,
        }
    }

    fn day(date: &str, messages: u64, input: u64, hour: usize, model: &str) -> UsageDay {
        let mut hours = [0u64; 24];
        hours[hour] = messages;
        UsageDay {
            date: date.to_string(),
            messages,
            input_tokens: input,
            output_tokens: input / 10,
            hours,
            models: vec![ModelUsage {
                model: model.to_string(),
                messages,
                input_tokens: input,
                output_tokens: input / 10,
            }],
        }
    }

    #[tokio::test]
    async fn the_overview_adds_three_engines_up_by_date() {
        let dsh = Fake::new(
            EngineId::Dsh,
            vec![
                session(EngineId::Dsh, "s1", None),
                session(EngineId::Dsh, "child", Some("subagent")),
            ],
            Some(vec![day("2026-10-20", 2, 0, 9, "dsh-model")]),
        );
        let claude = Fake::new(
            EngineId::Claude,
            vec![session(EngineId::Claude, "c1", None)],
            Some(vec![
                day("2026-10-20", 3, 500, 9, "claude-model"),
                day("2026-10-19", 1, 100, 14, "claude-model"),
            ]),
        );
        // A machine without Codex: the adapter says so instead of answering.
        let codex = Fake::new(
            EngineId::Codex,
            vec![session(EngineId::Codex, "x1", None)],
            None,
        );

        let core = Core::new(vec![
            Arc::clone(&dsh) as Arc<dyn Engine>,
            Arc::clone(&claude) as Arc<dyn Engine>,
            Arc::clone(&codex) as Arc<dyn Engine>,
        ]);
        core.start().await;

        let response = core.dispatch(Command::UsageOverview).await;
        assert!(response.ok, "{:?}", response.error);
        let wire = response.value.unwrap();

        // Top level only: the subagent is not a session the operator started,
        // but the Codex session still counts even though Codex has no history.
        assert_eq!(wire["sessions"], 3);
        let days = wire["days"].as_array().unwrap();
        assert_eq!(days.len(), 2);
        assert_eq!(days[0]["date"], "2026-10-19");
        assert_eq!(days[1]["date"], "2026-10-20");
        // The date both engines worked on is one row, added up.
        assert_eq!(days[1]["messages"], 5);
        assert_eq!(days[1]["inputTokens"], 500);
        assert_eq!(days[1]["outputTokens"], 50);
        let hours = days[1]["hours"].as_array().unwrap();
        assert_eq!(hours.len(), 24);
        assert_eq!(hours[9], 5);
        // Both models survive, most-used first.
        let models = days[1]["models"].as_array().unwrap();
        assert_eq!(models.len(), 2);
        assert_eq!(models[0]["model"], "claude-model");
        assert_eq!(models[1]["model"], "dsh-model");
    }

    #[tokio::test]
    async fn an_engine_that_cannot_answer_costs_nobody_their_charts() {
        let nothing = Fake::new(EngineId::Dsh, Vec::new(), None);
        let core = Core::new(vec![Arc::clone(&nothing) as Arc<dyn Engine>]);
        core.start().await;

        let response = core.dispatch(Command::UsageOverview).await;
        assert!(response.ok, "{:?}", response.error);
        let wire = response.value.unwrap();
        assert_eq!(wire["sessions"], 0);
        assert_eq!(wire["days"], serde_json::json!([]));
    }

    #[test]
    fn the_judge_fallback_reads_the_latest_finished_turn() {
        let records = vec![
            record(1, 1, RecordKind::TurnStart, None),
            record(2, 1, RecordKind::UserMessage, Some("first")),
            record(3, 1, RecordKind::TurnEnd, Some("success")),
            record(4, 2, RecordKind::TurnStart, None),
            record(5, 2, RecordKind::UserMessage, Some("second")),
            record(6, 2, RecordKind::AssistantMessage, Some("done")),
            record(7, 2, RecordKind::TurnEnd, Some("success")),
            // A third turn is still open: the phone is watching it run.
            record(8, 3, RecordKind::TurnStart, None),
            record(9, 3, RecordKind::UserMessage, Some("third")),
        ];

        let (turn, slice) = last_finished_turn(&records).expect("a finished turn");
        assert_eq!(turn, 2);
        // The whole second turn, not just its tail and not the first turn.
        assert_eq!(slice.first().map(|r| r.seq), Some(4));
        assert_eq!(slice.last().map(|r| r.seq), Some(7));
        assert_eq!(slice.len(), 4);
    }

    #[test]
    fn the_judge_fallback_waits_while_the_only_turn_is_open() {
        let records = vec![
            record(1, 1, RecordKind::TurnStart, None),
            record(2, 1, RecordKind::UserMessage, Some("running")),
        ];

        assert!(last_finished_turn(&records).is_none());
        assert!(last_finished_turn(&[]).is_none());
    }

    fn tool_result(seq: i64, turn: u32, output: &str) -> Record {
        Record {
            tool: Some(agi_protocol::domain::ToolInfo {
                call_id: "call-1".to_string(),
                name: String::new(),
                arguments: None,
                output: Some(output.to_string()),
            }),
            ..record(seq, turn, RecordKind::ToolResult, None)
        }
    }

    fn delegation(id: &str, state: remote::RemoteState) -> remote::Delegation {
        remote::Delegation {
            id: id.to_string(),
            peer: "peer-1".to_string(),
            peer_name: "Windows".to_string(),
            session_id: None,
            permission: None,
            provider: None,
            model: None,
            reasoning_effort: None,
            address: None,
            state,
            route: "wan".to_string(),
            cwd: None,
            prompt_preview: "brief".to_string(),
            final_text: None,
            error: None,
            reason: None,
            archived: false,
            approval: None,
            started_at: 1,
            ended_at: None,
            caller_session_id: None,
            caller_engine: None,
            caller_title: None,
            target_engine: None,
        }
    }

    #[tokio::test]
    async fn set_narrator_prefs_persists_the_key_and_never_returns_it() {
        let dir = tempfile::tempdir().unwrap();
        let core = Core::new(Vec::new());
        core.load_preferences(dir.path().join("preferences.json"));
        let mut events = core.subscribe();
        let secret = "sk-secret-value";
        let response = core
            .dispatch(Command::SetNarratorPrefs {
                tier: agi_protocol::NarratorTier::Cloud,
                cloud_endpoint: Some("https://api.example.com/v1".to_string()),
                cloud_model: Some("gpt-4.1-mini".to_string()),
                cloud_api_key: Some(secret.to_string()),
            })
            .await;
        assert!(response.ok, "{response:?}");
        let body = serde_json::to_string(&response).unwrap();
        assert!(!body.contains(secret));
        assert_eq!(response.value.as_ref().unwrap()["cloudApiKeySet"], true);
        assert_eq!(response.value.as_ref().unwrap()["tier"], "cloud");
        let snapshot = serde_json::to_string(&core.snapshot()).unwrap();
        assert!(!snapshot.contains(secret));
        assert!(core.snapshot().narrator.cloud_api_key_set);
        let event = serde_json::to_string(&events.try_recv().unwrap()).unwrap();
        assert!(!event.contains(secret));
        assert!(event.contains("narrator_prefs_changed"));
        let disk = std::fs::read_to_string(dir.path().join("narrator-prefs.json")).unwrap();
        assert!(disk.contains(secret), "the key is stored, just not shown");
    }

    #[tokio::test]
    async fn narrative_hub_records_a_turn_a_portal_update_and_persists_the_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Fake::new(EngineId::Dsh, Vec::new(), None);
        let core = Core::new(vec![Arc::clone(&engine) as Arc<dyn Engine>]);
        core.load_preferences(dir.path().join("preferences.json"));
        core.start().await;

        let key = SessionKey::new(EngineId::Dsh, "parent");
        let mut narratives = core.subscribe_narrative();
        engine.emit(EngineEvent::RecordAppended {
            session: key.clone(),
            record: record(1, 1, RecordKind::UserMessage, Some("修一下")),
        });
        engine.emit(EngineEvent::RecordAppended {
            session: key.clone(),
            record: record(2, 1, RecordKind::AssistantMessage, Some("改好了")),
        });
        engine.emit(EngineEvent::RecordAppended {
            session: key.clone(),
            record: record(3, 1, RecordKind::TurnEnd, Some("success")),
        });

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut saw_update = false;
        let mut saw_answer = false;
        loop {
            if saw_update && saw_answer {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            match tokio::time::timeout_at(deadline, narratives.recv()).await {
                Ok(Ok(agi_layout::NarrativeEvent::Update(_))) => saw_update = true,
                Ok(Ok(agi_layout::NarrativeEvent::Answer(answer))) if answer.final_ => {
                    saw_answer = true
                }
                Ok(Ok(_)) => {}
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => {}
                _ => break,
            }
        }
        assert!(saw_update, "a record opens a narrative update");
        assert!(saw_answer, "settling the turn emits a final answer");

        let snapshot = core.narrative_snapshot(&key);
        assert!(
            snapshot.segments.iter().any(|segment| segment
                .summary
                .as_deref()
                .is_some_and(|text| !text.is_empty())),
            "the settled segment carries a summary: {snapshot:?}"
        );
        let stored = core
            .narrative_store()
            .load_snapshot(&key)
            .expect("the snapshot is on disk");
        assert!(!stored.segments.is_empty());

        let mut portal = delegation("d1", remote::RemoteState::Running);
        portal.session_id = Some("child".to_string());
        portal.caller_session_id = Some(key.to_string());
        portal.caller_engine = Some("dsh".to_string());
        portal.peer_name = "Studio".to_string();
        core.remote.seed(portal.clone());
        core.remote.publish_portal_for_test(&portal);

        let after = core.narrative_snapshot(&key);
        assert!(
            after.segments.iter().any(|segment| {
                segment.items.iter().any(|item| {
                    item.delegation
                        .as_ref()
                        .is_some_and(|target| target.delegation_id == "d1")
                })
            }),
            "the portal update binds the remote row: {after:?}"
        );
        assert!(core.narrative_store().load_snapshot(&key).is_some());
    }

    #[tokio::test]
    async fn a_replaced_assistant_body_updates_the_narrative_answer() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Fake::new(EngineId::Opencode, Vec::new(), None);
        let core = Core::new(vec![Arc::clone(&engine) as Arc<dyn Engine>]);
        core.load_preferences(dir.path().join("preferences.json"));
        core.start().await;

        let key = SessionKey::new(EngineId::Opencode, "ses_d67391b83ffddal2IkO4E8AvG9");
        let prefix = "截至 **22:53";
        let mut full = String::from(prefix);
        while full.chars().count() < 425 {
            full.push('答');
        }
        engine.emit(EngineEvent::RecordAppended {
            session: key.clone(),
            record: record(1, 45, RecordKind::UserMessage, Some("现在几点")),
        });
        engine.emit(EngineEvent::RecordAppended {
            session: key.clone(),
            record: record(2, 45, RecordKind::AssistantMessage, Some(prefix)),
        });
        engine.emit(EngineEvent::RecordAppended {
            session: key.clone(),
            record: record(3, 45, RecordKind::TurnEnd, Some("success")),
        });

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            let ready = core
                .narrative_snapshot(&key)
                .active_answer
                .as_ref()
                .is_some_and(|answer| answer.final_ && answer.text == prefix);
            if ready {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!(
                    "the truncated answer never settled: {:?}",
                    core.narrative_snapshot(&key).active_answer
                );
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }

        let mut narratives = core.subscribe_narrative();
        engine.emit(EngineEvent::RecordAppended {
            session: key.clone(),
            record: record(2, 45, RecordKind::AssistantMessage, Some(&full)),
        });
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut saw = false;
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout_at(deadline, narratives.recv()).await {
                Ok(Ok(agi_layout::NarrativeEvent::Answer(answer)))
                    if answer.full && answer.final_ && answer.delta == full =>
                {
                    saw = true;
                    break;
                }
                Ok(Ok(_)) => {}
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => {}
                _ => break,
            }
        }
        assert!(saw, "ReplacedBody emits the completed answer");
        let answer = core
            .narrative_snapshot(&key)
            .active_answer
            .expect("the snapshot keeps the replaced body");
        assert_eq!(answer.text, full);
        assert_eq!(answer.text.chars().count(), 425);
        assert!(answer.final_);
    }

    fn tool_call(seq: i64, call_id: &str) -> Record {
        Record {
            tool: Some(agi_protocol::domain::ToolInfo {
                call_id: call_id.to_string(),
                name: "bash".to_string(),
                arguments: None,
                output: None,
            }),
            ..record(seq, 1, RecordKind::ToolCall, None)
        }
    }

    fn named_tool_call(seq: i64, turn: u32, call_id: &str, name: &str) -> Record {
        Record {
            tool: Some(agi_protocol::domain::ToolInfo {
                call_id: call_id.to_string(),
                name: name.to_string(),
                arguments: None,
                output: None,
            }),
            ..record(seq, turn, RecordKind::ToolCall, None)
        }
    }

    fn named_tool_result(seq: i64, turn: u32, call_id: &str, output: &str) -> Record {
        Record {
            tool: Some(agi_protocol::domain::ToolInfo {
                call_id: call_id.to_string(),
                name: String::new(),
                arguments: None,
                output: Some(output.to_string()),
            }),
            ..record(seq, turn, RecordKind::ToolResult, None)
        }
    }

    #[test]
    fn a_running_tool_call_is_the_caller_when_nobody_named_one() {
        let core = Core::new(Vec::new());
        let running = SessionKey::new(EngineId::Claude, "sess-12");
        let older = SessionKey::new(EngineId::Claude, "older");
        let finished = SessionKey::new(EngineId::Dsh, "done");
        let idle = SessionKey::new(EngineId::Codex, "idle");
        {
            let mut store = core.store_write();
            let mut winner = Session::bare(running.clone(), 20);
            winner.running = true;
            winner.title = Some("Fix the build".to_string());
            let mut previous = Session::bare(older.clone(), 10);
            previous.running = true;
            let mut settled = Session::bare(finished.clone(), 100);
            settled.running = true;
            let mut parked = Session::bare(idle.clone(), 200);
            parked.running = false;
            parked.title = Some("not running".to_string());
            store.sessions.insert(running.clone(), winner);
            store.sessions.insert(older.clone(), previous);
            store.sessions.insert(finished.clone(), settled);
            store.sessions.insert(idle.clone(), parked);
            store.records.insert(
                running.clone(),
                std::collections::VecDeque::from([tool_call(1, "open")]),
            );
            store.records.insert(
                older,
                std::collections::VecDeque::from([tool_call(1, "old")]),
            );
            let mut closed = std::collections::VecDeque::from([tool_call(1, "closed")]);
            closed.push_back(tool_result(2, 1, "ok"));
            // tool_result uses call-1, so give the finished session that id.
            closed[0].tool.as_mut().unwrap().call_id = "call-1".to_string();
            store.records.insert(finished, closed);
            store.records.insert(
                idle,
                std::collections::VecDeque::from([tool_call(1, "parked")]),
            );
        }

        let inferred = core
            .infer_running_tool_caller()
            .expect("a tool is in flight");
        assert_eq!(inferred.session_id.as_deref(), Some("claude:sess-12"));
        assert_eq!(inferred.engine.as_deref(), Some("claude"));
        assert_eq!(inferred.title.as_deref(), Some("Fix the build"));

        let named = core.resolve_caller(CallerHint {
            session_id: Some("codex:explicit".to_string()),
            engine: Some("codex".to_string()),
            title: Some("named".to_string()),
        });
        assert_eq!(named.session_id.as_deref(), Some("codex:explicit"));
        assert_eq!(named.engine.as_deref(), Some("codex"));
        assert_eq!(named.title.as_deref(), Some("named"));
    }

    #[test]
    fn the_delegation_marker_is_read_from_tool_output_only() {
        let records = vec![
            record(
                1,
                1,
                RecordKind::AssistantMessage,
                Some("AGI_MIZAR_DELEGATION prose"),
            ),
            tool_result(2, 1, "AGI_MIZAR_DELEGATION d1\n{\"delegationId\":\"d1\"}"),
            tool_result(3, 1, "AGI_MIZAR_DELEGATIONX not-an-id"),
            tool_result(4, 1, "AGI_MIZAR_DELEGATION d2"),
            // A marker that is not the first line is a file's content, not a
            // result this turn produced.
            tool_result(5, 1, "preamble\nAGI_MIZAR_DELEGATION d3"),
        ];
        assert_eq!(
            delegated_ids(&records),
            vec!["d1".to_string(), "d2".to_string()]
        );
    }

    #[test]
    fn a_running_remote_delegation_keeps_the_turn_open() {
        let core = Core::new(Vec::new());
        core.remote
            .seed(delegation("d1", remote::RemoteState::Running));
        let key = SessionKey::new(EngineId::Dsh, "parent");
        let records = vec![tool_result(2, 1, "AGI_MIZAR_DELEGATION d1\n{}")];

        let facts = core.facts_for(&key, 1, &records);
        assert_eq!(facts.subagents, vec!["远程子代理 Windows（d1）"]);
        assert!(core.has_pending_work(&key, &records));
        assert_eq!(agi_layout::gate(&facts), Some(agi_layout::State::Waiting));
    }

    #[test]
    fn a_settled_remote_delegation_does_not_hold_the_turn() {
        let core = Core::new(Vec::new());
        core.remote
            .seed(delegation("d1", remote::RemoteState::Done));
        let key = SessionKey::new(EngineId::Dsh, "parent");
        let records = vec![tool_result(2, 1, "AGI_MIZAR_DELEGATION d1\n{}")];

        let facts = core.facts_for(&key, 1, &records);
        assert!(facts.subagents.is_empty(), "{:?}", facts.subagents);
        assert!(!core.has_pending_work(&key, &records));
        assert_eq!(agi_layout::gate(&facts), None);
    }

    #[test]
    fn a_delegating_turn_settles_as_a_subagent_and_not_a_summary() {
        let core = Core::new(Vec::new());
        core.remote
            .seed(delegation("d1", remote::RemoteState::Running));
        let key = SessionKey::new(EngineId::Dsh, "parent");
        let records = vec![tool_result(2, 1, "AGI_MIZAR_DELEGATION d1\n{}")];
        let facts = core.facts_for(&key, 1, &records);

        let mut frames = core.subscribe_states();
        core.settle(&key, &facts, None);

        let (_, bytes) = frames.try_recv().expect("the turn settles with a frame");
        let frame = StateFrame::decode(&bytes).expect("the frame decodes");
        assert_eq!(frame.state, SessionState::Subagent);
        assert!(
            frames.try_recv().is_err(),
            "no stream_final/completed frame follows a waiting turn"
        );
    }

    #[tokio::test]
    async fn a_running_local_subagent_keeps_the_turn_open() {
        let parent = session(EngineId::Dsh, "parent", None);
        let mut child = session(EngineId::Dsh, "child", Some("subagent"));
        child.parent = Some("parent".to_string());
        child.running = true;
        let fake = Fake::new(EngineId::Dsh, vec![parent.clone(), child], None);
        let core = Core::new(vec![Arc::clone(&fake) as Arc<dyn Engine>]);
        core.start().await;

        let facts = core.facts_for(&parent.key, 1, &[]);
        assert_eq!(facts.subagents, vec!["本机子代理 child"]);
        assert_eq!(agi_layout::gate(&facts), Some(agi_layout::State::Waiting));
    }

    #[tokio::test]
    async fn staged_reports_survive_pending_reconcile_and_finish_after_child_exit() {
        let core = Core::new(Vec::new());
        let parent_key = SessionKey::new(EngineId::Opencode, "parent-stages");
        let child_key = SessionKey::new(EngineId::Opencode, "child-stages");
        let mut parent = Session::bare(parent_key.clone(), 0);
        parent.running = true;
        let mut child = Session::bare(child_key.clone(), 0);
        child.origin = Some("subagent".to_string());
        child.parent = Some(parent_key.raw().to_string());
        child.running = true;
        core.on_engine_event(
            EngineId::Opencode,
            EngineEvent::SessionUpdated(parent.clone()),
        );
        core.on_engine_event(
            EngineId::Opencode,
            EngineEvent::SessionUpdated(child.clone()),
        );

        let append = |record| {
            core.on_engine_event(
                EngineId::Opencode,
                EngineEvent::RecordAppended {
                    session: parent_key.clone(),
                    record,
                },
            );
        };
        append(record(1, 1, RecordKind::TurnStart, None));
        append(record(
            2,
            1,
            RecordKind::UserMessage,
            Some("完成工作并汇报"),
        ));
        append(named_tool_call(3, 1, "read-1", "read"));
        append(named_tool_result(4, 1, "read-1", "文件已检查"));
        append(record(
            5,
            1,
            RecordKind::AssistantMessage,
            Some("阶段汇报一"),
        ));
        append(named_tool_call(6, 1, "child-1", "subagent"));
        append(record(
            7,
            1,
            RecordKind::AssistantMessage,
            Some("阶段汇报二"),
        ));
        append(record(8, 1, RecordKind::TurnEnd, Some("pending")));
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;

        parent.running = false;
        core.on_engine_event(
            EngineId::Opencode,
            EngineEvent::SessionUpdated(parent.clone()),
        );
        let held = core.narrative_snapshot(&parent_key);
        assert_eq!(held.segments.len(), 2);
        assert_eq!(
            held.segments[0].phase,
            agi_protocol::NarrativePhase::Completed
        );
        assert_eq!(
            held.segments[1].phase,
            agi_protocol::NarrativePhase::Running
        );
        assert!(held.segments[1].ended_at.is_none());
        let answer = held
            .active_answer
            .expect("the visible stage report is retained");
        assert_eq!(answer.text, "阶段汇报二");
        assert!(!answer.final_);

        parent.running = true;
        core.on_engine_event(
            EngineId::Opencode,
            EngineEvent::SessionUpdated(parent.clone()),
        );
        append(record(9, 2, RecordKind::TurnStart, None));
        append(named_tool_call(10, 2, "shell-2", "bash"));
        append(named_tool_result(11, 2, "shell-2", "验证通过"));
        append(record(
            12,
            2,
            RecordKind::AssistantMessage,
            Some("阶段汇报三"),
        ));
        append(record(13, 2, RecordKind::TurnEnd, Some("pending")));
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;

        parent.running = false;
        core.on_engine_event(EngineId::Opencode, EngineEvent::SessionUpdated(parent));
        let before_child_exit = core.narrative_snapshot(&parent_key);
        let answer = before_child_exit
            .active_answer
            .expect("the newest report stays visible while the child runs");
        assert_eq!(answer.text, "阶段汇报三");
        assert!(!answer.final_);

        child.running = false;
        core.on_engine_event(EngineId::Opencode, EngineEvent::SessionUpdated(child));
        let settled = core.narrative_snapshot(&parent_key);
        assert_eq!(
            settled.segments.last().unwrap().phase,
            agi_protocol::NarrativePhase::Completed
        );
        assert_eq!(
            settled
                .active_answer
                .as_ref()
                .map(|answer| answer.text.as_str()),
            Some("阶段汇报三")
        );
        assert!(settled.active_answer.unwrap().final_);
        let reports: Vec<String> = core
            .store_read()
            .records
            .get(&parent_key)
            .unwrap()
            .iter()
            .filter(|record| record.kind == RecordKind::AssistantMessage)
            .filter_map(|record| record.text.clone())
            .collect();
        assert_eq!(reports, vec!["阶段汇报一", "阶段汇报二", "阶段汇报三"]);
    }

    #[test]
    fn removing_a_subagent_reconciles_its_parent() {
        let core = Core::new(Vec::new());
        let parent_key = SessionKey::new(EngineId::Dsh, "parent-removed-child");
        let child_key = SessionKey::new(EngineId::Dsh, "child-removed");
        let parent = Session::bare(parent_key.clone(), 0);
        let mut child = session(EngineId::Dsh, "child-removed", Some("subagent"));
        child.parent = Some(parent_key.raw().to_string());
        child.running = true;
        core.on_engine_event(EngineId::Dsh, EngineEvent::SessionUpdated(parent));
        core.on_engine_event(EngineId::Dsh, EngineEvent::SessionUpdated(child));
        core.on_engine_event(
            EngineId::Dsh,
            EngineEvent::RecordAppended {
                session: parent_key.clone(),
                record: record(1, 1, RecordKind::UserMessage, Some("完成委派")),
            },
        );
        core.on_engine_event(
            EngineId::Dsh,
            EngineEvent::RecordAppended {
                session: parent_key.clone(),
                record: record(2, 1, RecordKind::AssistantMessage, Some("最终汇报")),
            },
        );
        core.reconcile_narrative(&parent_key);
        assert_eq!(
            core.narrative_snapshot(&parent_key).segments[0].phase,
            agi_protocol::NarrativePhase::Starting
        );
        assert!(core.narrative_snapshot(&parent_key).segments[0]
            .ended_at
            .is_none());

        core.on_engine_event(EngineId::Dsh, EngineEvent::SessionRemoved(child_key));
        let snapshot = core.narrative_snapshot(&parent_key);
        assert_eq!(
            snapshot.segments[0].phase,
            agi_protocol::NarrativePhase::Completed
        );
        assert!(snapshot.active_answer.unwrap().final_);
    }

    #[test]
    fn a_background_job_keeps_the_turn_open_until_its_notice() {
        let core = Core::new(Vec::new());
        let key = SessionKey::new(EngineId::Dsh, "parent");
        let started = vec![tool_result(1, 1, "started background job bash-300")];

        let facts = core.facts_for(&key, 1, &started);
        assert_eq!(facts.jobs, vec!["后台任务 bash-300"]);
        assert!(core.has_pending_work(&key, &started));
        assert_eq!(agi_layout::gate(&facts), Some(agi_layout::State::Waiting));

        let finished = vec![
            tool_result(1, 1, "started background job bash-300"),
            Record {
                text: Some(
                    "background job bash-300 (bash: sleep 1) finished [status: completed, exit code: 0]"
                        .to_string(),
                ),
                ..record(2, 1, RecordKind::Notice, None)
            },
        ];

        let facts = core.facts_for(&key, 1, &finished);
        assert!(facts.jobs.is_empty(), "{:?}", facts.jobs);
        assert!(!core.has_pending_work(&key, &finished));
    }

    #[test]
    fn a_missing_server_block_means_official_and_an_unknown_field_is_ignored() {
        let prefs: Preferences = serde_json::from_str(
            r#"{"theme":"dark","server":{"mode":"selfHosted","origin":"https://relay.example.com","pin":"p"},"futureField":true}"#,
        )
        .unwrap();
        assert_eq!(prefs.server.mode, "selfHosted");
        assert_eq!(prefs.server.origin, "https://relay.example.com");
        assert_eq!(prefs.server.pin, "p");

        // A file written before the field existed still reads, and official is
        // what such a file meant.
        let old: Preferences = serde_json::from_str("{}").unwrap();
        assert_eq!(old.server, ServerPrefs::default());
        assert_eq!(old.server.mode, "official");
        assert!(old.server.origin.is_empty());
    }

    #[test]
    fn the_server_choice_is_normalised_persisted_and_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("preferences.json");
        let core = Core::new(Vec::new());
        core.load_preferences(path.clone());
        assert!(core.accounts_enabled());

        let view = core
            .set_server_prefs(ServerPrefs {
                mode: "selfHosted".to_string(),
                origin: "relay.example.com/".to_string(),
                pin: " K7QP-3M2X ".to_string(),
            })
            .unwrap();
        assert_eq!(view.mode, "selfHosted");
        assert_eq!(view.origin, "https://relay.example.com");
        assert!(view.has_pin);
        assert!(
            !core.accounts_enabled(),
            "a self-hosted relay has no account"
        );

        // The PIN is saved but never part of the view the window reads.
        let stored: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(stored["server"]["mode"], "selfHosted");
        assert_eq!(stored["server"]["origin"], "https://relay.example.com");
        assert_eq!(stored["server"]["pin"], "K7QP-3M2X");
        let view_json = serde_json::to_string(&view).unwrap();
        assert!(
            !view_json.contains("K7QP"),
            "the view never carries the PIN"
        );

        let restart = Core::new(Vec::new());
        restart.load_preferences(path);
        assert_eq!(restart.server_prefs(), core.server_prefs());
        assert!(!restart.accounts_enabled());

        // Back to official: the stored origin is kept for the next switch.
        let official = restart
            .set_server_prefs(ServerPrefs {
                mode: "official".to_string(),
                origin: "https://relay.example.com".to_string(),
                pin: String::new(),
            })
            .unwrap();
        assert_eq!(official.mode, "official");
        // The direct setter replaces the whole PIN; it is the command layer that
        // treats an omitted field as "keep what is stored".
        assert!(!official.has_pin);
        assert!(restart.accounts_enabled());
    }

    #[test]
    fn a_server_that_is_not_https_or_not_known_is_refused() {
        let core = Core::new(Vec::new());
        assert!(core
            .set_server_prefs(ServerPrefs {
                mode: "corporate".to_string(),
                ..ServerPrefs::default()
            })
            .is_err());
        assert!(core
            .set_server_prefs(ServerPrefs {
                mode: "selfHosted".to_string(),
                origin: "http://relay.example.com".to_string(),
                pin: String::new(),
            })
            .is_err());
        assert!(core
            .set_server_prefs(ServerPrefs {
                mode: "selfHosted".to_string(),
                origin: "https://relay.example.com/admin".to_string(),
                pin: String::new(),
            })
            .is_err());
        assert_eq!(core.server_prefs().mode, "official");
    }

    #[test]
    fn a_guide_finished_by_an_older_build_replays_and_stamps_the_new_version() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("preferences.json");
        std::fs::write(
            &path,
            r#"{"theme":"dark","onboarding":{"done":true},"unknownTop":1}"#,
        )
        .unwrap();
        let core = Core::new(Vec::new());
        core.load_preferences(path.clone());
        // The flag is there, but it was written before the server step existed.
        assert!(core.onboarding_finished());
        assert!(!core.onboarding_done());

        assert!(core.set_onboarding_done(true));
        assert!(core.onboarding_done());
        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved["onboarding"]["done"], true);
        assert_eq!(saved["onboarding"]["guideVersion"], GUIDE_VERSION);
    }

    #[test]
    fn the_snapshot_carries_the_server_choice_without_the_pin() {
        let core = Core::new(Vec::new());
        core.set_server_prefs(ServerPrefs {
            mode: "selfHosted".to_string(),
            origin: "https://relay.example.com".to_string(),
            pin: "do-not-leak-this".to_string(),
        })
        .unwrap();
        let snapshot = core.snapshot();
        assert_eq!(snapshot.server.mode, "selfHosted");
        assert_eq!(snapshot.server.origin, "https://relay.example.com");
        assert!(snapshot.server.has_pin);
        let text = serde_json::to_string(&snapshot).unwrap();
        assert!(!text.contains("do-not-leak-this"));
    }

    #[tokio::test]
    async fn a_self_hosted_install_answers_account_commands_without_a_request() {
        let core = Core::new(Vec::new());
        core.set_server_prefs(ServerPrefs {
            mode: "selfHosted".to_string(),
            origin: "https://relay.example.com".to_string(),
            pin: String::new(),
        })
        .unwrap();
        assert!(!core.accounts_enabled());
        assert!(core.account_user().is_none());
        assert!(core.relay_account().is_none());

        let answer = core.dispatch(Command::AccountDesktops).await;
        assert!(!answer.ok);
        let error = answer.error.expect("an explicit refusal");
        assert_eq!(error.code, "ACCOUNTS_DISABLED");
        assert!(error.message.contains("self-hosted"));

        // A local command still works: self-hosted hides accounts, not the app.
        let ping = core.dispatch(Command::Ping).await;
        assert!(ping.ok);
    }

    fn plant_weight(dir: &std::path::Path, id: &str, version: &str, narrative_v2: bool) {
        std::fs::create_dir_all(dir).unwrap();
        let capabilities = if narrative_v2 {
            ",\n  \"capabilities\": [\"narrative.v2\"]"
        } else {
            ""
        };
        let manifest = format!(
            r#"{{
  "id": "{id}",
  "version": "{version}",
  "backend": {{ "kind": "rule" }},
  "labels": {{ "done": 11, "needs_user": 4, "stalled": 9, "waiting": 8 }}{capabilities}
}}"#
        );
        std::fs::write(dir.join(format!("{id}.json")), manifest).unwrap();
        std::fs::write(dir.join(format!("{id}.gguf")), b"weights").unwrap();
    }

    fn core_with_models(dir: &std::path::Path) -> Arc<Core> {
        Core::with_model_service(Vec::new(), ModelService::open(dir.to_path_buf()))
    }

    #[test]
    fn load_preferences_selects_lite_without_installing_the_judge() {
        let dir = tempfile::tempdir().unwrap();
        let models = dir.path().join("models");
        plant_weight(&models, "mizarllm-v1", "1.0.0", false);
        plant_weight(&models, "mizarllm-v2", "2.0.0", true);
        plant_weight(&models, "mizarllm-lite-v2", "2.0.0", true);
        std::fs::write(
            dir.path().join("narrator-prefs.json"),
            r#"{"tier":"mizarllm_lite","preferLite":true}"#,
        )
        .unwrap();

        let core = core_with_models(&models);
        assert_eq!(core.models().manifest().unwrap().id, "mizarllm-v2");
        core.load_preferences(dir.path().join("preferences.json"));
        assert_eq!(core.active_model().unwrap().id, "mizarllm-lite-v2");
        assert!(
            !core.has_judge(),
            "loading a Lite preference must not buy the phone lease"
        );
        assert_eq!(core.phones_attached(), 0);
    }

    #[tokio::test]
    async fn set_narrator_prefs_switches_mizarllm_and_lite() {
        let dir = tempfile::tempdir().unwrap();
        let models = dir.path().join("models");
        plant_weight(&models, "mizarllm-v2", "2.0.0", true);
        plant_weight(&models, "mizarllm-lite-v2", "2.0.0", true);
        let core = core_with_models(&models);
        core.load_preferences(dir.path().join("preferences.json"));
        assert_eq!(core.active_model().unwrap().id, "mizarllm-v2");
        assert!(!core.has_judge());

        core.start().await;
        let mut events = core.subscribe();
        let lite = core
            .dispatch(Command::SetNarratorPrefs {
                tier: agi_protocol::NarratorTier::MizarllmLite,
                cloud_endpoint: None,
                cloud_model: None,
                cloud_api_key: None,
            })
            .await;
        assert!(lite.ok, "{lite:?}");
        assert_eq!(core.active_model().unwrap().id, "mizarllm-lite-v2");

        let full = core
            .dispatch(Command::SetNarratorPrefs {
                tier: agi_protocol::NarratorTier::Mizarllm,
                cloud_endpoint: None,
                cloud_model: None,
                cloud_api_key: None,
            })
            .await;
        assert!(full.ok, "{full:?}");
        assert_eq!(core.active_model().unwrap().id, "mizarllm-v2");

        let mut saw_model = false;
        let mut saw_prefs = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline && !(saw_model && saw_prefs) {
            match tokio::time::timeout(Duration::from_millis(200), events.recv()).await {
                Ok(Ok(ApiEvent::ModelChanged { .. })) => saw_model = true,
                Ok(Ok(ApiEvent::NarratorPrefsChanged { .. })) => saw_prefs = true,
                Ok(Ok(_)) => {}
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => {}
                _ => break,
            }
        }
        assert!(saw_model, "a tier switch publishes ModelChanged");
        assert!(saw_prefs, "a tier switch publishes NarratorPrefsChanged");
    }

    #[tokio::test]
    async fn ensure_narrator_sidecar_stays_down_without_a_lease_cloud_or_v2() {
        let dir = tempfile::tempdir().unwrap();
        let models = dir.path().join("models");
        plant_weight(&models, "mizarllm-v2", "2.0.0", true);
        plant_weight(&models, "mizarllm-lite-v2", "2.0.0", true);
        let core = core_with_models(&models);
        core.load_preferences(dir.path().join("preferences.json"));
        assert!(!core.has_judge());
        let mut events = core.models().subscribe();
        assert!(core.ensure_narrator_sidecar_endpoint().await.is_none());
        assert!(
            events.try_recv().is_err(),
            "no phone lease, so the sidecar stays down"
        );

        core.install_test_judge();
        core.narrator_prefs()
            .update(agi_protocol::NarratorTier::Cloud, None, None, None)
            .unwrap();
        let mut events = core.models().subscribe();
        assert!(core.ensure_narrator_sidecar_endpoint().await.is_none());
        assert!(
            events.try_recv().is_err(),
            "cloud does not start the local sidecar"
        );

        let legacy_dir = tempfile::tempdir().unwrap();
        let v1 = legacy_dir.path().join("models");
        plant_weight(&v1, "mizarllm-v1", "1.0.0", false);
        let legacy = core_with_models(&v1);
        legacy.load_preferences(legacy_dir.path().join("preferences.json"));
        legacy.install_test_judge();
        assert_eq!(legacy.active_model().unwrap().id, "mizarllm-v1");
        assert!(legacy.narrator_prefs().is_local_tier());
        let mut events = legacy.models().subscribe();
        assert!(legacy.ensure_narrator_sidecar_endpoint().await.is_none());
        assert!(
            events.try_recv().is_err(),
            "v1 does not advertise narrative.v2"
        );
        assert_eq!(legacy.models().state().runtime.state, "stopped");
    }
}

// ---------------------------------------------------------------- layout glue

/// The judge this launch should use, if any.
///
/// Order: an activated manifest (`MIZAR_MODEL`, or the only manifest present),
/// then `MIZAR_LAYOUT_URL` as a one-off escape hatch for development. Nothing
/// here knows what "Mizarllm" is — the manifest does.
///
/// Returns the manifest only. The service itself is built by `install_judge`,
/// which runs when a phone attaches: a launch nobody is listening to does not
/// get a model.
fn layout_from(service: &Arc<ModelService>) -> Option<ModelManifest> {
    // An explicit URL still wins: it is how a sidecar started by hand, or a
    // remote one, gets used without being installed through the app.
    if let Some(manifest) = env_manifest() {
        tracing::info!(model = %manifest.id, version = %manifest.version, "layout: MIZAR_LAYOUT_URL");
        return Some(manifest);
    }

    let manifest = service.manifest()?;
    tracing::info!(
        model = %manifest.id,
        version = %manifest.version,
        "layout: model installed, started when a phone attaches"
    );
    Some(manifest)
}

/// A manifest built from `MIZAR_LAYOUT_URL`, for a sidecar started by hand.
fn env_manifest() -> Option<ModelManifest> {
    let endpoint = std::env::var("MIZAR_LAYOUT_URL").ok()?;
    let key = std::env::var("MIZAR_LAYOUT_KEY").is_ok();
    Some(ModelManifest {
        id: "env".to_string(),
        version: "0".to_string(),
        backend: Backend::Http {
            endpoint,
            timeout_ms: 1500,
            api_key_env: key.then(|| "MIZAR_LAYOUT_KEY".to_string()),
        },
        labels: LabelMap {
            done: SessionState::Completed.code(),
            needs_user: SessionState::AwaitingUser.code(),
            stalled: SessionState::Failed.code(),
            waiting: Some(SessionState::Background.code()),
        },
        note: "from MIZAR_LAYOUT_URL".to_string(),
        capabilities: Vec::new(),
    })
}

/// The records belonging to one turn: everything since the previous `TurnEnd`.
fn turn_records(bucket: &VecDeque<Record>, turn: Option<u32>) -> Vec<Record> {
    let mut out = Vec::new();
    for record in bucket.iter().rev() {
        if record.kind == RecordKind::TurnEnd && !out.is_empty() {
            break;
        }
        if let (Some(wanted), Some(actual)) = (turn, record.turn) {
            if wanted != actual {
                break;
            }
        }
        out.push(record.clone());
    }
    out.reverse();
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RetainedRecord {
    NewBody,
    ForwardAppend,
    Duplicate,
    ReplacedBody,
}

/// Retain one incoming record with the same bounded shape Core has always used.
///
/// The normal forward append stays O(1). Duplicates and same-seq replacements
/// need a backward lookup because an engine may revise an older retained item.
/// A sequence that has fallen out of the window is indistinguishable from a new
/// item here, so it follows the append path.
fn retain_record(bucket: &mut VecDeque<Record>, incoming: &Record) -> RetainedRecord {
    let outcome = match bucket.back() {
        None => {
            bucket.push_back(incoming.clone());
            RetainedRecord::NewBody
        }
        Some(last) if incoming.seq > last.seq => {
            bucket.push_back(incoming.clone());
            RetainedRecord::ForwardAppend
        }
        Some(last) if incoming.seq == last.seq => {
            if last == incoming {
                return RetainedRecord::Duplicate;
            }
            *bucket.back_mut().expect("matched the back record") = incoming.clone();
            return RetainedRecord::ReplacedBody;
        }
        Some(_) => match bucket
            .iter_mut()
            .rev()
            .find(|stored| stored.seq == incoming.seq)
        {
            Some(stored) if stored == incoming => return RetainedRecord::Duplicate,
            Some(stored) => {
                *stored = incoming.clone();
                return RetainedRecord::ReplacedBody;
            }
            None => {
                bucket.push_back(incoming.clone());
                RetainedRecord::NewBody
            }
        },
    };
    while bucket.len() > MAX_RECORDS {
        bucket.pop_front();
    }
    outcome
}

/// The newest turn in `records` that actually finished, with the records of that
/// turn.
///
/// [`Core::judge_finished_turn`] asks an engine for its newest records when a
/// session stops running; a turn that is still open (a later `turn/start` with no
/// `turn/end`) must not be judged from the previous turn's text, and the slice
/// has to start at the matching `turn/start` or the judge sees only the tail.
pub(crate) fn last_finished_turn(records: &[Record]) -> Option<(u32, Vec<Record>)> {
    let end = records
        .iter()
        .rposition(|record| record.kind == RecordKind::TurnEnd)?;
    let turn = records[end].turn?;
    let start = records[..end]
        .iter()
        .rposition(|record| record.kind == RecordKind::TurnStart && record.turn == Some(turn))
        .unwrap_or(0);
    Some((turn, records[start..=end].to_vec()))
}

/// Normalise the engine-specific turn-end text into the vocabulary the model was
/// trained on. Engines disagree here: DSH writes the provider's reason, Codex
/// writes its own status, Claude writes nothing.
pub(crate) fn reason_of(text: Option<&str>) -> &'static str {
    match text.unwrap_or("completed") {
        "error" | "failed" | "failure" => "error",
        "aborted" | "interrupted" | "cancelled" | "canceled" => "aborted",
        _ => "completed",
    }
}

/// `ToolResult` carries no error flag, so a failed call is recognised by its
/// output. Lossy on purpose: shadow mode, and the alternative is dropping the
/// failure signal entirely.
/// A tool call whose result has not arrived yet.
fn tool_in_flight(records: &VecDeque<Record>) -> bool {
    let mut open = std::collections::HashSet::new();
    for record in records {
        match record.kind {
            RecordKind::ToolCall => {
                let id = record
                    .tool
                    .as_ref()
                    .map(|tool| tool.call_id.clone())
                    .unwrap_or_else(|| format!("seq-{}", record.seq));
                open.insert(id);
            }
            RecordKind::ToolResult => {
                if let Some(id) = record.tool.as_ref().map(|tool| tool.call_id.clone()) {
                    open.remove(&id);
                }
            }
            _ => {}
        }
    }
    !open.is_empty()
}

fn looks_failed(output: &str) -> bool {
    let head = output.trim_start();
    ["Error", "error", "failed", "FAILED", "Fatal", "fatal"]
        .iter()
        .any(|p| head.starts_with(p))
        || head.contains("exit code 1")
}

fn parent_session_key(engine: EngineId, parent: &str) -> SessionKey {
    parent
        .parse::<SessionKey>()
        .unwrap_or_else(|_| SessionKey::new(engine, parent))
}

/// The background jobs a turn started and has not seen finish.
///
/// DSH writes `started background job <id>` in the tool result and later injects
/// `background job <id> (…) finished [status: …]` as a notice. Both are ordinary
/// records, so the open set is "starts minus finishes" over the turn. A job that
/// began in an earlier turn is deliberately not inherited: it is a session fact,
/// not this turn's unfinished work.
fn active_jobs<'a>(records: impl IntoIterator<Item = &'a Record>) -> Vec<String> {
    let mut active = std::collections::BTreeSet::new();
    for record in records {
        let Some(text) = record
            .text
            .as_deref()
            .or_else(|| record.tool.as_ref().and_then(|tool| tool.output.as_deref()))
        else {
            continue;
        };
        for line in text.lines() {
            let line = line.trim_start();
            if let Some(rest) = line.strip_prefix("started background job ") {
                if let Some(id) = job_id(rest) {
                    active.insert(id);
                }
            } else if let Some(rest) = line.strip_prefix("background job ") {
                if let Some(id) = job_id(rest) {
                    if line.contains(") finished") {
                        active.remove(&id);
                    }
                }
            }
        }
    }
    active.into_iter().collect()
}

/// The id at the front of a job line, stopping at the first separator.
fn job_id(rest: &str) -> Option<String> {
    let id: String = rest
        .trim_start()
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-'))
        .collect();
    (!id.is_empty()).then_some(id)
}

/// The delegation id a turn's tool result names.
///
/// `agi-remote` writes `AGI_MIZAR_DELEGATION <id>` as the first line of every
/// delegate/send result (both the MCP tool and the CLI), and that line is the
/// only link between a local turn and a remote task. The marker is looked for
/// in tool output only, and only at the start: the model's prose quoting a
/// delegation id, or a file that happens to contain one, is not proof that
/// this turn started a remote task.
fn delegated_ids(records: &[Record]) -> Vec<String> {
    const MARKER: &str = "AGI_MIZAR_DELEGATION";
    let mut ids = Vec::new();
    for record in records {
        let Some(output) = record.tool.as_ref().and_then(|tool| tool.output.as_deref()) else {
            continue;
        };
        let Some(first) = output.lines().find(|line| !line.trim().is_empty()) else {
            continue;
        };
        let Some(rest) = first.trim_start().strip_prefix(MARKER) else {
            continue;
        };
        // `AGI_MIZAR_DELEGATIONX` is a different word, not a marker.
        if !rest.chars().next().is_some_and(char::is_whitespace) {
            continue;
        }
        let id: String = rest
            .trim_start()
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-'))
            .collect();
        if !id.is_empty() {
            ids.push(id);
        }
    }
    ids.sort();
    ids.dedup();
    ids
}

/// Map one turn's records onto the judge's view.
///
/// This is only what the turn's own log says. [`Core::facts_for`] adds the
/// things that live outside the log (running children, remote delegations) and
/// is what the kernel should call.
fn facts_from_records(session: &SessionKey, turn: u32, records: &[Record]) -> agi_layout::Facts {
    let first = records.first().map(|r| r.time).unwrap_or(0);
    let last = records.last().map(|r| r.time).unwrap_or(first);
    let minutes = ((last - first).max(0) as f64) / 60_000.0;

    let items: Vec<Item<'_>> = records
        .iter()
        .filter_map(|r| match r.kind {
            RecordKind::UserMessage => r.text.as_deref().map(Item::User),
            RecordKind::AssistantMessage => r.text.as_deref().map(Item::Assistant),
            RecordKind::ToolCall => Some(Item::Tool(
                r.tool.as_ref().map(|t| t.name.as_str()).unwrap_or("tool"),
            )),
            RecordKind::ToolResult => r
                .tool
                .as_ref()
                .and_then(|t| t.output.as_deref())
                .filter(|o| looks_failed(o))
                .map(Item::ToolFailed),
            RecordKind::Step => Some(Item::Step),
            RecordKind::TurnEnd => Some(Item::TurnEnd(reason_of(r.text.as_deref()))),
            _ => None,
        })
        .collect();

    facts_from_turn(&format!("{}:{}", session.id, turn), minutes, items)
}

// ------------------------------------------------------------- session states

/// Where model manifests live.
///
/// `MIZAR_MODEL_DIR` wins, then `<data dir>/models`. A directory that does not
/// exist is not a problem: without models the kernel falls back to rules.
fn models_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("MIZAR_MODEL_DIR") {
        return PathBuf::from(dir);
    }
    if let Ok(dir) = std::env::var("MIZAR_DATA_DIR") {
        return PathBuf::from(dir).join("models");
    }
    // Beside the endpoint, the account and the device roster: one directory to
    // back up, one to look in when something is missing. The old default was
    // `models/models` relative to the working directory, which for a Finder
    // launch meant `/models/models` and never found anything.
    agi_platform::data_dir().join("models")
}

/// The live signal a record carries, if any.
fn live_of(record: &Record) -> Option<Live> {
    match record.kind {
        RecordKind::TurnStart => Some(Live::Thinking),
        RecordKind::AssistantMessage if record.text.is_some() => Some(Live::Writing),
        RecordKind::ToolCall | RecordKind::ToolResult => Some(Live::Tool),
        RecordKind::Step => Some(Live::Thinking),
        RecordKind::TurnEnd => None,
        _ => None,
    }
}

/// Renew every held state every few seconds, so the phone can tell "still
/// running" from "the host died" without any other traffic.
///
/// Terminal states are skipped by the machine itself: "failed" stays true after
/// a disconnect, so it needs no renewal.
fn start_heartbeat(
    states: Arc<Mutex<HashMap<SessionKey, StateMachine>>>,
    tx: broadcast::Sender<(SessionKey, Vec<u8>)>,
) {
    // A plain thread, not a tokio task: the kernel builds this outside any
    // runtime (the Tauri main thread), and `Handle::try_current()` there is
    // simply `None`, which silently disabled the ticker. Renewing a state once
    // every five seconds does not need an async runtime.
    std::thread::Builder::new()
        .name("mizar-state-heartbeat".to_string())
        .spawn(move || loop {
            std::thread::sleep(std::time::Duration::from_millis(HEARTBEAT_MS));
            let Ok(mut map) = states.lock() else { continue };
            for (session, machine) in map.iter_mut() {
                if let Some(frame) = machine.heartbeat() {
                    let _ = tx.send((session.clone(), frame.encode()));
                }
            }
        })
        .ok();
}
