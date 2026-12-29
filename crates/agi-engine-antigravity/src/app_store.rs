//! Read-only observer for Antigravity Desktop App storage.
//!
//! The phone-facing projection never writes `conversation_summaries.db` or the
//! App's conversation databases. Everything here opens SQLite read-only and
//! degrades gracefully when a file is missing or has an unexpected schema.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use agi_protocol::domain::{Record, RecordKind, ToolInfo};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::proto_wire::read_project_id;

pub const EXPECTED_TABLES: [&str; 7] = [
    "battle_mode_infos",
    "executor_metadata",
    "gen_metadata",
    "parent_references",
    "steps",
    "trajectory_meta",
    "trajectory_metadata_blob",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaCheck {
    pub user_version: i64,
    pub tables: Vec<String>,
    pub fingerprint: String,
}

pub(crate) fn open_read_only(path: &Path) -> Result<Connection, String> {
    Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|error| format!("open {} read-only: {error}", path.display()))
}

pub(crate) fn is_busy_error(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(code, _)
            if code.code == rusqlite::ErrorCode::DatabaseBusy
                || code.code == rusqlite::ErrorCode::DatabaseLocked
    )
}

/// Fail-closed schema fingerprint guard for a conversation database.
///
/// Every table must exist, `user_version` must be 1, and every step must be
/// plaintext (`step_format = 0`). A failure here means it is unsafe to copy,
/// patch or write back this database.
pub fn verify_conversation_db_schema(db_path: &Path) -> Result<SchemaCheck, String> {
    let conn = open_read_only(db_path)?;
    let user_version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(|error| format!("read user_version: {error}"))?;
    if user_version != 1 {
        return Err(format!(
            "unsupported Antigravity conversation schema user_version={user_version} (expected 1)"
        ));
    }
    let mut stmt = conn
        .prepare("SELECT name, COALESCE(sql, '') FROM sqlite_master WHERE type = 'table'")
        .map_err(|error| format!("inspect sqlite_master: {error}"))?;
    let mut table_rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|error| format!("query sqlite_master: {error}"))?;
    let mut tables = Vec::new();
    while let Some(row) = table_rows
        .next()
        .transpose()
        .map_err(|error| format!("read sqlite_master row: {error}"))?
    {
        let (name, _sql) = row;
        tables.push(name);
    }
    drop(table_rows);
    drop(stmt);
    for expected in EXPECTED_TABLES {
        if !tables.iter().any(|name| name == expected) {
            return Err(format!(
                "unsupported Antigravity conversation schema: missing table {expected}"
            ));
        }
    }
    let bad_steps: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM steps WHERE step_format != 0",
            [],
            |row| row.get(0),
        )
        .map_err(|error| format!("inspect steps.step_format: {error}"))?;
    if bad_steps != 0 {
        return Err(format!(
            "unsupported Antigravity step format: {bad_steps} non-plaintext step(s)"
        ));
    }
    let mut definitions = Vec::new();
    let mut all_stmt = conn
        .prepare("SELECT sql FROM sqlite_master WHERE sql IS NOT NULL")
        .map_err(|error| format!("inspect sqlite_master sql: {error}"))?;
    let all_rows = all_stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|error| format!("query sqlite_master sql: {error}"))?;
    for row in all_rows {
        let sql = row.map_err(|error| format!("read sqlite_master sql: {error}"))?;
        definitions.push(normalize_sql(&sql));
    }
    definitions.sort();
    let mut hasher = Sha256::new();
    for definition in &definitions {
        hasher.update(definition.as_bytes());
        hasher.update(b"\n");
    }
    let digest = format!("{:x}", hasher.finalize());
    let fingerprint = digest.chars().take(16).collect();
    tables.sort();
    Ok(SchemaCheck {
        user_version,
        tables,
        fingerprint,
    })
}

fn normalize_sql(sql: &str) -> String {
    sql.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectEntry {
    pub id: String,
    pub path: String,
    pub name: String,
}

#[derive(Debug, Clone, Default)]
pub struct ProjectRegistry {
    projects: BTreeMap<String, ProjectEntry>,
    by_cwd: HashMap<String, String>,
}

impl ProjectRegistry {
    pub fn projects(&self) -> Vec<ProjectEntry> {
        self.projects.values().cloned().collect()
    }

    pub fn is_empty(&self) -> bool {
        self.projects.is_empty()
    }

    pub fn get(&self, id: &str) -> Option<&ProjectEntry> {
        self.projects.get(id)
    }

    pub fn project_for_id(&self, id: &str) -> Option<(String, String)> {
        self.projects
            .get(id)
            .map(|entry| (entry.path.clone(), entry.name.clone()))
    }

    pub fn project_id_for_cwd(&self, cwd: &str) -> Option<String> {
        let normalized = normalize_path_text(cwd);
        if let Some(id) = self.by_cwd.get(&normalized) {
            return Some(id.clone());
        }
        if let Ok(canonical) = fs::canonicalize(&normalized) {
            let canonical = normalize_path_text(&canonical.to_string_lossy());
            if let Some(id) = self.by_cwd.get(&canonical) {
                return Some(id.clone());
            }
        }
        self.by_cwd
            .iter()
            .find(|(path, _)| path_matches(path, &normalized))
            .map(|(_, id)| id.clone())
    }

    pub fn resolve_project_id(&self, cwd: &str) -> Option<String> {
        self.project_id_for_cwd(cwd)
    }

    pub fn lookup_by_cwd(&self, cwd: &str) -> Option<ProjectEntry> {
        let id = self.project_id_for_cwd(cwd)?;
        self.projects.get(&id).cloned()
    }

    pub fn lookup(&self, id: &str) -> Option<&ProjectEntry> {
        self.projects.get(id)
    }

    pub fn project_id_for_path(&self, path: &str) -> Option<String> {
        self.project_id_for_cwd(path)
    }
}

fn path_matches(left: &str, right: &str) -> bool {
    let left_norm = normalize_path_text(left);
    let right_norm = normalize_path_text(right);
    #[cfg(windows)]
    {
        left_norm.eq_ignore_ascii_case(&right_norm)
    }
    #[cfg(not(windows))]
    {
        left_norm == right_norm
    }
}

fn normalize_path_text(path: &str) -> String {
    let mut text = path.replace('\\', "/");
    while text.len() > 1 && text.ends_with('/') {
        text.pop();
    }
    if text.is_empty() {
        "/".to_string()
    } else {
        text
    }
}

fn file_uri_to_path(uri: &str) -> Option<String> {
    let rest = uri.strip_prefix("file://")?;
    let rest = if let Some(after) = rest.strip_prefix("localhost/") {
        format!("/{after}")
    } else {
        rest.to_string()
    };
    let decoded = percent_decode(&rest);
    #[cfg(windows)]
    let decoded = {
        let mut decoded = decoded;
        let bytes = decoded.as_bytes();
        if bytes.len() >= 3
            && bytes[0] == b'/'
            && bytes[1].is_ascii_alphabetic()
            && bytes[2] == b':'
        {
            decoded.remove(0);
        }
        decoded
    };
    Some(normalize_path_text(&decoded))
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let (Some(high), Some(low)) =
                (hex_value(bytes[index + 1]), hex_value(bytes[index + 2]))
            {
                out.push(high * 16 + low);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn collect_workspace_uris(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                if key == "folderUri" || key == "workspaceUri" {
                    if let Some(uri) = child.as_str() {
                        if uri.starts_with("file://") {
                            out.push(uri.to_string());
                        }
                    }
                }
                collect_workspace_uris(child, out);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_workspace_uris(item, out);
            }
        }
        _ => {}
    }
}

/// Read `<config_home>/projects/*.json` into a lookup registry.
pub fn load_project_registry(config_home: &Path) -> ProjectRegistry {
    let mut registry = ProjectRegistry::default();
    let projects_dir = config_home.join("projects");
    let Ok(entries) = fs::read_dir(&projects_dir) else {
        return registry;
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("json"))
        .collect();
    paths.sort();
    for path in paths {
        let Ok(bytes) = fs::read(&path) else {
            continue;
        };
        let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
            continue;
        };
        let Some(id) = value.get("id").and_then(Value::as_str).map(str::trim) else {
            continue;
        };
        if id.is_empty() || id == "default-cli-project" {
            continue;
        }
        let name = value
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(id)
            .to_string();
        let mut uris = Vec::new();
        collect_workspace_uris(&value, &mut uris);
        let mut first_path: Option<String> = None;
        for uri in uris {
            let Some(project_path) = file_uri_to_path(&uri) else {
                continue;
            };
            if first_path.is_none() {
                first_path = Some(project_path.clone());
            }
            registry
                .by_cwd
                .insert(normalize_path_text(&project_path), id.to_string());
            if let Ok(canonical) = fs::canonicalize(&project_path) {
                registry.by_cwd.insert(
                    normalize_path_text(&canonical.to_string_lossy()),
                    id.to_string(),
                );
            }
        }
        let Some(project_path) = first_path else {
            continue;
        };
        registry.projects.insert(
            id.to_string(),
            ProjectEntry {
                id: id.to_string(),
                path: project_path,
                name,
            },
        );
    }
    registry
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AnnotationInfo {
    pub title: Option<String>,
    pub archived: bool,
}

fn parse_pbtxt_string(input: &str) -> String {
    let input = input.trim();
    if !input.starts_with('"') {
        return input.to_string();
    }
    let mut chars = input[1..].chars();
    let mut out = String::new();
    while let Some(ch) = chars.next() {
        match ch {
            '"' => break,
            '\\' => match chars.next() {
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => break,
            },
            other => out.push(other),
        }
    }
    out
}

fn escape_pbtxt_string(input: &str) -> String {
    let mut out = String::new();
    for ch in input.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
    }
    out
}

enum AnnotationField {
    Title {
        span: std::ops::Range<usize>,
        value: String,
    },
    Archived {
        span: std::ops::Range<usize>,
        value: bool,
    },
}

/// Scan top-level `title` and `archived` fields, ignoring anything inside
/// quoted strings or nested `{...}` messages. Antigravity may place all fields
/// on one line, so span-aware scanning is required instead of line parsing.
fn scan_annotation_fields(text: &str) -> Vec<AnnotationField> {
    let bytes = text.as_bytes();
    let mut fields = Vec::new();
    let mut index = 0;
    let mut depth = 0i32;
    let mut in_quote = false;
    while index < bytes.len() {
        let byte = bytes[index];
        if in_quote {
            if byte == b'\\' {
                index = (index + 2).min(bytes.len());
            } else {
                if byte == b'"' {
                    in_quote = false;
                }
                index += 1;
            }
            continue;
        }
        match byte {
            b'"' => {
                in_quote = true;
                index += 1;
            }
            b'{' => {
                depth += 1;
                index += 1;
            }
            b'}' => {
                depth -= 1;
                index += 1;
            }
            b if depth == 0 && (b.is_ascii_alphabetic() || b == b'_') => {
                let start = index;
                index += 1;
                while index < bytes.len()
                    && (bytes[index].is_ascii_alphanumeric() || bytes[index] == b'_')
                {
                    index += 1;
                }
                let identifier = &text[start..index];
                if identifier != "title" && identifier != "archived" {
                    continue;
                }
                let mut cursor = index;
                while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                    cursor += 1;
                }
                if cursor >= bytes.len() || bytes[cursor] != b':' {
                    continue;
                }
                cursor += 1;
                while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                    cursor += 1;
                }
                if identifier == "title" {
                    if cursor >= bytes.len() || bytes[cursor] != b'"' {
                        continue;
                    }
                    let quote_start = cursor;
                    cursor += 1;
                    let mut closed = false;
                    while cursor < bytes.len() {
                        match bytes[cursor] {
                            b'\\' => cursor = (cursor + 2).min(bytes.len()),
                            b'"' => {
                                cursor += 1;
                                closed = true;
                                break;
                            }
                            _ => cursor += 1,
                        }
                    }
                    if closed {
                        let raw = &text[quote_start..cursor];
                        fields.push(AnnotationField::Title {
                            span: start..cursor,
                            value: parse_pbtxt_string(raw),
                        });
                        index = cursor;
                    }
                } else {
                    let word_start = cursor;
                    while cursor < bytes.len() && bytes[cursor].is_ascii_alphabetic() {
                        cursor += 1;
                    }
                    let word = &text[word_start..cursor];
                    if word.eq_ignore_ascii_case("true") || word.eq_ignore_ascii_case("false") {
                        fields.push(AnnotationField::Archived {
                            span: start..cursor,
                            value: word.eq_ignore_ascii_case("true"),
                        });
                        index = cursor;
                    }
                }
            }
            _ => index += 1,
        }
    }
    fields
}

/// Parse the small text-format protobuf used for `annotations/<cid>.pbtxt`.
pub fn parse_annotation_pbtxt(path: &Path) -> AnnotationInfo {
    let mut info = AnnotationInfo::default();
    let Ok(text) = fs::read_to_string(path) else {
        return info;
    };
    for field in scan_annotation_fields(&text) {
        match field {
            AnnotationField::Title { value, .. } => {
                if !value.is_empty() {
                    info.title = Some(value);
                }
            }
            AnnotationField::Archived { value, .. } => {
                info.archived = value;
            }
        }
    }
    info
}

/// Update title/archived in a `.pbtxt` annotation while preserving other
/// fields such as `last_user_view_time`, writing atomically.
pub fn write_annotation_pbtxt(
    path: &Path,
    title: Option<&str>,
    archived: Option<bool>,
) -> Result<(), String> {
    let existing = fs::read_to_string(path).unwrap_or_default();
    let mut content = String::with_capacity(existing.len() + 64);
    let mut wrote_title = false;
    let mut wrote_archived = false;
    let mut cursor = 0;
    for field in scan_annotation_fields(&existing) {
        match field {
            AnnotationField::Title { span, .. } => {
                if let Some(title) = title {
                    content.push_str(&existing[cursor..span.start]);
                    if !wrote_title {
                        content.push_str(&format!("title: \"{}\"", escape_pbtxt_string(title)));
                        wrote_title = true;
                    }
                    cursor = span.end;
                }
            }
            AnnotationField::Archived { span, .. } => {
                if let Some(archived) = archived {
                    content.push_str(&existing[cursor..span.start]);
                    if !wrote_archived {
                        content.push_str(&format!("archived: {archived}"));
                        wrote_archived = true;
                    }
                    cursor = span.end;
                }
            }
        }
    }
    content.push_str(&existing[cursor..]);
    if let Some(title) = title {
        if !wrote_title {
            if !content.is_empty() && !content.ends_with('\n') {
                content.push('\n');
            }
            content.push_str(&format!("title: \"{}\"", escape_pbtxt_string(title)));
            if !content.ends_with('\n') {
                content.push('\n');
            }
        }
    }
    if let Some(archived) = archived {
        if !wrote_archived {
            if !content.is_empty() && !content.ends_with('\n') {
                content.push('\n');
            }
            content.push_str(&format!("archived: {archived}"));
        }
    }
    if !content.is_empty() && !content.ends_with('\n') {
        content.push('\n');
    }
    let parent = path
        .parent()
        .ok_or_else(|| format!("annotation path has no parent: {}", path.display()))?;
    fs::create_dir_all(parent).map_err(|error| format!("create {}: {error}", parent.display()))?;
    let temp = parent.join(format!(
        ".{}.tmp-{}-{}",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("annotation"),
        std::process::id(),
        now_ms()
    ));
    fs::write(&temp, content.as_bytes())
        .map_err(|error| format!("write {}: {error}", temp.display()))?;
    #[cfg(windows)]
    {
        let _ = fs::remove_file(path);
    }
    fs::rename(&temp, path).map_err(|error| {
        let _ = fs::remove_file(&temp);
        format!("rename {} to {}: {error}", temp.display(), path.display())
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppSessionSummary {
    pub id: String,
    pub conversation_id: String,
    pub title: Option<String>,
    pub preview: Option<String>,
    pub step_count: u64,
    pub updated_at: i64,
    pub cwd: Option<String>,
    pub workspace_uris: Option<String>,
    pub status: Option<String>,
    pub project_id: Option<String>,
    pub not_fully_idle: bool,
    pub gui_running: bool,
    pub archived: bool,
}

fn sqlite_i64(value: ValueRef<'_>) -> i64 {
    match value {
        ValueRef::Integer(number) => number,
        ValueRef::Real(number) => number as i64,
        ValueRef::Text(bytes) => std::str::from_utf8(bytes)
            .ok()
            .and_then(|text| {
                let trimmed = text.trim();
                if trimmed.eq_ignore_ascii_case("true") {
                    Some(1)
                } else {
                    trimmed.parse::<i64>().ok()
                }
            })
            .unwrap_or(0),
        _ => 0,
    }
}

fn normalize_epoch_ms(number: i64) -> i64 {
    if number > 10_000_000_000 {
        number
    } else if number > 0 {
        number.saturating_mul(1000)
    } else {
        0
    }
}

fn sqlite_timestamp_ms(value: ValueRef<'_>) -> i64 {
    match value {
        ValueRef::Integer(number) => normalize_epoch_ms(number),
        ValueRef::Real(number) => {
            if number > 10_000_000_000.0 {
                number as i64
            } else if number > 0.0 {
                (number * 1000.0) as i64
            } else {
                0
            }
        }
        ValueRef::Text(bytes) => {
            let Ok(text) = std::str::from_utf8(bytes) else {
                return 0;
            };
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return 0;
            }
            if let Ok(number) = trimmed.parse::<i64>() {
                return normalize_epoch_ms(number);
            }
            if let Ok(number) = trimmed.parse::<f64>() {
                return if number > 10_000_000_000.0 {
                    number as i64
                } else if number > 0.0 {
                    (number * 1000.0) as i64
                } else {
                    0
                };
            }
            let mut candidate = trimmed.to_string();
            if candidate.len() > 10 && candidate.as_bytes().get(10) == Some(&b' ') {
                candidate.replace_range(10..11, "T");
            }
            if let Some(t_pos) = candidate.find('T') {
                let time_part = &candidate[t_pos + 1..];
                if !time_part.contains('Z')
                    && !time_part.contains('z')
                    && !time_part.contains('+')
                    && !time_part.contains('-')
                {
                    candidate.push('Z');
                }
            }
            chrono::DateTime::parse_from_rfc3339(&candidate)
                .map(|datetime| datetime.timestamp_millis())
                .unwrap_or(0)
        }
        _ => 0,
    }
}

fn sqlite_string(value: ValueRef<'_>) -> Option<String> {
    match value {
        ValueRef::Text(bytes) => Some(String::from_utf8_lossy(bytes).into_owned()),
        ValueRef::Blob(bytes) => Some(String::from_utf8_lossy(bytes).into_owned()),
        ValueRef::Integer(number) => Some(number.to_string()),
        ValueRef::Real(number) => Some(number.to_string()),
        _ => None,
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

/// Whether the conversation has an in-flight step (`status = 2`).
pub fn has_running_step(db_path: &Path) -> bool {
    let Ok(conn) = open_read_only(db_path) else {
        return false;
    };
    let result: Result<i64, rusqlite::Error> =
        conn.query_row("SELECT 1 FROM steps WHERE status = 2 LIMIT 1", [], |row| {
            row.get(0)
        });
    match result {
        Ok(_) => true,
        Err(error) => is_busy_error(&error),
    }
}

fn trajectory_blob_column(conn: &Connection) -> Result<String, String> {
    let mut stmt = conn
        .prepare("PRAGMA table_info(trajectory_metadata_blob)")
        .map_err(|error| format!("inspect trajectory_metadata_blob: {error}"))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(1)?,
                row.get::<_, String>(2).unwrap_or_default(),
                row.get::<_, i64>(5).unwrap_or(0),
            ))
        })
        .map_err(|error| format!("query trajectory_metadata_blob columns: {error}"))?;
    let mut best: Option<(i32, String)> = None;
    for row in rows {
        let (name, declared, pk) =
            row.map_err(|error| format!("read trajectory_metadata_blob column: {error}"))?;
        let lower = name.to_ascii_lowercase();
        let type_lower = declared.to_ascii_lowercase();
        let score = if lower.contains("blob") {
            100
        } else if type_lower.contains("blob") {
            80
        } else if lower.contains("data")
            || lower.contains("value")
            || lower.contains("bytes")
            || lower.contains("proto")
        {
            60
        } else if type_lower.contains("text") {
            20
        } else if pk == 0 {
            10
        } else {
            0
        };
        if score > 0 && best.as_ref().map(|(s, _)| score > *s).unwrap_or(true) {
            best = Some((score, name));
        }
    }
    best.map(|(_, name)| name)
        .ok_or_else(|| "trajectory_metadata_blob has no data column".to_string())
}

fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

pub(crate) fn read_trajectory_blob(conn: &Connection) -> Result<Option<Vec<u8>>, String> {
    let column = trajectory_blob_column(conn)?;
    let sql = format!(
        "SELECT {} FROM trajectory_metadata_blob LIMIT 1",
        quote_ident(&column)
    );
    let value: Option<rusqlite::types::Value> = conn
        .query_row(&sql, [], |row| row.get(0))
        .optional()
        .map_err(|error| format!("read trajectory_metadata_blob: {error}"))?;
    Ok(match value {
        Some(rusqlite::types::Value::Blob(bytes)) => Some(bytes),
        Some(rusqlite::types::Value::Text(bytes)) => Some(bytes.into_bytes()),
        Some(rusqlite::types::Value::Null) | None => None,
        Some(rusqlite::types::Value::Integer(number)) => Some(number.to_string().into_bytes()),
        Some(rusqlite::types::Value::Real(number)) => Some(number.to_string().into_bytes()),
    })
}

pub(crate) fn read_trajectory_project_id(conn: &Connection) -> Option<String> {
    let blob = read_trajectory_blob(conn).ok()??;
    read_project_id(&blob)
}

pub(crate) fn patch_trajectory_blob_table(
    conn: &Connection,
    target_surface: u64,
    strip_f12: bool,
    project_id_override: Option<&str>,
) -> Result<usize, String> {
    use crate::proto_wire::patch_trajectory_metadata_blob;
    let column = trajectory_blob_column(conn)?;
    let quoted = quote_ident(&column);
    let with_rowid = format!("SELECT rowid, {quoted} FROM trajectory_metadata_blob");
    let mut patched: Vec<(Option<i64>, Vec<u8>)> = Vec::new();
    if let Ok(mut stmt) = conn.prepare(&with_rowid) {
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    match row.get_ref(1)? {
                        ValueRef::Blob(bytes) | ValueRef::Text(bytes) => bytes.to_vec(),
                        ValueRef::Integer(number) => number.to_string().into_bytes(),
                        ValueRef::Real(number) => number.to_string().into_bytes(),
                        ValueRef::Null => Vec::new(),
                    },
                ))
            })
            .map_err(|error| format!("read trajectory_metadata_blob rows: {error}"))?;
        for row in rows {
            let (rowid, blob) =
                row.map_err(|error| format!("read trajectory_metadata_blob row: {error}"))?;
            let updated = patch_trajectory_metadata_blob(
                &blob,
                target_surface,
                strip_f12,
                project_id_override,
            )?;
            patched.push((Some(rowid), updated));
        }
        for (rowid, blob) in &patched {
            conn.execute(
                &format!("UPDATE trajectory_metadata_blob SET {quoted} = ?1 WHERE rowid = ?2"),
                rusqlite::params![blob, rowid],
            )
            .map_err(|error| format!("update trajectory_metadata_blob: {error}"))?;
        }
    } else {
        let sql = format!("SELECT {quoted} FROM trajectory_metadata_blob");
        let mut stmt = conn
            .prepare(&sql)
            .map_err(|error| format!("read trajectory_metadata_blob rows: {error}"))?;
        let rows = stmt
            .query_map([], |row| match row.get_ref(0)? {
                ValueRef::Blob(bytes) | ValueRef::Text(bytes) => Ok(bytes.to_vec()),
                ValueRef::Integer(number) => Ok(number.to_string().into_bytes()),
                ValueRef::Real(number) => Ok(number.to_string().into_bytes()),
                ValueRef::Null => Ok(Vec::new()),
            })
            .map_err(|error| format!("read trajectory_metadata_blob rows: {error}"))?;
        for row in rows {
            let blob =
                row.map_err(|error| format!("read trajectory_metadata_blob row: {error}"))?;
            let updated = patch_trajectory_metadata_blob(
                &blob,
                target_surface,
                strip_f12,
                project_id_override,
            )?;
            patched.push((None, updated));
        }
        for (_, blob) in &patched {
            conn.execute(
                &format!("UPDATE trajectory_metadata_blob SET {quoted} = ?1"),
                [blob],
            )
            .map_err(|error| format!("update trajectory_metadata_blob: {error}"))?;
        }
    }
    Ok(patched.len())
}

pub(crate) fn conversation_step_count(conn: &Connection) -> Result<u64, String> {
    conn.query_row("SELECT COUNT(*) FROM steps", [], |row| row.get::<_, i64>(0))
        .map(|count| count.max(0) as u64)
        .map_err(|error| format!("count steps: {error}"))
}

fn resolve_cwd(
    workspace_uris: Option<&str>,
    project_id: Option<&str>,
    registry: &ProjectRegistry,
) -> Option<String> {
    if let Some(raw) = workspace_uris {
        if let Ok(value) = serde_json::from_str::<Value>(raw) {
            if let Some(items) = value.as_array() {
                for item in items {
                    if let Some(uri) = item.as_str() {
                        if let Some(path) = file_uri_to_path(uri) {
                            return Some(path);
                        }
                        if !uri.trim().is_empty() {
                            return Some(normalize_path_text(uri.trim()));
                        }
                    }
                }
            } else if let Some(uri) = value.as_str() {
                if let Some(path) = file_uri_to_path(uri) {
                    return Some(path);
                }
            }
        }
    }
    if let Some(id) = project_id {
        if let Some(entry) = registry.get(id) {
            return Some(entry.path.clone());
        }
    }
    None
}

/// List App sessions from the summaries database plus newly synced conversation
/// databases that the App has not indexed yet.
pub fn list_app_sessions(app_home: &Path, config_home: &Path) -> Vec<AppSessionSummary> {
    let summaries_db = app_home.join("conversation_summaries.db");
    if !summaries_db.is_file() {
        return Vec::new();
    }
    let registry = load_project_registry(config_home);
    let mut by_id: BTreeMap<String, AppSessionSummary> = BTreeMap::new();
    if let Ok(conn) = open_read_only(&summaries_db) {
        let sql = "SELECT conversation_id, title, preview, step_count, last_modified_time, \
                   workspace_uris, status, project_id, not_fully_idle \
                   FROM conversation_summaries \
                   WHERE app_data_dir = 'antigravity' AND nesting_depth = 0 \
                   AND (parent_conversation_id IS NULL OR parent_conversation_id = '') \
                   AND killed = 0";
        if let Ok(mut stmt) = conn.prepare(sql) {
            if let Ok(rows) = stmt.query_map([], |row| {
                let id = sqlite_string(row.get_ref(0)?).unwrap_or_default();
                let title = sqlite_string(row.get_ref(1)?)
                    .map(|text| text.trim().to_string())
                    .filter(|text| !text.is_empty());
                let preview = sqlite_string(row.get_ref(2)?)
                    .map(|text| text.trim().to_string())
                    .filter(|text| !text.is_empty());
                let step_count = sqlite_i64(row.get_ref(3)?).max(0) as u64;
                let updated_at = sqlite_timestamp_ms(row.get_ref(4)?);
                let workspace_uris = sqlite_string(row.get_ref(5)?)
                    .map(|text| text.trim().to_string())
                    .filter(|text| !text.is_empty());
                let status = sqlite_string(row.get_ref(6)?)
                    .map(|text| text.trim().to_string())
                    .filter(|text| !text.is_empty());
                let project_id = sqlite_string(row.get_ref(7)?)
                    .map(|text| text.trim().to_string())
                    .filter(|text| !text.is_empty());
                let not_fully_idle = sqlite_i64(row.get_ref(8)?) != 0;
                Ok((
                    id,
                    title,
                    preview,
                    step_count,
                    updated_at,
                    workspace_uris,
                    status,
                    project_id,
                    not_fully_idle,
                ))
            }) {
                for row in rows.flatten() {
                    let (
                        id,
                        row_title,
                        preview,
                        step_count,
                        updated_at,
                        workspace_uris,
                        status,
                        project_id,
                        not_fully_idle,
                    ) = row;
                    if id.is_empty() {
                        continue;
                    }
                    let db_path = app_home.join("conversations").join(format!("{id}.db"));
                    let running_step = has_running_step(&db_path);
                    let gui_running = status.as_deref() == Some("CASCADE_RUN_STATUS_RUNNING")
                        || not_fully_idle
                        || running_step;
                    let annotation = parse_annotation_pbtxt(
                        &app_home.join("annotations").join(format!("{id}.pbtxt")),
                    );
                    let cwd =
                        resolve_cwd(workspace_uris.as_deref(), project_id.as_deref(), &registry);
                    let summary = AppSessionSummary {
                        id: id.clone(),
                        conversation_id: id.clone(),
                        title: annotation.title.or(row_title),
                        preview,
                        step_count,
                        updated_at,
                        cwd,
                        workspace_uris,
                        status,
                        project_id,
                        not_fully_idle,
                        gui_running,
                        archived: annotation.archived,
                    };
                    by_id.insert(id, summary);
                }
            }
        }
    }
    if let Ok(entries) = fs::read_dir(app_home.join("conversations")) {
        let mut paths: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("db"))
            .collect();
        paths.sort();
        for path in paths {
            let Some(id) = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .map(str::to_string)
            else {
                continue;
            };
            if id.is_empty() || by_id.contains_key(&id) {
                continue;
            }
            let Ok(conn) = open_read_only(&path) else {
                continue;
            };
            let step_count = conversation_step_count(&conn).unwrap_or(0);
            let project_id = read_trajectory_project_id(&conn);
            let annotation =
                parse_annotation_pbtxt(&app_home.join("annotations").join(format!("{id}.pbtxt")));
            let cwd = project_id
                .as_deref()
                .and_then(|pid| registry.get(pid))
                .map(|entry| entry.path.clone());
            let updated_at = fs::metadata(&path)
                .ok()
                .and_then(|meta| meta.modified().ok())
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map(|duration| duration.as_millis() as i64)
                .unwrap_or(0);
            let gui_running = has_running_step(&path);
            let summary = AppSessionSummary {
                id: id.clone(),
                conversation_id: id.clone(),
                title: annotation.title,
                preview: None,
                step_count,
                updated_at,
                cwd,
                workspace_uris: None,
                status: None,
                project_id,
                not_fully_idle: false,
                gui_running,
                archived: annotation.archived,
            };
            by_id.insert(id, summary);
        }
    }
    let mut sessions: Vec<AppSessionSummary> = by_id.into_values().collect();
    sessions.sort_by(|left, right| {
        right
            .updated_at
            .cmp(&left.updated_at)
            .then_with(|| left.id.cmp(&right.id))
    });
    sessions
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppThought {
    pub seq: i64,
    pub time: i64,
    pub turn: u32,
    pub text: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UsageTotals {
    pub input: u64,
    pub cache_read: u64,
    pub output: u64,
    pub thought: u64,
    pub total: u64,
}

#[derive(Debug, Clone, Default)]
pub struct AppTranscriptSnapshot {
    pub records: Vec<Record>,
    pub thoughts: Vec<AppThought>,
    pub usage: UsageTotals,
    pub input_tokens: u64,
    pub cache_read_tokens: u64,
    pub output_tokens: u64,
    pub thought_tokens: u64,
    pub total_tokens: u64,
    pub turn_usage: HashMap<u32, u64>,
    pub turns: u32,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub in_turn: bool,
    pub in_flight_running: bool,
}

fn parse_timestamp(value: &Value) -> i64 {
    let raw = value
        .get("created_at")
        .or_else(|| value.get("createdAt"))
        .or_else(|| value.get("timestamp"));
    match raw {
        Some(Value::Number(number)) => {
            if let Some(ms) = number.as_i64() {
                if ms > 10_000_000_000 {
                    ms
                } else {
                    ms.saturating_mul(1000)
                }
            } else {
                0
            }
        }
        Some(Value::String(text)) => chrono::DateTime::parse_from_rfc3339(text.trim())
            .map(|time| time.timestamp_millis())
            .unwrap_or(0),
        _ => 0,
    }
}

fn extract_user_text(raw: &str) -> String {
    if let Some(start) = raw.find("<USER_REQUEST>") {
        let after = &raw[start + "<USER_REQUEST>".len()..];
        if let Some(end) = after.find("</USER_REQUEST>") {
            return after[..end].trim().to_string();
        }
        return after.trim().to_string();
    }
    let mut text = raw.to_string();
    while let Some(start) = text.find("<ADDITIONAL_METADATA>") {
        if let Some(rel_end) = text[start..].find("</ADDITIONAL_METADATA>") {
            let end = start + rel_end + "</ADDITIONAL_METADATA>".len();
            text.replace_range(start..end, "");
        } else {
            break;
        }
    }
    text.trim().to_string()
}

fn strip_generic_metadata(text: &str) -> String {
    let mut rest = text;
    loop {
        if let Some(newline) = rest.find('\n') {
            let line = rest[..newline].trim();
            if line.starts_with("Created At:") || line.starts_with("Completed At:") {
                rest = &rest[newline + 1..];
                continue;
            }
        } else {
            let line = rest.trim();
            if line.starts_with("Created At:") || line.starts_with("Completed At:") {
                return String::new();
            }
        }
        break;
    }
    rest.to_string()
}

fn value_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Array(items) => {
            let mut out = String::new();
            for item in items {
                if let Some(text) = item
                    .get("text")
                    .or_else(|| item.get("content"))
                    .and_then(Value::as_str)
                {
                    out.push_str(text);
                }
            }
            if out.is_empty() {
                None
            } else {
                Some(out)
            }
        }
        _ => None,
    }
}

fn content_text(value: &Value) -> Option<String> {
    value
        .get("content")
        .and_then(value_text)
        .or_else(|| value.get("text").and_then(value_text))
}

fn token_field(value: &Value, names: &[&str]) -> u64 {
    for name in names {
        if let Some(number) = value.get(*name).and_then(Value::as_u64) {
            return number;
        }
    }
    0
}

fn split_model_effort(model: &str) -> Option<(String, String)> {
    for effort in ["xhigh", "medium", "high", "low"] {
        let suffix = format!("-{effort}");
        if let Some(base) = model.strip_suffix(&suffix) {
            if !base.is_empty() {
                return Some((base.to_string(), effort.to_string()));
            }
        }
    }
    None
}

fn finish_open_turn(snapshot: &mut AppTranscriptSnapshot, turn: u32, time: i64) {
    if snapshot.in_turn {
        let seq = snapshot.records.len() as i64 + 1;
        snapshot.records.push(Record::message(
            seq,
            time,
            Some(turn),
            RecordKind::TurnEnd,
            "end_turn".to_string(),
        ));
        snapshot.in_turn = false;
        snapshot.turns = snapshot.turns.saturating_add(1);
    }
}

fn track_step_index(value: &Value, max_step: &mut i64) {
    for key in ["step_index", "stepIndex", "step_idx", "idx"] {
        if let Some(number) = value.get(key).and_then(Value::as_i64) {
            if number > *max_step {
                *max_step = number;
            }
        }
    }
    for key in ["tool_calls", "toolCalls"] {
        if let Some(items) = value.get(key).and_then(Value::as_array) {
            for item in items {
                for field in ["step_index", "stepIndex", "step_idx", "idx"] {
                    if let Some(number) = item.get(field).and_then(Value::as_i64) {
                        if number > *max_step {
                            *max_step = number;
                        }
                    }
                }
            }
        }
    }
}

/// Parse the App transcript JSONL and active `steps.status = 2` rows.
pub fn read_app_transcript(app_home: &Path, cid: &str) -> Result<AppTranscriptSnapshot, String> {
    let transcript = app_home
        .join("brain")
        .join(cid)
        .join(".system_generated")
        .join("logs")
        .join("transcript.jsonl");
    if !transcript.is_file() {
        return Ok(AppTranscriptSnapshot::default());
    }
    let text = fs::read_to_string(&transcript)
        .map_err(|error| format!("read {}: {error}", transcript.display()))?;
    let mut snapshot = AppTranscriptSnapshot::default();
    let mut pending_calls: VecDeque<(String, String)> = VecDeque::new();
    let mut call_counter = 0u64;
    let mut current_turn = 0u32;
    let mut last_time = 0i64;
    let mut max_step_index = -1i64;

    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        track_step_index(&value, &mut max_step_index);
        let kind = value.get("type").and_then(Value::as_str).unwrap_or("");
        let time = parse_timestamp(&value);
        if time > 0 {
            last_time = time;
        }
        match kind {
            "USER_INPUT" => {
                if snapshot.in_turn {
                    finish_open_turn(
                        &mut snapshot,
                        current_turn,
                        if time > 0 { time } else { last_time },
                    );
                }
                current_turn = current_turn.saturating_add(1);
                let raw = content_text(&value)
                    .or_else(|| value.get("user_input").and_then(value_text))
                    .unwrap_or_default();
                let user_text = extract_user_text(&raw);
                let turn_start_seq = snapshot.records.len() as i64 + 1;
                snapshot.records.push(Record::message(
                    turn_start_seq,
                    if time > 0 { time } else { last_time },
                    Some(current_turn),
                    RecordKind::TurnStart,
                    String::new(),
                ));
                let message_seq = snapshot.records.len() as i64 + 1;
                snapshot.records.push(Record::message(
                    message_seq,
                    if time > 0 { time } else { last_time },
                    Some(current_turn),
                    RecordKind::UserMessage,
                    user_text,
                ));
                snapshot.in_turn = true;
            }
            "PLANNER_RESPONSE" => {
                if current_turn == 0 {
                    current_turn = 1;
                    let seq = snapshot.records.len() as i64 + 1;
                    snapshot.records.push(Record::message(
                        seq,
                        if time > 0 { time } else { last_time },
                        Some(current_turn),
                        RecordKind::TurnStart,
                        String::new(),
                    ));
                    snapshot.in_turn = true;
                }
                if let Some(model) = value
                    .get("model")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|model| !model.is_empty())
                {
                    snapshot.model = Some(model.to_string());
                    if let Some((base, effort)) = split_model_effort(model) {
                        snapshot.model = Some(base);
                        snapshot.effort = Some(effort);
                    }
                }
                if let Some(effort) = value
                    .get("effort")
                    .or_else(|| value.get("reasoning_effort"))
                    .or_else(|| value.get("thought_level"))
                    .or_else(|| value.get("thinking_level"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|effort| !effort.is_empty())
                {
                    snapshot.effort = Some(effort.to_string());
                }
                let input = token_field(&value, &["input_tokens", "inputTokens"]);
                let cache_read = token_field(
                    &value,
                    &["cache_read_tokens", "cacheReadTokens", "cachedReadTokens"],
                );
                let output = token_field(&value, &["output_tokens", "outputTokens"]);
                let thought = token_field(&value, &["thought_tokens", "thoughtTokens"]);
                let explicit_total = token_field(&value, &["total_tokens", "totalTokens"]);
                let total = if explicit_total > 0 {
                    explicit_total
                } else {
                    input
                        .saturating_add(cache_read)
                        .saturating_add(output)
                        .saturating_add(thought)
                };
                snapshot.input_tokens = snapshot.input_tokens.saturating_add(input);
                snapshot.cache_read_tokens = snapshot.cache_read_tokens.saturating_add(cache_read);
                snapshot.output_tokens = snapshot.output_tokens.saturating_add(output);
                snapshot.thought_tokens = snapshot.thought_tokens.saturating_add(thought);
                snapshot.total_tokens = snapshot.total_tokens.saturating_add(total);
                if current_turn > 0 {
                    *snapshot.turn_usage.entry(current_turn).or_insert(0) = snapshot
                        .turn_usage
                        .get(&current_turn)
                        .copied()
                        .unwrap_or(0)
                        .saturating_add(total);
                }
                let thinking = value
                    .get("thinking")
                    .and_then(value_text)
                    .filter(|text| !text.is_empty());
                if let Some(thinking) = thinking {
                    let seq = snapshot.records.len() as i64 + 1;
                    snapshot.thoughts.push(AppThought {
                        seq,
                        time: if time > 0 { time } else { last_time },
                        turn: current_turn,
                        text: thinking,
                    });
                }
                if let Some(content) = content_text(&value).filter(|text| !text.is_empty()) {
                    let seq = snapshot.records.len() as i64 + 1;
                    snapshot.records.push(Record::message(
                        seq,
                        if time > 0 { time } else { last_time },
                        Some(current_turn),
                        RecordKind::AssistantMessage,
                        content,
                    ));
                }
                let calls = value
                    .get("tool_calls")
                    .or_else(|| value.get("toolCalls"))
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                for item in calls {
                    call_counter += 1;
                    let name = item
                        .get("name")
                        .or_else(|| item.get("tool_name"))
                        .or_else(|| item.get("toolName"))
                        .and_then(Value::as_str)
                        .unwrap_or("tool")
                        .to_string();
                    let call_id = item
                        .get("call_id")
                        .or_else(|| item.get("callId"))
                        .or_else(|| item.get("tool_call_id"))
                        .or_else(|| item.get("toolCallId"))
                        .or_else(|| item.get("id"))
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .filter(|id| !id.is_empty())
                        .unwrap_or_else(|| format!("call-{call_counter}"));
                    let arguments = match item.get("args").or_else(|| item.get("arguments")) {
                        Some(Value::String(text)) => Some(text.clone()),
                        Some(other) if !other.is_null() => serde_json::to_string(other).ok(),
                        _ => None,
                    };
                    let seq = snapshot.records.len() as i64 + 1;
                    snapshot.records.push(Record {
                        seq,
                        time: if time > 0 { time } else { last_time },
                        turn: Some(current_turn),
                        step: None,
                        kind: RecordKind::ToolCall,
                        text: None,
                        tool: Some(ToolInfo {
                            call_id: call_id.clone(),
                            name: name.clone(),
                            arguments,
                            output: None,
                        }),
                    });
                    pending_calls.push_back((call_id, name));
                }
            }
            "GENERIC" => {
                let raw = value
                    .get("content")
                    .and_then(value_text)
                    .or_else(|| value.get("output").and_then(value_text))
                    .or_else(|| value.get("result").and_then(value_text))
                    .or_else(|| value.get("text").and_then(value_text))
                    .unwrap_or_default();
                let output = strip_generic_metadata(&raw);
                let (call_id, name) = pending_calls
                    .pop_front()
                    .unwrap_or_else(|| ("tool".to_string(), "tool".to_string()));
                let seq = snapshot.records.len() as i64 + 1;
                snapshot.records.push(Record {
                    seq,
                    time: if time > 0 { time } else { last_time },
                    turn: if current_turn > 0 {
                        Some(current_turn)
                    } else {
                        None
                    },
                    step: None,
                    kind: RecordKind::ToolResult,
                    text: None,
                    tool: Some(ToolInfo {
                        call_id,
                        name,
                        arguments: None,
                        output: Some(output),
                    }),
                });
            }
            "SYSTEM_MESSAGE" => {}
            _ => {}
        }
    }

    let db_path = app_home.join("conversations").join(format!("{cid}.db"));
    let mut running_max: Option<i64> = None;
    if db_path.is_file() {
        if let Ok(conn) = open_read_only(&db_path) {
            let mut stmt = conn
                .prepare("SELECT idx, step_type, status FROM steps WHERE status = 2 ORDER BY idx");
            if let Ok(stmt) = stmt.as_mut() {
                if let Ok(rows) = stmt.query_map([], |row| row.get::<_, i64>(0)) {
                    for idx in rows.flatten() {
                        snapshot.in_flight_running = true;
                        running_max = Some(running_max.map(|max| max.max(idx)).unwrap_or(idx));
                    }
                }
            }
        }
    }
    if snapshot.in_flight_running {
        if let Some(idx) = running_max {
            if idx > max_step_index {
                if !snapshot.in_turn {
                    if current_turn == 0 {
                        current_turn = 1;
                    }
                    let seq = snapshot.records.len() as i64 + 1;
                    snapshot.records.push(Record::message(
                        seq,
                        last_time,
                        Some(current_turn),
                        RecordKind::TurnStart,
                        String::new(),
                    ));
                    snapshot.in_turn = true;
                }
                let seq = snapshot.records.len() as i64 + 1;
                snapshot.records.push(Record {
                    seq,
                    time: last_time,
                    turn: Some(current_turn),
                    step: Some(idx.max(0) as u32),
                    kind: RecordKind::ToolCall,
                    text: Some("Running in Antigravity desktop…".to_string()),
                    tool: Some(ToolInfo {
                        call_id: format!("running-step-{idx}"),
                        name: "running_step".to_string(),
                        arguments: None,
                        output: None,
                    }),
                });
            }
        }
    } else {
        finish_open_turn(&mut snapshot, current_turn, last_time);
    }
    snapshot.usage = UsageTotals {
        input: snapshot.input_tokens,
        cache_read: snapshot.cache_read_tokens,
        output: snapshot.output_tokens,
        thought: snapshot.thought_tokens,
        total: snapshot.total_tokens,
    };
    Ok(snapshot)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_conversation_db(path: &Path, user_version: i64, step_format: i64) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(&format!(
            "PRAGMA user_version = {user_version};
             CREATE TABLE battle_mode_infos (id INTEGER PRIMARY KEY);
             CREATE TABLE executor_metadata (id INTEGER PRIMARY KEY);
             CREATE TABLE gen_metadata (id INTEGER PRIMARY KEY);
             CREATE TABLE parent_references (id INTEGER PRIMARY KEY);
             CREATE TABLE trajectory_meta (source INTEGER);
             CREATE TABLE trajectory_metadata_blob (blob BLOB);
             CREATE TABLE steps (idx INTEGER, step_type INTEGER, status INTEGER, step_format INTEGER);
             INSERT INTO trajectory_meta (source) VALUES (1);
             INSERT INTO trajectory_metadata_blob (blob) VALUES (X'');
             INSERT INTO steps (idx, step_type, status, step_format) VALUES (1, 1, 3, {step_format});"
        ))
        .unwrap();
    }

    #[test]
    fn schema_check_requires_version_tables_and_plaintext_steps() {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("c.db");
        create_conversation_db(&db, 1, 0);
        let check = verify_conversation_db_schema(&db).unwrap();
        assert_eq!(check.user_version, 1);
        assert_eq!(check.fingerprint.len(), 16);
        assert_eq!(check.tables.len(), EXPECTED_TABLES.len());

        let bad_version = temp.path().join("bad-version.db");
        create_conversation_db(&bad_version, 2, 0);
        assert!(verify_conversation_db_schema(&bad_version).is_err());

        let encrypted = temp.path().join("encrypted.db");
        create_conversation_db(&encrypted, 1, 7);
        assert!(verify_conversation_db_schema(&encrypted).is_err());
    }

    #[test]
    fn project_registry_decodes_file_uris_and_excludes_default_cli() {
        let temp = tempfile::tempdir().unwrap();
        let projects = temp.path().join("config/projects");
        fs::create_dir_all(&projects).unwrap();
        fs::write(
            projects.join("p1.json"),
            r#"{"id":"proj-a","name":"My Project","projectResources":{"resources":[{"gitFolder":{"folderUri":"file:///tmp/My%20Project/"}}]}}"#,
        )
        .unwrap();
        fs::write(
            projects.join("default.json"),
            r#"{"id":"default-cli-project","name":"Default","projectResources":{"resources":[{"gitFolder":{"folderUri":"file:///tmp/default/"}}]}}"#,
        )
        .unwrap();
        let registry = load_project_registry(&temp.path().join("config"));
        assert_eq!(registry.projects().len(), 1);
        assert_eq!(
            registry.project_for_id("proj-a"),
            Some(("/tmp/My Project".to_string(), "My Project".to_string()))
        );
        assert_eq!(
            registry.project_id_for_cwd("/tmp/My Project").as_deref(),
            Some("proj-a")
        );
        assert!(registry.project_id_for_cwd("/tmp/default").is_none());
    }

    #[test]
    fn annotation_round_trip_preserves_unrelated_fields() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("annotations/c1.pbtxt");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            "last_user_view_time:{seconds: 123}\ntitle: \"Old \\\"name\\\"\"\narchived: true\n",
        )
        .unwrap();
        let parsed = parse_annotation_pbtxt(&path);
        assert_eq!(parsed.title.as_deref(), Some("Old \"name\""));
        assert!(parsed.archived);
        write_annotation_pbtxt(&path, Some("New\nTitle"), Some(false)).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("last_user_view_time:{seconds: 123}"));
        assert!(text.contains("archived: false"));
        let parsed = parse_annotation_pbtxt(&path);
        assert_eq!(parsed.title.as_deref(), Some("New\nTitle"));
        assert!(!parsed.archived);
    }

    #[test]
    fn single_line_annotation_preserves_siblings_and_reads_inline_fields() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("annotations/c1.pbtxt");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            "title:\"Mizar CLI Sync Test\"  archived:true  last_user_view_time:{seconds:1798543681  nanos:912000000}",
        )
        .unwrap();
        let parsed = parse_annotation_pbtxt(&path);
        assert_eq!(parsed.title.as_deref(), Some("Mizar CLI Sync Test"));
        assert!(parsed.archived);

        write_annotation_pbtxt(&path, Some("Renamed"), Some(false)).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("last_user_view_time:{seconds:1798543681  nanos:912000000}"));
        let parsed = parse_annotation_pbtxt(&path);
        assert_eq!(parsed.title.as_deref(), Some("Renamed"));
        assert!(!parsed.archived);
    }

    #[test]
    fn list_app_sessions_parses_text_timestamps_and_sorts_newest_first() {
        let temp = tempfile::tempdir().unwrap();
        let app_home = temp.path().join("antigravity");
        fs::create_dir_all(&app_home).unwrap();
        let conn = Connection::open(app_home.join("conversation_summaries.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE conversation_summaries (
                conversation_id TEXT, title TEXT, preview TEXT, step_count INTEGER,
                last_modified_time, workspace_uris TEXT, status TEXT,
                project_id TEXT, not_fully_idle INTEGER, app_data_dir TEXT,
                nesting_depth INTEGER, parent_conversation_id TEXT, killed INTEGER
            );",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO conversation_summaries VALUES
                (?1, 'Older', '', 1, '2026-12-29 10:30:29.000000+00:00', '', 'CASCADE_RUN_STATUS_IDLE', '', 0, 'antigravity', 0, '', 0),
                (?2, 'Newer', '', 2, '2026-12-29 11:30:29.573428+00:00', '', 'CASCADE_RUN_STATUS_IDLE', '', 0, 'antigravity', 0, '', 0)",
            rusqlite::params!["older", "newer"],
        )
        .unwrap();
        drop(conn);
        let sessions = list_app_sessions(&app_home, &temp.path().join("config"));
        assert_eq!(sessions.len(), 2);
        let expected = chrono::DateTime::parse_from_rfc3339("2026-12-29T11:30:29.573428+00:00")
            .unwrap()
            .timestamp_millis();
        assert!(expected > 1_790_000_000_000);
        assert_eq!(sessions[0].id, "newer");
        assert_eq!(sessions[0].updated_at, expected);
        assert_eq!(sessions[1].id, "older");
        assert!(sessions[0].updated_at > sessions[1].updated_at);
    }

    #[test]
    fn transcript_parser_projects_messages_tools_usage_and_running_step() {
        let temp = tempfile::tempdir().unwrap();
        let app_home = temp.path().join("antigravity");
        let logs = app_home.join("brain/c1/.system_generated/logs");
        fs::create_dir_all(&logs).unwrap();
        fs::create_dir_all(app_home.join("conversations")).unwrap();
        let body = "\
{\"type\":\"SYSTEM_MESSAGE\",\"content\":\"ignored\"}\n\
{\"type\":\"USER_INPUT\",\"created_at\":\"2026-10-27T09:00:00Z\",\"content\":\"<USER_REQUEST>Hi</USER_REQUEST>\"}\n\
{\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"2026-10-27T09:00:01Z\",\"step_index\":1,\"model\":\"gemini-4-neon-high\",\"thinking\":\"ponder\",\"content\":\"Hello\",\"input_tokens\":10,\"cache_read_tokens\":2,\"output_tokens\":3,\"tool_calls\":[{\"name\":\"run\",\"args\":{\"cmd\":\"ls\"}}]}\n\
{\"type\":\"GENERIC\",\"created_at\":\"2026-10-27T09:00:02Z\",\"step_index\":2,\"content\":\"Created At: 1\\nCompleted At: 2\\nfile.txt\"}\n";
        fs::write(logs.join("transcript.jsonl"), body).unwrap();
        let snap = read_app_transcript(&app_home, "c1").unwrap();
        assert_eq!(snap.turns, 1);
        assert!(!snap.in_flight_running);
        assert_eq!(snap.model.as_deref(), Some("gemini-4-neon"));
        assert_eq!(snap.effort.as_deref(), Some("high"));
        assert!(snap
            .records
            .iter()
            .any(|record| record.kind == RecordKind::AssistantMessage
                && record.text.as_deref() == Some("Hello")));
        assert!(snap
            .records
            .iter()
            .any(|record| record.kind == RecordKind::ToolResult
                && record.tool.as_ref().unwrap().output.as_deref() == Some("file.txt")));
        assert_eq!(snap.total_tokens, 15);
        assert_eq!(snap.turn_usage.get(&1), Some(&15));

        // Running step newer than the transcript appends a placeholder.
        create_conversation_db(&app_home.join("conversations/c1.db"), 1, 0);
        let conn = Connection::open(app_home.join("conversations/c1.db")).unwrap();
        conn.execute(
            "INSERT INTO steps (idx, step_type, status, step_format) VALUES (5, 1, 2, 0)",
            [],
        )
        .unwrap();
        let snap = read_app_transcript(&app_home, "c1").unwrap();
        assert!(snap.in_flight_running);
        assert!(snap.records.iter().any(|record| {
            record.kind == RecordKind::ToolCall
                && record
                    .tool
                    .as_ref()
                    .map(|tool| tool.name == "running_step")
                    .unwrap_or(false)
        }));
    }
}
