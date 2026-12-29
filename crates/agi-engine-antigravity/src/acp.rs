//! A minimal ACP client over `agy acp --stdio --disable-telemetry`.
//!
//! One process, newline-delimited JSON-RPC. The agent may send notifications
//! and requests (permission prompts) while a `session/prompt` is still open,
//! so the reader task is independent of the caller waiting on a response.
//! Server-to-client request ids are kept as raw JSON values: `agy acp` uses
//! string ids such as `"1"` as well as numeric ids.

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot, Mutex};

/// One JSON-RPC request the agent sent to us.
#[derive(Debug, Clone)]
pub struct AgentRequest {
    pub id: Value,
    pub method: String,
    pub params: Value,
}

type PendingCall = oneshot::Sender<Result<Value, String>>;
type NotificationSink = Arc<dyn Fn(Value) + Send + Sync>;

/// A running `agy acp --stdio`.
pub struct AcpClient {
    _child: Child,
    stdin: Mutex<tokio::process::ChildStdin>,
    next_id: AtomicU64,
    pending: Arc<Mutex<HashMap<String, PendingCall>>>,
    pub requests: Mutex<mpsc::UnboundedReceiver<AgentRequest>>,
}

impl AcpClient {
    /// Spawn the CLI and start reading its stdout.
    ///
    /// Notifications are handed to `on_notification` synchronously on the
    /// reader task, before the next response line is dispatched. That ordering
    /// is what lets a `session/load` caller observe every replayed update as
    /// soon as its JSON-RPC response arrives.
    pub async fn spawn(
        binary: PathBuf,
        gemini_dir: Option<PathBuf>,
        on_notification: NotificationSink,
    ) -> Result<Self, String> {
        let mut command = Command::new(&binary);
        command.arg("acp").arg("--stdio").arg("--disable-telemetry");
        if let Some(directory) = gemini_dir {
            command
                .arg("--gemini-dir")
                .arg(directory)
                .arg("--app-data-dir")
                .arg("antigravity-cli");
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| format!("failed to start {}: {error}", binary.display()))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "agy acp has no stdin".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "agy acp has no stdout".to_string())?;
        let stderr = child.stderr.take();
        let pending = Arc::new(Mutex::new(HashMap::<String, PendingCall>::new()));
        let (request_tx, request_rx) = mpsc::unbounded_channel();
        let pending_reader = Arc::clone(&pending);
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                let Ok(value) = serde_json::from_str::<Value>(line) else {
                    continue;
                };
                let method = value.get("method").and_then(Value::as_str);
                let id = value.get("id");
                if let (Some(method), Some(id)) = (method, id) {
                    if !method.is_empty() {
                        let _ = request_tx.send(AgentRequest {
                            id: id.clone(),
                            method: method.to_string(),
                            params: value.get("params").cloned().unwrap_or(Value::Null),
                        });
                        continue;
                    }
                }
                if let Some(id) = id {
                    if method.is_none() {
                        let key = id_key(id);
                        let sender = pending_reader.lock().await.remove(&key);
                        if let Some(sender) = sender {
                            let outcome = if let Some(error) = value.get("error") {
                                Err(error.to_string())
                            } else {
                                Ok(value.get("result").cloned().unwrap_or(Value::Null))
                            };
                            let _ = sender.send(outcome);
                        }
                        continue;
                    }
                }
                if method.is_some() {
                    on_notification(value);
                }
            }
            let mut pending = pending_reader.lock().await;
            for (_, sender) in pending.drain() {
                let _ = sender.send(Err("agy acp connection closed".to_string()));
            }
        });
        if let Some(stderr) = stderr {
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    tracing::debug!(target: "agi_engine_antigravity", "{line}");
                }
            });
        }
        Ok(Self {
            _child: child,
            stdin: Mutex::new(stdin),
            next_id: AtomicU64::new(1),
            pending,
            requests: Mutex::new(request_rx),
        })
    }

    /// Handshake. Empty client capabilities make the CLI use its own workspace
    /// file and terminal tools and only ask us for permission decisions.
    pub async fn initialize(&self) -> Result<Value, String> {
        self.call(
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientInfo": { "name": "agi-mizar", "version": "antigravity-adapter" },
                "clientCapabilities": {}
            }),
        )
        .await
    }

    pub async fn call(&self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let key = id_key(&json!(id));
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(key.clone(), tx);
        let message = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        if let Err(error) = self.write(&message).await {
            self.pending.lock().await.remove(&key);
            return Err(error);
        }
        rx.await
            .map_err(|_| format!("{method} dropped before a response"))?
    }

    /// A JSON-RPC notification. `session/cancel` is one: it deliberately has
    /// no `id`.
    pub async fn notify(&self, method: &str, params: Value) -> Result<(), String> {
        self.write(&json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        }))
        .await
    }

    /// Answer a request the agent sent, echoing its exact id value.
    pub async fn respond(&self, id: &Value, result: Value) -> Result<(), String> {
        self.write(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result,
        }))
        .await
    }

    pub async fn respond_error(&self, id: &Value, message: &str) -> Result<(), String> {
        self.write(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32601, "message": message }
        }))
        .await
    }

    async fn write(&self, value: &Value) -> Result<(), String> {
        let mut line = serde_json::to_string(value).map_err(|error| error.to_string())?;
        line.push('\n');
        let mut stdin = self.stdin.lock().await;
        stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|error| format!("write to agy acp: {error}"))?;
        stdin
            .flush()
            .await
            .map_err(|error| format!("flush agy acp: {error}"))
    }
}

/// Normalise numeric and numeric-string JSON-RPC ids to one lookup key.
fn id_key(id: &Value) -> String {
    match id {
        Value::Number(number) => {
            if let Some(value) = number.as_u64() {
                format!("n:{value}")
            } else if let Some(value) = number.as_i64() {
                format!("n:{value}")
            } else {
                format!("v:{number}")
            }
        }
        Value::String(text) => match text.trim().parse::<u64>() {
            Ok(value) => format!("n:{value}"),
            Err(_) => format!("s:{text}"),
        },
        other => format!("v:{other}"),
    }
}
