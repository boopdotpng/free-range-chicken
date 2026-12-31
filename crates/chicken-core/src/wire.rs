use crate::auth::{AuthCredentials, ORIGINATOR, chicken_home};
use crate::types::{HistoryItem, ReasoningEffort, ReasoningSummaryMode, TokenUsage, WireToolCall, clamp_id};
use anyhow::{Context, Result, anyhow, bail};
use eventsource_stream::Eventsource;
use futures_util::{SinkExt, Stream, StreamExt};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::fs::OpenOptions;
use std::io::Write as _;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, mpsc, watch};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use uuid::Uuid;

pub const CODEX_SSE_URL: &str = "https://chatgpt.com/backend-api/codex/responses";
pub const CODEX_WS_URL: &str = "wss://chatgpt.com/backend-api/codex/responses";
const WS_BETA_HEADER: &str = "responses_websockets=2026-02-06";
/// How long to wait for the first event on a WebSocket before trying a fresh SSE request.
const WS_FIRST_EVENT_TIMEOUT: Duration = Duration::from_secs(15);
/// Silence before telling the UI we are waiting on the model.
const STREAM_WAIT_NOTICE: Duration = Duration::from_secs(20);
/// Silence on an active WebSocket before probing liveness with a Ping.
const WS_STREAM_PING_INTERVAL: Duration = Duration::from_secs(20);
/// How long an active WebSocket has to answer a mid-stream Ping before we drop it.
const WS_STREAM_PONG_TIMEOUT: Duration = Duration::from_secs(10);
/// Hard cap on silence between model events (even if TCP/Pong stays alive).
const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(120);
/// Maximum wait for SSE HTTP response headers.
const SSE_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// A socket that doesn't answer an idle warm-up ping within this is replaced.
const PONG_TIMEOUT: Duration = Duration::from_millis(1500);
/// Idle time between requests (e.g. during a long tool or subagent run) before probing
/// the reused WebSocket with a Ping so we don't hang 15s on a half-open connection.
const WS_IDLE_PING_AFTER: Duration = Duration::from_secs(30);
const WARM_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const WS_MAX_AGE: Duration = Duration::from_secs(45 * 60); // rotate before 60m server hard-close

#[derive(Debug, Clone, Copy)]
struct StreamTimeouts {
    ws_first_event: Duration,
    wait_notice: Duration,
    ws_ping_interval: Duration,
    ws_pong: Duration,
    stream_idle: Duration,
    sse_connect: Duration,
}

impl Default for StreamTimeouts {
    fn default() -> Self {
        Self {
            ws_first_event: WS_FIRST_EVENT_TIMEOUT,
            wait_notice: STREAM_WAIT_NOTICE,
            ws_ping_interval: WS_STREAM_PING_INTERVAL,
            ws_pong: WS_STREAM_PONG_TIMEOUT,
            stream_idle: STREAM_IDLE_TIMEOUT,
            sse_connect: SSE_CONNECT_TIMEOUT,
        }
    }
}

#[derive(Debug, Clone)]
pub struct RequestConfig {
    pub model: String,
    pub effort: ReasoningEffort,
    pub summary_mode: ReasoningSummaryMode,
    pub fast_tier: bool,
    pub session_id: String,
    pub tools: Vec<Value>,
    /// Override `tool_choice` (defaults to `"auto"` when `tools` is non-empty; e.g. `Some("none")`
    /// for `/btw` to keep the KV-cached tool prefix while disallowing tool calls).
    pub tool_choice: Option<String>,
}

/// Streaming events emitted by the wire layer during a single model call.
#[derive(Debug, Clone)]
pub enum WireEvent {
    /// The wire stream went quiet for `STREAM_WAIT_NOTICE` (`true`) or resumed (`false`).
    ModelWaiting {
        waiting: bool,
    },
    /// A reasoning item began streaming. Astra often reasons for under a second, and usually
    /// sends no summary, so this is the only sign it thought at all.
    ReasoningStarted {
        item_id: String,
    },
    ReasoningDone {
        item_id: String,
    },
    ReasoningSummaryDelta {
        item_id: String,
        delta: String,
    },
    ReasoningSummaryDone {
        item_id: String,
        full: String,
    },
    TextDelta {
        item_id: String,
        phase: Option<String>,
        delta: String,
    },
    TextDone {
        item_id: String,
        phase: Option<String>,
        full: String,
    },
    ToolCallStarted {
        id: String,
        call_id: String,
        name: String,
        is_custom: bool,
    },
    ToolCallArgsDelta {
        item_id: String,
        delta: String,
    },
    /// Fires as soon as ONE tool call finishes streaming,
    /// enabling Claude Code-style overlapping tool execution!
    ToolCallReady(WireToolCall),
}

/// Result of one model call. On cancel, `items` holds whatever output items had fully
/// arrived (so already-executed tool calls can still be paired with their outputs).
#[derive(Debug, Clone, Default)]
pub struct TurnOutput {
    pub response_id: Option<String>,
    pub items: Vec<HistoryItem>,
    pub usage: TokenUsage,
    pub cache_drop_warning: Option<String>,
    pub cancelled: bool,
}

impl TurnOutput {
    pub fn cancelled(items: Vec<HistoryItem>) -> Self {
        Self {
            items,
            cancelled: true,
            ..Default::default()
        }
    }
}

/// The engine's only view of the model. `CodexModel` talks to the real backend;
/// `testing::ScriptedModel` replays scripted responses offline.
#[async_trait::async_trait]
pub trait ModelClient: Send + Sync {
    async fn stream_turn(
        &self,
        cfg: &RequestConfig,
        history: &[HistoryItem],
        event_tx: mpsc::UnboundedSender<WireEvent>,
        cancel_rx: watch::Receiver<bool>,
    ) -> Result<TurnOutput>;

    /// Get ready for a request that is probably coming. Best effort; may do nothing.
    async fn warm(&self, _session_id: &str) {}

    /// A client for a subagent. Must not share a WebSocket with the parent, or parallel
    /// subagents would serialize on one connection.
    fn fork(&self) -> Arc<dyn ModelClient>;
}

/// Codex ChatGPT-OAuth backend (WebSocket with SSE fallback). Credentials are re-read per call.
pub struct CodexModel {
    http: reqwest::Client,
    ws: Mutex<Option<WsState>>,
    session_id: Mutex<Option<String>>,
    last_input_tokens: Mutex<u64>,
    turn_state_token: Mutex<Option<String>>,
    timeouts: StreamTimeouts,
}

impl CodexModel {
    pub fn new(http: reqwest::Client) -> Self {
        Self {
            http,
            ws: Mutex::new(None),
            session_id: Mutex::new(None),
            last_input_tokens: Mutex::new(0),
            turn_state_token: Mutex::new(None),
            timeouts: StreamTimeouts::default(),
        }
    }

    /// One SSE request with raw wire input items (for probes and opaque items such as
    /// `compaction` that have no `HistoryItem` form yet).
    pub async fn stream_raw(
        &self,
        cfg: &RequestConfig,
        input: Vec<Value>,
        event_tx: mpsc::UnboundedSender<WireEvent>,
        cancel_rx: watch::Receiver<bool>,
    ) -> Result<TurnOutput> {
        let creds = crate::auth::load_credentials(&self.http).await?;
        self.stream_sse(&creds, cfg, input, event_tx, cancel_rx).await
    }

    pub async fn is_connected(&self) -> bool {
        self.ws.lock().await.is_some()
    }

    pub async fn reset_connection(&self) {
        *self.ws.lock().await = None;
        *self.last_input_tokens.lock().await = 0;
        *self.turn_state_token.lock().await = None;
    }
}

#[async_trait::async_trait]
impl ModelClient for CodexModel {
    async fn stream_turn(
        &self,
        cfg: &RequestConfig,
        history: &[HistoryItem],
        event_tx: mpsc::UnboundedSender<WireEvent>,
        cancel_rx: watch::Receiver<bool>,
    ) -> Result<TurnOutput> {
        let creds = tokio::select! {
            _ = wait_cancelled(cancel_rx.clone()) => return Ok(TurnOutput::cancelled(Vec::new())),
            result = crate::auth::load_credentials(&self.http) => result?,
        };
        self.stream_turn_with_creds(&creds, cfg, history, event_tx, cancel_rx)
            .await
    }

    async fn warm(&self, session_id: &str) {
        if let Ok(creds) = crate::auth::load_credentials(&self.http).await {
            self.warm_with_creds(&creds, session_id).await;
        }
    }

    fn fork(&self) -> Arc<dyn ModelClient> {
        Arc::new(CodexModel::new(self.http.clone()))
    }
}

/// Resolves once the cancel flag is true (never resolves if the sender is dropped while false).
pub async fn wait_cancelled(mut rx: watch::Receiver<bool>) {
    if rx.wait_for(|&cancelled| cancelled).await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// Whether an idle socket is still alive. Between responses the server sends only control
/// frames, so anything else read here can be dropped.
async fn answers_ping<S>(ws: &mut tokio_tungstenite::WebSocketStream<S>) -> bool
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let pong = async {
        ws.send(WsMessage::Ping(Vec::new().into())).await.ok()?;
        loop {
            match ws.next().await? {
                Ok(WsMessage::Pong(_)) => return Some(()),
                Ok(WsMessage::Close(_)) | Err(_) => return None,
                Ok(_) => {}
            }
        }
    };
    matches!(tokio::time::timeout(PONG_TIMEOUT, pong).await, Ok(Some(())))
}

struct WsState {
    stream: tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    connected_at: Instant,
    last_used: Instant,
    last_response_id: Option<String>,
    last_input_len: usize,
    last_static_fingerprint: String,
}

impl CodexModel {
    /// Build exact Responses API JSON body with routing keys (`model`, `stream`, `service_tier`) FIRST.
    /// Never uses top-level `instructions` (GPT-6.2+ appends it after `input`, busting KV cache).
    fn build_request_body(
        cfg: &RequestConfig,
        input_values: Vec<Value>,
        previous_response_id: Option<&str>,
    ) -> Value {
        let mut body = json!({"model": cfg.model, "stream": true});
        if cfg.fast_tier {
            body["service_tier"] = "priority".into();
        }
        body["store"] = false.into();
        if let Some(prev) = previous_response_id {
            body["previous_response_id"] = prev.into();
        }
        body["input"] = Value::Array(input_values);
        if !cfg.tools.is_empty() {
            body["tools"] = Value::Array(cfg.tools.clone());
            body["tool_choice"] = cfg
                .tool_choice
                .as_deref()
                .unwrap_or("auto")
                .into();
            body["parallel_tool_calls"] = true.into();
        }
        let mut reasoning = json!({"effort": cfg.effort.as_wire()});
        if let Some(summary) = cfg.summary_mode.as_wire() {
            reasoning["summary"] = summary.into();
        }
        body["reasoning"] = reasoning;
        body["include"] = json!(["reasoning.encrypted_content"]);
        body["prompt_cache_key"] = clamp_id(&cfg.session_id).into();
        body["text"] = json!({ "verbosity": crate::profile::TEXT_VERBOSITY });
        body
    }

    fn static_fingerprint(cfg: &RequestConfig) -> String {
        format!(
            // Effort is a per-request parameter, not part of the prompt, so changing it between
            // tool calls keeps the continuation (and the cached prefix). UNVERIFIED live; the
            // cache-drop alert would flag it.
            "{}|{:?}|{}|{}",
            cfg.model,
            cfg.summary_mode,
            cfg.fast_tier,
            cfg.tools.len()
        )
    }

    /// Stream one model turn. Tries WebSocket delta first, falls back cleanly to zstd SSE.
    pub(crate) async fn stream_turn_with_creds(
        &self,
        creds: &AuthCredentials,
        cfg: &RequestConfig,
        history: &[HistoryItem],
        event_tx: mpsc::UnboundedSender<WireEvent>,
        cancel_rx: watch::Receiver<bool>,
    ) -> Result<TurnOutput> {
        // A handoff starts a new history, even when the same model client is reused.
        let mut session = tokio::select! {
            _ = wait_cancelled(cancel_rx.clone()) => return Ok(TurnOutput::cancelled(Vec::new())),
            session = self.session_id.lock() => session,
        };
        if session.as_ref() != Some(&cfg.session_id) {
            self.reset_connection().await;
            *session = Some(cfg.session_id.clone());
        }
        match self
            .try_websocket(creds, cfg, history, event_tx.clone(), cancel_rx.clone())
            .await
        {
            Ok(res) => return Ok(res),
            Err(WsAttemptError::Cancelled(partial)) => return Ok(TurnOutput::cancelled(partial)),
            Err(WsAttemptError::ApiError(e)) => return Err(e),
            Err(WsAttemptError::FallbackToSse(reason)) => {
                tracing::debug!("WebSocket fallback to SSE: {reason}");
                *self.ws.lock().await = None;
            }
        }

        let full_input = history.iter().map(HistoryItem::to_wire_value).collect();
        self.stream_sse(creds, cfg, full_input, event_tx, cancel_rx)
            .await
    }

    async fn connect(
        creds: &AuthCredentials,
        session_id: &str,
    ) -> std::result::Result<WsState, String> {
        let header = |v: &str| HeaderValue::from_str(v).map_err(|e| e.to_string());
        let mut req = CODEX_WS_URL.into_client_request().map_err(|e| e.to_string())?;
        let h = req.headers_mut();
        h.insert("Authorization", header(&format!("Bearer {}", creds.access_token))?);
        h.insert("chatgpt-account-id", header(&creds.account_id)?);
        h.insert("originator", HeaderValue::from_static(ORIGINATOR));
        h.insert("OpenAI-Beta", HeaderValue::from_static(WS_BETA_HEADER));
        h.insert("session-id", header(&clamp_id(session_id))?);
        h.insert("x-client-request-id", header(&Uuid::now_v7().to_string())?);
        let started = Instant::now();
        let (stream, _) = tokio::time::timeout(Duration::from_secs(12), connect_async(req))
            .await
            .map_err(|_| "ws connect timeout".to_owned())?
            .map_err(|e| e.to_string())?;
        tracing::debug!("ws connected in {}ms", started.elapsed().as_millis());
        let now = Instant::now();
        Ok(WsState {
            stream,
            connected_at: now,
            last_used: now,
            last_response_id: None,
            last_input_len: 0,
            last_static_fingerprint: String::new(),
        })
    }

    /// Have a live socket ready before the next request: open one, or check that the idle one
    /// still answers and replace it if not. Skipped while a request is using the socket; a
    /// request that starts meanwhile waits for this instead of connecting twice.
    async fn warm_with_creds(&self, creds: &AuthCredentials, session_id: &str) {
        let Ok(mut session) = self.session_id.try_lock() else { return };
        if session.as_deref() != Some(session_id) {
            self.reset_connection().await;
            *session = Some(session_id.to_owned());
        }
        let mut ws = self.ws.lock().await;
        if let Some(st) = ws.as_mut() {
            if st.connected_at.elapsed() < WS_MAX_AGE && answers_ping(&mut st.stream).await {
                st.last_used = Instant::now();
                return;
            }
            *ws = None;
        }
        match tokio::time::timeout(WARM_CONNECT_TIMEOUT, Self::connect(creds, session_id)).await {
            Ok(Ok(st)) => *ws = Some(st),
            Ok(Err(e)) => tracing::debug!("warm connect failed: {e}"),
            Err(_) => tracing::debug!("warm connect timed out"),
        }
    }

    async fn try_websocket(
        &self,
        creds: &AuthCredentials,
        cfg: &RequestConfig,
        history: &[HistoryItem],
        event_tx: mpsc::UnboundedSender<WireEvent>,
        cancel_rx: watch::Receiver<bool>,
    ) -> std::result::Result<TurnOutput, WsAttemptError> {
        let mut ws_guard = self.ws.lock().await;

        // Proactively rotate socket before 60-minute server close, and probe sockets
        // that sat idle across long tool/subagent runs before reusing them.
        if ws_guard.as_ref().is_some_and(|st| st.connected_at.elapsed() >= WS_MAX_AGE) {
            *ws_guard = None;
        } else if let Some(st) = ws_guard.as_mut()
            && st.last_used.elapsed() >= WS_IDLE_PING_AFTER
        {
            let alive = tokio::select! {
                _ = wait_cancelled(cancel_rx.clone()) => {
                    *ws_guard = None;
                    return Err(WsAttemptError::Cancelled(Vec::new()));
                }
                ok = answers_ping(&mut st.stream) => ok,
            };
            if alive {
                st.last_used = Instant::now();
            } else {
                *ws_guard = None;
            }
        }

        if ws_guard.is_none() {
            let connected = tokio::select! {
                _ = wait_cancelled(cancel_rx.clone()) => return Err(WsAttemptError::Cancelled(Vec::new())),
                result = Self::connect(creds, &cfg.session_id) => result,
            };
            *ws_guard = Some(connected.map_err(WsAttemptError::FallbackToSse)?);
        }

        let state = ws_guard.as_mut().unwrap();
        let fp = Self::static_fingerprint(cfg);
        // Choose the suffix before converting history. Old tool outputs and base64
        // attachments can dwarf the one new message on a warm connection.
        let (input, prev_id) = if state.last_static_fingerprint == fp
            && state.last_response_id.is_some()
            && history.len() >= state.last_input_len
        {
            (
                &history[state.last_input_len..],
                state.last_response_id.as_deref(),
            )
        } else {
            (history, None)
        };

        let send_input = input.iter().map(HistoryItem::to_wire_value).collect();
        let mut body = Self::build_request_body(cfg, send_input, prev_id);
        body["type"] = "response.create".into();
        let payload = serde_json::to_string(&body)
            .map_err(|e| WsAttemptError::FallbackToSse(e.to_string()))?;

        let request_started = Instant::now();
        tokio::select! {
            _ = wait_cancelled(cancel_rx.clone()) => {
                *ws_guard = None;
                return Err(WsAttemptError::Cancelled(Vec::new()));
            }
            result = state.stream.send(WsMessage::Text(payload.into())) => {
                result.map_err(|e| WsAttemptError::FallbackToSse(e.to_string()))?;
            }
        }

        let acc = match read_ws_stream(
            &mut state.stream,
            event_tx,
            cancel_rx,
            self.timeouts,
            request_started,
        )
        .await
        {
            Ok(acc) => acc,
            Err(e) => {
                *ws_guard = None;
                return Err(e);
            }
        };

        let out = self.complete(acc).await;
        state.last_used = Instant::now();
        state.last_response_id = out.response_id.clone();
        state.last_input_len = history.len() + out.items.len();
        state.last_static_fingerprint = fp;
        Ok(out)
    }

    async fn stream_sse(
        &self,
        creds: &AuthCredentials,
        cfg: &RequestConfig,
        full_input: Vec<Value>,
        event_tx: mpsc::UnboundedSender<WireEvent>,
        cancel_rx: watch::Receiver<bool>,
    ) -> Result<TurnOutput> {
        let body = Self::build_request_body(cfg, full_input, None);
        let body_json = serde_json::to_vec(&body)?;
        let compressed = zstd::bulk::compress(&body_json, 3).ok();

        let mut req = creds
            .apply_headers(self.http.post(CODEX_SSE_URL))
            .header("OpenAI-Beta", "responses=experimental")
            .header("Accept", "text/event-stream")
            .header("Content-Type", "application/json")
            .header("session-id", clamp_id(&cfg.session_id))
            .header("x-client-request-id", Uuid::now_v7().to_string());

        if let Some(ts) = self.turn_state_token.lock().await.as_deref() {
            req = req.header("x-codex-turn-state", ts);
        }

        req = if let Some(zbytes) = compressed {
            req.header("Content-Encoding", "zstd").body(zbytes)
        } else {
            req.body(body_json)
        };

        let request_started = Instant::now();
        let resp = tokio::select! {
            _ = wait_cancelled(cancel_rx.clone()) => {
                return Ok(TurnOutput::cancelled(Vec::new()));
            }
            r = tokio::time::timeout(self.timeouts.sse_connect, req.send()) => {
                r.map_err(|_| anyhow!("Codex SSE request timed out after {}s", self.timeouts.sse_connect.as_secs()))?
                    .context("Codex SSE request failed")?
            }
        };

        if let Some(ts) = resp
            .headers()
            .get("x-codex-turn-state")
            .and_then(|v| v.to_str().ok())
        {
            *self.turn_state_token.lock().await = Some(ts.to_string());
        }

        let status = resp.status();
        if !status.is_success() {
            let err_text = resp.text().await.unwrap_or_default();
            bail!("Codex API error ({status}): {err_text}");
        }

        self.read_sse(resp.bytes_stream(), event_tx, cancel_rx, request_started)
            .await
    }

    async fn read_sse(
        &self,
        bytes: impl Stream<Item = reqwest::Result<bytes::Bytes>> + Unpin,
        event_tx: mpsc::UnboundedSender<WireEvent>,
        cancel_rx: watch::Receiver<bool>,
        request_started: Instant,
    ) -> Result<TurnOutput> {
        let mut stream = bytes.eventsource();
        let mut acc = StreamAccumulator::with_start(event_tx, request_started);
        let cancel = wait_cancelled(cancel_rx);
        tokio::pin!(cancel);
        let mut last_event = tokio::time::Instant::now();
        loop {
            let wait_deadline = last_event + self.timeouts.wait_notice;
            let idle_deadline = last_event + self.timeouts.stream_idle;
            let event = tokio::select! {
                _ = &mut cancel => return Ok(TurnOutput::cancelled(acc.completed_items)),
                _ = tokio::time::sleep_until(wait_deadline), if !acc.waiting => {
                    acc.set_waiting(true);
                    continue;
                }
                _ = tokio::time::sleep_until(idle_deadline) => {
                    bail!("SSE stream stalled (no events for {}s)", self.timeouts.stream_idle.as_secs());
                }
                event = stream.next() => event.context("SSE closed before response.completed")??,
            };
            last_event = tokio::time::Instant::now();
            acc.set_waiting(false);
            if event.data.trim() == "[DONE]" {
                bail!("SSE ended before response.completed");
            }
            let val = serde_json::from_str(&event.data).context("invalid SSE response event")?;
            if let Some(err) = extract_stream_error(&val) {
                bail!("Codex stream error: {err}");
            }
            if acc.handle_event(&val) {
                break;
            }
        }

        Ok(self.complete(acc).await)
    }

    async fn complete(&self, acc: StreamAccumulator) -> TurnOutput {
        let (response_id, items, usage) = acc.finish();
        let cache_drop_warning = self.check_cache_anomaly(&usage).await;
        TurnOutput { response_id, items, usage, cache_drop_warning, cancelled: false }
    }

    async fn check_cache_anomaly(&self, usage: &TokenUsage) -> Option<String> {
        let mut prev = self.last_input_tokens.lock().await;
        let prev_in = *prev;
        *prev = usage.input_tokens;

        if prev_in > 1024 && usage.cached_input_tokens + 256 < prev_in {
            let dropped = prev_in.saturating_sub(usage.cached_input_tokens);
            let msg = format!(
                "KV cache drop: expected ~{prev_in} cached, got {} (dropped {dropped} tok)",
                usage.cached_input_tokens
            );
            let log_path = chicken_home().join("cache-alerts.log");
            if let Some(p) = log_path.parent() {
                let _ = std::fs::create_dir_all(p);
            }
            if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(log_path) {
                let _ = writeln!(f, "{} {}", chrono::Utc::now().to_rfc3339(), msg);
            }
            return Some(msg);
        }
        None
    }
}

/// Read one response from a WebSocket with active Ping/Pong liveness probing and
/// silence/idle watchdogs so a dead half-open socket or stuck server never hangs forever.
async fn read_ws_stream<S>(
    stream: &mut tokio_tungstenite::WebSocketStream<S>,
    event_tx: mpsc::UnboundedSender<WireEvent>,
    cancel_rx: watch::Receiver<bool>,
    timeouts: StreamTimeouts,
    request_started: Instant,
) -> std::result::Result<StreamAccumulator, WsAttemptError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let mut acc = StreamAccumulator::with_start(event_tx, request_started);
    let mut saw_any_event = false;
    let started = tokio::time::Instant::now();
    // A healthy socket sends `response.created` within a second or two. A reused socket
    // that died quietly (idle NAT timeout, half-closed) sends nothing, ever.
    let first_event_deadline = started + timeouts.ws_first_event;
    let mut last_event = started;
    let mut last_frame = started;
    let mut pong_deadline: Option<tokio::time::Instant> = None;
    let cancel = wait_cancelled(cancel_rx);
    tokio::pin!(cancel);

    loop {
        let wait_deadline = last_event + timeouts.wait_notice;
        let ping_deadline = last_frame + timeouts.ws_ping_interval;
        let idle_deadline = last_event + timeouts.stream_idle;
        tokio::select! {
            _ = &mut cancel => {
                return Err(WsAttemptError::Cancelled(acc.completed_items));
            }
            _ = tokio::time::sleep_until(first_event_deadline), if !saw_any_event => {
                return Err(WsAttemptError::FallbackToSse("ws silent: no event after request".into()));
            }
            _ = tokio::time::sleep_until(wait_deadline), if saw_any_event && !acc.waiting => {
                acc.set_waiting(true);
            }
            _ = tokio::time::sleep_until(ping_deadline), if saw_any_event && pong_deadline.is_none() => {
                stream
                    .send(WsMessage::Ping(Vec::new().into()))
                    .await
                    .map_err(|e| WsAttemptError::ApiError(anyhow!("WebSocket ping failed: {e}")))?;
                pong_deadline = Some(tokio::time::Instant::now() + timeouts.ws_pong);
            }
            _ = async {
                if let Some(d) = pong_deadline {
                    tokio::time::sleep_until(d).await;
                } else {
                    std::future::pending::<()>().await;
                }
            }, if pong_deadline.is_some() => {
                return Err(WsAttemptError::ApiError(anyhow!(
                    "WebSocket stalled (no pong after {}s)",
                    timeouts.ws_pong.as_secs()
                )));
            }
            _ = tokio::time::sleep_until(idle_deadline), if saw_any_event => {
                return Err(WsAttemptError::ApiError(anyhow!(
                    "WebSocket stream stalled (no events for {}s)",
                    timeouts.stream_idle.as_secs()
                )));
            }
            msg = stream.next() => {
                match msg {
                    Some(Ok(WsMessage::Text(txt))) => {
                        let now = tokio::time::Instant::now();
                        last_frame = now;
                        pong_deadline = None;
                        let val: Value = match serde_json::from_str(&txt) {
                            Ok(v) => v,
                            Err(e) => {
                                tracing::warn!("malformed WebSocket JSON frame: {e}");
                                return Err(WsAttemptError::ApiError(anyhow!(
                                    "malformed WebSocket JSON frame: {e}"
                                )));
                            }
                        };
                        if let Some(err) = extract_stream_error(&val) {
                            if !saw_any_event
                                && (err.contains("previous_response_not_found")
                                    || err.contains("websocket_connection_limit"))
                            {
                                return Err(WsAttemptError::FallbackToSse(err));
                            }
                            return Err(WsAttemptError::ApiError(anyhow!("Codex API error: {err}")));
                        }
                        saw_any_event = true;
                        last_event = now;
                        acc.set_waiting(false);
                        if acc.handle_event(&val) {
                            break;
                        }
                    }
                    Some(Ok(WsMessage::Ping(p))) => {
                        last_frame = tokio::time::Instant::now();
                        pong_deadline = None;
                        let _ = stream.send(WsMessage::Pong(p)).await;
                    }
                    Some(Ok(WsMessage::Pong(_))) => {
                        last_frame = tokio::time::Instant::now();
                        pong_deadline = None;
                    }
                    Some(Ok(WsMessage::Close(_))) | None => {
                        if !saw_any_event {
                            return Err(WsAttemptError::FallbackToSse("ws closed before start".into()));
                        }
                        return Err(WsAttemptError::ApiError(anyhow!(
                            "WebSocket closed before response.completed"
                        )));
                    }
                    Some(Err(e)) => {
                        if !saw_any_event {
                            return Err(WsAttemptError::FallbackToSse(e.to_string()));
                        }
                        return Err(WsAttemptError::ApiError(anyhow!("WebSocket stream error: {e}")));
                    }
                    _ => {
                        last_frame = tokio::time::Instant::now();
                        pong_deadline = None;
                    }
                }
            }
        }
    }
    Ok(acc)
}

enum WsAttemptError {
    Cancelled(Vec<HistoryItem>),
    FallbackToSse(String),
    ApiError(anyhow::Error),
}

fn extract_stream_error(val: &Value) -> Option<String> {
    let (outer, error, default) = match val["type"].as_str()? {
        "error" => (Some(val), &val["error"], "unknown error"),
        "response.failed" => (None, &val["response"]["error"], "response failed"),
        "response.incomplete" => {
            let reason = val["response"]["incomplete_details"]["reason"].as_str().unwrap_or("unknown reason");
            return Some(format!("response incomplete: {reason}"));
        }
        _ => return None,
    };
    let field = |key: &str| outer.and_then(|s| s.get(key))
        .or_else(|| error.get(key))
        .and_then(Value::as_str);
    let msg = field("message").unwrap_or(default);
    Some(match field("code") {
        None | Some("") => msg.to_owned(),
        Some(code) => format!("{code}: {msg}"),
    })
}

struct StreamAccumulator {
    tx: mpsc::UnboundedSender<WireEvent>,
    response_id: Option<String>,
    usage: TokenUsage,
    completed_items: Vec<HistoryItem>,
    completed_ids: HashSet<String>,
    item_phases: HashMap<String, Option<String>>,
    item_texts: HashMap<String, String>,
    item_summaries: HashMap<String, String>,
    tool_partials: HashMap<String, String>, // item_id -> arguments
    /// When the request went out.
    started: Instant,
    response_created: Option<Instant>,
    first_output: Option<Instant>,
    /// Start timestamp for each in-flight `reasoning` item so we can tell whether reasoning
    /// actually streamed over `[first_output .. done]` vs was buffered before `output_item.added`.
    reasoning_starts: HashMap<String, Instant>,
    reasoning_ms: u64,
    waiting: bool,
}

impl StreamAccumulator {
    fn with_start(tx: mpsc::UnboundedSender<WireEvent>, started: Instant) -> Self {
        Self {
            tx,
            response_id: None,
            usage: TokenUsage::default(),
            completed_items: Vec::new(),
            completed_ids: HashSet::new(),
            item_phases: HashMap::new(),
            item_texts: HashMap::new(),
            item_summaries: HashMap::new(),
            tool_partials: HashMap::new(),
            started,
            response_created: None,
            first_output: None,
            reasoning_starts: HashMap::new(),
            reasoning_ms: 0,
            waiting: false,
        }
    }

    fn set_waiting(&mut self, waiting: bool) {
        if self.waiting != waiting {
            self.waiting = waiting;
            let _ = self.tx.send(WireEvent::ModelWaiting { waiting });
        }
    }

    fn finish(self) -> (Option<String>, Vec<HistoryItem>, TokenUsage) {
        (self.response_id, self.completed_items, self.usage)
    }

    fn handle_event(&mut self, val: &Value) -> bool {
        let kind = val["type"].as_str().unwrap_or_default();
        let item_id = || val["item_id"].as_str().unwrap_or_default().to_owned();
        match kind {
            "response.created" => {
                self.response_created.get_or_insert_with(Instant::now);
                if let Some(id) = val["response"]["id"].as_str() {
                    self.response_id = Some(id.to_owned());
                }
            }
            "response.output_item.added" => {
                let now = Instant::now();
                self.first_output.get_or_insert(now);
                let item = &val["item"];
                let id = item["id"].as_str().unwrap_or_default().to_owned();
                match item["type"].as_str().unwrap_or_default() {
                    "message" => {
                        self.item_phases.insert(id, item["phase"].as_str().map(str::to_owned));
                    }
                    "reasoning" => {
                        self.reasoning_starts.insert(id.clone(), now);
                        let _ = self.tx.send(WireEvent::ReasoningStarted { item_id: id });
                    }
                    "function_call" | "custom_tool_call" => {
                        self.tool_partials.insert(id.clone(), String::new());
                        let _ = self.tx.send(WireEvent::ToolCallStarted {
                            call_id: item["call_id"].as_str().unwrap_or(&id).to_owned(),
                            name: item["name"].as_str().unwrap_or_default().to_owned(),
                            is_custom: item["type"] == "custom_tool_call",
                            id,
                        });
                    }
                    _ => {}
                }
            }
            "response.reasoning_summary_text.delta" | "response.output_text.delta" => {
                let Some(delta) = val["delta"].as_str() else { return false };
                let item_id = item_id();
                let summary = kind == "response.reasoning_summary_text.delta";
                let texts = if summary { &mut self.item_summaries } else { &mut self.item_texts };
                texts.entry(item_id.clone()).or_default().push_str(delta);
                let delta = delta.to_owned();
                let _ = self.tx.send(if summary {
                    WireEvent::ReasoningSummaryDelta { item_id, delta }
                } else {
                    let phase = self.item_phases.get(&item_id).cloned().flatten();
                    WireEvent::TextDelta { item_id, phase, delta }
                });
            }
            "response.function_call_arguments.delta" | "response.custom_tool_call_input.delta" => {
                let Some(delta) = val["delta"].as_str() else { return false };
                let item_id = item_id();
                if let Some(args) = self.tool_partials.get_mut(&item_id) {
                    args.push_str(delta);
                }
                let _ = self.tx.send(WireEvent::ToolCallArgsDelta { item_id, delta: delta.to_owned() });
            }
            "response.reasoning_summary_text.done" | "response.output_text.done" => {
                let item_id = item_id();
                let summary = kind == "response.reasoning_summary_text.done";
                let texts = if summary { &self.item_summaries } else { &self.item_texts };
                let full = val["text"].as_str().map(str::to_owned)
                    .or_else(|| texts.get(&item_id).cloned()).unwrap_or_default();
                let _ = self.tx.send(if summary {
                    WireEvent::ReasoningSummaryDone { item_id, full }
                } else {
                    let phase = self.item_phases.get(&item_id).cloned().flatten();
                    WireEvent::TextDone { item_id, phase, full }
                });
            }
            "response.output_item.done" => {
                let item = &val["item"];
                if item["type"] == "reasoning" {
                    let id = item["id"].as_str().unwrap_or_default().to_owned();
                    if let Some(t) = self.reasoning_starts.remove(&id) {
                        self.reasoning_ms = self
                            .reasoning_ms
                            .saturating_add(t.elapsed().as_millis() as u64);
                    }
                    let _ = self.tx.send(WireEvent::ReasoningDone { item_id: id });
                }
                self.ingest_done_item(item);
            }
            "response.completed" | "response.done" => {
                let done = Instant::now();
                let resp = &val["response"];
                if let Some(id) = resp["id"].as_str() {
                    self.response_id = Some(id.to_owned());
                }
                self.usage = parse_usage(&resp["usage"]);
                if let Some(first) = self.first_output {
                    self.usage.first_output_ms = first.duration_since(self.started).as_millis() as u64;
                    let mut gen_ms = done.duration_since(first).as_millis() as u64;
                    // On the Responses API, `output_tokens` includes `reasoning_output_tokens`.
                    // With hidden reasoning (`summary: Off`), the server generates reasoning
                    // tokens before emitting `output_item.added` (or emits reasoning `added`
                    // and `done` back-to-back right before the visible output). If reasoning
                    // wasn't timed inside `[first_output .. done]`, time generation from
                    // `response.created` (or request send) so tok/s isn't inflated 5–20×.
                    let unstreamed_reasoning = self.usage.reasoning_output_tokens >= 20
                        && (self.reasoning_ms < 100
                            || self.usage.reasoning_output_tokens > self.reasoning_ms);
                    if unstreamed_reasoning {
                        let origin = self.response_created.unwrap_or(self.started);
                        gen_ms = gen_ms.max(done.duration_since(origin).as_millis() as u64);
                    }
                    self.usage.generation_ms = gen_ms;
                }
                if let Some(items) = resp["output"].as_array() {
                    for item in items {
                        self.ingest_done_item(item);
                    }
                }
                return true;
            }
            _ => {}
        }
        false
    }

    fn ingest_done_item(&mut self, item: &Value) {
        // The terminal snapshot can overlap (or fill gaps in) output_item.done events.
        if let Some(id) = item
            .get("call_id")
            .or_else(|| item.get("id"))
            .and_then(Value::as_str)
            && !self.completed_ids.insert(id.to_owned())
        {
            return;
        }
        let field = |key: &str| item[key].as_str().map(str::to_owned);
        let texts = |key: &str| item[key].as_array().into_iter().flatten()
            .filter_map(|block| block["text"].as_str());
        let completed = match item["type"].as_str().unwrap_or_default() {
            "compaction" => HistoryItem::Compaction {
                id: field("id").unwrap_or_default(),
                encrypted_content: field("encrypted_content").unwrap_or_default(),
            },
            "reasoning" => HistoryItem::Reasoning {
                id: field("id").unwrap_or_default(),
                summary: texts("summary").map(str::to_owned).collect(),
                encrypted_content: field("encrypted_content"),
            },
            "message" => HistoryItem::AssistantMessage {
                id: field("id"),
                phase: field("phase"),
                text: texts("content").collect(),
            },
            "function_call" | "custom_tool_call" => {
                let id = field("id").unwrap_or_default();
                let call_id = field("call_id").unwrap_or_else(|| id.clone());
                let name = field("name").unwrap_or_default();
                let is_custom = item["type"] == "custom_tool_call";
                let arguments = field(if is_custom { "input" } else { "arguments" })
                    .or_else(|| self.tool_partials.get(&id).cloned())
                    .unwrap_or_default();
                // Fire immediately for overlapping tool execution!
                let _ = self.tx.send(WireEvent::ToolCallReady(WireToolCall {
                    id: id.clone(),
                    call_id: call_id.clone(),
                    name: name.clone(),
                    is_custom,
                    arguments: arguments.clone(),
                }));
                HistoryItem::ToolCall { id, call_id, name, is_custom, arguments }
            }
            _ => return,
        };
        self.completed_items.push(completed);
    }
}

fn parse_usage(u: &Value) -> TokenUsage {
    let input_tokens = u["input_tokens"].as_u64().unwrap_or(0);
    let output_tokens = u["output_tokens"].as_u64().unwrap_or(0);
    TokenUsage {
        input_tokens,
        cached_input_tokens: u["input_tokens_details"]["cached_tokens"].as_u64().unwrap_or(0),
        cache_write_tokens: u["input_tokens_details"]["cache_write_tokens"].as_u64().unwrap_or(0),
        output_tokens,
        reasoning_output_tokens: u["output_tokens_details"]["reasoning_tokens"].as_u64().unwrap_or(0),
        total_tokens: u["total_tokens"].as_u64().unwrap_or(input_tokens + output_tokens),
        ..Default::default()
    }
}

/// Generate a concise 3–5 word title for a thread from its opening user message using
/// `gpt-6-luna` (fast, low effort, no tools). Used asynchronously for terminal titles and
/// `/resume` summaries.
pub async fn generate_thread_title(http: &reqwest::Client, prompt: &str) -> Result<String> {
    let snippet: String = prompt.trim().chars().take(600).collect();
    if snippet.is_empty() {
        anyhow::bail!("empty prompt");
    }
    let model = CodexModel::new(http.clone());
    let cfg = RequestConfig {
        model: "gpt-6-luna".into(),
        effort: ReasoningEffort::Low,
        summary_mode: ReasoningSummaryMode::Off,
        fast_tier: false,
        session_id: uuid::Uuid::now_v7().to_string(),
        tools: Vec::new(),
        tool_choice: None,
    };
    let message = |role: &str, text: &str| json!({
        "type": "message", "role": role,
        "content": [{"type": "input_text", "text": text}]
    });
    let input = vec![
        message("developer", "Write a concise 3-5 word title for this coding session based on the user's opening message. Output ONLY the plain title: no quotes, no markdown, no trailing period."),
        message("user", &snippet),
    ];
    let (tx, _rx) = mpsc::unbounded_channel();
    let (_cancel_tx, cancel_rx) = watch::channel(false);
    let out = model.stream_raw(&cfg, input, tx, cancel_rx).await?;
    let raw: String = out
        .items
        .iter()
        .filter_map(|item| match item {
            HistoryItem::AssistantMessage { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    let first = raw.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
    let cleaned: String = crate::session::clean_title(first.trim_matches('*'))
        .chars()
        .take(64)
        .collect();
    if cleaned.is_empty() {
        anyhow::bail!("empty title");
    }
    Ok(cleaned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_idle_socket_is_kept_only_if_it_answers() {
        use tokio_tungstenite::{WebSocketStream, tungstenite::protocol::Role};
        let pair = || async {
            let (a, b) = tokio::io::duplex(1024);
            (
                WebSocketStream::from_raw_socket(a, Role::Client, None).await,
                WebSocketStream::from_raw_socket(b, Role::Server, None).await,
            )
        };
        // A live peer answers pings just by reading.
        let (mut client, mut server) = pair().await;
        let peer = tokio::spawn(async move { while let Some(Ok(_)) = server.next().await {} });
        assert!(answers_ping(&mut client).await);
        peer.abort();
        // One that went away without a word, and one that says nothing at all.
        let (mut client, server) = pair().await;
        drop(server);
        assert!(!answers_ping(&mut client).await);
        let (mut client, _silent) = pair().await;
        assert!(!answers_ping(&mut client).await);
    }

    async fn read_events(
        chunks: impl Stream<Item = reqwest::Result<bytes::Bytes>> + Unpin,
    ) -> (Result<TurnOutput>, mpsc::UnboundedReceiver<WireEvent>) {
        let (tx, events) = mpsc::unbounded_channel();
        let (_cancel, rx) = watch::channel(false);
        let client = CodexModel::new(reqwest::Client::new());
        (client.read_sse(chunks, tx, rx, Instant::now()).await, events)
    }

    #[tokio::test]
    async fn fragmented_sse_preserves_text_and_dispatches_each_tool_once() {
        let call = json!({"type":"function_call", "id":"fc_1", "call_id":"call_1",
                          "name":"bash", "arguments":"{}"});
        let message = json!({"type":"message", "id":"msg_1", "content":[{"text":"🐓"}]});
        let done = json!({"type":"response.output_item.done", "item":call});
        let completed = json!({"type":"response.completed", "response":{"output":[call, message]}});
        let body = format!("data: {done}\r\n\r\ndata: {done}\n\ndata: {completed}\n\n");
        let chunks =
            futures_util::stream::iter(body.bytes().map(|b| Ok(bytes::Bytes::from(vec![b]))));
        let (result, mut events) = read_events(chunks).await;
        assert!(
            matches!(result.unwrap().items.as_slice(), [HistoryItem::ToolCall { .. },
            HistoryItem::AssistantMessage { text, .. }] if text == "🐓")
        );
        assert!(matches!(events.try_recv(), Ok(WireEvent::ToolCallReady(_))));
        assert!(events.try_recv().is_err());
    }

    #[tokio::test]
    async fn reasoning_without_summary_still_reports_start_and_end() {
        let item = json!({"type":"reasoning", "id":"rs_1", "summary":[], "encrypted_content":"x"});
        let added = json!({"type":"response.output_item.added", "item":item});
        let done = json!({"type":"response.output_item.done", "item":item});
        let completed = json!({"type":"response.completed", "response":{"output":[item]}});
        let body = format!("data: {added}\n\ndata: {done}\n\ndata: {completed}\n\n");
        let chunks = futures_util::stream::iter([Ok(bytes::Bytes::from(body))]);
        let (result, mut events) = read_events(chunks).await;
        result.unwrap();
        assert!(matches!(events.try_recv(), Ok(WireEvent::ReasoningStarted { item_id }) if item_id == "rs_1"));
        assert!(matches!(events.try_recv(), Ok(WireEvent::ReasoningDone { item_id }) if item_id == "rs_1"));
    }

    #[tokio::test]
    async fn truncated_sse_is_not_a_completed_turn() {
        let chunks = futures_util::stream::iter([Ok(bytes::Bytes::from_static(
            b"data: {\"type\":\"response.created\"}\n\n",
        ))]);
        let (result, mut events) = read_events(chunks).await;
        assert!(result.unwrap_err().to_string().contains("before response.completed"));
        assert!(events.try_recv().is_err());
    }

    #[tokio::test]
    async fn silent_websocket_emits_waiting_and_drops_when_unresponsive() {
        use tokio_tungstenite::{WebSocketStream, tungstenite::protocol::Role};
        let (a, b) = tokio::io::duplex(4096);
        let mut client = WebSocketStream::from_raw_socket(a, Role::Client, None).await;
        let mut server = WebSocketStream::from_raw_socket(b, Role::Server, None).await;
        // Send response.created, then go completely silent (doesn't read Pings either).
        server
            .send(WsMessage::Text(r#"{"type":"response.created","response":{"id":"r1"}}"#.into()))
            .await
            .unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (_cancel, cancel_rx) = watch::channel(false);
        let timeouts = StreamTimeouts {
            ws_first_event: Duration::from_secs(5),
            wait_notice: Duration::from_millis(25),
            ws_ping_interval: Duration::from_millis(35),
            ws_pong: Duration::from_millis(40),
            stream_idle: Duration::from_secs(5),
            sse_connect: Duration::from_secs(5),
        };
        let err = match read_ws_stream(&mut client, tx, cancel_rx, timeouts, Instant::now()).await {
            Err(WsAttemptError::ApiError(e)) => e.to_string(),
            _ => panic!("expected ApiError on stalled websocket"),
        };
        assert!(err.contains("no pong"), "unexpected error: {err}");
        assert!(matches!(rx.try_recv(), Ok(WireEvent::ModelWaiting { waiting: true })));
    }

    #[tokio::test]
    async fn live_websocket_survives_ping_and_clears_waiting_on_resume() {
        use tokio_tungstenite::{WebSocketStream, tungstenite::protocol::Role};
        let (a, b) = tokio::io::duplex(4096);
        let mut client = WebSocketStream::from_raw_socket(a, Role::Client, None).await;
        let mut server = WebSocketStream::from_raw_socket(b, Role::Server, None).await;
        let peer = tokio::spawn(async move {
            server
                .send(WsMessage::Text(r#"{"type":"response.created","response":{"id":"r1"}}"#.into()))
                .await
                .unwrap();
            // Answer client's Ping while thinking silently.
            if let Some(Ok(WsMessage::Ping(p))) = server.next().await {
                server.send(WsMessage::Pong(p)).await.unwrap();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
            let done = json!({"type":"response.completed","response":{"id":"r1","output":[]}});
            server.send(WsMessage::Text(done.to_string().into())).await.unwrap();
        });
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (_cancel, cancel_rx) = watch::channel(false);
        let timeouts = StreamTimeouts {
            ws_first_event: Duration::from_secs(5),
            wait_notice: Duration::from_millis(20),
            ws_ping_interval: Duration::from_millis(30),
            ws_pong: Duration::from_millis(100),
            stream_idle: Duration::from_secs(5),
            sse_connect: Duration::from_secs(5),
        };
        let acc = read_ws_stream(&mut client, tx, cancel_rx, timeouts, Instant::now())
            .await
            .ok()
            .expect("live websocket should recover after pong");
        assert_eq!(acc.response_id.as_deref(), Some("r1"));
        peer.await.unwrap();
        let mut seen = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if let WireEvent::ModelWaiting { waiting } = ev {
                seen.push(waiting);
            }
        }
        assert_eq!(seen, vec![true, false]);
    }

    #[tokio::test]
    async fn silent_sse_emits_waiting_and_times_out() {
        let mut client = CodexModel::new(reqwest::Client::new());
        client.timeouts = StreamTimeouts {
            wait_notice: Duration::from_millis(20),
            stream_idle: Duration::from_millis(60),
            ..StreamTimeouts::default()
        };
        let first = futures_util::stream::iter([Ok(bytes::Bytes::from_static(
            b"data: {\"type\":\"response.created\"}\n\n",
        ))]);
        let stalled = first.chain(futures_util::stream::pending());
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (_cancel, cancel_rx) = watch::channel(false);
        let err = client.read_sse(stalled, tx, cancel_rx, Instant::now()).await.unwrap_err();
        assert!(err.to_string().contains("SSE stream stalled"));
        assert!(matches!(rx.try_recv(), Ok(WireEvent::ModelWaiting { waiting: true })));
    }

    #[test]
    fn unstreamed_reasoning_does_not_inflate_generation_speed() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let t0 = Instant::now() - Duration::from_millis(2500);
        let mut acc = StreamAccumulator::with_start(tx, t0);
        acc.response_created = Some(t0 + Duration::from_millis(100));
        // Reasoning item added & done back-to-back right before completion (hidden reasoning).
        let rs = json!({"type":"reasoning", "id":"rs_1", "summary":[], "encrypted_content":"x"});
        acc.handle_event(&json!({"type":"response.output_item.added", "item":rs}));
        acc.handle_event(&json!({"type":"response.output_item.done", "item":rs}));
        acc.handle_event(&json!({
            "type": "response.completed",
            "response": {
                "id": "r1",
                "output": [rs],
                "usage": {
                    "input_tokens": 1000,
                    "output_tokens": 1200,
                    "output_tokens_details": {"reasoning_tokens": 1150},
                    "total_tokens": 2200
                }
            }
        }));
        let (_, _, usage) = acc.finish();
        assert!(
            usage.generation_ms >= 2000,
            "expected generation_ms to include hidden reasoning window, got {}ms",
            usage.generation_ms
        );
    }
}

#[cfg(test)]
mod perf;
