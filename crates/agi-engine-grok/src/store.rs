//! Sessions the Grok CLI has already persisted.
//!
//! `summary.json` is the index. `updates.jsonl` is the conversation. Neither
//! file is rewritten by this adapter except the title and archive overlays,
//! which live in AGI Mizar's own data directory.

use std::fs;
use std::path::{Path, PathBuf};

use agi_protocol::domain::{ContextPressure, Session, SessionKey};
use agi_protocol::engine::EngineId;
use serde::Deserialize;
use serde_json::Value;

/// One session directory the scanner understood.
#[derive(Debug, Clone)]
pub struct StoredSession {
    pub id: String,
    pub cwd: String,
    pub title: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub updated_at: i64,
    pub turns: u32,
    pub context: Option<ContextPressure>,
    pub dir: PathBuf,
}

#[derive(Debug, Deserialize)]
struct Summary {
    #[serde(default)]
    generated_title: Option<String>,
    #[serde(default)]
    session_summary: Option<String>,
    #[serde(default)]
    current_model_id: Option<String>,
    #[serde(default)]
    reasoning_effort: Option<String>,
    #[serde(default)]
    updated_at: Option<String>,
    #[serde(default)]
    last_active_at: Option<String>,
    #[serde(default)]
    info: Option<SummaryInfo>,
}

#[derive(Debug, Deserialize)]
struct SummaryInfo {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
}

/// Every session under `<grok home>/sessions`, newest last is not required.
pub fn list_sessions(grok_home: &Path) -> Vec<StoredSession> {
    let root = grok_home.join("sessions");
    let Ok(cwds) = fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for cwd in cwds.flatten() {
        let Ok(entries) = fs::read_dir(cwd.path()) else {
            continue;
        };
        for entry in entries.flatten() {
            let dir = entry.path();
            let summary_path = dir.join("summary.json");
            if !summary_path.is_file() {
                continue;
            }
            let Ok(bytes) = fs::read(&summary_path) else {
                continue;
            };
            let Ok(summary) = serde_json::from_slice::<Summary>(&bytes) else {
                continue;
            };
            let id = summary
                .info
                .as_ref()
                .and_then(|info| info.id.clone())
                .filter(|id| !id.is_empty())
                .unwrap_or_else(|| entry.file_name().to_string_lossy().into_owned());
            if id.is_empty() {
                continue;
            }
            let cwd = summary
                .info
                .as_ref()
                .and_then(|info| info.cwd.clone())
                .unwrap_or_default();
            let signals = read_json(&dir.join("signals.json"));
            let turns = signals
                .as_ref()
                .and_then(|value| value.get("turnCount"))
                .and_then(Value::as_u64)
                .unwrap_or(0) as u32;
            let context = context_of(signals.as_ref());
            let title = summary
                .generated_title
                .filter(|title| !title.trim().is_empty())
                .or_else(|| {
                    summary
                        .session_summary
                        .filter(|title| !title.trim().is_empty())
                });
            found.push(StoredSession {
                id,
                cwd,
                title,
                model: summary.current_model_id.filter(|model| !model.is_empty()),
                effort: summary.reasoning_effort.filter(|effort| !effort.is_empty()),
                updated_at: parse_time(
                    summary
                        .last_active_at
                        .as_deref()
                        .or(summary.updated_at.as_deref()),
                ),
                turns,
                context,
                dir,
            });
        }
    }
    found.sort_by_key(|session| session.updated_at);
    found
}

/// The log the projector reads. Missing is an empty conversation, not an error.
pub fn read_updates(dir: &Path) -> String {
    fs::read_to_string(dir.join("updates.jsonl")).unwrap_or_default()
}

pub fn read_json(path: &Path) -> Option<Value> {
    let bytes = fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Plan steps from `plan.json`, whichever shape the CLI wrote.
pub fn plan_steps(dir: &Path) -> Vec<(String, String)> {
    let Some(value) = read_json(&dir.join("plan.json")) else {
        return Vec::new();
    };
    let todos = value.get("todos").cloned().unwrap_or(value);
    let mut steps = Vec::new();
    match todos {
        Value::Array(items) => {
            for item in items {
                if let Some(step) = step_of(&item) {
                    steps.push(step);
                }
            }
        }
        Value::Object(map) => {
            for (_id, item) in map {
                if let Some(step) = step_of(&item) {
                    steps.push(step);
                }
            }
        }
        _ => {}
    }
    steps
}

fn step_of(value: &Value) -> Option<(String, String)> {
    let content = value
        .get("content")
        .or_else(|| value.get("text"))
        .or_else(|| value.get("title"))
        .and_then(Value::as_str)?
        .trim()
        .to_string();
    if content.is_empty() {
        return None;
    }
    let status = value
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("pending")
        .to_string();
    Some((content, status))
}

fn context_of(signals: Option<&Value>) -> Option<ContextPressure> {
    let signals = signals?;
    let window = signals.get("contextWindowTokens")?.as_u64()?;
    let used = signals.get("contextTokensUsed")?.as_u64()?;
    if window == 0 {
        return None;
    }
    Some(ContextPressure {
        window,
        used,
        percent: (used as f64) / (window as f64),
    })
}

fn parse_time(text: Option<&str>) -> i64 {
    let Some(text) = text else {
        return 0;
    };
    chrono::DateTime::parse_from_rfc3339(text)
        .map(|time| time.timestamp_millis())
        .unwrap_or(0)
}

/// A host session row from a stored CLI session.
pub fn to_session(stored: &StoredSession, running: bool, title: Option<String>) -> Session {
    Session {
        key: SessionKey::new(EngineId::Grok, stored.id.clone()),
        cwd: if stored.cwd.is_empty() {
            None
        } else {
            Some(stored.cwd.clone())
        },
        title: title.or_else(|| stored.title.clone()),
        model: stored.model.clone(),
        updated_at: stored.updated_at,
        running,
        parent: None,
        origin: None,
        source: None,
        turns: stored.turns,
        context: stored.context,
    }
}

/// Where the CLI keeps itself, unless the process was pointed elsewhere.
pub fn grok_home() -> PathBuf {
    if let Some(home) = std::env::var_os("GROK_HOME") {
        if !home.is_empty() {
            return PathBuf::from(home);
        }
    }
    agi_platform::home().join(".grok")
}

/// The `grok` binary, by an explicit path, then PATH, then the install layout.
pub fn find_binary() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("GROK_BIN") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Some(path);
        }
    }
    if let Some(path) = which("grok") {
        return Some(path);
    }
    let installed = agi_platform::home().join(".grok/bin/grok");
    if installed.is_file() {
        return Some(installed);
    }
    let local = agi_platform::home().join(".local/bin/grok");
    if local.is_file() {
        return Some(local);
    }
    // The installer also names the same binary `agent`. Accept that name only
    // when it resolves into the Grok home, so a different `agent` on PATH is
    // not started as this engine.
    if let Some(path) = which("agent") {
        if lives_in_grok_home(&path) {
            return Some(path);
        }
    }
    let installed_agent = agi_platform::home().join(".grok/bin/agent");
    if installed_agent.is_file() {
        return Some(installed_agent);
    }
    None
}

fn lives_in_grok_home(path: &Path) -> bool {
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    resolved
        .components()
        .any(|component| component.as_os_str() == ".grok")
}

fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}
