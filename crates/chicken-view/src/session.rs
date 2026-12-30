//! A thread as a frontend sees it: a timeline reduced from the engine's `AgentEvent`s.
//!
//! The reducer owns every presentation decision that doesn't depend on a terminal: when streamed
//! prose is committed (the chunker), how calls gather into stretches, what the model is doing
//! right now, jobs and the settings the engine actually sent. Subagents are reduced
//! recursively into their own `Session`, so any of them can be shown like the main thread.
use crate::activity::{self, StepKind};
use crate::chunker::Chunker;
use crate::format::{clean, duration, one_line};
use crate::stretch::{Outcome, Step, Stretch};
use crate::tuning::{self, PHASE_HOLD};
use chicken_core::engine::{InboxItem, Wakeup, YOLO_DISABLED_NOTICE, YOLO_ENABLED_NOTICE, is_legacy_job_notification};
use chicken_core::handoff::{COMPACTION_HEADER, previous_transcript};
use chicken_core::types::{
    AgentEvent, HistoryItem, ImageAttachment, ReasoningEffort, ReasoningSummaryMode, TokenUsage, UserSource,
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
    /// Something that happened outside a turn: a background command exited, a subagent
    /// finished or failed.
    Status { text: String, failed: bool },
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

/// A user-role input isn't necessarily a message from the user. Only use text
/// recognition for old, untagged inputs; an explicit human source always wins.
fn restored_input(source: UserSource, text: &str) -> Option<Block> {
    match source {
        UserSource::Wakeup => None,
        UserSource::Legacy if is_legacy_job_notification(text) => None,
        UserSource::Interrupted => Some(Block::Note("Interrupted".into(), Tone::Muted)),
        UserSource::Recovery => Some(Block::Note(
            "Response interrupted after running tools".into(),
            Tone::Error,
        )),
        UserSource::Context if text.starts_with("<agent>\n") => None,
        UserSource::Context if text == YOLO_ENABLED_NOTICE => Some(fence_divider(true)),
        UserSource::Context if text == YOLO_DISABLED_NOTICE => Some(fence_divider(false)),
        UserSource::Context | UserSource::Legacy => {
            let Some(path) = previous_transcript(text) else {
                return Some(Block::User(clean(text)));
            };
            let label = if text.starts_with(COMPACTION_HEADER) {
                "context compacted"
            } else {
                "continued from an earlier thread"
            };
            Some(Block::Divider { text: label.into(), detail: clean(path) })
        }
        UserSource::Human => Some(Block::User(clean(text))),
    }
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
    /// Streaming `+`/`−` line counters for in-progress `edit` patches and `bash` heredocs.
    patch_counters: HashMap<String, PatchCounter>,
    /// Messages this thread sent to its parent, for the parent's timeline.
    to_parent: Vec<String>,
}

/// Incremental line-level `+`/`−` counter for streaming `edit` patches and `bash` heredocs.
#[derive(Clone, Debug, Default)]
struct PatchCounter {
    line_buf: String,
    added: usize,
    removed: usize,
    files: Vec<String>,
    /// For JSON-escaped `bash` heredocs: saw trailing backslash at end of previous delta.
    json_esc: bool,
    /// Number of `\n` escapes seen in a `bash` heredoc command string.
    heredoc_lines: usize,
}

impl PatchCounter {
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
                } else if self.line_buf.starts_with('+') && !self.line_buf.starts_with("+++") {
                    self.added += 1;
                } else if self.line_buf.starts_with('-') && !self.line_buf.starts_with("---") {
                    self.removed += 1;
                }
                self.line_buf.clear();
            } else if self.line_buf.len() < 160 {
                self.line_buf.push(ch);
            }
        }
        latest_label
    }

    /// Feed a chunk of JSON-encoded `bash` heredoc input; counts `\n` line breaks after the
    /// header line as added lines.
    fn push_heredoc_json(&mut self, delta: &str) {
        for ch in delta.chars() {
            if self.json_esc {
                if ch == 'n' {
                    self.heredoc_lines += 1;
                    // First newline ends the `cat > file <<'EOF'` header; subsequent ones are body.
                    if self.heredoc_lines > 1 {
                        self.added = self.heredoc_lines - 1;
                    }
                }
                self.json_esc = false;
            } else if ch == '\\' {
                self.json_esc = true;
            }
        }
    }

    fn diffstat(&self) -> Option<(usize, usize)> {
        (self.added > 0 || self.removed > 0).then_some((self.added, self.removed))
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

    pub fn apply(&mut self, ev: &AgentEvent) {
        self.apply_at(ev, Instant::now());
    }

    pub fn apply_at(&mut self, ev: &AgentEvent, now: Instant) {
        use AgentEvent::*;
        self.rev += 1;
        self.track_phase(ev, now);
        match ev {
            ModelRequestStarted { .. } | ReasoningStarted { .. } | ReasoningDone { .. } => {
                if let Some(turn) = &mut self.turn {
                    turn.waiting_since = None;
                }
            }
            ModelWaiting { waiting } => {
                if let Some(turn) = &mut self.turn {
                    turn.waiting_since = if *waiting {
                        Some(turn.waiting_since.unwrap_or(now))
                    } else {
                        None
                    };
                }
            }
            TurnStarted { .. } => {
                if self.turn.is_none() {
                    self.begin_turn(now);
                }
            }
            TextDelta { delta, phase } => {
                self.count(delta.len(), now);
                self.voice = Voice::from_phase(phase.as_deref());
                if let Some(chunk) = self.text_chunks.push(delta, now) {
                    self.append_text(&chunk, now);
                }
            }
            TextDone { full, phase } => {
                self.voice = Voice::from_phase(phase.as_deref());
                self.flush_prose(now);
                if let Some(i) = self.text.take() {
                    if let Block::Assistant(_, voice) = &mut self.items[i].block
                        && *voice != self.voice
                    {
                        *voice = self.voice;
                        self.touch(i);
                    }
                } else if !full.is_empty() {
                    self.close_stretch(now);
                    self.push(Block::Assistant(clean(full), self.voice), true);
                }
            }
            // Reasoning summaries aren't shown; they only feed the live token estimate.
            ReasoningSummaryDelta { delta, .. } => self.count(delta.len(), now),
            ReasoningSummaryDone { .. } => {}
            ToolInputDelta { call_id, delta } => {
                self.count(delta.len(), now);
                if let Some(args) = self.message_args.get_mut(call_id) {
                    args.push_str(delta);
                }
                let Some(&at) = self.calls.get(call_id) else { return };
                let step = step_at(&mut self.items, at);
                step.written += delta.len();
                // Don't keep parsing the same first kilobyte throughout a long edit.
                if let Some(buf) = self.call_args.get_mut(call_id).filter(|s| s.len() < 1024) {
                    buf.push_str(&delta[..delta.ceil_char_boundary(1024 - buf.len())]);
                    // After the first edit header, PatchCounter follows the latest file.
                    if (step.base != StepKind::Edit || step.preview_target.is_none())
                        && let Some((kind, target)) = activity::peek_input(&step.tool, buf)
                    {
                        step.base = kind.unwrap_or(step.base);
                        step.preview_target = Some(target);
                    }
                }
                let patch = matches!(step.tool.as_str(), "edit" | "apply_patch" | "patch");
                let heredoc = step.base == StepKind::Edit && activity::is_shell(&step.tool);
                if patch || heredoc {
                    let counter = self.patch_counters.entry(call_id.clone()).or_default();
                    if heredoc {
                        counter.push_heredoc_json(delta);
                    } else if let Some(label) = counter.push_patch(delta) {
                        step.preview_target = Some(label);
                    }
                    step.live_diffstat = counter.diffstat().or(step.live_diffstat);
                }
                self.touch(at.0);
            }
            ToolCallStarted { call_id, name } => {
                if name == "ask" {
                    return;
                }
                if name == "message" {
                    self.message_args.insert(call_id.clone(), String::new());
                }
                self.call_args.insert(call_id.clone(), String::new());
                let at = self.add_step(Step::new(Some(call_id.clone()), name, now));
                self.calls.insert(call_id.clone(), at);
                if name == "code" {
                    self.code_steps.push_back(at);
                }
            }
            ToolActivityStarted {
                activity_id,
                call_id,
                category,
                label,
                target,
                from_code_mode,
            } => {
                let kind = StepKind::from_activity(*category, label);
                self.activity_started(activity_id, call_id, kind, target, *from_code_mode, now);
            }
            ToolActivityFinished {
                activity_id,
                call_id,
                category,
                settled_label,
                detail,
                ok,
                ..
            } => {
                let Some((at, nested)) = self.activities.remove(activity_id) else {
                    return;
                };
                if let Some(agent) = self.agents.get_mut(activity_id)
                    && !ok
                    && !detail.contains("stopped")
                    && !detail.contains("interrupted")
                {
                    agent.failed = Some(one_line(detail, 100));
                }
                let kind = StepKind::from_activity(*category, "");
                let changes = (kind == StepKind::Edit && *ok).then(|| activity::edited_paths(detail));
                if let (Some(turn), Some(paths)) = (&mut self.turn, &changes) {
                    turn.record_edits(paths);
                }
                let step = step_at(&mut self.items, at);
                step.live_tail.clear();
                let message = step.base == StepKind::Message;
                let mark = if *ok { "" } else { "! " };
                if nested {
                    step.notes.push(format!("{mark}{}", one_line(settled_label, 120)));
                }
                if let Some(paths) = changes {
                    step.targets.extend(paths.iter().map(|p| activity::file_name(p)));
                    step.paths.extend(paths);
                    if let Some((a, d)) = activity::edit_diffstat(detail) {
                        let (pa, pd) = step.diffstat.unwrap_or((0, 0));
                        step.diffstat = Some((pa + a, pd + d));
                    }
                }
                if nested {
                    step.failed_ops += usize::from(!ok);
                } else {
                    // Searchers exit 1 for "no matches", which is an answer, not a failure.
                    step.no_match = !ok
                        && step.kind() == StepKind::Search
                        && detail.trim().is_empty()
                        && settled_label.ends_with(" exited 1");
                    let outcome = if *ok || step.no_match {
                        Outcome::Ok
                    } else {
                        let reason = activity::failure_reason(step.kind(), settled_label, detail);
                        let prefix = reason.trim_end_matches('…');
                        step.error_hint = activity::error_hint_line(detail)
                            .filter(|h| !h.starts_with(prefix) && !reason.starts_with(h.trim_end_matches('…')));
                        Outcome::Failed(reason)
                    };
                    step.finish(outcome, now);
                }
                if let Some(cid) = call_id {
                    self.call_args.remove(cid);
                    self.patch_counters.remove(cid);
                }
                self.touch(at.0);
                if message && *ok && !nested
                    && let Some(args) = call_id.as_ref().and_then(|c| self.message_args.remove(c))
                    && let Some((to, text)) = parse_message(&args)
                {
                    step_at(&mut self.items, at).notes.push(one_line(&text, 160));
                    self.touch(at.0);
                    self.message_sent(to, text, now);
                }
            }
            MessageSent { to, text } => {
                self.message_sent(to.clone(), clean(text), now);
            }
            ToolOutputTail {
                activity_id,
                call_id,
                lines,
            } => {
                let target_at = self
                    .activities
                    .get(activity_id)
                    .map(|(at, _)| *at)
                    .or_else(|| call_id.as_ref().and_then(|c| self.calls.get(c).copied()));
                if let Some(at) = target_at {
                    let step = step_at(&mut self.items, at);
                    step.live_tail = lines.clone();
                    self.touch(at.0);
                }
            }
            CodeBlockExecuted {
                call_id,
                code,
                output_preview,
                ok,
                ..
            } => {
                let at = call_id
                    .as_ref()
                    .and_then(|cid| self.calls.get(cid).copied())
                    .inspect(|at| {
                        if let Some(pos) = self.code_steps.iter().position(|x| x == at) {
                            self.code_steps.remove(pos);
                        }
                    })
                    .or_else(|| self.code_steps.pop_front());
                let Some(at) = at else {
                    return;
                };
                let step = step_at(&mut self.items, at);
                let hint = activity::code_preview(code);
                if !hint.is_empty() {
                    step.code_hint = Some(hint);
                }
                let outcome = if *ok {
                    Outcome::Ok
                } else {
                    step.error_hint = activity::error_hint_line(output_preview);
                    Outcome::Failed(one_line(output_preview, 100))
                };
                step.finish(outcome, now);
                if let Some(cid) = step.call_id.clone() {
                    self.call_args.remove(&cid);
                }
                self.touch(at.0);
            }
            SubagentSpawned {
                activity_id,
                session_id,
                prompt,
                name,
            } => {
                let agent = self
                    .agents
                    .entry(activity_id.clone())
                    .or_insert_with(|| AgentView::new(activity_id, prompt));
                agent.session_id = Some(session_id.clone());
                agent.task = prompt.clone();
                agent.name = name.clone();
                if agent.session.items.is_empty() {
                    agent.session.push(Block::User(clean(prompt)), true);
                }
            }
            Subagent { activity_id, event } => self.subagent(activity_id, event, now),
            ImageDisplayed { image, caption } => {
                self.end_prose(now);
                // Close any open stretch first so standalone images stay in chronological
                // order and scroll up instead of pinning beneath a growing stretch.
                self.close_stretch(now);
                self.push_image(image, one_line(caption, 80));
            }
            UsageUpdated {
                usage,
                cache_drop_warning,
            } => {
                if let Some(turn) = &mut self.turn {
                    turn.tokens += usage.output_tokens;
                    turn.streamed_bytes = 0;
                }
                accumulate(&mut self.total_usage, usage);
                self.usage_calls += 1;
                self.speed.record(usage);
                self.usage = Some(usage.clone());
                if let Some(warning) = cache_drop_warning {
                    self.end_prose(now);
                    self.close_stretch(now);
                    self.note(format!("↳ {warning}"), Tone::Accent);
                }
            }
            SettingsApplied {
                effort,
                summary_mode,
                fast,
            } => {
                self.applied = Some(Applied {
                    effort: *effort,
                    summary_mode: *summary_mode,
                    fast: *fast,
                });
            }
            TurnFinished {
                elapsed_ms,
                cancelled,
                ..
            } => {
                // A finished turn needs no receipt: its stretches already show their time.
                self.settle(*cancelled, now);
                if *cancelled {
                    let text = match crate::format::took(*elapsed_ms) {
                        Some(t) => format!("Interrupted after {t}"),
                        None => "Interrupted".to_owned(),
                    };
                    self.note(text, Tone::Muted);
                }
                self.turn = None;
            }
            BackgroundJobStarted {
                job_id,
                command,
                log_path,
            } => {
                if let Some(i) = self.stretch
                    && let Block::Stretch(s) = &mut self.items[i].block
                {
                    s.jobs.push(job_id.clone());
                    // The call that backgrounded it is the newest command still running.
                    if let Some(step) = s
                        .steps
                        .iter_mut()
                        .rev()
                        .find(|st| st.live() && st.job.is_none() && crate::stretch::is_run(st.kind()))
                    {
                        step.job = Some(job_id.clone());
                    }
                    self.touch(i);
                }
                self.jobs.push(Job {
                    id: job_id.clone(),
                    command: command.clone(),
                    log_path: log_path.clone(),
                    since: now,
                });
            }
            BackgroundJobCompleted {
                job_id,
                exit_code,
                duration_ms,
                ..
            } => {
                // Part of the stretch that started it: no row of its own. If it wakes an idle
                // model, `apply_wakeup` adds one compact row.
                self.jobs.retain(|j| j.id != *job_id);
                let found = self.items.iter().rposition(
                    |it| matches!(&it.block, Block::Stretch(s) if s.jobs.contains(job_id)),
                );
                if let Some(i) = found {
                    if let Block::Stretch(s) = &mut self.items[i].block
                        && let Some(step) =
                            s.steps.iter_mut().find(|st| st.job.as_deref() == Some(job_id))
                    {
                        step.job_ended = Some((*exit_code, *duration_ms));
                        if let Some(status) = crate::format::exit_status(*exit_code) {
                            step.outcome = Outcome::Failed(status);
                        }
                    }
                    self.touch(i);
                }
            }
            SteerInjected { text } => {
                let delivered = self.queue.apply(ev);
                self.end_prose(now);
                self.close_stretch(now);
                // The parent's `message` reached this subagent mid-turn: the same message the
                // parent's call already showed here, if it was a direct call.
                if text.starts_with(PARENT_PREFIX) {
                    let sep = format!("\n\n{PARENT_PREFIX}");
                    for part in text.split(&sep) {
                        let said = clean(part.strip_prefix(PARENT_PREFIX).unwrap_or(part));
                        if !said.is_empty() && !self.has_recent_message("parent", false, &said) {
                            self.push(
                                Block::Message {
                                    peer: "parent".to_owned(),
                                    outgoing: false,
                                    text: said,
                                },
                                true,
                            );
                        }
                    }
                } else if !delivered.is_empty() {
                    for (steer_text, images) in delivered {
                        self.push(Block::Steer(clean(&steer_text)), true);
                        for image in images {
                            self.push(Block::Image(image), false);
                        }
                    }
                } else {
                    self.push(Block::Steer(clean(text)), true);
                }
            }
            ContextFull {
                estimated_tokens,
                ceiling,
            } => {
                self.end_prose(now);
                self.close_stretch(now);
                self.context_full = true;
                let text = format!(
                    "context full · {} of {} · /compact · c continue at 2× cost · /new",
                    crate::format::tokens(*estimated_tokens),
                    crate::format::tokens(*ceiling)
                );
                self.note(text, Tone::Accent);
            }
            CompactionStarted { background } => self.compacting = *background,
            Compacted {
                prev_transcript_path,
                waited_ms,
                tokens_before,
                ..
            } => {
                self.compacting = false;
                self.context_full = false;
                self.usage = None;
                self.end_prose(now);
                self.close_stretch(now);
                let mut text = format!(
                    "context compacted · {} → fresh",
                    crate::format::tokens(*tokens_before)
                );
                if *waited_ms >= 1000 {
                    text.push_str(&format!(" · waited {}", duration(*waited_ms)));
                }
                let detail = clean(prev_transcript_path);
                self.push(Block::Divider { text, detail }, true);
            }
            ModelApplied {
                model,
                context_window,
            } => {
                // The engine reports the first request's model too; only a change gets a divider.
                let changed = self.model.as_deref().is_some_and(|m| m != model);
                self.model = Some(model.clone());
                self.context_window = Some(*context_window);
                if changed {
                    self.end_prose(now);
                    self.close_stretch(now);
                    let text = crate::models::applied_note(model, *context_window);
                    self.push(Block::Divider { text, detail: String::new() }, true);
                }
            }
            FenceChanged { yolo } => {
                self.end_prose(now);
                self.close_stretch(now);
                self.push(fence_divider(*yolo), true);
            }
            QuestionRequested { .. } => {
                self.end_prose(now);
            }
            LoopsUpdated { loops } => {
                self.loops = loops.clone();
            }
            QuestionAnswered { response, .. } => {
                self.end_prose(now);
                self.close_stretch(now);
                self.push(question_block(response), true);
            }
            HandoffTriggered { .. } => {
                self.context_full = false;
                self.usage = None;
                self.end_prose(now);
                self.close_stretch(now);
                self.note("Continued in a fresh thread", Tone::Muted);
            }
            Error { message } => {
                self.end_prose(now);
                self.close_stretch(now);
                self.note(format!("! {message}"), Tone::Error);
            }
        }
    }

    fn track_phase(&mut self, ev: &AgentEvent, now: Instant) {
        use AgentEvent::*;
        let phase = match ev {
            ModelRequestStarted { .. } | ReasoningDone { .. } => Phase::Waiting,
            ReasoningStarted { .. } | ReasoningSummaryDelta { .. } => Phase::Thinking,
            TextDelta { .. } => Phase::Writing,
            CompactionStarted { background: false } => Phase::Compacting,
            Compacted { .. } => Phase::Waiting,
            ToolCallStarted { name, .. } => Phase::Calling(StepKind::from_tool(name)),
            ToolActivityStarted {
                category,
                label,
                from_code_mode: false,
                ..
            } => Phase::Running(StepKind::from_activity(*category, label)),
            _ => return,
        };
        if let Some(turn) = &mut self.turn {
            turn.enter(phase, now);
        }
    }

    fn activity_started(
        &mut self,
        activity_id: &str,
        call_id: &Option<String>,
        kind: StepKind,
        target: &Option<String>,
        from_code_mode: bool,
        now: Instant,
    ) {
        if kind == StepKind::Agent {
            let task = target.as_deref().unwrap_or("");
            let agent = self
                .agents
                .entry(activity_id.to_owned())
                .or_insert_with(|| AgentView::new(activity_id, task));
            agent.from_code = from_code_mode;
        }
        let owner = call_id.as_ref().and_then(|c| self.calls.get(c)).copied();
        let program = owner.or(self.code_steps.front().copied().filter(|_| from_code_mode));
        let nested = from_code_mode && program.is_some();
        let at = match program {
            Some(at) => at,
            // Work with no model call (e.g. a handoff) is its own step.
            None => {
                let mut step = Step::new(None, "", now);
                step.base = kind;
                self.add_step(step)
            }
        };
        let step = step_at(&mut self.items, at);
        let command = target.as_deref().filter(|_| kind == StepKind::Run).map(activity::command_line);
        let shown = match &command {
            Some(line) => one_line(line, activity::COMMAND_NAME_CHARS),
            None => target.as_deref().map(|t| activity::short_target(kind, t)).unwrap_or_default(),
        };
        step.outcome = Outcome::Running;
        if nested {
            // The first nested operation proves that the program has started executing.
            step.run_started.get_or_insert(now);
            step.ops.push(kind);
        } else {
            // A command that only searches or reads counts as that.
            if step.base == StepKind::Run && step.tool != "code" {
                step.base = kind;
            }
            step.command = command;
            step.run_started = Some(now);
        }
        let read_name = (kind == StepKind::Read && !shown.is_empty()).then(|| shown.clone());
        if !shown.is_empty() && kind != StepKind::Agent {
            if nested && kind == StepKind::Search {
                step.patterns.push(shown);
            } else {
                step.targets.push(shown);
            }
        }
        if kind == StepKind::Read
            && let Some(raw) = target.as_deref()
        {
            let norm = activity::normalize_rel_path(raw);
            if !norm.is_empty() && !matches!(norm.as_str(), "." | "..") {
                step.paths.push(norm);
            }
            if is_image_path(raw) {
                step.image_path = Some(PathBuf::from(raw));
            }
        }
        if let (Some(turn), Some(name)) = (&mut self.turn, read_name) {
            turn.record_read(&name);
        }
        if kind == StepKind::Agent {
            step.agent = Some(activity_id.to_owned());
            if let Block::Stretch(s) = &mut self.items[at.0].block {
                s.agents.push(activity_id.to_owned());
            }
        }
        self.activities
            .insert(activity_id.to_owned(), (at, nested));
        self.touch(at.0);
    }

    fn subagent(&mut self, activity_id: &str, event: &AgentEvent, now: Instant) {
        use AgentEvent::*;
        // A subagent's background commands outlive it and report to its parent, so every
        // ancestor tracks them in `self.jobs` without attaching them to the ancestor's own
        // live stretch steps.
        let mut inner = event;
        while let Subagent { event, .. } = inner {
            inner = event;
        }
        match inner {
            BackgroundJobStarted {
                job_id,
                command,
                log_path,
            } => {
                if !self.jobs.iter().any(|j| j.id == *job_id) {
                    self.jobs.push(Job {
                        id: job_id.clone(),
                        command: command.clone(),
                        log_path: log_path.clone(),
                        since: now,
                    });
                    self.rev += 1;
                }
            }
            BackgroundJobCompleted { job_id, .. } => {
                let before = self.jobs.len();
                self.jobs.retain(|j| j.id != *job_id);
                if self.jobs.len() != before {
                    self.rev += 1;
                }
            }
            _ => {}
        }
        let agent = self.agents.entry(activity_id.to_owned())
            .or_insert_with(|| AgentView::new(activity_id, ""));
        agent.session.apply_at(event, now);
        agent.last_active = Some(now);
        match event {
            TurnStarted { .. } => {
                agent.stopped = false;
                agent.failed = None;
            }
            TurnFinished { cancelled, .. } => agent.stopped = *cancelled,
            _ => {}
        }
        if !agent.session.to_parent.is_empty() {
            let from = agent.title();
            for text in std::mem::take(&mut agent.session.to_parent) {
                if !self.has_recent_message(&from, false, &text) {
                    self.end_prose(now);
                    self.close_stretch(now);
                    self.push(
                        Block::Message {
                            peer: from.clone(),
                            outgoing: false,
                            text,
                        },
                        true,
                    );
                }
            }
        }
        // The stretch that started it shows its progress line.
        if let Some(i) = self.items.iter().rposition(|it| {
            matches!(&it.block, Block::Stretch(s) if s.agents.iter().any(|a| a == activity_id))
        }) {
            self.touch(i);
        }
    }

    /// A `message` delivered: show it outgoing in this thread and incoming in the recipient's view.
    fn message_sent(&mut self, to: String, text: String, now: Instant) {
        if !self.has_recent_message(&to, true, &text) {
            self.end_prose(now);
            self.close_stretch(now);
            self.push(
                Block::Message {
                    peer: to.clone(),
                    outgoing: true,
                    text: text.clone(),
                },
                true,
            );
        }
        if to == "parent" {
            self.to_parent.push(text);
        } else if let Some(agent) = self.agents.values_mut().find(|a| a.name == to)
            && !agent.session.has_recent_message("parent", false, &text)
        {
            agent.session.end_prose(now);
            agent.session.close_stretch(now);
            agent.session.push(
                Block::Message {
                    peer: "parent".to_owned(),
                    outgoing: false,
                    text,
                },
                true,
            );
        }
    }

    /// The same directional message is already among the last few items.
    fn has_recent_message(&self, peer: &str, outgoing: bool, text: &str) -> bool {
        self.items.iter().rev().take(50).any(|it| {
            matches!(
                &it.block,
                Block::Message { peer: p, outgoing: o, text: t }
                    if p == peer && *o == outgoing && t == text
            )
        })
    }

    /// What woke this idle thread. Job completions already arrived as events, and messages
    /// as their sender's `message` call, so mostly reports and failures add rows here.
    pub fn apply_wakeup(&mut self, wake: &Wakeup) {
        self.rev += 1;
        for job in &wake.jobs {
            let text = job_row(&job.command, job.exit_code, job.duration_ms);
            let failed = job.exit_code != Some(0);
            self.push(Block::Job { text, failed }, true);
        }
        for lp in &wake.loops {
            let every = chicken_core::loops::format_interval(lp.interval_secs);
            let text = format!(
                "loop every {every} · {}",
                one_line(&lp.prompt, 72)
            );
            self.push(Block::Job { text, failed: false }, true);
        }
        for item in &wake.inbox {
            match item {
                InboxItem::Finished { from, .. } => {
                    let text = format!("{from} finished");
                    self.push(Block::Status { text, failed: false }, true);
                }
                // Stopped by the user: not a failure; it stays and can be messaged.
                InboxItem::Failed { from, error }
                    if error.contains("stopped") || error.contains("interrupted") =>
                {
                    let text = format!("{from} stopped");
                    self.push(Block::Status { text, failed: false }, true);
                }
                InboxItem::Failed { from, error } => {
                    if let Some(agent) = self.agents.values_mut().find(|a| a.name == *from) {
                        agent.failed = Some(one_line(error, 100));
                    }
                    let text = format!("{from} failed: {}", one_line(error, 100));
                    self.push(Block::Status { text, failed: true }, true);
                }
                InboxItem::Message { from, text } => {
                    let text = clean(text);
                    // Fallback when a message arrived without a live MessageSent event.
                    if !self.has_recent_message(from, false, &text) {
                        self.push(
                            Block::Message {
                                peer: from.clone(),
                                outgoing: false,
                                text,
                            },
                            true,
                        );
                    }
                }
                // Live `AgentEvent::QuestionAnswered` already pushed the `Block::Question`.
                InboxItem::Question { .. } => {}
            }
        }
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

    /// Rebuild the visible conversation, not the model's full input. Returns how many user
    /// images it had, so new attachments continue the numbering.
    pub fn restore(&mut self, history: &[HistoryItem]) -> usize {
        let now = Instant::now();
        let mut images = 0;
        let mut pending_calls = HashMap::new();
        let mut ask_calls: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for item in history {
            match item {
                HistoryItem::User {
                    source,
                    text,
                    images: imgs,
                    audio,
                    questions,
                } => {
                    if !questions.is_empty() {
                        self.close_stretch(now);
                        for resp in questions {
                            self.push(question_block(resp), true);
                        }
                    }
                    // A notification isn't a new speaker and shouldn't split a tool receipt.
                    let source = if imgs.is_empty() && audio.is_empty() {
                        *source
                    } else {
                        UserSource::Human
                    };
                    let Some(block) = restored_input(source, text) else { continue };
                    if matches!(block, Block::User(_)) {
                        self.promote_final_answer();
                    }
                    self.close_stretch(now);
                    self.push(block, true);
                    for image in imgs {
                        images += 1;
                        let label = match &image.label {
                            Some(l) if l.starts_with("Image #") => format!("[{l}]"),
                            _ => format!("[Image #{images}]"),
                        };
                        self.push_image(image, label);
                    }
                }
                HistoryItem::AssistantMessage { text, phase, .. } => {
                    self.close_stretch(now);
                    let voice = Voice::from_phase(phase.as_deref());
                    self.push(Block::Assistant(clean(text), voice), true);
                }
                HistoryItem::ToolCall {
                    call_id, name, arguments, ..
                } => {
                    if name == "ask" {
                        ask_calls.insert(call_id.as_str());
                        continue;
                    }
                    let (kind, targets) = activity::from_call(name, arguments);
                    let mut step = Step::new(None, name, now);
                    step.base = kind;
                    step.targets = targets;
                    step.paths = activity::paths_from_call(name, arguments);
                    step.command = activity::command_from_call(name, arguments);
                    if name == "code" {
                        let code_src = serde_json::from_str::<serde_json::Value>(arguments)
                            .ok()
                            .and_then(|v| v.get("code").and_then(|c| c.as_str()).map(str::to_owned))
                            .unwrap_or_else(|| arguments.clone());
                        let hint = activity::code_preview(&code_src);
                        if !hint.is_empty() {
                            step.code_hint = Some(hint);
                        }
                    }
                    step.ended = Some(now);
                    step.outcome = if step.command.is_some() { Outcome::Unknown } else { Outcome::Ok };
                    pending_calls.insert(call_id, self.add_step(step));
                }
                HistoryItem::ToolOutput { call_id, output, .. } => {
                    if ask_calls.remove(call_id.as_str()) {
                        // Legacy blocking-ask logs stored the Q&A summary directly in ToolOutput.
                        let trimmed = output.trim();
                        if trimmed.starts_with("Question sent to the user")
                            || trimmed.starts_with("Error:")
                        {
                            continue;
                        }
                        self.close_stretch(now);
                        let (entries, outcome) = if trimmed.starts_with("The user dismissed") {
                            (Vec::new(), QuestionOutcome::Skipped)
                        } else {
                            let entries: Vec<_> = trimmed.lines().filter_map(|l| {
                                let (k, v) = l.split_once(": ")?;
                                Some(QuestionEntry { header: None, question: clean(k), answer: clean(v) })
                            }).collect();
                            if entries.is_empty() {
                                continue;
                            }
                            (entries, QuestionOutcome::Answered)
                        };
                        self.push(Block::Question { entries, outcome }, true);
                        continue;
                    }
                    let Some(at) = pending_calls.remove(call_id) else { continue };
                    let step = step_at(&mut self.items, at);
                    let (header, body) = output.split_once('\n').unwrap_or((output, ""));
                    if step.command.is_some() {
                        // The engine prefixes foreground shell output with `exit N · 0.1s`.
                        // A missing result or a background notification isn't a passing check.
                        let (status, dur_str) = header
                            .split_once(" · ")
                            .map_or((header, None), |(s, d)| (s, Some(d)));
                        if let Some(ms) = dur_str.and_then(parse_restored_duration_ms) {
                            step.restored_run_ms = Some(ms);
                        }
                        step.no_match = step.kind() == StepKind::Search
                            && status == "exit 1"
                            && body.trim() == "(no output)";
                        step.outcome = if status == "exit 0" || step.no_match {
                            Outcome::Ok
                        } else if status.starts_with("exit ") || status == "killed by a signal" {
                            step.error_hint = activity::error_hint_line(body);
                            Outcome::Failed(one_line(status, 60))
                        } else if let Some(error) = header.strip_prefix("Error: ") {
                            step.error_hint = activity::error_hint_line(output);
                            Outcome::Failed(one_line(error, 60))
                        } else {
                            Outcome::Unknown
                        };
                    } else if let Some(error) = header.strip_prefix("Error: ").or_else(|| {
                        header.strip_prefix("Patch failed:").filter(|_| step.kind() == StepKind::Edit)
                    }) {
                        step.outcome = Outcome::Failed(one_line(error, 60));
                        step.error_hint = activity::error_hint_line(output);
                    } else if step.kind() == StepKind::Edit {
                        let paths = activity::edited_paths(output);
                        if !paths.is_empty() {
                            if step.targets.is_empty() {
                                step.targets.extend(paths.iter().map(|p| activity::file_name(p)));
                            }
                            step.paths = paths;
                        }
                        step.diffstat = activity::edit_diffstat(output);
                        step.outcome = Outcome::Ok;
                    }
                }
                _ => {}
            }
        }
        self.close_stretch(now);
        self.promote_final_answer();
        self.rev += 1;
        images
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
        self.patch_counters.clear();
    }
}

/// How the engine signs a parent's message to a subagent.
const PARENT_PREFIX: &str = "[message from parent]: ";

/// `to` and `text` of a `message` call's JSON arguments.
fn parse_message(args: &str) -> Option<(String, String)> {
    let v: serde_json::Value = serde_json::from_str(args).ok()?;
    Some((v.get("to")?.as_str()?.to_owned(), clean(v.get("text")?.as_str()?)))
}

/// Parse recorded shell duration strings like `2.4s`, `14s`, or `450ms` back to milliseconds.
fn parse_restored_duration_ms(s: &str) -> Option<u64> {
    let s = s.trim();
    if let Some(ms) = s.strip_suffix("ms") {
        return ms.trim().parse::<u64>().ok();
    }
    if let Some(secs) = s.strip_suffix('s') {
        let val = secs.trim().parse::<f64>().ok()?;
        if val.is_finite() && val >= 0.0 {
            return Some((val * 1000.0).round() as u64);
        }
    }
    None
}
