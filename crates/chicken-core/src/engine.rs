//! The agent loop: user message -> model -> tools -> model ... until the model stops.
//!
//! - Tool calls start as soon as each one finishes streaming. Read-only calls run in parallel
//!   right away; calls that can change things run one at a time, in the order the model emitted
//!   them, still overlapping with the rest of the stream.
//! - Steering: user messages, including attachments, are added at the next tool boundary. If the
//!   model is about to finish when a steer is queued, the turn continues with it.
//! - Cancel: `EngineHandle::cancel` stops the stream, kills foreground commands, interrupts the
//!   JS runtime, and keeps history consistent (every tool call gets an output). Background jobs
//!   and their notifications survive.
//! - Background jobs that finish during a turn are reported to the model at the next boundary;
//!   ones that finish while idle wait in `pending_job_notifications`.
//! - Automatic background compaction (and user `/compact`) rolls over into a fresh session
//!   while keeping JS state and background jobs alive.

use crate::broker::{
    AskRequest, EngineHooks, JobNotification, JobTable, LoopRequest, SubagentReport,
    SubagentRequest, ToolBroker, WaitRequest, clip_shell_output, head_tail_clip, truncate_one_line,
};
use crate::loops::{LoopFired, LoopSnapshot, LoopTable, format_interval, parse_interval};
use crate::profile::{self, ToolMode};
use crate::repl::CodeRepl;
use crate::session::{ParentLink, SessionStore};
use crate::types::{
    AgentEvent, AudioAttachment, HistoryItem, ImageAttachment, QuestionAnswer, QuestionResponse,
    QuestionSpec, ReasoningEffort, ReasoningSummaryMode, TokenUsage, UserSource, WireToolCall,
    parse_questions_value,
};
use crate::wire::{ModelClient, RequestConfig, TurnOutput, WireEvent};
use crate::handoff::{handoff_message, HandoffFacts, UserWords, COMPACTION_HEADER};
use crate::security::FenceMode;
use crate::workspace::{discover_workspace_filtered, git_status_short};
use anyhow::{Result, anyhow, bail};
use chicken_mcp::{McpManager, discover_mcp_configs};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, Notify, mpsc, oneshot, watch};

const MODEL_RETRIES: u32 = 3;
/// How long an unanswered `ask` question waits before reporting back to the model.
pub const DEFAULT_QUESTION_TIMEOUT: Duration = Duration::from_secs(60);

/// Back-channel from a subagent to its parent engine.
#[derive(Clone)]
pub struct ParentChannel {
    pub inbox: mpsc::UnboundedSender<InboxItem>,
    pub from: String,
    pub parent_name: String,
    pub inbox_seq: Arc<AtomicU64>,
    pub wake_notify: Arc<Notify>,
}

impl ParentChannel {
    fn send(&self, item: InboxItem) -> std::result::Result<(), mpsc::error::SendError<InboxItem>> {
        self.inbox.send(item)?;
        self.inbox_seq.fetch_add(1, Ordering::SeqCst);
        self.wake_notify.notify_waiters();
        Ok(())
    }
}

pub struct EngineOptions {
    pub cwd: PathBuf,
    /// Session storage, telemetry and system.md. Inherited by compactions and subagents.
    pub home: PathBuf,
    pub model: Arc<dyn ModelClient>,
    pub effort: ReasoningEffort,
    pub summary_mode: ReasoningSummaryMode,
    pub fast: bool,
    pub tool_mode: ToolMode,
    /// Continue an existing session instead of starting a new one.
    pub resume_session: Option<String>,
    /// Discover `.mcp.json` from `cwd` and connect. Ignored if `mcp` is given.
    pub connect_mcp: bool,
    /// Share an already-connected MCP manager (subagents).
    pub mcp: Option<Arc<McpManager>>,
    pub http: reqwest::Client,
    // --- subagent plumbing ---
    pub depth: u32,
    pub initial_history: Option<Vec<HistoryItem>>,
    pub prompt_cache_key: Option<String>,
    /// Share the parent's background jobs (subagents).
    pub job_table: Option<Arc<JobTable>>,
    /// Set for subagents: links the child's thread to its parent's.
    pub parent: Option<ParentLink>,
    /// Set for subagents: where `message("parent", ..)` and completion wakeups go.
    pub parent_channel: Option<ParentChannel>,
    /// Automatic compaction thresholds; `None` turns it off (the turn then pauses at the
    /// ceiling and the user chooses). The default scales with the model's context window.
    pub compact: Option<profile::CompactAt>,
    /// Which model to use (from `models::cached_catalog`/`fetch_catalog`).
    pub model_info: crate::models::ModelInfo,
    /// Local fence mode (`Standard` blocks protected credential paths; `Yolo` is unrestricted).
    pub fence: FenceMode,
    /// Shared live fence cell (inherited by subagents so `/yolo` toggles the whole tree).
    pub shared_fence: Option<Arc<std::sync::Mutex<FenceMode>>>,
    /// Whether the user has trusted this workspace's repo-level `.mcp.json` and `AGENTS.md`/`CLAUDE.md`.
    pub trust_workspace: bool,
    /// How long to wait for a user to answer an `ask` question before reporting back that they
    /// did not answer (defaults to 60 seconds).
    pub question_timeout: Duration,
}

/// Something addressed to this engine asynchronously (subagent mail or question answers).
#[derive(Debug, Clone)]
pub enum InboxItem {
    Message { from: String, text: String },
    Finished { from: String, text: String, transcript: PathBuf },
    Failed { from: String, error: String },
    Question { id: String, response: QuestionResponse },
}

impl InboxItem {
    fn render(&self) -> String {
        match self {
            Self::Message { from, text } => format!("[message from {from}]: {text}"),
            Self::Finished { from, text, transcript } => format!(
                "[{from} finished]\n{text}\n[subagent transcript: {}]",
                transcript.display()
            ),
            Self::Failed { from, error } => format!("[{from} failed: {error}]"),
            Self::Question { id, response } => {
                if response.timed_out {
                    format!("[question {id}] The user did not answer.")
                } else if response.cancelled {
                    format!("[question {id}] The user dismissed the question without answering.")
                } else {
                    format!("[question {id} answered]\n{}", response.format_for_model())
                }
            }
        }
    }
}

/// Facts appended to history when the user toggles `/yolo` mid-session, in the same
/// `<tag>key: value</tag>` shape as the other context facts. They state what changed, not
/// what to do about it.
pub const YOLO_ENABLED_NOTICE: &str = "<environment_update>\ncredential_fence: off (the user ran /yolo)\napplies_to: this session and its subagents\n</environment_update>";
pub const YOLO_DISABLED_NOTICE: &str = "<environment_update>\ncredential_fence: on (the user turned /yolo off)\napplies_to: this session and its subagents\n</environment_update>";

/// What woke an idle engine: finished background jobs, subagent mail, question answers, or loops.
#[derive(Debug, Default)]
pub struct Wakeup {
    pub jobs: Vec<JobNotification>,
    pub inbox: Vec<InboxItem>,
    pub loops: Vec<LoopFired>,
}

impl Wakeup {
    /// The text a wakeup turn starts with.
    pub fn text(&self) -> String {
        let mut parts = Vec::new();
        if !self.jobs.is_empty() {
            parts.push(job_notification_text(&self.jobs));
        }
        parts.extend(self.inbox.iter().map(InboxItem::render));
        parts.extend(self.loops.iter().map(LoopFired::render));
        parts.join("\n\n")
    }

    /// Structured question responses carried by this wakeup, persisted in the log for `/resume`.
    pub fn question_responses(&self) -> Vec<QuestionResponse> {
        self.inbox
            .iter()
            .filter_map(|i| match i {
                InboxItem::Question { response, .. } => Some(response.clone()),
                _ => None,
            })
            .collect()
    }
}

impl EngineOptions {
    pub fn new(cwd: PathBuf, model: Arc<dyn ModelClient>) -> Self {
        Self {
            cwd,
            home: crate::auth::chicken_home(),
            model,
            effort: ReasoningEffort::High,
            summary_mode: ReasoningSummaryMode::Off,
            fast: false,
            tool_mode: ToolMode::Hybrid,
            resume_session: None,
            connect_mcp: true,
            mcp: None,
            http: reqwest::Client::new(),
            depth: 0,
            initial_history: None,
            prompt_cache_key: None,
            job_table: None,
            parent: None,
            parent_channel: None,
            compact: Some(profile::CompactAt::default()),
            model_info: crate::models::ModelInfo::default_model(),
            fence: FenceMode::Standard,
            shared_fence: None,
            trust_workspace: true,
            question_timeout: DEFAULT_QUESTION_TIMEOUT,
        }
    }
}

#[derive(Debug, Clone)]
pub struct TurnReport {
    /// The model's last message of the turn (empty if it ended on a tool call or was cancelled).
    pub final_text: String,
    pub cancelled: bool,
    pub elapsed_ms: u64,
    pub summary: String,
    /// The turn stopped before a request that would pass the context ceiling. Nothing was
    /// lost; the frontend offers `/compact`, `allow_past_ceiling`, or `/new`.
    pub context_full: bool,
}

/// A summary of `history[..covered]`, being written or ready. Stale once `epoch` changes
/// (a compaction replaced the history it covers).
enum Compactor {
    Running {
        epoch: u64,
        covered: usize,
        task: tokio::task::JoinHandle<Result<HistoryItem>>,
    },
    Ready {
        epoch: u64,
        covered: usize,
        item: HistoryItem,
    },
}

impl Compactor {
    fn epoch(&self) -> u64 {
        match self {
            Compactor::Running { epoch, .. } | Compactor::Ready { epoch, .. } => *epoch,
        }
    }
}

struct CompactionRollover {
    item: HistoryItem,
    covered: usize,
    waited_ms: u64,
}

/// Asks the model for a compaction of `history` (one request with a trigger item appended).
async fn compact_history(
    model: Arc<dyn ModelClient>,
    cfg: RequestConfig,
    mut history: Vec<HistoryItem>,
) -> Result<HistoryItem> {
    history.push(HistoryItem::CompactionTrigger);
    let (tx, _rx) = mpsc::unbounded_channel();
    let (_cancel_tx, cancel_rx) = watch::channel(false);
    let out = model.stream_turn(&cfg, &history, tx, cancel_rx).await?;
    out.items
        .into_iter()
        .find(|i| matches!(i, HistoryItem::Compaction { .. }))
        .ok_or_else(|| anyhow!("the compaction request returned no compaction item"))
}

/// Whether requests may go past `profile::CONTEXT_CEILING` (billed at 2x past it).
#[derive(Debug, Clone, Copy, PartialEq)]
enum PastCeiling {
    No,
    UntilCompaction,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Settings {
    pub effort: ReasoningEffort,
    pub summary_mode: ReasoningSummaryMode,
    pub fast: bool,
    pub tool_mode: ToolMode,
}

#[derive(Default)]
struct TurnInput {
    running: bool,
    steers: Vec<Steer>,
}

struct Steer {
    text: String,
    images: Vec<ImageAttachment>,
    audio: Vec<AudioAttachment>,
}

/// State shared between the engine, its handle and the subagent/wait hooks.
struct Shared {
    input: std::sync::Mutex<TurnInput>,
    cancel_tx: watch::Sender<bool>,
    /// Committed history, for forked subagents.
    history_snapshot: std::sync::Mutex<Vec<HistoryItem>>,
    settings: std::sync::Mutex<Settings>,
    /// The model for the next request; changeable at any time, like the effort.
    model: std::sync::Mutex<crate::models::ModelInfo>,
    session_id: std::sync::Mutex<String>,
    /// Subagents by the parent's `Agent` activity ID. They stay until closed or until this
    /// engine goes away, idle between turns, so they can be messaged to continue.
    agents: std::sync::Mutex<HashMap<String, AgentEntry>>,
    agent_seq: AtomicU64,
    inbox_tx: mpsc::UnboundedSender<InboxItem>,
    inbox_seq: Arc<AtomicU64>,
    wake_notify: Arc<Notify>,
    fence: Arc<std::sync::Mutex<FenceMode>>,
    /// Pending context facts (e.g. `/yolo` transitions) flushed before the next model request.
    pending_notices: std::sync::Mutex<Vec<String>>,
    /// True once an interactive frontend is attached and able to answer `ask` prompts.
    has_question_ui: AtomicBool,
    question_seq: AtomicU64,
    question_done_seq: AtomicU64,
    question_timeout: Duration,
    pending_questions: std::sync::Mutex<HashMap<String, PendingQuestion>>,
    /// Recurring wakeup loops scheduled on this thread (`loop` tool / `/loop`).
    loops: Arc<LoopTable>,
    events_tx: mpsc::UnboundedSender<AgentEvent>,
}

struct PendingQuestion {
    tx: oneshot::Sender<QuestionResponse>,
}

struct AgentEntry {
    /// How models address it: `agent-1`, `agent-2`, ... per parent.
    name: String,
    handle: EngineHandle,
    /// Wakes the idle subagent with a new turn. Dropping it ends the subagent.
    mailbox: mpsc::UnboundedSender<String>,
    /// True from spawn / wake delivery until the subagent finishes its turn and reports.
    active: Arc<AtomicBool>,
    /// Set when the user stopped this subagent alone, so the parent hears why.
    stopped: Arc<AtomicBool>,
}

impl AgentEntry {
    /// Into the running turn at its next step, or as a new turn if it's idle.
    fn deliver(&self, text: String) {
        self.active.store(true, Ordering::SeqCst);
        if !self.handle.steer(text.clone()) {
            let _ = self.mailbox.send(text);
        }
    }
}

/// Streaming updates from an ephemeral `/btw` side question.
#[derive(Debug, Clone)]
pub enum BtwEvent {
    Delta(String),
    Done,
    Error(String),
}

/// Cheap, cloneable remote control for a running engine (for the frontend).
#[derive(Clone)]
pub struct EngineHandle {
    shared: Arc<Shared>,
    client: Arc<dyn ModelClient>,
    broker: Arc<ToolBroker>,
    repl: Arc<CodeRepl>,
}

impl EngineHandle {
    /// The user started typing: get the connection ready now, so the message they are writing
    /// doesn't wait for a handshake, or for a socket that died while idle to time out.
    pub fn warm(&self) {
        let (client, session_id) = (self.client.clone(), self.session_id());
        tokio::spawn(async move { client.warm(&session_id).await });
    }

    /// Queue without interrupting the current stream or its tools. False means the caller
    /// still owns the text: the turn closed, was interrupted, or the input was empty.
    pub fn steer(&self, text: impl Into<String>) -> bool {
        self.steer_media(text, Vec::new(), Vec::new())
    }

    /// Queue a complete user message. Its attachments travel with it even if the model
    /// finishes before the next tool call.
    pub fn steer_media(
        &self,
        text: impl Into<String>,
        images: Vec<ImageAttachment>,
        audio: Vec<AudioAttachment>,
    ) -> bool {
        let text = text.into();
        let mut input = self.shared.input.lock().unwrap();
        if !input.running || *self.shared.cancel_tx.borrow()
            || (text.trim().is_empty() && images.is_empty() && audio.is_empty())
        {
            return false;
        }
        input.steers.push(Steer { text, images, audio });
        drop(input);
        self.shared.wake_notify.notify_waiters();
        true
    }

    /// Display text only, without copying attachment data.
    pub fn queued_steers(&self) -> Vec<String> {
        let input = self.shared.input.lock().unwrap();
        input.steers.iter().map(|s| s.text.clone()).collect()
    }

    /// Withdraw complete messages. The frontend keeps the editable drafts and their chips.
    pub fn take_queued_steers(&self) -> Vec<String> {
        let taken = std::mem::take(&mut self.shared.input.lock().unwrap().steers);
        taken.into_iter().map(|s| s.text).collect()
    }

    /// Soft interrupt: stop the current turn. Background jobs keep running.
    pub fn cancel(&self) {
        let input = self.shared.input.lock().unwrap();
        if input.running {
            self.shared.cancel_tx.send_replace(true);
            self.repl.interrupt();
        }
        drop(input);
        // Quietly dismiss any open questions so interrupting immediately returns the composer.
        self.shared.pending_questions.lock().unwrap().clear();
    }

    /// Hard interrupt: also kill background jobs.
    pub async fn kill_background_jobs(&self) -> usize {
        self.broker.kill_all_jobs().await
    }

    /// Activity IDs of running subagents, nested ones included.
    pub fn agents(&self) -> Vec<String> {
        let agents = self.shared.agents.lock().unwrap();
        let mut out = Vec::new();
        for (id, a) in agents.iter() {
            out.push(id.clone());
            out.extend(a.handle.agents());
        }
        out
    }

    /// Send the user's text to one subagent, at any depth: into its running turn, or as a new
    /// turn if it's idle. False if there's no such subagent.
    pub fn steer_agent(&self, activity_id: &str, text: impl Into<String>) -> bool {
        let text = text.into();
        self.with_agent(activity_id, |a| a.deliver(text)).is_some()
    }

    /// Stop one subagent's running turn; the parent goes on and is told the user stopped it.
    /// The subagent stays and can be messaged again.
    pub fn stop_agent(&self, activity_id: &str) -> bool {
        self.with_agent(activity_id, |a| {
            if a.handle.is_running() {
                a.stopped.store(true, Ordering::SeqCst);
                a.handle.cancel();
            }
        })
        .is_some()
    }

    /// Stop a subagent for good: its running turn is cancelled and it can't be messaged again.
    /// Its background jobs carry on and report to the parent.
    pub fn close_agent(&self, activity_id: &str) -> bool {
        let Some(owner) = self.agent_owner(activity_id) else {
            return false;
        };
        let Some(a) = owner.agents.lock().unwrap().remove(activity_id) else {
            return false;
        };
        a.stopped.store(true, Ordering::SeqCst);
        a.handle.cancel();
        true
    }

    /// Whether a subagent is in a turn right now (false when idle or unknown).
    pub fn agent_running(&self, activity_id: &str) -> bool {
        self.with_agent(activity_id, |a| a.handle.is_running())
            .unwrap_or(false)
    }

    fn with_agent<T>(&self, id: &str, f: impl FnOnce(&mut AgentEntry) -> T) -> Option<T> {
        let owner = self.agent_owner(id)?;
        let mut agents = owner.agents.lock().unwrap();
        agents.get_mut(id).map(f)
    }

    /// The engine whose registry holds `id`: this one or a descendant.
    fn agent_owner(&self, id: &str) -> Option<Arc<Shared>> {
        let children: Vec<EngineHandle> = {
            let agents = self.shared.agents.lock().unwrap();
            if agents.contains_key(id) {
                return Some(self.shared.clone());
            }
            agents.values().map(|a| a.handle.clone()).collect()
        };
        children.iter().find_map(|c| c.agent_owner(id))
    }

    /// The current thread ID (it changes on handoff).
    pub fn session_id(&self) -> String {
        self.shared.session_id.lock().unwrap().clone()
    }

    pub fn is_running(&self) -> bool {
        self.shared.input.lock().unwrap().running
    }

    pub fn settings(&self) -> Settings {
        *self.shared.settings.lock().unwrap()
    }

    /// Takes effect at the next model call.
    pub fn update_settings(&self, f: impl FnOnce(&mut Settings)) {
        f(&mut self.shared.settings.lock().unwrap());
    }

    /// The model the next request will use.
    pub fn model(&self) -> crate::models::ModelInfo {
        self.shared.model.lock().unwrap().clone()
    }

    /// Switch models; takes effect at the next request (reported by `ModelApplied`). The
    /// effort is moved to the nearest level the new model supports.
    pub fn set_model(&self, info: crate::models::ModelInfo) {
        let mut s = self.shared.settings.lock().unwrap();
        s.effort = info.clamp_effort(s.effort);
        *self.shared.model.lock().unwrap() = info;
    }

    /// True when YOLO mode (`--yolo` / `/yolo`) is active and the local sandbox is disabled.
    pub fn yolo(&self) -> bool {
        self.shared.fence.lock().unwrap().is_yolo()
    }

    /// Toggle YOLO mode live for this engine and all of its subagents. A real transition
    /// queues a context fact so the model knows the fence changed.
    pub fn set_yolo(&self, yolo: bool) {
        let next = if yolo {
            FenceMode::Yolo
        } else {
            FenceMode::Standard
        };
        let changed = {
            let mut fence = self.shared.fence.lock().unwrap();
            if *fence == next {
                false
            } else {
                *fence = next;
                true
            }
        };
        if !changed {
            return;
        }
        let notice = if yolo {
            YOLO_ENABLED_NOTICE
        } else {
            YOLO_DISABLED_NOTICE
        };
        self.queue_fence_notice_tree(notice);
        let _ = self.shared.events_tx.send(AgentEvent::FenceChanged { yolo });
    }

    fn queue_fence_notice_tree(&self, notice: &str) {
        {
            let mut pending = self.shared.pending_notices.lock().unwrap();
            // Coalesce an undelivered prior fence notice so rapid toggles don't pile up.
            pending.retain(|n| n != YOLO_ENABLED_NOTICE && n != YOLO_DISABLED_NOTICE);
            pending.push(notice.to_owned());
        }
        self.shared.wake_notify.notify_waiters();
        let children: Vec<EngineHandle> = self
            .shared
            .agents
            .lock()
            .unwrap()
            .values()
            .map(|a| a.handle.clone())
            .collect();
        for child in children {
            child.queue_fence_notice_tree(notice);
        }
    }

    /// Tell the engine an interactive UI is listening for `AgentEvent::QuestionRequested`.
    pub fn enable_question_ui(&self) {
        self.shared.has_question_ui.store(true, Ordering::SeqCst);
    }

    /// Deliver the user's answer (or dismissal) to a pending `ask` tool call.
    pub fn answer_question(&self, id: &str, response: QuestionResponse) -> bool {
        if let Some(pending) = self.shared.pending_questions.lock().unwrap().remove(id) {
            pending.tx.send(response).is_ok()
        } else {
            false
        }
    }

    /// Schedule a recurring wakeup loop on this thread.
    pub fn add_loop(
        &self,
        interval: Duration,
        prompt: String,
        max_runs: Option<u64>,
    ) -> LoopSnapshot {
        let snap = self.shared.loops.add(interval, prompt, max_runs);
        let _ = self.shared.events_tx.send(AgentEvent::LoopsUpdated {
            loops: self.shared.loops.list(),
        });
        snap
    }

    /// Cancel one loop by ID, or all loops when `id` is `None` / `Some("all")`.
    pub fn cancel_loop(&self, id: Option<&str>) -> Vec<String> {
        let removed = self.shared.loops.cancel(id);
        let _ = self.shared.events_tx.send(AgentEvent::LoopsUpdated {
            loops: self.shared.loops.list(),
        });
        removed
    }

    /// Active recurring loops on this thread, ordered by next firing.
    pub fn list_loops(&self) -> Vec<LoopSnapshot> {
        self.shared.loops.list()
    }

    /// Ask an ephemeral side question (`/btw`) against the thread's committed KV-cached history
    /// without touching `engine.history`, `events.jsonl`, or any running turn. Runs with no tools
    /// and low effort for a fast, concise reply; cancel via the returned `watch::Sender<bool>`.
    pub fn ask_btw(
        &self,
        question: String,
    ) -> (mpsc::UnboundedReceiver<BtwEvent>, watch::Sender<bool>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let client = self.client.fork();
        let model = self.model();
        let settings = self.settings();
        let session_id = self.session_id();
        let mut history = self.shared.history_snapshot.lock().unwrap().clone();
        history.push(HistoryItem::User {
            source: UserSource::Human,
            text: format!(
                "[Quick side question (/btw) — not added to the main thread; no tools available. \
Answer concisely and directly.]\n\n{}",
                question.trim()
            ),
            images: Vec::new(),
            audio: Vec::new(),
            questions: Vec::new(),
        });
        let cfg = RequestConfig {
            model: model.slug.clone(),
            effort: model.clamp_effort(ReasoningEffort::Low),
            summary_mode: ReasoningSummaryMode::Off,
            fast_tier: settings.fast,
            session_id,
            tools: Vec::new(),
        };
        tokio::spawn(async move {
            let (wtx, mut wrx) = mpsc::unbounded_channel::<WireEvent>();
            let tx_stream = tx.clone();
            let forward = tokio::spawn(async move {
                let mut saw_delta = false;
                while let Some(ev) = wrx.recv().await {
                    match ev {
                        WireEvent::TextDelta { delta, .. } => {
                            saw_delta = true;
                            if tx_stream.send(BtwEvent::Delta(delta)).is_err() {
                                break;
                            }
                        }
                        WireEvent::TextDone { full, .. } if !saw_delta && !full.is_empty() => {
                            let _ = tx_stream.send(BtwEvent::Delta(full));
                        }
                        _ => {}
                    }
                }
            });
            let res = client.stream_turn(&cfg, &history, wtx, cancel_rx).await;
            let _ = forward.await;
            match res {
                Ok(_) => {
                    let _ = tx.send(BtwEvent::Done);
                }
                Err(e) => {
                    let _ = tx.send(BtwEvent::Error(format!("{e:#}")));
                }
            }
        });
        (rx, cancel_tx)
    }
}

pub struct Engine {
    cwd: PathBuf,
    home: PathBuf,
    model: Arc<dyn ModelClient>,
    _writer: std::fs::File,
    parent: Option<ParentLink>,
    session: Arc<Mutex<SessionStore>>,
    broker: Arc<ToolBroker>,
    repl: Arc<CodeRepl>,
    mcp: Arc<McpManager>,
    history: Vec<HistoryItem>,
    shared: Arc<Shared>,
    events_tx: mpsc::UnboundedSender<AgentEvent>,
    job_rx: mpsc::UnboundedReceiver<JobNotification>,
    pending_jobs: Vec<JobNotification>,
    inbox_rx: mpsc::UnboundedReceiver<InboxItem>,
    pending_inbox: Vec<InboxItem>,
    pending_loops: Vec<LoopFired>,
    /// 0 for the user's own thread, more for subagents.
    depth: u32,
    prompt_cache_key: Option<String>,
    /// Fixed for the session so the tool list (part of the cached prefix) never changes.
    has_mcp: bool,
    /// Settings sent with the last request, to report when a change takes effect.
    applied: Option<Settings>,
    model_calls: u64,
    last_usage: TokenUsage,
    /// History length when the last request went out; items after it are not yet counted in
    /// `last_usage`.
    sent_len: usize,
    past_ceiling: PastCeiling,
    /// Set by wake turns, whose text is the harness's, not the user's.
    next_turn_is_wake: bool,
    /// Structured question responses carried by the next wake turn (persisted for `/resume`).
    next_turn_questions: Vec<QuestionResponse>,
    compact: Option<profile::CompactAt>,
    /// The slug the last request used, to notice a switch.
    applied_model: Option<String>,
    compactor: Option<Compactor>,
    /// Bumped whenever the history is replaced; invalidates summaries of the old one.
    epoch: u64,
    /// Breaker: compactions in the current turn.
    compactions_this_turn: u32,
    /// Whether repo-level `AGENTS.md` / `CLAUDE.md` are trusted for this workspace.
    trust_workspace: bool,
}

impl Engine {
    pub async fn new(
        opts: EngineOptions,
    ) -> Result<(Engine, EngineHandle, mpsc::UnboundedReceiver<AgentEvent>)> {
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let session = SessionStore::open(
            &opts.home,
            opts.resume_session.as_deref(),
            &opts.cwd,
            &opts.model_info.slug,
            opts.parent.as_ref(),
        )?;
        let writer = session.claim_writer()?;

        let mcp = match opts.mcp.clone() {
            Some(m) => m,
            None => {
                let m = Arc::new(McpManager::new(opts.http.clone(), session.logs_dir.clone()));
                if opts.connect_mcp && opts.trust_workspace {
                    let configs = discover_mcp_configs(&opts.cwd);
                    if !configs.is_empty() {
                        let (_, errors) = m.connect_all(configs).await;
                        for (name, err) in errors {
                            let _ = events_tx.send(AgentEvent::Error {
                                message: format!("MCP server {name} failed to start: {err}"),
                            });
                        }
                    }
                }
                m
            }
        };

        let resumed = opts.resume_session.is_some();
        let mut history = if resumed {
            session.load_history()?
        } else if let Some(h) = opts.initial_history.clone() {
            h
        } else {
            base_history(
                &opts.cwd,
                &opts.home,
                &mcp,
                opts.depth == 0,
                opts.trust_workspace,
            )
            .await
        };
        if !resumed {
            // Appended after any inherited prefix so forked subagents keep KV prefix caching,
            // while giving the child accurate facts about its identity and environment.
            if let Some(pc) = &opts.parent_channel {
                history.push(HistoryItem::notice(
                    UserSource::Context,
                    format!(
                        "<agent>\nname: {}\nparent: {}\nfinal_response_recipient: parent\nworkspace: shared\njavascript_context: independent\n</agent>",
                        pc.from, pc.parent_name
                    ),
                ));
            }
            for item in &history {
                session.append_history(item)?;
            }
        }

        let session_id = session.session_id.clone();
        let session = Arc::new(Mutex::new(session));
        let (job_tx, job_rx) = mpsc::unbounded_channel();
        let (inbox_tx, inbox_rx) = mpsc::unbounded_channel();
        let fence_cell = opts
            .shared_fence
            .clone()
            .unwrap_or_else(|| Arc::new(std::sync::Mutex::new(opts.fence)));
        let mut broker = ToolBroker::new(
            opts.cwd.clone(),
            session.clone(),
            mcp.clone(),
            events_tx.clone(),
            job_tx.clone(),
        )
        .with_fence(opts.home.clone(), fence_cell.clone());
        if let Some(table) = opts.job_table.clone() {
            broker = broker.with_job_table(table);
        }
        let broker = Arc::new(broker);
        let repl = Arc::new(CodeRepl::spawn(broker.clone()));

        let shared = Arc::new(Shared {
            input: std::sync::Mutex::default(),
            cancel_tx: watch::channel(false).0,
            history_snapshot: std::sync::Mutex::new(history.clone()),
            model: std::sync::Mutex::new(opts.model_info.clone()),
            settings: std::sync::Mutex::new(Settings {
                effort: opts.effort,
                summary_mode: opts.summary_mode,
                fast: opts.fast,
                tool_mode: opts.tool_mode,
            }),
            session_id: std::sync::Mutex::new(session_id),
            agents: std::sync::Mutex::default(),
            agent_seq: AtomicU64::new(1),
            inbox_tx,
            inbox_seq: Arc::new(AtomicU64::new(0)),
            wake_notify: Arc::new(Notify::new()),
            fence: fence_cell.clone(),
            pending_notices: std::sync::Mutex::default(),
            has_question_ui: AtomicBool::new(false),
            question_seq: AtomicU64::new(0),
            question_done_seq: AtomicU64::new(0),
            question_timeout: opts.question_timeout,
            pending_questions: std::sync::Mutex::default(),
            loops: Arc::new(LoopTable::default()),
            events_tx: events_tx.clone(),
        });

        let self_name = opts
            .parent_channel
            .as_ref()
            .map(|p| p.from.clone())
            .unwrap_or_else(|| "main".into());

        broker
            .set_hooks(Arc::new(Hooks {
                shared: Arc::downgrade(&shared),
                model: opts.model.clone(),
                cwd: opts.cwd.clone(),
                home: opts.home.clone(),
                mcp: mcp.clone(),
                http: opts.http.clone(),
                depth: opts.depth,
                self_name,
                events_tx: events_tx.clone(),
                job_tx,
                job_table: broker.job_table(),
                parent_channel: opts.parent_channel.clone(),
                fence: fence_cell,
                trust_workspace: opts.trust_workspace,
            }))
            .await;

        let has_mcp = !mcp.list_summaries().await.is_empty();
        let handle = EngineHandle {
            shared: shared.clone(),
            client: opts.model.clone(),
            broker: broker.clone(),
            repl: repl.clone(),
        };
        let engine = Engine {
            cwd: opts.cwd,
            home: opts.home,
            model: opts.model,
            _writer: writer,
            parent: opts.parent.clone(),
            session,
            broker,
            repl,
            mcp,
            history,
            shared,
            events_tx,
            job_rx,
            pending_jobs: Vec::new(),
            inbox_rx,
            pending_inbox: Vec::new(),
            pending_loops: Vec::new(),
            prompt_cache_key: opts.prompt_cache_key,
            depth: opts.depth,
            has_mcp,
            applied: None,
            model_calls: 0,
            last_usage: TokenUsage::default(),
            sent_len: 0,
            past_ceiling: PastCeiling::No,
            next_turn_is_wake: false,
            next_turn_questions: Vec::new(),
            compact: opts.compact,
            applied_model: None,
            compactor: None,
            epoch: 0,
            compactions_this_turn: 0,
            trust_workspace: opts.trust_workspace,
        };
        Ok((engine, handle, events_rx))
    }

    pub fn history(&self) -> &[HistoryItem] {
        &self.history
    }

    /// True once at least one user or assistant message has been recorded in this thread.
    pub fn has_messages(&self) -> bool {
        self.history.iter().any(|i| {
            matches!(
                i,
                HistoryItem::User { .. } | HistoryItem::AssistantMessage { .. }
            )
        })
    }

    pub async fn session_id(&self) -> String {
        self.session.lock().await.session_id.clone()
    }

    pub async fn session_dir(&self) -> PathBuf {
        self.session.lock().await.session_dir.clone()
    }

    pub async fn transcript_path(&self) -> PathBuf {
        self.session.lock().await.transcript_path.clone()
    }

    /// Tokens in context after the last model call.
    pub fn context_tokens(&self) -> u64 {
        self.last_usage.input_tokens + self.last_usage.output_tokens
    }

    pub fn last_usage(&self) -> &TokenUsage {
        &self.last_usage
    }


    pub async fn mcp_servers(&self) -> Vec<String> {
        self.mcp
            .list_summaries()
            .await
            .into_iter()
            .map(|s| s.name)
            .collect()
    }

    pub async fn telemetry_report(&self) -> Result<String> {
        self.session.lock().await.query_context_rot_stats()
    }

    pub async fn running_jobs(&self) -> usize {
        self.broker.running_jobs().await
    }

    fn take_wakeup(&mut self) -> Wakeup {
        while let Ok(m) = self.inbox_rx.try_recv() {
            self.pending_inbox.push(m);
        }
        let due_loops = self.shared.loops.take_due();
        if !due_loops.is_empty() {
            self.pending_loops.extend(due_loops);
            self.emit(AgentEvent::LoopsUpdated {
                loops: self.shared.loops.list(),
            });
        }
        Wakeup {
            jobs: self.pending_job_notifications(),
            inbox: std::mem::take(&mut self.pending_inbox),
            loops: std::mem::take(&mut self.pending_loops),
        }
    }

    /// Waits until a background job finishes, a subagent sends something, or a recurring loop
    /// fires, then returns all of it. An idle frontend selects on this and passes the result
    /// to `run_wakeup_turn`, so the model wakes up instead of polling. Cancel-safe.
    pub async fn next_wakeup(&mut self) -> Wakeup {
        if self.pending_jobs.is_empty()
            && self.pending_inbox.is_empty()
            && self.pending_loops.is_empty()
        {
            let loops = self.shared.loops.clone();
            tokio::select! {
                Some(j) = self.job_rx.recv() => self.pending_jobs.push(j),
                Some(m) = self.inbox_rx.recv() => self.pending_inbox.push(m),
                fired = loops.wait_next_due() => {
                    self.pending_loops.extend(fired);
                    self.emit(AgentEvent::LoopsUpdated {
                        loops: self.shared.loops.list(),
                    });
                }
                else => std::future::pending::<()>().await,
            }
        }
        self.take_wakeup()
    }

    /// Start a turn whose input is what woke the engine.
    pub async fn run_wakeup_turn(&mut self, wake: &Wakeup) -> Result<TurnReport> {
        self.next_turn_is_wake = true;
        self.next_turn_questions = wake.question_responses();
        self.run_turn(&wake.text(), Vec::new()).await
    }

    /// Waits until a background job finishes, then returns every unreported completion. An idle
    /// frontend selects on this and passes the result to `run_job_turn`, so the model wakes up
    /// when a command exits instead of polling. Cancel-safe.
    pub async fn next_job_completions(&mut self) -> Vec<JobNotification> {
        if self.pending_jobs.is_empty() {
            match self.job_rx.recv().await {
                Some(j) => self.pending_jobs.push(j),
                // Unreachable while the broker lives; never resolve rather than spin.
                None => std::future::pending().await,
            }
        }
        self.pending_job_notifications()
    }

    /// Start a turn whose input is the completion of background jobs.
    pub async fn run_job_turn(&mut self, jobs: &[JobNotification]) -> Result<TurnReport> {
        self.next_turn_is_wake = true;
        self.run_turn(&job_notification_text(jobs), Vec::new()).await
    }

    /// Background jobs that finished while no turn was running. The frontend can show them
    /// and start a turn with `job_notification_text`.
    pub fn pending_job_notifications(&mut self) -> Vec<JobNotification> {
        while let Ok(j) = self.job_rx.try_recv() {
            self.pending_jobs.push(j);
        }
        std::mem::take(&mut self.pending_jobs)
    }

    /// Give jobs this engine started, and completions it hasn't reported, to `to`. Used when a
    /// subagent finishes while its background jobs are still running.
    async fn hand_over_jobs(&mut self, to: &mpsc::UnboundedSender<JobNotification>) -> usize {
        // Redirect first, then drain: anything sent before the redirect is already queued here.
        let running = self.broker.hand_over_jobs(to).await;
        for j in self.pending_job_notifications() {
            let _ = to.send(j);
        }
        running
    }

    /// User-initiated compaction (`/compact`): summarize the conversation now and roll over to a
    /// compacted context while keeping JS state and background jobs alive.
    pub async fn compact(&mut self) -> Result<()> {
        if !self.has_messages() {
            bail!("nothing to compact yet");
        }
        let waited = Instant::now();
        let ready = match self.compactor.take() {
            Some(Compactor::Ready { epoch, covered, item })
                if epoch == self.epoch && covered == self.history.len() =>
            {
                Some((covered, item))
            }
            Some(Compactor::Running { epoch, covered, task })
                if epoch == self.epoch && covered == self.history.len() =>
            {
                self.emit(AgentEvent::CompactionStarted { background: false });
                match task.await {
                    Ok(Ok(item)) => Some((covered, item)),
                    _ => None,
                }
            }
            Some(Compactor::Running { task, .. }) => {
                task.abort();
                None
            }
            _ => None,
        };
        let (covered, item) = match ready {
            Some(r) => r,
            None => {
                self.emit(AgentEvent::CompactionStarted { background: false });
                let covered = self.history.len();
                let item = compact_history(
                    self.model.fork(),
                    self.build_config(),
                    self.history.clone(),
                )
                .await?;
                (covered, item)
            }
        };
        let waited_ms = waited.elapsed().as_millis() as u64;
        self.roll_over(CompactionRollover {
            item,
            covered,
            waited_ms,
        })
        .await
    }

    /// The user's choice at the ceiling: keep going past it, at 2x cost, until the next compaction.
    pub fn allow_past_ceiling(&mut self) {
        self.past_ceiling = PastCeiling::UntilCompaction;
    }

    /// Tokens the next request would send: the last request's total plus everything added
    /// since. Counted before sending, so one huge tool output can't slip past the ceiling.
    pub fn estimated_next_input(&self) -> u64 {
        let added: u64 = self.history[self.sent_len.min(self.history.len())..]
            .iter()
            .map(approx_tokens)
            .sum();
        self.context_tokens() + added
    }

    /// The context ceiling for the current model.
    pub fn ceiling(&self) -> u64 {
        self.shared.model.lock().unwrap().context_window
    }

    /// Compaction thresholds for the current model: the defaults scale with its window.
    fn compact_at(&self) -> Option<profile::CompactAt> {
        let at = self.compact?;
        let default = profile::CompactAt::default();
        let is_default = at.start == default.start && at.swap == default.swap;
        Some(if is_default { profile::CompactAt::for_window(self.ceiling()) } else { at })
    }

    fn request_config(&mut self) -> RequestConfig {
        let model = self.shared.model.lock().unwrap().clone();
        if self.applied_model.as_deref() != Some(model.slug.as_str()) {
            if self.applied_model.is_some() {
                // Encrypted reasoning belongs to the model that wrote it.
                self.history.retain(|i| !matches!(i, HistoryItem::Reasoning { .. }));
            }
            self.emit(AgentEvent::ModelApplied {
                model: model.slug.clone(),
                context_window: model.context_window,
            });
            self.applied_model = Some(model.slug);
        }
        let s = *self.shared.settings.lock().unwrap();
        if self.applied != Some(s) {
            self.applied = Some(s);
            self.emit(AgentEvent::SettingsApplied {
                effort: s.effort,
                summary_mode: s.summary_mode,
                fast: s.fast,
            });
        }
        self.build_config()
    }

    /// The request configuration, without reporting settings as applied.
    fn build_config(&self) -> RequestConfig {
        let s = *self.shared.settings.lock().unwrap();
        let session_id = self
            .prompt_cache_key
            .clone()
            .unwrap_or_else(|| self.shared.session_id.lock().unwrap().clone());
        RequestConfig {
            model: self.shared.model.lock().unwrap().slug.clone(),
            effort: s.effort,
            summary_mode: s.summary_mode,
            fast_tier: s.fast,
            session_id,
            tools: profile::tool_definitions(s.tool_mode, self.has_mcp),
        }
    }

    async fn push(&mut self, item: HistoryItem) {
        if let Err(e) = self.session.lock().await.append_history(&item) {
            tracing::warn!("failed to persist history item: {e}");
        }
        self.history.push(item);
    }

    fn emit(&self, ev: AgentEvent) {
        let _ = self.events_tx.send(ev);
    }

    fn take_steers_or_finish(&self, continuing: bool) -> Vec<Steer> {
        // No steer may slip between the final queue check and closing the turn.
        let mut input = self.shared.input.lock().unwrap();
        if !continuing && input.steers.is_empty() {
            input.running = false;
        }
        std::mem::take(&mut input.steers)
    }

    /// Run one user turn to completion (or cancel).
    pub async fn run_turn(
        &mut self,
        text: &str,
        images: Vec<ImageAttachment>,
    ) -> Result<TurnReport> {
        self.run_turn_media(text, images, Vec::new()).await
    }

    /// Like `run_turn`, with recorded voice notes attached to the user message.
    pub async fn run_turn_media(
        &mut self,
        text: &str,
        images: Vec<ImageAttachment>,
        audio: Vec<AudioAttachment>,
    ) -> Result<TurnReport> {
        // Between model calls there may be no watchers. `send` would lose the reset.
        self.shared.cancel_tx.send_replace(false);
        self.shared.input.lock().unwrap().running = true;
        let started = Instant::now();
        let res = self.run_turn_inner(text, images, audio).await;
        if matches!(&res, Ok((_, false, false))) {
            self.maybe_compact(true).await;
        }
        *self.shared.history_snapshot.lock().unwrap() = self.history.clone();
        self.shared.input.lock().unwrap().running = false;
        if let Err(e) = &res {
            self.emit(AgentEvent::Error {
                message: format!("{e:#}"),
            });
        }
        let elapsed_ms = started.elapsed().as_millis() as u64;
        let summary = self.broker.stats.summary();
        self.emit(AgentEvent::TurnFinished {
            elapsed_ms,
            summary: summary.clone(),
            cancelled: matches!(&res, Ok((_, true, _))),
        });
        res.map(|(final_text, cancelled, context_full)| TurnReport {
            final_text,
            cancelled,
            elapsed_ms,
            summary,
            context_full,
        })
    }

    async fn run_turn_inner(
        &mut self,
        text: &str,
        images: Vec<ImageAttachment>,
        audio: Vec<AudioAttachment>,
    ) -> Result<(String, bool, bool)> {
        self.broker.stats.reset();
        self.compactions_this_turn = 0;
        let source = if std::mem::take(&mut self.next_turn_is_wake) {
            UserSource::Wakeup
        } else {
            self.record_user_words(text).await;
            UserSource::Human
        };
        let questions = std::mem::take(&mut self.next_turn_questions);
        self.flush_pending_notices().await;
        self.push(HistoryItem::User {
            source,
            text: text.to_string(),
            images,
            audio,
            questions,
        })
        .await;
        self.emit(AgentEvent::TurnStarted {
            turn_id: self.model_calls + 1,
        });

        let mut final_text: String;
        let mut cancelled: bool;

        loop {
            self.flush_pending_notices().await;
            self.maybe_compact(false).await;
            let estimate = self.estimated_next_input();
            if estimate >= self.ceiling() && self.past_ceiling == PastCeiling::No {
                self.emit(AgentEvent::ContextFull {
                    estimated_tokens: estimate,
                    ceiling: self.ceiling(),
                });
                return Ok((String::new(), false, true));
            }

            self.sent_len = self.history.len();
            self.model_calls += 1;
            self.broker.begin_turn(self.model_calls);
            *self.shared.history_snapshot.lock().unwrap() = self.history.clone();
            let call_started = Instant::now();

            let (out, results) = self.model_call_with_tools().await?;
            let wall_ms = call_started.elapsed().as_millis() as u64;
            // The user may interrupt after the stream finished, while tools were running.
            cancelled = out.cancelled || *self.shared.cancel_tx.borrow();

            // Telemetry for every model call, including cancelled ones.
            {
                let s = *self.shared.settings.lock().unwrap();
                let session = self.session.lock().await;
                let model = self.shared.model.lock().unwrap().slug.clone();
                let _ = session.record_turn_telemetry(
                    &model,
                    s.effort.as_wire(),
                    &out.usage,
                    self.broker.tool_calls_this_turn.load(Ordering::SeqCst),
                    self.broker.tool_errors_this_turn.load(Ordering::SeqCst),
                    self.broker.duplicate_reads_this_turn.load(Ordering::SeqCst),
                    wall_ms,
                    cancelled,
                );
            }
            if !out.cancelled {
                self.last_usage = out.usage.clone();
                self.emit(AgentEvent::UsageUpdated {
                    usage: out.usage.clone(),
                    cache_drop_warning: out.cache_drop_warning.clone(),
                });
            }

            final_text = out
                .items
                .iter()
                .rev()
                .find_map(|i| match i {
                    HistoryItem::AssistantMessage { text, .. } => Some(text.clone()),
                    _ => None,
                })
                .unwrap_or_default();

            let had_tool_calls = !results.is_empty();
            for item in out.items {
                self.push(item).await;
            }
            for (call_id, is_custom, result) in results {
                self.push(HistoryItem::ToolOutput {
                    call_id,
                    is_custom,
                    output: result.output,
                    images: result.images,
                })
                .await;
            }

            if cancelled {
                self.push(HistoryItem::notice(
                    UserSource::Interrupted,
                    "[The user interrupted this turn.]".into(),
                ))
                .await;
                final_text.clear();
                break;
            }

            let continuing = had_tool_calls;

            if had_tool_calls {
                // Finished jobs, subagent mail, and question answers go to the model now.
                let wake = self.take_wakeup();
                if !wake.jobs.is_empty() || !wake.inbox.is_empty() {
                    self.push(HistoryItem::wakeup(wake.text(), wake.question_responses()))
                        .await;
                }
            }

            let steers = self.take_steers_or_finish(continuing);
            if !steers.is_empty() {
                let mut messages = Vec::with_capacity(steers.len());
                let mut images = Vec::new();
                let mut audio = Vec::new();
                for steer in steers {
                    self.record_user_words(&steer.text).await;
                    messages.push(steer.text);
                    images.extend(steer.images);
                    audio.extend(steer.audio);
                }
                let text = messages.join("\n\n");
                self.push(HistoryItem::User {
                    source: UserSource::Human,
                    text: text.clone(),
                    images,
                    audio,
                    questions: Vec::new(),
                })
                .await;
                self.emit(AgentEvent::SteerInjected { text });
            } else if !continuing {
                break;
            }
        }

        Ok((final_text, cancelled, false))
    }

    async fn flush_pending_notices(&mut self) {
        let notices = std::mem::take(&mut *self.shared.pending_notices.lock().unwrap());
        for text in notices {
            self.push(HistoryItem::notice(UserSource::Context, text))
                .await;
        }
    }

    async fn record_user_words(&self, text: &str) {
        let words = UserWords {
            time: chrono::Local::now().format("%H:%M").to_string(),
            text: text.to_string(),
        };
        let _ = self.session.lock().await.record_user_words(&words);
    }

    /// One model call with overlapping tool execution, plus retries for failures that happen
    /// before anything was streamed.
    async fn model_call_with_tools(
        &mut self,
    ) -> Result<(TurnOutput, Vec<(String, bool, ToolResult)>)> {
        let mut attempt = 0;
        loop {
            attempt += 1;
            let (res, streamed_anything) = self.model_call_once().await;
            match res {
                Ok(v) => return Ok(v),
                Err(e) if !streamed_anything && attempt <= MODEL_RETRIES && is_retryable(&e) => {
                    let wait = Duration::from_millis(1000 * (1 << (attempt - 1)));
                    self.emit(AgentEvent::Error {
                        message: format!(
                            "model request failed ({}); retrying in {}s",
                            truncate_one_line(&format!("{e:#}"), 160),
                            wait.as_secs()
                        ),
                    });
                    let mut cancel_rx = self.shared.cancel_tx.subscribe();
                    tokio::select! {
                        _ = tokio::time::sleep(wait) => {}
                        _ = cancel_rx.wait_for(|c| *c) => {
                            return Ok((TurnOutput::cancelled(Vec::new()), Vec::new()));
                        }
                    }
                }
                Err(e) => return Err(e),
            }
        }
    }

    async fn model_call_once(
        &mut self,
    ) -> (Result<(TurnOutput, Vec<(String, bool, ToolResult)>)>, bool) {
        let cfg = self.request_config();
        self.emit(AgentEvent::ModelRequestStarted {
            model_call: self.model_calls,
        });
        let exec = ToolExec {
            broker: self.broker.clone(),
            repl: self.repl.clone(),
            cancel: self.shared.cancel_tx.subscribe(),
            generation: self.broker.cancel_gen(),
        };
        let (wtx, mut wrx) = mpsc::unbounded_channel::<WireEvent>();
        let cancel_rx = self.shared.cancel_tx.subscribe();
        let model = self.model.clone();
        let history = &self.history;
        let events_tx = self.events_tx.clone();

        let stream = async move { model.stream_turn(&cfg, history, wtx, cancel_rx).await };

        let (seq_tx, mut seq_rx) =
            mpsc::unbounded_channel::<(WireToolCall, oneshot::Sender<ToolResult>)>();
        let worker = tokio::spawn(async move {
            let mut running = tokio::task::JoinSet::new();
            let mut group = None;
            while let Some((tc, tx)) = seq_rx.recv().await {
                let g = profile::concurrency_group(&tc.name);
                // A call outside the running group is a barrier, including backfilled calls.
                if g.is_none() || g != group {
                    while running.join_next().await.is_some() {}
                }
                group = g;
                if g.is_some() {
                    let exec = exec.clone();
                    running.spawn(async move {
                        let _ = tx.send(exec.run(tc).await);
                    });
                } else {
                    let _ = tx.send(exec.run(tc).await);
                }
            }
            while running.join_next().await.is_some() {}
        });
        let dispatch = async {
            let mut streamed_anything = false;
            let mut pending = Vec::new();
            let mut dispatched = HashSet::new();
            let mut item_to_call: HashMap<String, String> = HashMap::new();

            while let Some(ev) = wrx.recv().await {
                match ev {
                    WireEvent::ReasoningStarted { item_id } => {
                        let _ = events_tx.send(AgentEvent::ReasoningStarted { item_id });
                    }
                    WireEvent::ReasoningDone { item_id } => {
                        let _ = events_tx.send(AgentEvent::ReasoningDone { item_id });
                    }
                    WireEvent::ReasoningSummaryDelta { item_id, delta } => {
                        streamed_anything = true;
                        let _ =
                            events_tx.send(AgentEvent::ReasoningSummaryDelta { item_id, delta });
                    }
                    WireEvent::ReasoningSummaryDone { item_id, full } => {
                        let _ = events_tx.send(AgentEvent::ReasoningSummaryDone { item_id, full });
                    }
                    WireEvent::TextDelta { phase, delta, .. } => {
                        streamed_anything = true;
                        let _ = events_tx.send(AgentEvent::TextDelta { phase, delta });
                    }
                    WireEvent::TextDone { phase, full, .. } => {
                        let _ = events_tx.send(AgentEvent::TextDone { phase, full });
                    }
                    WireEvent::ToolCallStarted {
                        id, call_id, name, ..
                    } => {
                        streamed_anything = true;
                        item_to_call.insert(id, call_id.clone());
                        let _ = events_tx.send(AgentEvent::ToolCallStarted { call_id, name });
                    }
                    WireEvent::ToolCallArgsDelta { item_id, delta } => {
                        let call_id = item_to_call.get(&item_id).cloned().unwrap_or(item_id);
                        let _ = events_tx.send(AgentEvent::ToolInputDelta { call_id, delta });
                    }
                    WireEvent::ToolCallReady(tc) => {
                        streamed_anything = true;
                        if dispatched.insert(tc.call_id.clone()) {
                            pending.push(schedule(&seq_tx, tc));
                        }
                    }
                    WireEvent::Completed { .. } => {}
                }
            }
            (pending, dispatched, streamed_anything)
        };

        let (out, (mut pending, mut dispatched, streamed_anything)) =
            tokio::join!(stream, dispatch);

        let out = match out {
            Ok(o) => o,
            Err(e) => {
                drop(seq_tx);
                // The response is lost, but tools may already have run: wait for them and tell
                // the model what happened so history matches reality.
                if !pending.is_empty() {
                    let mut lines = Vec::new();
                    for p in pending {
                        let r =
                            p.rx.await
                                .unwrap_or_else(|_| ToolResult::error("tool task failed"));
                        lines.push(format!(
                            "- {}({}) -> {}",
                            p.name,
                            truncate_one_line(&p.arguments, 120),
                            truncate_one_line(&r.output, 200)
                        ));
                    }
                    let _ = worker.await;
                    self.push(HistoryItem::notice(
                        UserSource::Recovery,
                        format!(
                            "[The previous response failed mid-stream ({}). These tool calls had already run:\n{}]",
                            truncate_one_line(&format!("{e:#}"), 200),
                            lines.join("\n")
                        ),
                    ))
                    .await;
                }
                return (Err(e), streamed_anything);
            }
        };

        // Any tool call in the final items that never got a ready event (e.g. backfilled from
        // response.completed) still has to run, unless the turn was cancelled.
        for item in &out.items {
            if let HistoryItem::ToolCall {
                id,
                call_id,
                name,
                is_custom,
                arguments,
            } = item
            {
                if !dispatched.insert(call_id.clone()) {
                    continue;
                }
                let tc = WireToolCall {
                    id: id.clone(),
                    call_id: call_id.clone(),
                    name: name.clone(),
                    is_custom: *is_custom,
                    arguments: arguments.clone(),
                };
                if out.cancelled {
                    let (tx, rx) = oneshot::channel();
                    let _ = tx.send(ToolResult::error("not run: the user interrupted this turn"));
                    pending.push(PendingCall::new(&tc, rx));
                } else {
                    pending.push(schedule(&seq_tx, tc));
                }
            }
        }
        drop(seq_tx);

        let mut results = Vec::new();
        for p in pending {
            let r = if out.cancelled {
                match tokio::time::timeout(Duration::from_secs(5), p.rx).await {
                    Ok(Ok(r)) => r,
                    _ => ToolResult::error("interrupted by user"),
                }
            } else {
                p.rx.await
                    .unwrap_or_else(|_| ToolResult::error("tool task failed"))
            };
            results.push((p.call_id, p.is_custom, r));
        }
        if !out.cancelled {
            let _ = worker.await;
        }
        (Ok((out, results)), streamed_anything)
    }

    /// Automatic compaction, checked before every request (`idle == false`) and after a turn.
    /// Never fails the turn: if compaction is impossible, the ceiling check decides.
    async fn maybe_compact(&mut self, idle: bool) {
        let Some(at) = self.compact_at() else { return };
        // Collect a finished background summary; drop one made for a replaced history.
        if let Some(Compactor::Running { task, .. }) = &self.compactor
            && task.is_finished()
        {
            let Some(Compactor::Running { epoch, covered, task }) = self.compactor.take() else {
                unreachable!()
            };
            match task.await {
                Ok(Ok(item)) => self.compactor = Some(Compactor::Ready { epoch, covered, item }),
                Ok(Err(e)) => tracing::warn!("background compaction failed: {e:#}"),
                Err(e) => tracing::warn!("background compaction panicked: {e}"),
            }
        }
        if self.compactor.as_ref().is_some_and(|c| c.epoch() != self.epoch) {
            if let Some(Compactor::Running { task, .. }) = self.compactor.take() {
                task.abort();
            }
        }

        let estimate = self.estimated_next_input();
        let swap_at = if idle { at.idle_swap } else { at.swap };
        let ready_now = matches!(self.compactor, Some(Compactor::Ready { .. }));
        // Swap immediately once a background summary is ready (keeps the carried tail tiny and
        // avoids paying high input tokens while sitting on a finished summary), or force-swap
        // when crossing `swap_at`.
        let should_swap =
            self.compactions_this_turn < 3 && (estimate >= swap_at || (ready_now && estimate >= at.start));
        if should_swap {
            if idle && !matches!(self.compactor, Some(Compactor::Ready { .. })) {
                // Never make an idle user wait; just make sure a summary is on its way.
                if self.compactor.is_none() {
                    self.start_background_compaction();
                }
                return;
            }
            let waited = Instant::now();
            let ready = match self.compactor.take() {
                Some(Compactor::Ready { covered, item, .. }) => Some((covered, item)),
                Some(Compactor::Running { covered, task, .. }) => {
                    self.emit(AgentEvent::CompactionStarted { background: false });
                    match task.await {
                        Ok(Ok(item)) => Some((covered, item)),
                        _ => None,
                    }
                }
                None => None,
            };
            let ready = match ready {
                Some(r) => Some(r),
                None => {
                    self.emit(AgentEvent::CompactionStarted { background: false });
                    let covered = self.history.len();
                    match compact_history(self.model.fork(), self.build_config(), self.history.clone()).await {
                        Ok(item) => Some((covered, item)),
                        Err(e) => {
                            tracing::warn!("compaction failed: {e:#}");
                            None
                        }
                    }
                }
            };
            if let Some((covered, item)) = ready {
                let waited_ms = waited.elapsed().as_millis() as u64;
                match self.roll_over(CompactionRollover { item, covered, waited_ms }).await {
                    Ok(()) => self.compactions_this_turn += 1,
                    Err(e) => tracing::warn!("could not switch to the compacted context: {e:#}"),
                }
            }
        } else if estimate >= at.start {
            let stale_tail = match &self.compactor {
                None => true,
                Some(Compactor::Ready { covered, .. }) => {
                    let tail: u64 = self.history[(*covered).min(self.history.len())..]
                        .iter()
                        .map(approx_tokens)
                        .sum();
                    tail > at.refresh_tail
                }
                Some(Compactor::Running { .. }) => false,
            };
            if stale_tail {
                self.start_background_compaction();
            }
        }
    }

    /// Summarize the history as it stands, on a forked client, while the model keeps working.
    /// Only called between requests, so the snapshot never splits a call from its output.
    fn start_background_compaction(&mut self) {
        let model = self.model.fork();
        let cfg = self.build_config();
        let snapshot = self.history.clone();
        self.compactor = Some(Compactor::Running {
            epoch: self.epoch,
            covered: snapshot.len(),
            task: tokio::spawn(compact_history(model, cfg, snapshot)),
        });
        self.emit(AgentEvent::CompactionStarted { background: true });
    }

    /// Replace the history with a compacted context in a new session file: the summary item,
    /// verbatim user words across the session chain, and everything after the snapshot.
    async fn roll_over(&mut self, how: CompactionRollover) -> Result<()> {
        const MAX_CARRIED_USER_WORDS: usize = 24;
        let tokens_before = self.estimated_next_input();
        let (prev_transcript, prev_conversation, all_user_words, prev_origin) = {
            let s = self.session.lock().await;
            (
                s.transcript_path.clone(),
                s.conversation_path.clone(),
                s.user_words(),
                s.origin(),
            )
        };
        // The chain's first request: carried from the last rollover, or this context's first.
        let origin = prev_origin.or_else(|| all_user_words.first().cloned());
        let tail: Vec<HistoryItem> = self.history[how.covered.min(self.history.len())..]
            .iter()
            .filter(|i| !matches!(i, HistoryItem::Reasoning { .. }))
            .cloned()
            .collect();
        // Messages already in the verbatim tail need not be repeated in the facts.
        let mut recent = all_user_words.clone();
        recent.retain(|w| {
            !tail.iter().any(|i| matches!(i, HistoryItem::User { text, .. } if *text == w.text))
        });
        let mut live = self.broker.running_job_lines().await;
        for a in self.shared.agents.lock().unwrap().values() {
            let state = if a.active.load(Ordering::SeqCst) { "working" } else { "idle" };
            live.push(format!("subagent {} · {state}", a.name));
        }
        let git = git_status_short(&self.cwd);

        let new_session = SessionStore::open(
            &self.home,
            None,
            &self.cwd,
            &self.shared.model.lock().unwrap().slug.clone(),
            self.parent.as_ref(),
        )?;
        let writer = new_session.claim_writer()?;
        let _ = new_session.note_previous_conversation(&prev_conversation);
        if let Some(o) = &origin {
            new_session.set_origin(o)?;
        }
        // Carry a bounded rolling record of actual human utterances across successive compactions
        // so later compactions keep the user's real objective even when message 1 wasn't the task.
        let mut carried: Vec<UserWords> = all_user_words
            .into_iter()
            .filter(|w| origin.as_ref().is_none_or(|o| o.text != w.text))
            .collect();
        if carried.len() > MAX_CARRIED_USER_WORDS {
            carried.drain(..carried.len() - MAX_CARRIED_USER_WORDS);
        }
        for w in &carried {
            let _ = new_session.record_user_words(w);
        }
        let facts = handoff_message(&HandoffFacts {
            header: COMPACTION_HEADER,
            origin: origin.as_ref(),
            note: None,
            note_by_model: false,
            recent: &recent,
            live: &live,
            git_status: git.as_deref(),
            prev_conversation: &prev_conversation,
            prev_transcript: &prev_transcript,
            overflow_dir: &new_session.session_dir.join("handoff"),
        });
        let new_id = new_session.session_id.clone();
        self._writer = writer;
        *self.session.lock().await = new_session;
        *self.shared.session_id.lock().unwrap() = new_id.clone();
        self.prompt_cache_key = None;
        self.last_usage = TokenUsage::default();
        self.sent_len = 0;
        self.past_ceiling = PastCeiling::No;
        self.epoch += 1;
        if let Some(Compactor::Running { task, .. }) = self.compactor.take() {
            task.abort();
        }

        self.history.clear();
        for item in base_history(
            &self.cwd,
            &self.home,
            &self.mcp,
            self.depth == 0,
            self.trust_workspace,
        )
        .await
        {
            self.push(item).await;
        }
        // The same work continues: JS state stays, so the verbatim tail still holds.
        self.push(how.item).await;
        self.push(HistoryItem::notice(UserSource::Context, facts)).await;
        for i in tail {
            self.push(i).await;
        }
        self.emit(AgentEvent::Compacted {
            new_session_id: new_id,
            prev_transcript_path: prev_transcript.display().to_string(),
            waited_ms: how.waited_ms,
            tokens_before,
        });
        Ok(())
    }
}

async fn base_history(
    cwd: &std::path::Path,
    home: &std::path::Path,
    mcp: &McpManager,
    company: bool,
    trust_workspace: bool,
) -> Vec<HistoryItem> {
    let workspace = discover_workspace_filtered(cwd, trust_workspace);
    let manifest = mcp.compact_manifest().await;
    let system_override = std::fs::read_to_string(home.join("system.md")).ok();
    let prompt =
        profile::developer_prompt(cwd, &workspace, &manifest, system_override.as_deref(), company);
    vec![HistoryItem::Developer { text: prompt }]
}

/// Rough token count for an item not yet sent: ~4 characters a token, images and audio at
/// conservative flat rates.
fn approx_tokens(item: &HistoryItem) -> u64 {
    let chars = match item {
        HistoryItem::Developer { text } => text.len(),
        HistoryItem::AdditionalTools { tools } => serde_json::to_string(tools).map_or(0, |s| s.len()),
        HistoryItem::User { text, images, audio, .. } => {
            text.len() + images.len() * 6_000 + audio.iter().map(|a| a.duration_ms as usize).sum::<usize>() / 10
        }
        HistoryItem::Reasoning { encrypted_content, summary, .. } => {
            encrypted_content.as_ref().map_or(0, |e| e.len() / 2) + summary.iter().map(String::len).sum::<usize>()
        }
        HistoryItem::AssistantMessage { text, .. } => text.len(),
        HistoryItem::ToolCall { arguments, .. } => arguments.len() + 40,
        HistoryItem::ToolOutput { output, images, .. } => output.len() + images.len() * 6_000,
        // Opaque; replayed compactions bill far fewer tokens than their base64 length.
        HistoryItem::Compaction { encrypted_content, .. } => encrypted_content.len() / 8,
        HistoryItem::CompactionTrigger => 0,
    };
    (chars / 4) as u64
}

pub fn job_notification_text(jobs: &[JobNotification]) -> String {
    let mut out = String::new();
    for j in jobs {
        let status = match j.exit_code {
            Some(c) => format!("exited {c}"),
            None => "was killed".to_string(),
        };
        out.push_str(&format!(
            "[Background job {} ({}) {} after {:.1}s. Full log: {}]\n{}\n",
            j.job_id,
            truncate_one_line(&j.command, 100),
            status,
            j.duration_ms as f64 / 1000.0,
            j.log_path,
            j.tail.trim_end()
        ));
    }
    out.trim_end().to_string()
}

/// Before `UserSource`, a wakeup was just text. Match the entire generated first
/// header, including the matching log name, not a user mentioning a background job.
/// The rest can be arbitrary output, more jobs, or batched subagent mail.
pub fn is_legacy_job_notification(text: &str) -> bool {
    static HEADER: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"^\[Background job (job_[0-9]+) \(.*\) (?:exited -?[0-9]+|was killed) ",
            r"after [0-9]+\.[0-9]s\. Full log: .*/(job_[0-9]+)\.log\]$",
        ))
        .unwrap()
    });
    text.starts_with("[Background job ")
        && HEADER.captures(text.lines().next().unwrap_or_default()).is_some_and(|m| m[1] == m[2])
}

fn is_retryable(e: &anyhow::Error) -> bool {
    let s = format!("{e:#}").to_ascii_lowercase();
    let fatal = [
        "not logged in",
        "expired",
        "401",
        "403",
        "invalid_request",
        "context_length",
        "context window",
        "prefix_mismatch",
        "unsupported",
    ];
    !fatal.iter().any(|f| s.contains(f))
}

// ---------------------------------------------------------------------------------------------
// Tool execution

#[derive(Debug, Clone)]
pub struct ToolResult {
    pub output: String,
    pub images: Vec<ImageAttachment>,
    pub ok: bool,
}

impl ToolResult {
    fn ok(output: String) -> Self {
        Self {
            output,
            images: Vec::new(),
            ok: true,
        }
    }
    fn error(msg: impl Into<String>) -> Self {
        Self {
            output: format!("Error: {}", msg.into()),
            images: Vec::new(),
            ok: false,
        }
    }
}

struct PendingCall {
    call_id: String,
    is_custom: bool,
    name: String,
    arguments: String,
    rx: oneshot::Receiver<ToolResult>,
}

impl PendingCall {
    fn new(tc: &WireToolCall, rx: oneshot::Receiver<ToolResult>) -> Self {
        Self {
            call_id: tc.call_id.clone(),
            is_custom: tc.is_custom,
            name: tc.name.clone(),
            arguments: tc.arguments.clone(),
            rx,
        }
    }
}

fn schedule(
    seq_tx: &mpsc::UnboundedSender<(WireToolCall, oneshot::Sender<ToolResult>)>,
    tc: WireToolCall,
) -> PendingCall {
    let (tx, rx) = oneshot::channel();
    let pc = PendingCall::new(&tc, rx);
    let _ = seq_tx.send((tc, tx));
    pc
}

#[derive(Clone)]
struct ToolExec {
    broker: Arc<ToolBroker>,
    repl: Arc<CodeRepl>,
    cancel: watch::Receiver<bool>,
    generation: u64,
}

impl ToolExec {
    async fn run(&self, tc: WireToolCall) -> ToolResult {
        crate::broker::CALL_ID
            .scope(tc.call_id.clone(), self.run_call(tc))
            .await
    }

    async fn run_call(&self, tc: WireToolCall) -> ToolResult {
        // Never start a queued call after the user interrupted.
        if *self.cancel.borrow() || self.broker.cancel_gen() != self.generation {
            return ToolResult::error("not run: the user interrupted this turn");
        }
        let mut r = match tc.name.as_str() {
            "read" => self.read(&tc).await,
            "bash" => self.bash(&tc).await,
            "edit" => self.edit(&tc).await,
            "agent" => self.agent(&tc).await,
            "mcp" => self.mcp(&tc).await,
            "message" => self.message(&tc).await,
            "ask" => self.ask(&tc).await,
            "loop" => self.loop_tool(&tc).await,
            "code" => self.code(&tc).await,
            other => ToolResult::error(format!(
                "unknown tool '{other}'. Available tools: read, bash, edit, agent, message, ask, loop, mcp, code."
            )),
        };
        if r.output.len() > profile::TOOL_OUTPUT_MAX_BYTES {
            let path = self
                .broker
                .session
                .lock()
                .await
                .save_log(&tc.name, &r.output);
            r.output = format!(
                "{}\n[output clipped from {} bytes; full output: {}]",
                head_tail_clip(&r.output, profile::TOOL_OUTPUT_MAX_BYTES),
                r.output.len(),
                path.display()
            );
        }
        r
    }

    async fn read(&self, tc: &WireToolCall) -> ToolResult {
        let args = match parse_args(&tc.arguments) {
            Ok(a) => a,
            Err(e) => return ToolResult::error(e),
        };
        let Some(path) = args.get("path").and_then(Value::as_str) else {
            return ToolResult::error("read needs a `path`");
        };
        let start = args
            .get("start_line")
            .and_then(Value::as_u64)
            .map(|n| n as usize);
        let end = args
            .get("end_line")
            .and_then(Value::as_u64)
            .map(|n| n as usize);
        match self
            .broker
            .read_file(path, start, end, false, false, false)
            .await
        {
            Ok(rr) => ToolResult {
                output: rr.text,
                images: rr.image.into_iter().collect(),
                ok: true,
            },
            Err(e) => ToolResult::error(format!("{e:#}")),
        }
    }

    async fn bash(&self, tc: &WireToolCall) -> ToolResult {
        let args = match parse_args(&tc.arguments) {
            Ok(a) => a,
            Err(e) => return ToolResult::error(e),
        };
        let Some(command) = args.get("command").and_then(Value::as_str) else {
            return ToolResult::error("bash needs a `command`");
        };
        let timeout = args.get("timeout_ms").and_then(Value::as_u64);
        let cwd = args.get("cwd").and_then(Value::as_str);
        let stdin_pipe = args.get("stdin").and_then(Value::as_bool).unwrap_or(false);
        let description = args.get("description").and_then(Value::as_str);
        match self
            .broker
            .bash_run(command, cwd, timeout, stdin_pipe, false, description)
            .await
        {
            Ok(r) => {
                let body = clip_shell_output(&r.stdout, &r.stderr, profile::BASH_OUTPUT_MAX_BYTES);
                let clipped = r.stdout.len() + r.stderr.len() > profile::BASH_OUTPUT_MAX_BYTES;
                let mut out = match (&r.job_id, r.exit) {
                    (Some(job), _) => format!(
                        "Still running after {:.1}s, so it continues in the background as {job}. Its result will arrive when it exits (waking you even if your turn has ended).\n",
                        r.duration_ms as f64 / 1000.0
                    ),
                    (None, Some(code)) => {
                        format!("exit {code} · {:.1}s\n", r.duration_ms as f64 / 1000.0)
                    }
                    (None, None) => format!(
                        "killed by a signal · {:.1}s\n",
                        r.duration_ms as f64 / 1000.0
                    ),
                };
                out.push_str(if body.is_empty() {
                    "(no output)"
                } else {
                    &body
                });
                if clipped {
                    out.push_str(&format!("\n[full output: {}]", r.log));
                }
                ToolResult {
                    output: out,
                    images: Vec::new(),
                    ok: r.exit.map(|c| c == 0).unwrap_or(r.job_id.is_some()),
                }
            }
            Err(e) => ToolResult::error(format!("{e:#}")),
        }
    }

    async fn edit(&self, tc: &WireToolCall) -> ToolResult {
        // Freeform patch text; accept a JSON {"patch": ...} wrapper too.
        let patch = match serde_json::from_str::<Value>(&tc.arguments) {
            Ok(v) if v.get("patch").and_then(Value::as_str).is_some() => {
                v["patch"].as_str().unwrap().to_string()
            }
            _ => tc.arguments.clone(),
        };
        match self.broker.edit_patch(&patch, false).await {
            Ok(deltas) => ToolResult::ok(crate::patch::render_receipt(&deltas)),
            Err(e) => ToolResult::error(format!("{e:#}")),
        }
    }

    async fn agent(&self, tc: &WireToolCall) -> ToolResult {
        let args = match parse_args(&tc.arguments) {
            Ok(a) => a,
            Err(e) => return ToolResult::error(e),
        };
        let Some(prompt) = args.get("prompt").and_then(Value::as_str) else {
            return ToolResult::error("agent needs a `prompt`");
        };
        let fork = args.get("fork").and_then(Value::as_bool);
        let background = args.get("background").and_then(Value::as_bool).unwrap_or(false);
        match self
            .broker
            .run_subagent(prompt.to_string(), fork, None, background, false)
            .await
        {
            Ok(r) if background => ToolResult::ok(format!(
                "Started {} in the background. Its report arrives when it finishes. Transcript: {}",
                r.name,
                r.transcript.display()
            )),
            Ok(r) => ToolResult::ok(format!(
                "{}\n\n[{} · subagent transcript: {}]",
                r.text,
                r.name,
                r.transcript.display()
            )),
            Err(e) => ToolResult::error(format!("{e:#}")),
        }
    }

    async fn message(&self, tc: &WireToolCall) -> ToolResult {
        let args = match parse_args(&tc.arguments) {
            Ok(a) => a,
            Err(e) => return ToolResult::error(e),
        };
        let (Some(to), Some(text)) = (
            args.get("to").and_then(Value::as_str),
            args.get("text").and_then(Value::as_str),
        ) else {
            return ToolResult::error("message needs `to` and `text`");
        };
        match self.broker.send_message(to, text.to_string(), false).await {
            Ok(note) => ToolResult::ok(note),
            Err(e) => ToolResult::error(format!("{e:#}")),
        }
    }

    async fn ask(&self, tc: &WireToolCall) -> ToolResult {
        let args = match parse_args(&tc.arguments) {
            Ok(a) => a,
            Err(e) => return ToolResult::error(e),
        };
        let questions = match parse_questions_value(&args) {
            Ok(q) => q,
            Err(e) => return ToolResult::error(format!("{e:#}")),
        };
        match self.broker.ask_user(questions).await {
            Ok(id) => ToolResult::ok(format!(
                "Question sent to the user ({id}). Their answer will arrive when they respond."
            )),
            Err(e) => ToolResult::error(format!("{e:#}")),
        }
    }

    async fn loop_tool(&self, tc: &WireToolCall) -> ToolResult {
        let args = match parse_args(&tc.arguments) {
            Ok(a) => a,
            Err(e) => return ToolResult::error(e),
        };
        let req = LoopRequest {
            action: args
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            interval: args
                .get("interval")
                .and_then(Value::as_str)
                .map(str::to_owned),
            prompt: args
                .get("prompt")
                .and_then(Value::as_str)
                .map(str::to_owned),
            max_runs: args.get("max_runs").and_then(Value::as_u64),
            id: args.get("id").and_then(Value::as_str).map(str::to_owned),
        };
        match self.broker.loop_control(req).await {
            Ok(v) => ToolResult::ok(
                serde_json::to_string_pretty(&v).unwrap_or_else(|_| v.to_string()),
            ),
            Err(e) => ToolResult::error(format!("{e:#}")),
        }
    }

    async fn mcp(&self, tc: &WireToolCall) -> ToolResult {
        let args = match parse_args(&tc.arguments) {
            Ok(a) => a,
            Err(e) => return ToolResult::error(e),
        };
        let Some(server) = args.get("server").and_then(Value::as_str) else {
            return ToolResult::error("mcp needs a `server`");
        };
        let describe = args.get("describe").and_then(Value::as_bool).unwrap_or(false);
        let Some(tool) = args.get("tool").and_then(Value::as_str) else {
            return match self.broker.mcp.describe_server(server).await {
                Ok(text) => ToolResult::ok(text),
                Err(e) => ToolResult::error(format!("{e:#}")),
            };
        };
        if describe {
            return match self.broker.mcp.describe_tool(server, tool).await {
                Ok(text) => ToolResult::ok(text),
                Err(e) => ToolResult::error(format!("{e:#}")),
            };
        }
        let arguments = args.get("arguments").cloned().unwrap_or_else(|| serde_json::json!({}));
        match self.broker.mcp_call(server, tool, arguments, false).await {
            Ok((out, images)) => {
                // Preserve multi-block / structuredContent envelopes without concatenating JSON + notices.
                let output = if out.structured_content.is_some() || out.content.len() > 1 {
                    let mut env = serde_json::json!({
                        "content": out.content,
                        "isError": out.is_error,
                    });
                    if let Some(sc) = &out.structured_content {
                        env["structuredContent"] = sc.clone();
                    }
                    serde_json::to_string_pretty(&env).unwrap_or(out.text)
                } else {
                    out.text
                };
                ToolResult {
                    output,
                    images,
                    ok: !out.is_error,
                }
            }
            Err(e) => ToolResult::error(format!("{e:#}")),
        }
    }

    async fn code(&self, tc: &WireToolCall) -> ToolResult {
        // Freeform JS; accept a JSON {"code": ...} wrapper too.
        let code = match serde_json::from_str::<Value>(&tc.arguments) {
            Ok(v) if v.get("code").and_then(Value::as_str).is_some() => {
                v["code"].as_str().unwrap().to_string()
            }
            _ => tc.arguments.clone(),
        };
        match self.repl.eval_at(code, self.generation).await {
            Ok(o) => ToolResult {
                output: o.output,
                images: o.images,
                ok: o.ok,
            },
            Err(e) => ToolResult::error(format!("{e:#}")),
        }
    }
}

fn parse_args(raw: &str) -> std::result::Result<Value, String> {
    if raw.trim().is_empty() {
        return Ok(Value::Object(Default::default()));
    }
    serde_json::from_str(raw).map_err(|e| {
        format!(
            "arguments are not valid JSON ({e}): {}",
            truncate_one_line(raw, 200)
        )
    })
}

// ---------------------------------------------------------------------------------------------
// Subagents and wait

struct Hooks {
    shared: Weak<Shared>,
    model: Arc<dyn ModelClient>,
    cwd: PathBuf,
    home: PathBuf,
    mcp: Arc<McpManager>,
    http: reqwest::Client,
    depth: u32,
    self_name: String,
    events_tx: mpsc::UnboundedSender<AgentEvent>,
    job_tx: mpsc::UnboundedSender<JobNotification>,
    job_table: Arc<JobTable>,
    parent_channel: Option<ParentChannel>,
    fence: Arc<std::sync::Mutex<FenceMode>>,
    trust_workspace: bool,
}

#[async_trait::async_trait]
impl EngineHooks for Hooks {
    async fn run_subagent(&self, req: SubagentRequest<'_>) -> Result<SubagentReport> {
        let SubagentRequest {
            prompt,
            fork,
            effort,
            background,
            activity_id,
            cancelled,
            ..
        } = req;
        if self.depth >= profile::MAX_SUBAGENT_DEPTH {
            bail!(
                "subagents can only be nested {} levels deep",
                profile::MAX_SUBAGENT_DEPTH
            );
        }
        let shared = self
            .shared
            .upgrade()
            .ok_or_else(|| anyhow!("parent engine is gone"))?;
        let settings = *shared.settings.lock().unwrap();
        let fork = fork.unwrap_or(true);

        let mut opts = EngineOptions::new(self.cwd.clone(), self.model.fork());
        opts.home = self.home.clone();
        opts.effort = effort
            .as_deref()
            .and_then(ReasoningEffort::from_str_loose)
            .unwrap_or(settings.effort);
        opts.summary_mode = ReasoningSummaryMode::Off;
        opts.fast = settings.fast;
        opts.model_info = shared.model.lock().unwrap().clone();
        opts.tool_mode = settings.tool_mode;
        opts.mcp = Some(self.mcp.clone());
        opts.http = self.http.clone();
        opts.depth = self.depth + 1;
        opts.job_table = Some(self.job_table.clone());
        opts.fence = *self.fence.lock().unwrap();
        opts.shared_fence = Some(self.fence.clone());
        opts.trust_workspace = self.trust_workspace;
        let name = format!("agent-{}", shared.agent_seq.fetch_add(1, Ordering::SeqCst));
        // The prompt goes in verbatim; `<agent>` identity facts are appended in `Engine::new`
        // right after any inherited prefix so forked subagents keep KV prefix caching.
        let task = prompt.clone();
        if fork {
            opts.initial_history = Some(shared.history_snapshot.lock().unwrap().clone());
            // Same cache key as the parent so the shared prefix hits the warm KV cache.
            opts.prompt_cache_key = Some(shared.session_id.lock().unwrap().clone());
        }

        let parent_channel = ParentChannel {
            inbox: shared.inbox_tx.clone(),
            from: name.clone(),
            parent_name: self.self_name.clone(),
            inbox_seq: shared.inbox_seq.clone(),
            wake_notify: shared.wake_notify.clone(),
        };
        opts.parent = Some(ParentLink {
            session_id: shared.session_id.lock().unwrap().clone(),
            title: prompt.clone(),
        });
        opts.parent_channel = Some(parent_channel.clone());
        let (child, child_handle, mut events) = Engine::new(opts).await?;
        let transcript = child.transcript_path().await;
        let _ = self.events_tx.send(AgentEvent::SubagentSpawned {
            activity_id: activity_id.clone(),
            session_id: child.session_id().await,
            prompt: prompt.clone(),
            name: name.clone(),
        });
        // The child's timeline appears under the parent's activity row.
        let parent_events = self.events_tx.clone();
        let fwd_id = activity_id.clone();
        tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                let wrapped = AgentEvent::Subagent {
                    activity_id: fwd_id.clone(),
                    event: Box::new(event),
                };
                if parent_events.send(wrapped).is_err() {
                    break;
                }
            }
        });

        let (mailbox, mailbox_rx) = mpsc::unbounded_channel();
        let active = Arc::new(AtomicBool::new(true));
        let stopped = Arc::new(AtomicBool::new(false));
        shared.agents.lock().unwrap().insert(
            activity_id.clone(),
            AgentEntry {
                name: name.clone(),
                handle: child_handle.clone(),
                mailbox,
                active: active.clone(),
                stopped: stopped.clone(),
            },
        );
        let (first_tx, first_rx) = oneshot::channel();
        tokio::spawn(run_agent(AgentActor {
            child,
            name: name.clone(),
            transcript: transcript.clone(),
            first: (!background).then_some(first_tx),
            mailbox: mailbox_rx,
            active,
            stopped,
            parent_channel,
            parent_jobs: self.job_tx.clone(),
            task,
        }));
        drop(shared);

        if background {
            return Ok(SubagentReport {
                name,
                text: String::new(),
                transcript,
            });
        }
        tokio::pin!(first_rx);
        let first = tokio::select! {
            r = &mut first_rx => r,
            _ = cancelled => {
                // Let the child stop its own stream, processes and JS, and close its history.
                child_handle.cancel();
                first_rx.await
            }
        };
        first.map_err(|_| anyhow!("the subagent ended unexpectedly"))?
    }

    async fn send_message(&self, to: &str, text: String) -> Result<String> {
        if to == "parent" {
            let Some(parent) = &self.parent_channel else {
                bail!("there is no parent: this is the top-level agent");
            };
            parent
                .send(InboxItem::Message {
                    from: parent.from.clone(),
                    text,
                })
                .map_err(|_| anyhow!("the parent is gone"))?;
            return Ok("Sent to parent.".into());
        }
        let shared = self
            .shared
            .upgrade()
            .ok_or_else(|| anyhow!("engine is gone"))?;
        let agents = shared.agents.lock().unwrap();
        let Some(agent) = agents.values().find(|a| a.name == to) else {
            let mut names: Vec<_> = agents.values().map(|a| a.name.as_str()).collect();
            names.sort();
            bail!(
                "no subagent named {to:?}; yours: {}",
                if names.is_empty() { "none".into() } else { names.join(", ") }
            );
        };
        agent.deliver(format!("[message from parent]: {text}"));
        Ok(format!("Sent to {to}."))
    }

    async fn wait_for(&self, req: WaitRequest<'_>) -> Result<Value> {
        let WaitRequest {
            job,
            agent,
            timeout_ms,
            mut cancelled,
        } = req;
        let shared = self
            .shared
            .upgrade()
            .ok_or_else(|| anyhow!("engine is gone"))?;
        let start_inbox = shared.inbox_seq.load(Ordering::SeqCst);
        let start_question = shared.question_done_seq.load(Ordering::SeqCst);
        let watched_jobs: Vec<String> = self.job_table.running_job_ids().await;
        let watched_agents: Vec<String> = shared
            .agents
            .lock()
            .unwrap()
            .values()
            .filter(|a| a.active.load(Ordering::SeqCst))
            .map(|a| a.name.clone())
            .collect();
        let deadline = timeout_ms.map(|ms| tokio::time::Instant::now() + Duration::from_millis(ms));
        let job_notify = self.job_table.notify();

        loop {
            // Register waiters before checking conditions so no concurrent completion can be missed.
            let wake_fut = shared.wake_notify.notified();
            let job_fut = job_notify.notified();
            tokio::pin!(wake_fut, job_fut);
            wake_fut.as_mut().enable();
            job_fut.as_mut().enable();

            if !shared.input.lock().unwrap().steers.is_empty() {
                return Ok(json!({ "event": "steer" }));
            }

            if let Some(jid) = &job {
                match self.job_table.job_status(jid).await {
                    None => bail!("unknown job {jid}"),
                    Some((false, exit, duration_ms)) => {
                        return Ok(json!({
                            "event": "job_completed",
                            "job_id": jid,
                            "exit": exit,
                            "duration_ms": duration_ms,
                        }));
                    }
                    Some((true, _, _)) => {}
                }
            } else if let Some(aname) = &agent {
                let state = {
                    let agents = shared.agents.lock().unwrap();
                    agents
                        .values()
                        .find(|a| a.name == *aname)
                        .map(|a| a.active.load(Ordering::SeqCst))
                };
                match state {
                    None => bail!("unknown subagent {aname:?}"),
                    Some(false) => {
                        return Ok(json!({
                            "event": "agent_finished",
                            "agent": aname,
                        }));
                    }
                    Some(true) => {
                        if shared.inbox_seq.load(Ordering::SeqCst) != start_inbox {
                            return Ok(json!({
                                "event": "agent_message",
                                "agent": aname,
                            }));
                        }
                    }
                }
            } else {
                for jid in &watched_jobs {
                    if let Some((false, exit, duration_ms)) = self.job_table.job_status(jid).await {
                        return Ok(json!({
                            "event": "job_completed",
                            "job_id": jid,
                            "exit": exit,
                            "duration_ms": duration_ms,
                        }));
                    }
                }
                {
                    let agents = shared.agents.lock().unwrap();
                    for aname in &watched_agents {
                        let still_active = agents
                            .values()
                            .find(|a| a.name == *aname)
                            .is_some_and(|a| a.active.load(Ordering::SeqCst));
                        if !still_active {
                            return Ok(json!({
                                "event": "agent_finished",
                                "agent": aname,
                            }));
                        }
                    }
                }
                if shared.question_done_seq.load(Ordering::SeqCst) != start_question {
                    return Ok(json!({ "event": "question_answered" }));
                }
                if shared.inbox_seq.load(Ordering::SeqCst) != start_inbox {
                    return Ok(json!({ "event": "agent_message" }));
                }
                let has_pending_questions = !shared.pending_questions.lock().unwrap().is_empty();
                if watched_jobs.is_empty() && watched_agents.is_empty() && !has_pending_questions {
                    return Ok(json!({ "event": "idle" }));
                }
            }

            tokio::select! {
                _ = &mut cancelled => bail!("interrupted by user"),
                _ = &mut wake_fut => {}
                _ = &mut job_fut => {}
                _ = async {
                    match deadline {
                        Some(d) => tokio::time::sleep_until(d).await,
                        None => std::future::pending::<()>().await,
                    }
                } => return Ok(json!({ "event": "timeout" })),
            }
        }
    }

    async fn ask_user(&self, req: AskRequest) -> Result<String> {
        let AskRequest { questions } = req;
        let shared = self
            .shared
            .upgrade()
            .ok_or_else(|| anyhow!("engine is gone"))?;
        if self.depth > 0 {
            bail!("subagents cannot ask the user directly; report your question to the parent instead");
        }
        if !shared.has_question_ui.load(Ordering::SeqCst) {
            bail!(
                "no interactive user is attached to answer questions right now; proceed with your best judgment or ask in your final message"
            );
        }
        let seq = shared.question_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let id = format!("q_{seq}");
        let (tx, rx) = oneshot::channel();
        let asked_questions: Vec<QuestionSpec> = questions.clone();
        shared
            .pending_questions
            .lock()
            .unwrap()
            .insert(id.clone(), PendingQuestion { tx });
        let _ = self.events_tx.send(AgentEvent::QuestionRequested {
            id: id.clone(),
            questions,
        });

        let weak_shared = Arc::downgrade(&shared);
        let events_tx = self.events_tx.clone();
        let timeout = shared.question_timeout;
        let watch_id = id.clone();
        tokio::spawn(async move {
            let fallback_answers = || {
                asked_questions
                    .iter()
                    .map(|q| QuestionAnswer {
                        question: q.question.clone(),
                        header: q.header.clone(),
                        selected: Vec::new(),
                        other: None,
                    })
                    .collect::<Vec<_>>()
            };

            let outcome: Option<QuestionResponse> = tokio::select! {
                res = rx => match res {
                    Ok(mut resp) => {
                        if resp.answers.is_empty() {
                            resp.answers = fallback_answers();
                        }
                        Some(resp)
                    }
                    // Dropped by `handle.cancel()` or engine shutdown: close UI without waking.
                    Err(_) => {
                        let _ = events_tx.send(AgentEvent::QuestionAnswered {
                            id: watch_id.clone(),
                            response: QuestionResponse {
                                answers: fallback_answers(),
                                cancelled: true,
                                timed_out: false,
                            },
                        });
                        None
                    }
                },
                _ = tokio::time::sleep(timeout) => {
                    let Some(shared) = weak_shared.upgrade() else { return };
                    let removed = shared.pending_questions.lock().unwrap().remove(&watch_id);
                    if removed.is_some() {
                        Some(QuestionResponse {
                            answers: fallback_answers(),
                            cancelled: true,
                            timed_out: true,
                        })
                    } else {
                        None
                    }
                }
            };

            let Some(response) = outcome else { return };
            let _ = events_tx.send(AgentEvent::QuestionAnswered {
                id: watch_id.clone(),
                response: response.clone(),
            });
            if let Some(shared) = weak_shared.upgrade() {
                let _ = shared.inbox_tx.send(InboxItem::Question {
                    id: watch_id,
                    response,
                });
                shared.inbox_seq.fetch_add(1, Ordering::SeqCst);
                shared.question_done_seq.fetch_add(1, Ordering::SeqCst);
                shared.wake_notify.notify_waiters();
            }
        });

        Ok(id)
    }

    async fn loop_control(&self, req: LoopRequest) -> Result<Value> {
        let shared = self
            .shared
            .upgrade()
            .ok_or_else(|| anyhow!("engine is gone"))?;
        if self.depth > 0 {
            bail!("loops belong to the main thread; ask the parent to schedule recurring wakeups");
        }
        let action = req.action.trim().to_ascii_lowercase();
        let action = if action.is_empty() {
            if req.interval.is_some() || req.prompt.is_some() {
                "add"
            } else if req.id.is_some() {
                "cancel"
            } else {
                "list"
            }
        } else {
            action.as_str()
        };
        match action {
            "add" => {
                let raw_interval = req
                    .interval
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| anyhow!("loop add needs an `interval` (e.g. 5m, 1h, 1h20m)"))?;
                let interval = parse_interval(raw_interval)?;
                let prompt = req
                    .prompt
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| anyhow!("loop add needs a `prompt`"))?
                    .to_owned();
                let snap = shared.loops.add(interval, prompt, req.max_runs);
                let _ = self.events_tx.send(AgentEvent::LoopsUpdated {
                    loops: shared.loops.list(),
                });
                Ok(json!({
                    "id": snap.id,
                    "every": format_interval(snap.interval_secs),
                    "interval_secs": snap.interval_secs,
                    "prompt": snap.prompt,
                    "remaining": snap.remaining,
                }))
            }
            "list" => {
                let list: Vec<Value> = shared
                    .loops
                    .list()
                    .into_iter()
                    .map(|l| {
                        json!({
                            "id": l.id,
                            "every": format_interval(l.interval_secs),
                            "next_in_secs": l.secs_until_next(),
                            "fired": l.fired,
                            "remaining": l.remaining,
                            "prompt": l.prompt,
                        })
                    })
                    .collect();
                Ok(json!(list))
            }
            "cancel" | "stop" | "remove" => {
                let removed = shared.loops.cancel(req.id.as_deref());
                let _ = self.events_tx.send(AgentEvent::LoopsUpdated {
                    loops: shared.loops.list(),
                });
                Ok(json!({
                    "cancelled": removed,
                    "active": shared.loops.list().len(),
                }))
            }
            other => bail!("unknown loop action {other:?} (expected add, list, or cancel)"),
        }
    }
}

struct AgentActor {
    child: Engine,
    name: String,
    transcript: PathBuf,
    /// A foreground `agent` call waiting for the first report; later reports go to the inbox.
    first: Option<oneshot::Sender<Result<SubagentReport>>>,
    mailbox: mpsc::UnboundedReceiver<String>,
    active: Arc<AtomicBool>,
    stopped: Arc<AtomicBool>,
    parent_channel: ParentChannel,
    parent_jobs: mpsc::UnboundedSender<JobNotification>,
    task: String,
}

/// A subagent's life: run a turn, report, then idle until a message or one of its own jobs
/// or subagents wakes it. It ends when the parent closes it or goes away. The subagent decides
/// when a turn is done (by answering); the parent or the user decides when it's done for good.
async fn run_agent(mut a: AgentActor) {
    let mut input = Some(a.task.clone());
    loop {
        if let Some(text) = input.take() {
            a.active.store(true, Ordering::SeqCst);
            let result = a.child.run_turn(&text, Vec::new()).await;
            let stopped = a.stopped.swap(false, Ordering::SeqCst);
            let outcome = match result {
                Ok(r) if r.cancelled && stopped => Err(anyhow!("the user stopped this subagent")),
                Ok(r) if r.cancelled => Err(anyhow!("interrupted by user")),
                Ok(r) if r.context_full => Err(anyhow!(
                    "its context is full ({}k of {}k tokens); it stopped before its next request",
                    a.child.estimated_next_input() / 1000,
                    a.child.ceiling() / 1000
                )),
                Ok(r) if r.final_text.trim().is_empty() => {
                    Ok("(the subagent finished without a final message)".to_string())
                }
                Ok(r) => Ok(r.final_text),
                Err(e) => Err(e),
            };
            match a.first.take() {
                Some(tx) => {
                    a.active.store(false, Ordering::SeqCst);
                    a.parent_channel.wake_notify.notify_waiters();
                    let _ = tx.send(outcome.map(|text| SubagentReport {
                        name: a.name.clone(),
                        text,
                        transcript: a.transcript.clone(),
                    }));
                }
                None => {
                    let item = match outcome {
                        Ok(text) => InboxItem::Finished {
                            from: a.name.clone(),
                            text,
                            transcript: a.transcript.clone(),
                        },
                        Err(e) => InboxItem::Failed {
                            from: a.name.clone(),
                            error: format!("{e:#}"),
                        },
                    };
                    a.active.store(false, Ordering::SeqCst);
                    let _ = a.parent_channel.send(item);
                }
            }
        }
        tokio::select! {
            msg = a.mailbox.recv() => match msg {
                Some(first) => {
                    // Several messages while idle become one turn.
                    let mut text = first;
                    while let Ok(more) = a.mailbox.try_recv() {
                        text.push_str("\n\n");
                        text.push_str(&more);
                    }
                    input = Some(text);
                }
                None => break,
            },
            wake = a.child.next_wakeup() => {
                a.child.next_turn_is_wake = true;
                input = Some(wake.text());
            }
        }
    }
    a.active.store(false, Ordering::SeqCst);
    a.parent_channel.wake_notify.notify_waiters();
    // Closed: anything still running in the background now reports to the parent.
    a.child.hand_over_jobs(&a.parent_jobs).await;
}
