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
mod agents;
mod compact;
mod handle;
mod hooks;
mod turn;

pub use handle::{BtwEvent, EngineHandle};
pub(crate) use hooks::EngineCtx;
pub use turn::ToolResult;

use agents::AgentEntry;
use crate::broker::{JobNotification, JobTable, ToolBroker, truncate_one_line};
use crate::loops::{LoopFired, LoopTable};
use crate::profile;
use crate::repl::CodeRepl;
use crate::runs::RunStore;
use crate::security::FenceMode;
use crate::session::{ParentLink, SessionStore};
use crate::types::{
    AgentEvent, AudioAttachment, HistoryItem, ImageAttachment, QuestionResponse, ReasoningEffort,
    ReasoningSummaryMode, TokenUsage, UserSource,
};
use crate::wire::{ModelClient, RequestConfig};
use crate::workspace::discover_workspace_filtered;
use anyhow::Result;
use chicken_mcp::{McpManager, discover_mcp_configs_with_warnings};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, Notify, mpsc, oneshot, watch};

const MODEL_RETRIES: u32 = 3;

/// Snapshot of a subagent re-attached during `/resume`, for seeding the UI dock & history.
#[derive(Debug, Clone)]
pub struct RestoredSubagent {
    pub activity_id: String,
    pub session_id: String,
    pub name: String,
    pub task: String,
    pub tokens: u64,
    pub history: Vec<HistoryItem>,
    pub children: Vec<RestoredSubagent>,
}

/// Back-channel from a subagent to its parent engine.
#[derive(Clone)]
pub struct ParentChannel {
    pub inbox: mpsc::UnboundedSender<InboxItem>,
    pub from: String,
    pub parent_name: String,
    pub inbox_seq: Arc<AtomicU64>,
    pub agent_inbox_seq: Arc<AtomicU64>,
    pub wake_notify: Arc<Notify>,
    /// `(waiting_first, first_replies)` guarded by one mutex so foreground message capture and
    /// completion handoff cannot race.
    pub first_state: Arc<std::sync::Mutex<(bool, Vec<String>)>>,
}

impl ParentChannel {
    pub(super) fn send(
        &self,
        item: InboxItem,
    ) -> std::result::Result<(), mpsc::error::SendError<InboxItem>> {
        self.inbox.send(item)?;
        self.agent_inbox_seq.fetch_add(1, Ordering::SeqCst);
        self.inbox_seq.fetch_add(1, Ordering::SeqCst);
        self.wake_notify.notify_waiters();
        Ok(())
    }

    /// Deliver `message("parent", text)`: capture into `first_replies` while the parent is
    /// blocked on a foreground `agent()` call (avoiding duplicate wakeup), otherwise push to inbox.
    pub(super) fn deliver_message(
        &self,
        text: String,
    ) -> std::result::Result<(), mpsc::error::SendError<InboxItem>> {
        {
            let mut state = self.first_state.lock().unwrap();
            if state.0 {
                state.1.push(text);
                return Ok(());
            }
        }
        self.send(InboxItem::Message {
            from: self.from.clone(),
            text,
        })
    }

    /// Atomically end the foreground first-turn capture window and return any messages captured.
    pub(super) fn finish_waiting_first(&self) -> Vec<String> {
        let mut state = self.first_state.lock().unwrap();
        state.0 = false;
        std::mem::take(&mut state.1)
    }
}

pub(super) fn agent_identity_notice(from: &str, parent_name: &str) -> String {
    format!(
        "<agent>\nname: {from}\nparent: {parent_name}\ncommunicate_with_parent: message(\"parent\", ...)\nparent_visibility: message(\"parent\", ...) reaches {parent_name} on every turn; plain replies are only returned on an initial foreground turn and otherwise stay in your transcript\nworkspace: shared\njavascript_context: independent\n</agent>"
    )
}

pub struct EngineOptions {
    pub cwd: PathBuf,
    /// Session storage, telemetry and system.md. Inherited by compactions and subagents.
    pub home: PathBuf,
    pub model: Arc<dyn ModelClient>,
    pub effort: ReasoningEffort,
    pub summary_mode: ReasoningSummaryMode,
    pub fast: bool,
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
    /// Share the parent's persistent shell run store (subagents).
    pub run_store: Option<Arc<RunStore>>,
    /// Share the parent's session-touched paths (subagents) for dirty-file snapshots.
    pub touched_paths: Option<Arc<std::sync::Mutex<std::collections::HashSet<PathBuf>>>>,
    /// Inherit the root thread's `runs.sqlite` chain ID (subagents keep their own `chain_id`).
    pub runs_chain_id: Option<String>,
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
    /// Optional timeout for `ask` questions (`None` waits until the user answers or dismisses).
    pub question_timeout: Option<Duration>,
    /// Optional provider handoff context carried from a previous thread on another provider.
    pub initial_handoff: Option<String>,
}

/// Something addressed to this engine asynchronously (subagent mail or question answers).
#[derive(Debug, Clone)]
pub enum InboxItem {
    Message { from: String, text: String },
    Stopped { from: String, reason: String },
    Failed { from: String, error: String },
    Question { id: String, response: QuestionResponse },
}

impl InboxItem {
    fn render(&self) -> String {
        match self {
            Self::Message { from, text } => format!("[message from {from}]: {text}"),
            Self::Stopped { from, reason } => format!("[{from} stopped: {reason}]"),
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
pub const USER_SHELL_TAG: &str = "<user_shell ";

/// Format a user-initiated `!` shell command and its output as a factual context item that
/// reaches the model on the next turn and round-trips cleanly on `/resume`.
pub fn format_user_shell_item(
    command: &str,
    output: &str,
    exit_code: Option<i32>,
    interrupted: bool,
) -> String {
    let cmd_one_line = command.replace('\r', "").replace('\n', " ");
    let status = if interrupted {
        "interrupted".to_owned()
    } else {
        exit_code.map_or_else(|| "signal".to_owned(), |c| c.to_string())
    };
    let cmd_escaped = cmd_one_line.replace('"', "&quot;");
    let body = output.trim_end_matches('\n');
    if body.is_empty() {
        format!("<user_shell command=\"{cmd_escaped}\" exit=\"{status}\">\n</user_shell>")
    } else {
        format!("<user_shell command=\"{cmd_escaped}\" exit=\"{status}\">\n{body}\n</user_shell>")
    }
}

/// Parse a persisted `<user_shell ...>` context item back into
/// `(command, output, exit_code, interrupted)`.
pub fn parse_user_shell_item(text: &str) -> Option<(String, String, Option<i32>, bool)> {
    let rest = text.strip_prefix(USER_SHELL_TAG)?;
    let (header, body_with_close) = rest.split_once(">\n")?;
    let body = body_with_close.strip_suffix("</user_shell>")?;
    let body = body.strip_suffix('\n').unwrap_or(body);
    let cmd_start = header.strip_prefix("command=\"")?;
    let (cmd_raw, after_cmd) = cmd_start.split_once("\" exit=\"")?;
    let exit_raw = after_cmd.strip_suffix('"')?;
    let command = cmd_raw.replace("&quot;", "\"");
    let (exit_code, interrupted) = if exit_raw == "interrupted" {
        (None, true)
    } else if exit_raw == "signal" {
        (None, false)
    } else {
        (exit_raw.parse::<i32>().ok(), false)
    };
    Some((command, body.to_owned(), exit_code, interrupted))
}
/// Prefix applied to messages delivered from a parent agent to its subagent.
pub const PARENT_MESSAGE_PREFIX: &str = "[message from parent]: ";

/// What woke an idle engine: finished background jobs, subagent mail, question answers, or loops.
#[derive(Debug, Default)]
pub struct Wakeup {
    pub jobs: Vec<JobNotification>,
    pub inbox: Vec<InboxItem>,
    pub loops: Vec<LoopFired>,
}

impl Wakeup {
    pub fn is_empty(&self) -> bool {
        self.jobs.is_empty() && self.inbox.is_empty() && self.loops.is_empty()
    }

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
            resume_session: None,
            connect_mcp: true,
            mcp: None,
            http: reqwest::Client::new(),
            depth: 0,
            initial_history: None,
            prompt_cache_key: None,
            job_table: None,
            run_store: None,
            touched_paths: None,
            runs_chain_id: None,
            parent: None,
            parent_channel: None,
            compact: Some(profile::CompactAt::default()),
            model_info: crate::models::ModelInfo::default_model(),
            fence: FenceMode::Standard,
            shared_fence: None,
            trust_workspace: true,
            question_timeout: None,
            initial_handoff: None,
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
}

#[derive(Default)]
struct TurnInput {
    running: bool,
    pending_cancel: bool,
    steers: Vec<Steer>,
}

pub(super) struct Steer {
    text: String,
    images: Vec<ImageAttachment>,
    audio: Vec<AudioAttachment>,
    from_parent: bool,
}

/// State shared between the engine, its handle and the subagent/wait hooks.
struct Shared {
    input: std::sync::Mutex<TurnInput>,
    closed: AtomicBool,
    cancel_tx: watch::Sender<bool>,
    /// Committed `(model_slug, history)`, for forked subagents and `/btw`.
    history_snapshot: std::sync::Mutex<(String, Vec<HistoryItem>)>,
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
    question_timeout: Option<Duration>,
    has_mcp: bool,
    pending_questions: std::sync::Mutex<HashMap<String, oneshot::Sender<QuestionResponse>>>,
    /// Recurring wakeup loops scheduled on this thread (`loop` tool / `/loop`).
    loops: Arc<LoopTable>,
    events_tx: mpsc::UnboundedSender<AgentEvent>,
    /// Chicken home directory (to mark closed subagent sessions on disk).
    home: PathBuf,
    /// Latest live observability fields for parent `agents()`.
    context_tokens: AtomicU64,
    steps: AtomicU64,
    current_activity: std::sync::Mutex<Option<String>>,
    last_activity_at: std::sync::Mutex<Instant>,
}

impl Shared {
    fn loops_updated(&self) {
        let _ = self.events_tx.send(AgentEvent::LoopsUpdated { loops: self.loops.list() });
    }

    /// Return a cloned history snapshot safe for `target_model`, stripping encrypted
    /// `Reasoning` items if the snapshot was generated under a different model slug.
    pub(super) fn snapshot_for_model(&self, target_model: &str) -> Vec<HistoryItem> {
        let (slug, history) = self.history_snapshot.lock().unwrap().clone();
        if slug == target_model {
            history
        } else {
            history
                .into_iter()
                .filter(|i| !matches!(i, HistoryItem::Reasoning { .. }))
                .collect()
        }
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
    /// Full display history across compaction chains (for UI scrollback on `/resume`).
    display_history: Vec<HistoryItem>,
    /// Live subagents re-attached during `/resume` (for seeding the UI dock).
    restored_subagents: Vec<RestoredSubagent>,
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
            None,
            opts.runs_chain_id.as_deref(),
            None,
            None,
        )?;
        let writer = session.claim_writer()?;
        let run_store = match opts.run_store.clone() {
            Some(rs) => rs,
            None => {
                let rs = Arc::new(RunStore::open(&session.runs_db_path)?);
                rs.reconcile_orphaned_running();
                rs
            }
        };

        let mcp = match opts.mcp.clone() {
            Some(m) => m,
            None => {
                let m = Arc::new(McpManager::new(opts.http.clone(), session.logs_dir.clone()));
                if opts.connect_mcp && opts.trust_workspace {
                    let (configs, warnings) = discover_mcp_configs_with_warnings(&opts.cwd);
                    for warning in warnings {
                        let _ = events_tx.send(AgentEvent::Error {
                            message: format!("MCP config warning: {warning}"),
                        });
                    }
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
        let display_history = if resumed {
            crate::session::load_chain_history(&opts.home, &session.session_id)
                .unwrap_or_else(|_| history.clone())
        } else {
            history.clone()
        };
        if !resumed {
            if let Some(handoff) = opts.initial_handoff.as_deref()
                && !handoff.trim().is_empty()
            {
                history.push(HistoryItem::notice(
                    UserSource::Context,
                    handoff.to_owned(),
                ));
            }
            // Appended after any inherited prefix so forked subagents keep KV prefix caching,
            // while giving the child accurate facts about its identity and environment.
            if let Some(pc) = &opts.parent_channel {
                history.push(HistoryItem::notice(
                    UserSource::Context,
                    agent_identity_notice(&pc.from, &pc.parent_name),
                ));
            }
            for item in &history {
                session.append_history(item)?;
            }
        }
        let display_history = if resumed {
            display_history
        } else {
            history.clone()
        };

        let session_id = session.session_id.clone();
        let chain_id = session.chain_id.clone();
        let runs_chain_id = session.runs_chain_id.clone();
        let initial_tokens: u64 = history.iter().map(approx_tokens).sum();
        let initial_steps: u64 = if resumed {
            history
                .iter()
                .filter(|i| matches!(i, HistoryItem::ToolCall { .. }))
                .count() as u64
        } else {
            0
        };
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
            run_store,
            mcp.clone(),
            events_tx.clone(),
            job_tx.clone(),
        )
        .with_fence(opts.home.clone(), fence_cell.clone());
        if let Some(table) = opts.job_table.clone() {
            broker = broker.with_job_table(table);
        }
        if let Some(touched) = opts.touched_paths.clone() {
            broker = broker.with_touched_paths(touched);
        }
        let broker = Arc::new(broker);
        let repl = Arc::new(CodeRepl::spawn(broker.clone()));

        let has_mcp = !mcp.list_summaries().await.is_empty();
        let shared = Arc::new(Shared {
            input: std::sync::Mutex::default(),
            closed: AtomicBool::new(false),
            cancel_tx: watch::channel(false).0,
            history_snapshot: std::sync::Mutex::new((opts.model_info.slug.clone(), history.clone())),
            model: std::sync::Mutex::new(opts.model_info.clone()),
            settings: std::sync::Mutex::new(Settings {
                effort: opts.effort,
                summary_mode: opts.summary_mode,
                fast: opts.fast,
            }),
            session_id: std::sync::Mutex::new(session_id.clone()),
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
            has_mcp,
            pending_questions: std::sync::Mutex::default(),
            loops: Arc::new(LoopTable::default()),
            events_tx: events_tx.clone(),
            home: opts.home.clone(),
            context_tokens: AtomicU64::new(initial_tokens),
            steps: AtomicU64::new(initial_steps),
            current_activity: std::sync::Mutex::new(None),
            last_activity_at: std::sync::Mutex::new(Instant::now()),
        });

        let self_name = opts
            .parent_channel
            .as_ref()
            .map(|p| p.from.clone())
            .unwrap_or_else(|| "main".into());

        broker.set_engine_ctx(EngineCtx {
            shared: Arc::downgrade(&shared),
            model: opts.model.clone(),
            http: opts.http.clone(),
            depth: opts.depth,
            self_name,
            parent_channel: opts.parent_channel.clone(),
            trust_workspace: opts.trust_workspace,
        });

        let handle = EngineHandle {
            shared: shared.clone(),
            client: opts.model.clone(),
            broker: broker.clone(),
            repl: repl.clone(),
        };
        let mut engine = Engine {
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
            display_history,
            restored_subagents: Vec::new(),
        };
        if resumed {
            engine
                .restore_subagents(&session_id, &chain_id, &runs_chain_id)
                .await;
        }
        Ok((engine, handle, events_rx))
    }

    /// Re-attach non-closed subagents discovered on disk as idle actors when resuming a thread.
    fn restore_subagents<'a>(
        &'a mut self,
        session_id: &'a str,
        own_chain_id: &'a str,
        runs_chain_id: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            if self.depth >= profile::MAX_SUBAGENT_DEPTH {
                return;
            }
            let Ok((children, max_num)) =
                crate::session::live_child_threads(&self.home, session_id, own_chain_id)
            else {
                return;
            };
            if max_num > 0 {
                let _ = self.shared.agent_seq.fetch_max(max_num + 1, Ordering::SeqCst);
            }
            if children.is_empty() {
                return;
            }
            let self_name = self.broker.agent_name().to_owned();
            let settings = *self.shared.settings.lock().unwrap();
            let model_info = self.shared.model.lock().unwrap().clone();

            for c in children {
                let name = c.name.unwrap_or_else(|| {
                    format!("agent-{}", self.shared.agent_seq.fetch_add(1, Ordering::SeqCst))
                });
                // Use the child's UUIDv7 session ID directly so resumed agents stay in
                // chronological order ahead of newly spawned agents in the UI BTreeMap.
                let activity_id = c.id.clone();
                let agent_inbox_seq = Arc::new(AtomicU64::new(0));
                let parent_channel = ParentChannel {
                    inbox: self.shared.inbox_tx.clone(),
                    from: name.clone(),
                    parent_name: self_name.clone(),
                    inbox_seq: self.shared.inbox_seq.clone(),
                    agent_inbox_seq: agent_inbox_seq.clone(),
                    wake_notify: self.shared.wake_notify.clone(),
                    first_state: Arc::new(std::sync::Mutex::new((false, Vec::new()))),
                };
                let mut opts = EngineOptions::new(self.cwd.clone(), self.model.fork());
                opts.home = self.home.clone();
                opts.resume_session = Some(c.id.clone());
                opts.effort = settings.effort;
                opts.summary_mode = ReasoningSummaryMode::Off;
                opts.fast = settings.fast;
                opts.model_info = model_info.clone();
                opts.mcp = Some(self.mcp.clone());
                opts.http = self
                    .broker
                    .engine
                    .get()
                    .map(|e| e.http.clone())
                    .unwrap_or_default();
                opts.depth = self.depth + 1;
                opts.job_table = Some(self.broker.job_table.clone());
                opts.run_store = Some(self.broker.run_store.clone());
                opts.touched_paths = Some(self.broker.touched_paths.clone());
                opts.runs_chain_id = Some(runs_chain_id.to_owned());
                opts.fence = *self.shared.fence.lock().unwrap();
                opts.shared_fence = Some(self.shared.fence.clone());
                opts.trust_workspace = self.trust_workspace;
                opts.parent = Some(ParentLink {
                    session_id: session_id.to_owned(),
                    parent_chain: own_chain_id.to_owned(),
                    name: name.clone(),
                    title: c.title.clone(),
                });
                opts.parent_channel = Some(parent_channel.clone());

                let (child, child_handle, mut child_events) = match Engine::new(opts).await {
                    Ok(v) => v,
                    Err(e) => {
                        tracing::warn!("could not restore subagent {} ({}): {e:#}", name, c.id);
                        let _ = self.events_tx.send(AgentEvent::Error {
                            message: format!(
                                "could not restore subagent {name} ({}): {e:#}",
                                c.id
                            ),
                        });
                        continue;
                    }
                };
                let transcript = Arc::new(std::sync::Mutex::new(child.transcript_path().await));
                let child_tokens = child.shared.context_tokens.load(Ordering::SeqCst);
                let snap = RestoredSubagent {
                    activity_id: activity_id.clone(),
                    session_id: c.id.clone(),
                    name: name.clone(),
                    task: c.title.clone(),
                    tokens: child_tokens,
                    history: child.display_history().to_vec(),
                    children: child.restored_subagents().to_vec(),
                };
                self.restored_subagents.push(snap);

                let parent_events = self.events_tx.clone();
                let fwd_id = activity_id.clone();
                tokio::spawn(async move {
                    while let Some(event) = child_events.recv().await {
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
                let active = Arc::new(AtomicBool::new(false));
                let pending_mail = Arc::new(AtomicUsize::new(0));
                let stopped = Arc::new(AtomicBool::new(false));
                let stopped_by_parent = Arc::new(AtomicBool::new(false));
                let last_error = Arc::new(std::sync::Mutex::new(None));
                self.shared.agents.lock().unwrap().insert(
                    activity_id,
                    AgentEntry {
                        name: name.clone(),
                        task: c.title,
                        transcript: transcript.clone(),
                        handle: child_handle,
                        mailbox,
                        active: active.clone(),
                        pending_mail: pending_mail.clone(),
                        inbox_seq: agent_inbox_seq,
                        stopped: stopped.clone(),
                        stopped_by_parent: stopped_by_parent.clone(),
                        last_error: last_error.clone(),
                    },
                );
                tokio::spawn(agents::run_agent(agents::AgentActor {
                    child,
                    name,
                    transcript,
                    first: None,
                    mailbox: mailbox_rx,
                    active,
                    pending_mail,
                    stopped,
                    stopped_by_parent,
                    last_error,
                    parent_channel,
                    parent_jobs: self.broker.job_done_tx.clone(),
                    initial_task: None,
                }));
            }
        })
    }

    pub(super) fn is_closed(&self) -> bool {
        self.shared.closed.load(Ordering::SeqCst)
    }

    pub(super) fn take_leftover_steers(&self) -> Vec<Steer> {
        std::mem::take(&mut self.shared.input.lock().unwrap().steers)
    }

    /// Record a user-initiated `!` shell command and its captured output into conversation
    /// history (persisted to `events.jsonl`) so the model sees it on the next turn without
    /// triggering an immediate model response.
    pub async fn record_user_shell(
        &mut self,
        command: &str,
        output: &str,
        exit_code: Option<i32>,
        interrupted: bool,
    ) {
        let clean_out = crate::runs::scrub_terminal_noise(output);
        let model_out = if clean_out.len() > profile::BASH_OUTPUT_MAX_BYTES {
            let log_path = self.session.lock().await.save_log("user_shell", &clean_out);
            let head_end = clean_out.floor_char_boundary(profile::BASH_OUTPUT_MAX_BYTES);
            format!(
                "{}\n... [truncated; full output saved to {}]",
                &clean_out[..head_end],
                log_path.display()
            )
        } else {
            clean_out.into_owned()
        };
        let text = format_user_shell_item(command, &model_out, exit_code, interrupted);
        let item = HistoryItem::User {
            source: UserSource::Context,
            text,
            images: Vec::new(),
            audio: Vec::new(),
            questions: Vec::new(),
        };
        self.display_history.push(item.clone());
        self.push(item).await;
        let model_slug = self.shared.model.lock().unwrap().slug.clone();
        *self.shared.history_snapshot.lock().unwrap() = (model_slug, self.history.clone());
    }

    pub fn history(&self) -> &[HistoryItem] {
        &self.history
    }

    /// Full display history across the compaction chain (for scrollable UI restore on `/resume`).
    pub fn display_history(&self) -> &[HistoryItem] {
        &self.display_history
    }

    /// Non-closed subagents automatically re-attached on `/resume`.
    pub fn restored_subagents(&self) -> &[RestoredSubagent] {
        &self.restored_subagents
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
            self.shared.loops_updated();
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
                    self.shared.loops_updated();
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

    /// Background jobs that finished while no turn was running.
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
                let before = self.history.len();
                self.history.retain(|i| !matches!(i, HistoryItem::Reasoning { .. }));
                if self.history.len() != before {
                    self.epoch += 1;
                    if let Some(Compactor::Running { task, .. }) = self.compactor.take() {
                        task.abort();
                    }
                    self.sent_len = self.history.len();
                    *self.shared.history_snapshot.lock().unwrap() =
                        (model.slug.clone(), self.history.clone());
                }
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
            tools: profile::tool_definitions(self.has_mcp),
            tool_choice: None,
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
        let id_tag = match j.run_id {
            Some(id) => format!(" · #{id}"),
            None => String::new(),
        };
        out.push_str(&format!(
            "[Background job {}{} ({}) {} after {:.1}s. Full log: {}]\n{}\n",
            j.job_id,
            id_tag,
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

