//! The seam between the app and the platform it runs on.
//!
//! Everything in this crate answers a question whose right answer differs on
//! macOS and Windows: where "home" is, what counts as an executable, how a
//! `.cmd` shim has to be launched, which registry key holds the machine model,
//! and how to open a URL in the browser. Callers stay platform-free; when a new
//! platform appears, this is the file that grows a branch.
//!
//! The rules are deliberately explicit rather than clever: a wrong `home()`
//! writes the relay token into the install directory, a wrong `which()` reports
//! a CLI that is installed as "not found", and a wrong `command()` turns every
//! prompt into `os error 193`.

use std::path::{Path, PathBuf};

mod gateway;
#[cfg(windows)]
pub use gateway::default_ipv4_gateway;

/// `macos`, `windows` or `linux` — the spelling the window shows and the relay
/// records.
pub fn platform() -> &'static str {
    std::env::consts::OS
}

/// The user's home directory.
///
/// Windows sets `USERPROFILE`, not `HOME`; a process launched from Explorer sees
/// no `HOME` at all. A Finder-launched Mac app sees `HOME`, never
/// `USERPROFILE`. Reading both in platform order is what keeps the endpoint,
/// model, account and shell files in the same place on both.
pub fn home() -> PathBuf {
    #[cfg(windows)]
    if let Some(profile) = std::env::var_os("USERPROFILE") {
        if !profile.is_empty() {
            return PathBuf::from(profile);
        }
    }
    for key in ["HOME", "USERPROFILE"] {
        if let Some(value) = std::env::var_os(key) {
            if !value.is_empty() {
                return PathBuf::from(value);
            }
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

/// The app's private directory, beside the endpoint and the device roster.
///
/// `MIZAR_DATA_DIR` moves all of it, which is how a test or a portable install
/// keeps the machine's real `~/.agi-mizar` untouched. The daemon and the models
/// directory already honoured it; the endpoint files are the same data and must
/// follow the same switch or a test launch leaves a live token in the real
/// profile.
pub fn data_dir() -> PathBuf {
    if let Some(directory) = std::env::var_os("MIZAR_DATA_DIR") {
        if !directory.is_empty() {
            return PathBuf::from(directory);
        }
    }
    home().join(".agi-mizar")
}

/// Where DSH keeps its profiles: `$DSH_HOME`, or `~/.dsh`.
///
/// `DSH_HOME` wins because tests and a portable install use it to keep the real
/// profile untouched. Otherwise the platform home is used: on Windows that is
/// `USERPROFILE`, which a GUI-launched process always has, while `HOME` is
/// normally unset there — resolving `.dsh` from a missing `HOME` is what used
/// to make the remote-agent installer fail when the app was started from
/// Explorer or the Start Menu.
pub fn dsh_home() -> PathBuf {
    if let Some(directory) = std::env::var_os("DSH_HOME") {
        if !directory.is_empty() {
            return PathBuf::from(directory);
        }
    }
    home().join(".dsh")
}

/// Where Claude Code keeps its configuration: `$CLAUDE_CONFIG_DIR`, or
/// `~/.claude`.
///
/// The override is Claude Code's own, so a user who moved their home keeps
/// working — and an installer that ignored it would write a skill nobody reads.
pub fn claude_home() -> PathBuf {
    if let Some(directory) = std::env::var_os("CLAUDE_CONFIG_DIR") {
        if !directory.is_empty() {
            return PathBuf::from(directory);
        }
    }
    home().join(".claude")
}

/// Claude Code's user config file, which holds `mcpServers`.
///
/// Beside the directory rather than inside it: `~/.claude/settings.json` is the
/// hooks file, and MCP servers are registered in `~/.claude.json`.
pub fn claude_config() -> PathBuf {
    match std::env::var_os("CLAUDE_CONFIG_DIR") {
        Some(directory) if !directory.is_empty() => PathBuf::from(directory).join(".claude.json"),
        _ => home().join(".claude.json"),
    }
}

/// Where Codex keeps its configuration: `$CODEX_HOME`, or `~/.codex`.
pub fn codex_home() -> PathBuf {
    if let Some(directory) = std::env::var_os("CODEX_HOME") {
        if !directory.is_empty() {
            return PathBuf::from(directory);
        }
    }
    home().join(".codex")
}

/// Where OpenCode keeps its user configuration and skills.
///
/// OpenCode follows the XDG config directory; the global `opencode.json` and
/// `skills/` we care about live there. On Windows the desktop app still writes
/// the same user config, so `~/.config/opencode` is the fallback.
pub fn opencode_home() -> PathBuf {
    if let Some(directory) = std::env::var_os("OPENCODE_CONFIG_DIR") {
        if !directory.is_empty() {
            return PathBuf::from(directory);
        }
    }
    if let Some(directory) = std::env::var_os("XDG_CONFIG_HOME") {
        if !directory.is_empty() {
            return PathBuf::from(directory).join("opencode");
        }
    }
    home().join(".config/opencode")
}

/// Where the Grok CLI keeps sessions, skills and its own config.
///
/// `GROK_HOME` is the same override the CLI reads. The default install is
/// `~/.grok`, and `skills/` sits directly under that directory.
pub fn grok_home() -> PathBuf {
    if let Some(directory) = std::env::var_os("GROK_HOME") {
        if !directory.is_empty() {
            return PathBuf::from(directory);
        }
    }
    home().join(".grok")
}

/// Where Antigravity CLI keeps its sessions and its own state.
///
/// `AGI_AGY_HOME` overrides the default CLI home the same way the CLI's own
/// environment does.
pub fn antigravity_cli_home() -> PathBuf {
    if let Some(directory) = std::env::var_os("AGI_AGY_HOME") {
        if !directory.is_empty() {
            return PathBuf::from(directory);
        }
    }
    home().join(".gemini/antigravity-cli")
}

/// Where Antigravity keeps global skills and its user config.
///
/// Antigravity global skills live under `~/.gemini/config/skills/`.
pub fn antigravity_skills_home() -> PathBuf {
    if let Some(directory) = std::env::var_os("AGI_AGY_CONFIG_HOME") {
        if !directory.is_empty() {
            return PathBuf::from(directory);
        }
    }
    home().join(".gemini/config")
}

/// Where the Antigravity Desktop App keeps its conversation databases.
///
/// `AGI_AGY_APP_HOME` overrides the default app home, which keeps tests and
/// portable installs away from the real `~/.gemini/antigravity` directory.
pub fn antigravity_app_home() -> PathBuf {
    if let Some(directory) = std::env::var_os("AGI_AGY_APP_HOME") {
        if !directory.is_empty() {
            return PathBuf::from(directory);
        }
    }
    home().join(".gemini/antigravity")
}

/// The isolated `--gemini-dir` used when the CLI mirrors the desktop App.
///
/// `AGI_AGY_MIRROR_DIR` overrides the default location under the app's data
/// directory. The CLI's own state lives in `<mirror>/antigravity-cli` so it
/// never touches the App's v3 conversation database or the legacy
/// `~/.gemini/antigravity-cli` sessions.
pub fn antigravity_mirror_gemini_dir() -> PathBuf {
    if let Some(directory) = std::env::var_os("AGI_AGY_MIRROR_DIR") {
        if !directory.is_empty() {
            return PathBuf::from(directory);
        }
    }
    data_dir().join("antigravity-mirror")
}

/// The machine's name, as a person would recognise it.
pub fn host_name() -> String {
    #[cfg(windows)]
    if let Some(name) = std::env::var_os("COMPUTERNAME") {
        let name = name.to_string_lossy().trim().to_string();
        if !name.is_empty() {
            return name;
        }
    }
    let mut command = std_command("hostname");
    if let Ok(output) = command.output() {
        if let Ok(text) = String::from_utf8(output.stdout) {
            let text = text.trim().to_string();
            if !text.is_empty() {
                return text;
            }
        }
    }
    "this computer".to_string()
}

/// The model the relay and the phone show for this computer.
///
/// A Mac says "Mac" because that is what its users call it. A Windows PC has no
/// equally short name, so the BIOS product name is read where it exists and
/// "PC" is the honest fallback.
pub fn machine_model() -> String {
    #[cfg(windows)]
    {
        windows_model().unwrap_or_else(|| "PC".to_string())
    }
    #[cfg(target_os = "macos")]
    {
        "Mac".to_string()
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        "PC".to_string()
    }
}

#[cfg(windows)]
fn windows_model() -> Option<String> {
    use winreg::enums::HKEY_LOCAL_MACHINE;
    use winreg::RegKey;

    let key = RegKey::predef(HKEY_LOCAL_MACHINE)
        .open_subkey(r"HARDWARE\DESCRIPTION\System\BIOS")
        .ok()?;
    let value: String = key.get_value("SystemProductName").ok()?;
    let value = value.trim().to_string();
    if value.is_empty() || value.eq_ignore_ascii_case("System Product Name") {
        return None;
    }
    Some(value)
}

/// Find an executable the way a shell would.
///
/// On Windows that means trying `PATHEXT` (`.EXE`, `.CMD`, `.BAT`, …) after the
/// bare name: npm installs `claude` as a *shell shim* named `claude.cmd` plus an
/// extension-less `claude` script, and an `is_file()` check on the bare name
/// finds the script, which cannot be spawned. The Unix branch keeps the old
/// behaviour (bare name in every `PATH` directory, plus the user-local prefixes
/// a Finder-launched app does not inherit).
pub fn which(binary: &str) -> Option<PathBuf> {
    if binary.trim().is_empty() {
        return None;
    }
    let candidate = PathBuf::from(binary);
    if candidate.is_absolute() || binary.contains('/') || binary.contains('\\') {
        return resolve_path(&candidate);
    }

    let mut directories: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).collect())
        .unwrap_or_default();
    extend_search_path(&mut directories);
    for directory in directories {
        if let Some(found) = resolve_in(&directory, binary) {
            return Some(found);
        }
    }
    None
}

/// Directories a GUI-launched process does not inherit from its shell.
fn extend_search_path(directories: &mut Vec<PathBuf>) {
    let home = home();
    #[cfg(windows)]
    {
        if let Some(appdata) = std::env::var_os("APPDATA") {
            directories.push(PathBuf::from(appdata).join("npm"));
        }
        directories.push(home.join(".local/bin"));
        directories.push(home.join("bin"));
    }
    #[cfg(not(windows))]
    {
        directories.push(home.join(".local/bin"));
        directories.push(home.join(".local/node_modules/.bin"));
        directories.push(home.join(".npm-global/bin"));
        directories.push(home.join("bin"));
    }
}

/// Check a path that the caller already spelled out (an absolute path, or one
/// with a separator in it).
fn resolve_path(candidate: &Path) -> Option<PathBuf> {
    if candidate.is_file() {
        return Some(candidate.to_path_buf());
    }
    #[cfg(windows)]
    {
        // `C:\...\claude` may mean `claude.exe` or `claude.cmd`.
        if candidate.extension().is_none() {
            for extension in pathext() {
                let mut path = candidate.as_os_str().to_os_string();
                path.push(&extension);
                let path = PathBuf::from(path);
                if path.is_file() {
                    return Some(path);
                }
            }
        }
    }
    None
}

/// Look one program up in one directory.
fn resolve_in(directory: &Path, name: &str) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let spelled_with_extension = Path::new(name).extension().is_some();
        if spelled_with_extension {
            let path = directory.join(name);
            return path.is_file().then_some(path);
        }
        for extension in pathext() {
            let path = directory.join(format!("{name}{extension}"));
            if path.is_file() {
                return Some(path);
            }
        }
        None
    }
    #[cfg(not(windows))]
    {
        let path = directory.join(name);
        path.is_file().then_some(path)
    }
}

/// `PATHEXT`, in the order Windows tries it.
#[cfg(windows)]
fn pathext() -> Vec<String> {
    let mut extensions: Vec<String> = std::env::var("PATHEXT")
        .ok()
        .map(|value| {
            value
                .split(';')
                .map(|extension| extension.trim().to_ascii_lowercase())
                .filter(|extension| extension.starts_with('.') && extension.len() > 1)
                .collect()
        })
        .unwrap_or_default();
    if extensions.is_empty() {
        extensions = [".com", ".exe", ".bat", ".cmd"]
            .iter()
            .map(|extension| extension.to_string())
            .collect();
    }
    // npm puts `.cmd` before any extension-less shim; keep the usual order but
    // make sure the launchable kinds are present.
    for required in [".cmd", ".bat", ".exe"] {
        if !extensions.iter().any(|extension| extension == required) {
            extensions.push(required.to_string());
        }
    }
    extensions
}

/// The flag that keeps a console child from opening its own window.
///
/// The app is a Windows-subsystem binary: it has no console of its own, so every
/// console child it starts gets a brand new console window. That is a black
/// rectangle flashing over whatever the person is doing — once per prompt for
/// `codex`, once for `claude`, once for the judge's `llama-server`, and once for
/// the remote-agent installer during onboarding. `CREATE_NO_WINDOW` is the
/// documented way to say "run it, but do not give it a window"; macOS never
/// needed it because a child without a tty simply has no window.
#[cfg(windows)]
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// A `std::process::Command` that cannot open a console window on Windows.
///
/// Use this for the short-lived helpers whose output is captured (`hostname`,
/// `tasklist`, `taskkill`, `agi-remote`): they draw nothing, and a window for
/// them is pure noise.
pub fn std_command(program: impl AsRef<std::ffi::OsStr>) -> std::process::Command {
    #[allow(unused_mut)]
    let mut command = std::process::Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

/// Build a command for an executable found by [`which`].
///
/// A `.cmd`/`.bat` is not a Win32 executable: `CreateProcess` refuses it with
/// `os error 193`, so it has to go through `cmd /C`. The engines hand their
/// arguments (all short tokens; prompts travel on stdin) to the returned
/// command, which is why this returns a preconfigured [`Command`] rather than a
/// boolean.
///
/// The command is also created without a console window on Windows: the engines
/// are console programs, and their output already travels over pipes.
pub fn command(binary: &Path) -> tokio::process::Command {
    #[cfg(windows)]
    {
        let extension = binary
            .extension()
            .and_then(|extension| extension.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let mut command = if extension == "cmd" || extension == "bat" {
            let mut command = tokio::process::Command::new("cmd");
            command.arg("/C").arg(binary);
            command
        } else if extension == "ps1" {
            let mut command = tokio::process::Command::new("powershell");
            command
                .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
                .arg(binary);
            command
        } else {
            tokio::process::Command::new(binary)
        };
        // `creation_flags` is inherent on tokio's `Command` on Windows, so no
        // `std::os::windows::process::CommandExt` import is needed here.
        command.creation_flags(CREATE_NO_WINDOW);
        command
    }
    #[cfg(not(windows))]
    {
        tokio::process::Command::new(binary)
    }
}

/// Open an `https://` URL in the user's browser.
pub fn open_url(url: &str) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(url)
            .spawn()
            .map(|_| ())
    }
    #[cfg(windows)]
    {
        use std::ffi::OsStr;
        use std::os::windows::ffi::OsStrExt;

        use windows_sys::Win32::UI::Shell::ShellExecuteW;
        use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

        fn wide(value: &OsStr) -> Vec<u16> {
            value.encode_wide().chain(std::iter::once(0)).collect()
        }

        // ShellExecuteW instead of `cmd /C start`. cmd.exe parses the command
        // line a second time, so the `&` in every OAuth authorize URL (GitHub,
        // Apple: client_id, redirect_uri, response_type, ...) split the URL at
        // the first parameter: the browser opened a truncated authorize URL and
        // Apple answered "invalid_request: Invalid response type". ShellExecute
        // receives the URL as data, not as a command line, so no escaping is
        // involved.
        let operation = wide(OsStr::new("open"));
        let file = wide(OsStr::new(url));
        // SAFETY: both strings are NUL-terminated UTF-16 owned by this frame,
        // and the null HWND is the documented "no parent window" value. The
        // call only launches a URL handler; it does not retain the pointers.
        let result = unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                operation.as_ptr(),
                file.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            )
        };
        // ShellExecute returns a value cast to HINSTANCE; anything <= 32 is an
        // error code (0 = out of memory, 2 = file not found, 5 = access denied,
        // ...). See the ShellExecuteW documentation.
        if result as isize <= 32 {
            return Err(std::io::Error::other(format!(
                "ShellExecuteW could not open the URL (code {})",
                result as isize
            )));
        }
        Ok(())
    }
    #[cfg(all(not(target_os = "macos"), not(windows)))]
    {
        std::process::Command::new("xdg-open")
            .arg(url)
            .spawn()
            .map(|_| ())
    }
}

/// Resolve every symbolic link and `..` in a path, without the `\\?\` prefix
/// that `std::fs::canonicalize` adds on Windows.
pub fn canonicalize(path: &Path) -> std::io::Result<PathBuf> {
    #[cfg(windows)]
    {
        dunce::canonicalize(path)
    }
    #[cfg(not(windows))]
    {
        std::fs::canonicalize(path)
    }
}

/// Whether `candidate` is `root` or lives underneath it.
///
/// Windows paths compare case-insensitively; a session's working directory
/// recorded as `C:\Project` must not become "outside" because the tool said
/// `c:\project`.
pub fn path_is_under(root: &Path, candidate: &Path) -> bool {
    #[cfg(windows)]
    {
        let root = normalize_components(root);
        let candidate = normalize_components(candidate);
        candidate.len() >= root.len()
            && root
                .iter()
                .zip(candidate.iter())
                .all(|(left, right)| left.eq_ignore_ascii_case(right))
    }
    #[cfg(not(windows))]
    {
        candidate.starts_with(root)
    }
}

#[cfg(windows)]
fn normalize_components(path: &Path) -> Vec<String> {
    path.components()
        .map(|component| component.as_os_str().to_string_lossy().to_string())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn home_is_never_empty() {
        assert!(!home().as_os_str().is_empty());
    }

    #[test]
    fn platform_is_a_known_spelling() {
        assert!(["macos", "windows", "linux"].contains(&platform()));
    }

    #[test]
    fn machine_model_is_never_blank() {
        assert!(!machine_model().trim().is_empty());
    }

    #[test]
    fn path_is_under_accepts_the_root_itself() {
        let root = home();
        assert!(path_is_under(&root, &root));
    }

    #[test]
    fn a_sibling_prefix_is_not_under_the_root() {
        let root = Path::new("/tmp/agi-mizar");
        assert!(!path_is_under(root, Path::new("/tmp/agi-mizar-other/file")));
    }

    #[test]
    fn canonicalize_keeps_paths_plain() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested");
        std::fs::create_dir(&path).unwrap();
        let canonical = canonicalize(&path).unwrap();
        #[cfg(windows)]
        assert!(!canonical.to_string_lossy().starts_with(r"\\?\"));
        #[cfg(not(windows))]
        assert!(canonical.is_absolute());
    }

    /// A `.cmd` is a shell script, not a Win32 image: the wrapper has to route it
    /// through `cmd /C` or every engine dies with `os error 193`.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_cmd_shim_is_launched_through_the_command_interpreter() {
        let dir = tempfile::tempdir().unwrap();
        let shim = dir.path().join("shim.cmd");
        std::fs::write(&shim, "@echo off\r\necho hello %1\r\n").unwrap();
        let output = command(&shim)
            .arg("world")
            .output()
            .await
            .expect("the shim runs");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains("hello world"), "stdout was {stdout:?}");
    }

    /// `which` must prefer the launchable `.cmd` shim over the extension-less
    /// npm shim, which `CreateProcess` cannot run.
    #[cfg(windows)]
    #[test]
    fn which_finds_the_launchable_shim() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("npx-probe"), "#!/bin/sh\n").unwrap();
        std::fs::write(dir.path().join("npx-probe.cmd"), "@echo off\r\n").unwrap();
        let path = dir.path().to_path_buf();
        let found = path.join("npx-probe.cmd");
        // Exercise the same resolver the public function uses for one directory.
        assert_eq!(resolve_in(&path, "npx-probe"), Some(found));
    }

    /// The hidden helper still runs and still reports what it printed: the flag
    /// removes the console window, not the pipes.
    #[cfg(windows)]
    #[test]
    fn a_std_command_still_reports_the_output_it_captured() {
        let output = std_command("cmd")
            .args(["/C", "echo", "hidden"])
            .output()
            .expect("cmd runs");
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "hidden");
    }
}
