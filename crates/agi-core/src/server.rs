//! The loopback HTTP server.
//!
//! One socket, three jobs:
//!
//! - `/dsh` — the DSH helper plugin dials in here. Unauthenticated at the HTTP
//!   layer because the token is inside the protocol's `hello` frame, which is
//!   where the plugin already puts it.
//! - `/api/v1/*` — the UI. Bearer token or the HttpOnly cookie `/launch` sets,
//!   loopback by default.
//! - `/healthz` — a liveness probe that reveals nothing.
//!
//! ### Why the UI is not on Tauri's IPC
//!
//! A `#[tauri::command]` couples the front end to the shell: it cannot be opened
//! in a browser, cannot be tested without the shell, and cannot be reached by a
//! CLI. This server is the seam. Tauri's only job is to start the kernel, put a
//! window in front of it, and hand the page two values it cannot guess.
//!
//! ### Why loopback only
//!
//! The default bind is `127.0.0.1:0`: a desktop app's control API has no business
//! being reachable from the network it happens to be attached to. A headless
//! install can deliberately choose another address with `AGI_API_HOST`; it then
//! gets the same bearer/cookie checks, but the operator owns that exposure.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

#[cfg(target_os = "macos")]
use agi_computer_use::preview_frames::{live_preview_store, lock_preview, PreviewFrameView};
#[cfg(target_os = "macos")]
use agi_computer_use::protocol::{
    DshCallActivity, DshCallActivitySnapshot, DshCallIdentity, DshCallPhase, DshCallPointer,
};
use agi_engine_claude::ClaudeEngine;
use agi_engine_dsh::DshEngine;
use agi_protocol::api::{Command, StateSnapshot};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::header;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
// Only the Computer Use card views (macOS-only) serialize.
#[cfg(target_os = "macos")]
use serde::Serialize;
use serde_json::json;
use serde_json::Value;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::{Core, ShellSettingsPatchDto};

/// How many frames may queue in each direction on a WebSocket.
const CHANNEL_DEPTH: usize = 64;

/// Tokens this launch accepts.
pub struct Config {
    /// Presented by the UI as a bearer token.
    pub api_token: String,
    /// Presented by the plugin inside its `hello` frame.
    pub plugin_token: String,
    /// Presented by the hook shim on every hook invocation.
    pub hook_token: String,
    /// Presented by the scoped remote-agent MCP/CLI; only `Remote*` commands.
    pub tool_token: String,
    /// Interface the UI/API listens on. A packaged window leaves this loopback;
    /// a headless Linux install can name a LAN address deliberately.
    pub api_host: String,
    /// Port for the UI/API. `0` asks the operating system for a free one.
    pub api_port: u16,
}

#[derive(Clone)]
struct AppState {
    core: Arc<Core>,
    dsh: Arc<DshEngine>,
    /// Present when a `claude` executable was found. Absent means the hook route
    /// answers 404, which is the honest answer on a machine without Claude Code.
    claude: Option<Arc<ClaudeEngine>>,
    api_token: Arc<String>,
    /// The token the DSH helper plugin presents. `/dsh` checks it inside the
    /// `hello` frame; `/api/v1/computer-use/pip` checks it on the HTTP request.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    plugin_token: Arc<String>,
    hook_token: Arc<String>,
    tool_token: Arc<String>,
    /// How many UI sockets are open. Claude's `PreToolUse` only blocks while
    /// somebody is watching.
    watchers: Arc<AtomicUsize>,
}

/// Bind the server on a loopback ephemeral port and start serving.
///
/// Returns the port so the caller can publish the endpoint file before anything
/// tries to dial.
pub async fn bind(
    core: Arc<Core>,
    dsh: Arc<DshEngine>,
    claude: Option<Arc<ClaudeEngine>>,
    config: Config,
) -> anyhow::Result<(u16, JoinHandle<()>)> {
    let api_host = config.api_host.clone();
    let api_port = config.api_port;
    let state = AppState {
        core,
        dsh,
        claude,
        api_token: Arc::new(config.api_token),
        plugin_token: Arc::new(config.plugin_token),
        hook_token: Arc::new(config.hook_token),
        tool_token: Arc::new(config.tool_token),
        watchers: Arc::new(AtomicUsize::new(0)),
    };

    let router = Router::new()
        // The window loads this. A placeholder until the React app exists, but a
        // real one: it reads the live state through the same API a front end
        // will, so the seam is exercised from the first build.
        .route("/", get(page))
        .route("/favicon.ico", get(favicon))
        .route("/assets/:file", get(asset))
        // A browser launch boots the UI with an HttpOnly session cookie, so a
        // bookmark or a copied address bar never carries the API token.
        .route("/launch", get(launch_handler))
        .route("/api/v1/logout", post(logout_handler))
        .route("/healthz", get(healthz))
        .route("/api/v1/state", get(state_handler))
        .route("/api/v1/command", post(command_handler))
        .route("/api/v1/events", get(events_handler))
        .route("/api/v1/preferences", get(preferences_handler))
        .route(
            "/api/v1/shell/settings",
            get(shell_settings_get_handler).post(shell_settings_post_handler),
        )
        .route("/api/v1/shell/update", get(shell_update_handler))
        .route(
            "/api/v1/shell/update/check",
            post(shell_update_check_handler),
        )
        .route(
            "/api/v1/shell/update/install",
            post(shell_update_install_handler),
        )
        .route("/dsh", get(dsh_handler))
        .route("/hooks/claude/:event", post(hook_handler));

    // Computer Use only exists on macOS, so the route does too: on another
    // platform there is no preview store to read and no activity to report.
    #[cfg(target_os = "macos")]
    let router = router.route("/api/v1/computer-use/pip", get(computer_use_pip_handler));
    #[cfg(target_os = "macos")]
    let router = router.route("/api/v1/computer-use/icon", get(computer_use_icon_handler));

    let router = router.with_state(state);

    // Loopback, ephemeral. `0` asks the OS for a free port, which is what makes
    // two windows (or a dev run beside a packaged build) coexist. A headless
    // install can pin both through the boot configuration.
    let listener = tokio::net::TcpListener::bind((api_host.as_str(), api_port)).await?;
    let port = listener.local_addr()?.port();

    let handle = tokio::spawn(async move {
        if let Err(error) = axum::serve(listener, router).await {
            tracing::error!("api server stopped: {error}");
        }
    });

    Ok((port, handle))
}

async fn healthz() -> impl IntoResponse {
    Json(json!({ "ok": true }))
}

/// The React app, embedded at build time.
///
/// A build without `ui/dist` still works: the fallback page below draws the same
/// data through the same API, so `cargo test` and a fresh clone are not blocked
/// on a front-end build.
#[derive(rust_embed::RustEmbed)]
#[folder = "../../ui/dist"]
struct Ui;

/// The window's entry point.
async fn page() -> Response {
    match Ui::get("index.html") {
        Some(file) => (
            [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
            file.data.into_owned(),
        )
            .into_response(),
        None => (
            [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
            PLACEHOLDER_PAGE.as_bytes().to_vec(),
        )
            .into_response(),
    }
}

/// The browser tab icon, embedded beside the page it belongs to.
async fn favicon() -> Response {
    match Ui::get("favicon.ico") {
        Some(embedded) => (
            [(header::CONTENT_TYPE, "image/x-icon")],
            embedded.data.into_owned(),
        )
            .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// One built asset.
async fn asset(AxumPath(file): AxumPath<String>) -> Response {
    // A path with a separator is not a name we produced; refusing keeps a
    // request from walking out of the embedded tree.
    if file.contains('/') || file.contains("..") {
        return StatusCode::NOT_FOUND.into_response();
    }
    match Ui::get(&format!("assets/{file}")) {
        Some(embedded) => (
            [(header::CONTENT_TYPE, content_type(&file))],
            embedded.data.into_owned(),
        )
            .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// A content type from a file extension.
fn content_type(file: &str) -> &'static str {
    if file.ends_with(".js") {
        "text/javascript; charset=utf-8"
    } else if file.ends_with(".css") {
        "text/css; charset=utf-8"
    } else if file.ends_with(".svg") {
        "image/svg+xml"
    } else if file.ends_with(".woff2") {
        "font/woff2"
    } else {
        "application/octet-stream"
    }
}

/// Deliberately plain: no build step, no framework, no design. Its whole job is
/// to prove that a window can reach the kernel and draw what it says.
const PLACEHOLDER_PAGE: &str = r#"<!doctype html>
<html lang="en">
<meta charset="utf-8">
<title>AGI Mizar</title>
<style>
  :root { color-scheme: light dark; }
  body { font: 13px/1.5 -apple-system, "Segoe UI", system-ui, sans-serif; margin: 0; padding: 24px; }
  h1 { font-size: 15px; font-weight: 600; margin: 0 0 4px; }
  .sub { opacity: .6; margin-bottom: 24px; }
  table { border-collapse: collapse; width: 100%; }
  td { padding: 6px 8px; border-bottom: 1px solid color-mix(in srgb, currentColor 12%, transparent); }
  td.engine { width: 90px; opacity: .6; }
  .dot { display: inline-block; width: 7px; height: 7px; border-radius: 50%; margin-right: 6px; }
  .on { background: #2f9e44; } .off { background: #adb5bd; }
  .empty { opacity: .5; padding: 16px 0; }
</style>
<h1>AGI Mizar</h1>
<div class="sub" id="sub">loading…</div>
<table id="engines"></table>
<div id="sessions"></div>
<script>
  const token = new URLSearchParams(location.search).get('token') || '';
  const headers = { authorization: 'Bearer ' + token };
  const escape = (text) => String(text ?? '').replace(/[<>&]/g, (c) => ({'<':'&lt;','>':'&gt;','&':'&amp;'}[c]));

  async function draw() {
    const response = await fetch('/api/v1/state', { headers });
    if (!response.ok) {
      document.getElementById('sub').textContent = 'kernel refused the window: ' + response.status;
      return;
    }
    const state = await response.json();
    document.getElementById('sub').textContent =
      state.engines.map((engine) => engine.engine + (engine.connected ? '' : ' (off)')).join(' · ') +
      ' — ' + state.sessions.length + ' sessions';

    document.getElementById('engines').innerHTML = state.engines.map((engine) => `
      <tr>
        <td class="engine"><span class="dot ${engine.connected ? 'on' : 'off'}"></span>${escape(engine.engine)}</td>
        <td>${escape(engine.detail || '')}</td>
        <td style="text-align:right;opacity:.6">${engine.sessions}</td>
      </tr>`).join('');

    const rows = state.sessions.slice(0, 40).map((session) => `
      <tr>
        <td class="engine">${escape(session.key.split(':')[0])}</td>
        <td>${escape(session.title || session.cwd || session.key)}</td>
      </tr>`).join('');
    document.getElementById('sessions').innerHTML =
      rows === '' ? '<div class="empty">No sessions yet.</div>' : '<table>' + rows + '</table>';
  }

  draw();
  setInterval(draw, 2000);
</script>
"#;

async fn preferences_handler(State(app): State<AppState>, headers: HeaderMap) -> Response {
    if !authorized(&headers, &app.api_token) {
        return unauthorized();
    }
    Json(json!({
        "theme": app.core.theme(),
        "accent": app.core.accent(),
    }))
    .into_response()
}

async fn shell_settings_get_handler(State(app): State<AppState>, headers: HeaderMap) -> Response {
    if !authorized(&headers, &app.api_token) {
        return unauthorized();
    }
    let Some(bridge) = app.core.shell_bridge() else {
        return Json(json!({
            "launch_at_login": false,
            "show_dock_icon": true,
            "tray_menu_only": false,
            "available": false,
        }))
        .into_response();
    };
    match bridge.settings().await {
        Ok(settings) => Json(settings).into_response(),
        Err(error) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "ok": false, "error": error })),
        )
            .into_response(),
    }
}

async fn shell_settings_post_handler(
    State(app): State<AppState>,
    headers: HeaderMap,
    Json(patch): Json<ShellSettingsPatchDto>,
) -> Response {
    if !authorized(&headers, &app.api_token) {
        return unauthorized();
    }
    let Some(bridge) = app.core.shell_bridge() else {
        return (
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({ "ok": false, "error": "shell bridge unavailable", "available": false })),
        )
            .into_response();
    };
    match bridge.update_settings(patch).await {
        Ok(settings) => Json(settings).into_response(),
        Err(error) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": error })),
        )
            .into_response(),
    }
}

async fn shell_update_handler(State(app): State<AppState>, headers: HeaderMap) -> Response {
    if !authorized(&headers, &app.api_token) {
        return unauthorized();
    }
    let Some(bridge) = app.core.shell_bridge() else {
        return Json(json!({
            "current": env!("CARGO_PKG_VERSION"),
            "latest": null,
            "available": false,
            "installable": false,
            "release_url": null,
            "error_code": null,
            "error": null,
            "supported": false,
        }))
        .into_response();
    };
    Json(bridge.update_info().await).into_response()
}

async fn shell_update_check_handler(State(app): State<AppState>, headers: HeaderMap) -> Response {
    if !authorized(&headers, &app.api_token) {
        return unauthorized();
    }
    let Some(bridge) = app.core.shell_bridge() else {
        return Json(json!({
            "current": env!("CARGO_PKG_VERSION"),
            "latest": null,
            "available": false,
            "installable": false,
            "release_url": null,
            "error_code": null,
            "error": null,
            "supported": false,
        }))
        .into_response();
    };
    Json(bridge.check_updates().await).into_response()
}

async fn shell_update_install_handler(State(app): State<AppState>, headers: HeaderMap) -> Response {
    if !authorized(&headers, &app.api_token) {
        return unauthorized();
    }
    let Some(bridge) = app.core.shell_bridge() else {
        return (
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({ "ok": false, "error": "shell bridge unavailable", "available": false })),
        )
            .into_response();
    };
    match bridge.install_update().await {
        Ok(()) => Json(json!({ "ok": true })).into_response(),
        Err(error) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": error })),
        )
            .into_response(),
    }
}

async fn state_handler(State(app): State<AppState>, headers: HeaderMap) -> Response {
    if !authorized(&headers, &app.api_token) {
        return unauthorized();
    }
    let snapshot: StateSnapshot = app.core.snapshot();
    Json(snapshot).into_response()
}

async fn command_handler(
    State(app): State<AppState>,
    headers: HeaderMap,
    Json(payload): Json<Value>,
) -> Response {
    let command = match serde_json::from_value::<Command>(payload.clone()) {
        Ok(command) => command,
        Err(_) => {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({
                    "ok": false,
                    "error": {
                        "code": "MALFORMED_FRAME",
                        "message": "the command could not be read"
                    }
                })),
            )
                .into_response();
        }
    };
    let ui = authorized(&headers, &app.api_token);
    let tool = authorized(&headers, &app.tool_token);
    if !ui && !tool {
        return unauthorized();
    }
    // The tool token is deliberately narrower than the UI's: an MCP process may
    // delegate, but it must not read sessions or drive the window.
    if tool && !ui && !command.is_remote() {
        return forbidden("the tool token may only call Remote commands");
    }
    // Caller fields are not on the command enum. They travel beside it so an
    // older kernel still accepts the body, and this one can name the session
    // that asked.
    let caller = crate::CallerHint::from_command_payload(&payload);
    Json(app.core.dispatch_with_caller(command, caller).await).into_response()
}

/// The DSH card's read-only view of Computer Use.
///
/// This is deliberately a projection of the broker snapshot, not the snapshot
/// itself: it exposes the call identity, the tool and window, and the pointer,
/// but not approval ids, replay nonces, or the broker's control state.
#[cfg(target_os = "macos")]
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ComputerUsePipResponse {
    profile: String,
    activity: Option<ComputerUsePipActivity>,
    frames: Vec<PreviewFrameView>,
    /// Frames the broker refused since launch, so a client can tell "nothing
    /// is being produced" from "everything is being dropped".
    dropped: u64,
    /// Why the last one was refused: `no_grant`, `request_mismatch`,
    /// `generation_mismatch`, `window_mismatch` or `inadmissible`.
    dropped_reason: Option<String>,
    /// The pixels `get_app_state` actually returned, one per session. The card
    /// falls back to these when the live preview channel has nothing: the same
    /// window, one picture per action instead of four per second.
    stills: Vec<agi_computer_use::thumbnails::ThumbnailView>,
    /// Pixels the broker offered the store, and why the last offer failed.
    /// `thumbnailAttempts == 0` means the broker never got a validated image.
    thumbnail_attempts: u64,
    thumbnail_reason: Option<&'static str>,
}

/// One DSH invocation, as the card draws it.
#[cfg(target_os = "macos")]
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ComputerUsePipActivity {
    identity: DshCallIdentity,
    tool: String,
    phase: DshCallPhase,
    app_bundle_id: Option<String>,
    window_id: Option<String>,
    pointer: Option<DshCallPointer>,
}

#[cfg(target_os = "macos")]
impl From<&DshCallActivity> for ComputerUsePipActivity {
    fn from(activity: &DshCallActivity) -> Self {
        Self {
            identity: activity.identity.clone(),
            tool: activity.tool.clone(),
            phase: activity.phase,
            app_bundle_id: activity.app_bundle_id.clone(),
            window_id: activity.window_id.clone(),
            pointer: activity.pointer,
        }
    }
}

/// `/api/v1/computer-use/pip`'s query string.
#[cfg(target_os = "macos")]
#[derive(Deserialize)]
struct ComputerUsePipQuery {
    /// The plugin token, for callers that cannot set a header.
    token: Option<String>,
    /// The DSH session whose call to report. The endpoint token is per launch,
    /// not per session, so the caller names the session; without one, the
    /// newest activity is the answer.
    #[serde(default, rename = "sessionId", alias = "session_id")]
    session_id: Option<String>,
}

/// Which application icon the caller wants.
#[cfg(target_os = "macos")]
#[derive(Debug, Deserialize)]
struct ComputerUseIconQuery {
    /// The plugin token, for callers that cannot set a header.
    token: Option<String>,
    /// Exact, case-sensitive bundle identifier.
    #[serde(default, rename = "bundleId", alias = "bundle_id")]
    bundle_id: Option<String>,
}

/// One application icon as a self-contained `data:image/png` URI.
///
/// The card is drawn by a browser page that cannot read the filesystem, and the
/// desktop must not hand out paths: a bundle id in, one image out. A miss is
/// `{ "ok": true, "dataUri": null }` so the card falls back to its own glyph
/// without treating "no icon" as an error.
#[cfg(target_os = "macos")]
async fn computer_use_icon_handler(
    State(app): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<ComputerUseIconQuery>,
) -> Response {
    if !plugin_authorized(&headers, query.token.as_deref(), &app.plugin_token) {
        return unauthorized();
    }
    let bundle_id = query.bundle_id.unwrap_or_default().trim().to_string();
    if bundle_id.is_empty() {
        return Json(json!({ "ok": true, "dataUri": null })).into_response();
    }
    // The lookup can end in an AppKit hop and a `sips` call: never on the
    // request's own runtime worker.
    let core = Arc::clone(&app.core);
    let data_uri = tokio::task::spawn_blocking(move || core.app_icon_data_uri(&bundle_id))
        .await
        .unwrap_or(None);
    Json(json!({ "ok": true, "dataUri": data_uri })).into_response()
}

/// The newest activity, optionally scoped to one DSH session.
///
/// The broker snapshots oldest first, so the last match is the newest. Multiple
/// calls of one DSH session can be in flight at once (a parent tool call and its
/// children); the card asks for the last one recorded.
#[cfg(target_os = "macos")]
fn pip_activity<'a>(
    snapshot: &'a DshCallActivitySnapshot,
    session_id: Option<&str>,
) -> Option<&'a DshCallActivity> {
    snapshot
        .activities
        .iter()
        .rev()
        .find(|activity| session_id.is_none_or(|session| activity.identity.session_id == session))
}

/// The preview frames admitted for the activity's bridge connection.
///
/// Frames are keyed by [`ClientSessionKey`](agi_computer_use::ClientSessionKey),
/// which is the bridge connection rather than the DSH session, so the activity
/// carries the exact key the frame store uses.
#[cfg(target_os = "macos")]
fn pip_frames(activity: Option<&DshCallActivity>) -> Vec<PreviewFrameView> {
    let Some(activity) = activity else {
        return Vec::new();
    };
    let store = live_preview_store();
    let frames = lock_preview(&store);
    frames.session_frames(&activity.bridge_owner)
}

#[cfg(target_os = "macos")]
fn thumbnail_attempts() -> u64 {
    agi_computer_use::thumbnails::live_thumbnail_stats().0
}

#[cfg(target_os = "macos")]
fn thumbnail_last_reject() -> Option<&'static str> {
    agi_computer_use::thumbnails::live_thumbnail_stats().1
}

/// The last screenshot the broker admitted for this session.
#[cfg(target_os = "macos")]
fn pip_stills(
    _activity: Option<&DshCallActivity>,
) -> Vec<agi_computer_use::thumbnails::ThumbnailView> {
    // Every session's newest pixels: the card must survive a later failed call
    // that replaced the activity, so this is not scoped to the live call.
    agi_computer_use::thumbnails::live_thumbnails()
}

/// Frames the broker refused, for the one question "is anything arriving?".
// The guard borrows the store, so the value has to be read while it is alive;
// clippy's `let_and_return` suggestion would drop the guard first.
#[allow(clippy::let_and_return)]
#[cfg(target_os = "macos")]
fn preview_frames_dropped() -> u64 {
    let store = live_preview_store();
    let frames = lock_preview(&store);
    let dropped = frames.dropped();
    dropped
}

#[allow(clippy::let_and_return)]
#[cfg(target_os = "macos")]
fn preview_frames_dropped_reason() -> Option<String> {
    let store = live_preview_store();
    let frames = lock_preview(&store);
    frames.dropped_reason()
}

/// Whether the request presents this launch's plugin token.
#[cfg(target_os = "macos")]
fn plugin_authorized(headers: &HeaderMap, query_token: Option<&str>, plugin_token: &str) -> bool {
    query_token.is_some_and(|presented| constant_time_eq(presented, plugin_token))
        || authorized(headers, plugin_token)
}

/// The profile the card reports on: the same resolution the enrollment and HUD
/// paths use, with the installed-plugin profile as the fallback before one has
/// been chosen.
#[cfg(target_os = "macos")]
fn pip_profile() -> String {
    let home = agi_platform::dsh_home();
    crate::computer_use_enrollment::resolve_dsh_profile(&home, None)
        .ok()
        .and_then(|directory| {
            directory
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| crate::plugin::profile_name(&home))
}

/// Read the current Computer Use activity and its preview frames.
///
/// Read-only by construction: it takes no command body and has no path to the
/// broker actor's write methods.
#[cfg(target_os = "macos")]
async fn computer_use_pip_handler(
    State(app): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<ComputerUsePipQuery>,
) -> Response {
    if !plugin_authorized(&headers, query.token.as_deref(), &app.plugin_token) {
        return unauthorized();
    }
    let snapshot = match app.core.computer_use().activity_snapshot() {
        Ok(snapshot) => snapshot,
        Err(error) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({
                    "ok": false,
                    "error": { "code": "COMPUTER_USE_UNAVAILABLE", "message": error.to_string() }
                })),
            )
                .into_response();
        }
    };
    let session_id = query
        .session_id
        .as_deref()
        .filter(|value| !value.trim().is_empty());
    let selected = snapshot
        .as_ref()
        .and_then(|snapshot| pip_activity(snapshot, session_id));
    let frames = pip_frames(selected);
    let activity = selected.map(ComputerUsePipActivity::from);
    Json(ComputerUsePipResponse {
        profile: pip_profile(),
        activity,
        frames,
        dropped: preview_frames_dropped(),
        dropped_reason: preview_frames_dropped_reason(),
        stills: pip_stills(selected),
        thumbnail_attempts: thumbnail_attempts(),
        thumbnail_reason: thumbnail_last_reject(),
    })
    .into_response()
}

#[derive(Deserialize)]
struct TokenQuery {
    /// The legacy/dev query token. Optional because a browser launched through
    /// `/launch` carries an HttpOnly cookie instead.
    token: Option<String>,
    /// Ask for the binary state channel on this socket (`?state=1`).
    ///
    /// Off by default, and the default is what a 0.9.8 client gets: it neither
    /// asks nor would understand a binary frame, so it must never receive one.
    #[serde(default)]
    state: Option<String>,
}

async fn events_handler(
    State(app): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<TokenQuery>,
    upgrade: WebSocketUpgrade,
) -> Response {
    let query_ok = query
        .token
        .as_deref()
        .is_some_and(|presented| constant_time_eq(presented, &app.api_token));
    if !query_ok && !authorized(&headers, &app.api_token) {
        return unauthorized();
    }
    let attendance = Attendance::join(&app.claude, &app.watchers);
    let wants_states = query.state.as_deref() == Some("1") && state_channel_enabled();
    upgrade.on_upgrade(move |socket| pump_events(app.core, socket, attendance, wants_states))
}

/// Forward every API event to one client.
async fn pump_events(
    core: Arc<Core>,
    socket: WebSocket,
    _attendance: Attendance,
    wants_states: bool,
) {
    let (mut sink, mut stream) = socket.split();
    let mut events = core.subscribe();
    let mut states = core.subscribe_states();
    let mut wants_states = wants_states;

    loop {
        tokio::select! {
            event = events.recv() => {
                match event {
                    Ok(event) => {
                        let Ok(text) = serde_json::to_string(&event) else { continue };
                        if sink.send(Message::Text(text)).await.is_err() {
                            return;
                        }
                    }
                    // A client that fell behind is told nothing: the state it
                    // reads next is authoritative, and dropping the socket would
                    // be a worse answer than a missing delta.
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => return,
                }
            }
            // The state channel, for clients that asked for it. Binary frames
            // carry their own type byte, so a client can tell them from the
            // JSON events without any envelope.
            frame = states.recv(), if wants_states => {
                match frame {
                    Ok((session, bytes)) => {
                        // The socket carries many sessions; the frame does not
                        // name one. A one-byte length prefix and the session id
                        // make the binding explicit without touching the frame
                        // format the phone already decodes.
                        let mut payload = Vec::with_capacity(bytes.len() + 1 + session.id.len());
                        payload.push(session.id.len().min(255) as u8);
                        payload.extend_from_slice(session.id.as_bytes());
                        payload.extend_from_slice(&bytes);
                        if sink.send(Message::Binary(payload)).await.is_err() {
                            return;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => return,
                }
            }
            // Read (and ignore) client frames so a close is noticed promptly.
            frame = stream.next() => {
                match frame {
                    // The one client frame this socket acts on: asking for the
                    // state channel. Everything else is still ignored -- the
                    // socket is a push channel, not a command endpoint.
                    Some(Ok(Message::Text(text))) => {
                        if !wants_states
                            && state_channel_enabled()
                            && is_state_subscribe(&text)
                        {
                            wants_states = true;
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => return,
                    Some(Err(_)) => return,
                    _ => {}
                }
            }
        }
    }
}

/// Counts UI sockets, and tells the Claude engine whether anyone is watching.
///
/// A `PreToolUse` hook blocks until the operator decides. Blocking when no window
/// is open would stall the operator's own terminal for a minute per tool call,
/// which is worse than the hook not existing — so the count is what makes the
/// feature safe to install.
struct Attendance {
    engine: Option<Arc<ClaudeEngine>>,
    count: Arc<AtomicUsize>,
}

impl Attendance {
    fn join(engine: &Option<Arc<ClaudeEngine>>, count: &Arc<AtomicUsize>) -> Self {
        if let Some(engine) = engine {
            count.fetch_add(1, Ordering::Relaxed);
            engine.set_attended(true);
        }
        Self {
            engine: engine.clone(),
            count: Arc::clone(count),
        }
    }
}

impl Drop for Attendance {
    fn drop(&mut self) {
        let Some(engine) = &self.engine else { return };
        let remaining = self.count.fetch_sub(1, Ordering::Relaxed).saturating_sub(1);
        if remaining == 0 {
            engine.set_attended(false);
        }
    }
}

/// One hook invocation from Claude Code, relayed to the engine.
///
/// The answer is whatever the engine produced: a permission decision for
/// `PreToolUse`, or nothing at all — which tells the shim to print nothing and
/// leaves Claude Code's own behaviour untouched.
async fn hook_handler(
    State(app): State<AppState>,
    AxumPath(event): AxumPath<String>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if !authorized(&headers, &app.hook_token) {
        return unauthorized();
    }
    let Some(claude) = &app.claude else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Ok(payload) = serde_json::from_str::<Value>(&body) else {
        return (StatusCode::BAD_REQUEST, "the hook payload is not JSON").into_response();
    };
    match claude.handle_hook(&event, &payload).await {
        Some(answer) => Json(answer).into_response(),
        None => StatusCode::NO_CONTENT.into_response(),
    }
}

async fn dsh_handler(State(app): State<AppState>, upgrade: WebSocketUpgrade) -> Response {
    // A page of a long session is megabytes of JSON in one frame. The default
    // sixteen-megabyte ceiling is close enough that one big page kills the link
    // mid-read, so leave room for the largest page this side asks for.
    upgrade
        .max_message_size(64 * 1024 * 1024)
        .max_frame_size(64 * 1024 * 1024)
        .on_upgrade(move |socket| pump_dsh(app.dsh, socket))
}

/// Hand one accepted socket to the DSH engine.
///
/// The socket has exactly one owner. Splitting it between a reader and a writer
/// looks tidier and loses the transport's control frames: the plugin's watchdog
/// pings this side and closes the link after two missed replies, which showed up
/// as a reconnect every minute. Handling both directions in one loop lets every
/// ping be answered, and gives the reconnect kick a single place to hang up.
async fn pump_dsh(dsh: Arc<DshEngine>, mut socket: WebSocket) {
    let (incoming_tx, incoming_rx) = mpsc::channel::<String>(CHANNEL_DEPTH);
    let (outgoing_tx, mut outgoing_rx) = mpsc::channel::<String>(CHANNEL_DEPTH);

    let mut kick = dsh.kick_receiver();
    let engine = Arc::clone(&dsh);
    let serve = dsh.serve(incoming_rx, outgoing_tx);
    tokio::pin!(serve);

    let hang_up = loop {
        tokio::select! {
            // The engine finished on its own (the plugin sent a close, or the
            // protocol said so); its own detach has already run.
            _ = &mut serve => break false,
            // Somebody asked this link to be dropped: hanging up is how the
            // plugin is told to dial again.
            _ = kick.recv() => break true,
            frame = socket.next() => match frame {
                Some(Ok(Message::Text(text))) => {
                    if incoming_tx.send(text).await.is_err() {
                        break true;
                    }
                }
                // Answering the plugin's watchdog is what keeps this link up.
                Some(Ok(Message::Ping(payload))) => {
                    let _ = socket.send(Message::Pong(payload)).await;
                    let _ = socket.flush().await;
                }
                Some(Ok(Message::Close(frame))) => {
                    tracing::debug!("dsh link: plugin asked to close ({frame:?})");
                    break true;
                }
                Some(Ok(_)) => {}
                Some(Err(error)) => {
                    tracing::warn!("dsh link: socket failed — {error}");
                    break true;
                }
                None => {
                    tracing::debug!("dsh link: socket ended");
                    break true;
                }
            },
            outgoing = outgoing_rx.recv() => match outgoing {
                Some(text) => {
                    if socket.send(Message::Text(text)).await.is_err() {
                        break true;
                    }
                }
                None => break true,
            },
        }
    };

    // Dropping the serve future is how the channels close. If it never reached
    // its own detach (every path but the first), do that here, or the engine
    // keeps claiming a connection whose socket is gone.
    drop(incoming_tx);
    if hang_up {
        DshEngine::forget_link(&engine);
    }
}

/// The cookie a browser launch exchanges the URL token for.
const SESSION_COOKIE: &str = "agi_mizar_session";

#[derive(Deserialize)]
struct LaunchQuery {
    token: String,
    #[serde(default)]
    next: Option<String>,
}

/// Turn a one-shot launch token into an HttpOnly cookie, then get out of the
/// address bar.
///
/// The token still exists in the link the launcher opens, so it can be read
/// from the local process or browser history. What this changes is the steady
/// state: after the redirect, the page, its assets and its WebSocket carry only
/// the cookie, and copying the address bar no longer copies the credential.
async fn launch_handler(State(app): State<AppState>, Query(query): Query<LaunchQuery>) -> Response {
    if !constant_time_eq(&query.token, &app.api_token) {
        return unauthorized();
    }
    let next = local_next(query.next.as_deref());
    let cookie = format!(
        "{SESSION_COOKIE}={}; HttpOnly; SameSite=Strict; Path=/; Max-Age=2592000",
        query.token
    );
    let (Ok(cookie), Ok(next)) = (HeaderValue::from_str(&cookie), HeaderValue::from_str(&next))
    else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let mut response = StatusCode::SEE_OTHER.into_response();
    response.headers_mut().insert(header::SET_COOKIE, cookie);
    response.headers_mut().insert(header::LOCATION, next);
    response
}

/// Drop the browser session. The API token is unchanged; the next launch
/// exchanges it for a fresh cookie.
async fn logout_handler() -> Response {
    let cookie = format!("{SESSION_COOKIE}=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0");
    let Ok(cookie) = HeaderValue::from_str(&cookie) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let mut response = StatusCode::NO_CONTENT.into_response();
    response.headers_mut().insert(header::SET_COOKIE, cookie);
    response
}

/// Only a same-origin path may be the post-launch destination.
fn local_next(next: Option<&str>) -> String {
    let Some(value) = next else {
        return "/".to_string();
    };
    if !value.starts_with('/') || value.starts_with("//") {
        return "/".to_string();
    }
    if value.chars().any(char::is_control) || value.contains('\\') {
        return "/".to_string();
    }
    value.to_string()
}

/// Whether the request carries this launch's API token.
fn authorized(headers: &HeaderMap, token: &str) -> bool {
    let bearer = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .is_some_and(|presented| constant_time_eq(presented, token));
    bearer || cookie_token(headers).is_some_and(|presented| constant_time_eq(presented, token))
}

/// The `agi_mizar_session` value from a `Cookie` header, if present.
fn cookie_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(axum::http::header::COOKIE)
        .and_then(|value| value.to_str().ok())
        .and_then(|cookies| {
            cookies.split(';').find_map(|part| {
                part.trim()
                    .strip_prefix(SESSION_COOKIE)
                    .and_then(|rest| rest.strip_prefix('='))
                    .filter(|value| !value.is_empty())
            })
        })
}

/// Compare without an early exit.
///
/// The value being protected is a token on a loopback socket, so this is not the
/// most exposed secret in the system — but a comparison that returns early is the
/// kind of thing that gets copied into a context where it matters.
fn constant_time_eq(left: &str, right: &str) -> bool {
    let left = left.as_bytes();
    let right = right.as_bytes();
    if left.len() != right.len() {
        return false;
    }
    let mut difference = 0u8;
    for (a, b) in left.iter().zip(right) {
        difference |= a ^ b;
    }
    difference == 0
}

fn forbidden(message: &str) -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(json!({ "ok": false, "error": { "code": "FORBIDDEN", "message": message } })),
    )
        .into_response()
}

fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({ "ok": false, "error": { "code": "UNAUTHORIZED", "message": "missing or wrong token" } })),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_compare_by_value_only() {
        assert!(constant_time_eq("abc", "abc"));
        assert!(!constant_time_eq("abc", "abd"));
        assert!(!constant_time_eq("abc", "abcd"));
        assert!(!constant_time_eq("", "a"));
    }

    #[test]
    fn cookie_token_reads_session_cookie() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::COOKIE,
            HeaderValue::from_static("theme=dark; agi_mizar_session=abc123; other=1"),
        );
        assert_eq!(cookie_token(&headers), Some("abc123"));
    }

    #[test]
    fn cookie_token_ignores_lookalikes_and_empty_values() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::COOKIE,
            HeaderValue::from_static("agi_mizar_session_extra=no; agi_mizar_session=; x=y"),
        );
        assert_eq!(cookie_token(&headers), None);
    }

    #[test]
    fn authorized_accepts_bearer_and_cookie() {
        let token = "a".repeat(64);
        let mut bearer = HeaderMap::new();
        bearer.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {token}")).unwrap(),
        );
        assert!(authorized(&bearer, &token));

        let mut cookie = HeaderMap::new();
        cookie.insert(
            header::COOKIE,
            HeaderValue::from_str(&format!("agi_mizar_session={token}")).unwrap(),
        );
        assert!(authorized(&cookie, &token));
        assert!(!authorized(&cookie, &"b".repeat(64)));
    }

    #[test]
    fn local_next_stays_on_this_origin() {
        assert_eq!(local_next(None), "/");
        assert_eq!(local_next(Some("/settings")), "/settings");
        assert_eq!(local_next(Some("//evil.example")), "/");
        assert_eq!(local_next(Some("https://evil.example")), "/");
        assert_eq!(local_next(Some("/bad\npath")), "/");
        assert_eq!(local_next(Some("/bad\\path")), "/");
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn preferences_and_shell_routes_require_authorization_and_degrade_without_bridge() {
        let dsh = DshEngine::new("plugin-token");
        let core = Core::new(vec![dsh.clone() as Arc<dyn agi_engine::Engine>]);
        core.set_theme("dark");
        core.set_accent("coral");
        let app = AppState {
            core,
            dsh,
            claude: None,
            api_token: Arc::new("ui-token".to_string()),
            plugin_token: Arc::new("plugin-token".to_string()),
            hook_token: Arc::new("hook-token".to_string()),
            tool_token: Arc::new("tool-token".to_string()),
            watchers: Arc::new(AtomicUsize::new(0)),
        };

        let unauthorized = preferences_handler(State(app.clone()), HeaderMap::new()).await;
        assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);

        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer ui-token"),
        );
        let preferences = preferences_handler(State(app.clone()), headers.clone()).await;
        assert_eq!(preferences.status(), StatusCode::OK);
        let body = response_json(preferences).await;
        assert_eq!(body["theme"], "dark");
        assert_eq!(body["accent"], "coral");

        let shell = shell_settings_get_handler(State(app.clone()), headers.clone()).await;
        assert_eq!(shell.status(), StatusCode::OK);
        let body = response_json(shell).await;
        assert_eq!(body["available"], false);

        let patch = shell_settings_post_handler(
            State(app.clone()),
            headers.clone(),
            Json(ShellSettingsPatchDto::default()),
        )
        .await;
        assert_eq!(patch.status(), StatusCode::NOT_IMPLEMENTED);

        let update = shell_update_handler(State(app), headers).await;
        assert_eq!(update.status(), StatusCode::OK);
        let body = response_json(update).await;
        assert_eq!(body["supported"], false);
    }

    #[cfg(target_os = "macos")]
    fn pip_app() -> AppState {
        let dsh = DshEngine::new("plugin-token");
        let core = Core::new(vec![dsh.clone() as Arc<dyn agi_engine::Engine>]);
        AppState {
            core,
            dsh,
            claude: None,
            api_token: Arc::new("ui-token".to_string()),
            plugin_token: Arc::new("plugin-token".to_string()),
            hook_token: Arc::new("hook-token".to_string()),
            tool_token: Arc::new("tool-token".to_string()),
            watchers: Arc::new(AtomicUsize::new(0)),
        }
    }

    #[cfg(target_os = "macos")]
    fn bearer(token: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {token}")).expect("a header value"),
        );
        headers
    }

    #[cfg(target_os = "macos")]
    async fn response_json(response: Response) -> Value {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("the response body");
        serde_json::from_slice(&bytes).expect("a JSON body")
    }

    #[cfg(target_os = "macos")]
    fn empty_pip_query() -> ComputerUsePipQuery {
        ComputerUsePipQuery {
            token: None,
            session_id: None,
        }
    }

    #[tokio::test]
    #[cfg(target_os = "macos")]
    async fn pip_without_activity_returns_null_and_no_frames() {
        let response = computer_use_pip_handler(
            State(pip_app()),
            bearer("plugin-token"),
            Query(empty_pip_query()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        assert_eq!(body["activity"], Value::Null);
        assert_eq!(body["frames"], json!([]));
        assert!(body["profile"].is_string());
    }

    #[tokio::test]
    #[cfg(target_os = "macos")]
    async fn pip_requires_the_plugin_token_in_header_or_query() {
        let response =
            computer_use_pip_handler(State(pip_app()), HeaderMap::new(), Query(empty_pip_query()))
                .await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        for token in ["wrong-token", "ui-token", "hook-token", "tool-token"] {
            let response =
                computer_use_pip_handler(State(pip_app()), bearer(token), Query(empty_pip_query()))
                    .await;
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "{token} is not the plugin token"
            );
        }

        let query = ComputerUsePipQuery {
            token: Some("plugin-token".to_string()),
            session_id: None,
        };
        let response =
            computer_use_pip_handler(State(pip_app()), HeaderMap::new(), Query(query)).await;
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn pip_json_uses_the_documented_camel_case_fields() {
        let response = ComputerUsePipResponse {
            profile: "desktop".to_string(),
            activity: Some(ComputerUsePipActivity {
                identity: DshCallIdentity {
                    session_id: "dsh-session".to_string(),
                    turn: 7,
                    call_id: "call-1".to_string(),
                    root_call_id: "root-1".to_string(),
                },
                tool: "computer-use.click".to_string(),
                phase: DshCallPhase::Running,
                app_bundle_id: Some("com.example.app".to_string()),
                window_id: Some("42".to_string()),
                pointer: Some(DshCallPointer { x: 0.1, y: 0.2 }),
            }),
            frames: vec![PreviewFrameView {
                client_id: "bridge-client".to_string(),
                session_id: "bridge-session".to_string(),
                window_id: "42".to_string(),
                width: 480,
                height: 300,
                scale: 2.0,
                jpeg_base64: "/9j/".to_string(),
                captured_at_unix_ms: 123,
            }],
            dropped: 9,
            dropped_reason: Some("request_mismatch".to_string()),
            stills: Vec::new(),
            thumbnail_attempts: 0,
            thumbnail_reason: None,
        };
        let body = serde_json::to_value(response).expect("a JSON body");
        assert_eq!(body["profile"], "desktop");
        assert_eq!(body["activity"]["identity"]["sessionId"], "dsh-session");
        assert_eq!(body["activity"]["identity"]["turn"], 7);
        assert_eq!(body["activity"]["identity"]["callId"], "call-1");
        assert_eq!(body["activity"]["identity"]["rootCallId"], "root-1");
        assert_eq!(body["activity"]["tool"], "computer-use.click");
        assert_eq!(body["activity"]["phase"], "running");
        assert_eq!(body["activity"]["appBundleId"], "com.example.app");
        assert_eq!(body["activity"]["windowId"], "42");
        assert_eq!(body["activity"]["pointer"]["x"], 0.1);
        assert_eq!(body["activity"]["pointer"]["y"], 0.2);
        let frame = &body["frames"][0];
        assert_eq!(frame["clientId"], "bridge-client");
        assert_eq!(frame["sessionId"], "bridge-session");
        assert_eq!(frame["windowId"], "42");
        assert_eq!(frame["width"], 480);
        assert_eq!(frame["height"], 300);
        assert_eq!(frame["scale"], 2.0);
        assert_eq!(frame["jpegBase64"], "/9j/");
        assert_eq!(frame["capturedAtUnixMs"], 123);
        assert_eq!(body["dropped"], 9);
        assert_eq!(body["droppedReason"], "request_mismatch");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn pip_selects_the_newest_activity_of_the_requested_session() {
        let snapshot: DshCallActivitySnapshot = serde_json::from_value(json!({
            "state": "running",
            "stateEpoch": 3,
            "controlOwner": null,
            "inputLease": null,
            "activities": [
                {
                    "identity": {
                        "sessionId": "session-a",
                        "turn": 1,
                        "callId": "a-old",
                        "rootCallId": "a-root"
                    },
                    "bridgeOwner": { "clientId": "client-a", "sessionId": "conn-a" },
                    "tool": "computer-use.click",
                    "phase": "completed"
                },
                {
                    "identity": {
                        "sessionId": "session-b",
                        "turn": 2,
                        "callId": "b-newest",
                        "rootCallId": "b-root"
                    },
                    "bridgeOwner": { "clientId": "client-b", "sessionId": "conn-b" },
                    "tool": "computer-use.click",
                    "phase": "running"
                },
                {
                    "identity": {
                        "sessionId": "session-a",
                        "turn": 3,
                        "callId": "a-newest",
                        "rootCallId": "a-root"
                    },
                    "bridgeOwner": { "clientId": "client-a", "sessionId": "conn-a" },
                    "tool": "computer-use.type",
                    "phase": "running"
                }
            ]
        }))
        .expect("a valid snapshot");

        let selected = pip_activity(&snapshot, Some("session-a")).expect("an activity");
        assert_eq!(selected.identity.call_id, "a-newest");
        let selected = pip_activity(&snapshot, Some("session-b")).expect("an activity");
        assert_eq!(selected.identity.call_id, "b-newest");
        let selected = pip_activity(&snapshot, None).expect("an activity");
        assert_eq!(selected.identity.call_id, "a-newest");
        assert!(pip_activity(&snapshot, Some("session-missing")).is_none());
    }
}

/// Whether this build offers the state channel at all.
///
/// Off unless `MIZAR_STATE_CHANNEL=1`. The experimental channel runs on one
/// relay host only; a build without the variable behaves exactly as before, so a
/// client cannot discover a channel that is not meant to be there.
fn state_channel_enabled() -> bool {
    std::env::var("MIZAR_STATE_CHANNEL")
        .map(|v| v == "1")
        .unwrap_or(false)
}

/// Whether a client frame asks for the state channel.
///
/// Deliberately narrow: an exact `{"method":"state.subscribe"}` and nothing
/// else. A typo is silence, not a half-subscription.
fn is_state_subscribe(text: &str) -> bool {
    let Ok(value) = serde_json::from_str::<Value>(text) else {
        return false;
    };
    value.get("method").and_then(Value::as_str) == Some("state.subscribe")
}
