//! The Claude desktop app's local Code tab.
//!
//! Claude Desktop's Code tab is not a second conversation store: it runs the
//! bundled Claude Code CLI against the same `~/.claude` directory. The only
//! desktop-specific fact is the session metadata it keeps beside its own
//! profile (`local_*.json`), which gives a nicer title and tells the window that
//! this transcript came from the GUI rather than a terminal.
//!
//! The file is a private app format. A missing or unreadable file is an answer,
//! not an error: the transcript is still readable without it, and an app update
//! that moves the file must only lose the badge, never the session.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use serde_json::Value;

/// One `local_*.json` row.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopSession {
    /// Claude Desktop's own id.
    #[serde(default)]
    pub session_id: String,
    /// The id of the transcript the bundled Claude Code CLI wrote.
    #[serde(default)]
    pub cli_session_id: String,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub completed_turns: u32,
    #[serde(default)]
    pub last_activity_at: i64,
    #[serde(default)]
    pub is_archived: bool,
}

/// One live Claude process record from `~/.claude/sessions/<pid>.json`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveSessionRecord {
    pub pid: u32,
    pub session_id: String,
    #[serde(default)]
    pub host_session_id: Option<String>,
    #[serde(default)]
    pub entrypoint: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub updated_at: i64,
}

/// Whether Claude Desktop currently has a live process attached to a session.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DesktopLiveState {
    pub attached_pid: Option<u32>,
    pub running: bool,
}

/// What a CLI/engine action wants written into the desktop sidebar card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopCardSync {
    pub cli_session_id: String,
    pub cwd: String,
    pub title: Option<String>,
    pub model: Option<String>,
    pub last_activity_at: i64,
    pub last_assistant_uuid: Option<String>,
    pub is_archived: Option<bool>,
}

/// Where the card was written, and whether it was newly created.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopCardSyncOutcome {
    pub path: PathBuf,
    pub created: bool,
}

/// The app-data directories a Claude desktop install keeps its profile in.
///
/// The directory is deliberately not hard-coded to `Claude-3p`: normal Claude
/// installs use `Claude`, and a 3p deployment uses `Claude-3p`. Scanning both is
/// cheap and means the app works after either install path.
///
/// Where that directory lives is the platform's convention, not this app's
/// choice: Claude Desktop is an Electron app, so its profile sits in
/// `~/Library/Application Support` on macOS and in `%APPDATA%` on Windows. A
/// Windows port that kept the macOS spelling could never find a session — the
/// path does not exist there — and the Code tab's rows would silently lose their
/// desktop titles and the "Claude 桌面" source badge.
fn app_support_dirs() -> Vec<PathBuf> {
    let home = agi_platform::home();
    #[cfg(target_os = "macos")]
    let bases = [home.join("Library/Application Support")];
    #[cfg(windows)]
    let bases = [std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join("AppData").join("Roaming"))];
    // Linux has no product here, but the same two spellings are what an Electron
    // build would use, and guessing them costs one `read_dir` that finds nothing.
    #[cfg(not(any(target_os = "macos", windows)))]
    let bases = [std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".config"))];

    let mut dirs = Vec::new();
    for base in bases {
        dirs.push(base.join("Claude-3p"));
        dirs.push(base.join("Claude"));
    }
    dirs
}

/// Every root that may hold `claude-code-sessions/<org>/<account>/local_*.json`.
pub fn session_roots() -> Vec<PathBuf> {
    app_support_dirs()
        .into_iter()
        .map(|dir| dir.join("claude-code-sessions"))
        .collect()
}

/// Whether a process id is alive.
///
/// Unix uses `kill -0`, which checks liveness without depending on a signal
/// handler or extra crate. Windows uses `tasklist`; an unknown platform stays
/// conservative and reports dead.
pub fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        let Ok(status) = agi_platform::std_command("kill")
            .args(["-0", &pid.to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
        else {
            return false;
        };
        status.success()
    }
    #[cfg(windows)]
    {
        let output = agi_platform::std_command("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
            .output();
        matches!(
            output,
            Ok(output)
                if output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains(&pid.to_string())
        )
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        false
    }
}

/// Read `~/.claude/sessions/*.json` (skipping every non-`.json` file, such as
/// `*.key`), and report the live Claude Desktop process for every session in
/// one scan, checking each PID's liveness at most once.
pub fn live_desktop_states(sessions_dir: &Path) -> HashMap<String, DesktopLiveState> {
    let mut states: HashMap<String, DesktopLiveState> = HashMap::new();
    let mut alive_cache: HashMap<u32, bool> = HashMap::new();
    let Ok(entries) = std::fs::read_dir(sessions_dir) else {
        return states;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.ends_with(".json") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(record) = serde_json::from_str::<LiveSessionRecord>(&text) else {
            continue;
        };
        if record.session_id.trim().is_empty() {
            continue;
        }
        if !record
            .entrypoint
            .as_deref()
            .unwrap_or("")
            .starts_with("claude-desktop")
        {
            continue;
        }
        let alive = *alive_cache
            .entry(record.pid)
            .or_insert_with(|| is_pid_alive(record.pid));
        if !alive {
            continue;
        }
        let state = states.entry(record.session_id).or_default();
        if state.attached_pid.is_none() {
            state.attached_pid = Some(record.pid);
        }
        if record.status.as_deref() != Some("idle") {
            state.running = true;
        }
    }
    states
}

/// Read `~/.claude/sessions/*.json` (skipping every non-`.json` file, such as
/// `*.key`), and report the live Claude Desktop process for one transcript.
pub fn live_desktop_state(sessions_dir: &Path, cli_session_id: &str) -> DesktopLiveState {
    let mut state = DesktopLiveState::default();
    let Ok(entries) = std::fs::read_dir(sessions_dir) else {
        return state;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.ends_with(".json") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(record) = serde_json::from_str::<LiveSessionRecord>(&text) else {
            continue;
        };
        if record.session_id != cli_session_id {
            continue;
        }
        if !record
            .entrypoint
            .as_deref()
            .unwrap_or("")
            .starts_with("claude-desktop")
        {
            continue;
        }
        if !is_pid_alive(record.pid) {
            continue;
        }
        if state.attached_pid.is_none() {
            state.attached_pid = Some(record.pid);
        }
        if record.status.as_deref() != Some("idle") {
            state.running = true;
        }
    }
    state
}

fn is_local_card(name: &str) -> bool {
    name.starts_with("local_") && name.ends_with(".json")
}

fn newest_mtime(dir: &Path) -> SystemTime {
    let mut newest = std::fs::metadata(dir)
        .and_then(|metadata| metadata.modified())
        .unwrap_or(UNIX_EPOCH);
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            if let Ok(modified) = entry.metadata().and_then(|metadata| metadata.modified()) {
                if modified > newest {
                    newest = modified;
                }
            }
        }
    }
    newest
}

/// The account directory a new local card belongs in.
///
/// Scans `<root>/<org>/<account>/` and picks the most recently modified
/// account that already holds a local card or a profile-origin marker.
pub fn find_target_account_dir(roots: &[PathBuf]) -> Option<PathBuf> {
    let mut best: Option<(SystemTime, PathBuf)> = None;
    for root in roots {
        let Ok(orgs) = std::fs::read_dir(root) else {
            continue;
        };
        for org in orgs.flatten() {
            let org_dir = org.path();
            if !org_dir.is_dir() {
                continue;
            }
            let Ok(accounts) = std::fs::read_dir(&org_dir) else {
                continue;
            };
            for account in accounts.flatten() {
                let account_dir = account.path();
                if !account_dir.is_dir() {
                    continue;
                }
                let account_name = account.file_name().to_string_lossy().to_string();
                let has_card = std::fs::read_dir(&account_dir)
                    .map(|entries| {
                        entries
                            .flatten()
                            .any(|entry| is_local_card(&entry.file_name().to_string_lossy()))
                    })
                    .unwrap_or(false);
                let profile_origin = account_dir
                    .join(format!("{account_name}.profile-origin.json"))
                    .is_file()
                    || org_dir
                        .join(format!("{account_name}.profile-origin.json"))
                        .is_file();
                if !has_card && !profile_origin {
                    continue;
                }
                let modified = newest_mtime(&account_dir);
                if best.as_ref().is_none_or(|(at, _)| modified > *at) {
                    best = Some((modified, account_dir));
                }
            }
        }
    }
    best.map(|(_, path)| path)
}

/// Find an existing `local_*.json` card by its `cliSessionId`.
pub fn find_existing_card_path(roots: &[PathBuf], cli_session_id: &str) -> Option<PathBuf> {
    for root in roots {
        let Ok(orgs) = std::fs::read_dir(root) else {
            continue;
        };
        for org in orgs.flatten() {
            let org_dir = org.path();
            if !org_dir.is_dir() {
                continue;
            }
            let Ok(accounts) = std::fs::read_dir(&org_dir) else {
                continue;
            };
            for account in accounts.flatten() {
                let account_dir = account.path();
                if !account_dir.is_dir() {
                    continue;
                }
                let Ok(files) = std::fs::read_dir(&account_dir) else {
                    continue;
                };
                for file in files.flatten() {
                    let path = file.path();
                    if !is_local_card(&file.file_name().to_string_lossy()) {
                        continue;
                    }
                    let Ok(text) = std::fs::read_to_string(&path) else {
                        continue;
                    };
                    let Ok(value) = serde_json::from_str::<Value>(&text) else {
                        continue;
                    };
                    if value.get("cliSessionId").and_then(Value::as_str) == Some(cli_session_id) {
                        return Some(path);
                    }
                }
            }
        }
    }
    None
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0)
}

fn is_temporary_cwd(cwd: &str) -> bool {
    let trimmed = cwd.trim_end_matches(['/', '\\']);
    matches!(trimmed, "/tmp" | "/private/tmp")
        || cwd.starts_with("/tmp/")
        || cwd.starts_with("/private/tmp/")
}

fn write_json_atomic(path: &Path, value: &Value) -> Result<(), String> {
    let dir = path
        .parent()
        .ok_or_else(|| "desktop card path has no parent".to_string())?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("card.json");
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let temp = dir.join(format!(
        ".{file_name}.{}.{}.tmp",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let bytes = serde_json::to_vec_pretty(value)
        .map_err(|error| format!("could not encode desktop card: {error}"))?;
    if let Err(error) = std::fs::write(&temp, bytes) {
        let _ = std::fs::remove_file(&temp);
        return Err(format!("could not write desktop card: {error}"));
    }
    match std::fs::rename(&temp, path) {
        Ok(()) => Ok(()),
        Err(error) => {
            #[cfg(windows)]
            {
                let _ = std::fs::remove_file(path);
                if std::fs::rename(&temp, path).is_ok() {
                    return Ok(());
                }
            }
            let _ = std::fs::remove_file(&temp);
            Err(format!("could not replace desktop card: {error}"))
        }
    }
}

/// Create or update one Claude Desktop sidebar card.
///
/// An existing card is updated in place while preserving every unknown field
/// the app owns. A missing card is only created when Claude Desktop has an
/// initialized account directory and the working directory is not temporary.
pub fn sync_session_card(
    roots: &[PathBuf],
    update: &DesktopCardSync,
) -> Result<DesktopCardSyncOutcome, String> {
    if let Some(path) = find_existing_card_path(roots, &update.cli_session_id) {
        let text = std::fs::read_to_string(&path)
            .map_err(|error| format!("could not read desktop card: {error}"))?;
        let parsed: Value = serde_json::from_str(&text)
            .map_err(|error| format!("could not parse desktop card: {error}"))?;
        let Value::Object(mut map) = parsed else {
            return Err("desktop card is not a JSON object".to_string());
        };
        let existing_at = map
            .get("lastActivityAt")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if update.last_activity_at > existing_at {
            map.insert("lastActivityAt".to_string(), Value::from(update.last_activity_at));
        }
        if let Some(uuid) = &update.last_assistant_uuid {
            map.insert("lastAssistantUuid".to_string(), Value::from(uuid.clone()));
        }
        if let Some(title) = &update.title {
            map.insert("title".to_string(), Value::from(title.clone()));
        }
        if let Some(is_archived) = update.is_archived {
            map.insert("isArchived".to_string(), Value::Bool(is_archived));
        }
        write_json_atomic(&path, &Value::Object(map))?;
        return Ok(DesktopCardSyncOutcome {
            path,
            created: false,
        });
    }

    let Some(account_dir) = find_target_account_dir(roots) else {
        return Err("Claude Desktop has no initialized account directory".to_string());
    };
    let cwd = update.cwd.trim();
    if cwd.is_empty() || is_temporary_cwd(cwd) {
        return Err("refusing to create a desktop card for an empty or temporary cwd".to_string());
    }
    let cli_session_id = update.cli_session_id.trim();
    if cli_session_id.is_empty()
        || cli_session_id.contains('/')
        || cli_session_id.contains('\\')
    {
        return Err("invalid Claude session id for a desktop card".to_string());
    }
    let now = now_ms();
    let model = update
        .model
        .as_deref()
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .unwrap_or("claude-sonnet-4");
    let title = update
        .title
        .as_deref()
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .unwrap_or("Claude Code");
    let last_activity_at = if update.last_activity_at > 0 {
        update.last_activity_at
    } else {
        now
    };
    let card = serde_json::json!({
        "sessionId": format!("local_{cli_session_id}"),
        "cliSessionId": cli_session_id,
        "cwd": cwd,
        "originCwd": cwd,
        "createdAt": now,
        "lastActivityAt": last_activity_at,
        "model": model,
        "isArchived": update.is_archived.unwrap_or(false),
        "title": title,
        "permissionMode": "default",
        "interruptedAwaitingPerson": null,
        "indexedAt": now,
        "steeredByRemoteClient": null,
        "alwaysAllowedReasons": [],
        "sessionPermissionUpdates": [],
        "fromCliTranscript": true
    });
    let path = account_dir.join(format!("local_{cli_session_id}.json"));
    write_json_atomic(&path, &card)?;
    Ok(DesktopCardSyncOutcome {
        path,
        created: true,
    })
}

/// Every local Code session across the given roots, newest activity first.
pub fn read_from_roots(roots: &[PathBuf]) -> Vec<DesktopSession> {
    let mut sessions = Vec::new();
    for root in roots {
        sessions.extend(read_from(root));
    }
    sessions.sort_by_key(|session| std::cmp::Reverse(session.last_activity_at));
    sessions
}

/// Every local Code session the desktop app knows, newest activity first.
pub fn read_all() -> Vec<DesktopSession> {
    read_from_roots(&session_roots())
}

/// Read one root. Split out so tests can point at a temporary tree.
pub fn read_from(root: &Path) -> Vec<DesktopSession> {
    let mut sessions = Vec::new();
    let Ok(profiles) = std::fs::read_dir(root) else {
        return sessions;
    };
    for profile in profiles.flatten() {
        let profile_dir = profile.path();
        if !profile_dir.is_dir() {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&profile_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let dir = entry.path();
            if !dir.is_dir() {
                continue;
            }
            let Ok(files) = std::fs::read_dir(&dir) else {
                continue;
            };
            for file in files.flatten() {
                let path = file.path();
                let name = file.file_name().to_string_lossy().to_string();
                if !name.starts_with("local_") || !name.ends_with(".json") {
                    continue;
                }
                let Ok(text) = std::fs::read_to_string(&path) else {
                    continue;
                };
                let Ok(mut session) = serde_json::from_str::<DesktopSession>(&text) else {
                    continue;
                };
                if session.cli_session_id.trim().is_empty() {
                    continue;
                }
                if session.session_id.trim().is_empty() {
                    session.session_id = name.trim_end_matches(".json").to_string();
                }
                sessions.push(session);
            }
        }
    }
    sessions.sort_by_key(|session| std::cmp::Reverse(session.last_activity_at));
    sessions
}

/// Index by the transcript id the Claude engine already uses.
pub fn by_cli_session(sessions: Vec<DesktopSession>) -> HashMap<String, DesktopSession> {
    let mut out = HashMap::new();
    for session in sessions {
        out.entry(session.cli_session_id.clone()).or_insert(session);
    }
    out
}

/// The app-data root, for the log line and for damage control.
pub fn profile_root() -> Option<PathBuf> {
    app_support_dirs().into_iter().find(|dir| dir.is_dir())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, profile: &str, session: &str, name: &str, json: &str) {
        let dir = root.join(profile).join(session);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(name), json).unwrap();
    }

    #[test]
    fn reads_local_sessions_and_maps_the_transcript_id() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "profile",
            "s1",
            "local_abc.json",
            r#"{
                "sessionId": "local_abc",
                "cliSessionId": "11111111-1111-4111-8111-111111111111",
                "cwd": "/tmp/project",
                "title": "A desktop session",
                "model": "claude-sonnet",
                "completedTurns": 4,
                "lastActivityAt": 200,
                "isArchived": false
            }"#,
        );
        write(
            dir.path(),
            "profile",
            "s2",
            "local_def.json",
            r#"{
                "sessionId": "local_def",
                "cliSessionId": "22222222-2222-4222-8222-222222222222",
                "title": "Older",
                "completedTurns": 1,
                "lastActivityAt": 100
            }"#,
        );
        // A file that looks like a session but is not one: no cliSessionId.
        write(
            dir.path(),
            "profile",
            "s3",
            "local_bad.json",
            r#"{"sessionId": "local_bad"}"#,
        );

        let sessions = read_from(dir.path());
        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0].session_id, "local_abc");
        assert_eq!(sessions[0].completed_turns, 4);

        let index = by_cli_session(sessions);
        let found = index
            .get("11111111-1111-4111-8111-111111111111")
            .expect("the transcript id is the key");
        assert_eq!(found.title.as_deref(), Some("A desktop session"));
    }

    #[test]
    fn a_missing_root_is_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        assert!(read_from(&dir.path().join("does-not-exist")).is_empty());
    }

    fn write_live(dir: &Path, name: &str, record: Value) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join(name), record.to_string()).unwrap();
    }

    #[test]
    fn live_desktop_state_tracks_running_idle_dead_and_ignores_keys() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("sessions");
        let pid = std::process::id();

        write_live(
            &sessions,
            &format!("{pid}.json"),
            serde_json::json!({
                "pid": pid,
                "sessionId": "s-run",
                "entrypoint": "claude-desktop-app",
                "status": "running",
                "updatedAt": 10
            }),
        );
        let running = live_desktop_state(&sessions, "s-run");
        assert!(running.running);
        assert_eq!(running.attached_pid, Some(pid));

        write_live(
            &sessions,
            &format!("{}-idle.json", pid + 1),
            serde_json::json!({
                "pid": pid,
                "sessionId": "s-idle",
                "entrypoint": "claude-desktop",
                "status": "idle",
                "updatedAt": 11
            }),
        );
        let idle = live_desktop_state(&sessions, "s-idle");
        assert!(!idle.running);
        assert_eq!(idle.attached_pid, Some(pid));

        // A non-.json file (such as a real sessions/*.key fixture) is ignored.
        write_live(
            &sessions,
            "1.key",
            serde_json::json!({
                "pid": pid,
                "sessionId": "s-key",
                "entrypoint": "claude-desktop",
                "status": "running"
            }),
        );
        assert_eq!(
            live_desktop_state(&sessions, "s-key"),
            DesktopLiveState::default()
        );

        let dead_pid = {
            #[cfg(unix)]
            {
                let mut child = std::process::Command::new("true").spawn().unwrap();
                let dead_pid = child.id();
                let _ = child.wait();
                dead_pid
            }
            #[cfg(windows)]
            {
                let mut child = std::process::Command::new("cmd")
                    .args(["/C", "exit", "0"])
                    .spawn()
                    .unwrap();
                let dead_pid = child.id();
                let _ = child.wait();
                dead_pid
            }
            #[cfg(not(any(unix, windows)))]
            {
                0u32
            }
        };
        write_live(
            &sessions,
            &format!("{dead_pid}-dead.json"),
            serde_json::json!({
                "pid": dead_pid,
                "sessionId": "s-dead",
                "entrypoint": "claude-desktop",
                "status": "running"
            }),
        );
        assert_eq!(
            live_desktop_state(&sessions, "s-dead"),
            DesktopLiveState::default()
        );

        let all = live_desktop_states(&sessions);
        assert_eq!(all.get("s-run"), Some(&running));
        assert_eq!(all.get("s-idle"), Some(&idle));
        assert!(!all.contains_key("s-key"));
        assert!(!all.contains_key("s-dead"));
    }

    #[test]
    fn creates_sixteen_field_card_for_a_new_session() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("claude-code-sessions");
        let account = root.join("org-1").join("acct-1");
        std::fs::create_dir_all(&account).unwrap();
        // A sibling profile-origin marker is enough to identify the account dir.
        std::fs::write(
            root.join("org-1").join("acct-1.profile-origin.json"),
            "{}",
        )
        .unwrap();
        assert_eq!(
            find_target_account_dir(std::slice::from_ref(&root)),
            Some(account.clone())
        );

        let cid = "11111111-1111-4111-8111-111111111111";
        let update = DesktopCardSync {
            cli_session_id: cid.to_string(),
            cwd: "/Users/example/project".to_string(),
            title: Some("New card".to_string()),
            model: Some("claude-sonnet-4".to_string()),
            last_activity_at: 2_000,
            last_assistant_uuid: None,
            is_archived: None,
        };
        let outcome = sync_session_card(std::slice::from_ref(&root), &update).unwrap();
        assert!(outcome.created);
        assert_eq!(outcome.path, account.join(format!("local_{cid}.json")));
        let value: Value =
            serde_json::from_str(&std::fs::read_to_string(&outcome.path).unwrap()).unwrap();
        let map = value.as_object().unwrap();
        assert_eq!(map.len(), 16, "{value}");
        assert_eq!(map["sessionId"], format!("local_{cid}"));
        assert_eq!(map["cliSessionId"], cid);
        assert_eq!(map["cwd"], "/Users/example/project");
        assert_eq!(map["originCwd"], "/Users/example/project");
        assert_eq!(map["lastActivityAt"], 2_000);
        assert_eq!(map["model"], "claude-sonnet-4");
        assert_eq!(map["isArchived"], false);
        assert_eq!(map["title"], "New card");
        assert_eq!(map["permissionMode"], "default");
        assert!(map["interruptedAwaitingPerson"].is_null());
        assert!(map["steeredByRemoteClient"].is_null());
        assert_eq!(map["alwaysAllowedReasons"], serde_json::json!([]));
        assert_eq!(map["sessionPermissionUpdates"], serde_json::json!([]));
        assert_eq!(map["fromCliTranscript"], true);
        assert!(map["createdAt"].as_i64().unwrap() > 0);
        assert!(map["indexedAt"].as_i64().unwrap() > 0);

        // Temporary or empty cwd never creates a sidebar card.
        let skipped = sync_session_card(
            std::slice::from_ref(&root),
            &DesktopCardSync {
                cli_session_id: "22222222-2222-4222-8222-222222222222".to_string(),
                cwd: "/tmp/work".to_string(),
                title: None,
                model: None,
                last_activity_at: 1,
                last_assistant_uuid: None,
                is_archived: None,
            },
        );
        assert!(skipped.is_err());
    }

    #[test]
    fn updates_existing_forty_eight_field_card_preserving_unknown_keys() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("claude-code-sessions");
        let account = root.join("org-1").join("acct-1");
        std::fs::create_dir_all(&account).unwrap();
        let cid = "33333333-3333-4333-8333-333333333333";
        let old_path = account.join("local_other-gui-id.json");
        let mut existing = serde_json::Map::new();
        existing.insert("sessionId".into(), Value::from("local_other-gui-id"));
        existing.insert("cliSessionId".into(), Value::from(cid));
        existing.insert("cwd".into(), Value::from("/original/cwd"));
        existing.insert("title".into(), Value::from("Old title"));
        existing.insert("lastActivityAt".into(), Value::from(100));
        existing.insert("isArchived".into(), Value::from(false));
        existing.insert("recordKind".into(), Value::from("cliTranscript"));
        existing.insert(
            "gitAnchors".into(),
            serde_json::json!([{ "sha": "abc123" }]),
        );
        existing.insert("cliBinaryPin".into(), Value::from("2.1.358"));
        existing.insert("promptAppendSnapshot".into(), Value::from("snapshot"));
        existing.insert("toolSurfaceSnapshot".into(), Value::from("tools"));
        existing.insert("postTurnSummary".into(), Value::from("summary"));
        for index in 0..36 {
            existing.insert(
                format!("unknownField{index}"),
                Value::from(index),
            );
        }
        assert!(existing.len() >= 48);
        std::fs::write(
            &old_path,
            serde_json::to_vec_pretty(&Value::Object(existing)).unwrap(),
        )
        .unwrap();

        let outcome = sync_session_card(
            std::slice::from_ref(&root),
            &DesktopCardSync {
                cli_session_id: cid.to_string(),
                cwd: "/ignored/for/update".to_string(),
                title: Some("Fresh title".to_string()),
                model: Some("claude-opus-4".to_string()),
                last_activity_at: 250,
                last_assistant_uuid: Some("assistant-uuid-1".to_string()),
                is_archived: Some(false),
            },
        )
        .unwrap();
        assert!(!outcome.created);
        assert_eq!(outcome.path, old_path);
        assert!(!account.join(format!("local_{cid}.json")).exists());
        let value: Value =
            serde_json::from_str(&std::fs::read_to_string(&old_path).unwrap()).unwrap();
        let map = value.as_object().unwrap();
        assert!(map.len() >= 48);
        assert_eq!(map["title"], "Fresh title");
        assert_eq!(map["lastActivityAt"], 250);
        assert_eq!(map["lastAssistantUuid"], "assistant-uuid-1");
        assert_eq!(map["cwd"], "/original/cwd");
        assert_eq!(map["recordKind"], "cliTranscript");
        assert_eq!(map["cliBinaryPin"], "2.1.358");
        assert_eq!(map["promptAppendSnapshot"], "snapshot");
        assert_eq!(map["toolSurfaceSnapshot"], "tools");
        assert_eq!(map["postTurnSummary"], "summary");
        assert_eq!(map["gitAnchors"][0]["sha"], "abc123");
        assert_eq!(map["unknownField35"], 35);

        // An older activity timestamp and absent optional fields do not regress.
        sync_session_card(
            &[root],
            &DesktopCardSync {
                cli_session_id: cid.to_string(),
                cwd: String::new(),
                title: None,
                model: None,
                last_activity_at: 50,
                last_assistant_uuid: None,
                is_archived: None,
            },
        )
        .unwrap();
        let value: Value =
            serde_json::from_str(&std::fs::read_to_string(&old_path).unwrap()).unwrap();
        assert_eq!(value["lastActivityAt"], 250);
        assert_eq!(value["title"], "Fresh title");
        assert_eq!(value["lastAssistantUuid"], "assistant-uuid-1");
    }

    #[test]
    fn missing_desktop_account_is_cleanly_absent() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(find_target_account_dir(&[dir.path().join("missing")]), None);
        assert_eq!(find_existing_card_path(&[dir.path().join("missing")], "x"), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_macos_profile_lives_in_application_support() {
        let dirs = app_support_dirs();
        assert!(
            dirs.iter().any(|dir| dir
                .to_string_lossy()
                .ends_with("Library/Application Support/Claude-3p")),
            "{dirs:?}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn the_windows_profile_lives_in_appdata() {
        // Claude Desktop is Electron: on Windows its profile is `%APPDATA%\Claude`,
        // not the macOS `Library/Application Support` spelling.
        let Some(appdata) = std::env::var_os("APPDATA") else {
            return;
        };
        let expected = std::path::Path::new(&appdata).join("Claude");
        let dirs = app_support_dirs();
        assert!(dirs.contains(&expected), "{dirs:?}");
        assert!(
            dirs.iter().any(|dir| dir.ends_with("Claude-3p")),
            "the 3p profile is scanned too: {dirs:?}"
        );
        assert!(
            !dirs
                .iter()
                .any(|dir| dir.to_string_lossy().contains("Application Support")),
            "a macOS path can never exist on Windows: {dirs:?}"
        );
    }
}
