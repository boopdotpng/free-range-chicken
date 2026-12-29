use anyhow::{Context, Result, anyhow, bail};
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
    pub description: String,
    pub input_schema: Value,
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
}

#[derive(Debug, Clone)]
pub struct ServerSummary {
    pub name: String,
    pub js_name: String,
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
                            let _ = tx.send(Err(anyhow!("MCP error: {err}")));
                        } else {
                            let _ = tx.send(Ok(val.get("result").cloned().unwrap_or(Value::Null)));
                        }
                    }
                }
            }
            // Server exited: fail any remaining waiters cleanly.
            let mut guard = pending_reader.lock().await;
            for (_, tx) in guard.drain() {
                let _ = tx.send(Err(anyhow!("MCP stdio server closed stdout")));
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
            stdin.write_all(line.as_bytes()).await?;
            stdin.flush().await?;
        }

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => bail!("MCP response channel dropped"),
            Err(_) => {
                self.pending.lock().await.remove(&id);
                // Best-effort cancellation notification
                let _ = self
                    .notify(
                        "notifications/cancelled",
                        json!({ "requestId": id, "reason": "timeout" }),
                    )
                    .await;
                bail!("MCP call '{method}' timed out after {}s", timeout.as_secs())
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

        let resp = req
            .send()
            .await
            .with_context(|| format!("HTTP MCP request '{method}' to {} failed", self.url))?;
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
            bail!(
                "HTTP MCP '{method}' failed ({status}): {}",
                resp.text().await?
            );
        }

        let msg: Value = if content_type.contains("text/event-stream") {
            // An MCP server may keep sending events after the matching reply. Don't wait for EOF.
            let mut events = resp.bytes_stream().eventsource();
            loop {
                let event = events
                    .next()
                    .await
                    .context("MCP stream ended before reply")??;
                if event.data.trim() == "[DONE]" {
                    bail!("MCP stream ended before reply to '{method}'");
                }
                let msg: Value = serde_json::from_str(&event.data).context("invalid MCP event")?;
                if msg["id"].as_u64() == Some(id)
                    && (msg.get("result").is_some() || msg.get("error").is_some())
                {
                    break msg;
                }
            }
        } else {
            let msg: Value = resp.json().await.context("invalid JSON from MCP")?;
            if msg["id"].as_u64() != Some(id) {
                bail!("MCP response id does not match request {id}");
            }
            msg
        };

        if let Some(err) = msg.get("error") {
            bail!("HTTP MCP error: {err}");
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
    log_dir: PathBuf,
    http: reqwest::Client,
}

impl McpManager {
    pub fn new(http: reqwest::Client, log_dir: PathBuf) -> Self {
        Self {
            servers: Mutex::new(HashMap::new()),
            js_to_name: Mutex::new(HashMap::new()),
            log_dir,
            http,
        }
    }

    /// Connect to all discovered servers in parallel. Returns `(connected_summaries, errors)`.
    pub async fn connect_all(
        &self,
        configs: Vec<McpServerConfig>,
    ) -> (Vec<ServerSummary>, Vec<(String, String)>) {
        let mut handles = Vec::new();
        for cfg in configs {
            let http = self.http.clone();
            let log_dir = self.log_dir.clone();
            handles.push(tokio::spawn(async move {
                let name = cfg.name.clone();
                let res = connect_one(http, cfg, log_dir).await;
                (name, res)
            }));
        }

        let mut summaries = Vec::new();
        let mut errors = Vec::new();
        for h in handles {
            match h.await {
                Ok((name, Ok(conn))) => {
                    let arc = Arc::new(conn);
                    summaries.push(arc.summary.clone());
                    self.js_to_name
                        .lock()
                        .await
                        .insert(arc.summary.js_name.clone(), name.clone());
                    self.servers.lock().await.insert(name, arc);
                }
                Ok((name, Err(e))) => errors.push((name, e.to_string())),
                Err(e) => errors.push(("unknown".into(), e.to_string())),
            }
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
        bail!(
            "unknown MCP server '{}'. Available: {:?}",
            name_or_js,
            avail
        )
    }

    /// Compact server index (~250 tokens for Backplane's 39 tools) for Turn-1 manifest.
    pub async fn compact_manifest(&self) -> String {
        let list = self.list_summaries().await;
        if list.is_empty() {
            return String::new();
        }
        let mut out = String::from(
            "Connected MCP servers (call mcp_load or mcp.describe(server) before first use):\n",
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

    /// Concise TypeScript-style signatures + full `initialize.instructions` for Code Mode `mcp.describe(server)`.
    pub async fn describe_server(&self, server_name: &str) -> Result<String> {
        let srv = self.resolve_server(server_name).await?;
        let mut out = format!(
            "# MCP server: {} (call via mcp.{}.<tool>(args))\n",
            srv.summary.name, srv.summary.js_name
        );
        if let Some(inst) = &srv.summary.instructions {
            out.push_str("\n## Server instructions\n");
            out.push_str(inst);
            out.push('\n');
        }
        out.push_str("\n## Tools\n");
        for t in &srv.summary.tools {
            out.push_str(&format!(
                "- {}(args): {}\n  schema: {}\n",
                t.name,
                t.description,
                serde_json::to_string(&t.input_schema).unwrap_or_default()
            ));
        }
        Ok(out)
    }

    /// OpenAI Responses `additional_tools` entries (`mcp__<server>__<tool>`) + server instructions for Option B direct `mcp_load`.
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

async fn connect_one(
    http: reqwest::Client,
    cfg: McpServerConfig,
    log_dir: PathBuf,
) -> Result<ConnectedServer> {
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
            let description = t
                .get("description")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let input_schema = t
                .get("inputSchema")
                .cloned()
                .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
            if !name.is_empty() {
                tools.push(McpToolInfo {
                    name,
                    description,
                    input_schema,
                });
            }
        }
    }

    let default_timeout = Duration::from_secs(cfg.timeout_secs.unwrap_or(900));
    Ok(ConnectedServer {
        summary: ServerSummary {
            js_name: sanitize_ident(&cfg.name),
            name: cfg.name,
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
    let mut texts = Vec::new();
    let mut images = Vec::new();
    if let Some(arr) = res.get("content").and_then(|v| v.as_array()) {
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
}
