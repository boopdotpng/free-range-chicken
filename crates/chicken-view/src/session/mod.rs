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
use crate::tuning;
use chicken_core::types::{ImageAttachment, ReasoningEffort, TokenUsage};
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
    /// Settled reasoning trace from a thinking model (collapsed to a quiet line by default;
    /// full thought text revealed under `Ctrl+O`).
    Thought {
        /// Its size, where the agent says; 0 if unknown.
        tokens: u64,
        text: String,
        elapsed_ms: Option<u64>,
    },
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
    /// A user-initiated `!` shell command and its captured output (also sent to the model).
    Shell {
        command: String,
        output: String,
        exit_code: Option<i32>,
        running: bool,
        interrupted: bool,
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

/// Lifecycle state of the single current/most-recent non-edit step shown on the live frontier.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NowState {
    Streaming,
    Running { since: Instant },
    Done,
    Background,
    Failed(String),
}

/// The current or most recent non-edit step, shared by the live frontier, details mode, and
/// subagent status views. Persists dimmed when done until replaced by the next step or prose.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NowStep {
    pub call_id: Option<String>,
    pub kind: StepKind,
    pub tool: String,
    /// What it is doing in its own words (command, code first line, file, pattern, server/tool).
    pub text: String,
    /// Streamed line count for multiline commands/heredocs/scripts.
    pub lines: usize,
    /// Extra simultaneous live calls beyond this one (`+2`).
    pub extra: usize,
    pub state: NowState,
    pub updated: Instant,
}

/// Display snapshot for the Files fact of the live frontier.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FilesDisplay {
    pub editing: bool,
    pub names: String,
    pub count: usize,
    pub added: usize,
    pub removed: usize,
}

fn format_file_names(paths: &[String]) -> String {
    if paths.is_empty() {
        return String::new();
    }
    let labels = activity::disambiguate_paths(paths);
    let shown: Vec<&str> = paths
        .iter()
        .take(2)
        .map(|p| labels.get(p).unwrap_or(p).as_str())
        .collect();
    let mut out = shown.join(", ");
    if paths.len() > 2 {
        out.push_str(&format!(" and {} more", paths.len() - 2));
    }
    out
}

#[derive(Clone, Debug)]
pub struct Turn {
    pub started: Instant,
    /// Successful file changes committed so far in this turn, most recent first.
    edited_paths: Vec<String>,
    /// Compact, disambiguated names of committed edits, refreshed on edits.
    edited_summary: String,
    /// Committed `(added, removed)` line counts across edits in this turn.
    edited_diffstat: (usize, usize),
    /// In-flight `edit` call's streaming file paths and live `+`/`−` line counts.
    live_edit_active: bool,
    live_edit_running: bool,
    live_edit_paths: Vec<String>,
    live_edit_diffstat: (usize, usize),
    /// Non-null while a turn is blocked on foreground context compaction.
    pub compacting_since: Option<Instant>,
    /// True while any local tool, `code` block, or foreground subagent is still executing.
    pub tools_running: bool,
    /// When the model last streamed any visible byte (prose, tool input, reasoning summary).
    pub last_byte: Option<Instant>,
    /// When the active request went quiet waiting on the model with nothing back yet.
    pub quiet_since: Option<Instant>,
    /// Non-null while a reasoning item is open (for reasoning models switched via `/model`).
    pub reasoning_since: Option<Instant>,
    /// Active headline (latest bold heading or current thought line) while thinking.
    pub reasoning_summary: Option<String>,
    /// Tokens spent on the open thought so far; 0 if unknown.
    pub reasoning_tokens: u64,
    /// Full accumulated reasoning text for the currently open thought span.
    pub reasoning_buffer: String,
    /// The current or most recent non-edit step (shared by frontier, details mode, and dock).
    pub now_step: Option<NowStep>,
}

impl Turn {
    fn new(now: Instant) -> Self {
        Self {
            started: now,
            edited_paths: Vec::new(),
            edited_summary: String::new(),
            edited_diffstat: (0, 0),
            live_edit_active: false,
            live_edit_running: false,
            live_edit_paths: Vec::new(),
            live_edit_diffstat: (0, 0),
            compacting_since: None,
            tools_running: false,
            last_byte: None,
            quiet_since: Some(now),
            reasoning_since: None,
            reasoning_summary: None,
            reasoning_buffer: String::new(),
            reasoning_tokens: 0,
            now_step: None,
        }
    }

    fn record_edits(&mut self, paths: &[String], diffstat: Option<(usize, usize)>) {
        for path in paths {
            let norm = activity::normalize_rel_path(path);
            if norm.is_empty() {
                continue;
            }
            self.edited_paths.retain(|p| p != &norm);
            self.edited_paths.insert(0, norm);
        }
        self.edited_summary = format_file_names(&self.edited_paths);
        if let Some((a, r)) = diffstat {
            self.edited_diffstat.0 += a;
            self.edited_diffstat.1 += r;
        }
        self.live_edit_active = false;
        self.live_edit_running = false;
        self.live_edit_paths.clear();
        self.live_edit_diffstat = (0, 0);
    }

    fn start_live_edit(&mut self) {
        self.live_edit_active = true;
        self.live_edit_running = false;
        self.live_edit_paths.clear();
        self.live_edit_diffstat = (0, 0);
    }

    fn update_live_edit(&mut self, paths: &[String], added: usize, removed: usize) {
        self.live_edit_active = true;
        self.live_edit_paths = paths.to_vec();
        self.live_edit_diffstat = (added, removed);
    }

    fn finish_live_edit(&mut self) {
        self.live_edit_active = false;
        self.live_edit_running = false;
        self.live_edit_paths.clear();
        self.live_edit_diffstat = (0, 0);
    }

    pub fn edited_summary(&self) -> Option<&str> {
        (!self.edited_summary.is_empty()).then_some(&self.edited_summary)
    }

    /// Combined Files display: live `Editing ... +A −R` while a patch streams/applies,
    /// otherwise settled `Edited ... +A −R` once any edit has landed in this turn.
    pub fn files_display(&self) -> Option<FilesDisplay> {
        if !self.live_edit_active && self.edited_paths.is_empty() {
            return None;
        }
        let mut combined = Vec::new();
        if self.live_edit_active {
            for p in self.live_edit_paths.iter().rev() {
                if !combined.contains(p) {
                    combined.push(p.clone());
                }
            }
        }
        for p in &self.edited_paths {
            if !combined.contains(p) {
                combined.push(p.clone());
            }
        }
        let (added, removed) = if self.live_edit_active {
            (
                self.edited_diffstat.0 + self.live_edit_diffstat.0,
                self.edited_diffstat.1 + self.live_edit_diffstat.1,
            )
        } else {
            self.edited_diffstat
        };
        Some(FilesDisplay {
            editing: self.live_edit_active,
            names: format_file_names(&combined),
            count: combined.len(),
            added,
            removed,
        })
    }

    /// Whether bytes are arriving right now (within `STREAMING_WINDOW`).
    pub fn streaming(&self, now: Instant) -> bool {
        self.last_byte
            .is_some_and(|t| now.saturating_duration_since(t) < crate::tuning::STREAMING_WINDOW)
    }

    /// Whether the sun should pulse (bytes arriving, a tool/code block executing, reasoning,
    /// or compacting). When false, the sun holds still at `✦` to show we're waiting on the API.
    pub fn alive(&self, now: Instant) -> bool {
        self.streaming(now)
            || self.compacting_since.is_some()
            || self.live_edit_running
            || self.tools_running
            || self.reasoning_since.is_some()
            || matches!(
                self.now_step.as_ref().map(|n| &n.state),
                Some(NowState::Running { .. })
            )
    }

    /// Seconds of unexplained silence once a request has been quiet past `STALL_AFTER`.
    pub fn stall_secs(&self, now: Instant) -> Option<u64> {
        if self.alive(now) {
            return None;
        }
        let since = self.quiet_since?;
        let elapsed = now.saturating_duration_since(since);
        (elapsed >= crate::tuning::STALL_AFTER).then_some(elapsed.as_secs())
    }

    /// Reasoning headline for thinking models (Gemini 4 Neon, etc.). Never fires on Astra,
    /// where reasoning items are brief and summary-free.
    pub fn reasoning_headline(&self, now: Instant) -> Option<&str> {
        if let Some(summary) = self.reasoning_summary.as_deref()
            && !summary.is_empty()
        {
            return Some(summary);
        }
        let since = self.reasoning_since?;
        (now.saturating_duration_since(since) >= crate::tuning::REASONING_AFTER)
            .then_some("Thinking")
    }

    /// Seconds elapsed in the current reasoning span once it has run for at least `REASONING_AFTER`.
    pub fn reasoning_elapsed_secs(&self, now: Instant) -> Option<u64> {
        let since = self.reasoning_since?;
        let elapsed = now.saturating_duration_since(since);
        (elapsed >= crate::tuning::REASONING_AFTER).then_some(elapsed.as_secs())
    }

    /// Compact summary of what this turn is doing right now (for subagent headers/dock).
    pub fn now_summary(&self) -> Option<String> {
        if self.compacting_since.is_some() {
            return Some("compacting".into());
        }
        if self.live_edit_active {
            let names = format_file_names(&self.live_edit_paths);
            return Some(if names.is_empty() {
                "editing".into()
            } else {
                format!("editing {names}")
            });
        }
        if let Some(n) = &self.now_step
            && matches!(n.state, NowState::Streaming | NowState::Running { .. })
            && !n.text.is_empty()
        {
            return Some(one_line(&n.text, 48));
        }
        None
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

    /// Its current activity as a short line, e.g. `cargo test` or `editing cache.rs`.
    pub fn doing(&self) -> Option<String> {
        if let Some(summary) = self.session.turn.as_ref().and_then(Turn::now_summary) {
            return Some(summary);
        }
        let step = self.session.stretches().last()?.current()?;
        step.command
            .as_deref()
            .or(step.preview_target.as_deref())
            .or_else(|| step.targets.last().map(String::as_str))
            .filter(|s| !s.is_empty())
            .map(|s| one_line(s, 48))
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

fn fence_divider(yolo: bool, agents_own: bool) -> Block {
    let text = match (yolo, agents_own) {
        (true, false) => "yolo on · credential fence off",
        (false, false) => "yolo off · credential fence on",
        (true, true) => "yolo on · no permission prompts",
        (false, true) => "yolo off · permission checks on",
    };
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
    /// Tokens in context, when the agent reports that apart from `usage`.
    pub reported_context: Option<u64>,
    /// Cumulative token usage across all model requests in this session.
    pub total_usage: TokenUsage,
    /// Number of completed model requests in this session.
    pub usage_calls: u64,
    /// Cumulative estimated API cost (USD), priced per request by model and fast tier.
    pub total_cost_usd: f64,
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
    /// Closed subagent activity IDs, so trailing events (e.g. late `TurnFinished`) never recreate them.
    closed_agents: std::collections::HashSet<String>,
    /// Edits survive closing the agent that made them.
    closed_diffstat: (usize, usize),
    /// The last turn stopped at the context ceiling and the user hasn't chosen what to do.
    pub context_full: bool,
    /// Messages typed during the turn and not yet sent (the frontend pushes; events clear).
    pub queue: crate::controls::Queue,
    rev: u64,
    text: Option<usize>,
    /// True after any non-empty `TextDelta` for the current assistant message, cleared on
    /// `TextDone`/new request/turn settle so an intervening `end_prose` cannot cause `TextDone`
    /// to re-push `full` as a duplicate block.
    saw_text_delta: bool,
    /// Index of the assistant block created for the current streaming message, preserved across
    /// an intervening `end_prose` so `TextDone` can still promote its voice without duplicating it.
    last_text_item: Option<usize>,
    /// Async subagent notices (`Block::Message` / `Block::Status`) deferred while prose is
    /// actively streaming so they don't split a paragraph mid-sentence.
    deferred_blocks: Vec<Block>,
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
    /// Bounded prefix + line counter of streamed arguments per call, to peek while writing.
    call_args: HashMap<String, StreamArg>,
    /// Streaming file-header and diffstat tracker for in-progress `edit` patches.
    patch_headers: HashMap<String, PatchHeader>,
    /// Messages this thread sent to its parent, for the parent's timeline.
    to_parent: Vec<String>,
    /// True when `AgentEvent::Error` already recorded an error for the active turn.
    turn_errored: bool,
    /// Most recent compaction divider awaiting the exact server-reported input token count.
    pending_compaction: Option<PendingCompaction>,
}

#[derive(Clone, Copy, Debug)]
struct PendingCompaction {
    item_idx: usize,
    tokens_before: u64,
    waited_ms: u64,
}

pub fn compaction_divider_text(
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

/// Streaming argument prefix + line counter for in-flight tool calls (`bash`, `code`, etc.).
#[derive(Clone, Debug, Default)]
struct StreamArg {
    prefix: String,
    lines: usize,
    prev_escape: bool,
    raw_text: bool,
}

impl StreamArg {
    fn new(raw_text: bool) -> Self {
        Self {
            prefix: String::new(),
            lines: 0,
            prev_escape: false,
            raw_text,
        }
    }

    fn push(&mut self, delta: &str) {
        if self.prefix.len() < 1024 {
            let take = delta.ceil_char_boundary(1024 - self.prefix.len());
            self.prefix.push_str(&delta[..take]);
        }
        if self.raw_text {
            for ch in delta.chars() {
                if self.lines == 0 && !ch.is_whitespace() {
                    self.lines = 1;
                }
                if ch == '\n' {
                    self.lines = self.lines.max(1) + 1;
                }
            }
        } else {
            for ch in delta.chars() {
                if self.prev_escape {
                    if ch == 'n' {
                        self.lines = self.lines.max(1) + 1;
                    }
                    self.prev_escape = false;
                } else if ch == '\\' {
                    self.prev_escape = true;
                }
            }
            if self.lines == 0 && !self.prefix.is_empty() {
                self.lines = 1;
            }
        }
    }
}

/// Incremental file-header and `+`/`−` line peeker for streaming `edit` patches.
#[derive(Clone, Debug, Default)]
struct PatchHeader {
    line_buf: String,
    files: Vec<String>,
    in_file: bool,
    added: usize,
    removed: usize,
}

impl PatchHeader {
    /// Feed a chunk of freeform `edit` patch text. Returns the latest file label if updated.
    fn push_patch(&mut self, delta: &str) -> Option<String> {
        let mut latest_label = None;
        for ch in delta.chars() {
            if ch == '\n' {
                if let Some(path) = activity::patch_path(&self.line_buf) {
                    let norm = activity::normalize_rel_path(path);
                    let name = activity::file_name(path);
                    if !norm.is_empty() && !self.files.contains(&norm) {
                        self.files.push(norm);
                    }
                    self.in_file = true;
                    if !name.is_empty() {
                        latest_label = Some(if self.files.len() > 1 {
                            format!("{name} +{}", self.files.len() - 1)
                        } else {
                            name
                        });
                    }
                } else if self.line_buf.starts_with("*** ") {
                    if !self.line_buf.starts_with("*** Move to: ") {
                        self.in_file = false;
                    }
                } else if self.in_file {
                    if self.line_buf.starts_with('+') && !self.line_buf.starts_with("+++ ") {
                        self.added += 1;
                    } else if self.line_buf.starts_with('-') && !self.line_buf.starts_with("--- ") {
                        self.removed += 1;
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

impl Session {
    /// Tokens in the context after the last request.
    pub fn context_tokens(&self) -> Option<u64> {
        let last = || self.usage.as_ref().map(|u| u.input_tokens.saturating_add(u.output_tokens));
        self.reported_context.or_else(last)
    }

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

    /// True only while a turn is actually blocked waiting on foreground compaction.
    pub fn is_compacting(&self) -> bool {
        self.turn
            .as_ref()
            .is_some_and(|t| t.compacting_since.is_some())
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
    pub fn seed_usage(&mut self, summary: chicken_core::usage::SessionUsage) {
        self.total_usage = summary.usage;
        self.usage_calls = summary.calls;
        self.total_cost_usd = summary.cost_usd;
    }

    /// Cumulative token usage, call count, and per-request estimated API cost across this
    /// session, its compactions, and all of its subagents.
    pub fn session_usage(&self) -> chicken_core::usage::SessionUsage {
        let mut total = chicken_core::usage::SessionUsage {
            usage: self.total_usage.clone(),
            calls: self.usage_calls,
            cost_usd: self.total_cost_usd,
        };
        for agent in self.agents.values() {
            total.merge(&agent.session.session_usage());
        }
        total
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
            self.closed_agents.insert(activity_id.to_owned());
            if let Some((added, removed)) = agent.session.session_diffstat() {
                self.closed_diffstat.0 += added;
                self.closed_diffstat.1 += removed;
            }
            let sub = agent.session.session_usage();
            self.total_usage.add_usage(&sub.usage);
            self.usage_calls = self.usage_calls.saturating_add(sub.calls);
            self.total_cost_usd += sub.cost_usd;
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

    /// Commit any prose due this frame. True if anything here or in a subagent changed.
    pub fn tick(&mut self, now: Instant) -> bool {
        let mut changed = false;
        if let Some(chunk) = self.text_chunks.tick(now) {
            self.append_text(&chunk, now);
            changed = true;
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
        self.text_chunks
            .deadline()
            .into_iter()
            .chain(self.agents.values().filter_map(|a| a.session.deadline()))
            .min()
    }

    /// The turn starts now, before the engine acknowledges it.
    pub fn begin_turn(&mut self, now: Instant) {
        self.rev += 1;
        self.context_full = false;
        self.turn_errored = false;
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

    /// Append a live user-initiated `!` shell block and return its item index for updates.
    pub fn push_shell_running(&mut self, command: &str) -> usize {
        self.pending_compaction = None;
        self.push(
            Block::Shell {
                command: clean(command),
                output: String::new(),
                exit_code: None,
                running: true,
                interrupted: false,
            },
            true,
        )
    }

    /// Update a `!` shell block's output and final status in place.
    pub fn update_shell(
        &mut self,
        idx: usize,
        output: &str,
        exit_code: Option<i32>,
        running: bool,
        interrupted: bool,
    ) {
        if let Some(item) = self.items.get_mut(idx)
            && let Block::Shell {
                output: out,
                exit_code: code,
                running: run,
                interrupted: intr,
                ..
            } = &mut item.block
        {
            *out = output.to_owned();
            *code = exit_code;
            *run = running;
            *intr = interrupted;
            self.touch(idx);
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
        let already_shown = std::mem::take(&mut self.turn_errored);
        if let Some(e) = error
            && !already_shown
        {
            self.note(format!("! {e}"), Tone::Error);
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

    fn note_stream(&mut self, now: Instant) {
        if let Some(turn) = &mut self.turn {
            turn.last_byte = Some(now);
            turn.quiet_since = None;
        }
    }

    /// Add a step to the open stretch, opening one after any prose.
    fn add_step(&mut self, step: Step) -> StepAt {
        self.end_prose(step.started);
        self.saw_text_delta = false;
        self.last_text_item = None;
        let i = match self.stretch {
            Some(i) => i,
            None => {
                let i = self.push(Block::Stretch(Stretch::new()), true);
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
                self.last_text_item = Some(i);
                self.touch(i);
            }
            None => {
                // Prose ends the stretch before it.
                self.close_stretch(now);
                let i = self.push(Block::Assistant(clean(chunk), self.voice), true);
                self.text = Some(i);
                self.last_text_item = Some(i);
            }
        }
    }

    /// True while an assistant prose message is mid-stream (waiting for `TextDone`).
    fn streaming_prose(&self) -> bool {
        self.text.is_some() || self.saw_text_delta
    }

    /// Emit any async subagent notices that arrived while prose was mid-stream.
    fn flush_deferred_blocks(&mut self) {
        if self.deferred_blocks.is_empty() {
            return;
        }
        let blocks = std::mem::take(&mut self.deferred_blocks);
        for block in blocks {
            self.push(block, true);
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
        self.flush_deferred_blocks();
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
        self.saw_text_delta = false;
        self.last_text_item = None;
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

