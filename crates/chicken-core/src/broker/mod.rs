//! Tool execution broker: filesystem, bash, search, background jobs, MCP, and engine hooks.
mod bash;
mod fs;
mod jobs;
mod search;

pub use bash::{BashResult, clip_shell_output, head_tail_clip};
pub use crate::types::one_line as truncate_one_line;
pub use fs::{ReadResult, image_mime_for_path, rel_display};
pub use jobs::{JobNotification, JobTable};
pub use search::SearchOptions;

use crate::engine::EngineCtx;
use crate::runs::RunStore;
use crate::security::FenceMode;
use crate::session::SessionStore;
use crate::types::{ActivityCategory, AgentEvent, ImageAttachment};
use anyhow::{Result, anyhow};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use chicken_mcp::McpManager;
use fs::ReadSnapshot;
use serde::Deserialize;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;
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

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LoopRequest {
    pub action: String,
    pub interval: Option<String>,
    pub prompt: Option<String>,
    pub max_runs: Option<u64>,
    pub id: Option<String>,
}

pub struct ToolBroker {
    pub cwd: PathBuf,
    pub session: Arc<Mutex<SessionStore>>,
    pub mcp: Arc<McpManager>,
    pub events_tx: mpsc::UnboundedSender<AgentEvent>,
    pub job_done_tx: mpsc::UnboundedSender<JobNotification>,
    /// Shared by a parent and its subagents, so job IDs are unique across the tree and a job
    /// outlives the subagent that started it.
    pub(crate) job_table: Arc<JobTable>,
    /// Shared across a thread compaction chain and its subagents: persistent shell run log + snapshots.
    pub(crate) run_store: Arc<RunStore>,
    /// Canonical paths modified by `write`/`edit` across this tree, included in dirty-file snapshots.
    pub(crate) touched_paths: Arc<std::sync::Mutex<HashSet<PathBuf>>>,
    /// Latest direct `read` snapshot per canonical path in the current active context.
    /// Cleared on compaction/handoff so the model is never told a compacted file is unchanged.
    read_cache: Mutex<HashMap<PathBuf, ReadSnapshot>>,
    pub duplicate_reads_this_turn: AtomicU64,
    pub tool_calls_this_turn: AtomicU64,
    pub tool_errors_this_turn: AtomicU64,
    /// Engine-side state for subagents, `message`, `wait`, `ask`, and `loop`.
    pub(crate) engine: OnceLock<EngineCtx>,
    /// Bumped on every user interrupt; foreground work started under an older value aborts.
    cancel_tx: watch::Sender<u64>,
    pub stats: TurnStats,
    /// Chicken home directory (to protect `auth.json` / `trusted.json` while allowing session logs).
    pub(crate) chicken_home: PathBuf,
    /// Live fence mode shared across parent and subagents so `/yolo` takes effect mid-session.
    pub(crate) fence: Arc<std::sync::Mutex<FenceMode>>,
    /// Handle to the main engine Tokio runtime so background job monitors & pipe readers spawned
    /// from a subagent's private QuickJS runtime survive after that subagent/REPL closes.
    pub(crate) engine_rt: tokio::runtime::Handle,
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

pub(crate) struct Activity<'a> {
    broker: &'a ToolBroker,
    pub(crate) id: String,
    pub(crate) started: Instant,
    category: ActivityCategory,
    from_code_mode: bool,
}

impl Activity<'_> {
    pub(crate) fn finish(self, label: impl Into<String>, detail: String, ok: bool) {
        if !ok {
            self.broker
                .tool_errors_this_turn
                .fetch_add(1, Ordering::SeqCst);
        }
        if let Some(ctx) = self.broker.engine.get() {
            ctx.note_activity_finished();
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

    pub(crate) fn report<T: ToString>(self, label: String, result: Result<T>) -> Result<T> {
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
        run_store: Arc<RunStore>,
        mcp: Arc<McpManager>,
        events_tx: mpsc::UnboundedSender<AgentEvent>,
        job_done_tx: mpsc::UnboundedSender<JobNotification>,
    ) -> Self {
        let persisted_touched: HashSet<PathBuf> = run_store.touched_paths().into_iter().collect();
        Self {
            cwd,
            session,
            mcp,
            events_tx,
            job_done_tx,
            job_table: Arc::new(JobTable::default()),
            run_store,
            touched_paths: Arc::new(std::sync::Mutex::new(persisted_touched)),
            read_cache: Mutex::new(HashMap::new()),
            duplicate_reads_this_turn: AtomicU64::new(0),
            tool_calls_this_turn: AtomicU64::new(0),
            tool_errors_this_turn: AtomicU64::new(0),
            engine: OnceLock::new(),
            cancel_tx: watch::channel(0).0,
            stats: TurnStats::default(),
            chicken_home: crate::auth::chicken_home(),
            fence: Arc::new(std::sync::Mutex::new(FenceMode::Standard)),
            engine_rt: tokio::runtime::Handle::current(),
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

    pub(crate) fn set_engine_ctx(&self, ctx: EngineCtx) {
        let _ = self.engine.set(ctx);
    }

    pub(crate) fn engine_ctx(&self, tool: &str) -> Result<&EngineCtx> {
        self.engine
            .get()
            .ok_or_else(|| anyhow!("{tool} hooks not initialized"))
    }

    pub fn begin_turn(&self, _turn: u64) {
        self.duplicate_reads_this_turn.store(0, Ordering::SeqCst);
        self.tool_calls_this_turn.store(0, Ordering::SeqCst);
        self.tool_errors_this_turn.store(0, Ordering::SeqCst);
    }

    /// Clear cached direct-read snapshots (must be called on compaction or handoff).
    pub async fn clear_read_cache(&self) {
        self.read_cache.lock().await.clear();
    }

    pub(crate) fn with_touched_paths(
        mut self,
        touched: Arc<std::sync::Mutex<HashSet<PathBuf>>>,
    ) -> Self {
        self.touched_paths = touched;
        self
    }

    pub(crate) fn record_touched_path(&self, abs: &std::path::Path) {
        let p = crate::security::resolve_canonical(abs);
        self.run_store.record_touched_path(&p);
        self.touched_paths.lock().unwrap().insert(p);
    }

    pub(crate) fn touched_paths_snapshot(&self) -> Vec<PathBuf> {
        self.touched_paths.lock().unwrap().iter().cloned().collect()
    }

    pub(crate) fn agent_name(&self) -> &str {
        self.engine
            .get()
            .map(|e| e.self_name.as_str())
            .unwrap_or("main")
    }

    /// Clip `text` to `max_bytes` if needed, saving the full content to a session log file.
    pub(crate) async fn clip_and_log(
        &self,
        prefix: &str,
        text: String,
        max_bytes: usize,
    ) -> String {
        if text.len() <= max_bytes {
            return text;
        }
        let path = self.session.lock().await.save_log(prefix, &text);
        format!(
            "{}\n[output clipped from {} bytes; full output: {}]",
            head_tail_clip(&text, max_bytes),
            text.len(),
            path.display()
        )
    }

    fn resolve_path(&self, path: &str) -> PathBuf {
        self.cwd.join(path)
    }

    pub(crate) fn emit_start(
        &self,
        category: ActivityCategory,
        label: impl Into<String>,
        target: Option<String>,
        from_code_mode: bool,
    ) -> Activity<'_> {
        self.tool_calls_this_turn.fetch_add(1, Ordering::SeqCst);
        let id = Uuid::now_v7().to_string();
        let label = label.into();
        if let Some(ctx) = self.engine.get() {
            let desc = match &target {
                Some(t) if !t.is_empty() => format!("{label} {}", truncate_one_line(t, 80)),
                _ => label.clone(),
            };
            ctx.note_activity_started(desc);
        }
        let _ = self.events_tx.send(AgentEvent::ToolActivityStarted {
            activity_id: id.clone(),
            call_id: current_call_id(),
            category,
            label,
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
        timeout_ms: Option<u64>,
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
        let timeout_override = timeout_ms.map(std::time::Duration::from_millis);
        let res = tokio::select! {
            r = self.mcp.call_tool(server, tool, args, timeout_override) => r,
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
}

pub fn truncate_preview(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        s.to_string()
    } else {
        let cut = s.floor_char_boundary(max_bytes);
        format!("{}…", &s[..cut])
    }
}

