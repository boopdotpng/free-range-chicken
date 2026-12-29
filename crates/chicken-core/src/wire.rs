use crate::auth::{AuthCredentials, ORIGINATOR, chicken_home};
use crate::types::{HistoryItem, ReasoningEffort, ReasoningSummaryMode, TokenUsage, WireToolCall};
use anyhow::{Context, Result, anyhow, bail};
use eventsource_stream::Eventsource;
use futures_util::{SinkExt, Stream, StreamExt};
use serde_json::{Map, Value};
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
/// A socket that doesn't answer a ping within this is replaced.
const PONG_TIMEOUT: Duration = Duration::from_millis(1500);
const WARM_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const WS_MAX_AGE: Duration = Duration::from_secs(45 * 60); // rotate before 60m server hard-close

#[derive(Debug, Clone)]
pub struct RequestConfig {
    pub model: String,
    pub effort: ReasoningEffort,
    pub summary_mode: ReasoningSummaryMode,
    pub fast_tier: bool,
    pub session_id: String,
    pub tools: Vec<Value>,
}

/// Streaming events emitted by the wire layer during a single model call.
#[derive(Debug, Clone)]
pub enum WireEvent {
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
    /// Fires as soon as ONE tool call finishes streaming (before `Completed`),
    /// enabling Claude Code-style overlapping tool execution!
    ToolCallReady(WireToolCall),
    Completed {
        response_id: Option<String>,
        items: Vec<HistoryItem>,
        usage: TokenUsage,
        cache_drop_warning: Option<String>,
    },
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

/// Codex ChatGPT-OAuth backend. Credentials are re-read (and refreshed) per call.
pub struct CodexModel {
    http: reqwest::Client,
    wire: CodexWireClient,
}

impl CodexModel {
    pub fn new(http: reqwest::Client) -> Self {
        Self {
            wire: CodexWireClient::new(http.clone()),
            http,
        }
    }
}

impl CodexModel {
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
        self.wire.stream_sse(&creds, cfg, input, event_tx, cancel_rx).await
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
        self.wire
            .stream_turn(&creds, cfg, history, event_tx, cancel_rx)
            .await
    }

    async fn warm(&self, session_id: &str) {
        if let Ok(creds) = crate::auth::load_credentials(&self.http).await {
            self.wire.warm(&creds, session_id).await;
        }
    }

    fn fork(&self) -> Arc<dyn ModelClient> {
        Arc::new(CodexModel::new(self.http.clone()))
    }
}

/// Resolves once the cancel flag is true (never resolves if the sender is dropped while false).
pub async fn wait_cancelled(mut rx: watch::Receiver<bool>) {
    loop {
        if *rx.borrow_and_update() {
            return;
        }
        if rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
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
    last_response_id: Option<String>,
    last_input_len: usize,
    last_static_fingerprint: String,
}

pub struct CodexWireClient {
    http: reqwest::Client,
    ws: Arc<Mutex<Option<WsState>>>,
    session_id: Mutex<Option<String>>,
    last_input_tokens: Arc<Mutex<u64>>,
    turn_state_token: Arc<Mutex<Option<String>>>,
}

impl CodexWireClient {
    pub fn new(http: reqwest::Client) -> Self {
        Self {
            http,
            ws: Arc::new(Mutex::new(None)),
            session_id: Mutex::new(None),
            last_input_tokens: Arc::new(Mutex::new(0)),
            turn_state_token: Arc::new(Mutex::new(None)),
        }
    }

    pub async fn is_connected(&self) -> bool {
        self.ws.lock().await.is_some()
    }

    pub async fn reset_connection(&self) {
        *self.ws.lock().await = None;
        *self.last_input_tokens.lock().await = 0;
        *self.turn_state_token.lock().await = None;
    }

    /// Build exact Responses API JSON body with routing keys (`model`, `stream`, `service_tier`) FIRST.
    /// Never uses top-level `instructions` (GPT-6.2+ appends it after `input`, busting KV cache).
    fn build_request_body(
        cfg: &RequestConfig,
        input_values: Vec<Value>,
        previous_response_id: Option<&str>,
    ) -> Value {
        let mut map = Map::new();
        // Routing fields FIRST (gateway inspects prefix incrementally)
        map.insert("model".into(), Value::String(cfg.model.clone()));
        map.insert("stream".into(), Value::Bool(true));
        if cfg.fast_tier {
            map.insert("service_tier".into(), Value::String("priority".into()));
        }
        map.insert("store".into(), Value::Bool(false));
        if let Some(prev) = previous_response_id {
            map.insert(
                "previous_response_id".into(),
                Value::String(prev.to_string()),
            );
        }
        map.insert("input".into(), Value::Array(input_values));
        if !cfg.tools.is_empty() {
            map.insert("tools".into(), Value::Array(cfg.tools.clone()));
            map.insert("tool_choice".into(), Value::String("auto".into()));
            map.insert("parallel_tool_calls".into(), Value::Bool(true));
        }

        let mut reasoning = Map::new();
        reasoning.insert("effort".into(), Value::String(cfg.effort.as_wire().into()));
        if let Some(sum) = cfg.summary_mode.as_wire() {
            reasoning.insert("summary".into(), Value::String(sum.into()));
        }
        map.insert("reasoning".into(), Value::Object(reasoning));

        map.insert(
            "include".into(),
            serde_json::json!(["reasoning.encrypted_content"]),
        );
        let cache_key = clamp_64(&cfg.session_id);
        map.insert("prompt_cache_key".into(), Value::String(cache_key));
        map.insert("text".into(), serde_json::json!({ "verbosity": crate::profile::TEXT_VERBOSITY }));

        Value::Object(map)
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
    pub async fn stream_turn(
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
        h.insert("session-id", header(&clamp_64(session_id))?);
        h.insert("x-client-request-id", header(&Uuid::now_v7().to_string())?);
        let started = Instant::now();
        let (stream, _) = tokio::time::timeout(Duration::from_secs(12), connect_async(req))
            .await
            .map_err(|_| "ws connect timeout".to_owned())?
            .map_err(|e| e.to_string())?;
        tracing::debug!("ws connected in {}ms", started.elapsed().as_millis());
        Ok(WsState {
            stream,
            connected_at: Instant::now(),
            last_response_id: None,
            last_input_len: 0,
            last_static_fingerprint: String::new(),
        })
    }

    /// Have a live socket ready before the next request: open one, or check that the idle one
    /// still answers and replace it if not. Skipped while a request is using the socket; a
    /// request that starts meanwhile waits for this instead of connecting twice.
    pub async fn warm(&self, creds: &AuthCredentials, session_id: &str) {
        let Ok(mut session) = self.session_id.try_lock() else { return };
        if session.as_deref() != Some(session_id) {
            self.reset_connection().await;
            *session = Some(session_id.to_owned());
        }
        let mut ws = self.ws.lock().await;
        if let Some(st) = ws.as_mut() {
            if st.connected_at.elapsed() < WS_MAX_AGE && answers_ping(&mut st.stream).await {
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

        // Proactively rotate socket before 60-minute server close.
        if let Some(st) = ws_guard.as_ref() {
            if st.connected_at.elapsed() >= WS_MAX_AGE {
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
        if let Some(obj) = body.as_object_mut() {
            obj.insert("type".into(), Value::String("response.create".into()));
        }
        let payload = serde_json::to_string(&body)
            .map_err(|e| WsAttemptError::FallbackToSse(e.to_string()))?;

        tokio::select! {
            _ = wait_cancelled(cancel_rx.clone()) => {
                *ws_guard = None;
                return Err(WsAttemptError::Cancelled(Vec::new()));
            }
            result = state.stream.send(WsMessage::Text(payload.into())) => {
                result.map_err(|e| WsAttemptError::FallbackToSse(e.to_string()))?;
            }
        }

        let mut acc = StreamAccumulator::new(event_tx.clone());
        let mut saw_any_event = false;
        // A healthy socket sends `response.created` within a second or two. A reused socket
        // that died quietly (idle NAT timeout, half-closed) sends nothing, ever.
        let first_event_deadline = tokio::time::Instant::now() + WS_FIRST_EVENT_TIMEOUT;

        loop {
            tokio::select! {
                _ = wait_cancelled(cancel_rx.clone()) => {
                    *ws_guard = None;
                    let (_, partial, _) = acc.finish();
                    return Err(WsAttemptError::Cancelled(partial));
                }
                _ = tokio::time::sleep_until(first_event_deadline), if !saw_any_event => {
                    *ws_guard = None;
                    return Err(WsAttemptError::FallbackToSse("ws silent: no event after request".into()));
                }
                msg = state.stream.next() => {
                    match msg {
                        Some(Ok(WsMessage::Text(txt))) => {
                            let val: Value = match serde_json::from_str(&txt) {
                                Ok(v) => v,
                                Err(_) => continue,
                            };
                            if let Some(err) = extract_stream_error(&val) {
                                if !saw_any_event && (err.contains("previous_response_not_found") || err.contains("websocket_connection_limit")) {
                                    return Err(WsAttemptError::FallbackToSse(err));
                                }
                                *ws_guard = None;
                                return Err(WsAttemptError::ApiError(anyhow!("Codex API error: {err}")));
                            }
                            saw_any_event = true;
                            if acc.handle_event(&val) {
                                break;
                            }
                        }
                        Some(Ok(WsMessage::Ping(p))) => {
                            let _ = state.stream.send(WsMessage::Pong(p)).await;
                        }
                        Some(Ok(WsMessage::Close(_))) | None => {
                            if !saw_any_event {
                                return Err(WsAttemptError::FallbackToSse("ws closed before start".into()));
                            }
                            *ws_guard = None;
                            return Err(WsAttemptError::ApiError(anyhow!("WebSocket closed before response.completed")));
                        }
                        Some(Err(e)) => {
                            if !saw_any_event {
                                return Err(WsAttemptError::FallbackToSse(e.to_string()));
                            }
                            *ws_guard = None;
                            return Err(WsAttemptError::ApiError(anyhow!("WebSocket stream error: {e}")));
                        }
                        _ => {}
                    }
                }
            }
        }

        let (resp_id, items, usage) = acc.finish();
        let cache_warning = self.check_cache_anomaly(&usage).await;

        state.last_response_id = resp_id.clone();
        state.last_input_len = history.len() + items.len();
        state.last_static_fingerprint = fp;

        let _ = event_tx.send(WireEvent::Completed {
            response_id: resp_id.clone(),
            items: items.clone(),
            usage: usage.clone(),
            cache_drop_warning: cache_warning.clone(),
        });

        Ok(TurnOutput {
            response_id: resp_id,
            items,
            usage,
            cache_drop_warning: cache_warning,
            cancelled: false,
        })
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

        let mut req = self
            .http
            .post(CODEX_SSE_URL)
            .header("Authorization", format!("Bearer {}", creds.access_token))
            .header("chatgpt-account-id", &creds.account_id)
            .header("originator", ORIGINATOR)
            .header("OpenAI-Beta", "responses=experimental")
            .header("Accept", "text/event-stream")
            .header("Content-Type", "application/json")
            .header("session-id", clamp_64(&cfg.session_id))
            .header("x-client-request-id", Uuid::now_v7().to_string());

        if let Some(ts) = self.turn_state_token.lock().await.as_deref() {
            req = req.header("x-codex-turn-state", ts);
        }

        req = if let Some(zbytes) = compressed {
            req.header("Content-Encoding", "zstd").body(zbytes)
        } else {
            req.body(body_json)
        };

        let resp = tokio::select! {
            _ = wait_cancelled(cancel_rx.clone()) => {
                return Ok(TurnOutput::cancelled(Vec::new()));
            }
            r = req.send() => r.context("Codex SSE request failed")?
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

        self.read_sse(resp.bytes_stream(), event_tx, cancel_rx)
            .await
    }

    async fn read_sse(
        &self,
        bytes: impl Stream<Item = reqwest::Result<bytes::Bytes>> + Unpin,
        event_tx: mpsc::UnboundedSender<WireEvent>,
        cancel_rx: watch::Receiver<bool>,
    ) -> Result<TurnOutput> {
        let mut stream = bytes.eventsource();
        let mut acc = StreamAccumulator::new(event_tx.clone());
        let cancel = wait_cancelled(cancel_rx);
        tokio::pin!(cancel);
        loop {
            let event = tokio::select! {
                _ = &mut cancel => return Ok(TurnOutput::cancelled(acc.finish().1)),
                event = stream.next() => event.context("SSE closed before response.completed")??,
            };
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

        let (resp_id, items, usage) = acc.finish();
        let cache_warning = self.check_cache_anomaly(&usage).await;
        let _ = event_tx.send(WireEvent::Completed {
            response_id: resp_id.clone(),
            items: items.clone(),
            usage: usage.clone(),
            cache_drop_warning: cache_warning.clone(),
        });
        Ok(TurnOutput {
            response_id: resp_id,
            items,
            usage,
            cache_drop_warning: cache_warning,
            cancelled: false,
        })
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

enum WsAttemptError {
    Cancelled(Vec<HistoryItem>),
    FallbackToSse(String),
    ApiError(anyhow::Error),
}

fn clamp_64(s: &str) -> String {
    if s.len() <= 64 {
        s.to_string()
    } else {
        s[..64].to_string()
    }
}

fn extract_stream_error(val: &Value) -> Option<String> {
    let typ = val.get("type").and_then(|v| v.as_str()).unwrap_or("");
    if typ == "error" {
        let msg = val
            .get("message")
            .or_else(|| val.get("error").and_then(|e| e.get("message")))
            .and_then(|v| v.as_str())
            .unwrap_or("unknown error");
        let code = val
            .get("code")
            .or_else(|| val.get("error").and_then(|e| e.get("code")))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        return Some(if code.is_empty() {
            msg.to_string()
        } else {
            format!("{code}: {msg}")
        });
    }
    if typ == "response.incomplete" {
        let reason = val
            .pointer("/response/incomplete_details/reason")
            .and_then(Value::as_str)
            .unwrap_or("unknown reason");
        return Some(format!("response incomplete: {reason}"));
    }
    if typ == "response.failed" {
        let err = val.get("response").and_then(|r| r.get("error"));
        let msg = err
            .and_then(|e| e.get("message"))
            .and_then(|v| v.as_str())
            .unwrap_or("response failed");
        let code = err
            .and_then(|e| e.get("code"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        return Some(if code.is_empty() {
            msg.to_string()
        } else {
            format!("{code}: {msg}")
        });
    }
    None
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
    tool_partials: HashMap<String, (String, String, bool, String)>, // item_id -> (call_id, name, is_custom, args)
    /// When the request went out (over SSE, when its headers came back).
    started: Instant,
    first_output: Option<Instant>,
    completed: Option<Instant>,
}

impl StreamAccumulator {
    fn new(tx: mpsc::UnboundedSender<WireEvent>) -> Self {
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
            started: Instant::now(),
            first_output: None,
            completed: None,
        }
    }

    fn handle_event(&mut self, val: &Value) -> bool {
        let typ = val.get("type").and_then(|v| v.as_str()).unwrap_or("");
        match typ {
            "response.created" => {
                if let Some(id) = val
                    .get("response")
                    .and_then(|r| r.get("id"))
                    .and_then(|v| v.as_str())
                {
                    self.response_id = Some(id.to_string());
                }
            }
            "response.output_item.added" => {
                self.first_output.get_or_insert_with(Instant::now);
                if let Some(item) = val.get("item") {
                    let itype = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
                    let id = item
                        .get("id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    match itype {
                        "message" => {
                            let phase = item
                                .get("phase")
                                .and_then(|v| v.as_str())
                                .map(|s| s.to_string());
                            self.item_phases.insert(id, phase);
                        }
                        "reasoning" => {
                            let _ = self.tx.send(WireEvent::ReasoningStarted { item_id: id });
                        }
                        "function_call" | "custom_tool_call" => {
                            let is_custom = itype == "custom_tool_call";
                            let call_id = item
                                .get("call_id")
                                .and_then(|v| v.as_str())
                                .unwrap_or(&id)
                                .to_string();
                            let name = item
                                .get("name")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string();
                            self.tool_partials.insert(
                                id.clone(),
                                (call_id.clone(), name.clone(), is_custom, String::new()),
                            );
                            let _ = self.tx.send(WireEvent::ToolCallStarted {
                                id,
                                call_id,
                                name,
                                is_custom,
                            });
                        }
                        _ => {}
                    }
                }
            }
            "response.reasoning_summary_text.delta" => {
                let item_id = val
                    .get("item_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if let Some(delta) = val.get("delta").and_then(|v| v.as_str()) {
                    self.item_summaries
                        .entry(item_id.clone())
                        .or_default()
                        .push_str(delta);
                    let _ = self.tx.send(WireEvent::ReasoningSummaryDelta {
                        item_id,
                        delta: delta.to_string(),
                    });
                }
            }
            "response.reasoning_summary_text.done" => {
                let item_id = val
                    .get("item_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let full = val
                    .get("text")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
                    .or_else(|| self.item_summaries.get(&item_id).cloned())
                    .unwrap_or_default();
                let _ = self
                    .tx
                    .send(WireEvent::ReasoningSummaryDone { item_id, full });
            }
            "response.output_text.delta" => {
                let item_id = val
                    .get("item_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let phase = self.item_phases.get(&item_id).cloned().flatten();
                if let Some(delta) = val.get("delta").and_then(|v| v.as_str()) {
                    self.item_texts
                        .entry(item_id.clone())
                        .or_default()
                        .push_str(delta);
                    let _ = self.tx.send(WireEvent::TextDelta {
                        item_id,
                        phase,
                        delta: delta.to_string(),
                    });
                }
            }
            "response.output_text.done" => {
                let item_id = val
                    .get("item_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let phase = self.item_phases.get(&item_id).cloned().flatten();
                let full = val
                    .get("text")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
                    .or_else(|| self.item_texts.get(&item_id).cloned())
                    .unwrap_or_default();
                let _ = self.tx.send(WireEvent::TextDone {
                    item_id,
                    phase,
                    full,
                });
            }
            "response.function_call_arguments.delta" | "response.custom_tool_call_input.delta" => {
                let item_id = val
                    .get("item_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if let Some(delta) = val.get("delta").and_then(|v| v.as_str()) {
                    if let Some(entry) = self.tool_partials.get_mut(&item_id) {
                        entry.3.push_str(delta);
                    }
                    let _ = self.tx.send(WireEvent::ToolCallArgsDelta {
                        item_id,
                        delta: delta.to_string(),
                    });
                }
            }
            "response.output_item.done" => {
                if let Some(item) = val.get("item") {
                    if item.get("type").and_then(|v| v.as_str()) == Some("reasoning") {
                        let item_id = item.get("id").and_then(|v| v.as_str()).unwrap_or("");
                        let _ = self.tx.send(WireEvent::ReasoningDone {
                            item_id: item_id.to_string(),
                        });
                    }
                    self.ingest_done_item(item);
                }
            }
            "response.completed" | "response.done" => {
                self.completed = Some(Instant::now());
                if let Some(resp) = val.get("response") {
                    if let Some(id) = resp.get("id").and_then(|v| v.as_str()) {
                        self.response_id = Some(id.to_string());
                    }
                    if let Some(u) = resp.get("usage") {
                        self.usage = parse_usage(u);
                    }
                    if let Some(arr) = resp.get("output").and_then(Value::as_array) {
                        for item in arr {
                            self.ingest_done_item(item);
                        }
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
        let itype = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
        match itype {
            "compaction" => {
                let field = |k: &str| item.get(k).and_then(Value::as_str).unwrap_or("").to_string();
                self.completed_items.push(HistoryItem::Compaction {
                    id: field("id"),
                    encrypted_content: field("encrypted_content"),
                });
            }
            "reasoning" => {
                let id = item
                    .get("id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let summary: Vec<String> = item
                    .get("summary")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|s| s.get("text").and_then(|t| t.as_str()))
                            .map(|s| s.to_string())
                            .collect()
                    })
                    .unwrap_or_default();
                let encrypted_content = item
                    .get("encrypted_content")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                self.completed_items.push(HistoryItem::Reasoning {
                    id,
                    summary,
                    encrypted_content,
                });
            }
            "message" => {
                let id = item
                    .get("id")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                let phase = item
                    .get("phase")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                let text = item
                    .get("content")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|c| c.get("text").and_then(|t| t.as_str()))
                            .collect::<Vec<_>>()
                            .join("")
                    })
                    .unwrap_or_default();
                self.completed_items
                    .push(HistoryItem::AssistantMessage { id, phase, text });
            }
            "function_call" | "custom_tool_call" => {
                let is_custom = itype == "custom_tool_call";
                let id = item
                    .get("id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let call_id = item
                    .get("call_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or(&id)
                    .to_string();
                let name = item
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let arguments = if is_custom {
                    item.get("input")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string())
                } else {
                    item.get("arguments")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string())
                }
                .or_else(|| self.tool_partials.get(&id).map(|t| t.3.clone()))
                .unwrap_or_default();

                let tc = WireToolCall {
                    id: id.clone(),
                    call_id: call_id.clone(),
                    name: name.clone(),
                    is_custom,
                    arguments: arguments.clone(),
                };
                self.completed_items.push(HistoryItem::ToolCall {
                    id,
                    call_id,
                    name,
                    is_custom,
                    arguments,
                });
                // Fire immediately for overlapping tool execution!
                let _ = self.tx.send(WireEvent::ToolCallReady(tc));
            }
            _ => {}
        }
    }

    fn finish(mut self) -> (Option<String>, Vec<HistoryItem>, TokenUsage) {
        if let (Some(first), Some(done)) = (self.first_output, self.completed) {
            self.usage.first_output_ms = first.duration_since(self.started).as_millis() as u64;
            self.usage.generation_ms = done.duration_since(first).as_millis() as u64;
        }
        (self.response_id, self.completed_items, self.usage)
    }
}

fn parse_usage(u: &Value) -> TokenUsage {
    let input_tokens = u.get("input_tokens").and_then(|v| v.as_u64()).unwrap_or(0);
    let cached_input_tokens = u
        .get("input_tokens_details")
        .and_then(|d| d.get("cached_tokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let output_tokens = u.get("output_tokens").and_then(|v| v.as_u64()).unwrap_or(0);
    let reasoning_output_tokens = u
        .get("output_tokens_details")
        .and_then(|d| d.get("reasoning_tokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let total_tokens = u
        .get("total_tokens")
        .and_then(|v| v.as_u64())
        .unwrap_or(input_tokens + output_tokens);
    TokenUsage {
        input_tokens,
        cached_input_tokens,
        output_tokens,
        reasoning_output_tokens,
        total_tokens,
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
    };
    let input = vec![
        serde_json::json!({
            "type": "message",
            "role": "developer",
            "content": [{
                "type": "input_text",
                "text": "Write a concise 3-5 word title for this coding session based on the user's opening message. Output ONLY the plain title: no quotes, no markdown, no trailing period."
            }]
        }),
        serde_json::json!({
            "type": "message",
            "role": "user",
            "content": [{
                "type": "input_text",
                "text": snippet
            }]
        }),
    ];
    let (tx, mut rx) = mpsc::unbounded_channel();
    let (_cancel_tx, cancel_rx) = watch::channel(false);
    let collector = tokio::spawn(async move {
        let mut out = String::new();
        while let Some(ev) = rx.recv().await {
            if let WireEvent::TextDelta { delta, .. } = ev {
                out.push_str(&delta);
            }
        }
        out
    });
    model.stream_raw(&cfg, input, tx, cancel_rx).await?;
    let raw = collector.await.unwrap_or_default();
    let first = raw.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
    let cleaned: String = first
        .trim()
        .trim_matches(['"', '\'', '`', '*'])
        .trim_end_matches('.')
        .trim()
        .chars()
        .filter(|c| !c.is_control())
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
    use serde_json::json;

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
        let (tx, mut events) = mpsc::unbounded_channel();
        let (_cancel, rx) = watch::channel(false);
        let client = CodexWireClient::new(reqwest::Client::new());
        let result = client.read_sse(chunks, tx, rx).await.unwrap();
        assert!(
            matches!(result.items.as_slice(), [HistoryItem::ToolCall { .. },
            HistoryItem::AssistantMessage { text, .. }] if text == "🐓")
        );
        assert!(matches!(events.try_recv(), Ok(WireEvent::ToolCallReady(_))));
        assert!(matches!(events.try_recv(), Ok(WireEvent::Completed { .. })));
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
        let (tx, mut events) = mpsc::unbounded_channel();
        let (_cancel, rx) = watch::channel(false);
        let client = CodexWireClient::new(reqwest::Client::new());
        client.read_sse(chunks, tx, rx).await.unwrap();
        assert!(matches!(events.try_recv(), Ok(WireEvent::ReasoningStarted { item_id }) if item_id == "rs_1"));
        assert!(matches!(events.try_recv(), Ok(WireEvent::ReasoningDone { item_id }) if item_id == "rs_1"));
    }

    #[tokio::test]
    async fn truncated_sse_is_not_a_completed_turn() {
        let chunks = futures_util::stream::iter([Ok(bytes::Bytes::from_static(
            b"data: {\"type\":\"response.created\"}\n\n",
        ))]);
        let (tx, mut events) = mpsc::unbounded_channel();
        let (_cancel, rx) = watch::channel(false);
        let client = CodexWireClient::new(reqwest::Client::new());
        let err = client.read_sse(chunks, tx, rx).await.unwrap_err();
        assert!(err.to_string().contains("before response.completed"));
        assert!(events.try_recv().is_err());
    }
}

#[cfg(test)]
mod perf;
