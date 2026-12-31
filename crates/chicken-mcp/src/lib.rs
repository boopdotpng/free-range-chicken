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
    fn brief(&self) -> Value {
        let mut obj = json!({
            "name": self.name,
            "summary": self.summary(),
        });
        if let Some(title) = &self.title {
            obj["title"] = title.clone().into();
        }
        if let Some(ann) = &self.annotations {
            obj["annotations"] = ann.clone();
        }
        obj
    }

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

impl ServerSummary {
    fn to_json(&self, detailed: bool) -> Value {
        let mut obj = json!({
            "name": self.name,
            "jsName": self.js_name,
            "transport": self.transport,
            "toolCount": self.tools.len(),
            "protocolVersion": self.protocol_version,
        });
        if detailed {
            obj["serverInfo"] = self.server_info.clone().unwrap_or(Value::Null);
            obj["capabilities"] = self.capabilities.clone().unwrap_or(Value::Null);
            obj["schemaBytes"] = self.schema_bytes.into();
            obj["hasInstructions"] = self.instructions.is_some().into();
        }
        obj
    }
}

/// Ancestor directories from the project root (git root or home boundary) down to `cwd`.
pub fn project_ancestors(cwd: &Path) -> Vec<PathBuf> {
    let home = dirs::home_dir();
    let mut dirs = Vec::new();
    for dir in cwd.ancestors() {
        dirs.push(dir.to_path_buf());
        if dir.join(".git").exists() || home.as_deref() == Some(dir) {
            break;
        }
    }
    dirs.reverse();
    dirs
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
/// Returns `(configs, warnings)` so malformed `.mcp.json` files are surfaced rather than silently skipped.
pub fn discover_mcp_configs_with_warnings(cwd: &Path) -> (Vec<McpServerConfig>, Vec<String>) {
    // Load from root down to cwd so closer directories override.
    let mut map = HashMap::new();
    let mut codex_timeouts = HashMap::new();
    let mut warnings = Vec::new();
    for dir in project_ancestors(cwd) {
        if let Ok(raw) = std::fs::read_to_string(dir.join(".codex/config.toml"))
            && let Ok(val) = toml::from_str::<toml::Value>(&raw)
            && let Some(tbl) = val.get("mcp_servers").and_then(toml::Value::as_table)
        {
            for (k, v) in tbl {
                if let Some(t) = v.get("tool_timeout_sec").and_then(toml::Value::as_integer)
                    && t > 0
                {
                    codex_timeouts.insert(k.clone(), t as u64);
                }
            }
        }
        let mcp_path = dir.join(".mcp.json");
        let raw = match std::fs::read_to_string(&mcp_path) {
            Ok(r) => r,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                warnings.push(format!("{}: {e}", mcp_path.display()));
                continue;
            }
        };
        let val = match serde_json::from_str::<Value>(&raw) {
            Ok(v) => v,
            Err(e) => {
                warnings.push(format!("invalid JSON in {}: {e}", mcp_path.display()));
                continue;
            }
        };
        let Some(servers) = val["mcpServers"].as_object() else {
            warnings.push(format!("{}: missing \"mcpServers\" object", mcp_path.display()));
            continue;
        };
        for (name, spec) in servers {
            let command = spec["command"].as_str().map(str::to_owned);
            let url = spec["url"].as_str().map(str::to_owned);
            if command.is_none() && url.is_none() {
                warnings.push(format!(
                    "{}: MCP server '{name}' missing both 'command' and 'url'",
                    mcp_path.display()
                ));
                continue;
            }
            // Keep valid entries even if individual args, env vars or headers aren't strings.
            let strings = |field: &str| spec[field].as_object().into_iter().flatten()
                .filter_map(|(key, value)| Some((key.clone(), value.as_str()?.to_owned())))
                .collect();
            let args = spec["args"].as_array().into_iter().flatten()
                .filter_map(Value::as_str).map(str::to_owned).collect();
            let timeout_secs = spec["timeout_secs"].as_u64()
                .or_else(|| codex_timeouts.get(name).copied());
            map.insert(name.clone(), McpServerConfig {
                name: name.clone(),
                command,
                args,
                env: strings("env"),
                url,
                headers: strings("headers"),
                timeout_secs,
            });
        }
    }
    let mut out: Vec<_> = map.into_values().collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    (out, warnings)
}

pub fn discover_mcp_configs(cwd: &Path) -> Vec<McpServerConfig> {
    discover_mcp_configs_with_warnings(cwd).0
}

enum Transport {
    Stdio(Arc<StdioClient>),
    Http(Arc<HttpClient>),
}

impl Transport {
    async fn rpc(&self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        match self {
            Self::Stdio(c) => c.rpc(method, params, timeout).await,
            Self::Http(c) => c.rpc(method, params, timeout).await,
        }
    }

    async fn notify(&self, method: &str, params: Value) -> Result<()> {
        match self {
            Self::Stdio(c) => c.notify(method, params).await,
            Self::Http(c) => c.notify(method, params).await,
        }
    }
}

fn is_rpc_reply(msg: &Value) -> bool {
    msg.get("method").is_none()
        && (msg.get("result").is_some() || msg.get("error").is_some_and(|v| !v.is_null()))
}

fn rpc_result(mut msg: Value, prefix: &str) -> Result<Value> {
    if let Some(err) = msg.get("error").filter(|v| !v.is_null()) {
        return Err(McpError::new(McpErrorKind::Protocol, format!("{prefix}MCP error: {err}")).into());
    }
    Ok(msg.get_mut("result").map(Value::take).unwrap_or_default())
}

type Pending = Arc<Mutex<Option<HashMap<u64, oneshot::Sender<Result<Value>>>>>>;

struct StdioClient {
    stdin: Mutex<ChildStdin>,
    pending: Pending,
    next_id: AtomicU64,
    _child: Mutex<Child>,
}

impl StdioClient {
    async fn spawn(cfg: &McpServerConfig, log_dir: &Path) -> Result<Arc<Self>> {
        let cmd_bin = cfg
            .command
            .as_deref()
            .ok_or_else(|| anyhow!("stdio server '{}' missing command", cfg.name))?;
        let mut child = Command::new(cmd_bin)
            .args(&cfg.args)
            .envs(&cfg.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("failed spawning MCP server '{}' ({cmd_bin})", cfg.name))?;
        let stdin = child.stdin.take().context("missing child stdin")?;
        let stdout = child.stdout.take().context("missing child stdout")?;

        // Drain stderr cleanly to a log file so notices never pollute stdout or terminal UI.
        // Always drain stderr even if the log file cannot be opened (prevents child SIGPIPE)
        // and read raw bytes so non-UTF-8 output never kills the drain loop.
        if let Some(err_stream) = child.stderr.take() {
            let _ = std::fs::create_dir_all(log_dir);
            let log_path = log_dir.join(format!("{}.stderr.log", sanitize_ident(&cfg.name)));
            tokio::spawn(async move {
                let mut reader = BufReader::new(err_stream);
                let mut file = tokio::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(log_path)
                    .await
                    .ok();
                let mut buf = Vec::new();
                loop {
                    buf.clear();
                    match reader.read_until(b'\n', &mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            if let Some(f) = file.as_mut() {
                                let _ = f.write_all(&buf).await;
                            }
                        }
                    }
                }
            });
        }

        let pending: Pending = Arc::new(Mutex::new(Some(HashMap::new())));
        let pending_reader = pending.clone();

        tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            let mut buf = Vec::new();
            loop {
                buf.clear();
                match reader.read_until(b'\n', &mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let trimmed = buf.trim_ascii();
                        if trimmed.is_empty() {
                            continue;
                        }
                        if let Ok(msg) = serde_json::from_slice::<Value>(trimmed)
                            && is_rpc_reply(&msg)
                            && let Some(id) = msg["id"].as_u64()
                            && let Some(tx) = pending_reader
                                .lock()
                                .await
                                .as_mut()
                                .and_then(|map| map.remove(&id))
                        {
                            let _ = tx.send(rpc_result(msg, ""));
                        }
                    }
                }
            }
            // Server exited: fail any remaining waiters cleanly and reject future RPCs immediately.
            if let Some(mut map) = pending_reader.lock().await.take() {
                for (_, tx) in map.drain() {
                    let _ = tx.send(Err(anyhow!(McpError::new(
                        McpErrorKind::Transport,
                        "MCP stdio server closed stdout",
                    ))));
                }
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
        {
            let mut guard = self.pending.lock().await;
            let Some(map) = guard.as_mut() else {
                return Err(anyhow!(McpError::new(
                    McpErrorKind::Transport,
                    "MCP stdio server is closed",
                )));
            };
            map.insert(id, tx);
        }
        let deadline = tokio::time::Instant::now() + timeout;
        let send_res = tokio::time::timeout_at(
            deadline,
            self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})),
        )
        .await;
        match send_res {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                if let Some(map) = self.pending.lock().await.as_mut() {
                    map.remove(&id);
                }
                return Err(e);
            }
            Err(_) => {
                if let Some(map) = self.pending.lock().await.as_mut() {
                    map.remove(&id);
                }
                return Err(anyhow!(McpError::new(
                    McpErrorKind::Timeout,
                    format!("MCP call '{method}' timed out sending after {}s", timeout.as_secs()),
                )));
            }
        }

        match tokio::time::timeout_at(deadline, rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(anyhow!(McpError::new(
                McpErrorKind::Transport,
                "MCP response channel dropped",
            ))),
            Err(_) => {
                if let Some(map) = self.pending.lock().await.as_mut() {
                    map.remove(&id);
                }
                // Best-effort cancellation notification, strictly bounded so a blocked stdio pipe
                // never stalls past timeout.
                let _ = tokio::time::timeout(
                    Duration::from_millis(250),
                    self.notify(
                        "notifications/cancelled",
                        json!({ "requestId": id, "reason": "timeout" }),
                    ),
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
        self.send(json!({"jsonrpc": "2.0", "method": method, "params": params})).await
    }

    async fn send(&self, msg: Value) -> Result<()> {
        let mut line = serde_json::to_vec(&msg)?;
        line.push(b'\n');
        let failed = |action: &str, e: std::io::Error| {
            McpError::new(McpErrorKind::Transport, format!("MCP stdio {action} failed: {e}"))
        };
        let mut stdin = self.stdin.lock().await;
        stdin.write_all(&line).await.map_err(|e| failed("write", e))?;
        stdin.flush().await.map_err(|e| failed("flush", e))?;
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

    async fn request(&self, body: &Value, timeout: Duration) -> reqwest::RequestBuilder {
        let mut req = self
            .http
            .post(&self.url)
            .timeout(timeout)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .json(body);
        for (k, v) in &self.headers {
            req = req.header(k, v);
        }
        if let Some(sid) = self.session_id.lock().await.as_deref() {
            req = req.header("Mcp-Session-Id", sid);
        }

        req
    }

    async fn rpc(&self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let body = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        });
        let req = self.request(&body, timeout).await;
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
        let is_stream = resp.headers().get("content-type").and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.contains("text/event-stream"));
        if !status.is_success() {
            return Err(anyhow!(McpError::new(
                McpErrorKind::Transport,
                format!("HTTP MCP '{method}' failed ({status}): {}", resp.text().await.unwrap_or_default()),
            )));
        }

        let msg: Value = if is_stream {
            // An MCP server may keep sending events after the matching reply. Don't wait for EOF.
            let mut events = resp.bytes_stream().eventsource();
            loop {
                use McpErrorKind::{Protocol, Timeout, Transport};
                let event = events
                    .next()
                    .await
                    .ok_or_else(|| McpError::new(Transport, "MCP stream ended before reply"))?
                    .map_err(|e| {
                        let kind = match &e {
                            eventsource_stream::EventStreamError::Transport(req_err)
                                if req_err.is_timeout() =>
                            {
                                Timeout
                            }
                            _ => Transport,
                        };
                        McpError::new(kind, format!("MCP stream error: {e}"))
                    })?;
                let data = event.data.trim();
                if data.is_empty() {
                    continue;
                }
                if data == "[DONE]" {
                    return Err(McpError::new(
                        Protocol,
                        format!("MCP stream ended before reply to '{method}'"),
                    )
                    .into());
                }
                let msg: Value = serde_json::from_str(data)
                    .map_err(|e| McpError::new(Protocol, format!("invalid MCP event: {e}")))?;
                if msg["id"].as_u64() == Some(id) && is_rpc_reply(&msg) {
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

        rpc_result(msg, "HTTP ")
    }

    async fn notify(&self, method: &str, params: Value) -> Result<()> {
        let body = json!({"jsonrpc": "2.0", "method": method, "params": params});
        let req = self.request(&body, Duration::from_secs(10)).await;
        let _ = req.send().await;
        Ok(())
    }
}

struct ConnectedServer {
    summary: ServerSummary,
    transport: Transport,
    default_timeout: Duration,
}

#[derive(Default)]
struct ServerRegistry {
    servers: HashMap<String, Arc<ConnectedServer>>,
    js_to_name: HashMap<String, String>,
}

pub struct McpManager {
    registry: Mutex<ServerRegistry>,
    init_errors: Mutex<Vec<McpServerDiagnostic>>,
    log_dir: PathBuf,
    http: reqwest::Client,
}

impl McpManager {
    pub fn new(http: reqwest::Client, log_dir: PathBuf) -> Self {
        Self {
            registry: Mutex::new(ServerRegistry::default()),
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
            let (name, transport, error) = match h.await {
                Ok((name, _, Ok(conn))) => {
                    connected.push((name, conn));
                    continue;
                }
                Ok((name, transport, Err(e))) => (name, transport, e.to_string()),
                Err(e) => ("unknown".into(), "unknown".into(), e.to_string()),
            };
            errors.push((name.clone(), error.clone()));
            diags.push(McpServerDiagnostic { name, transport, error });
        }
        // Sort deterministically, giving exact-identifier names priority over sanitized aliases
        // (e.g., `foo_bar` claims `foo_bar` before `foo-bar`).
        connected.sort_by(|(a, left), (b, right)| {
            let a_exact = left.summary.js_name == *a;
            let b_exact = right.summary.js_name == *b;
            b_exact.cmp(&a_exact).then_with(|| a.cmp(b))
        });

        let mut reg = self.registry.lock().await;
        let mut summaries = Vec::new();
        for (name, mut conn) in connected {
            // Reconnecting an existing server replaces its prior alias instead of minting `_2`.
            reg.js_to_name.retain(|_, v| v != &name);
            let base = conn.summary.js_name.clone();
            let mut alias = base.clone();
            if reg.js_to_name.contains_key(&alias) {
                let mut n = 2usize;
                while reg.js_to_name.contains_key(&format!("{base}_{n}")) {
                    n += 1;
                }
                alias = format!("{base}_{n}");
                conn.summary.js_name = alias.clone();
            }
            let arc = Arc::new(conn);
            summaries.push(arc.summary.clone());
            reg.js_to_name.insert(alias, name.clone());
            reg.servers.insert(name, arc);
        }
        drop(reg);
        if !diags.is_empty() {
            self.init_errors.lock().await.extend(diags);
        }
        summaries.sort_by(|a, b| a.name.cmp(&b.name));
        (summaries, errors)
    }

    pub async fn list_summaries(&self) -> Vec<ServerSummary> {
        let mut out: Vec<ServerSummary> = self
            .registry
            .lock()
            .await
            .servers
            .values()
            .map(|s| s.summary.clone())
            .collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    /// Canonical server entries with JS aliases and connection metadata.
    pub async fn servers_json(&self) -> Value {
        let list = self.list_summaries().await;
        Value::Array(list.iter().map(|s| s.to_json(false)).collect())
    }

    /// Connection diagnostics: connected server protocol/info/capabilities plus init failures.
    pub async fn diagnostics_json(&self) -> Value {
        let list = self.list_summaries().await;
        let errs = self.init_errors.lock().await.clone();
        json!({
            "servers": list.iter().map(|s| s.to_json(true)).collect::<Vec<_>>(),
            "errors": errs,
        })
    }

    async fn resolve_server(&self, name_or_js: &str) -> Result<Arc<ConnectedServer>> {
        let reg = self.registry.lock().await;
        if let Some(s) = reg.servers.get(name_or_js) {
            return Ok(s.clone());
        }
        if let Some(s) = reg
            .js_to_name
            .get(name_or_js)
            .and_then(|name| reg.servers.get(name))
        {
            return Ok(s.clone());
        }
        let avail: Vec<&str> = reg.servers.keys().map(|s| s.as_str()).collect();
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
        let mut out = String::from("Connected MCP servers:\n");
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
        Ok(Value::Array(srv.summary.tools.iter().map(McpToolInfo::brief).collect()))
    }

    /// Structured description of one server (compact summaries by default; pass `full = true`
    /// to include full input/output schemas for every tool).
    pub async fn describe_server_json(&self, server_name: &str, full: bool) -> Result<Value> {
        let srv = self.resolve_server(server_name).await?;
        let tools: Vec<Value> = srv
            .summary
            .tools
            .iter()
            .map(|t| if full { tool_to_json(t, true, true, true) } else { t.brief() })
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
        val["server"] = srv.summary.name.clone().into();
        val["jsName"] = srv.summary.js_name.clone().into();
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
        out.push_str("\n## Tools\n");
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
        let result = srv.transport.rpc("tools/call", params, timeout).await?;
        Ok(parse_call_output(result))
    }
}

fn tool_to_json(
    t: &McpToolInfo,
    include_schema: bool,
    include_annotations: bool,
    include_output_schema: bool,
) -> Value {
    let mut obj = serde_json::to_value(t).unwrap_or_default();
    if let Some(map) = obj.as_object_mut() {
        if !include_schema {
            map.remove("inputSchema");
        }
        if !include_output_schema {
            map.remove("outputSchema");
        }
        if !include_annotations {
            map.remove("annotations");
        }
    }
    obj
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
    let init_res = transport.rpc("initialize", init_params, init_timeout).await?;
    let _ = transport.notify("notifications/initialized", json!({})).await;
    let list_res = transport.rpc("tools/list", json!({}), init_timeout).await?;
    let mut tools = Vec::new();
    let mut schema_bytes = 0usize;
    if let Some(arr) = list_res["tools"].as_array() {
        for t in arr {
            schema_bytes += serde_json::to_string(t).map(|s| s.len()).unwrap_or(0);
            let Some(name) = t["name"].as_str().filter(|s| !s.is_empty()) else { continue };
            tools.push(McpToolInfo {
                name: name.to_owned(),
                title: t["title"].as_str().map(str::to_owned),
                description: t["description"].as_str().unwrap_or_default().to_owned(),
                input_schema: t.get("inputSchema").cloned()
                    .unwrap_or_else(|| json!({"type": "object", "properties": {}})),
                output_schema: t.get("outputSchema").cloned(),
                annotations: t.get("annotations").cloned(),
            });
        }
    }

    let default_timeout = Duration::from_secs(cfg.timeout_secs.unwrap_or(900));
    Ok(ConnectedServer {
        summary: ServerSummary {
            js_name: sanitize_ident(&cfg.name),
            name: cfg.name,
            transport: transport_label,
            protocol_version: init_res["protocolVersion"].as_str().map(str::to_owned),
            server_info: init_res.get("serverInfo").cloned(),
            capabilities: init_res.get("capabilities").cloned(),
            instructions: init_res["instructions"].as_str().map(str::to_owned),
            tools,
            schema_bytes,
        },
        transport,
        default_timeout,
    })
}

fn parse_call_output(res: Value) -> McpCallOutput {
    let is_error = res["isError"].as_bool().unwrap_or(false);
    let structured_content = res.get("structuredContent").cloned().filter(|v| !v.is_null());
    let mut texts = Vec::new();
    let mut images = Vec::new();
    let mut content = Vec::new();
    if let Some(arr) = res.get("content").and_then(|v| v.as_array()) {
        content = arr.clone();
        for block in arr {
            match block["type"].as_str() {
                Some("text") => texts.extend(block["text"].as_str().map(str::to_owned)),
                Some("image") => {
                    if let Some(data) = block["data"].as_str() {
                        images.push(McpImageBlock {
                            mime_type: block["mimeType"].as_str().unwrap_or("image/png").to_owned(),
                            data_base64: data.to_owned(),
                        });
                    }
                }
                _ => texts.push(block.to_string()),
            }
        }
    } else if !res.is_null() {
        texts.push(serde_json::to_string_pretty(&res).unwrap_or_default());
    }
    McpCallOutput {
        text: texts.join("\n"),
        images,
        is_error,
        content,
        structured_content,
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
        let out = parse_call_output(raw);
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
