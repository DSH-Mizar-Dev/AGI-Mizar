//! Antigravity CLI discovery, overlays and usage history.
//!
//! The CLI keeps conversations under its own home. AGI Mizar never rewrites
//! those files: titles, archived ids and permission presets live in overlays
//! beside the rest of the app's data.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use agi_engine::UsageDays;
use agi_protocol::api::UsageDay;
use serde_json::Value;

/// Where the CLI keeps its own state unless configured elsewhere.
pub fn cli_home() -> PathBuf {
    agi_platform::antigravity_cli_home()
}

/// The `agy` binary: explicit override, then PATH, then the per-user install.
pub fn find_binary() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("AGI_AGY_BIN") {
        let path = PathBuf::from(path);
        if !path.as_os_str().is_empty() && path.is_file() {
            return Some(path);
        }
    }
    if let Some(path) = which("agy") {
        return Some(path);
    }
    let local = agi_platform::home().join(".local/bin/agy");
    if local.is_file() {
        return Some(local);
    }
    None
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

/// Fold every Antigravity transcript's planner responses into usage days.
#[allow(dead_code)]
pub fn usage_history(cli_home: &Path) -> Vec<UsageDay> {
    usage_history_multi(&[cli_home.to_path_buf()])
}

/// Fold usage from several homes, deduplicating conversation directories by
/// name so a mirrored conversation is never counted twice.
pub fn usage_history_multi(homes: &[PathBuf]) -> Vec<UsageDay> {
    let mut transcripts: BTreeMap<String, (std::time::SystemTime, PathBuf)> = BTreeMap::new();
    for home in homes {
        let brain = home.join("brain");
        let Ok(entries) = fs::read_dir(&brain) else {
            continue;
        };
        for entry in entries.flatten() {
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            let transcript = entry
                .path()
                .join(".system_generated")
                .join("logs")
                .join("transcript.jsonl");
            if !transcript.is_file() {
                continue;
            }
            let modified = fs::metadata(&transcript)
                .and_then(|meta| meta.modified())
                .unwrap_or(std::time::UNIX_EPOCH);
            match transcripts.get(&name) {
                Some((existing, _)) if *existing >= modified => {}
                _ => {
                    transcripts.insert(name, (modified, transcript));
                }
            }
        }
    }
    let mut days = UsageDays::new();
    for (_, (_, transcript)) in transcripts {
        let Ok(text) = fs::read_to_string(&transcript) else {
            continue;
        };
        fold_transcript(&mut days, &text);
    }
    days.finish()
}

fn fold_transcript(days: &mut UsageDays, text: &str) {
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if value.get("type").and_then(Value::as_str) != Some("PLANNER_RESPONSE") {
            continue;
        }
        let Some(at_ms) = value
            .get("created_at")
            .or_else(|| value.get("createdAt"))
            .and_then(Value::as_str)
            .and_then(|text| chrono::DateTime::parse_from_rfc3339(text.trim()).ok())
            .map(|time| time.timestamp_millis())
        else {
            continue;
        };
        let model = value
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let field = |names: &[&str]| -> u64 {
            for name in names {
                if let Some(number) = value.get(*name).and_then(Value::as_u64) {
                    return number;
                }
            }
            0
        };
        let input = field(&["input_tokens", "inputTokens"])
            + field(&["cache_read_tokens", "cacheReadTokens"]);
        let output = field(&["output_tokens", "outputTokens"]);
        days.message(at_ms, &model, input, output);
    }
}

/// Read a JSON overlay, if it exists and parses.
pub fn read_json(path: &Path) -> Option<Value> {
    let bytes = fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

pub fn write_json(path: &Path, value: &Value) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(bytes) = serde_json::to_vec_pretty(value) {
        let _ = fs::write(path, bytes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_history_folds_planner_responses_by_local_day() {
        use chrono::TimeZone;
        let at = |year: i32, month: u32, day: u32, hour: u32, minute: u32| {
            chrono::Local
                .with_ymd_and_hms(year, month, day, hour, minute, 0)
                .single()
                .unwrap()
                .with_timezone(&chrono::Utc)
                .to_rfc3339()
        };
        let first_a = at(2026, 10, 27, 9, 1);
        let first_b = at(2026, 10, 27, 10, 2);
        let second_at = at(2026, 10, 28, 0, 30);
        let temp = tempfile::tempdir().unwrap();
        let logs = temp
            .path()
            .join("brain")
            .join("session-a")
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&logs).unwrap();
        let body = format!(
            "{{\"type\":\"USER_INPUT\",\"created_at\":\"{first_a}\",\"text\":\"hi\"}}\n{{\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"{first_a}\",\"model\":\"gemini-4-neon\",\"input_tokens\":100,\"cache_read_tokens\":25,\"output_tokens\":10}}\n{{\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"{first_b}\",\"model\":\"gemini-4-neon\",\"input_tokens\":50,\"cache_read_tokens\":0,\"output_tokens\":5}}\n{{\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"{second_at}\",\"model\":\"claude-opus-5-5\",\"input_tokens\":7,\"cache_read_tokens\":3,\"output_tokens\":2}}\n"
        );
        fs::write(logs.join("transcript.jsonl"), body).unwrap();
        let days = usage_history(temp.path());
        assert_eq!(days.len(), 2);
        let first = days
            .iter()
            .find(|day| day.date == "2026-10-27")
            .expect("first day");
        assert_eq!(first.messages, 2);
        assert_eq!(first.input_tokens, 175);
        assert_eq!(first.output_tokens, 15);
        assert_eq!(first.models.len(), 1);
        assert_eq!(first.models[0].model, "gemini-4-neon");
        assert_eq!(first.models[0].messages, 2);
        let second = days
            .iter()
            .find(|day| day.date == "2026-10-28")
            .expect("second day");
        assert_eq!(second.messages, 1);
        assert_eq!(second.input_tokens, 10);
        assert_eq!(second.output_tokens, 2);
    }

    #[test]
    fn binary_discovery_honours_the_explicit_override() {
        let temp = tempfile::tempdir().unwrap();
        let fake = temp.path().join("fake-agy");
        fs::write(&fake, "#!/bin/sh\nexit 0\n").unwrap();
        let previous = std::env::var_os("AGI_AGY_BIN");
        std::env::set_var("AGI_AGY_BIN", &fake);
        assert_eq!(find_binary(), Some(fake.clone()));
        match previous {
            Some(value) => std::env::set_var("AGI_AGY_BIN", value),
            None => std::env::remove_var("AGI_AGY_BIN"),
        }
    }
}
