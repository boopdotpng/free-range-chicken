//! Async newline-delimited JSON-RPC 2.0 stdio transport for an ACP child process.
//!
//! Handles concurrent client→agent requests, streaming agent→client `session/update` notifications,
//! and bidirectional agent→client requests (`session/request_permission`, `elicitation/create`)
//! without blocking the reader task.
use crate::protocol::{
    ConfigOption, ContentBlock, ElicitationCreateParams, InitializeResult, McpServerConfig,
    PromptResult, RequestPermissionParams, SessionNotification, SessionSetupResult,
    SetConfigOptionResult,
};
use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, mpsc, oneshot};

#[derive(Debug, Clone)]
pub struct AcpSpawnConfig {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub env: HashMap<String, String>,
    pub remove_env: Vec<String>,
}

/// An incoming JSON-RPC request initiated by the ACP agent that requires a response.
#[derive(Debug)]
pub struct ServerRequest {
    pub id: Value,
    pub method: String,
    pub params: Value,
}

impl ServerRequest {
    pub fn as_permission(&self) -> Option<RequestPermissionParams> {
        (self.method == "session/request_permission")
            .then(|| serde_json::from_value(self.params.clone()).ok())
            .flatten()
    }

    pub fn as_elicitation(&self) -> Option<ElicitationCreateParams> {
        (self.method == "elicitation/create")
            .then(|| serde_json::from_value(self.params.clone()).ok())
            .flatten()
    }
}

/// Messages pushed from the ACP child process to the session driver.
#[derive(Debug)]
pub enum IncomingMessage {
    SessionUpdate(SessionNotification),
    /// Claude is thinking: an estimate of the tokens spent on this thought so far.
    ThinkingTokens { session_id: String, tokens: u64 },
    Request(ServerRequest),
    Exited { detail: String },
}

/// Error returned by an ACP JSON-RPC response (`error: { code, message }`).
#[derive(Debug, Clone)]
pub struct AcpRpcError {
    pub method: String,
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
}

impl std::fmt::Display for AcpRpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ACP {} failed ({}): {}", self.method, self.code, self.message)
    }
}

impl std::error::Error for AcpRpcError {}

/// Live handle to a spawned ACP stdio process. Cheaply cloneable for sending requests,
/// notifications (`session/cancel`), or replies to agent-initiated requests.
#[derive(Clone)]
pub struct AcpClient {
    inner: Arc<ClientInner>,
}

struct ClientInner {
    next_id: AtomicI64,
    write_tx: mpsc::UnboundedSender<String>,
    pending: Mutex<HashMap<i64, oneshot::Sender<std::result::Result<Value, AcpRpcError>>>>,
    child: Mutex<Option<Child>>,
    stderr_tail: Arc<std::sync::Mutex<String>>,
}

const MAX_STDERR_TAIL: usize = 8 * 1024;

impl AcpClient {
    /// Spawn the ACP process and start its stdin writer, stdout JSON-RPC reader, and stderr logger.
    pub fn spawn(
        cfg: &AcpSpawnConfig,
    ) -> Result<(Self, mpsc::UnboundedReceiver<IncomingMessage>)> {
        let mut cmd = Command::new(&cfg.program);
        cmd.args(&cfg.args)
            .current_dir(&cfg.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        for key in &cfg.remove_env {
            cmd.env_remove(key);
        }
        for (k, v) in &cfg.env {
            cmd.env(k, v);
        }

        let mut child = cmd
            .spawn()
            .with_context(|| format!("failed to spawn ACP server {}", cfg.program.display()))?;
        let mut stdin = child.stdin.take().context("ACP child missing stdin")?;
        let stdout = child.stdout.take().context("ACP child missing stdout")?;
        let stderr = child.stderr.take().context("ACP child missing stderr")?;

        let (write_tx, mut write_rx) = mpsc::unbounded_channel::<String>();
        let (incoming_tx, incoming_rx) = mpsc::unbounded_channel::<IncomingMessage>();
        let stderr_tail = Arc::new(std::sync::Mutex::new(String::new()));

        let inner = Arc::new(ClientInner {
            next_id: AtomicI64::new(1),
            write_tx,
            pending: Mutex::new(HashMap::new()),
            child: Mutex::new(Some(child)),
            stderr_tail: stderr_tail.clone(),
        });

        // Writer task: serializes all outbound JSON-RPC lines cleanly.
        tokio::spawn(async move {
            while let Some(line) = write_rx.recv().await {
                if stdin.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
                if stdin.write_all(b"\n").await.is_err() {
                    break;
                }
                if stdin.flush().await.is_err() {
                    break;
                }
            }
        });

        // Stderr collector: keeps bounded tail for diagnostics without blocking the child.
        let tail_clone = stderr_tail.clone();
        tokio::spawn(async move {
            let mut reader = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = reader.next_line().await {
                let mut guard = tail_clone.lock().unwrap();
                if !guard.is_empty() {
                    guard.push('\n');
                }
                guard.push_str(&line);
                if guard.len() > MAX_STDERR_TAIL {
                    let cut = guard.len() - MAX_STDERR_TAIL;
                    let idx = guard.ceil_char_boundary(cut);
                    guard.drain(..idx);
                }
            }
        });

        // Reader task: routes JSON-RPC responses, server notifications, and server requests.
        let reader_inner = inner.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                    tracing::debug!("ignoring non-JSON ACP stdout line");
                    continue;
                };
                let has_method = msg.get("method").and_then(Value::as_str).is_some();
                let id_val = msg.get("id").cloned();

                if has_method {
                    let method = msg["method"].as_str().unwrap_or_default().to_owned();
                    let params = msg.get("params").cloned().unwrap_or(Value::Null);
                    if let Some(id) = id_val.filter(|v| !v.is_null()) {
                        let _ = incoming_tx.send(IncomingMessage::Request(ServerRequest {
                            id,
                            method,
                            params,
                        }));
                    } else if method == "session/update" {
                        match serde_json::from_value::<SessionNotification>(params) {
                            Ok(notif) => {
                                let _ = incoming_tx.send(IncomingMessage::SessionUpdate(notif));
                            }
                            Err(e) => {
                                tracing::debug!("skipping undecodable session/update: {e}");
                            }
                        }
                    } else if method == "_claude/sdkMessage"
                        && let Some(tokens) = params["message"]["estimated_tokens"].as_u64()
                    {
                        let session_id = params["sessionId"].as_str().unwrap_or_default().to_owned();
                        let _ = incoming_tx.send(IncomingMessage::ThinkingTokens { session_id, tokens });
                    }
                    continue;
                }

                // Response to a client request.
                if let Some(id) = id_val.as_ref().and_then(Value::as_i64)
                    && let Some(tx) = reader_inner.pending.lock().await.remove(&id)
                {
                    if let Some(err) = msg.get("error").filter(|v| !v.is_null()) {
                        let rpc_err = AcpRpcError {
                            method: String::new(),
                            code: err.get("code").and_then(Value::as_i64).unwrap_or(-32603),
                            message: err
                                .get("message")
                                .and_then(Value::as_str)
                                .unwrap_or("unknown ACP error")
                                .to_owned(),
                            data: err.get("data").cloned(),
                        };
                        let _ = tx.send(Err(rpc_err));
                    } else {
                        let result = msg.get("result").cloned().unwrap_or(Value::Null);
                        let _ = tx.send(Ok(result));
                    }
                }
            }

            // EOF: wake any pending callers and notify the driver.
            let tail = reader_inner.stderr_tail.lock().unwrap().trim().to_owned();
            let detail = if tail.is_empty() {
                "ACP server exited unexpectedly".to_owned()
            } else {
                let last_line = tail.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or(&tail);
                format!("ACP server exited: {last_line}")
            };
            let mut pending = reader_inner.pending.lock().await;
            for (_, tx) in pending.drain() {
                let _ = tx.send(Err(AcpRpcError {
                    method: String::new(),
                    code: -32001,
                    message: detail.clone(),
                    data: None,
                }));
            }
            let _ = incoming_tx.send(IncomingMessage::Exited { detail });
        });

        Ok((Self { inner }, incoming_rx))
    }

    pub fn stderr_tail(&self) -> String {
        self.inner.stderr_tail.lock().unwrap().clone()
    }

    /// Send a JSON-RPC request and await its result.
    pub async fn request(&self, method: &str, params: Value) -> Result<Value> {
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.inner.pending.lock().await.insert(id, tx);
        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let encoded = serde_json::to_string(&payload)?;
        if self.inner.write_tx.send(encoded).is_err() {
            self.inner.pending.lock().await.remove(&id);
            bail!("ACP server stdin closed before sending {method}");
        }
        match rx.await {
            Ok(Ok(val)) => Ok(val),
            Ok(Err(mut err)) => {
                if err.method.is_empty() {
                    err.method = method.to_owned();
                }
                Err(anyhow::Error::new(err))
            }
            Err(_) => Err(anyhow!("ACP server disconnected during {method}")),
        }
    }

    /// Send a JSON-RPC notification (no response expected).
    pub fn notify(&self, method: &str, params: Value) -> Result<()> {
        let payload = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        let encoded = serde_json::to_string(&payload)?;
        self.inner
            .write_tx
            .send(encoded)
            .map_err(|_| anyhow!("ACP server stdin closed"))
    }

    /// Reply to a server-initiated JSON-RPC request (`session/request_permission`, `elicitation/create`).
    pub fn respond_ok(&self, id: Value, result: Value) -> Result<()> {
        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result,
        });
        let encoded = serde_json::to_string(&payload)?;
        self.inner
            .write_tx
            .send(encoded)
            .map_err(|_| anyhow!("ACP server stdin closed"))
    }

    pub fn respond_error(&self, id: Value, code: i64, message: &str) -> Result<()> {
        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": message },
        });
        let encoded = serde_json::to_string(&payload)?;
        self.inner
            .write_tx
            .send(encoded)
            .map_err(|_| anyhow!("ACP server stdin closed"))
    }

    pub async fn initialize(&self, client_version: &str) -> Result<InitializeResult> {
        // Keep native diff edits and native file reads inside the agent.
        let capabilities = json!({
            "fs": { "readTextFile": false, "writeTextFile": false },
            "terminal": false
        });
        self.initialize_with(client_version, capabilities).await
    }

    pub async fn initialize_with(
        &self,
        client_version: &str,
        capabilities: Value,
    ) -> Result<InitializeResult> {
        let params = json!({
            "protocolVersion": 1,
            "clientCapabilities": capabilities,
            "clientInfo": { "name": "chicken", "title": "chicken", "version": client_version }
        });
        let val = self.request("initialize", params).await?;
        serde_json::from_value(val).context("invalid ACP initialize response")
    }

    pub async fn authenticate(&self, method_id: &str) -> Result<()> {
        let _ = self
            .request("authenticate", json!({ "methodId": method_id }))
            .await?;
        Ok(())
    }

    pub async fn session_new(
        &self,
        cwd: &str,
        mcp_servers: &[McpServerConfig],
        meta: Option<Value>,
    ) -> Result<SessionSetupResult> {
        let mut params = json!({
            "cwd": cwd,
            "mcpServers": mcp_servers,
        });
        if let Some(m) = meta {
            params["_meta"] = m;
        }
        let val = self.request("session/new", params).await?;
        serde_json::from_value(val).context("invalid ACP session/new response")
    }

    pub async fn session_resume(
        &self,
        session_id: &str,
        cwd: &str,
        mcp_servers: &[McpServerConfig],
        meta: Option<Value>,
    ) -> Result<SessionSetupResult> {
        let mut params = json!({
            "sessionId": session_id,
            "cwd": cwd,
            "mcpServers": mcp_servers,
        });
        if let Some(m) = meta {
            params["_meta"] = m;
        }
        let val = self.request("session/resume", params).await?;
        let mut res: SessionSetupResult =
            serde_json::from_value(val).context("invalid ACP session/resume response")?;
        if res.session_id.is_empty() {
            res.session_id = session_id.to_owned();
        }
        Ok(res)
    }

    /// Copy a session, so that a side conversation leaves the original alone.
    pub async fn session_fork(
        &self,
        session_id: &str,
        cwd: &str,
        mcp_servers: &[McpServerConfig],
        meta: Option<Value>,
    ) -> Result<SessionSetupResult> {
        let mut params = json!({ "sessionId": session_id, "cwd": cwd, "mcpServers": mcp_servers });
        if let Some(m) = meta {
            params["_meta"] = m;
        }
        let val = self.request("session/fork", params).await?;
        serde_json::from_value(val).context("invalid ACP session/fork response")
    }

    /// Add to the turn that is running. `false` if it had already ended, and nothing was sent.
    pub async fn session_steer(&self, session_id: &str, prompt: &[ContentBlock]) -> Result<bool> {
        let val = self
            .request(
                "_session/steering",
                json!({
                    "sessionId": session_id,
                    "prompt": prompt,
                    "_meta": { "steering": { "idleBehavior": "promptRequired" } },
                }),
            )
            .await?;
        Ok(val["outcome"] != "promptRequired")
    }

    pub async fn session_set_config_option(
        &self,
        session_id: &str,
        config_id: &str,
        value: &str,
    ) -> Result<Vec<ConfigOption>> {
        let val = self
            .request(
                "session/set_config_option",
                json!({
                    "sessionId": session_id,
                    "configId": config_id,
                    "value": value,
                }),
            )
            .await?;
        let parsed: SetConfigOptionResult = serde_json::from_value(val).unwrap_or_default();
        Ok(parsed.config_options)
    }

    pub async fn session_set_mode(&self, session_id: &str, mode_id: &str) -> Result<()> {
        let _ = self
            .request(
                "session/set_mode",
                json!({
                    "sessionId": session_id,
                    "modeId": mode_id,
                }),
            )
            .await?;
        Ok(())
    }

    pub async fn session_prompt(
        &self,
        session_id: &str,
        prompt: &[ContentBlock],
    ) -> Result<PromptResult> {
        let val = self
            .request(
                "session/prompt",
                json!({
                    "sessionId": session_id,
                    "prompt": prompt,
                }),
            )
            .await?;
        serde_json::from_value(val).context("invalid ACP session/prompt response")
    }

    pub fn session_cancel(&self, session_id: &str) -> Result<()> {
        self.notify("session/cancel", json!({ "sessionId": session_id }))
    }

    /// Terminate the ACP child process cleanly.
    pub async fn shutdown(&self) {
        if let Some(mut child) = self.inner.child.lock().await.take() {
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
    }
}
