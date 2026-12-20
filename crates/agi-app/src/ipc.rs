//! The few things the window may ask the shell to do.
//!
//! The page is served by the kernel over loopback, not by Tauri's asset
//! protocol, so everything it needs normally travels over HTTP. These are the
//! exceptions: actions that belong to the *process* — installing an app update,
//! flipping a login item, quitting — have no meaning inside the kernel and
//! cannot be routed through it.
//!
//! Each command is allowed by name in `permissions/app.toml`, and that file is
//! the list of everything the page can reach. Adding a command without adding a
//! permission means it is denied; that is the intended failure.

use tauri::{AppHandle, Manager};
use tauri_plugin_dialog::DialogExt;

use crate::login_item;
use crate::shell::{self, ShellSettings};
use crate::tray;
use crate::updates;

/// Ask GitHub, and answer with what it said.
#[tauri::command]
pub async fn app_update_check(app: AppHandle) -> Result<updates::UpdateInfo, String> {
    Ok(updates::check(app).await)
}

/// The last answer, so the page can draw before asking again.
#[tauri::command]
pub fn app_update_state(app: AppHandle) -> updates::UpdateInfo {
    updates::state(&app)
}

/// Download and install the newer build, then restart into it.
#[tauri::command]
pub async fn app_update_install(app: AppHandle) -> Result<(), String> {
    updates::install(app).await
}

/// One switch, or several: whatever the caller sent.
///
/// A patch rather than a whole object, because the page sends one field at a
/// time and a missing field must mean "leave it alone" — deserialising a
/// partial object into the full struct would silently reset the others to their
/// defaults.
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct ShellPatch {
    #[serde(default)]
    pub launch_at_login: Option<bool>,
    #[serde(default)]
    pub show_dock_icon: Option<bool>,
    #[serde(default)]
    pub tray_menu_only: Option<bool>,
}

/// The three switches.
#[tauri::command]
pub fn shell_settings_get() -> ShellSettings {
    shell::current()
}

/// Change them: each one takes effect before it is written down.
#[tauri::command]
pub fn shell_settings_set(app: AppHandle, settings: ShellPatch) -> Result<ShellSettings, String> {
    let mut next = shell::current();
    if let Some(value) = settings.launch_at_login {
        next.launch_at_login = value;
    }
    if let Some(value) = settings.show_dock_icon {
        next.show_dock_icon = value;
    }
    if let Some(value) = settings.tray_menu_only {
        next.tray_menu_only = value;
    }
    shell::update(&app, next)
}

/// Start at login, for a script or a test — the same call the switch makes.
#[tauri::command]
pub fn shell_login_item(enabled: bool) -> Result<bool, String> {
    login_item::set_enabled(enabled).map_err(|error| error.to_string())?;
    Ok(login_item::is_enabled())
}

/// Quit for real. Closing the window only hides it.
#[tauri::command]
pub fn app_quit(app: AppHandle) {
    app.exit(0);
}

/// Save one text file where the person chooses.
///
/// The kernel can read its own log files but cannot put a file in the person's
/// Downloads folder without a dialog, and a WebView's blob download is not a
/// save in either WKWebView or WebView2. The dialog plugin already owns the
/// native panel (it is initialised for the updater); only the write is ours.
///
/// Answers with the path written, or `null` when the dialog was closed: a
/// cancelled save is not a failure.
#[tauri::command]
pub async fn app_export_text(
    app: AppHandle,
    file_name: String,
    text: String,
) -> Result<Option<String>, String> {
    // The name comes from the page; keep it a name, not a path.
    let suggested = std::path::Path::new(&file_name)
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("agi-mizar-log.txt")
        .to_string();
    let (sender, receiver) = tokio::sync::oneshot::channel();
    app.dialog()
        .file()
        .set_file_name(suggested)
        .add_filter("文本", &["txt"])
        .save_file(move |path| {
            let _ = sender.send(path);
        });
    let Some(picked) = receiver
        .await
        .map_err(|_| "保存对话框没有返回".to_string())?
    else {
        return Ok(None);
    };
    let path = picked
        .into_path()
        .map_err(|error| format!("无法使用所选路径：{error}"))?;
    std::fs::write(&path, text)
        .map_err(|error| format!("写入 {} 失败：{error}", path.display()))?;
    Ok(Some(path.display().to_string()))
}

/// The tray page sizes itself to its rows.
#[tauri::command]
pub fn tray_panel_resize(app: AppHandle, height: u32) -> Result<(), String> {
    let Some(panel) = app.get_webview_window("tray-panel") else {
        return Err("the tray page is not open".to_string());
    };
    // Logical, not physical: the height arrives in CSS pixels, and a Retina
    // screen would otherwise draw the page at half the height asked for.
    let height = f64::from(height.max(120));
    panel
        .set_size(tauri::LogicalSize::new(tray::PANEL_WIDTH, height))
        .map_err(|error| error.to_string())?;
    // The page is opened from the bottom of the screen on Windows, so a panel
    // that shrinks to its measured height has to move as well: the anchor is the
    // pointer, and the bottom edge stays where the click put it.
    #[cfg(windows)]
    tray::reposition_panel(&app, height);
    Ok(())
}

/// Hide the tray page and bring the window up on its settings page.
#[tauri::command]
pub fn tray_panel_open_settings(app: AppHandle) -> Result<(), String> {
    if let Some(panel) = app.get_webview_window("tray-panel") {
        let _ = panel.hide();
    }
    tray::show_settings(&app);
    Ok(())
}

/// Hide the tray page, for Escape inside it.
///
/// The panel owns its dismissal when the person clicks elsewhere (a window
/// event), but a key press has no window event of its own: the page has to ask.
#[tauri::command]
pub fn tray_panel_hide(app: AppHandle) -> Result<(), String> {
    let Some(panel) = app.get_webview_window("tray-panel") else {
        return Ok(());
    };
    panel.hide().map_err(|error| error.to_string())
}

/// Hide the tray page and bring the window up, on whatever it was showing.
///
/// The panel's header is the way back to the window; it must not change the
/// page the person left, which is why this is not `tray_panel_open_agent`.
#[tauri::command]
pub fn tray_panel_open_window(app: AppHandle) -> Result<(), String> {
    if let Some(panel) = app.get_webview_window("tray-panel") {
        let _ = panel.hide();
    }
    tray::show_window(&app);
    Ok(())
}

/// Hide the tray page and open one agent's page in the window.
///
/// The engine is whitelisted before it is interpolated into the script: only
/// the known engines may ever be named in the navigation event.
#[tauri::command]
pub fn tray_panel_open_agent(app: AppHandle, engine: String) -> Result<(), String> {
    const ENGINES: [&str; 6] = ["dsh", "claude", "codex", "opencode", "grok", "antigravity"];
    if !ENGINES.contains(&engine.as_str()) {
        return Err(format!("unknown engine: {engine}"));
    }
    if let Some(panel) = app.get_webview_window("tray-panel") {
        let _ = panel.hide();
    }
    tray::show_window(&app);
    let Some(window) = app.get_webview_window("main") else {
        return Err("the window is not open".to_string());
    };
    let script = format!(
        "window.dispatchEvent(new CustomEvent('mizar:navigate', {{ detail: {{ kind: 'agent', engine: '{engine}' }} }}))"
    );
    window.eval(&script).map_err(|error| error.to_string())
}

/// Open the settings window, or bring it forward on `tab`.
#[tauri::command]
pub fn settings_window_open(app: AppHandle, tab: Option<String>) -> Result<(), String> {
    crate::settings_window::open(&app, tab.as_deref())
}
