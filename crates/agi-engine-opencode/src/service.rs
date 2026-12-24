//! Discovery and the small HTTP surface the probe needs.
//!
//! OpenCode's desktop app and TUI share one background server. Its address and
//! password live in `service.json` under the state directory; every request is
//! HTTP Basic with the fixed user name `opencode`. The probe only needs a
//! handful of routes, so this module stays a thin client rather than a generated
//! OpenAPI client.

use std::path::PathBuf;
use std::time::Duration;

use futures_util::StreamExt;
use reqwest::{Method, RequestBuilder};
use serde_json::{json, Value};

/// How many pages a session message walk may read before it gives up.
const MAX_MESSAGE_PAGES: usize = 64;
/// How much of an error body is kept in a message.
const ERROR_BODY_LIMIT: usize = 320;

#[derive(Debug, thiserror::Error)]
pub enum ServiceError {
    #[error("no OpenCode service file found (tried: {tried:?}); set OPENCODE_SERVICE_FILE or pass --url and a password")]
    NoServiceFile { tried: Vec<PathBuf> },
    #[error("could not read the OpenCode service file at {path}: {source}")]
    ServiceFile {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("the OpenCode service file at {path} is not valid JSON: {source}")]
    ServiceFileJson {
        path: PathBuf,
        source: serde_json::Error,
    },
    #[error("the OpenCode service file at {path} does not contain {field}")]
    ServiceFileField { path: PathBuf, field: &'static str },
    #[error("both --url and a password are required, or neither")]
    IncompleteOverride,
    #[error("could not build the HTTP client: {0}")]
    Client(String),
    #[error("HTTP {status} from {method} {path}: {body}")]
    Http {
        method: String,
        path: String,
        status: u16,
        body: String,
    },
    #[error("request to {path} failed: {source}")]
    Request {
        path: String,
        source: reqwest::Error,
    },
    #[error("the response from {path} was not the expected JSON: {source}")]
    Json {
        path: String,
        source: serde_json::Error,
    },
}

/// One authenticated client for the local OpenCode server.
#[derive(Clone)]
pub struct Service {
    base_url: String,
    password: String,
    client: reqwest::Client,
}

impl std::fmt::Debug for Service {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Service")
            .field("base_url", &self.base_url)
            .field("password", &"<redacted>")
            .finish()
    }
}

impl Service {
    /// Use an explicit server, for a standalone or remote instance.
    pub fn new(
        base_url: impl Into<String>,
        password: impl Into<String>,
    ) -> Result<Self, ServiceError> {
        let base_url = base_url.into().trim_end_matches('/').to_string();
        if base_url.is_empty() {
            return Err(ServiceError::IncompleteOverride);
        }
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .build()
            .map_err(|error| ServiceError::Client(error.to_string()))?;
        Ok(Self {
            base_url,
            password: password.into(),
            client,
        })
    }

    /// Read the shared service registration written by the OpenCode app.
    pub fn from_file() -> Result<Self, ServiceError> {
        let tried = service_file_candidates();
        let path = tried.iter().find(|path| path.is_file()).cloned().ok_or(
            ServiceError::NoServiceFile {
                tried: tried.clone(),
            },
        )?;
        let text = std::fs::read_to_string(&path).map_err(|source| ServiceError::ServiceFile {
            path: path.clone(),
            source,
        })?;
        let file: ServiceFile =
            serde_json::from_str(&text).map_err(|source| ServiceError::ServiceFileJson {
                path: path.clone(),
                source,
            })?;
        let url = file.url.ok_or(ServiceError::ServiceFileField {
            path: path.clone(),
            field: "url",
        })?;
        let password = file.password.ok_or(ServiceError::ServiceFileField {
            path,
            field: "password",
        })?;
        Self::new(url, password)
    }

    /// Either an explicit server or the shared registration.
    pub fn discover(url: Option<String>, password: Option<String>) -> Result<Self, ServiceError> {
        match (url, password) {
            (Some(url), Some(password)) => Self::new(url, password),
            (None, None) => Self::from_file(),
            _ => Err(ServiceError::IncompleteOverride),
        }
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// `GET /api/info`.
    pub async fn info(&self) -> Result<Value, ServiceError> {
        self.get_json("/api/info").await
    }

    /// `GET /api/session/{id}`, with the `{data: ...}` envelope removed.
    pub async fn session(&self, session_id: &str) -> Result<Value, ServiceError> {
        let value = self.get_json(&format!("/api/session/{session_id}")).await?;
        Ok(unwrap_data(value))
    }

    /// `POST /api/session` with a caller-owned identity and a scratch ruleset.
    pub async fn create_session(
        &self,
        session_id: &str,
        title: &str,
        directory: Option<&str>,
        permissions: Value,
    ) -> Result<Value, ServiceError> {
        let mut body = json!({
            "id": session_id,
            "title": title,
            "permissions": permissions,
        });
        if let Some(directory) = directory {
            body["location"] = json!({ "directory": directory });
        }
        let value = self.post_json("/api/session", &body).await?;
        Ok(unwrap_data(value))
    }

    /// `POST /api/session/{id}/prompt` and return the accepted inbox item.
    pub async fn prompt(
        &self,
        session_id: &str,
        message_id: &str,
        text: &str,
        delivery: &str,
    ) -> Result<Value, ServiceError> {
        self.prompt_with_files(session_id, message_id, text, &[], delivery)
            .await
    }

    /// A prompt carrying file attachments.
    pub async fn prompt_with_files(
        &self,
        session_id: &str,
        message_id: &str,
        text: &str,
        files: &[Value],
        delivery: &str,
    ) -> Result<Value, ServiceError> {
        let mut body = json!({
            "id": message_id,
            "text": text,
            "delivery": delivery,
        });
        if !files.is_empty() {
            body["files"] = json!(files);
        }
        let value = self
            .post_json(&format!("/api/session/{session_id}/prompt"), &body)
            .await?;
        Ok(unwrap_data(value))
    }

    /// Read every message in the session, oldest first.
    pub async fn messages(&self, session_id: &str) -> Result<Vec<Value>, ServiceError> {
        let mut all = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen_cursors = std::collections::HashSet::new();
        for _ in 0..MAX_MESSAGE_PAGES {
            // The first page chooses the order; a cursor already carries its
            // direction, and OpenCode rejects `order` alongside a cursor.
            let mut path = match &cursor {
                None => format!("/api/session/{session_id}/message?limit=200&order=asc"),
                Some(_) => format!("/api/session/{session_id}/message?limit=200"),
            };
            if let Some(cursor) = &cursor {
                path.push_str("&cursor=");
                path.push_str(&encode_query(cursor));
            }
            let page = self.get_json(&path).await?;
            if let Some(data) = page.get("data").and_then(Value::as_array) {
                all.extend(data.iter().cloned());
            }
            let next = page
                .pointer("/cursor/next")
                .and_then(Value::as_str)
                .map(str::to_owned);
            match next {
                Some(next) if seen_cursors.insert(next.clone()) => cursor = Some(next),
                _ => break,
            }
        }
        Ok(all)
    }

    /// Every session, optionally the archived side.
    pub async fn list_sessions(&self, archived: bool) -> Result<Vec<Value>, ServiceError> {
        let mut all = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen_cursors = std::collections::HashSet::new();
        for _ in 0..MAX_MESSAGE_PAGES {
            let mut path = match &cursor {
                None => format!(
                    "/api/session?limit=200&archived={}",
                    if archived { "true" } else { "false" }
                ),
                Some(_) => "/api/session?limit=200".to_string(),
            };
            if let Some(cursor) = &cursor {
                path.push_str("&cursor=");
                path.push_str(&encode_query(cursor));
            }
            let page = self.get_json(&path).await?;
            if let Some(data) = page.get("data").and_then(Value::as_array) {
                all.extend(data.iter().cloned());
            }
            let next = page
                .pointer("/cursor/next")
                .and_then(Value::as_str)
                .map(str::to_owned);
            match next {
                Some(next) if seen_cursors.insert(next.clone()) => cursor = Some(next),
                _ => break,
            }
        }
        Ok(all)
    }

    /// Every project OpenCode knows about.
    pub async fn list_projects(&self) -> Result<Vec<Value>, ServiceError> {
        let value = self.get_json("/api/project").await?;
        Ok(array_or_data(value))
    }

    /// Every model the server offers.
    pub async fn list_models(&self) -> Result<Vec<Value>, ServiceError> {
        let value = self.get_json("/api/model").await?;
        Ok(value
            .get("data")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    /// Every agent the server offers.
    pub async fn list_agents(&self) -> Result<Vec<Value>, ServiceError> {
        let value = self.get_json("/api/agent").await?;
        Ok(value
            .get("data")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    /// The context-window reading for one session.
    pub async fn context_usage(&self, session_id: &str) -> Result<Value, ServiceError> {
        let value = self
            .get_json(&format!(
                "/api/experimental/session/{session_id}/context/usage"
            ))
            .await?;
        Ok(unwrap_data(value))
    }

    /// Patch mutable session properties (title, permissions, archived).
    pub async fn update_session(
        &self,
        session_id: &str,
        patch: &Value,
    ) -> Result<Value, ServiceError> {
        let value = self
            .patch_json(&format!("/api/session/{session_id}"), patch)
            .await?;
        Ok(unwrap_data(value))
    }

    /// Switch the session model.
    pub async fn switch_model(&self, session_id: &str, model: &Value) -> Result<(), ServiceError> {
        self.post_json(
            &format!("/api/session/{session_id}/model"),
            &json!({ "model": model }),
        )
        .await?;
        Ok(())
    }

    /// Switch the session agent.
    pub async fn switch_agent(&self, session_id: &str, agent: &str) -> Result<(), ServiceError> {
        self.post_json(
            &format!("/api/session/{session_id}/agent"),
            &json!({ "agent": agent }),
        )
        .await?;
        Ok(())
    }

    /// Compact the session context.
    pub async fn compact(&self, session_id: &str) -> Result<(), ServiceError> {
        self.post_json(&format!("/api/session/{session_id}/compact"), &json!({}))
            .await?;
        Ok(())
    }

    /// Fork a session, optionally before one message.
    pub async fn fork(
        &self,
        session_id: &str,
        before: Option<&str>,
    ) -> Result<Value, ServiceError> {
        let body = match before {
            Some(before) => json!({ "before": before }),
            None => json!({}),
        };
        let value = self
            .post_json(&format!("/api/session/{session_id}/fork"), &body)
            .await?;
        Ok(unwrap_data(value))
    }

    /// Create a session and let OpenCode mint its id.
    pub async fn create_session_auto(
        &self,
        title: &str,
        directory: Option<&str>,
        permissions: Value,
    ) -> Result<Value, ServiceError> {
        let mut body = json!({
            "title": title,
            "permissions": permissions,
        });
        if let Some(directory) = directory {
            body["location"] = json!({ "directory": directory });
        }
        let value = self.post_json("/api/session", &body).await?;
        Ok(unwrap_data(value))
    }

    /// Pending forms for one location.
    pub async fn pending_forms(&self, directory: &str) -> Result<Vec<Value>, ServiceError> {
        let path = format!(
            "/api/form?location%5Bdirectory%5D={}",
            encode_query(directory)
        );
        let value = self.get_json(&path).await?;
        Ok(value
            .get("data")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    /// Answer one form.
    pub async fn reply_form(
        &self,
        session_id: &str,
        form_id: &str,
        answer: &Value,
    ) -> Result<(), ServiceError> {
        self.post_json(
            &format!("/api/session/{session_id}/form/{form_id}/reply"),
            &json!({ "answer": answer }),
        )
        .await?;
        Ok(())
    }

    /// One-shot text generation in the session's context.
    pub async fn generate_text(
        &self,
        session_id: &str,
        prompt: &str,
    ) -> Result<Value, ServiceError> {
        let value = self
            .post_json(
                &format!("/api/session/{session_id}/generate"),
                &json!({ "prompt": prompt }),
            )
            .await?;
        Ok(unwrap_data(value))
    }

    /// `GET /api/session/active`; the map of sessions whose agent is running.
    pub async fn active_sessions(&self) -> Result<Value, ServiceError> {
        let value = self.get_json("/api/session/active").await?;
        Ok(unwrap_data(value))
    }

    /// Pending permissions for one location. The query uses OpenCode's
    /// `location[directory]` deep-object spelling.
    pub async fn pending_permissions(&self, directory: &str) -> Result<Vec<Value>, ServiceError> {
        let path = format!(
            "/api/permission/request?location%5Bdirectory%5D={}",
            encode_query(directory)
        );
        let value = self.get_json(&path).await?;
        Ok(value
            .get("data")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    /// Answer one permission request with `once`, `always`, or `reject`.
    pub async fn reply_permission(
        &self,
        session_id: &str,
        request_id: &str,
        decision: &str,
    ) -> Result<(), ServiceError> {
        self.post_json(
            &format!("/api/session/{session_id}/permission/{request_id}/reply"),
            &json!({ "decision": decision }),
        )
        .await?;
        Ok(())
    }

    /// Stop the running turn, best effort.
    pub async fn interrupt(&self, session_id: &str) -> Result<(), ServiceError> {
        self.post_json(&format!("/api/session/{session_id}/interrupt"), &json!({}))
            .await?;
        Ok(())
    }

    /// Remove the scratch session, best effort.
    pub async fn delete_session(&self, session_id: &str) -> Result<(), ServiceError> {
        let path = format!("/api/session/{session_id}");
        let url = format!("{}{}", self.base_url, path);
        let response = self
            .request(Method::DELETE, &url)
            .send()
            .await
            .map_err(|source| ServiceError::Request {
                path: path.clone(),
                source,
            })?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(ServiceError::Http {
                method: "DELETE".to_string(),
                path,
                status: status.as_u16(),
                body: brief(&body),
            });
        }
        Ok(())
    }

    /// Subscribe to the global event stream. The task forwards each decoded
    /// event into a bounded channel and reports stream failures as
    /// `probe.stream_error` events, so the probe can time out with a reason.
    pub fn spawn_events(
        &self,
    ) -> (
        tokio::task::JoinHandle<()>,
        tokio::sync::mpsc::Receiver<Value>,
    ) {
        let (tx, rx) = tokio::sync::mpsc::channel(1024);
        let client = self.client.clone();
        let url = format!("{}/api/event", self.base_url);
        let password = self.password.clone();
        let handle = tokio::spawn(async move {
            let response = client
                .get(&url)
                .header(reqwest::header::ACCEPT, "text/event-stream")
                .basic_auth("opencode", Some(password.as_str()))
                .send()
                .await;
            let response = match response {
                Ok(response) if response.status().is_success() => response,
                Ok(response) => {
                    let status = response.status();
                    let _ = tx
                        .send(json!({
                            "type": "probe.stream_error",
                            "message": format!("HTTP {status} from /api/event"),
                        }))
                        .await;
                    return;
                }
                Err(error) => {
                    let _ = tx
                        .send(json!({
                            "type": "probe.stream_error",
                            "message": error.to_string(),
                        }))
                        .await;
                    return;
                }
            };
            let mut stream = response.bytes_stream();
            let mut buffer: Vec<u8> = Vec::new();
            while let Some(chunk) = stream.next().await {
                let chunk = match chunk {
                    Ok(chunk) => chunk,
                    Err(error) => {
                        let _ = tx
                            .send(json!({
                                "type": "probe.stream_error",
                                "message": error.to_string(),
                            }))
                            .await;
                        return;
                    }
                };
                buffer.extend_from_slice(&chunk);
                while let Some(end) = frame_end(&buffer) {
                    let frame: Vec<u8> = buffer.drain(..end).collect();
                    if let Some(event) = parse_sse_frame(&frame) {
                        if tx.send(event).await.is_err() {
                            return;
                        }
                    }
                }
            }
            let _ = tx.send(json!({ "type": "probe.stream_end" })).await;
        });
        (handle, rx)
    }

    fn request(&self, method: Method, url: &str) -> RequestBuilder {
        self.client
            .request(method, url)
            .basic_auth("opencode", Some(self.password.as_str()))
    }

    async fn get_json(&self, path: &str) -> Result<Value, ServiceError> {
        let url = format!("{}{}", self.base_url, path);
        let response = self
            .request(Method::GET, &url)
            .send()
            .await
            .map_err(|source| ServiceError::Request {
                path: path.to_string(),
                source,
            })?;
        let status = response.status();
        let body = response
            .text()
            .await
            .map_err(|source| ServiceError::Request {
                path: path.to_string(),
                source,
            })?;
        if !status.is_success() {
            return Err(ServiceError::Http {
                method: "GET".to_string(),
                path: path.to_string(),
                status: status.as_u16(),
                body: brief(&body),
            });
        }
        serde_json::from_str(&body).map_err(|source| ServiceError::Json {
            path: path.to_string(),
            source,
        })
    }

    async fn post_json(&self, path: &str, body: &Value) -> Result<Value, ServiceError> {
        self.write_json(Method::POST, path, body).await
    }

    async fn patch_json(&self, path: &str, body: &Value) -> Result<Value, ServiceError> {
        self.write_json(Method::PATCH, path, body).await
    }

    async fn write_json(
        &self,
        method: Method,
        path: &str,
        body: &Value,
    ) -> Result<Value, ServiceError> {
        let url = format!("{}{}", self.base_url, path);
        let response = self
            .request(method.clone(), &url)
            .json(body)
            .send()
            .await
            .map_err(|source| ServiceError::Request {
                path: path.to_string(),
                source,
            })?;
        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|source| ServiceError::Request {
                path: path.to_string(),
                source,
            })?;
        if !status.is_success() {
            return Err(ServiceError::Http {
                method: method.to_string(),
                path: path.to_string(),
                status: status.as_u16(),
                body: brief(&text),
            });
        }
        if text.trim().is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(&text).map_err(|source| ServiceError::Json {
            path: path.to_string(),
            source,
        })
    }
}

#[derive(Debug, serde::Deserialize)]
struct ServiceFile {
    url: Option<String>,
    password: Option<String>,
}

fn service_file_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(path) = std::env::var_os("OPENCODE_SERVICE_FILE") {
        out.push(PathBuf::from(path));
        return out;
    }
    if let Some(state) = std::env::var_os("XDG_STATE_HOME") {
        out.push(PathBuf::from(state).join("opencode/service.json"));
    }
    if let Some(home) = std::env::var_os("HOME") {
        out.push(PathBuf::from(&home).join(".local/state/opencode/service.json"));
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        out.push(PathBuf::from(&local).join("opencode/state/service.json"));
        out.push(PathBuf::from(&local).join("opencode/service.json"));
    }
    out
}

fn unwrap_data(value: Value) -> Value {
    match value {
        Value::Object(mut object) if object.contains_key("data") => {
            object.remove("data").unwrap_or(Value::Null)
        }
        other => other,
    }
}

fn array_or_data(value: Value) -> Vec<Value> {
    match value {
        Value::Array(items) => items,
        other => other
            .get("data")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
    }
}

fn brief(text: &str) -> String {
    let mut out: String = text.chars().take(ERROR_BODY_LIMIT).collect();
    if text.chars().count() > ERROR_BODY_LIMIT {
        out.push('…');
    }
    out
}

/// Percent-encode a query value. Brackets in a key are encoded by the caller.
fn encode_query(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// The byte offset one past a complete SSE frame, or `None`.
fn frame_end(buffer: &[u8]) -> Option<usize> {
    if let Some(pos) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
        return Some(pos + 4);
    }
    buffer
        .windows(2)
        .position(|window| window == b"\n\n")
        .map(|pos| pos + 2)
}

/// Decode one SSE frame's `data:` lines as JSON. Comments and heartbeats are
/// ignored.
fn parse_sse_frame(frame: &[u8]) -> Option<Value> {
    let text = String::from_utf8_lossy(frame);
    let mut data = String::new();
    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        if let Some(rest) = line.strip_prefix("data:") {
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(rest.trim_start());
        }
    }
    if data.trim().is_empty() {
        return None;
    }
    serde_json::from_str(&data).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_values_keep_only_unreserved_bytes() {
        assert_eq!(encode_query("a b/c?d=e&f"), "a%20b%2Fc%3Fd%3De%26f");
        assert_eq!(encode_query("ses_abc-123"), "ses_abc-123");
    }

    #[test]
    fn sse_frames_parse_and_comments_are_ignored() {
        let frame = b"data: {\"type\":\"session.created\"}\n\n";
        assert_eq!(
            parse_sse_frame(frame).and_then(|value| value.get("type").cloned()),
            Some(Value::String("session.created".into()))
        );
        assert!(parse_sse_frame(b": heartbeat\n\n").is_none());
    }

    #[test]
    fn crlf_frames_end_at_four_bytes() {
        let buffer = b"data: {}\r\n\r\nrest";
        assert_eq!(frame_end(buffer), Some(12));
    }

    #[test]
    fn the_data_envelope_is_removed_once() {
        let value = json!({ "data": { "id": "ses_1" } });
        assert_eq!(unwrap_data(value), json!({ "id": "ses_1" }));
    }
}
