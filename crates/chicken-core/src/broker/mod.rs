//! Tool execution broker: filesystem, bash, search, background jobs, MCP, and engine hooks.
mod bash;
mod fs;
mod jobs;
mod search;

pub use bash::{BashResult, clip_shell_output, head_tail_clip};
pub use fs::{ReadResult, image_mime_for_path, rel_display};
pub use jobs::{JobNotification, JobTable};

use crate::security::FenceMode;
use crate::session::SessionStore;
use crate::types::{ActivityCategory, AgentEvent, ImageAttachment, QuestionSpec};
use anyhow::{Result, anyhow};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use chicken_mcp::McpManager;
use fs::ReadCacheKey;
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime};
use tokio::sync::{Mutex, mpsc, watch};
use uuid::Uuid;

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

pub struct AskRequest {
    pub questions: Vec<QuestionSpec>,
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
    /// Present structured multiple-choice questions to the interactive user without blocking.
    /// Returns the question ID immediately; the answer (or timeout notice) arrives asynchronously.
    async fn ask_user(&self, req: AskRequest) -> Result<String>;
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
    read_cache: Mutex<HashMap<ReadCacheKey, SystemTime>>,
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

struct Activity<'a> {
    broker: &'a ToolBroker,
    id: String,
    started: Instant,
    category: ActivityCategory,
    from_code_mode: bool,
}

impl Activity<'_> {
    fn finish(self, label: impl Into<String>, detail: String, ok: bool) {
        if !ok {
            self.broker
                .tool_errors_this_turn
                .fetch_add(1, Ordering::SeqCst);
        }
        let _ = self
            .broker
            .events_tx
            .send(AgentEvent::ToolActivityFinished {
                activity_id: self.id,
                call_id: current_call_id(),
                category: self.category,
                settled_label: label.into(),
                detail,
                duration_ms: self.started.elapsed().as_millis() as u64,
                ok,
                from_code_mode: self.from_code_mode,
            });
    }

    fn report<T: ToString>(self, label: String, result: Result<T>) -> Result<T> {
        let detail = result
            .as_ref()
            .map_or_else(ToString::to_string, ToString::to_string);
        self.finish(label, detail, result.is_ok());
        result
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


    fn resolve_path(&self, path: &str) -> PathBuf {
        self.cwd.join(path)
    }

    async fn hooks(&self, tool: &str) -> Result<Arc<dyn EngineHooks>> {
        self.hooks
            .lock()
            .await
            .clone()
            .ok_or_else(|| anyhow!("{tool} hooks not initialized"))
    }

    fn emit_start(
        &self,
        category: ActivityCategory,
        label: impl Into<String>,
        target: Option<String>,
        from_code_mode: bool,
    ) -> Activity<'_> {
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
        Activity {
            broker: self,
            id,
            started: Instant::now(),
            category,
            from_code_mode,
        }
    }


    pub async fn mcp_call(
        &self,
        server: &str,
        tool: &str,
        args: Value,
        from_code_mode: bool,
    ) -> Result<(chicken_mcp::McpCallOutput, Vec<ImageAttachment>)> {
        let label = format!("{server}:{tool}");
        let activity = self.emit_start(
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
                        let _ = std::fs::write(&save_path, raw);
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
                activity.finish(
                    format!("{label}{}", if out.is_error { " (error)" } else { "" }),
                    truncate_preview(&out.text, 800),
                    !out.is_error,
                );
                Ok((out, imgs))
            }
            Err(e) => {
                activity.finish(format!("{label} failed"), e.to_string(), false);
                Err(e)
            }
        }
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
        let activity = self.emit_start(
            ActivityCategory::Agent,
            "Subagent",
            Some(short.clone()),
            from_code_mode,
        );
        let hooks = self.hooks("subagent").await?;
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
                activity_id: activity.id.clone(),
                cancelled: Box::pin(self.cancelled_since(gen0)),
            })
            .await;
        match &res {
            Ok(out) => activity.finish(
                format!("Subagent done: {short}"),
                truncate_preview(&out.text, 600),
                true,
            ),
            Err(e) => activity.finish(format!("Subagent failed: {short}"), e.to_string(), false),
        }
        res
    }

    pub async fn send_message(&self, to: &str, text: String, from_code_mode: bool) -> Result<String> {
        let activity = self.emit_start(
            ActivityCategory::Agent,
            "Message",
            Some(to.to_string()),
            from_code_mode,
        );
        let hooks = self.hooks("message").await?;
        let res = hooks.send_message(to, text).await;
        activity.report(format!("Messaged {to}"), res)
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
        let activity = self.emit_start(
            ActivityCategory::Jobs,
            "Waiting",
            Some(target.clone()),
            from_code_mode,
        );
        let hooks = self.hooks("wait").await?;
        let gen0 = self.cancel_gen();
        let res = hooks
            .wait_for(WaitRequest {
                job,
                agent,
                timeout_ms,
                cancelled: Box::pin(self.cancelled_since(gen0)),
            })
            .await;
        activity.report(format!("Waited for {target}"), res)
    }

    pub async fn ask_user(&self, questions: Vec<QuestionSpec>) -> Result<String> {
        let hooks = self.hooks("question").await?;
        hooks.ask_user(AskRequest { questions }).await
    }

    pub async fn loop_control(&self, req: LoopRequest) -> Result<Value> {
        let hooks = self.hooks("loop").await?;
        hooks.loop_control(req).await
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
        let cut = s.floor_char_boundary(max_bytes);
        format!("{}…", &s[..cut])
    }
}

