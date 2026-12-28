//! The window.
//!
//! A Tauri shell around the same kernel the daemon runs. It does three things:
//! open the window, start the kernel behind it, and stay out of the way.
//!
//! ### Why the window loads the kernel's URL
//!
//! Because the front end talks to the kernel over loopback HTTP, not over Tauri's
//! IPC. Loading `http://127.0.0.1:<port>/?token=…` means the same page runs in a
//! browser during development and in the window afterwards, with no second
//! transport and no second build.
//!
//! The window is built before that URL exists. Its first page is the bundle's
//! placeholder — "starting the kernel" — and [`attach_kernel`] navigates it to the
//! kernel once boot returns. Skipping that step is what made 0.2.0 look broken on
//! machines this was not developed on: a launch that could not finish booting had
//! no window either, so the only symptom anyone could report was "nothing
//! happens".
//!
//! ### Why the kernel still boots from `setup`
//!
//! A second launch is a person asking for the window they already have, not a
//! request for a second computer. The single-instance plugin ends the new process
//! while the Tauri builder is still being constructed — before any of `setup`
//! runs — so booting from here is what keeps that second process from binding a
//! second set of ports and rewriting the endpoint files the hooks and the DSH
//! plugin read. One process, one kernel, one set of files.
//!
//! It runs on its own thread rather than inline: the event loop has to be turning
//! for the window to draw, for the tray to answer, and for a second launch's
//! "show me the window" message to be delivered at all.
//!
//! ### Why the runtime is leaked
//!
//! The kernel's servers live on a Tokio runtime. `tauri::Builder::run` blocks for
//! the life of the window, so a runtime owned by `setup`'s stack would be dropped
//! the moment setup returned — and every server with it. Leaking it is the
//! honest expression of "this lives as long as the process".

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app_icons;
#[cfg(target_os = "macos")]
mod computer_use_confirmation;
#[cfg(target_os = "macos")]
mod computer_use_control;
#[cfg(target_os = "macos")]
mod computer_use_dsh;
#[cfg(target_os = "macos")]
mod computer_use_hud;
mod ipc;
mod kernel;
mod login_item;
mod material;
mod settings_window;
mod shell;
mod startup;
mod tray;
mod updates;

use std::sync::{Arc, OnceLock};

use agi_boot::{boot, BootConfig};
use tauri::Manager;

/// The Dock's mark, drawn from the same two images the bundle carries.
///
/// macOS reads one icon from the bundle's `Info.plist`, so a dark appearance would
/// otherwise get the light tile. The window already knows which appearance it is
/// in — that choice is the kernel's preference, not AppKit's — so the icon is
/// repainted from it, on the main thread, whenever it changes.
#[cfg(target_os = "macos")]
mod stash_sleep;
#[cfg(target_os = "macos")]
mod dock_icon {
    use objc2::{AnyThread, MainThreadMarker};
    use objc2_app_kit::{NSApplication, NSImage};
    use objc2_foundation::NSData;

    static LIGHT: &[u8] = include_bytes!("../icons/icon-light.png");
    static DARK: &[u8] = include_bytes!("../icons/icon-dark.png");

    /// Whether the system is in its dark appearance.
    fn system_is_dark(mtm: MainThreadMarker) -> bool {
        let appearance = NSApplication::sharedApplication(mtm).effectiveAppearance();
        appearance.name().to_string().contains("Dark")
    }

    /// Repaint the Dock icon for `theme` (`system`, `light`, `dark` or `oled`).
    ///
    /// Must run on the main thread; callers that are not already there go through
    /// `AppHandle::run_on_main_thread`.
    pub fn follow(theme: &str) {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        let dark = match theme {
            // The 1-bit palette is drawn on the dark tile whatever the system is.
            "dark" | "oled" => true,
            "light" => false,
            _ => system_is_dark(mtm),
        };
        let bytes = if dark { DARK } else { LIGHT };
        unsafe {
            let data = NSData::dataWithBytes_length(bytes.as_ptr().cast(), bytes.len());
            let Some(image) = NSImage::initWithData(NSImage::alloc(), &data) else {
                return;
            };
            NSApplication::sharedApplication(mtm).setApplicationIconImage(Some(&image));
        }
    }
}

/// Hand the kernel an icon lookup that runs on the main thread.
///
/// `NSWorkspace` is created by the window and every AppKit call it makes wants
/// the main thread, while the loopback API answers on Tokio workers. The
/// provider bridges the two with a one-shot channel and a bound, because an
/// icon is decoration: a slow answer must not hold an HTTP request open.
#[cfg(target_os = "macos")]
fn install_icon_provider(core: &std::sync::Arc<agi_core::Core>, handle: tauri::AppHandle) {
    let provider: agi_core::app_icons::IconDataUriProvider =
        std::sync::Arc::new(move |bundle: &str| {
            let (sender, receiver) = std::sync::mpsc::sync_channel(1);
            let bundle_id = bundle.to_string();
            let posted = handle.run_on_main_thread(move || {
                let icon = agi_core::app_icons::computer_use_app_icon_data_uri(&bundle_id);
                let _ = sender.send(icon);
            });
            if posted.is_err() {
                return None;
            }
            receiver
                .recv_timeout(std::time::Duration::from_millis(500))
                .ok()
                .flatten()
        });
    core.install_icon_provider(provider);
}

struct AppShellBridge {
    handle: tauri::AppHandle,
}

fn bridge_shell_settings(settings: shell::ShellSettings) -> agi_core::ShellSettingsDto {
    agi_core::ShellSettingsDto {
        launch_at_login: settings.launch_at_login,
        show_dock_icon: settings.show_dock_icon,
        tray_menu_only: settings.tray_menu_only,
        available: true,
    }
}

fn bridge_update_info(info: updates::UpdateInfo) -> agi_core::UpdateInfoDto {
    agi_core::UpdateInfoDto {
        current: info.current,
        latest: info.latest,
        available: info.available,
        installable: info.installable,
        release_url: info.release_url,
        error_code: info.error_code,
        error: info.error,
        supported: true,
        release_notes: info.release_notes,
    }
}

#[async_trait::async_trait]
impl agi_core::ShellBridge for AppShellBridge {
    async fn settings(&self) -> Result<agi_core::ShellSettingsDto, String> {
        Ok(bridge_shell_settings(shell::current()))
    }

    async fn update_settings(
        &self,
        patch: agi_core::ShellSettingsPatchDto,
    ) -> Result<agi_core::ShellSettingsDto, String> {
        let current = shell::current();
        let changed = shell::ShellSettings {
            launch_at_login: patch.launch_at_login.unwrap_or(current.launch_at_login),
            show_dock_icon: patch.show_dock_icon.unwrap_or(current.show_dock_icon),
            tray_menu_only: patch.tray_menu_only.unwrap_or(current.tray_menu_only),
        };
        shell::update(&self.handle, changed).map(bridge_shell_settings)
    }

    async fn update_info(&self) -> agi_core::UpdateInfoDto {
        bridge_update_info(updates::state(&self.handle))
    }

    async fn check_updates(&self) -> agi_core::UpdateInfoDto {
        bridge_update_info(updates::check(self.handle.clone()).await)
    }

    async fn install_update(&self) -> Result<(), String> {
        updates::install(self.handle.clone()).await
    }
}

fn install_shell_bridge(core: &Arc<agi_core::Core>, handle: tauri::AppHandle) {
    core.install_shell_bridge(Arc::new(AppShellBridge { handle }));
}

fn install_appearance_observer(core: &Arc<agi_core::Core>, handle: tauri::AppHandle) {
    let observer: agi_core::AppearanceObserver = Arc::new(move |theme, accent| {
        let theme = if agi_core::valid_theme(theme) {
            theme.to_string()
        } else {
            "system".to_string()
        };
        let accent = if agi_core::valid_accent(accent) {
            accent.to_string()
        } else {
            "mizar".to_string()
        };
        let handle_for_main_thread = handle.clone();
        let posted = handle.run_on_main_thread(move || {
            #[cfg(target_os = "macos")]
            {
                dock_icon::follow(&theme);
                settings_window::sync_appearance(&theme, &accent);
            }
            #[cfg(windows)]
            settings_window::sync_appearance(&theme, &accent);

            if let Some(window) = handle_for_main_thread.get_webview_window("main") {
                #[cfg(target_os = "macos")]
                let _ = window.set_theme(crate::tray::window_theme(&theme));
                let script = format!(
                    "window.dispatchEvent(new CustomEvent('mizar:appearance', {{ detail: {{ theme: '{}', accent: '{}' }} }}))",
                    theme, accent
                );
                let _ = window.eval(script);
            }
            if let Some(window) = handle_for_main_thread.get_webview_window("tray-panel") {
                #[cfg(target_os = "macos")]
                let _ = window.set_theme(crate::tray::window_theme(&theme));
                let script = format!(
                    "window.dispatchEvent(new CustomEvent('mizar:appearance', {{ detail: {{ theme: '{}', accent: '{}' }} }}))",
                    theme, accent
                );
                let _ = window.eval(script);
            }
        });
        let _ = posted;
    });
    core.install_appearance_observer(observer);
}

/// The narrowest the window may get: the 256-point sidebar plus a 704-point
/// content column, where the dashboard's agent cards wrap in their responsive
/// grid instead of squeezing titles.
const WINDOW_MIN_WIDTH: f64 = 960.0;

/// The shortest the window may get. A 1080p laptop at 150% has about 672
/// logical pixels of work area; 600 leaves room for the taskbar.
const WINDOW_MIN_HEIGHT: f64 = 600.0;

/// The size the window opens at when the screen has room for it.
const WINDOW_DEFAULT_WIDTH: f64 = 1180.0;
const WINDOW_DEFAULT_HEIGHT: f64 = 820.0;

/// The kernel this process booted, for the run loop's shutdown.
///
/// Set once in `setup`, right after the boot; the window owns none of it, and the
/// exit handler needs it after `setup` has returned.
static KERNEL: OnceLock<Arc<agi_core::Core>> = OnceLock::new();

/// What `--start-at-login` or `--no-start-at-login` asked for.
fn start_at_login_flag() -> Option<bool> {
    let mut wanted = None;
    for argument in std::env::args() {
        match argument.as_str() {
            "--start-at-login" => wanted = Some(true),
            "--no-start-at-login" => wanted = Some(false),
            _ => {}
        }
    }
    wanted
}

/// The tunnel token, kept between launches.
///
/// The relay derives the room from this token, so a fresh one every launch moves
/// the computer to a new room and every address a phone stored last time is
/// dead — the phone has to go back through the account to find it again. A token
/// on disk keeps the room, and the phone's record, valid across restarts.
fn stable_relay_token() -> String {
    let dir = std::env::var("MIZAR_DATA_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| agi_platform::data_dir());
    let path = dir.join("relay-token");
    if let Ok(text) = std::fs::read_to_string(&path) {
        let token = text.trim();
        if token.len() >= 32 {
            return token.to_string();
        }
    }
    let token = agi_boot::random_token();
    if std::fs::create_dir_all(&dir).is_ok() {
        let _ = write_private(&path, &token);
    }
    token
}

/// Write a file only this user can read, without a window where it is wider.
fn write_private(path: &std::path::Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    let temporary = path.with_extension("tmp");
    {
        let mut file = std::fs::File::create(&temporary)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(text.as_bytes())?;
    }
    std::fs::rename(&temporary, path)
}

/// Restate the size limits in the terms Windows applies them in.
///
/// tao builds `WM_GETMINMAXINFO` from the *inner* size it was given and does not
/// add the frame back for a borderless window — but Windows applies the result
/// to the *outer* window. Measure the frame once the window exists and add it to
/// the minimum, so the south-edge drag respects the floor.
#[cfg(windows)]
fn compensate_window_frame(window: &tauri::WebviewWindow) {
    let (Ok(outer), Ok(inner), Ok(scale)) = (
        window.outer_size(),
        window.inner_size(),
        window.scale_factor(),
    ) else {
        return;
    };
    if !scale.is_finite() || scale <= 0.0 {
        return;
    }
    let inset_width = outer.width.saturating_sub(inner.width) as f64 / scale;
    let inset_height = outer.height.saturating_sub(inner.height) as f64 / scale;
    if inset_width <= 0.0 && inset_height <= 0.0 {
        return;
    }
    let _ = window.set_min_size(Some(tauri::LogicalSize::new(
        WINDOW_MIN_WIDTH + inset_width,
        WINDOW_MIN_HEIGHT + inset_height,
    )));
}

/// Build the one window this app has, pointed at the bundle's starting page.
///
/// Until 0.2.0 the window was built after the kernel, which meant a launch that
/// could not finish booting had nothing on screen and no way to say so. The page
/// this one opens is the placeholder in `placeholder/` — a few lines that say the
/// kernel is starting — and [`attach_kernel`] replaces it with the real one.
fn build_main_window(app: &tauri::App, background: bool) -> tauri::Result<tauri::WebviewWindow> {
    let (width, height) = app
        .handle()
        .primary_monitor()
        .ok()
        .flatten()
        .map(|monitor| {
            let area = monitor.work_area();
            let scale = monitor.scale_factor();
            let logical_w = area.size.width as f64 / scale;
            let logical_h = area.size.height as f64 / scale;
            let width = (logical_w - 80.0).clamp(WINDOW_MIN_WIDTH, WINDOW_DEFAULT_WIDTH);
            let height = (logical_h - 80.0).clamp(WINDOW_MIN_HEIGHT, WINDOW_DEFAULT_HEIGHT);
            (width, height)
        })
        .unwrap_or((WINDOW_DEFAULT_WIDTH, WINDOW_DEFAULT_HEIGHT));

    let builder =
        tauri::WebviewWindowBuilder::new(app, "main", tauri::WebviewUrl::App("index.html".into()))
            .title("AGI Mizar")
            .inner_size(width, height)
            .min_inner_size(WINDOW_MIN_WIDTH, WINDOW_MIN_HEIGHT)
            .visible(!background);

    // The window draws its own chrome: on macOS the page reserves a strip for
    // the traffic lights and the system overlays them; on Windows the page draws
    // the same strip and its own traffic lights, because the system title bar is
    // removed below. Linux keeps the system title bar (and its own window menu).
    #[cfg(target_os = "macos")]
    let builder = builder
        .title_bar_style(tauri::TitleBarStyle::Overlay)
        .hidden_title(true)
        // Top-left of the close button, in points. Measured so the gap to the
        // window's top and left edges matches the reference crop (about 16pt
        // down, 19pt in). The previous (18, 20) sat the lights too high.
        .traffic_light_position(tauri::LogicalPosition::new(20.8, 26.5))
        .transparent(true)
        .effects(tauri::utils::config::WindowEffectsConfig {
            effects: vec![tauri::window::Effect::Sidebar],
            state: Some(tauri::window::EffectState::FollowsWindowActiveState),
            ..Default::default()
        });

    // Borderless on Windows: no caption, but `shadow(true)` gives the DWM drop
    // shadow and frame insets back, and tao still resizes the window from its
    // edges and keeps a maximized window off the taskbar (WM_NCCALCSIZE uses the
    // monitor work area).
    #[cfg(windows)]
    let builder = builder.decorations(false).shadow(true);

    #[cfg(windows)]
    let builder = if material::main_window_material() == "mica" {
        builder
            .transparent(true)
            .effects(tauri::utils::config::WindowEffectsConfig {
                effects: vec![tauri::window::Effect::Mica],
                ..Default::default()
            })
    } else {
        builder
    };

    let window = builder.build()?;

    // Windows reads the constraints off the outer window, tao wrote them from
    // the inner one: add the frame back before the person can grab an edge.
    #[cfg(windows)]
    compensate_window_frame(&window);

    Ok(window)
}

/// Point the window at the kernel, and add the tray page that needs its URL.
///
/// Runs on the main thread once the kernel is up. The placeholder is replaced by
/// the kernel's own page, which is also the thing that draws the window's chrome
/// — so until this call the window has a title bar's worth of nothing and must
/// not be presented as finished.
fn attach_kernel(
    app: &tauri::AppHandle,
    kernel_url: &str,
    core: &Arc<agi_core::Core>,
) -> Result<(), String> {
    use tauri::Manager;

    // The platform rides in the URL so the page can lay itself out for this
    // machine on its very first paint, before the snapshot (which also carries
    // it) has been fetched.
    let url = format!("{kernel_url}&platform={}", agi_platform::platform());

    // The settings window uses the same native material as the main window.
    let main_url = format!("{url}&material={}", material::main_window_material());
    settings_window::remember_url(&main_url);
    settings_window::remember_core(core);

    let window = app
        .get_webview_window("main")
        .ok_or("the main window is gone before the kernel answered")?;
    let parsed: tauri::Url = main_url.parse().map_err(|error| format!("{error}"))?;
    #[cfg(target_os = "macos")]
    computer_use_dsh::attach_kernel(&parsed, core)?;
    window.navigate(parsed).map_err(|error| error.to_string())?;
    startup::note("window: kernel page loaded");

    // Register the toolbox's Computer Use lifecycle hooks and, when the switch
    // was left on, reconcile it in the background. Never blocks this thread.
    #[cfg(target_os = "macos")]
    computer_use_dsh::spawn_reconcile(app, core);

    // The tray page: a borderless window that lives under the tray icon.
    // A native menu cannot put an icon left of a label, pin a lamp to the
    // right, or hug the text's width — all three are the spec.
    //
    // The material rides in the URL like the main window's does: the page
    // turns its own background transparent only where the shell promised a
    // material behind it. `material::panel_material` says what each desktop
    // gets.
    let panel_url = format!("{url}&panel=tray&material={}", material::panel_material());
    let panel_parsed: tauri::Url = panel_url.parse().map_err(|error| format!("{error}"))?;
    let panel = tauri::WebviewWindowBuilder::new(
        app,
        "tray-panel",
        tauri::WebviewUrl::External(panel_parsed),
    )
    .title("AGI Mizar")
    .inner_size(tray::PANEL_WIDTH, 380.0)
    .decorations(false)
    .resizable(false)
    .always_on_top(true)
    .skip_taskbar(true)
    // The panel's first frame, and its native scrollbars and controls, follow
    // the app's own choice rather than the system's. The page repaints itself
    // from the same preference, so this only closes the gap before it loads.
    .theme(tray::window_theme(&core.theme()))
    .visible(false);

    // macOS: a translucent popover sheet. The window itself is transparent,
    // the vibrancy view carries the popover material and its own corner
    // radius, and the page draws the card on top. `radius` is what rounds the
    // material — without it the effect fills the window and the page's rounded
    // corners would show the material's square corners through them. The
    // window's shadow is left on: with the material rounded, AppKit shades
    // that shape rather than the frame.
    #[cfg(target_os = "macos")]
    let panel = panel
        .transparent(true)
        .effects(tauri::utils::config::WindowEffectsConfig {
            effects: vec![tauri::window::Effect::Popover],
            state: Some(tauri::window::EffectState::FollowsWindowActiveState),
            radius: Some(14.0),
            ..Default::default()
        });

    // Windows: the DWM shadow of a borderless window, which on Windows 11 also
    // rounds its corners. The page paints the whole window, so there is no
    // material and nothing to round by hand.
    #[cfg(windows)]
    let panel = panel.shadow(true);

    let panel = panel.build().map_err(|error| error.to_string())?;
    panel.hide().map_err(|error| error.to_string())?;
    // The panel exists now, so the outside-click handler has a window to watch.
    // `tray::install` runs before this window is built and its lookup was empty,
    // which is why the panel never used to collapse when something else was
    // clicked. Registering here is the single writer of that handler.
    tray::watch_panel_dismiss(app);
    // Looking at the tray page without a click is the only way to check
    // it on a machine that cannot script the tray.
    if std::env::var("MIZAR_SHOW_PANEL").is_ok() {
        let _ = panel.show();
    }

    // macOS draws the bundle's one icon; the window's theme (which can
    // differ from the system's) picks which of the two this is.
    #[cfg(target_os = "macos")]
    {
        dock_icon::follow(&core.theme());
        let handle = app.clone();
        let core = Arc::clone(core);
        tauri::async_runtime::spawn(async move {
            loop {
                let theme = core.theme();
                let handle = handle.clone();
                let _ = handle.run_on_main_thread(move || dock_icon::follow(&theme));
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            }
        });
    }

    Ok(())
}

fn main() {
    // Before anything that can fail, and before anything that can panic: the
    // banner is the first line of every report from a machine we cannot see.
    startup::init();
    startup::note(&format!(
        "bundle: {:?}",
        tauri::utils::platform::bundle_type()
    ));

    // Start at login is also a thing an operator scripts: an MDM image, a
    // headless setup, a test. The tray checkbox and these flags are the same
    // call, so there is only one answer to what "enabled" means. It runs before
    // the window exists on every platform, and before the single-instance check:
    // an administrator scripting this should not need the app to be running.
    if let Some(enabled) = start_at_login_flag() {
        match login_item::set_enabled(enabled) {
            Ok(()) => {
                println!("start at login: {}", if enabled { "on" } else { "off" });
                return;
            }
            Err(error) => {
                eprintln!("AGI Mizar: start at login was not changed — {error}");
                std::process::exit(1);
            }
        }
    }

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("could not start the kernel runtime");

    let builder = tauri::Builder::default()
        // First, because it is the one plugin that must decide whether this
        // process is the app at all: a second launch hands its arguments to the
        // running window and exits before any of the work below happens.
        .plugin(tauri_plugin_single_instance::init(
            |app, arguments, _directory| {
                // A manual launch is a person asking for the window. The login
                // item also starts the app with `--background`, and that one
                // must not put a window on screen if a copy is already running.
                if !arguments.iter().any(|argument| argument == "--background") {
                    tray::show_window(app);
                }
            },
        ))
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_dialog::init())
        .invoke_handler(tauri::generate_handler![
            ipc::app_update_check,
            ipc::app_update_state,
            ipc::app_update_install,
            ipc::shell_settings_get,
            ipc::shell_settings_set,
            ipc::shell_login_item,
            ipc::app_quit,
            ipc::app_export_text,
            ipc::tray_panel_resize,
            ipc::tray_panel_open_settings,
            ipc::tray_panel_open_agent,
            ipc::tray_panel_hide,
            ipc::tray_panel_open_window,
            ipc::settings_window_open,
            #[cfg(target_os = "macos")]
            computer_use_control::computer_use_control_snapshot,
            #[cfg(target_os = "macos")]
            computer_use_control::computer_use_pip_snapshot,
            #[cfg(target_os = "macos")]
            computer_use_control::computer_use_control_pause,
            #[cfg(target_os = "macos")]
            computer_use_control::computer_use_control_resume,
            #[cfg(target_os = "macos")]
            computer_use_control::computer_use_control_takeover,
            #[cfg(target_os = "macos")]
            computer_use_control::computer_use_control_stop,
            #[cfg(target_os = "macos")]
            computer_use_control::computer_use_control_audit_tail,
            #[cfg(target_os = "macos")]
            computer_use_control::computer_use_activity_takeover,
            #[cfg(target_os = "macos")]
            computer_use_dsh::computer_use_dsh_status,
            #[cfg(target_os = "macos")]
            computer_use_dsh::computer_use_dsh_configure,
            #[cfg(target_os = "macos")]
            computer_use_dsh::computer_use_session_approval_get,
            #[cfg(target_os = "macos")]
            computer_use_dsh::computer_use_session_approval_set,
            #[cfg(target_os = "macos")]
            computer_use_dsh::computer_use_ask_each_call_get,
            #[cfg(target_os = "macos")]
            computer_use_dsh::computer_use_ask_each_call_set,
            #[cfg(target_os = "macos")]
            computer_use_dsh::computer_use_app_approvals_get,
            #[cfg(target_os = "macos")]
            computer_use_dsh::computer_use_app_approval_set,
            #[cfg(target_os = "macos")]
            computer_use_dsh::computer_use_app_approval_clear,
            #[cfg(target_os = "macos")]
            computer_use_hud::computer_use_hud_snapshot,
            app_icons::computer_use_app_icon,
        ])
        .setup(move |app| {
            // Windows cannot draw a window without WebView2, and this build has
            // no console to say so: ask before the builder returns an error
            // nobody can read.
            if let Err(message) = startup::require_webview2() {
                startup::fail("AGI Mizar 无法启动", &message);
                std::process::exit(1);
            }

            let background = std::env::args().any(|argument| argument == "--background");

            // The window first, the kernel second.
            //
            // It used to be the other way round, and every delay below the
            // window — a first disk scan, a blocked proxy, an engine that never
            // answers — looked identical from the outside: an icon that does
            // nothing, and no way to tell why. A window that says "starting"
            // costs a frame and turns that into a sentence. It is also what
            // makes a second launch land: the single-instance plugin can only
            // raise a window that exists, so a click during boot used to be
            // swallowed by a process that had nothing to raise.
            let window = match build_main_window(app, background) {
                Ok(window) => window,
                Err(error) => {
                    startup::fail(
                        "AGI Mizar 无法打开窗口",
                        &format!("窗口创建失败 / the window could not be created: {error}"),
                    );
                    std::process::exit(1);
                }
            };
            startup::note("window: created");

            #[cfg(target_os = "macos")]
            stash_sleep::install();

            // A tray icon that failed is a degraded app, not a dead one: the
            // window is the product, and it is already on screen. Taking the
            // launch down over it is what turned one broken shell API into
            // "the app does not start".
            if let Err(error) = tray::install(app.handle(), &window) {
                startup::note(&format!("tray: install failed — {error}"));
            }
            updates::watch(app.handle().clone());

            // The three process switches, as stored. Applied after the window
            // exists so the Dock icon is present for the first frame and then
            // removed, which is less jarring than a window with no Dock icon
            // that appears late.
            let settings = shell::current();
            if let Err(error) = shell::apply(app.handle(), &settings) {
                tracing::warn!("shell settings: {error}");
            }

            // Read the stored server choice before boot, so the tunnel target is
            // decided from the preference file rather than from a constant in
            // this binary. Boot reads the same file again; passing the value
            // makes that agreement explicit and keeps a hand-edited file from
            // being ignored until the window has drawn once.
            let server =
                agi_core::read_preferences(&agi_core::endpoint::default_preferences_path())
                    .map(|preferences| preferences.server)
                    .unwrap_or_default();
            // Official mode keeps the ladder this build has always had:
            // `AGI_RELAY_URL` first (a local relay, a test), then the unified
            // account origin. Self-hosted mode leaves `relay_url` to boot, which
            // dials the stored origin; boot still lets `AGI_RELAY_URL` win for a
            // development relay.
            let self_hosted = server.is_self_hosted();
            let relay_url = if self_hosted {
                None
            } else {
                Some(
                    std::env::var("AGI_RELAY_URL")
                        .ok()
                        .filter(|url| !url.trim().is_empty())
                        .unwrap_or_else(|| agi_core::account::OFFICIAL_ACCOUNT_URL.to_string()),
                )
            };
            let config = BootConfig {
                endpoint_file: None,
                // The hooks are how an approval reaches this window at all:
                // without them Claude Code runs tools unobserved. The installer
                // is additive, backed up and reversible, so the app installs
                // them by default and an operator who wants to manage the file
                // themselves passes `--no-install-claude-hooks`. Installed by the
                // guide, where the person can see it happen — a launch that
                // silently rewrites ~/.claude/settings.json is a surprise, not a
                // feature; `--install-claude-hooks` is the escape hatch for a
                // scripted setup.
                install_claude_hooks: std::env::args()
                    .any(|argument| argument == "--install-claude-hooks"),
                relay_url,
                relay_token: Some(
                    std::env::var("AGI_RELAY_TOKEN")
                        .ok()
                        .filter(|token| !token.trim().is_empty())
                        .unwrap_or_else(stable_relay_token),
                ),
                server: Some(server),
            };

            // The kernel's servers live on a Tokio runtime. The event loop below
            // blocks for the life of the window, so a runtime owned by this
            // closure's stack would be dropped the moment it returned — and
            // every server with it. Leaking it is the honest expression of
            // "this lives as long as the process".
            let runtime: &'static tokio::runtime::Runtime = Box::leak(Box::new(runtime));

            startup::watch_boot(20_000);
            startup::note("boot: starting the kernel");

            // The kernel does not get to decide whether a window exists. It runs
            // on its own thread; the event loop keeps drawing, keeps the tray
            // answering and keeps a second launch able to raise the window.
            let handle = app.handle().clone();
            std::thread::spawn(move || {
                let started = std::time::Instant::now();
                let booted = match runtime.block_on(boot(config)) {
                    Ok(booted) => booted,
                    Err(error) => {
                        startup::fail(
                            "AGI Mizar 的内核无法启动",
                            &format!(
                                "内核启动失败 / the kernel failed to start:\n{error:#}\n\n\
                                 端口被占用、目录不可写、代理或防火墙拒绝连接都可能造成这一行。\n\
                                 把这份日志发给开发者即可定位。"
                            ),
                        );
                        handle.exit(1);
                        return;
                    }
                };
                startup::note(&format!(
                    "boot: kernel up in {} ms at port {}",
                    started.elapsed().as_millis(),
                    booted.api_port
                ));
                startup::note(&format!(
                    "boot: pairing code {} ({})",
                    booted.pairing_code.display, booted.pairing_uri
                ));
                startup::boot_finished();

                #[cfg(target_os = "macos")]
                install_icon_provider(&booted.core, handle.clone());
                kernel::remember(booted.api_port, booted.api_token.clone());
                let core = Arc::clone(&booted.core);
                updates::attach_core(Arc::clone(&core));
                install_shell_bridge(&core, handle.clone());
                install_appearance_observer(&core, handle.clone());
                let url = booted.window_url();
                let _ = KERNEL.set(Arc::clone(&core));
                // The kernel lives as long as the process: dropping it when this
                // thread returns would take the servers down with it.
                Box::leak(Box::new(booted));

                let app = handle.clone();
                let _ = handle.run_on_main_thread(move || {
                    if let Err(error) = attach_kernel(&app, &url, &core) {
                        startup::fail(
                            "AGI Mizar 无法打开界面",
                            &format!(
                                "内核已启动，但窗口无法载入界面 / \
                                 the kernel is up but the window could not load it: {error}"
                            ),
                        );
                    }
                });
            });

            Ok(())
        });

    // A menu bar of File/Edit/View is the default on macOS, and it is not what
    // this window is: it has one screen for each agent and nothing to open.
    // macOS still needs an application menu for About and Quit — and for the
    // Edit items a web view does not provide by itself. Windows has no app menu;
    // its title bar is the system's, so there is nothing to build there.
    #[cfg(target_os = "macos")]
    let builder = builder
        .menu(|handle| {
            use tauri::menu::{MenuBuilder, MenuItemBuilder, SubmenuBuilder};
            // Closing is hiding here, so it gets a real menu item: the platform's
            // own ⌘W has nothing to close once the window's close button is
            // intercepted, and a shortcut that silently does nothing is worse
            // than no shortcut.
            let settings = MenuItemBuilder::with_id("settings", "Settings…")
                .accelerator("CmdOrCtrl+Comma")
                .build(handle)?;
            let close = MenuItemBuilder::with_id("close", "Close Window")
                .accelerator("CmdOrCtrl+W")
                .build(handle)?;
            // Quit is this app's own item rather than the platform's, because
            // the predefined one terminates the process without the event
            // loop's exit handler -- and that handler is where the mailbox gets
            // its last bundle. ⌘Q is how a quit actually happens, so it has to
            // reach the same place the tray's Quit does.
            let quit = MenuItemBuilder::with_id("quit", "Quit AGI Mizar")
                .accelerator("CmdOrCtrl+Q")
                .build(handle)?;
            let app = SubmenuBuilder::new(handle, "AGI Mizar")
                .about(None)
                .separator()
                .item(&settings)
                .separator()
                .item(&close)
                .separator()
                .item(&quit)
                .build()?;
            // The window is a web view, so ⌘C/⌘V are the Edit menu's items,
            // not the platform's: without this submenu paste into the login
            // code field does nothing at all.
            let edit = SubmenuBuilder::new(handle, "Edit")
                .undo()
                .redo()
                .separator()
                .cut()
                .copy()
                .paste()
                .select_all()
                .build()?;
            MenuBuilder::new(handle).items(&[&app, &edit]).build()
        })
        .on_menu_event(|app, event| {
            use tauri::Manager;
            match event.id().as_ref() {
                "settings" => {
                    let _ = settings_window::open(app, None);
                }
                "close" => {
                    if settings_window::close_if_focused(app) {
                        return;
                    }
                    if let Some(window) = app.get_webview_window(settings_window::LABEL) {
                        if window.is_focused().unwrap_or(false) {
                            let _ = window.close();
                            return;
                        }
                    }
                    if let Some(window) = app.get_webview_window("main") {
                        let _ = window.hide();
                    }
                }
                _ => {}
            }
            if event.id().as_ref() == "quit" {
                // Same door as the tray's Quit: `exit` raises `ExitRequested`,
                // which is what flushes the mailbox before the tunnel goes.
                app.exit(0);
            }
        });

    let app = match builder.build(tauri::generate_context!()) {
        Ok(app) => app,
        Err(error) => {
            // Not `expect`: a GUI build unwinds into a console nobody has, and
            // the person is left with an icon that did nothing — the exact
            // report this whole module exists to replace.
            startup::fail(
                "AGI Mizar 无法启动",
                &format!("应用初始化失败 / the app could not start: {error}"),
            );
            std::process::exit(1);
        }
    };

    app.run(move |_app, event| {
        // `kill_on_drop` does not run when the process exits, so a quit has
        // to stop the model runner explicitly or it stays resident with a
        // gigabyte of weights loaded.
        if let tauri::RunEvent::ExitRequested { .. } = event {
            settings_window::close(_app);
            // The quit animation is drawn from the icon the app last set.
            // Repaint it for the theme we actually have before the process
            // goes away, so leaving does not flash the other tile.
            #[cfg(target_os = "macos")]
            {
                if let Some(core) = KERNEL.get() {
                    dock_icon::follow(&core.theme());
                }
            }
            tauri::async_runtime::block_on(async {
                #[cfg(target_os = "macos")]
                computer_use_dsh::shutdown_on_exit().await;
                // Best-effort: the mailbox gets one last bundle out before the
                // tunnel goes away. A failure here is not worth delaying exit.
                agi_mizar::stash::flush_all_on_exit().await;
                if let Some(core) = KERNEL.get() {
                    core.models().shutdown().await;
                }
            });
            // The endpoint files name the port other processes should dial.
            // Leaving them behind points the Claude hooks and the DSH plugin
            // at a port this process no longer listens on.
            agi_core::endpoint::remove_endpoint_file(&agi_core::endpoint::default_endpoint_path());
            agi_core::endpoint::remove_hook_file(&agi_core::endpoint::default_hook_path());
            agi_core::endpoint::remove_tool_file(&agi_core::endpoint::default_tool_path());
        }
    });
}

// Compile-time, not a test: these are constants, and a test that asserts on
// constants is a clippy error (assertions_on_constants). A bad edit should fail
// the build instead.
const _: () = assert!(WINDOW_MIN_WIDTH.is_finite() && WINDOW_MIN_WIDTH > 0.0);
const _: () = assert!(WINDOW_MIN_HEIGHT.is_finite() && WINDOW_MIN_HEIGHT > 0.0);
const _: () = assert!(WINDOW_MIN_HEIGHT < WINDOW_DEFAULT_HEIGHT);
const _: () = assert!(WINDOW_MIN_WIDTH < WINDOW_DEFAULT_WIDTH);
