use anyhow::{Context, Result, anyhow};
use eventsource_stream::Eventsource;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{Mutex, oneshot};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpServerConfig {
    pub name: String,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: HashMap<String, String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub headers: HashMap<String, String>,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpToolInfo {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub description: String,
    #[serde(rename = "inputSchema")]
    pub input_schema: Value,
    #[serde(rename = "outputSchema", default, skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub annotations: Option<Value>,
}

impl McpToolInfo {
    /// First non-empty line of the description, capped for lightweight `mcp.tools(server)` listings.
    pub fn summary(&self) -> String {
        let line = self
            .description
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("")
            .trim();
        if line.chars().count() <= 160 {
            line.to_owned()
        } else {
            format!("{}…", line.chars().take(159).collect::<String>())
        }
    }
}

#[derive(Debug, Clone)]
pub struct McpImageBlock {
    pub mime_type: String,
    pub data_base64: String,
}

#[derive(Debug, Clone)]
pub struct McpCallOutput {
    pub text: String,
    pub images: Vec<McpImageBlock>,
    pub is_error: bool,
    /// Original MCP `content` blocks preserved verbatim without concatenation.
    pub content: Vec<Value>,
    /// Original MCP `structuredContent` field, if returned by the server.
    pub structured_content: Option<Value>,
    /// Raw JSON-RPC `result` object from `tools/call`.
    pub raw: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpErrorKind {
    Tool,
    Transport,
    Protocol,
    Timeout,
    UnknownServer,
    Interrupted,
}

impl McpErrorKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tool => "tool",
            Self::Transport => "transport",
            Self::Protocol => "protocol",
            Self::Timeout => "timeout",
            Self::UnknownServer => "unknown_server",
            Self::Interrupted => "interrupted",
        }
    }
}

#[derive(Debug, Clone)]
pub struct McpError {
    pub kind: McpErrorKind,
    pub message: String,
}

impl McpError {
    pub fn new(kind: McpErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for McpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for McpError {}

#[derive(Debug, Clone, Serialize)]
pub struct McpServerDiagnostic {
    pub name: String,
    pub transport: String,
    pub error: String,
}

#[derive(Debug, Clone)]
pub struct ServerSummary {
    pub name: String,
    pub js_name: String,
    pub transport: String,
    pub protocol_version: Option<String>,
    pub server_info: Option<Value>,
    pub capabilities: Option<Value>,
    pub instructions: Option<String>,
    pub tools: Vec<McpToolInfo>,
    pub schema_bytes: usize,
}

pub fn sanitize_ident(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Strictly project-scoped discovery: walks up from `cwd` to git root (or home boundary).
/// Reads `.mcp.json` (Claude Code format) and merges optional timeout hints from `.codex/config.toml`.
/// Never leaks servers from unrelated directories.
pub fn discover_mcp_configs(cwd: &Path) -> Vec<McpServerConfig> {
    let home = dirs::home_dir();
    let mut dirs_to_check = Vec::new();
    let mut cur = Some(cwd.to_path_buf());
    while let Some(d) = cur {
        let is_git_root = d.join(".git").exists();
        dirs_to_check.push(d.clone());
        if is_git_root {
            break;
        }
        if home.as_deref() == Some(d.as_path()) {
            break;
        }
        cur = d.parent().map(|p| p.to_path_buf());
    }

    // Load from root down to cwd so closer directories override.
    dirs_to_check.reverse();
    let mut map: HashMap<String, McpServerConfig> = HashMap::new();
    let mut codex_timeouts: HashMap<String, u64> = HashMap::new();

    for dir in &dirs_to_check {
        let codex_cfg = dir.join(".codex").join("config.toml");
        if let Ok(raw) = std::fs::read_to_string(&codex_cfg) {
            if let Ok(val) = toml::from_str::<toml::Value>(&raw) {
                if let Some(tbl) = val.get("mcp_servers").and_then(|v| v.as_table()) {
                    for (k, v) in tbl {
                        if let Some(t) = v.get("tool_timeout_sec").and_then(|x| x.as_integer()) {
                            codex_timeouts.insert(k.clone(), t.max(30) as u64);
                        }
                    }
                }
            }
        }

        let mcp_json = dir.join(".mcp.json");
        if let Ok(raw) = std::fs::read_to_string(&mcp_json) {
            if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                if let Some(servers) = val.get("mcpServers").and_then(|v| v.as_object()) {
                    for (name, spec) in servers {
                        let command = spec
                            .get("command")
                            .and_then(|v| v.as_str())
                            .map(|s| s.to_string());
                        let url = spec
                            .get("url")
                            .and_then(|v| v.as_str())
                            .map(|s| s.to_string());
                        if command.is_none() && url.is_none() {
                            continue;
                        }
                        let args = spec
                            .get("args")
                            .and_then(|v| v.as_array())
                            .map(|a| {
                                a.iter()
                                    .filter_map(|x| x.as_str().map(|s| s.to_string()))
                                    .collect()
                            })
                            .unwrap_or_default();
                        let env = spec
                            .get("env")
                            .and_then(|v| v.as_object())
                            .map(|o| {
                                o.iter()
                                    .filter_map(|(k, v)| {
                                        v.as_str().map(|s| (k.clone(), s.to_string()))
                                    })
                                    .collect()
                            })
                            .unwrap_or_default();
                        let headers = spec
                            .get("headers")
                            .and_then(|v| v.as_object())
                            .map(|o| {
                                o.iter()
                                    .filter_map(|(k, v)| {
                                        v.as_str().map(|s| (k.clone(), s.to_string()))
                                    })
                                    .collect()
                            })
                            .unwrap_or_default();
                        let timeout_secs = spec
                            .get("timeout_secs")
                            .and_then(|v| v.as_u64())
                            .or_else(|| codex_timeouts.get(name).copied());
                        map.insert(
                            name.clone(),
                            McpServerConfig {
                                name: name.clone(),
                                command,
                                args,
                                env,
                                url,
                                headers,
                                timeout_secs,
                            },
                        );
                    }
                }
            }
        }
    }

    let mut out: Vec<McpServerConfig> = map.into_values().collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

enum Transport {
    Stdio(Arc<StdioClient>),
    Http(Arc<HttpClient>),
}

struct StdioClient {
    stdin: Mutex<ChildStdin>,
    pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value>>>>>,
    next_id: AtomicU64,
    _child: Mutex<Child>,
}

impl StdioClient {
    async fn spawn(cfg: &McpServerConfig, log_dir: &Path) -> Result<Arc<Self>> {
        let cmd_bin = cfg
            .command
            .as_deref()
            .ok_or_else(|| anyhow!("stdio server '{}' missing command", cfg.name))?;
        let mut cmd = Command::new(cmd_bin);
        cmd.args(&cfg.args)
            .envs(&cfg.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = cmd
            .spawn()
            .with_context(|| format!("failed spawning MCP server '{}' ({cmd_bin})", cfg.name))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("missing child stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("missing child stdout"))?;
        let stderr = child.stderr.take();

        // Drain stderr cleanly to a log file so notices never pollute stdout or terminal UI.
        if let Some(err_stream) = stderr {
            let _ = std::fs::create_dir_all(log_dir);
            let log_path = log_dir.join(format!("{}.stderr.log", sanitize_ident(&cfg.name)));
            tokio::spawn(async move {
                let mut reader = BufReader::new(err_stream).lines();
                if let Ok(mut f) = tokio::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(log_path)
                    .await
                {
                    while let Ok(Some(line)) = reader.next_line().await {
                        let _ = f.write_all(format!("{line}\n").as_bytes()).await;
                    }
                }
            });
        }

        let pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value>>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let pending_reader = pending.clone();

        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                    continue;
                };
                if let Some(id) = val.get("id").and_then(|v| v.as_u64()) {
                    if let Some(tx) = pending_reader.lock().await.remove(&id) {
                        if let Some(err) = val.get("error") {
                            let _ = tx.send(Err(anyhow!(McpError::new(
                                McpErrorKind::Protocol,
                                format!("MCP error: {err}"),
                            ))));
                        } else {
                            let _ = tx.send(Ok(val.get("result").cloned().unwrap_or(Value::Null)));
                        }
                    }
                }
            }
            // Server exited: fail any remaining waiters cleanly.
            let mut guard = pending_reader.lock().await;
            for (_, tx) in guard.drain() {
                let _ = tx.send(Err(anyhow!(McpError::new(
                    McpErrorKind::Transport,
                    "MCP stdio server closed stdout",
                ))));
            }
        });

        Ok(Arc::new(Self {
            stdin: Mutex::new(stdin),
            pending,
            next_id: AtomicU64::new(1),
            _child: Mutex::new(child),
        }))
    }

    async fn rpc(&self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id, tx);
        let line = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        }))? + "\n";

        {
            let mut stdin = self.stdin.lock().await;
            stdin.write_all(line.as_bytes()).await.map_err(|e| {
                anyhow!(McpError::new(
                    McpErrorKind::Transport,
                    format!("MCP stdio write failed: {e}"),
                ))
            })?;
            stdin.flush().await.map_err(|e| {
                anyhow!(McpError::new(
                    McpErrorKind::Transport,
                    format!("MCP stdio flush failed: {e}"),
                ))
            })?;
        }

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(anyhow!(McpError::new(
                McpErrorKind::Transport,
                "MCP response channel dropped",
            ))),
            Err(_) => {
                self.pending.lock().await.remove(&id);
                // Best-effort cancellation notification
                let _ = self
                    .notify(
                        "notifications/cancelled",
                        json!({ "requestId": id, "reason": "timeout" }),
                    )
                    .await;
                Err(anyhow!(McpError::new(
                    McpErrorKind::Timeout,
                    format!("MCP call '{method}' timed out after {}s", timeout.as_secs()),
                )))
            }
        }
    }

    async fn notify(&self, method: &str, params: Value) -> Result<()> {
        let line = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params
        }))? + "\n";
        let mut stdin = self.stdin.lock().await;
        stdin.write_all(line.as_bytes()).await?;
        stdin.flush().await?;
        Ok(())
    }
}

struct HttpClient {
    http: reqwest::Client,
    url: String,
    headers: HashMap<String, String>,
    session_id: Mutex<Option<String>>,
    next_id: AtomicU64,
}

impl HttpClient {
    fn new(http: reqwest::Client, cfg: &McpServerConfig) -> Result<Arc<Self>> {
        let url = cfg
            .url
            .clone()
            .ok_or_else(|| anyhow!("http server '{}' missing url", cfg.name))?;
        Ok(Arc::new(Self {
            http,
            url,
            headers: cfg.headers.clone(),
            session_id: Mutex::new(None),
            next_id: AtomicU64::new(1),
        }))
    }

    async fn rpc(&self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let body = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        });
        let mut req = self
            .http
            .post(&self.url)
            .timeout(timeout)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .json(&body);
        for (k, v) in &self.headers {
            req = req.header(k, v);
        }
        if let Some(sid) = self.session_id.lock().await.as_deref() {
            req = req.header("Mcp-Session-Id", sid);
        }

        let resp = req.send().await.map_err(|e| {
            let kind = if e.is_timeout() {
                McpErrorKind::Timeout
            } else {
                McpErrorKind::Transport
            };
            anyhow!(McpError::new(
                kind,
                format!("HTTP MCP request '{method}' to {} failed: {e}", self.url),
            ))
        })?;
        if let Some(sid) = resp
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
        {
            *self.session_id.lock().await = Some(sid.to_string());
        }
        let status = resp.status();
        let content_type = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        if !status.is_success() {
            return Err(anyhow!(McpError::new(
                McpErrorKind::Transport,
                format!("HTTP MCP '{method}' failed ({status}): {}", resp.text().await.unwrap_or_default()),
            )));
        }

        let msg: Value = if content_type.contains("text/event-stream") {
            // An MCP server may keep sending events after the matching reply. Don't wait for EOF.
            let mut events = resp.bytes_stream().eventsource();
            loop {
                let event = events
                    .next()
                    .await
                    .ok_or_else(|| {
                        anyhow!(McpError::new(
                            McpErrorKind::Transport,
                            "MCP stream ended before reply",
                        ))
                    })?
                    .map_err(|e| {
                        anyhow!(McpError::new(
                            McpErrorKind::Transport,
                            format!("MCP stream error: {e}"),
                        ))
                    })?;
                if event.data.trim() == "[DONE]" {
                    return Err(anyhow!(McpError::new(
                        McpErrorKind::Protocol,
                        format!("MCP stream ended before reply to '{method}'"),
                    )));
                }
                let msg: Value = serde_json::from_str(&event.data).map_err(|e| {
                    anyhow!(McpError::new(
                        McpErrorKind::Protocol,
                        format!("invalid MCP event: {e}"),
                    ))
                })?;
                if msg["id"].as_u64() == Some(id)
                    && (msg.get("result").is_some() || msg.get("error").is_some())
                {
                    break msg;
                }
            }
        } else {
            let msg: Value = resp.json().await.map_err(|e| {
                anyhow!(McpError::new(
                    McpErrorKind::Protocol,
                    format!("invalid JSON from MCP: {e}"),
                ))
            })?;
            if msg["id"].as_u64() != Some(id) {
                return Err(anyhow!(McpError::new(
                    McpErrorKind::Protocol,
                    format!("MCP response id does not match request {id}"),
                )));
            }
            msg
        };

        if let Some(err) = msg.get("error") {
            return Err(anyhow!(McpError::new(
                McpErrorKind::Protocol,
                format!("HTTP MCP error: {err}"),
            )));
        }
        Ok(msg.get("result").cloned().unwrap_or(Value::Null))
    }

    async fn notify(&self, method: &str, params: Value) -> Result<()> {
        let mut req = self
            .http
            .post(&self.url)
            .timeout(Duration::from_secs(10))
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .json(&json!({
                "jsonrpc": "2.0",
                "method": method,
                "params": params
            }));
        for (k, v) in &self.headers {
            req = req.header(k, v);
        }
        if let Some(sid) = self.session_id.lock().await.as_deref() {
            req = req.header("Mcp-Session-Id", sid);
        }
        let _ = req.send().await;
        Ok(())
    }
}

struct ConnectedServer {
    summary: ServerSummary,
    transport: Transport,
    default_timeout: Duration,
}

pub struct McpManager {
    servers: Mutex<HashMap<String, Arc<ConnectedServer>>>,
    js_to_name: Mutex<HashMap<String, String>>,
    init_errors: Mutex<Vec<McpServerDiagnostic>>,
    log_dir: PathBuf,
    http: reqwest::Client,
}

impl McpManager {
    pub fn new(http: reqwest::Client, log_dir: PathBuf) -> Self {
        Self {
            servers: Mutex::new(HashMap::new()),
            js_to_name: Mutex::new(HashMap::new()),
            init_errors: Mutex::new(Vec::new()),
            log_dir,
            http,
        }
    }

    /// Connect to all discovered servers in parallel. Returns `(connected_summaries, errors)`.
    /// Detects JS alias collisions (e.g. `foo-bar` vs `foo_bar`) and disambiguates colliding
    /// aliases instead of silently overwriting them.
    pub async fn connect_all(
        &self,
        configs: Vec<McpServerConfig>,
    ) -> (Vec<ServerSummary>, Vec<(String, String)>) {
        let mut handles = Vec::new();
        for cfg in configs {
            let http = self.http.clone();
            let log_dir = self.log_dir.clone();
            let transport_kind = if cfg.command.is_some() { "stdio" } else { "http" }.to_owned();
            handles.push(tokio::spawn(async move {
                let name = cfg.name.clone();
                let res = connect_one(http, cfg, log_dir).await;
                (name, transport_kind, res)
            }));
        }

        let mut connected: Vec<(String, ConnectedServer)> = Vec::new();
        let mut errors = Vec::new();
        let mut diags = Vec::new();
        for h in handles {
            match h.await {
                Ok((name, _t, Ok(conn))) => connected.push((name, conn)),
                Ok((name, transport, Err(e))) => {
                    let msg = e.to_string();
                    errors.push((name.clone(), msg.clone()));
                    diags.push(McpServerDiagnostic {
                        name,
                        transport,
                        error: msg,
                    });
                }
                Err(e) => {
                    let msg = e.to_string();
                    errors.push(("unknown".into(), msg.clone()));
                    diags.push(McpServerDiagnostic {
                        name: "unknown".into(),
                        transport: "unknown".into(),
                        error: msg,
                    });
                }
            }
        }
        // Sort deterministically, giving exact-identifier names priority over sanitized aliases
        // (e.g., `foo_bar` claims `foo_bar` before `foo-bar`).
        connected.sort_by(|(a, _), (b, _)| {
            let a_exact = sanitize_ident(a) == *a;
            let b_exact = sanitize_ident(b) == *b;
            b_exact.cmp(&a_exact).then_with(|| a.cmp(b))
        });

        let mut js_map = self.js_to_name.lock().await;
        let mut servers = self.servers.lock().await;
        let mut summaries = Vec::new();
        for (name, mut conn) in connected {
            let base = conn.summary.js_name.clone();
            let mut alias = base.clone();
            if js_map.contains_key(&alias) {
                let mut n = 2usize;
                while js_map.contains_key(&format!("{base}_{n}")) {
                    n += 1;
                }
                alias = format!("{base}_{n}");
                conn.summary.js_name = alias.clone();
            }
            let arc = Arc::new(conn);
            summaries.push(arc.summary.clone());
            js_map.insert(alias, name.clone());
            servers.insert(name, arc);
        }
        drop(js_map);
        drop(servers);
        if !diags.is_empty() {
            self.init_errors.lock().await.extend(diags);
        }
        summaries.sort_by(|a, b| a.name.cmp(&b.name));
        (summaries, errors)
    }

    pub async fn list_summaries(&self) -> Vec<ServerSummary> {
        let mut out: Vec<ServerSummary> = self
            .servers
            .lock()
            .await
            .values()
            .map(|s| s.summary.clone())
            .collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    pub async fn total_schema_bytes(&self) -> usize {
        self.servers
            .lock()
            .await
            .values()
            .map(|s| s.summary.schema_bytes)
            .sum()
    }

    /// Canonical server entries with JS aliases and connection metadata.
    pub async fn servers_json(&self) -> Value {
        let list = self.list_summaries().await;
        Value::Array(
            list.into_iter()
                .map(|s| {
                    json!({
                        "name": s.name,
                        "jsName": s.js_name,
                        "transport": s.transport,
                        "toolCount": s.tools.len(),
                        "protocolVersion": s.protocol_version,
                    })
                })
                .collect(),
        )
    }

    /// Connection diagnostics: connected server protocol/info/capabilities plus init failures.
    pub async fn diagnostics_json(&self) -> Value {
        let list = self.list_summaries().await;
        let errs = self.init_errors.lock().await.clone();
        json!({
            "servers": list.into_iter().map(|s| json!({
                "name": s.name,
                "jsName": s.js_name,
                "transport": s.transport,
                "protocolVersion": s.protocol_version,
                "serverInfo": s.server_info,
                "capabilities": s.capabilities,
                "toolCount": s.tools.len(),
                "schemaBytes": s.schema_bytes,
                "hasInstructions": s.instructions.is_some(),
            })).collect::<Vec<_>>(),
            "errors": errs,
        })
    }

    async fn resolve_server(&self, name_or_js: &str) -> Result<Arc<ConnectedServer>> {
        let servers = self.servers.lock().await;
        if let Some(s) = servers.get(name_or_js) {
            return Ok(s.clone());
        }
        let js_map = self.js_to_name.lock().await;
        if let Some(real) = js_map.get(name_or_js) {
            if let Some(s) = servers.get(real) {
                return Ok(s.clone());
            }
        }
        let avail: Vec<&str> = servers.keys().map(|s| s.as_str()).collect();
        Err(anyhow!(McpError::new(
            McpErrorKind::UnknownServer,
            format!("unknown MCP server '{name_or_js}'. Available: {avail:?}"),
        )))
    }

    /// Compact server index for Turn-1 manifest.
    pub async fn compact_manifest(&self) -> String {
        let list = self.list_summaries().await;
        if list.is_empty() {
            return String::new();
        }
        let mut out = String::from(
            "Connected MCP servers (inspect with `mcp.tools(server)` / `mcp.describe(server, tool)` in `code`, or call `mcp`):\n",
        );
        for s in list {
            let names: Vec<&str> = s.tools.iter().map(|t| t.name.as_str()).collect();
            out.push_str(&format!(
                "- {} (js: mcp.{}): {} tools [{}]\n",
                s.name,
                s.js_name,
                names.len(),
                names.join(", ")
            ));
        }
        out
    }

    /// Lightweight list of tools on a server (name, title, one-line summary, annotations),
    /// without dumping every full JSON input schema.
    pub async fn tools_json(&self, server_name: &str) -> Result<Value> {
        let srv = self.resolve_server(server_name).await?;
        Ok(Value::Array(
            srv.summary
                .tools
                .iter()
                .map(|t| {
                    let mut obj = serde_json::Map::new();
                    obj.insert("name".into(), json!(t.name));
                    if let Some(title) = &t.title {
                        obj.insert("title".into(), json!(title));
                    }
                    obj.insert("summary".into(), json!(t.summary()));
                    if let Some(ann) = &t.annotations {
                        obj.insert("annotations".into(), ann.clone());
                    }
                    Value::Object(obj)
                })
                .collect(),
        ))
    }

    /// Structured description of one server (compact summaries by default; pass `full = true`
    /// to include full input/output schemas for every tool).
    pub async fn describe_server_json(&self, server_name: &str, full: bool) -> Result<Value> {
        let srv = self.resolve_server(server_name).await?;
        let tools: Vec<Value> = srv
            .summary
            .tools
            .iter()
            .map(|t| {
                if full {
                    tool_to_json(t, true, true, true)
                } else {
                    let mut obj = serde_json::Map::new();
                    obj.insert("name".into(), json!(t.name));
                    if let Some(title) = &t.title {
                        obj.insert("title".into(), json!(title));
                    }
                    obj.insert("summary".into(), json!(t.summary()));
                    if let Some(ann) = &t.annotations {
                        obj.insert("annotations".into(), ann.clone());
                    }
                    Value::Object(obj)
                }
            })
            .collect();
        Ok(json!({
            "server": srv.summary.name,
            "jsName": srv.summary.js_name,
            "transport": srv.summary.transport,
            "protocolVersion": srv.summary.protocol_version,
            "instructions": srv.summary.instructions,
            "tools": tools,
        }))
    }

    /// Structured definition of one tool (including annotations and outputSchema).
    pub async fn describe_tool_json(
        &self,
        server_name: &str,
        tool_name: &str,
        include_schema: bool,
        include_annotations: bool,
        include_output_schema: bool,
    ) -> Result<Value> {
        let srv = self.resolve_server(server_name).await?;
        let tool = srv
            .summary
            .tools
            .iter()
            .find(|t| t.name == tool_name)
            .ok_or_else(|| {
                anyhow!(McpError::new(
                    McpErrorKind::Protocol,
                    format!(
                        "unknown tool '{tool_name}' on MCP server '{}'",
                        srv.summary.name
                    ),
                ))
            })?;
        let mut val = tool_to_json(tool, include_schema, include_annotations, include_output_schema);
        if let Some(obj) = val.as_object_mut() {
            obj.insert("server".into(), json!(srv.summary.name));
            obj.insert("jsName".into(), json!(srv.summary.js_name));
        }
        Ok(val)
    }

    /// Compact server overview (instructions + one-line tool summaries + annotations) for
    /// direct `mcp({ server })` calls without blowing up context.
    pub async fn describe_server(&self, server_name: &str) -> Result<String> {
        let srv = self.resolve_server(server_name).await?;
        let mut out = format!(
            "# MCP server: {} (js: mcp.{})\n",
            srv.summary.name, srv.summary.js_name
        );
        if let Some(inst) = &srv.summary.instructions {
            out.push_str("\n## Server instructions\n");
            out.push_str(inst);
            out.push('\n');
        }
        out.push_str("\n## Tools (pass `tool` with `describe: true` or `mcp.describe(server, tool)` for full schema)\n");
        for t in &srv.summary.tools {
            out.push_str(&format!("- {}: {}", t.name, t.summary()));
            if let Some(ann) = &t.annotations {
                out.push_str(&format!(
                    "  annotations={}",
                    serde_json::to_string(ann).unwrap_or_default()
                ));
            }
            out.push('\n');
        }
        Ok(out)
    }

    /// Full definition of a single tool as JSON text for direct `mcp({ server, tool, describe: true })`.
    pub async fn describe_tool(&self, server_name: &str, tool_name: &str) -> Result<String> {
        let val = self
            .describe_tool_json(server_name, tool_name, true, true, true)
            .await?;
        Ok(serde_json::to_string_pretty(&val).unwrap_or_default())
    }

    /// OpenAI Responses `additional_tools` entries (`mcp__<server>__<tool>`) + server instructions.
    pub async fn wire_tools_for_server(
        &self,
        server_name: &str,
    ) -> Result<(Vec<Value>, Option<String>)> {
        let srv = self.resolve_server(server_name).await?;
        let prefix = sanitize_ident(&srv.summary.name);
        let tools = srv
            .summary
            .tools
            .iter()
            .map(|t| {
                json!({
                    "type": "function",
                    "name": format!("mcp__{prefix}__{}", t.name),
                    "description": t.description,
                    "parameters": t.input_schema
                })
            })
            .collect();
        Ok((tools, srv.summary.instructions.clone()))
    }

    pub async fn call_tool(
        &self,
        server_name: &str,
        tool_name: &str,
        arguments: Value,
        timeout_override: Option<Duration>,
    ) -> Result<McpCallOutput> {
        let srv = self.resolve_server(server_name).await?;
        let timeout = timeout_override.unwrap_or(srv.default_timeout);
        let params = json!({
            "name": tool_name,
            "arguments": if arguments.is_null() { json!({}) } else { arguments }
        });
        let result = match &srv.transport {
            Transport::Stdio(c) => c.rpc("tools/call", params, timeout).await?,
            Transport::Http(c) => c.rpc("tools/call", params, timeout).await?,
        };
        Ok(parse_call_output(&result))
    }
}

fn tool_to_json(
    t: &McpToolInfo,
    include_schema: bool,
    include_annotations: bool,
    include_output_schema: bool,
) -> Value {
    let mut obj = serde_json::Map::new();
    obj.insert("name".into(), json!(t.name));
    if let Some(title) = &t.title {
        obj.insert("title".into(), json!(title));
    }
    obj.insert("description".into(), json!(t.description));
    if include_schema {
        obj.insert("inputSchema".into(), t.input_schema.clone());
    }
    if include_output_schema && let Some(os) = &t.output_schema {
        obj.insert("outputSchema".into(), os.clone());
    }
    if include_annotations && let Some(ann) = &t.annotations {
        obj.insert("annotations".into(), ann.clone());
    }
    Value::Object(obj)
}

async fn connect_one(
    http: reqwest::Client,
    cfg: McpServerConfig,
    log_dir: PathBuf,
) -> Result<ConnectedServer> {
    let transport_label = if cfg.command.is_some() { "stdio" } else { "http" }.to_owned();
    let transport = if cfg.command.is_some() {
        Transport::Stdio(StdioClient::spawn(&cfg, &log_dir).await?)
    } else {
        Transport::Http(HttpClient::new(http, &cfg)?)
    };

    let init_params = json!({
        "protocolVersion": "2025-06-18",
        "capabilities": {},
        "clientInfo": { "name": "chicken", "version": "0.1.0" }
    });
    let init_timeout = Duration::from_secs(30);
    let init_res = match &transport {
        Transport::Stdio(c) => c.rpc("initialize", init_params, init_timeout).await?,
        Transport::Http(c) => c.rpc("initialize", init_params, init_timeout).await?,
    };
    let instructions = init_res
        .get("instructions")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let protocol_version = init_res
        .get("protocolVersion")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let server_info = init_res.get("serverInfo").cloned();
    let capabilities = init_res.get("capabilities").cloned();

    match &transport {
        Transport::Stdio(c) => {
            let _ = c.notify("notifications/initialized", json!({})).await;
        }
        Transport::Http(c) => {
            let _ = c.notify("notifications/initialized", json!({})).await;
        }
    }

    let list_res = match &transport {
        Transport::Stdio(c) => c.rpc("tools/list", json!({}), init_timeout).await?,
        Transport::Http(c) => c.rpc("tools/list", json!({}), init_timeout).await?,
    };

    let mut tools = Vec::new();
    let mut schema_bytes = 0usize;
    if let Some(arr) = list_res.get("tools").and_then(|v| v.as_array()) {
        for t in arr {
            schema_bytes += serde_json::to_string(t).map(|s| s.len()).unwrap_or(0);
            let name = t
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let title = t
                .get("title")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let description = t
                .get("description")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let input_schema = t
                .get("inputSchema")
                .cloned()
                .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
            let output_schema = t.get("outputSchema").cloned();
            let annotations = t.get("annotations").cloned();
            if !name.is_empty() {
                tools.push(McpToolInfo {
                    name,
                    title,
                    description,
                    input_schema,
                    output_schema,
                    annotations,
                });
            }
        }
    }

    let default_timeout = Duration::from_secs(cfg.timeout_secs.unwrap_or(900));
    Ok(ConnectedServer {
        summary: ServerSummary {
            js_name: sanitize_ident(&cfg.name),
            name: cfg.name,
            transport: transport_label,
            protocol_version,
            server_info,
            capabilities,
            instructions,
            tools,
            schema_bytes,
        },
        transport,
        default_timeout,
    })
}

fn parse_call_output(res: &Value) -> McpCallOutput {
    let is_error = res
        .get("isError")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let structured_content = res.get("structuredContent").cloned().filter(|v| !v.is_null());
    let mut texts = Vec::new();
    let mut images = Vec::new();
    let mut content = Vec::new();
    if let Some(arr) = res.get("content").and_then(|v| v.as_array()) {
        content = arr.clone();
        for block in arr {
            let bt = block.get("type").and_then(|v| v.as_str()).unwrap_or("");
            match bt {
                "text" => {
                    if let Some(t) = block.get("text").and_then(|v| v.as_str()) {
                        texts.push(t.to_string());
                    }
                }
                "image" => {
                    if let Some(data) = block.get("data").and_then(|v| v.as_str()) {
                        let mime = block
                            .get("mimeType")
                            .and_then(|v| v.as_str())
                            .unwrap_or("image/png")
                            .to_string();
                        images.push(McpImageBlock {
                            mime_type: mime,
                            data_base64: data.to_string(),
                        });
                    }
                }
                _ => {
                    texts.push(serde_json::to_string(block).unwrap_or_default());
                }
            }
        }
    } else if !res.is_null() {
        texts.push(serde_json::to_string_pretty(res).unwrap_or_default());
    }
    McpCallOutput {
        text: texts.join("\n"),
        images,
        is_error,
        content,
        structured_content,
        raw: res.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn streamable_http_matches_id_without_waiting_for_disconnect() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cfg = serde_json::from_value(json!({
            "name": "test", "url": format!("http://{}", listener.local_addr().unwrap())
        }))
        .unwrap();
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let client = HttpClient::new(http, &cfg).unwrap();
        let server = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            socket
                .write_all(
                    concat!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n",
                        "data: {\"id\":2,\"result\":\"other\"}\n\n",
                        "data: {\"id\":1,\"result\":\"ours\"}\n\n",
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            std::future::pending::<()>().await;
        };
        tokio::select! {
            _ = server => unreachable!(),
            reply = client.rpc("tools/list", json!({}), Duration::from_secs(3)) => {
                assert_eq!(reply.unwrap(), "ours");
            }
        }
    }

    #[test]
    fn parse_call_output_preserves_multiblock_content_and_structured_content() {
        let raw = json!({
            "isError": false,
            "content": [
                {"type": "text", "text": "{\"name\":\"Untitled\"}"},
                {"type": "text", "text": "The user cannot see this headless session."}
            ],
            "structuredContent": {"name": "Untitled", "bodies": 2}
        });
        let out = parse_call_output(&raw);
        assert!(!out.is_error);
        assert_eq!(out.content.len(), 2);
        assert_eq!(out.content[0]["text"], "{\"name\":\"Untitled\"}");
        assert_eq!(
            out.content[1]["text"],
            "The user cannot see this headless session."
        );
        assert_eq!(out.structured_content.unwrap()["bodies"], 2);
    }

    #[tokio::test]
    async fn stdio_server_preserves_metadata_multiblock_and_alias_collisions() {
        let script = r#"
import sys, json
for line in sys.stdin:
    line = line.strip()
    if not line: continue
    msg = json.loads(line)
    mid = msg.get("id")
    m = msg.get("method")
    if m == "initialize":
        resp = {"jsonrpc":"2.0","id":mid,"result":{
            "protocolVersion":"2025-06-18",
            "serverInfo":{"name":"mock-mcp","version":"1.2.3"},
            "capabilities":{"tools":{}},
            "instructions":"Use mock carefully."
        }}
    elif m == "tools/list":
        resp = {"jsonrpc":"2.0","id":mid,"result":{"tools":[{
            "name":"inspect",
            "title":"Inspect Design",
            "description":"Inspect current design.\nSecond line detail.",
            "inputSchema":{"type":"object","properties":{"limit":{"type":"integer"}}},
            "outputSchema":{"type":"object","properties":{"ok":{"type":"boolean"}}},
            "annotations":{"readOnlyHint":True,"destructiveHint":False}
        }]}}
    elif m == "tools/call":
        args = msg.get("params",{}).get("arguments",{})
        if args.get("fail"):
            resp = {"jsonrpc":"2.0","id":mid,"result":{
                "isError":True,
                "content":[{"type":"text","text":"{\"error\":\"bad op\"}"}]
            }}
        else:
            resp = {"jsonrpc":"2.0","id":mid,"result":{
                "isError":False,
                "content":[
                    {"type":"text","text":"{\"ok\":true}"},
                    {"type":"text","text":"Headless notice"}
                ]
            }}
    else:
        continue
    sys.stdout.write(json.dumps(resp) + "\n")
    sys.stdout.flush()
"#;
        let tmp = std::env::temp_dir().join(format!("chicken-mcp-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let mgr = McpManager::new(http, tmp.clone());
        let mk = |name: &str| McpServerConfig {
            name: name.into(),
            command: Some("python3".into()),
            args: vec!["-u".into(), "-c".into(), script.into()],
            env: HashMap::new(),
            url: None,
            headers: HashMap::new(),
            timeout_secs: Some(15),
        };
        let bad = McpServerConfig {
            name: "broken-srv".into(),
            command: Some("/nonexistent/mcp-binary-xyz".into()),
            args: vec![],
            env: HashMap::new(),
            url: None,
            headers: HashMap::new(),
            timeout_secs: Some(5),
        };
        let (summaries, errors) = mgr.connect_all(vec![mk("foo-bar"), mk("foo_bar"), bad]).await;
        assert_eq!(summaries.len(), 2);
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].0, "broken-srv");

        // Exact identifier `foo_bar` keeps `foo_bar`, colliding `foo-bar` gets disambiguated.
        let s_exact = summaries.iter().find(|s| s.name == "foo_bar").unwrap();
        let s_hyphen = summaries.iter().find(|s| s.name == "foo-bar").unwrap();
        assert_eq!(s_exact.js_name, "foo_bar");
        assert_ne!(s_hyphen.js_name, "foo_bar");

        // Manifest never references nonexistent `mcp_load`.
        let manifest = mgr.compact_manifest().await;
        assert!(!manifest.contains("mcp_load"), "{manifest}");

        // Tools listing & single-tool description preserve annotations + outputSchema.
        let tools = mgr.tools_json("foo-bar").await.unwrap();
        assert_eq!(tools[0]["name"], "inspect");
        assert_eq!(tools[0]["summary"], "Inspect current design.");
        assert_eq!(tools[0]["annotations"]["readOnlyHint"], true);
        assert!(tools[0].get("inputSchema").is_none());

        let one = mgr.describe_tool_json("foo-bar", "inspect", true, true, true).await.unwrap();
        assert_eq!(one["outputSchema"]["type"], "object");
        assert_eq!(one["annotations"]["destructiveHint"], false);

        // Diagnostics expose protocolVersion, serverInfo, and init errors.
        let diag = mgr.diagnostics_json().await;
        assert_eq!(diag["errors"].as_array().unwrap().len(), 1);
        assert_eq!(diag["servers"][0]["protocolVersion"], "2025-06-18");

        // Multi-block response preserved verbatim.
        let out = mgr.call_tool("foo-bar", "inspect", json!({}), None).await.unwrap();
        assert_eq!(out.content.len(), 2);
        assert_eq!(out.content[0]["text"], "{\"ok\":true}");
        assert_eq!(out.content[1]["text"], "Headless notice");

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
