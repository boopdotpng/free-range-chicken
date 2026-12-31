//! Generic ACP-backed engine (`AcpEngine` + `AcpHandle`), parameterized by [`AcpProfile`]
//! so Antigravity (Gemini) and Claude share one driver without duplicating UI or session plumbing.
use crate::engine::{BtwEvent, Settings, TurnReport, Wakeup, format_user_shell_item};
use crate::handoff::{HandoffTurn, extract_handoff_turns};
use crate::loops::{LoopSnapshot, LoopTable};
use crate::models::{ModelInfo, ProviderKind};
use crate::session::{SessionStore, load_acp_session_id, save_acp_session_id};
use crate::types::{
    ActivityCategory, AgentEvent, AudioAttachment, HistoryItem, ImageAttachment, QuestionOption,
    QuestionResponse, QuestionSpec, ReasoningEffort, ReasoningSummaryMode, TokenUsage, UserSource,
};
use anyhow::{Context, Result, anyhow, bail};
use chicken_acp::antigravity::{
    self, ParsedElicitation, ToolCallSnapshot, allow_permission_response, build_spawn_config,
    extract_diffstat, extract_elicitation_form, extract_permission_question,
    find_antigravity_binary, find_thinking_config, is_forwarded_child_tool_call,
    is_sign_in_required, is_update_steps_call, session_meta, version_supports_open_access,
};
use chicken_acp::claude;
use chicken_acp::protocol::{
    ConfigOption, ContentBlock, ElicitationResponse, McpEnvVar, McpHeader, InitializeResult, McpServerConfig,
    ModelTokens, PermissionOutcome, PromptResult,
    RequestPermissionResponse, SessionUpdate,
};
use chicken_acp::{AcpClient, IncomingMessage, ServerRequest};
use chicken_mcp::discover_mcp_configs_with_warnings;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, mpsc, oneshot, watch};

/// Profile describing an ACP agent flavor.
#[derive(Debug, Clone)]
pub struct AcpProfile {
    pub provider: ProviderKind,
    pub preferred_auth_method: String,
    /// Optional concise note appended to the agent's system prompt when supported.
    pub system_prompt_append: Option<String>,
}

impl AcpProfile {
    pub fn antigravity() -> Self {
        Self {
            provider: ProviderKind::Antigravity,
            preferred_auth_method: "oauth-personal".to_owned(),
            system_prompt_append: None,
        }
    }

    pub fn claude() -> Self {
        Self {
            provider: ProviderKind::Claude,
            // The adapter uses the `claude` CLI's own sign-in.
            preferred_auth_method: String::new(),
            system_prompt_append: None,
        }
    }
}

pub struct AcpOptions {
    pub cwd: PathBuf,
    pub home: PathBuf,
    pub profile: AcpProfile,
    pub model_info: ModelInfo,
    pub effort: ReasoningEffort,
    pub fast: bool,
    pub resume_session: Option<String>,
    pub connect_mcp: bool,
    pub trust_workspace: bool,
    pub yolo: bool,
    pub initial_handoff: Option<String>,
}

struct LiveAcp {
    client: AcpClient,
    incoming: mpsc::UnboundedReceiver<IncomingMessage>,
    acp_session_id: String,
    options: Vec<ConfigOption>,
    applied_model: Option<String>,
    applied: Option<Settings>,
}

impl LiveAcp {
    async fn set_option(&mut self, id: &str, value: &str) -> Result<()> {
        let options = self.client.session_set_config_option(&self.acp_session_id, id, value).await?;
        if !options.is_empty() {
            self.options = options;
        }
        Ok(())
    }
}

struct SteerPayload {
    text: String,
    images: Vec<ImageAttachment>,
    audio: Vec<AudioAttachment>,
}

struct Shared {
    cwd: PathBuf,
    home: PathBuf,
    trust_workspace: bool,
    loops: LoopTable,
    context_tokens: AtomicU64,
    /// The conversation as plain text, for a `/btw` whose agent can't copy the session.
    turns: std::sync::Mutex<Vec<HandoffTurn>>,
    session_id: String,
    session_dir: PathBuf,
    profile: AcpProfile,
    mcp_servers: Vec<McpServerConfig>,
    model: std::sync::Mutex<ModelInfo>,
    settings: std::sync::Mutex<Settings>,
    yolo: AtomicBool,
    running: AtomicBool,
    has_question_ui: AtomicBool,
    cancel_tx: watch::Sender<bool>,
    live: Mutex<Option<LiveAcp>>,
    pending_questions: std::sync::Mutex<HashMap<String, oneshot::Sender<QuestionResponse>>>,
    question_seq: AtomicU64,
    steer_tx: mpsc::UnboundedSender<SteerPayload>,
    events_tx: mpsc::UnboundedSender<AgentEvent>,
}

#[derive(Clone)]
pub struct AcpHandle {
    shared: Arc<Shared>,
}

impl AcpHandle {
    pub fn session_id(&self) -> String {
        self.shared.session_id.clone()
    }

    pub fn is_running(&self) -> bool {
        self.shared.running.load(Ordering::SeqCst)
    }

    pub fn settings(&self) -> Settings {
        *self.shared.settings.lock().unwrap()
    }

    pub fn update_settings(&self, f: impl FnOnce(&mut Settings)) {
        f(&mut self.shared.settings.lock().unwrap());
    }

    pub fn model(&self) -> ModelInfo {
        self.shared.model.lock().unwrap().clone()
    }

    pub fn set_model(&self, info: ModelInfo) {
        let mut s = self.shared.settings.lock().unwrap();
        s.effort = info.clamp_effort(s.effort);
        *self.shared.model.lock().unwrap() = info;
    }

    pub fn yolo(&self) -> bool {
        self.shared.yolo.load(Ordering::SeqCst)
    }

    pub fn set_yolo(&self, yolo: bool) {
        let prev = self.shared.yolo.swap(yolo, Ordering::SeqCst);
        if prev != yolo {
            let _ = self.shared.events_tx.send(AgentEvent::FenceChanged { yolo, agents_own: true });
            // Also reaches a turn that is running.
            let shared = self.shared.clone();
            tokio::spawn(async move {
                if let Some(live) = shared.live.lock().await.as_mut()
                    && let Err(e) = apply_permission_mode(&shared, live).await
                {
                    let message = format!("couldn't change the permission mode: {e:#}");
                    let _ = shared.events_tx.send(AgentEvent::Error { message });
                }
            });
        }
    }

    fn loops_updated(&self) {
        let _ = self.shared.events_tx.send(AgentEvent::LoopsUpdated { loops: self.list_loops() });
    }

    pub fn add_loop(&self, interval: Duration, prompt: String, max_runs: Option<u64>) -> LoopSnapshot {
        let snapshot = self.shared.loops.add(interval, prompt, max_runs);
        self.loops_updated();
        snapshot
    }

    pub fn cancel_loop(&self, id: Option<&str>) -> Vec<String> {
        let removed = self.shared.loops.cancel(id);
        self.loops_updated();
        removed
    }

    pub fn list_loops(&self) -> Vec<LoopSnapshot> {
        self.shared.loops.list()
    }

    pub async fn account_usage(&self) -> Result<crate::usage::AccountUsage> {
        if self.shared.profile.provider != ProviderKind::Claude {
            return crate::usage::fetch_antigravity_account_usage().await;
        }
        ensure_live_session(&self.shared).await?;
        let client = self.shared.live.lock().await.as_ref().map(|l| l.client.clone());
        crate::usage::fetch_claude_account_usage(&client.context("ACP session missing")?).await
    }

    /// Ask a side question (`/btw`) in a throwaway copy of the session, in its own process, so
    /// the thread and any running turn never see it.
    pub fn ask_btw(&self, question: String) -> (mpsc::UnboundedReceiver<BtwEvent>, watch::Sender<bool>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let (cancel_tx, mut cancel_rx) = watch::channel(false);
        let shared = self.shared.clone();
        tokio::spawn(async move {
            let done = tokio::select! {
                done = answer_btw(&shared, question.trim(), &tx) => done,
                Ok(()) = cancel_rx.changed() => return,
            };
            let _ = tx.send(match done {
                Ok(()) => BtwEvent::Done,
                Err(e) => BtwEvent::Error(format!("{e:#}")),
            });
        });
        (rx, cancel_tx)
    }

    pub fn enable_question_ui(&self) {
        self.shared.has_question_ui.store(true, Ordering::SeqCst);
    }

    pub fn answer_question(&self, id: &str, response: QuestionResponse) -> bool {
        let mut pending = self.shared.pending_questions.lock().unwrap();
        pending.remove(id).is_some_and(|tx| tx.send(response).is_ok())
    }

    /// Pre-spawn and initialize the agent in the background while the user is typing.
    pub fn warm(&self) {
        let shared = self.shared.clone();
        tokio::spawn(async move {
            let _ = ensure_live_session(&shared).await;
        });
    }

    /// Steer an in-flight ACP turn directly.
    pub fn steer_media(
        &self,
        text: String,
        images: Vec<ImageAttachment>,
        audio: Vec<AudioAttachment>,
    ) -> bool {
        if !self.is_running()
            || *self.shared.cancel_tx.borrow()
            || (text.trim().is_empty() && images.is_empty() && audio.is_empty())
        {
            return false;
        }
        self.shared
            .steer_tx
            .send(SteerPayload {
                text,
                images,
                audio,
            })
            .is_ok()
    }

    pub fn cancel(&self) {
        if self.is_running() {
            self.shared.cancel_tx.send_replace(true);
        }
        self.shared.pending_questions.lock().unwrap().clear();
    }
}

pub struct AcpEngine {
    shared: Arc<Shared>,
    session: SessionStore,
    _writer: std::fs::File,
    history: Vec<HistoryItem>,
    display_history: Vec<HistoryItem>,
    steer_rx: mpsc::UnboundedReceiver<SteerPayload>,
    pending_handoff: Option<String>,
    pending_user_shells: Vec<String>,
    model_calls: u64,
    context_tokens: u64,
    agents_started: usize,
}

impl AcpEngine {
    pub async fn new(
        opts: AcpOptions,
    ) -> Result<(Self, AcpHandle, mpsc::UnboundedReceiver<AgentEvent>)> {
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let (steer_tx, steer_rx) = mpsc::unbounded_channel();

        let session = SessionStore::open_with_provider(
            &opts.home,
            opts.resume_session.as_deref(),
            &opts.cwd,
            &opts.model_info.slug,
            opts.profile.provider,
            None,
            None,
            None,
            None,
            None,
        )?;
        let writer = session.claim_writer()?;

        let mut mcp_servers = Vec::new();
        if opts.connect_mcp && opts.trust_workspace {
            let (configs, warnings) = discover_mcp_configs_with_warnings(&opts.cwd);
            for warning in warnings {
                let _ = events_tx.send(AgentEvent::Error {
                    message: format!("MCP config warning: {warning}"),
                });
            }
            for cfg in configs {
                if let Some(command) = cfg.command {
                    mcp_servers.push(McpServerConfig::Stdio {
                        name: cfg.name,
                        command,
                        args: cfg.args,
                        env: cfg
                            .env
                            .into_iter()
                            .map(|(name, value)| McpEnvVar { name, value })
                            .collect(),
                    });
                } else if let Some(url) = cfg.url {
                    mcp_servers.push(McpServerConfig::Http {
                        transport_type: "http".to_owned(),
                        name: cfg.name,
                        url,
                        headers: cfg
                            .headers
                            .into_iter()
                            .map(|(name, value)| McpHeader { name, value })
                            .collect(),
                    });
                }
            }
        }

        let resumed = opts.resume_session.is_some();
        let mut history = if resumed {
            session.load_history()?
        } else {
            Vec::new()
        };
        let mut pending_handoff = None;
        if !resumed
            && let Some(handoff) = opts.initial_handoff.filter(|s| !s.trim().is_empty())
        {
            let item = HistoryItem::notice(UserSource::Context, handoff.clone());
            session.append_history(&item)?;
            history.push(item);
            pending_handoff = Some(handoff);
        }
        let display_history = history.clone();

        let shared = Arc::new(Shared {
            cwd: opts.cwd,
            home: opts.home,
            trust_workspace: opts.trust_workspace,
            loops: LoopTable::default(),
            context_tokens: AtomicU64::new(0),
            turns: std::sync::Mutex::new(extract_handoff_turns(&history)),
            session_id: session.session_id.clone(),
            session_dir: session.session_dir.clone(),
            profile: opts.profile,
            mcp_servers,
            model: std::sync::Mutex::new(opts.model_info),
            settings: std::sync::Mutex::new(Settings {
                effort: opts.effort,
                summary_mode: ReasoningSummaryMode::Auto,
                fast: opts.fast,
            }),
            yolo: AtomicBool::new(opts.yolo),
            running: AtomicBool::new(false),
            has_question_ui: AtomicBool::new(false),
            cancel_tx: watch::channel(false).0,
            live: Mutex::new(None),
            pending_questions: std::sync::Mutex::default(),
            question_seq: AtomicU64::new(1),
            steer_tx,
            events_tx,
        });

        let handle = AcpHandle {
            shared: shared.clone(),
        };
        let engine = Self {
            shared,
            session,
            _writer: writer,
            history,
            display_history,
            steer_rx,
            pending_handoff,
            pending_user_shells: Vec::new(),
            model_calls: 0,
            context_tokens: 0,
            agents_started: 0,
        };
        Ok((engine, handle, events_rx))
    }

    pub fn session_id(&self) -> String {
        self.session.session_id.clone()
    }

    pub fn session_dir(&self) -> PathBuf {
        self.session.session_dir.clone()
    }

    pub fn has_messages(&self) -> bool {
        self.history.iter().any(|i| {
            matches!(
                i,
                HistoryItem::User {
                    source: UserSource::Human | UserSource::Legacy,
                    ..
                } | HistoryItem::AssistantMessage { .. }
            )
        })
    }

    pub fn display_history(&self) -> &[HistoryItem] {
        &self.display_history
    }

    pub async fn record_user_shell(
        &mut self,
        command: &str,
        output: &str,
        exit_code: Option<i32>,
        interrupted: bool,
    ) {
        let formatted = format_user_shell_item(command, output, exit_code, interrupted);
        let item = HistoryItem::notice(UserSource::Context, formatted.clone());
        let _ = self.session.append_history(&item);
        self.history.push(item.clone());
        self.display_history.push(item);
        self.pending_user_shells.push(formatted);
    }

    pub async fn compact(&mut self) -> Result<()> {
        let report = self.run_turn(UserSource::Context, "/compact", Vec::new(), Vec::new()).await?;
        if report.cancelled {
            bail!("compaction interrupted");
        }
        Ok(())
    }

    /// Waits until a `/loop` fires. Cancel-safe.
    pub async fn next_wakeup(&self) -> Wakeup {
        let loops = self.shared.loops.wait_next_due().await;
        self.emit(AgentEvent::LoopsUpdated { loops: self.shared.loops.list() });
        Wakeup { loops, ..Default::default() }
    }

    pub async fn run_wakeup_turn(&mut self, wake: &Wakeup) -> Result<TurnReport> {
        self.run_turn(UserSource::Wakeup, &wake.text(), Vec::new(), Vec::new()).await
    }

    pub async fn shutdown(&mut self) {
        if let Some(live) = self.shared.live.lock().await.take() {
            live.client.shutdown().await;
        }
    }

    pub async fn run_turn_media(
        &mut self,
        text: &str,
        images: Vec<ImageAttachment>,
        audio: Vec<AudioAttachment>,
    ) -> Result<TurnReport> {
        self.run_turn(UserSource::Human, text, images, audio).await
    }

    async fn run_turn(
        &mut self,
        source: UserSource,
        text: &str,
        images: Vec<ImageAttachment>,
        audio: Vec<AudioAttachment>,
    ) -> Result<TurnReport> {
        self.shared.cancel_tx.send_replace(false);
        self.shared.running.store(true, Ordering::SeqCst);
        let started = Instant::now();

        let res = self.run_turn_inner(source, text, images, audio).await;

        self.shared.running.store(false, Ordering::SeqCst);
        self.shared.pending_questions.lock().unwrap().clear();
        let elapsed_ms = started.elapsed().as_millis() as u64;

        match res {
            Ok((final_text, cancelled, summary)) => {
                self.emit(AgentEvent::TurnFinished {
                    elapsed_ms,
                    summary: summary.clone(),
                    cancelled,
                });
                Ok(TurnReport {
                    final_text,
                    cancelled,
                    elapsed_ms,
                    summary,
                    context_full: false,
                })
            }
            Err(e) => {
                self.emit(AgentEvent::Error {
                    message: format!("{e:#}"),
                });
                self.emit(AgentEvent::TurnFinished {
                    elapsed_ms,
                    summary: String::new(),
                    cancelled: false,
                });
                Err(e)
            }
        }
    }

    async fn run_turn_inner(
        &mut self,
        source: UserSource,
        text: &str,
        images: Vec<ImageAttachment>,
        audio: Vec<AudioAttachment>,
    ) -> Result<(String, bool, String)> {
        self.model_calls += 1;
        let is_compact = text.trim() == "/compact";
        if !is_compact {
            let user_item = HistoryItem::User {
                source,
                text: text.to_owned(),
                images: images.clone(),
                audio: audio.clone(),
                questions: Vec::new(),
            };
            self.push_history(user_item);
        }

        self.emit(AgentEvent::TurnStarted {
            turn_id: self.model_calls,
        });
        self.emit(AgentEvent::ModelRequestStarted {
            model_call: self.model_calls,
        });

        // Ensure ACP process + session is ready (reusing warmed session if available).
        ensure_live_session(&self.shared).await?;

        // Apply model & thinking level before sending prompt.
        let (client, acp_session_id, model_slug, fast) = {
            let mut guard = self.shared.live.lock().await;
            let live = guard.as_mut().context("ACP session missing")?;
            let model = self.shared.model.lock().unwrap().clone();
            let settings = *self.shared.settings.lock().unwrap();
            apply_permission_mode(&self.shared, live).await?;
            apply_model_and_settings(live, &model, settings, &self.shared.events_tx).await?;
            (
                live.client.clone(),
                live.acp_session_id.clone(),
                model.slug.clone(),
                live.applied.is_some_and(|s| s.fast),
            )
        };

        // Compose prompt content blocks (including one-shot handoff + buffered `!` user shell outputs).
        let mut prefix_parts = Vec::new();
        if let Some(handoff) = self.pending_handoff.take() {
            prefix_parts.push(handoff);
        }
        if !self.pending_user_shells.is_empty() {
            prefix_parts.extend(std::mem::take(&mut self.pending_user_shells));
        }
        let full_text = if prefix_parts.is_empty() {
            text.to_owned()
        } else if text.trim().is_empty() {
            prefix_parts.join("\n\n")
        } else {
            format!("{}\n\n{}", prefix_parts.join("\n\n"), text)
        };
        let blocks = build_content_blocks(&full_text, &images, &audio);
        anyhow::ensure!(!blocks.is_empty(), "empty prompt");

        // Drain any stale steers before starting.
        while self.steer_rx.try_recv().is_ok() {}

        let mut cancel_rx = self.shared.cancel_tx.subscribe();
        let prompt = |blocks: Vec<ContentBlock>| {
            let (client, sid) = (client.clone(), acp_session_id.clone());
            Box::pin(async move { client.session_prompt(&sid, &blocks).await }) as PromptFuture
        };
        let mut prompt_fut = prompt(blocks);
        // Each gives back its blocks if the turn had ended before it arrived.
        let mut steers = tokio::task::JoinSet::<Option<Vec<ContentBlock>>>::new();
        // `agy` ends a prompt when a steer comes in, and goes on under the steer's own prompt.
        let mut follow_ups = std::collections::VecDeque::new();
        let steers_by_request = self.shared.profile.provider == ProviderKind::Claude;

        let mut state = TurnTranslator::new(acp_session_id.clone(), model_slug.clone());
        state.context_tokens = self.context_tokens;
        state.thread_id = self.shared.session_id.clone();
        state.agents_started = self.agents_started;
        let give_up = tokio::time::sleep(CANCEL_GRACE);
        tokio::pin!(give_up);
        let mut unresponsive = false;
        let mut cancel_sent = false;
        let mut cancelled = false;
        let mut prompt_result = None;
        let mut server_error: Option<anyhow::Error> = None;

        // Hold the `live` mutex only to take `incoming` for the duration of the turn so
        // concurrent control operations never deadlock.
        let mut incoming = {
            let mut guard = self.shared.live.lock().await;
            let live = guard.as_mut().context("ACP session missing")?;
            std::mem::replace(&mut live.incoming, mpsc::unbounded_channel().1)
        };

        loop {
            tokio::select! {
                biased;
                res = &mut prompt_fut => {
                    let mut late = Vec::new();
                    while let Some(steer) = steers.join_next().await {
                        late.extend(steer.ok().flatten().unwrap_or_default());
                    }
                    if let Ok(result) = &res {
                        if let Some(next) = follow_ups.pop_front() {
                            self.record_result(result, &mut state, !is_compact, fast);
                            prompt_fut = joined(next);
                            continue;
                        }
                        if !late.is_empty() && !cancel_sent {
                            self.record_result(result, &mut state, !is_compact, fast);
                            prompt_fut = prompt(late);
                            continue;
                        }
                    }
                    match res {
                        Ok(pr) => {
                            if pr.stop_reason.as_deref() == Some("cancelled") {
                                cancelled = true;
                            }
                            prompt_result = Some(pr);
                        }
                        Err(e) => {
                            if cancel_sent {
                                cancelled = true;
                            } else {
                                server_error = Some(e);
                            }
                        }
                    }
                    break;
                }
                Ok(()) = cancel_rx.changed(), if !cancel_sent => {
                    if *cancel_rx.borrow() {
                        cancel_sent = true;
                        cancelled = true;
                        let _ = client.session_cancel(&acp_session_id);
                        give_up.as_mut().reset(tokio::time::Instant::now() + CANCEL_GRACE);
                    }
                }
                () = &mut give_up, if cancel_sent => {
                    unresponsive = true;
                    break;
                }
                Some(steer) = self.steer_rx.recv() => {
                    let s_blocks = build_content_blocks(&steer.text, &steer.images, &steer.audio);
                    if !s_blocks.is_empty() {
                        let s_client = client.clone();
                        let s_sid = acp_session_id.clone();
                        if steers_by_request {
                            steers.spawn(async move {
                                let sent = s_client.session_steer(&s_sid, &s_blocks).await;
                                (!sent.unwrap_or(false)).then_some(s_blocks)
                            });
                        } else {
                            follow_ups.push_back(tokio::spawn(async move {
                                s_client.session_prompt(&s_sid, &s_blocks).await
                            }));
                        }
                        if !steer.text.trim().is_empty() {
                            self.emit(AgentEvent::SteerInjected { text: steer.text.clone() });
                        }
                        self.push_history(HistoryItem::User {
                            source: UserSource::Human,
                            text: steer.text,
                            images: steer.images,
                            audio: steer.audio,
                            questions: Vec::new(),
                        });
                    }
                }
                Some(msg) = incoming.recv() => {
                    match msg {
                        IncomingMessage::SessionUpdate(notif) => {
                            let emitted = state.handle_update(notif.update, &self.shared.cwd);
                            self.deliver(emitted, &mut state, fast);
                        }
                        IncomingMessage::ThinkingTokens { session_id, tokens } => {
                            if session_id == acp_session_id {
                                let emitted = state.thinking(tokens);
                                self.deliver(emitted, &mut state, fast);
                            }
                        }
                        IncomingMessage::Request(req) => {
                            self.handle_server_request(&client, req);
                        }
                        IncomingMessage::Exited { detail } => {
                            if !cancel_sent {
                                server_error = Some(anyhow!(detail));
                            }
                            break;
                        }
                    }
                }
            }
        }

        // Drain any remaining buffered notifications emitted right before PromptResult returned.
        while let Ok(msg) = incoming.try_recv() {
            match msg {
                IncomingMessage::SessionUpdate(notif) => {
                    let emitted = state.handle_update(notif.update, &self.shared.cwd);
                    self.deliver(emitted, &mut state, fast);
                }
                IncomingMessage::Request(req) => {
                    self.handle_server_request(&client, req);
                }
                IncomingMessage::ThinkingTokens { .. } => {}
                IncomingMessage::Exited { .. } => {}
            }
        }

        // Return the incoming channel back to `live`, or drop `live` on an error so the next turn
        // gets a clean process. `agy` needs that after a cancel too (as in T3's
        // `restartRuntimeAfterInterrupt`).
        {
            let mut guard = self.shared.live.lock().await;
            if server_error.is_some() || unresponsive || (cancelled && !steers_by_request) {
                if let Some(live) = guard.take() {
                    live.client.shutdown().await;
                }
            } else if let Some(live) = guard.as_mut() {
                live.incoming = incoming;
            }
        }

        // Finalize any open reasoning/prose blocks.
        let finalized = state.finish(cancelled);
        self.deliver(finalized, &mut state, fast);

        if let Some(result) = &prompt_result {
            self.record_result(result, &mut state, !is_compact, fast);
        }
        if is_compact && !cancelled && server_error.is_none() && !state.compacted {
            // `agy` compacts without saying so.
            if self.shared.profile.provider == ProviderKind::Claude {
                bail!("there is nothing to compact yet");
            }
            let tokens_before = self.context_tokens;
            self.emit(state.compacted_event(tokens_before, 0, state.started_at.elapsed().as_millis() as u64));
        }
        self.context_tokens = state.context_tokens;
        self.shared.context_tokens.store(state.context_tokens, Ordering::Relaxed);
        self.agents_started = state.agents_started;

        if let Some(err) = server_error {
            return Err(sign_in_error(self.shared.profile.provider, err));
        }

        let summary = state.summary();
        Ok((state.final_text, cancelled, summary))
    }

    fn deliver(&mut self, emitted: Emitted, state: &mut TurnTranslator, fast: bool) {
        for ev in emitted.events {
            self.emit(ev);
        }
        for item in emitted.history {
            self.push_history(item);
        }
        if let Some(window) = emitted.context_window {
            self.shared.model.lock().unwrap().context_window = window;
        }
        for request in emitted.requests {
            self.record_request(request, state, fast);
        }
    }

    /// Count what a prompt used beyond the requests reported while it ran.
    fn record_result(&self, result: &PromptResult, state: &mut TurnTranslator, main: bool, fast: bool) {
        // Antigravity reports one sum per prompt, with the cached tokens apart.
        if let Some(u) = &result.usage {
            let tokens = ModelTokens {
                input_tokens: u.input_tokens + u.cached_read_tokens + u.cached_write_tokens,
                output_tokens: u.output_tokens,
                cached_read_tokens: u.cached_read_tokens,
                cached_write_tokens: u.cached_write_tokens,
                thought_tokens: u.thought_tokens,
            };
            let request = state.request(state.model_slug.clone(), tokens, main);
            self.record_request(request, state, fast);
        }
        // Claude's own extra requests, such as compactions and titles.
        for (model, total) in claude::model_usage(&result.meta) {
            if let Some(request) = state.unreported(model, total) {
                self.record_request(request, state, fast);
            }
        }
    }

    /// Count one model request in `/stats`, now and after a `/resume`.
    fn record_request(&self, request: ModelRequest, state: &mut TurnTranslator, fast: bool) {
        let ModelRequest { model, usage, main } = request;
        let effort = self.shared.settings.lock().unwrap().effort.as_wire();
        let tools = std::mem::take(&mut state.unrecorded_tools);
        let wall_ms = usage.first_output_ms + usage.generation_ms;
        let _ = self.session.record_turn_telemetry(&model, effort, fast, &usage, tools, 0, 0, wall_ms, false);
        self.emit(if main {
            AgentEvent::UsageUpdated { usage, model: Some(model), fast: Some(fast), cache_drop_warning: None }
        } else {
            AgentEvent::CompactionUsage { usage, model, fast }
        });
    }

    fn handle_server_request(&self, client: &AcpClient, req: ServerRequest) {
        if let Some(elic) = req.as_elicitation() {
            if self.shared.has_question_ui.load(Ordering::SeqCst)
                && let Some(parsed) = extract_elicitation_form(&elic)
            {
                self.dispatch_elicitation_question(client.clone(), req.id, parsed);
                return;
            }
            let _ = client.respond_ok(
                req.id,
                json!(ElicitationResponse {
                    action: "cancel".to_owned(),
                    content: None,
                }),
            );
            return;
        }
        if let Some(perm) = req.as_permission() {
            if self.shared.profile.provider == ProviderKind::Claude {
                let yolo = self.shared.yolo.load(Ordering::SeqCst);
                if !yolo
                    && self.shared.has_question_ui.load(Ordering::SeqCst)
                    && let Some(q) = claude::permission_question(&perm)
                {
                    self.dispatch_permission_question(client.clone(), req.id, q);
                    return;
                }
                let response = if yolo {
                    allow_permission_response(&perm.options)
                } else {
                    claude::reject_permission(&perm.options)
                };
                let _ = client.respond_ok(req.id, json!(response));
                return;
            }
            if self.shared.has_question_ui.load(Ordering::SeqCst)
                && let Some(q) = extract_permission_question(&perm)
            {
                self.dispatch_permission_question(client.clone(), req.id, q);
                return;
            }
            let resp = allow_permission_response(&perm.options);
            let _ = client.respond_ok(req.id, json!(resp));
            return;
        }
        let _ = client.respond_error(req.id, -32601, "Method not supported by client");
    }

    fn dispatch_elicitation_question(
        &self,
        client: AcpClient,
        rpc_id: Value,
        parsed: ParsedElicitation,
    ) {
        let qid = format!(
            "acp_q_{}",
            self.shared.question_seq.fetch_add(1, Ordering::SeqCst)
        );
        let specs: Vec<QuestionSpec> = parsed
            .questions
            .iter()
            .map(|q| QuestionSpec {
                question: q.question.clone(),
                header: q.header.clone(),
                multi_select: q.multi_select,
                options: q
                    .options
                    .iter()
                    .map(|(label, desc, _)| QuestionOption {
                        label: label.clone(),
                        description: desc.clone(),
                    })
                    .collect(),
            })
            .collect();
        let (tx, rx) = oneshot::channel::<QuestionResponse>();
        self.shared
            .pending_questions
            .lock()
            .unwrap()
            .insert(qid.clone(), tx);
        self.emit(AgentEvent::QuestionRequested {
            id: qid.clone(),
            questions: specs,
        });
        let events_tx = self.shared.events_tx.clone();
        tokio::spawn(async move {
            let response = rx.await.unwrap_or(QuestionResponse {
                answers: Vec::new(),
                cancelled: true,
                timed_out: false,
            });
            let pairs: Vec<(Vec<String>, Option<String>)> = response
                .answers
                .iter()
                .map(|a| (a.selected.clone(), a.other.clone()))
                .collect();
            let acp_resp = parsed.build_response(&pairs, response.cancelled || response.timed_out);
            let _ = client.respond_ok(rpc_id, json!(acp_resp));
            let _ = events_tx.send(AgentEvent::QuestionAnswered { id: qid, response });
        });
    }

    fn dispatch_permission_question(
        &self,
        client: AcpClient,
        rpc_id: Value,
        q: antigravity::ParsedQuestion,
    ) {
        let qid = format!(
            "acp_q_{}",
            self.shared.question_seq.fetch_add(1, Ordering::SeqCst)
        );
        let specs = vec![QuestionSpec {
            question: q.question.clone(),
            header: q.header.clone(),
            multi_select: false,
            options: q
                .options
                .iter()
                .map(|(label, desc, _)| QuestionOption {
                    label: label.clone(),
                    description: desc.clone(),
                })
                .collect(),
        }];
        let (tx, rx) = oneshot::channel::<QuestionResponse>();
        self.shared
            .pending_questions
            .lock()
            .unwrap()
            .insert(qid.clone(), tx);
        self.emit(AgentEvent::QuestionRequested {
            id: qid.clone(),
            questions: specs,
        });
        let events_tx = self.shared.events_tx.clone();
        tokio::spawn(async move {
            let response = rx.await.unwrap_or(QuestionResponse {
                answers: Vec::new(),
                cancelled: true,
                timed_out: false,
            });
            let outcome = if response.cancelled || response.timed_out {
                PermissionOutcome::Cancelled
            } else if let Some(label) = response.answers.first().and_then(|a| a.selected.first())
                && let Some((_, _, opt_id)) = q.options.iter().find(|(l, _, _)| l == label)
            {
                PermissionOutcome::Selected {
                    option_id: opt_id.clone(),
                }
            } else {
                PermissionOutcome::Cancelled
            };
            let _ = client.respond_ok(rpc_id, json!(RequestPermissionResponse { outcome }));
            let _ = events_tx.send(AgentEvent::QuestionAnswered { id: qid, response });
        });
    }

    fn push_history(&mut self, item: HistoryItem) {
        if let Err(e) = self.session.append_history(&item) {
            tracing::warn!("failed persisting ACP history item: {e}");
        }
        self.shared.turns.lock().unwrap().extend(extract_handoff_turns(std::slice::from_ref(&item)));
        self.history.push(item.clone());
        self.display_history.push(item);
    }

    fn emit(&self, ev: AgentEvent) {
        let _ = self.shared.events_tx.send(ev);
    }
}

/// How long a cancelled turn may take to wind down before its process is killed.
const CANCEL_GRACE: Duration = Duration::from_secs(10);

fn sign_in_error(provider: ProviderKind, err: anyhow::Error) -> anyhow::Error {
    match provider {
        ProviderKind::Claude => claude::describe_error(err),
        _ if is_sign_in_required(&err) => anyhow!(
            "Antigravity sign-in required. Run `chicken login --antigravity` (or `agy acp --login`)."
        ),
        _ => err,
    }
}

type PromptFuture = std::pin::Pin<Box<dyn Future<Output = Result<PromptResult>> + Send>>;

fn joined(task: tokio::task::JoinHandle<Result<PromptResult>>) -> PromptFuture {
    Box::pin(async move { task.await? })
}

/// Start the agent's process and sign in, ready to open a session.
async fn connect(
    shared: &Shared,
    may_use_tools: bool,
) -> Result<(AcpClient, mpsc::UnboundedReceiver<IncomingMessage>, InitializeResult)> {
    if shared.profile.provider == ProviderKind::Claude {
        return claude::connect(&shared.home, &shared.cwd, env!("CARGO_PKG_VERSION")).await;
    }
    let binary = find_antigravity_binary().await?;
    if !version_supports_open_access(binary.version.as_deref()) {
        bail!(
            "Antigravity CLI {} is too old; update `agy` to >= 1.5.1.",
            binary.version.as_deref().unwrap_or("unknown")
        );
    }
    let (client, incoming) = AcpClient::spawn(&build_spawn_config(&binary, &shared.cwd, may_use_tools))?;
    let init = tokio::time::timeout(
        Duration::from_secs(60),
        client.initialize(env!("CARGO_PKG_VERSION")),
    )
    .await
    .context("Antigravity ACP initialize timed out")??;

    let auth_method = init
        .auth_methods
        .iter()
        .find(|m| m.id == shared.profile.preferred_auth_method)
        .or_else(|| init.auth_methods.first())
        .map(|m| m.id.as_str())
        .unwrap_or("oauth-personal");
    if let Err(e) = client.authenticate(auth_method).await {
        client.shutdown().await;
        return Err(sign_in_error(shared.profile.provider, e));
    }
    Ok((client, incoming, init))
}

fn new_session_meta(shared: &Shared, init: &InitializeResult, block_tools: bool) -> Option<Value> {
    match shared.profile.provider {
        ProviderKind::Claude => claude::session_meta(shared.trust_workspace, block_tools),
        _ => session_meta(
            init.agent_capabilities.supports_system_prompt_append(),
            shared.profile.system_prompt_append.as_deref(),
        ),
    }
}

async fn ensure_live_session(shared: &Arc<Shared>) -> Result<()> {
    let mut guard = shared.live.lock().await;
    if guard.is_some() {
        return Ok(());
    }
    let (client, incoming, init) = connect(shared, true).await?;
    let meta = new_session_meta(shared, &init, false);
    let cwd_str = shared.cwd.display().to_string();

    let mut resumed = None;
    if let Some(saved_acp_id) = load_acp_session_id(&shared.session_dir)
        && init.agent_capabilities.supports_resume()
    {
        match client
            .session_resume(&saved_acp_id, &cwd_str, &shared.mcp_servers, meta.clone())
            .await
        {
            Ok(res) => resumed = Some(res),
            Err(e) => tracing::warn!("ACP session/resume failed ({e}); opening fresh ACP session"),
        }
    }
    let setup = match resumed {
        Some(setup) => setup,
        None => client
            .session_new(&cwd_str, &shared.mcp_servers, meta)
            .await
            .map_err(|e| sign_in_error(shared.profile.provider, e))?,
    };

    let _ = save_acp_session_id(&shared.session_dir, &setup.session_id);
    *guard = Some(LiveAcp {
        client,
        incoming,
        acp_session_id: setup.session_id,
        options: setup.config_options,
        applied_model: None,
        applied: None,
    });
    Ok(())
}

/// Bring Claude's permission mode in line with `/yolo`. `agy` has only the one mode.
async fn apply_permission_mode(shared: &Shared, live: &mut LiveAcp) -> Result<()> {
    if shared.profile.provider == ProviderKind::Claude
        && let Some(mode) = claude::permission_mode(&live.options, shared.yolo.load(Ordering::SeqCst))
    {
        live.set_option("mode", &mode).await?;
    }
    Ok(())
}

async fn apply_model_and_settings(
    live: &mut LiveAcp,
    model: &ModelInfo,
    settings: Settings,
    events_tx: &mpsc::UnboundedSender<AgentEvent>,
) -> Result<()> {
    if live.applied_model.as_deref() != Some(model.slug.as_str()) {
        // Always send `model` explicitly on a new/resumed session (agy may advertise an unbound default).
        live.set_option("model", &model.slug)
            .await
            .with_context(|| format!("couldn't switch to {}", model.display_name))?;
        live.applied_model = Some(model.slug.clone());
        let _ = events_tx.send(AgentEvent::ModelApplied {
            model: model.slug.clone(),
            context_window: model.context_window,
        });
        // A model switch may reset the settings: apply them again below.
        live.applied = None;
    }

    let fast_option = claude::find_fast_config(&live.options).map(|o| o.id.clone());
    let wanted = Settings {
        effort: model.clamp_effort(settings.effort),
        fast: settings.fast && fast_option.is_some(),
        ..settings
    };
    if live.applied == Some(wanted) {
        return Ok(());
    }
    let thinking = find_thinking_config(&live.options).map(|c| {
        let offered = c.flat_options();
        let known = offered.is_empty() || offered.iter().any(|o| o.value == wanted.effort.as_wire());
        (c.id.clone(), known)
    });
    if let Some((id, true)) = thinking {
        live.set_option(&id, wanted.effort.as_wire()).await?;
    }
    if let Some(id) = fast_option {
        live.set_option(&id, if wanted.fast { "on" } else { "off" }).await?;
    }
    live.applied = Some(wanted);
    let _ = events_tx.send(AgentEvent::SettingsApplied {
        effort: wanted.effort,
        summary_mode: wanted.summary_mode,
        fast: wanted.fast,
    });
    Ok(())
}

/// Largest `agy` thread that a side question copies whole.
const AGY_COPY_MAX_TOKENS: u64 = 50_000;

async fn answer_btw(shared: &Shared, question: &str, tx: &mpsc::UnboundedSender<BtwEvent>) -> Result<()> {
    // Dropping the client kills its process, also when the question is cancelled.
    let (client, incoming, init) = connect(shared, false).await?;
    let is_claude = shared.profile.provider == ProviderKind::Claude;
    let cwd = shared.cwd.display().to_string();
    let meta = new_session_meta(shared, &init, true);

    let mut copy = None;
    // Claude reads a copy's context from the cache. `agy` caches by session, so there a copy
    // costs its full price: for a long thread send only the recent conversation.
    let affordable = is_claude || shared.context_tokens.load(Ordering::Relaxed) <= AGY_COPY_MAX_TOKENS;
    if affordable
        && init.agent_capabilities.supports_fork()
        && !shared.turns.lock().unwrap().is_empty()
        && let Some(id) = load_acp_session_id(&shared.session_dir)
    {
        copy = client.session_fork(&id, &cwd, &shared.mcp_servers, meta.clone()).await.ok();
    }
    let mut prompt = String::new();
    let setup = match copy {
        Some(copy) => copy,
        None => {
            // Newest first, up to about 30k tokens.
            let mut room = 120_000usize;
            let turns = shared.turns.lock().unwrap().clone();
            let mut recent: Vec<String> = turns
                .iter()
                .rev()
                .map(|t| format!("[{}]\n{}\n\n", t.role, t.text))
                .take_while(|t| {
                    let fits = t.len() <= room;
                    room = room.saturating_sub(t.len());
                    fits
                })
                .collect();
            if !recent.is_empty() {
                recent.reverse();
                prompt = format!("The conversation so far:\n\n{}", recent.concat());
            }
            client
                .session_new(&cwd, &[], meta)
                .await
                .map_err(|e| sign_in_error(shared.profile.provider, e))?
        }
    };
    prompt.push_str("[Side question (/btw): not added to the main thread; no tools available.]\n\n");
    prompt.push_str(question);

    // The same settings as the thread, or its cached context doesn't count.
    let model = shared.model.lock().unwrap().clone();
    let settings = *shared.settings.lock().unwrap();
    let mut copy = LiveAcp {
        client,
        incoming,
        acp_session_id: setup.session_id,
        options: setup.config_options,
        applied_model: None,
        applied: None,
    };
    apply_permission_mode(shared, &mut copy).await?;
    apply_model_and_settings(&mut copy, &model, settings, &mpsc::unbounded_channel().0).await?;
    let LiveAcp { client, mut incoming, acp_session_id: sid, .. } = copy;
    // Setting up a copy can replay its history.
    while incoming.try_recv().is_ok() {}

    let blocks = [ContentBlock::Text { text: prompt }];
    let answer = client.session_prompt(&sid, &blocks);
    tokio::pin!(answer);
    let mut answered = false;
    let mut on_message = |msg: IncomingMessage| match msg {
        IncomingMessage::SessionUpdate(n) if n.session_id == sid => match n.update {
            SessionUpdate::AgentMessageChunk { content, .. } => {
                if let Some(text) = SessionUpdate::content_text(&content).filter(|t| !t.is_empty()) {
                    answered = true;
                    let _ = tx.send(BtwEvent::Delta(text.to_owned()));
                }
            }
            // `agy` can't be told to refuse tools.
            SessionUpdate::ToolCall { .. } if !is_claude => {
                let _ = client.session_cancel(&sid);
            }
            _ => {}
        },
        IncomingMessage::Request(req) => {
            let _ = match req.as_permission() {
                Some(p) => client.respond_ok(req.id, json!(claude::reject_permission(&p.options))),
                None => client.respond_error(req.id, -32601, "Not available in a side question"),
            };
        }
        _ => {}
    };
    let result = loop {
        tokio::select! {
            biased;
            Some(msg) = incoming.recv() => on_message(msg),
            result = &mut answer => break result,
        }
    };
    while let Ok(msg) = incoming.try_recv() {
        on_message(msg);
    }
    // Keep the copy out of the agent's own list of sessions.
    for method in ["session/close", "session/delete"] {
        let done = client.request(method, json!({ "sessionId": sid }));
        let _ = tokio::time::timeout(Duration::from_secs(2), done).await;
    }
    client.shutdown().await;
    result.map_err(|e| sign_in_error(shared.profile.provider, e))?;
    anyhow::ensure!(answered, "no answer: the model tried to use a tool");
    Ok(())
}

fn build_content_blocks(
    text: &str,
    images: &[ImageAttachment],
    audio: &[AudioAttachment],
) -> Vec<ContentBlock> {
    let mut blocks = Vec::new();
    if !text.trim().is_empty() {
        blocks.push(ContentBlock::Text {
            text: text.to_owned(),
        });
    }
    for img in images {
        if !img.data_base64.is_empty() {
            blocks.push(ContentBlock::Image {
                data: img.data_base64.clone(),
                mime_type: img.mime_type.clone(),
            });
        }
    }
    for clip in audio {
        if !clip.data_base64.is_empty() {
            let mime = if clip.format.contains('/') {
                clip.format.clone()
            } else {
                format!("audio/{}", clip.format)
            };
            blocks.push(ContentBlock::Audio {
                data: clip.data_base64.clone(),
                mime_type: mime,
            });
        }
    }
    blocks
}

// ---------------------------------------------------------------------------
// ACP SessionUpdate -> Chicken AgentEvent + HistoryItem translator
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Emitted {
    events: Vec<AgentEvent>,
    history: Vec<HistoryItem>,
    context_window: Option<u64>,
    requests: Vec<ModelRequest>,
}

struct ModelRequest {
    model: String,
    usage: TokenUsage,
    /// Part of the main conversation, so its size is the context's.
    main: bool,
}

/// `claude-opus-5-6[1m]` and `claude-opus-5-6` are the same model.
fn bare_model(model: &str) -> &str {
    model.split('[').next().unwrap_or(model)
}

struct TrackedTool {
    snapshot: ToolCallSnapshot,
    started_at: Instant,
    seen: bool,
    announced: bool,
    finished: bool,
    category: ActivityCategory,
    tool_name: String,
    target: Option<String>,
}

fn subagent_event(id: &str, event: AgentEvent) -> AgentEvent {
    AgentEvent::Subagent { activity_id: id.to_owned(), event: Box::new(event) }
}

struct TurnTranslator {
    /// Chicken's own id for the thread.
    thread_id: String,
    agents_started: usize,
    root_session_id: String,
    model_slug: String,
    started_at: Instant,
    first_output_at: Option<Instant>,
    first_output_ms: u64,
    thought_seq: u64,
    open_thought_id: Option<String>,
    open_thought_buf: String,
    open_text_buf: String,
    final_text: String,
    tools: HashMap<String, TrackedTool>,
    edits_count: usize,
    reads_count: usize,
    cmds_count: usize,
    /// Tool calls in the order they came.
    order: Vec<String>,
    /// Each subagent's own stream, by the tool call that started it.
    children: HashMap<String, TurnTranslator>,
    context_tokens: u64,
    compacted: bool,
    /// Tokens of the requests reported so far, by model.
    spent: HashMap<String, ModelTokens>,
    unrecorded_tools: u64,
    request_started_at: Instant,
    request_first_output: Option<Instant>,
}

impl TurnTranslator {
    fn new(root_session_id: String, model_slug: String) -> Self {
        Self {
            thread_id: String::new(),
            agents_started: 0,
            root_session_id,
            model_slug,
            started_at: Instant::now(),
            first_output_at: None,
            first_output_ms: 0,
            thought_seq: 0,
            open_thought_id: None,
            open_thought_buf: String::new(),
            open_text_buf: String::new(),
            final_text: String::new(),
            tools: HashMap::new(),
            edits_count: 0,
            reads_count: 0,
            cmds_count: 0,
            order: Vec::new(),
            children: HashMap::new(),
            context_tokens: 0,
            compacted: false,
            spent: HashMap::new(),
            unrecorded_tools: 0,
            request_started_at: Instant::now(),
            request_first_output: None,
        }
    }

    /// One finished model request; the next one starts now.
    fn request(&mut self, model: String, t: ModelTokens, main: bool) -> ModelRequest {
        let spent = self.spent.entry(bare_model(&model).to_owned()).or_default();
        spent.input_tokens += t.input_tokens;
        spent.output_tokens += t.output_tokens;
        spent.cached_read_tokens += t.cached_read_tokens;
        spent.cached_write_tokens += t.cached_write_tokens;
        let (mut first_output_ms, mut generation_ms) = (0, 0);
        if main {
            let now = Instant::now();
            if let Some(first) = self.request_first_output.take() {
                first_output_ms = first.duration_since(self.request_started_at).as_millis() as u64;
                generation_ms = now.duration_since(first).as_millis() as u64;
            }
            self.request_started_at = now;
        }
        let usage = TokenUsage {
            input_tokens: t.input_tokens,
            cached_input_tokens: t.cached_read_tokens,
            cache_write_tokens: t.cached_write_tokens,
            output_tokens: t.output_tokens,
            reasoning_output_tokens: t.thought_tokens,
            total_tokens: t.input_tokens + t.output_tokens,
            first_output_ms,
            generation_ms,
        };
        ModelRequest { model, usage, main }
    }

    /// What `total` has beyond the requests reported one by one.
    fn unreported(&mut self, model: String, total: ModelTokens) -> Option<ModelRequest> {
        let spent = self.spent.get(bare_model(&model)).copied().unwrap_or_default();
        let rest = ModelTokens {
            input_tokens: total.input_tokens.saturating_sub(spent.input_tokens),
            output_tokens: total.output_tokens.saturating_sub(spent.output_tokens),
            cached_read_tokens: total.cached_read_tokens.saturating_sub(spent.cached_read_tokens),
            cached_write_tokens: total.cached_write_tokens.saturating_sub(spent.cached_write_tokens),
            thought_tokens: 0,
        };
        (rest != ModelTokens::default()).then(|| self.request(model, rest, false))
    }

    fn compacted_event(&self, tokens_before: u64, tokens_after: u64, waited_ms: u64) -> AgentEvent {
        AgentEvent::Compacted {
            // The agent keeps the thread; Chicken's session file goes on as it is.
            new_session_id: self.thread_id.clone(),
            prev_transcript_path: String::new(),
            waited_ms,
            tokens_before,
            tokens_after,
        }
    }

    /// Route a subagent's update to its own stream. `None` if it belongs to no known subagent.
    fn child_events(&mut self, parent: &str, update: &SessionUpdate, cwd: &Path) -> Option<Vec<AgentEvent>> {
        let (id, events) = if let Some(child) = self.children.get_mut(parent) {
            (parent.to_owned(), child.apply_update(update.clone(), cwd).events)
        } else {
            self.children
                .iter_mut()
                .find_map(|(id, c)| Some((id.clone(), c.child_events(parent, update, cwd)?)))?
        };
        Some(events.into_iter().map(|e| subagent_event(&id, e)).collect())
    }

    /// Show a tool call as running, once its input is known.
    fn announce(&mut self, id: &str, cwd: &Path, out: &mut Emitted) {
        let Some(entry) = self.tools.get_mut(id).filter(|t| !t.announced) else { return };
        entry.announced = true;
        let (category, name, label, target) = classify_tool(&entry.snapshot, cwd);
        entry.category = category;
        entry.tool_name = name;
        entry.target = target.clone();
        out.events.push(AgentEvent::ToolActivityStarted {
            activity_id: id.to_owned(),
            call_id: Some(id.to_owned()),
            category,
            label,
            target: target.clone(),
            from_code_mode: false,
        });
        if matches!(entry.snapshot.tool_name.as_str(), "Agent" | "Task") {
            let prompt = entry.snapshot.raw_input["prompt"].as_str().map(str::to_owned);
            let prompt = prompt.or(target).unwrap_or_default();
            self.agents_started += 1;
            out.events.push(AgentEvent::SubagentSpawned {
                activity_id: id.to_owned(),
                session_id: String::new(),
                prompt,
                name: format!("agent-{}", self.agents_started),
            });
            out.events.push(subagent_event(id, AgentEvent::TurnStarted { turn_id: 1 }));
            let child = TurnTranslator::new(self.root_session_id.clone(), self.model_slug.clone());
            self.children.insert(id.to_owned(), child);
        }
    }

    fn finish_child(&mut self, id: &str, report: &str, cancelled: bool, out: &mut Emitted) {
        let Some(mut child) = self.children.remove(id) else { return };
        let mut events = child.finish(cancelled).events;
        if child.final_text.is_empty() && !report.is_empty() {
            events.push(AgentEvent::TextDone {
                phase: Some("final_answer".to_owned()),
                full: report.to_owned(),
            });
        }
        events.push(AgentEvent::TurnFinished {
            elapsed_ms: child.started_at.elapsed().as_millis() as u64,
            summary: child.summary(),
            cancelled,
        });
        out.events.extend(events.into_iter().map(|e| subagent_event(id, e)));
    }

    fn note_first_output(&mut self) {
        self.request_first_output.get_or_insert_with(Instant::now);
        if self.first_output_at.is_none() {
            let now = Instant::now();
            self.first_output_at = Some(now);
            self.first_output_ms = now.duration_since(self.started_at).as_millis() as u64;
        }
    }

    fn open_thought(&mut self, out: &mut Emitted) -> String {
        self.note_first_output();
        // Starting a new thought closes any preceding commentary prose.
        self.close_text("commentary", out);
        if let Some(id) = &self.open_thought_id {
            return id.clone();
        }
        self.thought_seq += 1;
        let id = format!("thought_{}", self.thought_seq);
        self.open_thought_id = Some(id.clone());
        out.events.push(AgentEvent::ReasoningStarted { item_id: id.clone() });
        id
    }

    fn thinking(&mut self, tokens: u64) -> Emitted {
        let mut out = Emitted::default();
        let item_id = self.open_thought(&mut out);
        out.events.push(AgentEvent::ReasoningTokens { item_id, tokens });
        out
    }

    fn close_thought(&mut self, out: &mut Emitted) {
        if let Some(item_id) = self.open_thought_id.take() {
            let full = std::mem::take(&mut self.open_thought_buf);
            if !full.trim().is_empty() {
                out.events.push(AgentEvent::ReasoningSummaryDone {
                    item_id: item_id.clone(),
                    full: full.clone(),
                });
                out.history.push(HistoryItem::Reasoning {
                    id: item_id.clone(),
                    summary: vec![full],
                    encrypted_content: None,
                });
            }
            out.events.push(AgentEvent::ReasoningDone { item_id });
        }
    }

    fn close_text(&mut self, phase: &str, out: &mut Emitted) {
        if !self.open_text_buf.is_empty() {
            let full = std::mem::take(&mut self.open_text_buf);
            if phase == "final_answer" {
                self.final_text = full.clone();
            }
            out.events.push(AgentEvent::TextDone {
                phase: Some(phase.to_owned()),
                full: full.clone(),
            });
            out.history.push(HistoryItem::AssistantMessage {
                id: None,
                phase: Some(phase.to_owned()),
                text: full,
            });
        }
    }

    fn handle_update(&mut self, update: SessionUpdate, cwd: &Path) -> Emitted {
        if let Some(parent) = update.parent_tool_call().map(str::to_owned) {
            let events = self.child_events(&parent, &update, cwd).unwrap_or_default();
            return Emitted { events, ..Default::default() };
        }
        self.apply_update(update, cwd)
    }

    fn apply_update(&mut self, update: SessionUpdate, cwd: &Path) -> Emitted {
        let mut out = Emitted::default();
        let first_report = matches!(update, SessionUpdate::ToolCall { .. });
        match update {
            SessionUpdate::AgentThoughtChunk { content, .. } => {
                let Some(text) = SessionUpdate::content_text(&content) else {
                    return out;
                };
                if text.is_empty() {
                    return out;
                }
                let item_id = self.open_thought(&mut out);
                self.open_thought_buf.push_str(text);
                out.events.push(AgentEvent::ReasoningSummaryDelta {
                    item_id,
                    delta: text.to_owned(),
                });
            }
            SessionUpdate::AgentMessageChunk { content, .. } => {
                let Some(text) = SessionUpdate::content_text(&content) else {
                    return out;
                };
                if text.is_empty() {
                    return out;
                }
                self.note_first_output();
                self.close_thought(&mut out);
                self.open_text_buf.push_str(text);
                out.events.push(AgentEvent::TextDelta {
                    phase: Some("commentary".to_owned()),
                    delta: text.to_owned(),
                });
            }
            SessionUpdate::ToolCall {
                tool_call_id,
                title,
                kind,
                status,
                raw_input,
                raw_output,
                content,
                locations,
                meta,
            }
            | SessionUpdate::ToolCallUpdate {
                tool_call_id,
                title,
                kind,
                status,
                raw_input,
                raw_output,
                content,
                locations,
                meta,
            } => {
                let agents_name = meta.as_ref().and_then(|m| m.pointer("/claudeCode/toolName")?.as_str());
                if agents_name == Some("compact") {
                    if first_report {
                        out.events.push(AgentEvent::CompactionStarted { background: false });
                    }
                    if let Some(done) = raw_output.filter(|o| o["preTokens"].is_u64()) {
                        self.compacted = true;
                        let count = |key: &str| done[key].as_u64().unwrap_or(0);
                        out.events.push(self.compacted_event(
                            count("preTokens"),
                            count("postTokens"),
                            count("durationMs"),
                        ));
                    }
                    return out;
                }
                if is_forwarded_child_tool_call(&tool_call_id, &self.root_session_id) {
                    return out;
                }
                if is_update_steps_call(title.as_deref(), kind.as_deref()) {
                    return out;
                }
                self.note_first_output();
                self.close_thought(&mut out);
                self.close_text("commentary", &mut out);

                let entry = self.tools.entry(tool_call_id.clone()).or_insert_with(|| {
                    let mut snapshot = ToolCallSnapshot {
                        tool_call_id: tool_call_id.clone(),
                        ..Default::default()
                    };
                    snapshot.status = "pending".to_owned();
                    TrackedTool {
                        snapshot,
                        started_at: Instant::now(),
                        seen: false,
                        announced: false,
                        finished: false,
                        category: ActivityCategory::Bash,
                        tool_name: "tool".to_owned(),
                        target: None,
                    }
                });
                entry
                    .snapshot
                    .apply(title, kind, status, raw_input, raw_output, content, locations);

                if let Some(name) = agents_name {
                    entry.snapshot.tool_name = name.to_owned();
                }
                if !entry.seen {
                    entry.seen = true;
                    self.order.push(tool_call_id.clone());
                    self.unrecorded_tools += 1;
                    out.events.push(AgentEvent::ToolCallStarted {
                        call_id: tool_call_id.clone(),
                        name: classify_tool(&entry.snapshot, cwd).1,
                    });
                }
                // Claude's main conversation streams a call's input in pieces. It is complete
                // when the request ends (`TokenUsage`) or the call moves on.
                let snap = &entry.snapshot;
                let streaming = !snap.tool_name.is_empty()
                    && snap.status == "pending"
                    && !(first_report && snap.raw_input.as_object().is_some_and(|o| !o.is_empty()));
                if !streaming {
                    self.announce(&tool_call_id, cwd, &mut out);
                }
                let Some(entry) = self.tools.get_mut(&tool_call_id) else { return out };

                let done = matches!(entry.snapshot.status.as_str(), "completed" | "failed");
                if done && !entry.finished {
                    entry.finished = true;
                    let ok = entry.snapshot.is_ok();
                    let duration_ms = entry.started_at.elapsed().as_millis() as u64;
                    let (settled_label, detail) =
                        format_tool_finish(&entry.snapshot, entry.category, ok, cwd);
                    match entry.category {
                        ActivityCategory::Edit | ActivityCategory::Write if ok => {
                            self.edits_count += 1;
                        }
                        ActivityCategory::Read if ok => self.reads_count += 1,
                        ActivityCategory::Bash => self.cmds_count += 1,
                        _ => {}
                    }
                    let tool_name = entry.tool_name.clone();
                    let category = entry.category;
                    let args_str = serde_json::to_string(&entry.snapshot.raw_input)
                        .unwrap_or_else(|_| "{}".to_owned());
                    self.finish_child(&tool_call_id, &detail, false, &mut out);
                    out.events.push(AgentEvent::ToolActivityFinished {
                        activity_id: tool_call_id.clone(),
                        call_id: Some(tool_call_id.clone()),
                        category,
                        settled_label: settled_label.clone(),
                        detail: detail.clone(),
                        duration_ms,
                        ok,
                        from_code_mode: false,
                    });
                    out.history.push(HistoryItem::ToolCall {
                        id: tool_call_id.clone(),
                        call_id: tool_call_id.clone(),
                        name: tool_name,
                        is_custom: false,
                        arguments: args_str,
                    });
                    out.history.push(HistoryItem::ToolOutput {
                        call_id: tool_call_id,
                        is_custom: false,
                        output: if detail.is_empty() {
                            settled_label
                        } else {
                            detail
                        },
                        images: Vec::new(),
                    });
                }
            }
            SessionUpdate::UsageUpdate { used, size } => {
                if size > 0 {
                    out.context_window = Some(size);
                }
                if used > 0 {
                    self.context_tokens = used;
                    out.events.push(AgentEvent::ContextUpdated {
                        used_tokens: used,
                        context_window: size,
                    });
                }
            }
            SessionUpdate::TokenUsage { model, usage } => {
                // A subagent's requests come here too, once it is done. Only the main
                // conversation's own add up to the context just reported.
                let main = usage.input_tokens + usage.output_tokens == self.context_tokens;
                if main {
                    for id in self.order.clone() {
                        self.announce(&id, cwd, &mut out);
                    }
                }
                let request = self.request(model, usage, main);
                out.requests.push(request);
            }
            SessionUpdate::UserMessageChunk { .. }
            | SessionUpdate::ConfigOptionUpdate { .. }
            | SessionUpdate::AvailableCommandsUpdate { .. }
            | SessionUpdate::Other => {}
        }
        out
    }

    fn finish(&mut self, cancelled: bool) -> Emitted {
        let mut out = Emitted::default();
        self.close_thought(&mut out);
        // Any open tool calls at turn end (e.g. cancelled) settle cleanly so the stretch never hangs.
        for id in std::mem::take(&mut self.order) {
            if self.tools.get(&id).is_none_or(|t| t.finished) {
                continue;
            }
            self.announce(&id, Path::new(""), &mut out);
            let Some(tool) = self.tools.get_mut(&id) else { continue };
            tool.finished = true;
            let finished = AgentEvent::ToolActivityFinished {
                activity_id: id.clone(),
                call_id: Some(id.clone()),
                category: tool.category,
                settled_label: if cancelled {
                    "interrupted".to_owned()
                } else {
                    tool.snapshot.title.clone()
                },
                detail: String::new(),
                duration_ms: tool.started_at.elapsed().as_millis() as u64,
                ok: !cancelled,
                from_code_mode: false,
            };
            self.finish_child(&id, "", cancelled, &mut out);
            out.events.push(finished);
        }
        self.close_text(if cancelled { "commentary" } else { "final_answer" }, &mut out);
        out
    }

    fn summary(&self) -> String {
        let mut parts = Vec::new();
        if self.edits_count > 0 {
            parts.push(format!(
                "edited {} file{}",
                self.edits_count,
                if self.edits_count == 1 { "" } else { "s" }
            ));
        }
        if self.reads_count > 0 {
            parts.push(format!(
                "read {} file{}",
                self.reads_count,
                if self.reads_count == 1 { "" } else { "s" }
            ));
        }
        if self.cmds_count > 0 {
            parts.push(format!(
                "ran {} command{}",
                self.cmds_count,
                if self.cmds_count == 1 { "" } else { "s" }
            ));
        }
        parts.join(", ")
    }
}

fn rel_path(path: &str, cwd: &Path) -> String {
    let p = Path::new(path);
    p.strip_prefix(cwd)
        .map(|r| r.display().to_string())
        .unwrap_or_else(|_| path.to_owned())
}

fn classify_tool(
    snap: &ToolCallSnapshot,
    cwd: &Path,
) -> (ActivityCategory, String, String, Option<String>) {
    // An agent that names its tools (Claude) needs no guesses from the title.
    let title_low = if snap.tool_name.is_empty() { snap.title.to_ascii_lowercase() } else { String::new() };
    let kind = snap.kind.as_str();
    if matches!(snap.tool_name.as_str(), "Agent" | "Task") {
        let task = snap.raw_input["description"].as_str().unwrap_or(&snap.title);
        return (ActivityCategory::Agent, "agent".into(), "Subagent".into(), Some(task.to_owned()));
    }
    if snap.tool_name.starts_with("mcp__") {
        return (ActivityCategory::Mcp, "mcp".into(), "MCP".into(), Some(snap.title.clone()));
    }
    // Before the guesses from the title, which for a command can be the command itself.
    if kind == "execute" {
        let target = snap.command_line().or_else(|| Some(snap.title.clone()));
        return (ActivityCategory::Bash, "bash".into(), "Shell".into(), target);
    }
    if kind == "edit" || kind == "delete" || kind == "move" || title_low.contains("edit_file") || title_low.contains("write_file") {
        let target = snap.target_path().map(|p| rel_path(&p, cwd));
        return (ActivityCategory::Edit, "edit".into(), "Edit".into(), target);
    }
    if kind == "read" || title_low.contains("read_file") || title_low.contains("view_file") {
        let target = snap.target_path().map(|p| rel_path(&p, cwd));
        return (ActivityCategory::Read, "read".into(), "Read".into(), target);
    }
    if kind == "search" || title_low.contains("grep") || title_low.contains("search") || title_low.contains("find") {
        let target = snap
            .search_query()
            .or_else(|| snap.target_path().map(|p| rel_path(&p, cwd)));
        return (ActivityCategory::Search, "grep".into(), "Search".into(), target);
    }
    if snap.command_line().is_some() {
        let target = snap.command_line().or_else(|| Some(snap.title.clone()));
        return (ActivityCategory::Bash, "bash".into(), "Shell".into(), target);
    }
    if title_low.contains("subagent") || title_low.contains("swarm") {
        return (
            ActivityCategory::Agent,
            "agent".into(),
            "Subagent".into(),
            Some(snap.title.clone()),
        );
    }
    if title_low.contains("mcp") {
        return (
            ActivityCategory::Mcp,
            "mcp".into(),
            "MCP".into(),
            Some(snap.title.clone()),
        );
    }
    (
        ActivityCategory::Bash,
        "tool".into(),
        snap.title.clone(),
        snap.target_path().map(|p| rel_path(&p, cwd)),
    )
}

fn format_tool_finish(
    snap: &ToolCallSnapshot,
    cat: ActivityCategory,
    ok: bool,
    cwd: &Path,
) -> (String, String) {
    match cat {
        ActivityCategory::Edit | ActivityCategory::Write => {
            let (diff_paths, stat) = extract_diffstat(&snap.content);
            let paths: Vec<String> = if !diff_paths.is_empty() {
                diff_paths.into_iter().map(|p| rel_path(&p, cwd)).collect()
            } else {
                snap.target_path()
                    .into_iter()
                    .map(|p| rel_path(&p, cwd))
                    .collect()
            };
            if ok && !paths.is_empty() {
                let (a, d) = stat.unwrap_or((0, 0));
                let detail = paths
                    .iter()
                    .map(|p| {
                        if stat.is_some() {
                            format!("updated {p} (+{a} -{d})")
                        } else {
                            format!("updated {p}")
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                let label = format!("Edited {}", paths.join(", "));
                return (label, detail);
            }
            let detail = snap.combined_output().unwrap_or_default();
            (snap.title.clone(), detail)
        }
        ActivityCategory::Bash => {
            let cmd = snap
                .command_line()
                .unwrap_or_else(|| snap.title.clone());
            let mut detail = snap.combined_output().unwrap_or_default();
            if let Some(code) = snap.exit_code()
                && code != 0
            {
                let label = format!("{cmd} (exit {code})");
                if detail.is_empty() {
                    detail = format!("exit {code}");
                }
                return (label, detail);
            }
            (cmd, detail)
        }
        _ => {
            let detail = snap.combined_output().unwrap_or_default();
            let label = snap
                .target_path()
                .map(|p| rel_path(&p, cwd))
                .unwrap_or_else(|| snap.title.clone());
            (label, detail)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chicken_acp::protocol::ToolCallContent;

    #[test]
    fn translates_thought_tool_and_final_answer_cleanly() {
        let cwd = Path::new("/repo");
        let mut tr = TurnTranslator::new("sess-1".into(), "gemini-4-neon".into());

        // 1. Thought chunks open reasoning and stream full text.
        let e1 = tr.handle_update(
            SessionUpdate::AgentThoughtChunk {
                content: json!({"type": "text", "text": "**Planning**\nChecking files"}),
                meta: None,
            },
            cwd,
        );
        assert!(matches!(e1.events[0], AgentEvent::ReasoningStarted { .. }));
        assert!(matches!(e1.events[1], AgentEvent::ReasoningSummaryDelta { .. }));

        // 2. Edit tool closes thought and computes +N -M diffstat.
        let e2 = tr.handle_update(
            SessionUpdate::ToolCall {
                tool_call_id: "tc_1".into(),
                title: Some("Edit src/main.rs".into()),
                kind: Some("edit".into()),
                status: Some("in_progress".into()),
                raw_input: Some(json!({"target_file": "/repo/src/main.rs"})),
                raw_output: None,
                content: None,
                locations: None,
                meta: None,
            },
            cwd,
        );
        assert!(e2.events.iter().any(|e| matches!(e, AgentEvent::ReasoningDone { .. })));
        assert!(e2.events.iter().any(|e| matches!(e, AgentEvent::ToolActivityStarted { category: ActivityCategory::Edit, .. })));

        let e3 = tr.handle_update(
            SessionUpdate::ToolCallUpdate {
                tool_call_id: "tc_1".into(),
                title: None,
                kind: None,
                status: Some("completed".into()),
                raw_input: None,
                raw_output: None,
                content: Some(vec![ToolCallContent::Diff {
                    path: "/repo/src/main.rs".into(),
                    old_text: Some("fn a() {}\n".into()),
                    new_text: Some("fn a() {\n  println!(\"hi\");\n}\n".into()),
                }]),
                locations: None,
                meta: None,
            },
            cwd,
        );
        let finished = e3
            .events
            .iter()
            .find_map(|e| match e {
                AgentEvent::ToolActivityFinished { detail, ok, .. } => Some((detail.clone(), *ok)),
                _ => None,
            })
            .unwrap();
        assert!(finished.1);
        assert_eq!(finished.0, "updated src/main.rs (+3 -1)");

        // 3. Final prose is promoted to final_answer on finish.
        let _ = tr.handle_update(
            SessionUpdate::AgentMessageChunk {
                content: json!({"type": "text", "text": "Done!"}),
                meta: None,
            },
            cwd,
        );
        let fin = tr.finish(false);
        assert!(fin.events.iter().any(|e| matches!(
            e,
            AgentEvent::TextDone { phase: Some(p), full } if p == "final_answer" && full == "Done!"
        )));
    }

    fn feed(tr: &mut TurnTranslator, updates: Value) -> Emitted {
        let mut all = Emitted::default();
        for update in updates.as_array().unwrap() {
            let update = serde_json::from_value(update.clone()).unwrap();
            let out = tr.handle_update(update, Path::new("/repo"));
            all.events.extend(out.events);
            all.requests.extend(out.requests);
        }
        all
    }

    fn claude_turn() -> TurnTranslator {
        TurnTranslator::new("s".into(), "claude-haiku-5-5".into())
    }

    /// Claude streams a call's input; the step must show all of it, and its exit code.
    #[test]
    fn claude_command_waits_for_its_whole_input() {
        let mut tr = claude_turn();
        let bash = json!({"claudeCode": {"toolName": "Bash"}});
        let streaming = feed(&mut tr, json!([
            {"sessionUpdate": "tool_call", "toolCallId": "t", "title": "Terminal", "kind": "execute", "status": "pending", "rawInput": {}, "_meta": bash},
            {"sessionUpdate": "tool_call_update", "toolCallId": "t", "rawInput": {"command": "grep on"}, "_meta": bash},
            {"sessionUpdate": "tool_call_update", "toolCallId": "t", "rawInput": {"command": "grep one a.txt"}, "title": "grep one a.txt", "_meta": bash}]));
        assert!(matches!(streaming.events[..], [AgentEvent::ToolCallStarted { .. }]));
        let rest = feed(&mut tr, json!([
            {"sessionUpdate": "usage_update", "used": 110, "size": 1000000},
            {"sessionUpdate": "token_usage", "model": "claude-haiku-5-5", "usage": {"inputTokens": 100, "outputTokens": 10, "cachedReadTokens": 40, "cachedWriteTokens": 50}},
            {"sessionUpdate": "tool_call_update", "toolCallId": "t", "status": "failed", "rawOutput": "Exit code 3\nnope", "_meta": bash}]));
        assert!(rest.events.iter().any(|e| matches!(e, AgentEvent::ToolActivityStarted {
            category: ActivityCategory::Bash, target: Some(t), .. } if t == "grep one a.txt")));
        assert!(rest.events.iter().any(|e| matches!(e, AgentEvent::ToolActivityFinished {
            settled_label, detail, ok: false, .. } if settled_label == "grep one a.txt (exit 3)" && detail == "nope")));
        let [request] = &rest.requests[..] else { panic!("one request") };
        assert!(request.main);
        assert_eq!((request.usage.cached_input_tokens, request.usage.cache_write_tokens), (40, 50));
        // The turn's total also has requests nobody reported.
        let total = ModelTokens { input_tokens: 130, output_tokens: 12, cached_read_tokens: 40, cached_write_tokens: 50, ..Default::default() };
        let extra = tr.unreported("claude-haiku-5-5".into(), total).unwrap();
        assert_eq!((extra.usage.input_tokens, extra.usage.output_tokens, extra.main), (30, 2, false));
        assert!(tr.unreported("claude-haiku-5-5[1m]".into(), total).is_none());
    }

    #[test]
    fn claude_subagent_gets_its_own_stream() {
        let mut tr = claude_turn();
        let agent = json!({"claudeCode": {"toolName": "Agent"}});
        let child = json!({"claudeCode": {"toolName": "Bash", "parentToolUseId": "a"}});
        let out = feed(&mut tr, json!([
            {"sessionUpdate": "tool_call", "toolCallId": "a", "title": "Task", "kind": "think", "status": "pending", "rawInput": {}, "_meta": agent},
            {"sessionUpdate": "tool_call_update", "toolCallId": "a", "rawInput": {"description": "Count", "prompt": "Count lines"}, "_meta": agent},
            {"sessionUpdate": "usage_update", "used": 5, "size": 1000000},
            {"sessionUpdate": "token_usage", "model": "m", "usage": {"inputTokens": 4, "outputTokens": 1}},
            {"sessionUpdate": "tool_call", "toolCallId": "b", "title": "wc -l a", "kind": "execute", "status": "pending", "rawInput": {"command": "wc -l a"}, "_meta": child},
            {"sessionUpdate": "tool_call_update", "toolCallId": "b", "status": "completed", "rawOutput": "2", "_meta": child},
            {"sessionUpdate": "token_usage", "model": "m", "usage": {"inputTokens": 7, "outputTokens": 2}},
            {"sessionUpdate": "tool_call_update", "toolCallId": "a", "status": "completed", "rawOutput": [{"type": "text", "text": "2 lines"}], "_meta": agent}]));
        assert!(out.events.iter().any(|e| matches!(e, AgentEvent::SubagentSpawned { prompt, .. } if prompt == "Count lines")));
        let inner: Vec<_> = out.events.iter().filter_map(|e| match e {
            AgentEvent::Subagent { activity_id, event } if activity_id == "a" => Some(&**event),
            _ => None,
        }).collect();
        assert!(inner.iter().any(|e| matches!(e, AgentEvent::ToolActivityFinished { ok: true, .. })));
        assert!(inner.iter().any(|e| matches!(e, AgentEvent::TextDone { full, .. } if full == "2 lines")));
        assert!(matches!(inner.last(), Some(AgentEvent::TurnFinished { cancelled: false, .. })));
        let main: Vec<bool> = out.requests.iter().map(|r| r.main).collect();
        assert_eq!(main, [true, false]);
    }

    #[test]
    fn claude_thinking_counts_up_until_the_answer() {
        let mut tr = claude_turn();
        let first = tr.thinking(50);
        assert!(matches!(first.events[..], [
            AgentEvent::ReasoningStarted { .. }, AgentEvent::ReasoningTokens { tokens: 50, .. }]));
        assert!(matches!(tr.thinking(2600).events[..], [AgentEvent::ReasoningTokens { tokens: 2600, .. }]));
        let answer = feed(&mut tr, json!([
            {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Hi"}}]));
        assert!(matches!(answer.events[0], AgentEvent::ReasoningDone { .. }));
    }

    #[test]
    fn claude_compaction_is_a_divider() {
        let mut tr = claude_turn();
        let meta = json!({"claudeCode": {"toolName": "compact"}});
        let out = feed(&mut tr, json!([
            {"sessionUpdate": "tool_call", "toolCallId": "c", "title": "Compact conversation", "kind": "think", "status": "in_progress", "_meta": meta},
            {"sessionUpdate": "tool_call_update", "toolCallId": "c", "status": "completed", "_meta": meta},
            {"sessionUpdate": "tool_call_update", "toolCallId": "c", "rawOutput": {"preTokens": 27035, "postTokens": 8453, "durationMs": 5226}, "_meta": meta}]));
        assert!(matches!(out.events[..], [
            AgentEvent::CompactionStarted { background: false },
            AgentEvent::Compacted { tokens_before: 27035, tokens_after: 8453, waited_ms: 5226, .. }]));
        assert!(tr.compacted);
    }
}
