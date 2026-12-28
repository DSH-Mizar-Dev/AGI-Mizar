//! The settings window: one per app, opened from the menu (⌘,), the tray, the
//! tray panel and the page. It loads the same kernel page as the main window,
//! with `&window=settings`, so it shares the page's origin, storage and
//! broadcast channel.

#[cfg(target_os = "macos")]
use std::ffi::CString;
use std::sync::{Arc, OnceLock};

use agi_core::Core;
#[cfg(windows)]
use std::{
    io::Write,
    path::{Path, PathBuf},
    process::{Child, Command},
    sync::Mutex,
};
use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindowBuilder};

/// The window's label, which the capabilities name.
pub const LABEL: &str = "settings";

/// The tabs a caller may ask for. Anything else is dropped, never put in a URL
/// or a script.
const TABS: [&str; 8] = [
    "account",
    "server",
    "devices",
    "approval",
    "appearance",
    "startup",
    "privacy",
    "about",
];

/// The kernel page's URL (token, theme and platform included), known once the
/// kernel is up. Written by `attach_kernel`, read here.
static PAGE_URL: OnceLock<String> = OnceLock::new();
static CORE: OnceLock<Arc<Core>> = OnceLock::new();
#[cfg(windows)]
static WINDOWS_SETTINGS_CHILD: OnceLock<Mutex<Option<Child>>> = OnceLock::new();
#[cfg(windows)]
static WINDOWS_SETTINGS_PIPE: OnceLock<String> = OnceLock::new();

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn mizar_settings_is_supported() -> bool;
    fn mizar_settings_open(
        base_url: *const std::ffi::c_char,
        token: *const std::ffi::c_char,
        tab: *const std::ffi::c_char,
        theme: *const std::ffi::c_char,
        accent: *const std::ffi::c_char,
    ) -> bool;
    fn mizar_settings_close_if_focused() -> bool;
    fn mizar_settings_close();
    fn mizar_settings_sync_appearance(
        theme: *const std::ffi::c_char,
        accent: *const std::ffi::c_char,
    );
}

#[cfg(windows)]
fn open_native_windows_settings(tab: Option<&str>, core: &Arc<Core>) -> bool {
    let executable = std::env::current_exe().ok();
    let exe_dir = executable.as_deref().and_then(Path::parent);
    let override_path = std::env::var_os("MIZAR_WIN_SETTINGS_EXE").map(PathBuf::from);
    let Some(exe_dir) = exe_dir else {
        return false;
    };
    let Some(settings_exe) =
        resolve_windows_settings_exe(override_path.as_deref(), exe_dir, Path::is_file)
    else {
        return false;
    };
    let Some(page_url) = PAGE_URL.get() else {
        return false;
    };
    let Ok(parsed) = page_url.parse::<tauri::Url>() else {
        return false;
    };
    let origin = format!(
        "{}://{}{}",
        parsed.scheme(),
        parsed.host_str().unwrap_or("127.0.0.1"),
        parsed
            .port()
            .map(|port| format!(":{port}"))
            .unwrap_or_default()
    );
    let Some(token) = parsed
        .query_pairs()
        .find(|(key, _)| key == "token")
        .map(|(_, value)| value.into_owned())
    else {
        return false;
    };

    let pipe_name = WINDOWS_SETTINGS_PIPE
        .get_or_init(|| format!(r"\\.\pipe\agi-mizar-settings-{}", std::process::id()))
        .clone();
    let child = WINDOWS_SETTINGS_CHILD.get_or_init(|| Mutex::new(None));
    let Ok(mut child_guard) = child.lock() else {
        crate::startup::note("native Settings process state is poisoned");
        return false;
    };
    if let Some(current) = child_guard.as_mut() {
        match current.try_wait() {
            Ok(None) => {
                let message = tab
                    .map(|tab| format_windows_pipe_message("focus", &[tab]))
                    .unwrap_or_else(|| format_windows_pipe_message("focus", &["account"]));
                match write_windows_pipe_message(&pipe_name, &message) {
                    Ok(()) => return true,
                    Err(error) => {
                        crate::startup::note(&format!("native Settings focus pipe: {error}"));
                        match current.try_wait() {
                            Ok(Some(_)) => *child_guard = None,
                            Ok(None) => return true,
                            Err(error) => {
                                crate::startup::note(&format!(
                                    "native Settings process status: {error}"
                                ));
                                return false;
                            }
                        }
                    }
                }
            }
            Ok(Some(_)) => *child_guard = None,
            Err(error) => {
                crate::startup::note(&format!("native Settings process status: {error}"));
                return false;
            }
        }
    }

    let theme = core.theme();
    let accent = core.accent();
    let mut command = Command::new(settings_exe);
    command
        .arg("--base-url")
        .arg(origin)
        .arg("--theme")
        .arg(&theme)
        .arg("--accent")
        .arg(&accent)
        .arg("--pipe")
        .arg(&pipe_name)
        .env("MIZAR_SETTINGS_TOKEN", token);
    if let Some(tab) = tab {
        command.arg("--tab").arg(tab);
    }
    match command.spawn() {
        Ok(child) => {
            *child_guard = Some(child);
            true
        }
        Err(error) => {
            crate::startup::note(&format!(
                "native Settings launch failed; using WebView: {error}"
            ));
            false
        }
    }
}

#[cfg(windows)]
fn close_windows_settings_child() {
    let Some(pipe) = WINDOWS_SETTINGS_PIPE.get() else {
        return;
    };
    if let Err(error) = write_windows_pipe_message(pipe, "close") {
        crate::startup::note(&format!("native Settings close pipe: {error}"));
    }
    let Some(child) = WINDOWS_SETTINGS_CHILD.get() else {
        return;
    };
    let Ok(mut guard) = child.lock() else {
        crate::startup::note("native Settings process state is poisoned during close");
        return;
    };
    if let Some(mut process) = guard.take() {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            match process.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(25));
                }
                Ok(None) => {
                    if let Err(error) = process.kill() {
                        crate::startup::note(&format!("native Settings process stop: {error}"));
                    }
                    if let Err(error) = process.wait() {
                        crate::startup::note(&format!("native Settings process reap: {error}"));
                    }
                    break;
                }
                Err(error) => {
                    crate::startup::note(&format!("native Settings process status: {error}"));
                    break;
                }
            }
        }
    }
}

#[cfg(any(windows, test))]
fn resolve_windows_settings_exe(
    explicit: Option<&std::path::Path>,
    exe_dir: &std::path::Path,
    exists: impl Fn(&std::path::Path) -> bool,
) -> Option<std::path::PathBuf> {
    if let Some(path) = explicit.filter(|path| exists(path)) {
        return Some(path.to_path_buf());
    }
    [
        exe_dir.join("bin/settings/agi-mizar-settings.exe"),
        exe_dir.join("resources/bin/settings/agi-mizar-settings.exe"),
    ]
    .into_iter()
    .find(|path| exists(path))
}

#[cfg(any(windows, test))]
fn format_windows_pipe_message(command: &str, fields: &[&str]) -> String {
    std::iter::once(command)
        .chain(fields.iter().copied())
        .collect::<Vec<_>>()
        .join(":")
}

#[cfg(windows)]
fn write_windows_pipe_message(pipe: &str, message: &str) -> std::io::Result<()> {
    let mut stream = std::fs::OpenOptions::new().write(true).open(pipe)?;
    writeln!(stream, "{message}")
}

/// Remember where the kernel page is, for windows opened later.
pub fn remember_url(url: &str) {
    let _ = PAGE_URL.set(url.to_string());
}

/// Remember the live preference source so windows opened later use current values.
pub fn remember_core(core: &Arc<Core>) {
    let _ = CORE.set(Arc::clone(core));
}

#[cfg(target_os = "macos")]
pub fn close_if_focused(app: &AppHandle) -> bool {
    if objc2::MainThreadMarker::new().is_some() {
        return unsafe { mizar_settings_close_if_focused() };
    }
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    if app
        .run_on_main_thread(move || {
            let _ = sender.send(unsafe { mizar_settings_close_if_focused() });
        })
        .is_err()
    {
        return false;
    }
    receiver
        .recv_timeout(std::time::Duration::from_secs(2))
        .unwrap_or(false)
}

#[cfg(not(target_os = "macos"))]
pub fn close_if_focused(app: &AppHandle) -> bool {
    // On Windows, the native WinUI 3 Settings sidecar runs in its own process
    // and handles Ctrl+W locally. Do not close it when Ctrl+W is pressed in the
    // Tauri main window; only close the in-process WebView fallback if focused.
    if let Some(window) = app.get_webview_window(LABEL) {
        if window.is_focused().unwrap_or(false) {
            let _ = window.close();
            return true;
        }
    }
    false
}

#[cfg(target_os = "macos")]
pub fn close(app: &AppHandle) {
    let _ = app.run_on_main_thread(|| unsafe { mizar_settings_close() });
}

#[cfg(not(target_os = "macos"))]
pub fn close(app: &AppHandle) {
    #[cfg(windows)]
    close_windows_settings_child();
    if let Some(window) = app.get_webview_window(LABEL) {
        let _ = window.close();
    }
}

#[cfg(target_os = "macos")]
pub fn sync_appearance(theme: &str, accent: &str) {
    if let (Ok(theme), Ok(accent)) = (CString::new(theme), CString::new(accent)) {
        unsafe { mizar_settings_sync_appearance(theme.as_ptr(), accent.as_ptr()) }
    }
}

#[cfg(windows)]
pub fn sync_appearance(theme: &str, accent: &str) {
    let message = format_windows_pipe_message("appearance", &[theme, accent]);
    let Some(pipe) = WINDOWS_SETTINGS_PIPE.get() else {
        return;
    };
    let pipe = pipe.clone();
    let _ = std::thread::Builder::new()
        .name("settings-appearance-pipe".to_string())
        .spawn(move || {
            if let Err(error) = write_windows_pipe_message(&pipe, &message) {
                crate::startup::note(&format!("native Settings appearance update: {error}"));
            }
        });
}

/// Open the settings window on `tab`, or bring the open one forward and switch
/// it there.
///
/// Creating the window is split out and, on Windows, moved to its own thread:
/// `WebviewWindowBuilder::build` deadlocks when it runs on the thread that
/// dispatches the WebView2 message (`tauri`'s own "Known issues" note on that
/// builder). Both callers here are exactly that thread — `settings_window_open`
/// is a synchronous command, and the tray/menu handlers run inside the event
/// loop — so the window used to appear empty and never paint, with the main
/// thread stuck in the WebView2 wait. Everything in the "already open" branch
/// is a message to an existing window, which is safe from any thread.
pub fn open(app: &AppHandle, tab: Option<&str>) -> Result<(), String> {
    let tab = tab.filter(|tab| TABS.contains(tab));

    #[cfg(windows)]
    if std::env::var("MIZAR_FORCE_WEB_SETTINGS").ok().as_deref() != Some("1") {
        if let Some(core) = CORE.get() {
            if open_native_windows_settings(tab, core) {
                return Ok(());
            }
        }
    }

    #[cfg(target_os = "macos")]
    if std::env::var("MIZAR_FORCE_WEB_SETTINGS").ok().as_deref() != Some("1")
        && unsafe { mizar_settings_is_supported() }
    {
        let base = PAGE_URL.get().ok_or("the kernel page is not up yet")?;
        let core = CORE.get().ok_or("the kernel page is not up yet")?;
        let parsed: tauri::Url = base.parse().map_err(|error| format!("{error}"))?;
        let origin = format!(
            "{}://{}{}",
            parsed.scheme(),
            parsed.host_str().unwrap_or("127.0.0.1"),
            parsed
                .port()
                .map(|port| format!(":{port}"))
                .unwrap_or_default()
        );
        let token = parsed
            .query_pairs()
            .find(|(key, _)| key == "token")
            .map(|(_, value)| value.into_owned())
            .ok_or("kernel page is missing its token")?;
        let tab = tab
            .map(CString::new)
            .transpose()
            .map_err(|error| error.to_string())?;
        let theme = CString::new(core.theme()).map_err(|error| error.to_string())?;
        let accent = CString::new(core.accent()).map_err(|error| error.to_string())?;
        let base = CString::new(origin).map_err(|error| error.to_string())?;
        let token = CString::new(token).map_err(|error| error.to_string())?;
        let open_native = move || unsafe {
            mizar_settings_open(
                base.as_ptr(),
                token.as_ptr(),
                tab.as_ref()
                    .map(|value| value.as_ptr())
                    .unwrap_or(std::ptr::null()),
                theme.as_ptr(),
                accent.as_ptr(),
            )
        };
        let opened = if objc2::MainThreadMarker::new().is_some() {
            open_native()
        } else {
            let (sender, receiver) = std::sync::mpsc::sync_channel(1);
            app.run_on_main_thread(move || {
                let _ = sender.send(open_native());
            })
            .map_err(|error| error.to_string())?;
            receiver
                .recv_timeout(std::time::Duration::from_secs(2))
                .map_err(|error| format!("native Settings open timed out: {error}"))?
        };
        if opened {
            return Ok(());
        }
        return Err("native macOS Settings could not open".to_string());
    }

    if let Some(window) = app.get_webview_window(LABEL) {
        let _ = window.unminimize();
        window.show().map_err(|error| error.to_string())?;
        window.set_focus().map_err(|error| error.to_string())?;
        if let Some(tab) = tab {
            let _ = window.eval(format!(
                "window.dispatchEvent(new CustomEvent('mizar:settings-tab', {{ detail: '{tab}' }}))"
            ));
        }
        return Ok(());
    }

    let base = PAGE_URL.get().ok_or("the kernel page is not up yet")?;
    let core = CORE.get().ok_or("the kernel page is not up yet")?;
    let mut parsed: tauri::Url = base.parse().map_err(|error| format!("{error}"))?;
    let query = parsed
        .query_pairs()
        .filter(|(key, _)| !matches!(key.as_ref(), "window" | "tab" | "theme" | "accent"))
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect::<Vec<_>>();
    parsed.set_query(None);
    {
        let mut query_pairs = parsed.query_pairs_mut();
        query_pairs
            .extend_pairs(query)
            .append_pair("window", "settings")
            .append_pair("theme", &core.theme())
            .append_pair("accent", &core.accent());
        if let Some(tab) = tab {
            query_pairs.append_pair("tab", tab);
        }
    }
    let url = parsed.to_string();

    #[cfg(windows)]
    {
        // The URL is built here (so "not up yet" still fails the command), but
        // the build has to leave this thread before it touches WebView2.
        let app = app.clone();
        std::thread::Builder::new()
            .name("settings-window".to_string())
            .spawn(move || {
                // A second click while the first thread is still building would
                // otherwise fail with "window already exists"; the first one is
                // what the person wanted either way.
                if app.get_webview_window(LABEL).is_some() {
                    return;
                }
                if let Err(error) = build_window(&app, &url) {
                    crate::startup::note(&format!("settings: {error}"));
                }
            })
            .map_err(|error| error.to_string())?;
        Ok(())
    }

    #[cfg(not(windows))]
    {
        build_window(app, &url)
    }
}

/// The actual creation, on whatever thread `open` chose for this platform.
fn build_window(app: &AppHandle, url: &str) -> Result<(), String> {
    let parsed: tauri::Url = url.parse().map_err(|error| format!("{error}"))?;

    let builder = WebviewWindowBuilder::new(app, LABEL, WebviewUrl::External(parsed))
        .title("设置")
        .inner_size(840.0, 640.0)
        .min_inner_size(720.0, 520.0)
        .theme(
            CORE.get()
                .map(|core| crate::tray::window_theme(&core.theme()))
                .unwrap_or(None),
        )
        .resizable(true);

    #[cfg(target_os = "macos")]
    let builder = builder
        .title_bar_style(tauri::TitleBarStyle::Overlay)
        .hidden_title(true)
        .traffic_light_position(tauri::LogicalPosition::new(20.8, 24.0))
        .transparent(true)
        .effects(tauri::utils::config::WindowEffectsConfig {
            effects: vec![tauri::window::Effect::Sidebar],
            state: Some(tauri::window::EffectState::FollowsWindowActiveState),
            ..Default::default()
        });

    #[cfg(windows)]
    let builder = if crate::material::main_window_material() == "mica" {
        builder
            .transparent(true)
            .effects(tauri::utils::config::WindowEffectsConfig {
                effects: vec![tauri::window::Effect::Mica],
                ..Default::default()
            })
    } else {
        builder
    };

    builder.build().map_err(|error| error.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_sidecar_paths_prefer_explicit_then_bundle_locations() {
        let root = std::path::Path::new("C:/AGI Mizar");
        let explicit = std::path::Path::new("C:/custom/settings.exe");
        assert_eq!(
            resolve_windows_settings_exe(Some(explicit), root, |path| path == explicit),
            Some(explicit.to_path_buf())
        );
        assert_eq!(
            resolve_windows_settings_exe(None, root, |path| {
                path.ends_with("resources/bin/settings/agi-mizar-settings.exe")
            }),
            Some(root.join("resources/bin/settings/agi-mizar-settings.exe"))
        );
        assert_eq!(resolve_windows_settings_exe(None, root, |_| false), None);
    }

    #[test]
    fn pipe_messages_use_the_documented_protocol_spelling() {
        assert_eq!(
            format_windows_pipe_message("focus", &["appearance"]),
            "focus:appearance"
        );
        assert_eq!(
            format_windows_pipe_message("appearance", &["dark", "coral"]),
            "appearance:dark:coral"
        );
        assert_eq!(format_windows_pipe_message("close", &[]), "close");
    }
}
