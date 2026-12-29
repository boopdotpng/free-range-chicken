use crate::patch::{FileDelta, apply_patch_serialized, lock_paths, patch_paths};
use crate::security::{self, FenceMode};
use crate::session::SessionStore;
use crate::types::{ActivityCategory, AgentEvent, ImageAttachment, QuestionResponse, QuestionSpec};
use anyhow::{Context, Result, anyhow, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use chicken_mcp::McpManager;
use globset::GlobBuilder;
use ignore::WalkBuilder;
use regex::RegexBuilder;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{Mutex, Notify, mpsc, watch};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BashResult {
    pub exit: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub duration_ms: u64,
    pub log: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ReadResult {
    pub text: String,
    pub image: Option<ImageAttachment>,
    pub was_duplicate: bool,
}

#[derive(Debug, Clone)]
pub struct JobNotification {
    pub job_id: String,
    pub command: String,
    pub exit_code: Option<i32>,
    pub duration_ms: u64,
    pub tail: String,
    pub log_path: String,
}

type JobExit = Option<(Option<i32>, u64)>;

struct LiveJob {
    id: String,
    command: String,
    started: Instant,
    log_path: PathBuf,
    stdin: Mutex<Option<ChildStdin>>,
    stdout_buf: Arc<Mutex<Vec<u8>>>,
    stderr_buf: Arc<Mutex<Vec<u8>>>,
    done: Arc<Mutex<JobExit>>,
    kill_tx: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    /// Who hears about completion: the engine that started the job, or whoever adopted it.
    /// Held while sending so a handover can't lose a notification.
    owner: std::sync::Mutex<mpsc::UnboundedSender<JobNotification>>,
}

pub struct JobTable {
    jobs: Mutex<HashMap<String, Arc<LiveJob>>>,
    seq: AtomicU64,
    notify: Arc<Notify>,
}

impl Default for JobTable {
    fn default() -> Self {
        Self {
            jobs: Mutex::new(HashMap::new()),
            seq: AtomicU64::new(1),
            notify: Arc::new(Notify::new()),
        }
    }
}

impl JobTable {
    pub fn notify(&self) -> Arc<Notify> {
        self.notify.clone()
    }

    /// Snapshot of a single job's status: `None` if unknown, else `Some((running, exit_code, duration_ms))`.
    pub async fn job_status(&self, id: &str) -> Option<(bool, Option<i32>, u64)> {
        let job = self.jobs.lock().await.get(id).cloned()?;
        let done = *job.done.lock().await;
        match done {
            None => Some((true, None, job.started.elapsed().as_millis() as u64)),
            Some((exit, dur)) => Some((false, exit, dur)),
        }
    }

    /// IDs of jobs currently still running.
    pub async fn running_job_ids(&self) -> Vec<String> {
        let jobs: Vec<Arc<LiveJob>> = self.jobs.lock().await.values().cloned().collect();
        let mut out = Vec::new();
        for j in jobs {
            if j.done.lock().await.is_none() {
                out.push(j.id.clone());
            }
        }
        out
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ReadCacheKey {
    path: PathBuf,
    start: usize,
    end: usize,
}

struct ReadCacheEntry {
    mtime: SystemTime,
}

tokio::task_local! {
    /// The tool call being executed, so activity events can name it.
    pub static CALL_ID: String;
}

pub(crate) fn current_call_id() -> Option<String> {
    CALL_ID.try_with(Clone::clone).ok()
}

pub struct SubagentReport {
    /// How the model addresses this subagent in `message`, e.g. `agent-1`.
    pub name: String,
    /// The subagent's final message (for a background start, a note that it started).
    pub text: String,
    /// Its full readable thread, for a parent that wants more than the final message.
    pub transcript: PathBuf,
}

pub struct SubagentRequest<'a> {
    pub prompt: String,
    pub fork: Option<bool>,
    pub effort: Option<String>,
    /// Return as soon as it starts; its report arrives later like a finished job.
    pub background: bool,
    /// The parent's `Agent` activity; child events are forwarded under it.
    pub activity_id: String,
    /// Resolves when the parent is interrupted.
    pub cancelled: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>>,
}

pub struct WaitRequest<'a> {
    pub job: Option<String>,
    pub agent: Option<String>,
    pub timeout_ms: Option<u64>,
    /// Resolves when the caller is interrupted.
    pub cancelled: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>>,
}

pub struct AskRequest<'a> {
    pub questions: Vec<QuestionSpec>,
    /// Resolves when the caller is interrupted.
    pub cancelled: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>>,
}

pub struct LoopRequest {
    pub action: String,
    pub interval: Option<String>,
    pub prompt: Option<String>,
    pub max_runs: Option<u64>,
    pub id: Option<String>,
}

/// Callback interface for `agent()`, `message()`, `wait()`, `ask()`, and `loop()` so the
/// ToolBroker stays cleanly decoupled from the outer AgentEngine recursion.
#[async_trait::async_trait]
pub trait EngineHooks: Send + Sync {
    async fn run_subagent(&self, req: SubagentRequest<'_>) -> Result<SubagentReport>;
    /// Deliver `text` to a subagent by name, or to `"parent"` from a subagent. Never blocks.
    async fn send_message(&self, to: &str, text: String) -> Result<String>;
    /// Suspend until a background job finishes, a subagent finishes/messages, a user steer arrives,
    /// `timeout_ms` elapses, or the turn is cancelled.
    async fn wait_for(&self, req: WaitRequest<'_>) -> Result<Value>;
    /// Present structured multiple-choice questions to the interactive user and await their response.
    async fn ask_user(&self, req: AskRequest<'_>) -> Result<QuestionResponse>;
    /// Add, list, or cancel recurring wakeup loops on the main thread.
    async fn loop_control(&self, req: LoopRequest) -> Result<Value>;
}

pub struct ToolBroker {
    pub cwd: PathBuf,
    pub session: Arc<Mutex<SessionStore>>,
    pub mcp: Arc<McpManager>,
    pub events_tx: mpsc::UnboundedSender<AgentEvent>,
    pub job_done_tx: mpsc::UnboundedSender<JobNotification>,
    /// Shared by a parent and its subagents, so job IDs are unique across the tree and a job
    /// outlives the subagent that started it.
    job_table: Arc<JobTable>,
    read_cache: Mutex<HashMap<ReadCacheKey, ReadCacheEntry>>,
    current_turn: AtomicU64,
    pub duplicate_reads_this_turn: AtomicU64,
    pub tool_calls_this_turn: AtomicU64,
    pub tool_errors_this_turn: AtomicU64,
    hooks: Mutex<Option<Arc<dyn EngineHooks>>>,
    /// Bumped on every user interrupt; foreground work started under an older value aborts.
    cancel_tx: watch::Sender<u64>,
    pub stats: TurnStats,
    /// Chicken home directory (to protect `auth.json` / `trusted.json` while allowing session logs).
    chicken_home: PathBuf,
    /// Live fence mode shared across parent and subagents so `/yolo` takes effect mid-session.
    fence: Arc<std::sync::Mutex<FenceMode>>,
}

/// Per-user-turn counters for the end-of-turn receipt.
#[derive(Default)]
pub struct TurnStats {
    pub reads: AtomicU64,
    pub edits: AtomicU64,
    pub lines_added: AtomicU64,
    pub lines_removed: AtomicU64,
    pub commands: AtomicU64,
    pub searches: AtomicU64,
    pub mcp_calls: AtomicU64,
    pub subagents: AtomicU64,
}

impl TurnStats {
    pub fn reset(&self) {
        for a in [
            &self.reads,
            &self.edits,
            &self.lines_added,
            &self.lines_removed,
            &self.commands,
            &self.searches,
            &self.mcp_calls,
            &self.subagents,
        ] {
            a.store(0, Ordering::SeqCst);
        }
    }

    /// e.g. "3 reads · 2 edits (+84/-12) · 1 command"
    pub fn summary(&self) -> String {
        let g = |a: &AtomicU64| a.load(Ordering::SeqCst);
        let plural =
            |n: u64, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
        let mut parts = Vec::new();
        if g(&self.reads) > 0 {
            parts.push(plural(g(&self.reads), "read", "reads"));
        }
        if g(&self.searches) > 0 {
            parts.push(plural(g(&self.searches), "search", "searches"));
        }
        if g(&self.edits) > 0 {
            parts.push(format!(
                "{} (+{}/-{})",
                plural(g(&self.edits), "edit", "edits"),
                g(&self.lines_added),
                g(&self.lines_removed)
            ));
        }
        if g(&self.commands) > 0 {
            parts.push(plural(g(&self.commands), "command", "commands"));
        }
        if g(&self.mcp_calls) > 0 {
            parts.push(plural(g(&self.mcp_calls), "MCP call", "MCP calls"));
        }
        if g(&self.subagents) > 0 {
            parts.push(plural(g(&self.subagents), "subagent", "subagents"));
        }
        parts.join(" · ")
    }
}

impl ToolBroker {
    pub fn new(
        cwd: PathBuf,
        session: Arc<Mutex<SessionStore>>,
        mcp: Arc<McpManager>,
        events_tx: mpsc::UnboundedSender<AgentEvent>,
        job_done_tx: mpsc::UnboundedSender<JobNotification>,
    ) -> Self {
        Self {
            cwd,
            session,
            mcp,
            events_tx,
            job_done_tx,
            job_table: Arc::new(JobTable::default()),
            read_cache: Mutex::new(HashMap::new()),
            current_turn: AtomicU64::new(1),
            duplicate_reads_this_turn: AtomicU64::new(0),
            tool_calls_this_turn: AtomicU64::new(0),
            tool_errors_this_turn: AtomicU64::new(0),
            hooks: Mutex::new(None),
            cancel_tx: watch::channel(0).0,
            stats: TurnStats::default(),
            chicken_home: crate::auth::chicken_home(),
            fence: Arc::new(std::sync::Mutex::new(FenceMode::Standard)),
        }
    }

    pub fn with_fence(
        mut self,
        chicken_home: PathBuf,
        fence: Arc<std::sync::Mutex<FenceMode>>,
    ) -> Self {
        self.chicken_home = chicken_home;
        self.fence = fence;
        self
    }

    pub(crate) fn fence_mode(&self) -> FenceMode {
        *self.fence.lock().unwrap()
    }

    pub fn cancel_gen(&self) -> u64 {
        *self.cancel_tx.borrow()
    }

    /// Abort foreground work (running bash, MCP calls, subagents). Background jobs keep running.
    pub fn cancel_foreground(&self) {
        self.cancel_tx.send_modify(|g| *g += 1);
    }

    /// Resolves when an interrupt happens after generation `since`.
    pub async fn cancelled_since(&self, since: u64) {
        let mut rx = self.cancel_tx.subscribe();
        loop {
            if *rx.borrow_and_update() != since {
                return;
            }
            if rx.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    }

    pub async fn set_hooks(&self, hooks: Arc<dyn EngineHooks>) {
        *self.hooks.lock().await = Some(hooks);
    }

    pub fn begin_turn(&self, turn: u64) {
        self.current_turn.store(turn, Ordering::SeqCst);
        self.duplicate_reads_this_turn.store(0, Ordering::SeqCst);
        self.tool_calls_this_turn.store(0, Ordering::SeqCst);
        self.tool_errors_this_turn.store(0, Ordering::SeqCst);
    }

    pub async fn clear_read_cache(&self) {
        self.read_cache.lock().await.clear();
    }

    /// Share `table` with another broker (a subagent shares its parent's).
    pub fn with_job_table(mut self, table: Arc<JobTable>) -> Self {
        self.job_table = table;
        self
    }

    pub fn job_table(&self) -> Arc<JobTable> {
        self.job_table.clone()
    }

    /// Redirect completion notices for jobs this broker started to `to`, e.g. when a subagent
    /// finishes and its parent adopts its still-running jobs.
    pub async fn hand_over_jobs(&self, to: &mpsc::UnboundedSender<JobNotification>) -> usize {
        let mut moved = 0;
        for j in self.job_table.jobs.lock().await.values() {
            let mut owner = j.owner.lock().unwrap();
            if owner.same_channel(&self.job_done_tx) {
                *owner = to.clone();
                moved += 1;
            }
        }
        moved
    }

    /// Jobs still running anywhere in this engine's tree.
    pub async fn running_jobs(&self) -> usize {
        let mut n = 0;
        for j in self.job_table.jobs.lock().await.values() {
            n += usize::from(j.done.lock().await.is_none());
        }
        n
    }

    /// `job 3 \`cargo build\` · 2m 10s` for each job still running.
    pub async fn running_job_lines(&self) -> Vec<String> {
        let mut out = Vec::new();
        for j in self.job_table.jobs.lock().await.values() {
            if j.done.lock().await.is_none() {
                let secs = j.started.elapsed().as_secs();
                out.push(format!("job {} `{}` · running {}m {}s", j.id, j.command, secs / 60, secs % 60));
            }
        }
        out.sort();
        out
    }

    pub async fn kill_all_jobs(&self) -> usize {
        let jobs = self.job_table.jobs.lock().await;
        let mut killed = 0;
        for j in jobs.values() {
            if let Some(tx) = j.kill_tx.lock().await.take() {
                let _ = tx.send(());
                killed += 1;
            }
        }
        killed
    }

    pub async fn active_jobs_summary(&self) -> String {
        let jobs = self.job_table.jobs.lock().await;
        let mut lines = Vec::new();
        for j in jobs.values() {
            let done = *j.done.lock().await;
            if done.is_none() {
                lines.push(format!(
                    "- {} (running {}s): {}",
                    j.id,
                    j.started.elapsed().as_secs(),
                    truncate_one_line(&j.command, 80)
                ));
            }
        }
        lines.join("\n")
    }

    fn resolve_path(&self, path: &str) -> PathBuf {
        let pb = PathBuf::from(path);
        if pb.is_absolute() {
            pb
        } else {
            self.cwd.join(pb)
        }
    }

    fn emit_start(
        &self,
        category: ActivityCategory,
        label: impl Into<String>,
        target: Option<String>,
        from_code_mode: bool,
    ) -> (String, Instant) {
        self.tool_calls_this_turn.fetch_add(1, Ordering::SeqCst);
        let id = Uuid::now_v7().to_string();
        let _ = self.events_tx.send(AgentEvent::ToolActivityStarted {
            activity_id: id.clone(),
            call_id: current_call_id(),
            category,
            label: label.into(),
            target,
            from_code_mode,
        });
        (id, Instant::now())
    }

    fn emit_finish(
        &self,
        id: String,
        started: Instant,
        category: ActivityCategory,
        settled_label: impl Into<String>,
        detail: impl Into<String>,
        ok: bool,
        from_code_mode: bool,
    ) {
        if !ok {
            self.tool_errors_this_turn.fetch_add(1, Ordering::SeqCst);
        }
        let _ = self.events_tx.send(AgentEvent::ToolActivityFinished {
            activity_id: id,
            call_id: current_call_id(),
            category,
            settled_label: settled_label.into(),
            detail: detail.into(),
            duration_ms: started.elapsed().as_millis() as u64,
            ok,
            from_code_mode,
        });
    }

    pub async fn read_file(
        &self,
        path: &str,
        start_line: Option<usize>,
        end_line: Option<usize>,
        raw: bool,
        force: bool,
        from_code_mode: bool,
    ) -> Result<ReadResult> {
        let abs = self.resolve_path(path);
        let display = rel_display(&self.cwd, &abs);
        let (aid, started) = self.emit_start(
            ActivityCategory::Read,
            "Reading",
            Some(display.clone()),
            from_code_mode,
        );

        let res = self
            .read_file_inner(&abs, &display, start_line, end_line, raw, force)
            .await;

        match &res {
            Ok(rr) => {
                // Model `read` on an image stays inside the stretch (Option A): only explicit
                // `show()` and MCP tool images push standalone inline blocks to the transcript.
                self.stats.reads.fetch_add(1, Ordering::SeqCst);
                let settled = if rr.was_duplicate {
                    format!("Reread {display}")
                } else {
                    format!("Read {display}")
                };
                self.emit_finish(
                    aid,
                    started,
                    ActivityCategory::Read,
                    settled,
                    truncate_preview(&rr.text, 600),
                    true,
                    from_code_mode,
                );
            }
            Err(e) => {
                self.emit_finish(
                    aid,
                    started,
                    ActivityCategory::Read,
                    format!("Read failed: {display}"),
                    e.to_string(),
                    false,
                    from_code_mode,
                );
            }
        }
        res
    }

    async fn read_file_inner(
        &self,
        abs: &Path,
        display: &str,
        start_line: Option<usize>,
        end_line: Option<usize>,
        raw: bool,
        force: bool,
    ) -> Result<ReadResult> {
        security::check_path(abs, &self.chicken_home, self.fence_mode())?;
        let meta = fs::metadata(abs).with_context(|| format!("cannot stat '{}'", display))?;
        if meta.is_dir() {
            let mut entries = Vec::new();
            for e in fs::read_dir(abs)?.flatten() {
                let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
                let mut name = e.file_name().to_string_lossy().to_string();
                if is_dir {
                    name.push('/');
                }
                entries.push(name);
            }
            entries.sort();
            return Ok(ReadResult {
                text: format!(
                    "[directory {display}: {} entries]\n{}",
                    entries.len(),
                    entries.join("\n")
                ),
                image: None,
                was_duplicate: false,
            });
        }

        if let Some(mime) = image_mime_for_path(abs) {
            let bytes = fs::read(abs)?;
            let b64 = BASE64.encode(&bytes);
            let img = ImageAttachment {
                path: abs.display().to_string(),
                mime_type: mime.to_string(),
                data_base64: b64,
                label: Some(display.to_string()),
            };
            return Ok(ReadResult {
                text: format!(
                    "[image attached: {display} ({mime}, {} bytes)]",
                    bytes.len()
                ),
                image: Some(img),
                was_duplicate: false,
            });
        }

        let s = start_line.unwrap_or(1).max(1);
        if end_line.is_some_and(|end| end < s) {
            bail!("end line must be at least the start line ({s})");
        }

        // For raw full-file reads (JS `read(p)` without range), preserve exact bytes directly.
        if raw && start_line.is_none() && end_line.is_none() {
            let content = fs::read_to_string(abs)
                .with_context(|| format!("failed reading UTF-8 text from '{}'", display))?;
            return Ok(ReadResult {
                text: content,
                image: None,
                was_duplicate: false,
            });
        }

        // Stream line-by-line so ranged reads of huge files don't allocate a `Vec` of every line.
        let want_end = match end_line {
            Some(end) => end,
            None if raw => usize::MAX,
            None => s.saturating_add(1999),
        };
        let file = fs::File::open(abs)
            .with_context(|| format!("failed opening '{}'", display))?;
        let mut reader = BufReader::with_capacity(64 * 1024, file);
        let mut buf = String::new();
        let mut total = 0usize;
        let mut collected: Vec<String> = Vec::new();
        loop {
            buf.clear();
            let n = reader
                .read_line(&mut buf)
                .with_context(|| format!("failed reading UTF-8 text from '{}'", display))?;
            if n == 0 {
                break;
            }
            total += 1;
            if total >= s && total <= want_end {
                if raw {
                    collected.push(buf.clone());
                } else {
                    let trimmed = buf
                        .strip_suffix('\n')
                        .unwrap_or(&buf);
                    let trimmed = trimmed.strip_suffix('\r').unwrap_or(trimmed);
                    collected.push(trimmed.to_owned());
                }
            }
        }
        let e = want_end.min(total);

        let canon = fs::canonicalize(abs).unwrap_or_else(|_| abs.to_path_buf());
        let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        let cache_key = ReadCacheKey {
            path: canon,
            start: s,
            end: e,
        };

        // Repeat reads are the model's call; they are only counted, for local diagnostics.
        let was_duplicate = !force
            && !raw
            && self
                .read_cache
                .lock()
                .await
                .get(&cache_key)
                .is_some_and(|entry| entry.mtime == mtime);
        if was_duplicate {
            self.duplicate_reads_this_turn
                .fetch_add(1, Ordering::SeqCst);
        }

        if !force && !raw {
            self.read_cache
                .lock()
                .await
                .insert(cache_key, ReadCacheEntry { mtime });
        }

        if raw {
            return Ok(ReadResult {
                text: collected.concat(),
                image: None,
                was_duplicate: false,
            });
        }

        let mut out = format!("=== {display} (lines {s}-{e} of {total}) ===\n");
        if total > 0 && s <= total {
            for (offset, l) in collected.iter().enumerate() {
                let idx = s + offset;
                out.push_str(&format!("{idx:>5}| {l}\n"));
            }
        }
        if e < total {
            out.push_str(&format!(
                "[{} more lines; read again with start_line {} to continue]\n",
                total - e,
                e + 1
            ));
        }
        Ok(ReadResult {
            text: out,
            image: None,
            was_duplicate,
        })
    }

    pub async fn write_file(
        &self,
        path: &str,
        content: &str,
        from_code_mode: bool,
    ) -> Result<Value> {
        let abs = self.resolve_path(path);
        let display = rel_display(&self.cwd, &abs);
        let (aid, started) = self.emit_start(
            ActivityCategory::Write,
            "Writing",
            Some(display.clone()),
            from_code_mode,
        );
        // Same per-path lock as `edit`, so a write never interleaves with a patch to the file.
        let _guard = lock_paths([abs.clone()]).await;
        let res = (|| -> Result<Value> {
            security::check_path(&abs, &self.chicken_home, self.fence_mode())?;
            if let Some(p) = abs.parent() {
                fs::create_dir_all(p)?;
            }
            fs::write(&abs, content)?;
            Ok(json!({
                "path": display,
                "bytes": content.len(),
                "lines": content.lines().count()
            }))
        })();
        match &res {
            Ok(v) => {
                self.invalidate_path_cache(&abs).await;
                self.stats.edits.fetch_add(1, Ordering::SeqCst);
                self.stats
                    .lines_added
                    .fetch_add(content.lines().count() as u64, Ordering::SeqCst);
                self.emit_finish(
                    aid,
                    started,
                    ActivityCategory::Write,
                    format!("Wrote {display} ({} lines)", content.lines().count()),
                    v.to_string(),
                    true,
                    from_code_mode,
                );
            }
            Err(e) => {
                self.emit_finish(
                    aid,
                    started,
                    ActivityCategory::Write,
                    format!("Write failed: {display}"),
                    e.to_string(),
                    false,
                    from_code_mode,
                );
            }
        }
        res
    }

    pub async fn edit_patch(
        &self,
        patch_text: &str,
        from_code_mode: bool,
    ) -> Result<Vec<FileDelta>> {
        let (aid, started) =
            self.emit_start(ActivityCategory::Edit, "Editing", None, from_code_mode);
        let res = async {
            let mode = self.fence_mode();
            for p in patch_paths(&self.cwd, patch_text) {
                security::check_path(&p, &self.chicken_home, mode)?;
            }
            // Serialized per path across the parent and every subagent; matched against current
            // disk contents and re-checked just before each file is replaced.
            apply_patch_serialized(&self.cwd, patch_text).await
        }
        .await;
        match &res {
            Ok(deltas) => {
                let total_add: usize = deltas.iter().map(|d| d.added).sum();
                let total_rem: usize = deltas.iter().map(|d| d.removed).sum();
                self.stats
                    .edits
                    .fetch_add(deltas.len() as u64, Ordering::SeqCst);
                self.stats
                    .lines_added
                    .fetch_add(total_add as u64, Ordering::SeqCst);
                self.stats
                    .lines_removed
                    .fetch_add(total_rem as u64, Ordering::SeqCst);
                for d in deltas {
                    for p in std::iter::once(&d.path).chain(&d.from) {
                        let abs = self.resolve_path(p);
                        self.invalidate_path_cache(&abs).await;
                    }
                }
                let settled = if deltas.len() == 1 {
                    format!("Edited {} (+{total_add} -{total_rem})", deltas[0].path)
                } else {
                    format!("Edited {} files (+{total_add} -{total_rem})", deltas.len())
                };
                let detail = deltas
                    .iter()
                    .map(|d| format!("{} {} (+{} -{})", d.action, d.path, d.added, d.removed))
                    .collect::<Vec<_>>()
                    .join("\n");
                self.emit_finish(
                    aid,
                    started,
                    ActivityCategory::Edit,
                    settled,
                    detail,
                    true,
                    from_code_mode,
                );
            }
            Err(e) => {
                self.emit_finish(
                    aid,
                    started,
                    ActivityCategory::Edit,
                    "Patch failed",
                    e.to_string(),
                    false,
                    from_code_mode,
                );
            }
        }
        res
    }

    async fn invalidate_path_cache(&self, abs: &Path) {
        let canon = fs::canonicalize(abs).unwrap_or_else(|_| abs.to_path_buf());
        self.read_cache
            .lock()
            .await
            .retain(|k, _| k.path != canon && k.path != abs);
    }

    pub async fn glob_files(
        &self,
        pattern: &str,
        root: Option<&str>,
        from_code_mode: bool,
    ) -> Result<Vec<String>> {
        let base = root
            .map(|r| self.resolve_path(r))
            .unwrap_or_else(|| self.cwd.clone());
        let (aid, started) = self.emit_start(
            ActivityCategory::Search,
            "Searching",
            Some(pattern.to_string()),
            from_code_mode,
        );
        self.stats.searches.fetch_add(1, Ordering::SeqCst);
        let pat = pattern.to_string();
        let cwd = self.cwd.clone();
        let chicken_home = self.chicken_home.clone();
        let fence = self.fence_mode();
        let res = tokio::task::spawn_blocking(move || -> Result<Vec<String>> {
            security::check_path(&base, &chicken_home, fence)?;
            if !base.exists() {
                bail!("path not found: {}", base.display());
            }
            let matcher = Arc::new(
                GlobBuilder::new(&pat)
                    .literal_separator(false)
                    .build()?
                    .compile_matcher(),
            );
            let protected = Arc::new(security::ProtectedMatcher::for_root(
                &base,
                &chicken_home,
                fence,
            ));
            let wants_hidden = pat.starts_with('.') || pat.contains("/.");
            let has_sep = pat.contains('/');
            let base = Arc::new(base);
            let cwd = Arc::new(cwd);
            let found = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
            let count = Arc::new(AtomicUsize::new(0));
            const MAX_GLOB_HITS: usize = 5000;

            WalkBuilder::new(base.as_ref())
                .hidden(!wants_hidden)
                .build_parallel()
                .run(|| {
                    let matcher = matcher.clone();
                    let protected = protected.clone();
                    let base = base.clone();
                    let cwd = cwd.clone();
                    let found = found.clone();
                    let count = count.clone();
                    Box::new(move |entry| {
                        use ignore::WalkState;
                        if count.load(Ordering::Relaxed) >= MAX_GLOB_HITS {
                            return WalkState::Quit;
                        }
                        let Ok(entry) = entry else {
                            return WalkState::Continue;
                        };
                        let Some(ft) = entry.file_type() else {
                            return WalkState::Continue;
                        };
                        if !ft.is_file() {
                            return WalkState::Continue;
                        }
                        let path = entry.path();
                        let rel_base = rel_display(&base, path);
                        let rel_cwd = rel_display(&cwd, path);
                        let matched = matcher.is_match(&rel_base)
                            || matcher.is_match(&rel_cwd)
                            || (!has_sep
                                && path
                                    .file_name()
                                    .map(|n| matcher.is_match(n))
                                    .unwrap_or(false));
                        if !matched {
                            return WalkState::Continue;
                        }
                        if protected.is_protected(path, ft.is_symlink()) {
                            return WalkState::Continue;
                        }
                        if count.fetch_add(1, Ordering::Relaxed) >= MAX_GLOB_HITS {
                            return WalkState::Quit;
                        }
                        found.lock().unwrap().push(rel_cwd);
                        WalkState::Continue
                    })
                });
            let mut out = std::mem::take(&mut *found.lock().unwrap());
            out.sort();
            out.truncate(MAX_GLOB_HITS);
            Ok(out)
        })
        .await?;

        match &res {
            Ok(list) => self.emit_finish(
                aid,
                started,
                ActivityCategory::Search,
                format!("Found {} files matching `{pattern}`", list.len()),
                list.iter().take(20).cloned().collect::<Vec<_>>().join("\n"),
                true,
                from_code_mode,
            ),
            Err(e) => self.emit_finish(
                aid,
                started,
                ActivityCategory::Search,
                format!("Glob failed: {pattern}"),
                e.to_string(),
                false,
                from_code_mode,
            ),
        }
        res
    }

    pub async fn grep_files(
        &self,
        pattern: &str,
        path: Option<&str>,
        glob_pat: Option<&str>,
        limit: usize,
        from_code_mode: bool,
    ) -> Result<Vec<Value>> {
        let base = path
            .map(|r| self.resolve_path(r))
            .unwrap_or_else(|| self.cwd.clone());
        let (aid, started) = self.emit_start(
            ActivityCategory::Search,
            "Searching",
            Some(pattern.to_string()),
            from_code_mode,
        );
        self.stats.searches.fetch_add(1, Ordering::SeqCst);
        let pat = pattern.to_string();
        let glob_s = glob_pat.map(|s| s.to_string());
        let cwd = self.cwd.clone();
        let chicken_home = self.chicken_home.clone();
        let fence = self.fence_mode();
        let res = tokio::task::spawn_blocking(move || -> Result<Vec<Value>> {
            use grep_regex::RegexMatcher;
            use grep_searcher::sinks::UTF8;
            use grep_searcher::{BinaryDetection, SearcherBuilder};

            security::check_path(&base, &chicken_home, fence)?;
            if !base.exists() {
                bail!("path not found: {}", base.display());
            }
            let re = Arc::new(RegexBuilder::new(&pat).build()?);
            let matcher = Arc::new(RegexMatcher::new(&pat)?);
            let glob_has_sep = glob_s.as_ref().is_some_and(|g| g.contains('/'));
            let gmatch = match glob_s {
                Some(g) => Some(Arc::new(
                    GlobBuilder::new(&g)
                        .literal_separator(false)
                        .build()?
                        .compile_matcher(),
                )),
                None => None,
            };
            let protected = Arc::new(security::ProtectedMatcher::for_root(
                &base,
                &chicken_home,
                fence,
            ));
            let base = Arc::new(base);
            let cwd = Arc::new(cwd);
            let hits = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
            let count = Arc::new(AtomicUsize::new(0));
            let quit = Arc::new(AtomicBool::new(false));

            WalkBuilder::new(base.as_ref())
                .build_parallel()
                .run(|| {
                    let re = re.clone();
                    let matcher = matcher.clone();
                    let gmatch = gmatch.clone();
                    let protected = protected.clone();
                    let base = base.clone();
                    let cwd = cwd.clone();
                    let hits = hits.clone();
                    let count = count.clone();
                    let quit = quit.clone();
                    let mut searcher = SearcherBuilder::new()
                        .binary_detection(BinaryDetection::quit(b'\x00'))
                        .line_number(true)
                        .build();
                    Box::new(move |entry| {
                        use ignore::WalkState;
                        if quit.load(Ordering::Relaxed) {
                            return WalkState::Quit;
                        }
                        let Ok(entry) = entry else {
                            return WalkState::Continue;
                        };
                        let Some(ft) = entry.file_type() else {
                            return WalkState::Continue;
                        };
                        if !ft.is_file() {
                            return WalkState::Continue;
                        }
                        let path = entry.path();
                        let rel = rel_display(&cwd, path);
                        if let Some(gm) = &gmatch {
                            let rel_base = rel_display(&base, path);
                            let matched = gm.is_match(&rel_base)
                                || gm.is_match(&rel)
                                || (!glob_has_sep
                                    && path
                                        .file_name()
                                        .map(|n| gm.is_match(n))
                                        .unwrap_or(false));
                            if !matched {
                                return WalkState::Continue;
                            }
                        }
                        if protected.is_protected(path, ft.is_symlink()) {
                            return WalkState::Continue;
                        }
                        let mut file_hits = Vec::new();
                        let _ = searcher.search_path(
                            matcher.as_ref(),
                            path,
                            UTF8(|line_num, line| {
                                if quit.load(Ordering::Relaxed) {
                                    return Ok(false);
                                }
                                let trimmed = line.trim_end_matches(['\r', '\n']);
                                let snippet = if let Some(m) = re.find(trimmed) {
                                    snippet_around_match(trimmed, m.start(), m.end(), 300)
                                } else {
                                    trimmed.chars().take(300).collect()
                                };
                                file_hits.push(json!({
                                    "file": rel,
                                    "line": line_num,
                                    "text": snippet
                                }));
                                if count.fetch_add(1, Ordering::Relaxed) + 1 >= limit {
                                    quit.store(true, Ordering::Relaxed);
                                    return Ok(false);
                                }
                                Ok(true)
                            }),
                        );
                        if !file_hits.is_empty() {
                            hits.lock().unwrap().extend(file_hits);
                        }
                        if quit.load(Ordering::Relaxed) {
                            WalkState::Quit
                        } else {
                            WalkState::Continue
                        }
                    })
                });
            let mut out = std::mem::take(&mut *hits.lock().unwrap());
            out.sort_by(|a, b| {
                let fa = a["file"].as_str().unwrap_or("");
                let fb = b["file"].as_str().unwrap_or("");
                fa.cmp(fb).then_with(|| {
                    a["line"]
                        .as_u64()
                        .unwrap_or(0)
                        .cmp(&b["line"].as_u64().unwrap_or(0))
                })
            });
            out.truncate(limit);
            Ok(out)
        })
        .await?;

        match &res {
            Ok(hits) => self.emit_finish(
                aid,
                started,
                ActivityCategory::Search,
                format!("Found {} matches for `{pattern}`", hits.len()),
                format!("{} matches", hits.len()),
                true,
                from_code_mode,
            ),
            Err(e) => self.emit_finish(
                aid,
                started,
                ActivityCategory::Search,
                format!("Grep failed: {pattern}"),
                e.to_string(),
                false,
                from_code_mode,
            ),
        }
        res
    }

    /// Execute a shell command with **10s sync-to-async auto-promotion** and full capture logging.
    /// No sandbox, no permission prompts, explicit `exit` code always preserved.
    /// By default stdin is `/dev/null` so tools like `rg` don't hang; set `stdin_pipe: true` to
    /// open a writable stdin pipe for `jobs("input", ...)`.
    pub async fn bash_run(
        &self,
        command: &str,
        cwd_override: Option<&str>,
        timeout_ms: Option<u64>,
        stdin_pipe: bool,
        from_code_mode: bool,
    ) -> Result<BashResult> {
        let dir = cwd_override
            .map(|c| self.resolve_path(c))
            .unwrap_or_else(|| self.cwd.clone());
        let grace = Duration::from_millis(timeout_ms.unwrap_or(10_000));
        let gen0 = self.cancel_gen();
        let short_cmd = truncate_one_line(command, 72);
        let (aid, started) = self.emit_start(
            ActivityCategory::Bash,
            "Running",
            // Enough for a frontend to find the real command behind a `cd …; export …` preamble.
            Some(command.trim().chars().take(600).collect()),
            from_code_mode,
        );

        self.stats.commands.fetch_add(1, Ordering::SeqCst);
        let shell = crate::profile::resolve_shell();
        let mode = self.fence_mode();
        let already_fenced = std::env::var_os("CHICKEN_SANDBOX_ACTIVE").is_some();
        let mut applied_fence = false;
        let mut cmd = {
            #[cfg(target_os = "macos")]
            {
                if mode == FenceMode::Standard && !already_fenced {
                    let user_home = dirs::home_dir()
                        .ok_or_else(|| anyhow!("cannot determine home directory for Seatbelt sandbox"))?;
                    let profile = security::seatbelt_profile(&user_home, &self.chicken_home);
                    let mut c = Command::new("/usr/bin/sandbox-exec");
                    c.args(["-p", &profile, &shell, "-c", command]);
                    applied_fence = true;
                    c
                } else {
                    let mut c = Command::new(&shell);
                    c.arg("-c").arg(command);
                    c
                }
            }
            #[cfg(target_os = "linux")]
            {
                if mode == FenceMode::Standard
                    && !already_fenced
                    && let Some(bwrap) = security::find_bwrap()
                    && let Some(user_home) = dirs::home_dir()
                {
                    let mut c = Command::new(bwrap);
                    c.args(security::bwrap_args(&user_home, &self.chicken_home));
                    c.args(["--", &shell, "-c", command]);
                    applied_fence = true;
                    c
                } else {
                    let mut c = Command::new(&shell);
                    c.arg("-c").arg(command);
                    c
                }
            }
            #[cfg(not(any(target_os = "macos", target_os = "linux")))]
            {
                let mut c = Command::new(&shell);
                c.arg("-c").arg(command);
                c
            }
        };
        if applied_fence {
            cmd.env("CHICKEN_SANDBOX_ACTIVE", "1");
        }
        cmd.current_dir(&dir)
            // Own process group so interrupt/kill takes down the whole tree, not just the shell.
            .process_group(0)
            // Never block on a pager or an interactive editor.
            .env("PAGER", "cat")
            .env("GIT_PAGER", "cat")
            .env("GIT_EDITOR", "true")
            .env("CHICKEN", "1")
            // Strip shell-startup/behavior overrides that can hijack non-interactive bash.
            .env_remove("BASH_ENV")
            .env_remove("ENV")
            .env_remove("CDPATH")
            .env_remove("POSIXLY_CORRECT")
            .env_remove("SHELLOPTS")
            .env_remove("BASHOPTS")
            // Null stdin by default so tools that auto-detect piped stdin (like `rg <pat>` without
            // a path) search the workspace instead of blocking forever waiting for EOF. Opt in via
            // `{stdin: true}` when intending to feed `jobs("input", ...)`.
            .stdin(if stdin_pipe { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child: Child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                self.emit_finish(
                    aid,
                    started,
                    ActivityCategory::Bash,
                    format!("Bash spawn failed: {short_cmd}"),
                    e.to_string(),
                    false,
                    from_code_mode,
                );
                return Err(e.into());
            }
        };

        let pgid = child.id();
        let stdin = child.stdin.take();
        let mut stdout = child.stdout.take().unwrap();
        let mut stderr = child.stderr.take().unwrap();

        let stdout_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let stderr_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let live_log: Arc<std::sync::Mutex<Option<fs::File>>> =
            Arc::new(std::sync::Mutex::new(None));
        let fg_tail = Arc::new(std::sync::Mutex::new(LiveTail::new(
            aid.clone(),
            current_call_id(),
            self.events_tx.clone(),
        )));

        let out_clone = stdout_buf.clone();
        let out_log = live_log.clone();
        let out_tail = fg_tail.clone();
        let out_task = tokio::spawn(async move {
            let mut chunk = [0u8; 8192];
            while let Ok(n) = stdout.read(&mut chunk).await {
                if n == 0 {
                    break;
                }
                let slice = &chunk[..n];
                out_clone.lock().await.extend_from_slice(slice);
                if let Ok(mut f) = out_log.lock()
                    && let Some(file) = f.as_mut()
                {
                    use std::io::Write as _;
                    let _ = file.write_all(slice);
                    let _ = file.flush();
                }
                if let Ok(mut t) = out_tail.lock() {
                    t.push(slice);
                }
            }
        });

        let err_clone = stderr_buf.clone();
        let err_log = live_log.clone();
        let err_tail = fg_tail.clone();
        let err_task = tokio::spawn(async move {
            let mut chunk = [0u8; 8192];
            while let Ok(n) = stderr.read(&mut chunk).await {
                if n == 0 {
                    break;
                }
                let slice = &chunk[..n];
                err_clone.lock().await.extend_from_slice(slice);
                if let Ok(mut f) = err_log.lock()
                    && let Some(file) = f.as_mut()
                {
                    use std::io::Write as _;
                    let _ = file.write_all(slice);
                    let _ = file.flush();
                }
                if let Ok(mut t) = err_tail.lock() {
                    t.push(slice);
                }
            }
        });

        let wait_res = tokio::select! {
            r = tokio::time::timeout(grace, child.wait()) => r,
            _ = self.cancelled_since(gen0) => {
                if let Ok(mut t) = fg_tail.lock() {
                    t.stop();
                }
                kill_process_group(pgid);
                let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
                let _ = tokio::time::timeout(Duration::from_millis(300), out_task).await;
                let _ = tokio::time::timeout(Duration::from_millis(300), err_task).await;
                let out_str = String::from_utf8_lossy(&stdout_buf.lock().await).to_string();
                let err_str = String::from_utf8_lossy(&stderr_buf.lock().await).to_string();
                self.emit_finish(
                    aid,
                    started,
                    ActivityCategory::Bash,
                    format!("Interrupted `{short_cmd}`"),
                    clip_shell_output(&out_str, &err_str, 600),
                    false,
                    from_code_mode,
                );
                bail!(
                    "interrupted by user after {}ms\n{}",
                    started.elapsed().as_millis(),
                    clip_shell_output(&out_str, &err_str, 2000)
                );
            }
        };

        if let Ok(mut t) = fg_tail.lock() {
            t.stop();
        }

        match wait_res {
            Ok(Ok(status)) => {
                let _ = tokio::time::timeout(Duration::from_millis(500), out_task).await;
                let _ = tokio::time::timeout(Duration::from_millis(500), err_task).await;
                let duration_ms = started.elapsed().as_millis() as u64;
                let out_str = String::from_utf8_lossy(&stdout_buf.lock().await).to_string();
                let mut err_str = String::from_utf8_lossy(&stderr_buf.lock().await).to_string();
                let exit = status.code();
                #[cfg(unix)]
                let signal = std::os::unix::process::ExitStatusExt::signal(&status);
                #[cfg(not(unix))]
                let signal: Option<i32> = None;
                let ok = exit == Some(0);
                if !ok
                    && let Some(hint) =
                        security::bash_fence_hint(command, &err_str, &self.chicken_home, mode)
                {
                    if !err_str.is_empty() && !err_str.ends_with('\n') {
                        err_str.push('\n');
                    }
                    err_str.push_str(hint);
                    err_str.push('\n');
                }
                let combined = format!(
                    "$ {command}\n[exit={:?} signal={:?} | {duration_ms}ms]\n--- stdout ---\n{out_str}\n--- stderr ---\n{err_str}\n",
                    exit, signal
                );
                let log_path = self.session.lock().await.save_log("bash", &combined);
                let settled = if ok {
                    format!("Ran `{short_cmd}`")
                } else if let Some(sig) = signal {
                    format!("`{short_cmd}` killed by signal {sig}")
                } else {
                    format!("`{short_cmd}` exited {}", exit.unwrap_or(-1))
                };
                self.emit_finish(
                    aid,
                    started,
                    ActivityCategory::Bash,
                    settled,
                    clip_shell_output(&out_str, &err_str, 1200),
                    ok,
                    from_code_mode,
                );
                Ok(BashResult {
                    exit,
                    signal,
                    stdout: out_str,
                    stderr: err_str,
                    duration_ms,
                    log: log_path.display().to_string(),
                    job_id: None,
                })
            }
            Ok(Err(e)) => {
                self.emit_finish(
                    aid,
                    started,
                    ActivityCategory::Bash,
                    format!("Bash wait failed: {short_cmd}"),
                    e.to_string(),
                    false,
                    from_code_mode,
                );
                Err(e.into())
            }
            Err(_) => {
                // Exceeded grace window: auto-promote to a reactive background job!
                let seq = self.job_table.seq.fetch_add(1, Ordering::SeqCst);
                let job_id = format!("job_{seq}");
                let log_path = self
                    .session
                    .lock()
                    .await
                    .logs_dir
                    .join(format!("{job_id}.log"));
                // Seed the live log file immediately with whatever has already streamed so
                // clicking the background job in the TUI shows live output right away.
                if let Ok(mut f) = fs::OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(true)
                    .open(&log_path)
                {
                    use std::io::Write as _;
                    let _ = writeln!(f, "$ {command}");
                    {
                        let ob = stdout_buf.lock().await;
                        if !ob.is_empty() {
                            let _ = f.write_all(&ob);
                        }
                    }
                    {
                        let eb = stderr_buf.lock().await;
                        if !eb.is_empty() {
                            let _ = f.write_all(&eb);
                        }
                    }
                    let _ = f.flush();
                    *live_log.lock().unwrap() = Some(f);
                }
                let done_slot = Arc::new(Mutex::new(None));
                let (kill_tx, mut kill_rx) = tokio::sync::oneshot::channel();

                let job = Arc::new(LiveJob {
                    id: job_id.clone(),
                    command: command.to_string(),
                    started,
                    log_path: log_path.clone(),
                    stdin: Mutex::new(stdin),
                    stdout_buf: stdout_buf.clone(),
                    stderr_buf: stderr_buf.clone(),
                    done: done_slot.clone(),
                    kill_tx: Mutex::new(Some(kill_tx)),
                    owner: std::sync::Mutex::new(self.job_done_tx.clone()),
                });
                self.job_table.jobs.lock().await.insert(job_id.clone(), job.clone());
                let _ = self.events_tx.send(AgentEvent::BackgroundJobStarted {
                    job_id: job_id.clone(),
                    command: command.to_string(),
                    log_path: log_path.display().to_string(),
                });

                let cmd_owned = command.to_string();
                let jid = job_id.clone();
                let lp = log_path.clone();
                let out_b = stdout_buf.clone();
                let err_b = stderr_buf.clone();
                let ev_tx = self.events_tx.clone();
                let job_for_task = job.clone();
                let live_log_for_task = live_log.clone();
                let job_notify = self.job_table.notify.clone();

                tokio::spawn(async move {
                    let exit_code = tokio::select! {
                        _ = &mut kill_rx => {
                            kill_process_group(pgid);
                            let _ = child.wait().await;
                            None
                        }
                        st = child.wait() => st.ok().and_then(|s| s.code()),
                    };
                    let _ = tokio::time::timeout(Duration::from_millis(500), out_task).await;
                    let _ = tokio::time::timeout(Duration::from_millis(500), err_task).await;
                    // Close the live streaming handle before writing the final structured log.
                    *live_log_for_task.lock().unwrap() = None;
                    let dur = started.elapsed().as_millis() as u64;
                    let o = String::from_utf8_lossy(&out_b.lock().await).to_string();
                    let e = String::from_utf8_lossy(&err_b.lock().await).to_string();
                    let full = format!(
                        "$ {cmd_owned}\n[exit={:?} | {dur}ms]\n--- stdout ---\n{o}\n--- stderr ---\n{e}\n",
                        exit_code
                    );
                    let _ = fs::write(&lp, &full);
                    *done_slot.lock().await = Some((exit_code, dur));
                    job_notify.notify_waiters();
                    let tail = clip_shell_output(&o, &e, 3000);
                    let _ = ev_tx.send(AgentEvent::BackgroundJobCompleted {
                        job_id: jid.clone(),
                        command: cmd_owned.clone(),
                        exit_code,
                        duration_ms: dur,
                    });
                    let _ = job_for_task.owner.lock().unwrap().send(JobNotification {
                        job_id: jid,
                        command: cmd_owned,
                        exit_code,
                        duration_ms: dur,
                        tail,
                        log_path: lp.display().to_string(),
                    });
                });

                let partial_out = String::from_utf8_lossy(&stdout_buf.lock().await).to_string();
                let partial_err = String::from_utf8_lossy(&stderr_buf.lock().await).to_string();
                let duration_ms = started.elapsed().as_millis() as u64;
                self.emit_finish(
                    aid,
                    started,
                    ActivityCategory::Bash,
                    format!("Backgrounded `{short_cmd}` → {job_id}"),
                    clip_shell_output(&partial_out, &partial_err, 600),
                    true,
                    from_code_mode,
                );
                Ok(BashResult {
                    exit: None,
                    signal: None,
                    stdout: partial_out,
                    stderr: partial_err,
                    duration_ms,
                    log: log_path.display().to_string(),
                    job_id: Some(job_id),
                })
            }
        }
    }

    pub async fn jobs_control(
        &self,
        action: &str,
        job_id: Option<&str>,
        input: Option<&str>,
        from_code_mode: bool,
    ) -> Result<Value> {
        let (aid, started) = self.emit_start(
            ActivityCategory::Jobs,
            format!("jobs:{action}"),
            job_id.map(|s| s.to_string()),
            from_code_mode,
        );
        let res: Result<Value> = async {
            let jobs = self.job_table.jobs.lock().await;
            match action {
                "list" => {
                    let mut arr = Vec::new();
                    for j in jobs.values() {
                        let done = *j.done.lock().await;
                        arr.push(json!({
                            "job_id": j.id,
                            "command": j.command,
                            "running": done.is_none(),
                            "exit": done.and_then(|d| d.0),
                            "elapsed_ms": done.map(|d| d.1).unwrap_or_else(|| j.started.elapsed().as_millis() as u64),
                            "log": j.log_path.display().to_string()
                        }));
                    }
                    Ok(json!(arr))
                }
                "status" => {
                    let id = job_id.ok_or_else(|| anyhow!("job_id required"))?;
                    let j = jobs.get(id).ok_or_else(|| anyhow!("unknown job {id}"))?;
                    let done = *j.done.lock().await;
                    let o = String::from_utf8_lossy(&j.stdout_buf.lock().await).to_string();
                    let e = String::from_utf8_lossy(&j.stderr_buf.lock().await).to_string();
                    Ok(json!({
                        "job_id": j.id,
                        "running": done.is_none(),
                        "exit": done.and_then(|d| d.0),
                        "elapsed_ms": done.map(|d| d.1).unwrap_or_else(|| j.started.elapsed().as_millis() as u64),
                        "tail": clip_shell_output(&o, &e, 4000),
                        "log": j.log_path.display().to_string()
                    }))
                }
                "input" => {
                    let id = job_id.ok_or_else(|| anyhow!("job_id required"))?;
                    let data = input.ok_or_else(|| anyhow!("input required"))?;
                    let j = jobs.get(id).ok_or_else(|| anyhow!("unknown job {id}"))?;
                    let mut stdin = j.stdin.lock().await;
                    let Some(s) = stdin.as_mut() else {
                        bail!("job {id} has no open stdin (start bash with {{stdin: true}} to send input)");
                    };
                    s.write_all(data.as_bytes()).await?;
                    s.flush().await?;
                    Ok(json!({ "ok": true, "bytes_written": data.len() }))
                }
                "close" => {
                    let id = job_id.ok_or_else(|| anyhow!("job_id required"))?;
                    let j = jobs.get(id).ok_or_else(|| anyhow!("unknown job {id}"))?;
                    let was_open = j.stdin.lock().await.take().is_some();
                    Ok(json!({ "ok": true, "closed": id, "was_open": was_open }))
                }
                "kill" => {
                    let id = job_id.ok_or_else(|| anyhow!("job_id required"))?;
                    let j = jobs.get(id).ok_or_else(|| anyhow!("unknown job {id}"))?;
                    let done = *j.done.lock().await;
                    if let Some((exit, _)) = done {
                        return Ok(json!({
                            "ok": false,
                            "killed": false,
                            "already_exited": true,
                            "exit": exit
                        }));
                    }
                    if let Some(tx) = j.kill_tx.lock().await.take() {
                        let _ = tx.send(());
                        Ok(json!({ "ok": true, "killed": id }))
                    } else {
                        Ok(json!({
                            "ok": false,
                            "killed": false,
                            "already_exited": true
                        }))
                    }
                }
                other => bail!("unknown jobs action '{other}' (expected list|status|input|close|kill)"),
            }
        }
        .await;

        self.emit_finish(
            aid,
            started,
            ActivityCategory::Jobs,
            format!("jobs {action}"),
            res.as_ref()
                .map(|v| v.to_string())
                .unwrap_or_else(|e| e.to_string()),
            res.is_ok(),
            from_code_mode,
        );
        res
    }

    pub async fn mcp_call(
        &self,
        server: &str,
        tool: &str,
        args: Value,
        from_code_mode: bool,
    ) -> Result<(chicken_mcp::McpCallOutput, Vec<ImageAttachment>)> {
        let label = format!("{server}:{tool}");
        let (aid, started) = self.emit_start(
            ActivityCategory::Mcp,
            format!("MCP {server}"),
            Some(tool.to_string()),
            from_code_mode,
        );
        self.stats.mcp_calls.fetch_add(1, Ordering::SeqCst);
        let gen0 = self.cancel_gen();
        let res = tokio::select! {
            r = self.mcp.call_tool(server, tool, args, None) => r,
            _ = self.cancelled_since(gen0) => Err(anyhow!(chicken_mcp::McpError::new(
                chicken_mcp::McpErrorKind::Interrupted,
                "interrupted by user",
            ))),
        };
        match res {
            Ok(out) => {
                let mut imgs = Vec::new();
                for (i, im) in out.images.iter().enumerate() {
                    let ext = if im.mime_type.contains("jpeg") {
                        "jpg"
                    } else {
                        "png"
                    };
                    let save_path = self.session.lock().await.attachments_dir.join(format!(
                        "mcp-{}-{}-{i}.{ext}",
                        server,
                        Uuid::now_v7()
                    ));
                    if let Ok(raw) = BASE64.decode(&im.data_base64) {
                        let _ = fs::write(&save_path, raw);
                    }
                    let att = ImageAttachment {
                        path: save_path.display().to_string(),
                        mime_type: im.mime_type.clone(),
                        data_base64: im.data_base64.clone(),
                        label: Some(label.clone()),
                    };
                    let _ = self.events_tx.send(AgentEvent::ImageDisplayed {
                        image: att.clone(),
                        caption: format!("mcp {label}"),
                    });
                    imgs.push(att);
                }
                self.emit_finish(
                    aid,
                    started,
                    ActivityCategory::Mcp,
                    format!("{label}{}", if out.is_error { " (error)" } else { "" }),
                    truncate_preview(&out.text, 800),
                    !out.is_error,
                    from_code_mode,
                );
                Ok((out, imgs))
            }
            Err(e) => {
                self.emit_finish(
                    aid,
                    started,
                    ActivityCategory::Mcp,
                    format!("{label} failed"),
                    e.to_string(),
                    false,
                    from_code_mode,
                );
                Err(e)
            }
        }
    }

    pub async fn show_image(&self, path: &str) -> Result<ImageAttachment> {
        let abs = self.resolve_path(path);
        security::check_path(&abs, &self.chicken_home, self.fence_mode())?;
        let mime = image_mime_for_path(&abs)
            .ok_or_else(|| anyhow!("unsupported image extension: {}", abs.display()))?;
        let bytes = fs::read(&abs)?;
        let att = ImageAttachment {
            path: abs.display().to_string(),
            mime_type: mime.to_string(),
            data_base64: BASE64.encode(&bytes),
            label: Some(rel_display(&self.cwd, &abs)),
        };
        let _ = self.events_tx.send(AgentEvent::ImageDisplayed {
            image: att.clone(),
            caption: rel_display(&self.cwd, &abs),
        });
        Ok(att)
    }

    pub async fn run_subagent(
        &self,
        prompt: String,
        fork: Option<bool>,
        effort: Option<String>,
        background: bool,
        from_code_mode: bool,
    ) -> Result<SubagentReport> {
        let short = truncate_one_line(&prompt, 60);
        let (aid, started) = self.emit_start(
            ActivityCategory::Agent,
            "Subagent",
            Some(short.clone()),
            from_code_mode,
        );
        let hooks = self
            .hooks
            .lock()
            .await
            .clone()
            .ok_or_else(|| anyhow!("subagent hooks not initialized"))?;
        self.stats.subagents.fetch_add(1, Ordering::SeqCst);
        let gen0 = self.cancel_gen();
        // The hook stops the child itself on interrupt, so its foreground work is killed and
        // its history closed instead of the future being dropped mid-tool.
        let res = hooks
            .run_subagent(SubagentRequest {
                prompt,
                fork,
                effort,
                background,
                activity_id: aid.clone(),
                cancelled: Box::pin(self.cancelled_since(gen0)),
            })
            .await;
        match &res {
            Ok(out) => self.emit_finish(
                aid,
                started,
                ActivityCategory::Agent,
                format!("Subagent done: {short}"),
                truncate_preview(&out.text, 600),
                true,
                from_code_mode,
            ),
            Err(e) => self.emit_finish(
                aid,
                started,
                ActivityCategory::Agent,
                format!("Subagent failed: {short}"),
                e.to_string(),
                false,
                from_code_mode,
            ),
        }
        res
    }

    pub async fn send_message(&self, to: &str, text: String, from_code_mode: bool) -> Result<String> {
        let (aid, started) = self.emit_start(
            ActivityCategory::Agent,
            "Message",
            Some(to.to_string()),
            from_code_mode,
        );
        let hooks = self
            .hooks
            .lock()
            .await
            .clone()
            .ok_or_else(|| anyhow!("message hooks not initialized"))?;
        let res = hooks.send_message(to, text).await;
        self.emit_finish(
            aid,
            started,
            ActivityCategory::Agent,
            format!("Messaged {to}"),
            res.as_ref().cloned().unwrap_or_else(|e| e.to_string()),
            res.is_ok(),
            from_code_mode,
        );
        res
    }

    pub async fn wait_for(
        &self,
        job: Option<String>,
        agent: Option<String>,
        timeout_ms: Option<u64>,
        from_code_mode: bool,
    ) -> Result<Value> {
        let target = job
            .clone()
            .or_else(|| agent.clone())
            .unwrap_or_else(|| "background work".into());
        let (aid, started) = self.emit_start(
            ActivityCategory::Jobs,
            "Waiting",
            Some(target.clone()),
            from_code_mode,
        );
        let hooks = self
            .hooks
            .lock()
            .await
            .clone()
            .ok_or_else(|| anyhow!("wait hooks not initialized"))?;
        let gen0 = self.cancel_gen();
        let res = hooks
            .wait_for(WaitRequest {
                job,
                agent,
                timeout_ms,
                cancelled: Box::pin(self.cancelled_since(gen0)),
            })
            .await;
        self.emit_finish(
            aid,
            started,
            ActivityCategory::Jobs,
            format!("Waited for {target}"),
            res.as_ref()
                .map(|v| v.to_string())
                .unwrap_or_else(|e| e.to_string()),
            res.is_ok(),
            from_code_mode,
        );
        res
    }

    pub async fn ask_user(&self, questions: Vec<QuestionSpec>) -> Result<QuestionResponse> {
        let hooks = self
            .hooks
            .lock()
            .await
            .clone()
            .ok_or_else(|| anyhow!("question hooks not initialized"))?;
        let gen0 = self.cancel_gen();
        hooks
            .ask_user(AskRequest {
                questions,
                cancelled: Box::pin(self.cancelled_since(gen0)),
            })
            .await
    }

    pub async fn loop_control(&self, req: LoopRequest) -> Result<Value> {
        let hooks = self
            .hooks
            .lock()
            .await
            .clone()
            .ok_or_else(|| anyhow!("loop hooks not initialized"))?;
        hooks.loop_control(req).await
    }
}

fn kill_process_group(pgid: Option<u32>) {
    if let Some(pid) = pgid {
        // SAFETY: plain syscall; a stale pgid just returns ESRCH.
        unsafe {
            libc::killpg(pid as libc::pid_t, libc::SIGKILL);
        }
    }
}

/// 2:1 stderr-weighted head/tail clipping (stolen from autolith's shell-output.lisp).
pub fn clip_shell_output(stdout: &str, stderr: &str, max_bytes: usize) -> String {
    let total = stdout.len() + stderr.len();
    if total <= max_bytes {
        let mut s = String::new();
        if !stdout.is_empty() {
            s.push_str(stdout);
        }
        if !stderr.is_empty() {
            if !s.is_empty() && !s.ends_with('\n') {
                s.push('\n');
            }
            s.push_str("[stderr]\n");
            s.push_str(stderr);
        }
        return s;
    }

    let err_budget = if stderr.is_empty() {
        0
    } else if stdout.is_empty() {
        max_bytes
    } else {
        (max_bytes * 2) / 3
    };
    let out_budget = max_bytes.saturating_sub(err_budget);
    let mut s = String::new();
    if !stdout.is_empty() && out_budget > 0 {
        s.push_str(&head_tail_clip(stdout, out_budget));
    }
    if !stderr.is_empty() && err_budget > 0 {
        if !s.is_empty() && !s.ends_with('\n') {
            s.push('\n');
        }
        s.push_str("[stderr]\n");
        s.push_str(&head_tail_clip(stderr, err_budget));
    }
    s
}

pub fn head_tail_clip(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let head_len = max_bytes / 3;
    let tail_len = max_bytes.saturating_sub(head_len);
    let head_end = floor_char_boundary(text, head_len);
    let tail_start = ceil_char_boundary(text, text.len().saturating_sub(tail_len));
    let omitted = tail_start.saturating_sub(head_end);
    let total_lines = text.bytes().filter(|&b| b == b'\n').count() + 1;
    let head_lines = text[..head_end].bytes().filter(|&b| b == b'\n').count() + 1;
    let omitted_lines = text[head_end..tail_start]
        .bytes()
        .filter(|&b| b == b'\n')
        .count();
    let tail_first_line = (head_lines + omitted_lines).min(total_lines);
    let marker = if total_lines > 2 && omitted_lines > 0 {
        format!(
            "... [showing lines 1–{head_lines} and {tail_first_line}–{total_lines} of {total_lines} · omitted {omitted_lines} lines, {omitted} bytes] ..."
        )
    } else {
        format!("... [omitted {omitted} bytes] ...")
    };
    format!("{}\n{marker}\n{}", &text[..head_end], &text[tail_start..])
}

fn floor_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

fn ceil_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx < s.len() && !s.is_char_boundary(idx) {
        idx += 1;
    }
    idx
}

pub fn rel_display(cwd: &Path, path: &Path) -> String {
    path.strip_prefix(cwd)
        .map(|p| {
            if p.as_os_str().is_empty() {
                ".".to_owned()
            } else {
                p.display().to_string()
            }
        })
        .unwrap_or_else(|_| path.display().to_string())
}

pub fn image_mime_for_path(path: &Path) -> Option<&'static str> {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("png") => Some("image/png"),
        Some("jpg") | Some("jpeg") => Some("image/jpeg"),
        Some("webp") => Some("image/webp"),
        Some("gif") => Some("image/gif"),
        _ => None,
    }
}

pub fn truncate_one_line(s: &str, max_chars: usize) -> String {
    let first = s.lines().next().unwrap_or("").trim();
    if first.chars().count() <= max_chars {
        first.to_string()
    } else {
        let prefix: String = first.chars().take(max_chars.saturating_sub(1)).collect();
        format!("{prefix}…")
    }
}

pub fn truncate_preview(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        s.to_string()
    } else {
        let cut = floor_char_boundary(s, max_bytes);
        format!("{}…", &s[..cut])
    }
}

/// Throttled rolling 3-line stdout/stderr tail for a running foreground shell command.
struct LiveTail {
    activity_id: String,
    call_id: Option<String>,
    events_tx: mpsc::UnboundedSender<AgentEvent>,
    buf: Vec<u8>,
    last_emit: Option<Instant>,
    last_lines: Vec<String>,
    stopped: bool,
}

impl LiveTail {
    fn new(
        activity_id: String,
        call_id: Option<String>,
        events_tx: mpsc::UnboundedSender<AgentEvent>,
    ) -> Self {
        Self {
            activity_id,
            call_id,
            events_tx,
            buf: Vec::new(),
            last_emit: None,
            last_lines: Vec::new(),
            stopped: false,
        }
    }

    fn stop(&mut self) {
        self.stopped = true;
    }

    fn push(&mut self, bytes: &[u8]) {
        if self.stopped || bytes.is_empty() {
            return;
        }
        self.buf.extend_from_slice(bytes);
        const MAX_BUF: usize = 8 * 1024;
        if self.buf.len() > MAX_BUF {
            let drain = self.buf.len() - MAX_BUF;
            self.buf.drain(..drain);
        }
        let now = Instant::now();
        if self
            .last_emit
            .is_some_and(|t| now.saturating_duration_since(t) < Duration::from_millis(90))
        {
            return;
        }
        let lines = extract_tail_lines(&self.buf, 3);
        if !lines.is_empty() && lines != self.last_lines {
            self.last_emit = Some(now);
            self.last_lines = lines.clone();
            let _ = self.events_tx.send(AgentEvent::ToolOutputTail {
                activity_id: self.activity_id.clone(),
                call_id: self.call_id.clone(),
                lines,
            });
        }
    }
}

/// Extract the last `max_lines` non-empty, ANSI-stripped lines from raw process output,
/// respecting carriage-return progress overwrites (`foo\rbar` -> `bar`).
fn extract_tail_lines(raw: &[u8], max_lines: usize) -> Vec<String> {
    let text = String::from_utf8_lossy(raw);
    let mut out = Vec::new();
    for raw_line in text.split('\n').rev() {
        let visible = raw_line.rsplit('\r').find(|seg| !seg.trim().is_empty()).unwrap_or(raw_line);
        let cleaned = strip_ansi_and_ctrl(visible);
        let trimmed = cleaned.trim();
        if !trimmed.is_empty() {
            out.push(truncate_one_line(trimmed, 140));
            if out.len() >= max_lines {
                break;
            }
        }
    }
    out.reverse();
    out
}

fn strip_ansi_and_ctrl(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for ch in chars.by_ref() {
                        if ('@'..='~').contains(&ch) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(ch) = chars.next() {
                        if ch == '\x07' || (ch == '\x1b' && chars.peek() == Some(&'\\')) {
                            if ch == '\x1b' {
                                chars.next();
                            }
                            break;
                        }
                    }
                }
                _ => {}
            }
        } else if c == '\t' {
            out.push(' ');
        } else if !c.is_control() {
            out.push(c);
        }
    }
    out
}

/// Extract a snippet of at most `max_chars` characters from `line`, centered around the byte
/// range `[match_start, match_end)` when the line is longer than `max_chars`, so matches near
/// the end of long NDJSON or minified lines are always visible.
fn snippet_around_match(line: &str, match_start: usize, match_end: usize, max_chars: usize) -> String {
    let total_chars = line.chars().count();
    if total_chars <= max_chars {
        return line.to_owned();
    }
    let char_offsets: Vec<usize> = line.char_indices().map(|(b, _)| b).collect();
    let m_start_c = char_offsets.partition_point(|&b| b < match_start);
    let m_end_c = char_offsets.partition_point(|&b| b < match_end).max(m_start_c);
    let m_len_c = m_end_c - m_start_c;

    let half_ctx = max_chars.saturating_sub(m_len_c) / 2;
    let mut start_c = m_start_c.saturating_sub(half_ctx);
    let mut end_c = (start_c + max_chars).min(total_chars);
    if end_c == total_chars {
        start_c = total_chars.saturating_sub(max_chars);
    }
    if m_end_c > end_c {
        end_c = m_end_c.min(total_chars);
        start_c = end_c.saturating_sub(max_chars);
    }
    let start_b = char_offsets[start_c];
    let end_b = if end_c < total_chars {
        char_offsets[end_c]
    } else {
        line.len()
    };
    let mut out = String::with_capacity(end_b - start_b + 6);
    if start_c > 0 {
        out.push('…');
    }
    out.push_str(&line[start_b..end_b]);
    if end_c < total_chars {
        out.push('…');
    }
    out
}
