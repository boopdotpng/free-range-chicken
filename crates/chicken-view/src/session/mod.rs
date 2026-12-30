//! A thread as a frontend sees it: a timeline reduced from the engine's `AgentEvent`s.
//!
//! The reducer owns every presentation decision that doesn't depend on a terminal: when streamed
//! prose is committed (the chunker), how calls gather into stretches, what the model is doing
//! right now, jobs and the settings the engine actually sent. Subagents are reduced
//! recursively into their own `Session`, so any of them can be shown like the main thread.
mod apply;
mod restore;

use crate::activity::{self, StepKind};
use crate::chunker::Chunker;
use crate::format::{clean, duration, one_line};
use crate::stretch::{Outcome, Step, Stretch};
use crate::tuning::{self, PHASE_HOLD};
use chicken_core::types::{
    ImageAttachment, ReasoningEffort, ReasoningSummaryMode, TokenUsage,
};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    Muted,
    Accent,
    Good,
    Error,
}

/// An image in the timeline. Decoding is the frontend's business; `data_base64` is kept for
/// images whose file is gone (e.g. a model-viewed screenshot in a temp dir).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageRef {
    pub label: String,
    /// What to decode.
    pub path: PathBuf,
    /// The saved copy a label links to.
    pub link: PathBuf,
    pub data_base64: Option<Arc<str>>,
}

/// What a piece of prose is, as the model marked it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Voice {
    /// Said while working.
    #[default]
    Aside,
    /// The reply the turn was for.
    Answer,
}

impl Voice {
    fn from_phase(phase: Option<&str>) -> Self {
        match phase {
            Some("final_answer") => Self::Answer,
            _ => Self::Aside,
        }
    }
}

/// Prose committed a moment ago, so a frontend can fade it in.
#[derive(Clone, Copy, Debug)]
pub struct Fresh {
    /// Non-blank characters.
    pub chars: usize,
    pub at: Instant,
}

#[derive(Clone, Debug)]
pub enum Block {
    User(String),
    /// A steer the engine actually delivered mid-turn.
    Steer(String),
    /// Committed assistant prose (Markdown). Grows while streaming.
    Assistant(String, Voice),
    /// The tool calls between two pieces of prose.
    Stretch(Stretch),
    Image(ImageRef),
    /// Something that happened outside a turn: a subagent finished or failed.
    /// `detail` holds an expandable report shown under `Ctrl+O`.
    Status {
        text: String,
        failed: bool,
        detail: Option<String>,
    },
    /// A background command finished and woke the idle model: `~ cargo test finished · 8s`.
    /// Completions during a turn update the stretch that started them instead.
    Job { text: String, failed: bool },
    /// A message between this thread and another (`peer` is `"parent"` or `"agent-N"`).
    /// `outgoing == true` means sent by this thread (`→ peer`); `false` means received (`← peer`).
    Message {
        peer: String,
        outgoing: bool,
        text: String,
    },
    Note(String, Tone),
    /// A dim rule across the timeline marking a change of context, e.g. `context compacted ·
    /// 247k → fresh`; `detail` (a path) shows with Ctrl+O.
    Divider { text: String, detail: String },
    /// A settled user Q&A block from the `ask` tool.
    Question {
        entries: Vec<QuestionEntry>,
        outcome: QuestionOutcome,
    },
}

/// One question/answer row inside a settled [`Block::Question`] block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuestionEntry {
    pub header: Option<String>,
    pub question: String,
    pub answer: String,
}

/// How an interactive `ask` prompt concluded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuestionOutcome {
    Answered,
    Skipped,
    TimedOut,
}

/// Build a timeline Q&A block from a `QuestionResponse` (used both live and on `/resume`).
fn question_block(response: &chicken_core::types::QuestionResponse) -> Block {
    let outcome = if response.timed_out {
        QuestionOutcome::TimedOut
    } else if response.cancelled {
        QuestionOutcome::Skipped
    } else {
        QuestionOutcome::Answered
    };
    let entries = response
        .answers
        .iter()
        .map(|a| {
            let other = a.other.as_deref().map(str::trim).filter(|v| !v.is_empty());
            let values = a.selected.iter().map(String::as_str).chain(other);
            QuestionEntry {
                header: a.header.as_deref().map(clean).filter(|h| !h.is_empty()),
                question: clean(&a.question),
                answer: clean(&values.collect::<Vec<_>>().join(", ")),
            }
        })
        .collect();
    Block::Question { entries, outcome }
}

#[derive(Clone, Debug)]
pub struct Item {
    pub block: Block,
    /// A blank line before this item.
    pub gap: bool,
    /// Bumped on every change, so frontends can cache layout per item.
    pub rev: u64,
}

fn step_at(items: &mut [Item], (i, index): StepAt) -> &mut Step {
    let Block::Stretch(s) = &mut items[i].block else { unreachable!("step outside a stretch") };
    &mut s.steps[index]
}

/// What the model is doing right now. Astra reasons in short bursts (usually under a second,
/// often without a summary) and spends seconds writing each call, so each moment is named as
/// it happens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// A request is out and nothing has streamed back yet.
    Waiting,
    Thinking,
    /// Writing prose.
    Writing,
    /// Writing a tool call's arguments.
    Calling(StepKind),
    /// A tool is running.
    Running(StepKind),
    /// The next request waits for a context compaction.
    Compacting,
}

#[derive(Clone, Debug)]
pub struct Turn {
    pub started: Instant,
    /// Successful file changes, most recent first, across intermediate messages.
    edited_paths: Vec<String>,
    /// Compact, disambiguated names for the live display, refreshed only on edits.
    edited_summary: String,
    /// Most recent file read in this turn, kept across intermediate updates until edits start.
    last_read: Option<String>,
    /// Set when the model wire stream has gone quiet (`ModelWaiting { waiting: true }`).
    pub waiting_since: Option<Instant>,
    phase: Phase,
    /// The phase on display and since when: changes are held for `PHASE_HOLD` so
    /// sub-second bursts don't flicker.
    pub shown: Phase,
    pub shown_since: Instant,
    /// Output tokens of finished model calls this turn.
    pub tokens: u64,
    /// Streamed bytes of the current model call, as a live estimate.
    pub streamed_bytes: usize,
    /// When the model last streamed anything (prose, tool input, a reasoning summary).
    pub last_byte: Option<Instant>,
}

impl Turn {
    fn new(now: Instant) -> Self {
        Self {
            started: now,
            edited_paths: Vec::new(),
            edited_summary: String::new(),
            last_read: None,
            waiting_since: None,
            phase: Phase::Waiting,
            shown: Phase::Waiting,
            shown_since: now,
            tokens: 0,
            streamed_bytes: 0,
            last_byte: None,
        }
    }

    fn record_edits(&mut self, paths: &[String]) {
        for path in paths {
            self.edited_paths.retain(|p| p != path);
            self.edited_paths.insert(0, path.clone());
        }
        let labels = activity::disambiguate_paths(&self.edited_paths);
        self.edited_summary = self.edited_paths.iter().take(2)
            .map(|p| labels.get(p).unwrap_or(p).as_str())
            .collect::<Vec<_>>()
            .join(", ");
        if self.edited_paths.len() > 2 {
            self.edited_summary.push_str(&format!(" +{}", self.edited_paths.len() - 2));
        }
    }

    pub fn edited_summary(&self) -> Option<&str> {
        (!self.edited_summary.is_empty()).then_some(&self.edited_summary)
    }

    fn record_read(&mut self, name: &str) {
        if !name.is_empty() && !name.contains(char::is_control) {
            self.last_read = Some(name.to_owned());
        }
    }

    pub fn last_read(&self) -> Option<&str> {
        self.last_read.as_deref()
    }

    fn enter(&mut self, phase: Phase, now: Instant) {
        let prev = self.phase;
        self.phase = phase;
        // Advance immediately when prose or execution starts so the label never contradicts
        // visible output. Still hold brief Thinking/Waiting bursts to prevent flicker.
        let immediate = matches!(phase, Phase::Writing | Phase::Running(_) | Phase::Compacting)
            || (matches!(prev, Phase::Calling(_)) && matches!(phase, Phase::Calling(_)));
        if immediate && self.shown != phase {
            self.shown = phase;
            self.shown_since = now;
        } else {
            self.settle_phase(now);
        }
    }

    /// Show the actual phase once the shown one has been up long enough.
    fn settle_phase(&mut self, now: Instant) -> bool {
        if self.shown != self.phase
            && now.saturating_duration_since(self.shown_since) >= PHASE_HOLD
        {
            self.shown = self.phase;
            self.shown_since = now;
            return true;
        }
        false
    }

    pub fn streamed_tokens(&self) -> u64 {
        self.tokens + self.streamed_bytes as u64 / 4
    }

    /// Whether bytes are arriving right now, as opposed to waiting on the server.
    pub fn streaming(&self, now: Instant) -> bool {
        self.last_byte
            .is_some_and(|t| now.saturating_duration_since(t) < crate::tuning::STREAMING_WINDOW)
    }
}

#[derive(Clone, Debug)]
pub struct Job {
    pub id: String,
    pub command: String,
    pub log_path: String,
    pub since: Instant,
}

/// Settings the engine reported sending with a model request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Applied {
    pub effort: ReasoningEffort,
    pub summary_mode: ReasoningSummaryMode,
    pub fast: bool,
}

/// Subagents persist after reporting: they idle until a message or their own job wakes them,
/// and end only when closed (or their parent goes away).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentStatus {
    Running,
    Idle,
    /// Its last turn was interrupted (by the user, alone or with the parent's turn).
    Stopped,
    Closed,
    Failed(String),
}

impl AgentStatus {
    pub fn label(&self) -> &str {
        match self {
            Self::Running => "running",
            Self::Idle => "idle",
            Self::Stopped => "stopped",
            Self::Closed => "closed",
            Self::Failed(_) => "failed",
        }
    }
}

/// One subagent started from this thread.
#[derive(Clone, Debug, Default)]
pub struct AgentView {
    pub activity_id: String,
    /// How models address it (`agent-1`).
    pub name: String,
    /// Its own thread, resumable once it is closed.
    pub session_id: Option<String>,
    pub task: String,
    /// Started from a `code` program rather than a direct call.
    pub from_code: bool,
    pub stopped: bool,
    pub closed: bool,
    pub failed: Option<String>,
    pub session: Session,
    /// When its last event arrived (how long it has been idle).
    pub last_active: Option<Instant>,
}

impl AgentView {
    fn new(activity_id: &str, task: &str) -> Self {
        Self {
            activity_id: activity_id.to_owned(),
            task: task.to_owned(),
            ..Self::default()
        }
    }

    pub fn status(&self) -> AgentStatus {
        if self.closed {
            AgentStatus::Closed
        } else if let Some(e) = &self.failed {
            AgentStatus::Failed(e.clone())
        } else if self.session.is_running() {
            AgentStatus::Running
        } else if self.stopped {
            AgentStatus::Stopped
        } else {
            AgentStatus::Idle
        }
    }

    /// `agent-1`, or the task before the name is known.
    pub fn title(&self) -> String {
        if self.name.is_empty() {
            one_line(&self.task, 60)
        } else {
            self.name.clone()
        }
    }

    /// Cozy display name (`Pip`, `Miso`, …) for UI chrome, falling back to `title()`.
    pub fn chick_title(&self) -> String {
        if self.name.is_empty() {
            one_line(&self.task, 60)
        } else {
            tuning::chick_name(&self.name)
        }
    }

    /// Tool calls across all its turns.
    pub fn steps(&self) -> usize {
        self.session.stretches().map(|s| s.steps.len()).sum()
    }

    /// How long it has been at its current turn, or idle since its last one.
    pub fn elapsed(&self, now: Instant) -> Option<std::time::Duration> {
        let since = match &self.session.turn {
            Some(turn) => turn.started,
            None => self.last_active?,
        };
        Some(now.saturating_duration_since(since))
    }

    /// Its current step as a short line, e.g. `reading cache.rs`.
    pub fn doing(&self) -> Option<String> {
        let step = self.session.stretches().last()?.current()?;
        let verb = tuning::doing(step.kind());
        Some(match step.targets.last() {
            Some(t) if !t.is_empty() && step.kind() == StepKind::Search => format!("{verb} \"{t}\""),
            Some(t) if !t.is_empty() => format!("{verb} {t}"),
            _ => verb.to_owned(),
        })
    }
}

/// `cargo test finished · 8s`, `pytest failed · exit 2 · 12s`: a background command named by
/// what it runs, never just "background command".
pub fn job_row(command: &str, exit_code: Option<i32>, duration_ms: u64) -> String {
    let name = one_line(&activity::command_line(command), 40);
    let mut text = match crate::format::exit_status(exit_code) {
        None => format!("{name} finished"),
        Some(status) => format!("{name} failed · {status}"),
    };
    text.push_str(&crate::format::took_suffix(duration_ms));
    text
}

fn fence_divider(yolo: bool) -> Block {
    let text = if yolo { "yolo on · credential fence off" } else { "yolo off · credential fence on" };
    Block::Divider { text: text.into(), detail: String::new() }
}

/// Where a call's step lives: (item index, step index).
type StepAt = (usize, usize);

/// Output speed of the timed responses in one session.
#[derive(Debug, Clone, Default)]
pub struct Speed {
    /// Output tokens per second of the last response long enough to time.
    pub last_rate: Option<f64>,
    output_tokens: u64,
    generation_ms: u64,
    first_output_ms: Vec<u64>,
}

impl Speed {
    /// Below this, a response is mostly fixed overhead and its rate is noise.
    const MIN_TIMED_TOKENS: u64 = 20;
    /// Ignore sub-200ms single-packet bursts that otherwise spike tok/s to thousands.
    const MIN_TIMED_MS: u64 = 200;

    fn record(&mut self, usage: &TokenUsage) {
        if usage.generation_ms == 0 {
            return;
        }
        self.first_output_ms.push(usage.first_output_ms);
        if usage.generation_ms < Self::MIN_TIMED_MS {
            return;
        }
        self.output_tokens += usage.output_tokens;
        self.generation_ms += usage.generation_ms;
        if usage.output_tokens >= Self::MIN_TIMED_TOKENS {
            self.last_rate = usage.output_rate();
        }
    }

    /// Output tokens per second across every timed response, weighted by length.
    pub fn average_rate(&self) -> Option<f64> {
        (self.generation_ms > 0 && self.output_tokens >= Self::MIN_TIMED_TOKENS)
            .then_some(self.output_tokens as f64 * 1000.0 / self.generation_ms as f64)
    }

    /// Median wait from sending a request to its first output.
    pub fn median_first_output_ms(&self) -> Option<u64> {
        let mut v = self.first_output_ms.clone();
        v.sort_unstable();
        v.get(v.len() / 2).copied()
    }
}

#[derive(Clone, Debug, Default)]
pub struct Session {
    pub items: Vec<Item>,
    pub turn: Option<Turn>,
    pub usage: Option<TokenUsage>,
    /// Cumulative token usage across all model requests in this session.
    pub total_usage: TokenUsage,
    /// Number of completed model requests in this session.
    pub usage_calls: u64,
    /// How fast this session's responses arrived.
    pub speed: Speed,
    pub applied: Option<Applied>,
    /// The model (slug) the last request used, once known: from `ModelApplied`, or for the
    /// first request, from the frontend (`confirm_model`).
    pub model: Option<String>,
    /// The context window of `model`, once a `ModelApplied` reported it.
    pub context_window: Option<u64>,
    pub jobs: Vec<Job>,
    /// Active recurring wakeup loops on this thread.
    pub loops: Vec<chicken_core::loops::LoopSnapshot>,
    /// Subagents by the activity ID of the call that started them (UUIDv7, so in start order).
    pub agents: BTreeMap<String, AgentView>,
    /// Edits survive closing the agent that made them.
    closed_diffstat: (usize, usize),
    /// The last turn stopped at the context ceiling and the user hasn't chosen what to do.
    pub context_full: bool,
    /// A background compaction is in flight (the model keeps working meanwhile).
    pub compacting: bool,
    /// Messages typed during the turn and not yet sent (the frontend pushes; events clear).
    pub queue: crate::controls::Queue,
    rev: u64,
    text: Option<usize>,
    voice: Voice,
    /// The newest prose, oldest first, all in the last assistant block.
    fresh: VecDeque<Fresh>,
    text_chunks: Chunker,
    /// The stretch new calls join, until prose or the end of the turn.
    stretch: Option<usize>,
    calls: HashMap<String, StepAt>,
    /// Running code programs, oldest first (`CodeBlockExecuted` carries no call ID).
    code_steps: VecDeque<StepAt>,
    /// Activity ID -> its step, and whether it ran inside a code program.
    activities: HashMap<String, (StepAt, bool)>,
    /// Streamed arguments of `message` calls, to show what was said.
    message_args: HashMap<String, String>,
    /// Bounded prefix of streamed arguments per call, to peek at targets while writing.
    call_args: HashMap<String, String>,
    /// Streaming file-header tracker for in-progress `edit` patches.
    patch_headers: HashMap<String, PatchHeader>,
    /// Messages this thread sent to its parent, for the parent's timeline.
    to_parent: Vec<String>,
    /// Most recent compaction divider awaiting the exact server-reported input token count.
    pending_compaction: Option<PendingCompaction>,
}

#[derive(Clone, Copy, Debug)]
struct PendingCompaction {
    item_idx: usize,
    tokens_before: u64,
    waited_ms: u64,
}

fn compaction_divider_text(
    tokens_before: u64,
    tokens_after: Option<u64>,
    exact: bool,
    waited_ms: u64,
) -> String {
    let before = crate::format::tokens(tokens_before);
    let after = match tokens_after.filter(|&n| n > 0) {
        Some(n) if exact => crate::format::tokens(n),
        Some(n) => format!("~{}", crate::format::tokens(n)),
        None => "fresh".to_owned(),
    };
    let mut text = format!("context compacted · {before} → {after}");
    if waited_ms >= 1000 {
        text.push_str(&format!(" · waited {}", duration(waited_ms)));
    }
    text
}

/// Incremental file-header peeker for streaming `edit` patches.
#[derive(Clone, Debug, Default)]
struct PatchHeader {
    line_buf: String,
    files: Vec<String>,
}

impl PatchHeader {
    /// Feed a chunk of freeform `edit` patch text. Returns the latest file label if updated.
    fn push_patch(&mut self, delta: &str) -> Option<String> {
        let mut latest_label = None;
        for ch in delta.chars() {
            if ch == '\n' {
                if let Some(path) = activity::patch_path(&self.line_buf) {
                    let name = activity::file_name(path);
                    if !name.is_empty() {
                        if !self.files.contains(&name) {
                            self.files.push(name.clone());
                        }
                        latest_label = Some(if self.files.len() > 1 {
                            format!("{name} +{}", self.files.len() - 1)
                        } else {
                            name
                        });
                    }
                }
                self.line_buf.clear();
            } else if self.line_buf.len() < 160 {
                self.line_buf.push(ch);
            }
        }
        latest_label
    }
}

fn is_image_path(path: &str) -> bool {
    matches!(
        std::path::Path::new(path)
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .as_deref(),
        Some("png" | "jpg" | "jpeg" | "webp" | "gif")
    )
}

// Timing fields and total_tokens belong to individual requests, not the cumulative counters.
fn accumulate(total: &mut TokenUsage, usage: &TokenUsage) {
    total.input_tokens = total.input_tokens.saturating_add(usage.input_tokens);
    total.cached_input_tokens = total.cached_input_tokens.saturating_add(usage.cached_input_tokens);
    total.output_tokens = total.output_tokens.saturating_add(usage.output_tokens);
    total.reasoning_output_tokens = total.reasoning_output_tokens.saturating_add(usage.reasoning_output_tokens);
}

impl Session {
    pub fn new() -> Self {
        Self::default()
    }

    /// Changes whenever anything in this session (not its subagents) changed.
    pub fn rev(&self) -> u64 {
        self.rev
    }

    /// Revision of the visible streaming block. Held deltas only affect the token estimate.
    pub fn prose_rev(&self) -> Option<u64> {
        self.text.map(|i| self.items[i].rev)
    }

    pub fn is_running(&self) -> bool {
        self.turn.is_some()
    }

    /// True only while a turn is actually blocked waiting on compaction (silent background
    /// compaction never puts a stuck `compacting…` badge beside `Working`).
    pub fn is_compacting(&self) -> bool {
        self.turn
            .as_ref()
            .is_some_and(|t| t.shown == Phase::Compacting)
    }

    /// The stretch calls are joining right now, if any.
    pub fn open_stretch(&self) -> Option<usize> {
        self.stretch
    }

    pub fn stretches(&self) -> impl DoubleEndedIterator<Item = &Stretch> {
        self.items.iter().filter_map(|i| match &i.block {
            Block::Stretch(s) => Some(s),
            _ => None,
        })
    }

    /// Seed cumulative usage (e.g. from `telemetry.sqlite` when resuming a saved thread).
    pub fn seed_usage(&mut self, usage: TokenUsage, calls: u64) {
        self.total_usage = usage;
        self.usage_calls = calls;
    }

    /// Cumulative token usage and call count across this session and all of its subagents.
    pub fn session_usage(&self) -> (TokenUsage, u64) {
        let mut total = self.total_usage.clone();
        let mut calls = self.usage_calls;
        for agent in self.agents.values() {
            let (u, c) = agent.session.session_usage();
            accumulate(&mut total, &u);
            calls = calls.saturating_add(c);
        }
        (total, calls)
    }

    /// Cumulative `(added, removed)` lines across all completed edits in this session and its
    /// subagents, or `None` when nothing has been edited yet.
    pub fn session_diffstat(&self) -> Option<(usize, usize)> {
        let edits = self.stretches().flat_map(|s| &s.steps).filter_map(|s| s.diffstat);
        let children = self.agents.values().filter_map(|a| a.session.session_diffstat());
        let (added, removed) = edits.chain(children).fold(self.closed_diffstat, |(a, r), (x, y)| (a + x, r + y));
        (added > 0 || removed > 0).then_some((added, removed))
    }

    /// The user closed this subagent for good; its own subagents went with it.
    pub fn mark_closed(&mut self, activity_id: &str) {
        fn close_all(agent: &mut AgentView) {
            agent.closed = true;
            for child in agent.session.agents.values_mut() {
                close_all(child);
            }
        }
        self.rev += 1;
        if let Some(agent) = self.find_agent_mut(activity_id) {
            close_all(agent);
        }
    }

    /// Remove a closed subagent (and any descendants) from the live UI dock/tree.
    pub fn remove_agent(&mut self, activity_id: &str) -> bool {
        if let Some(agent) = self.agents.remove(activity_id) {
            if let Some((added, removed)) = agent.session.session_diffstat() {
                self.closed_diffstat.0 += added;
                self.closed_diffstat.1 += removed;
            }
            let (usage, calls) = agent.session.session_usage();
            accumulate(&mut self.total_usage, &usage);
            self.usage_calls += calls;
        } else if !self.agents.values_mut().any(|a| a.session.remove_agent(activity_id)) {
            return false;
        }
        self.rev += 1;
        true
    }

    /// A subagent at any depth, to change.
    pub fn find_agent_mut(&mut self, activity_id: &str) -> Option<&mut AgentView> {
        if self.agents.contains_key(activity_id) {
            return self.agents.get_mut(activity_id);
        }
        self.agents
            .values_mut()
            .find_map(|a| a.session.find_agent_mut(activity_id))
    }

    /// Commit any prose due this frame and advance held phase labels. True if anything here or
    /// in a subagent changed.
    pub fn tick(&mut self, now: Instant) -> bool {
        let mut changed = false;
        if let Some(chunk) = self.text_chunks.tick(now) {
            self.append_text(&chunk, now);
            changed = true;
        }
        if let Some(turn) = &mut self.turn {
            changed |= turn.settle_phase(now);
        }
        for agent in self.agents.values_mut() {
            changed |= agent.session.tick(now);
        }
        if changed {
            self.rev += 1;
        }
        changed
    }

    /// The earliest time `tick` could change something, here or in a subagent.
    pub fn deadline(&self) -> Option<Instant> {
        let phase = self
            .turn
            .as_ref()
            .filter(|t| t.shown != t.phase)
            .map(|t| t.shown_since + PHASE_HOLD);
        self.text_chunks.deadline().into_iter()
            .chain(phase)
            .chain(self.agents.values().filter_map(|a| a.session.deadline()))
            .min()
    }

    /// The turn starts now, before the engine acknowledges it.
    pub fn begin_turn(&mut self, now: Instant) {
        self.rev += 1;
        self.context_full = false;
        self.turn = Some(Turn::new(now));
    }

    fn push_image(&mut self, image: &ImageAttachment, label: String) {
        let path = PathBuf::from(&image.path);
        let image = ImageRef {
            label,
            link: path.clone(),
            path,
            data_base64: Some(image.data_base64.as_str().into()),
        };
        self.push(Block::Image(image), false);
    }

    pub fn push_user(&mut self, text: &str, images: Vec<ImageRef>) {
        // Don't let a subsequent user message's tokens retroactively alter an idle `/compact` divider.
        self.pending_compaction = None;
        self.push(Block::User(clean(text)), true);
        for image in images {
            self.push(Block::Image(image), false);
        }
    }

    /// The turn's future resolved. Idempotent after `TurnFinished`; `error` explains a turn
    /// that failed without one.
    pub fn end_turn(&mut self, error: Option<String>) {
        let now = Instant::now();
        self.rev += 1;
        if self.turn.is_some() || error.is_some() {
            self.settle(error.is_some(), now);
        }
        self.turn = None;
        self.compacting = false;
        if let Some(e) = error {
            self.note(format!("Failed: {e}"), Tone::Muted);
        }
    }

    /// A request went out and no `ModelApplied` has said which model it used: the engine
    /// reports only switches, so the frontend names the first one.
    pub fn confirm_model(&mut self, slug: &str) {
        if self.model.is_none() {
            self.model = Some(slug.to_owned());
            self.rev += 1;
        }
    }

    pub fn note(&mut self, text: impl AsRef<str>, tone: Tone) -> usize {
        self.rev += 1;
        self.push(Block::Note(clean(text.as_ref()), tone), true)
    }

    /// The most recent image with this label (`[Image #2]`), or the most recent of all.
    pub fn image(&self, label: Option<&str>) -> Option<&ImageRef> {
        self.items.iter().rev().find_map(|item| match &item.block {
            Block::Image(img) if label.is_none_or(|l| l == img.label) => Some(img),
            _ => None,
        })
    }

    /// Every subagent at any depth, in start order, with its nesting depth (0 = direct child).
    pub fn all_agents(&self) -> Vec<(usize, &AgentView)> {
        fn walk<'a>(s: &'a Session, depth: usize, out: &mut Vec<(usize, &'a AgentView)>) {
            for agent in s.agents.values() {
                out.push((depth, agent));
                walk(&agent.session, depth + 1, out);
            }
        }
        let mut out = Vec::new();
        walk(self, 0, &mut out);
        out
    }

    /// A subagent at any depth.
    pub fn find_agent(&self, activity_id: &str) -> Option<&AgentView> {
        self.agents.get(activity_id).or_else(|| {
            self.agents
                .values()
                .find_map(|a| a.session.find_agent(activity_id))
        })
    }

    fn push(&mut self, block: Block, gap: bool) -> usize {
        self.rev += 1;
        self.items.push(Item {
            block,
            gap,
            rev: self.rev,
        });
        self.items.len() - 1
    }

    fn touch(&mut self, i: usize) {
        self.rev += 1;
        self.items[i].rev = self.rev;
    }

    fn count(&mut self, bytes: usize, now: Instant) {
        if let Some(turn) = &mut self.turn {
            turn.streamed_bytes += bytes;
            turn.last_byte = Some(now);
            turn.waiting_since = None;
        }
    }

    /// Add a step to the open stretch, opening one after any prose.
    fn add_step(&mut self, step: Step) -> StepAt {
        self.end_prose(step.started);
        let i = match self.stretch {
            Some(i) => i,
            None => {
                let i = self.push(Block::Stretch(Stretch::new(step.started)), true);
                self.stretch = Some(i);
                i
            }
        };
        let Block::Stretch(stretch) = &mut self.items[i].block else {
            unreachable!("open stretch index points at a stretch")
        };
        stretch.steps.push(step);
        let at = (i, stretch.steps.len() - 1);
        self.touch(i);
        at
    }

    fn close_stretch(&mut self, now: Instant) {
        if let Some(i) = self.stretch.take() {
            if let Block::Stretch(s) = &mut self.items[i].block {
                s.ended = Some(now);
            }
            self.touch(i);
        }
    }

    /// Prose still warming up, newest last; empty once it has all settled.
    pub fn fresh(&self) -> impl DoubleEndedIterator<Item = Fresh> + '_ {
        self.fresh.iter().copied()
    }

    fn append_text(&mut self, chunk: &str, now: Instant) {
        if self.text.is_none() {
            self.fresh.clear();
        }
        self.fresh
            .retain(|f| now.saturating_duration_since(f.at) < tuning::INK_FADE);
        self.fresh.push_back(Fresh {
            chars: chunk.chars().filter(|c| !c.is_whitespace()).count(),
            at: now,
        });
        match self.text {
            Some(i) => {
                if let Block::Assistant(text, _) = &mut self.items[i].block {
                    text.push_str(&clean(chunk));
                }
                self.touch(i);
            }
            None => {
                // Prose ends the stretch before it.
                self.close_stretch(now);
                self.text = Some(self.push(Block::Assistant(clean(chunk), self.voice), true));
            }
        }
    }

    /// Commit held prose before anything that must appear after it.
    fn flush_prose(&mut self, now: Instant) {
        let text = self.text_chunks.flush();
        if !text.is_empty() {
            self.append_text(&text, now);
        }
    }

    /// Flush and close the current prose blocks: later text starts new ones.
    fn end_prose(&mut self, now: Instant) {
        self.flush_prose(now);
        self.text = None;
    }

    fn promote_final_answer(&mut self) {
        for (i, item) in self.items.iter_mut().enumerate().rev() {
            match &mut item.block {
                Block::Assistant(_, voice) => {
                    if *voice == Voice::Aside {
                        *voice = Voice::Answer;
                        self.touch(i);
                    }
                    break;
                }
                Block::Stretch(_) | Block::User(_) | Block::Steer(_) => break,
                _ => {}
            }
        }
    }

    /// End of turn: close the stretch; steps still open finished (or were interrupted).
    fn settle(&mut self, interrupted: bool, now: Instant) {
        self.end_prose(now);
        if let Some(i) = self.stretch
            && let Block::Stretch(s) = &mut self.items[i].block
        {
            for step in s.steps.iter_mut().filter(|s| s.live()) {
                let outcome = if interrupted {
                    Outcome::Failed("interrupted".into())
                } else {
                    Outcome::Ok
                };
                step.finish(outcome, now);
            }
        }
        self.close_stretch(now);
        if !interrupted {
            self.promote_final_answer();
        }
        self.calls.clear();
        self.code_steps.clear();
        self.activities.clear();
        self.message_args.clear();
        self.call_args.clear();
        self.patch_headers.clear();
    }
}

