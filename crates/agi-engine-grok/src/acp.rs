//! A minimal ACP client over `grok agent stdio`.
//!
//! One process, newline-delimited JSON-RPC. The agent may send notifications
//! and requests (permission prompts) while a `session/prompt` is still open,
//! so the reader task is independent of the caller waiting on a response.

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

/// A running `grok agent stdio`.
pub struct AcpClient {
    _child: Child,
    stdin: Mutex<tokio::process::ChildStdin>,
    next_id: AtomicU64,
    pending: Arc<Mutex<HashMap<u64, PendingCall>>>,
    pub requests: Mutex<mpsc::UnboundedReceiver<AgentRequest>>,
    pub notifications: Mutex<mpsc::UnboundedReceiver<Value>>,
}

impl AcpClient {
    /// Spawn the CLI and start reading its stdout.
    pub async fn spawn(binary: PathBuf) -> Result<Self, String> {
        let mut child = Command::new(&binary)
            .arg("agent")
            .arg("stdio")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| format!("failed to start {}: {error}", binary.display()))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "grok stdio has no stdin".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "grok stdio has no stdout".to_string())?;
        let stderr = child.stderr.take();
        let pending = Arc::new(Mutex::new(HashMap::<u64, PendingCall>::new()));
        let (request_tx, request_rx) = mpsc::unbounded_channel();
        let (note_tx, note_rx) = mpsc::unbounded_channel();
        let pending_reader = Arc::clone(&pending);
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(value) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                if value.get("method").is_some() && value.get("id").is_some() {
                    let _ = request_tx.send(AgentRequest {
                        id: value.get("id").cloned().unwrap_or(Value::Null),
                        method: value
                            .get("method")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        params: value.get("params").cloned().unwrap_or(Value::Null),
                    });
                    continue;
                }
                if let Some(id) = value.get("id").and_then(Value::as_u64) {
                    if let Some(sender) = pending_reader.lock().await.remove(&id) {
                        let outcome = if let Some(error) = value.get("error") {
                            Err(error.to_string())
                        } else {
                            Ok(value.get("result").cloned().unwrap_or(Value::Null))
                        };
                        let _ = sender.send(outcome);
                    }
                    continue;
                }
                if value.get("method").is_some() {
                    let _ = note_tx.send(value);
                }
            }
        });
        if let Some(stderr) = stderr {
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    tracing::debug!(target: "agi_engine_grok", "{line}");
                }
            });
        }
        Ok(Self {
            _child: child,
            stdin: Mutex::new(stdin),
            next_id: AtomicU64::new(1),
            pending,
            requests: Mutex::new(request_rx),
            notifications: Mutex::new(note_rx),
        })
    }

    /// Handshake. The client does not offer a filesystem or a terminal: the
    /// CLI should use its own tools and only ask us when a tool needs a decision.
    pub async fn initialize(&self) -> Result<Value, String> {
        self.call(
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientInfo": { "name": "agi-mizar", "version": "grok-adapter" },
                "clientCapabilities": {}
            }),
        )
        .await
    }

    pub async fn call(&self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id, tx);
        let message = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        self.write(&message).await?;
        rx.await
            .map_err(|_| format!("{method} dropped before a response"))?
    }

    /// A JSON-RPC notification. `session/cancel` is one: this build does not
    /// answer it as a request, and waiting would hold the phone's stop button
    /// until the turn finished on its own.
    pub async fn notify(&self, method: &str, params: Value) -> Result<(), String> {
        self.write(&json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        }))
        .await
    }

    /// Answer a request the agent sent, such as a permission prompt.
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
            .map_err(|error| format!("write to grok: {error}"))?;
        stdin
            .flush()
            .await
            .map_err(|error| format!("flush grok: {error}"))
    }
}
