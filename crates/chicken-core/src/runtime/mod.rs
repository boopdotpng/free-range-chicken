//! Unified agent runtime seam shared by `chicken-cli` across native Codex (`Engine`) and
//! ACP agents (`AcpEngine`: Antigravity's Gemini models, and Claude).
//!
//! Both backends emit the exact same [`AgentEvent`] stream and persist threads into Chicken's
//! [`SessionStore`], so `chicken-view` and the TUI stay completely backend-agnostic.
pub mod acp;

use crate::engine::{BtwEvent, Engine, EngineHandle, EngineOptions, RestoredSubagent, Settings, TurnReport, Wakeup};
use crate::handoff::{ProviderHandoffFacts, extract_handoff_turns, provider_handoff_message};
use crate::loops::LoopSnapshot;
use crate::models::{BackendCapabilities, ModelInfo, ProviderKind};
use crate::security::FenceMode;
use crate::types::{AgentEvent, AudioAttachment, HistoryItem, ImageAttachment, QuestionResponse, ReasoningEffort, ReasoningSummaryMode};
use crate::wire::ModelClient;
use anyhow::Result;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, watch};

pub use acp::{AcpEngine, AcpHandle, AcpOptions, AcpProfile};

/// Run `agy acp --login` interactively in the user's terminal.
pub async fn run_antigravity_login() -> Result<()> {
    chicken_acp::run_antigravity_login().await
}

/// Check whether `agy` is installed and meets the minimum open-access version (`>= 1.5.1`).
pub async fn antigravity_binary_status() -> Result<String> {
    let bin = chicken_acp::find_antigravity_binary().await?;
    let ver = bin.version.as_deref().unwrap_or("unknown");
    anyhow::ensure!(
        chicken_acp::version_supports_open_access(bin.version.as_deref()),
        "Antigravity CLI ({}) is version {ver}; update to >= 1.5.1",
        bin.path.display()
    );
    Ok(format!("{} ({ver})", bin.path.display()))
}

/// Set up Claude: install the ACP adapter if it's missing. Signing in stays with `claude`.
pub async fn install_claude_adapter(home: &std::path::Path) -> Result<String> {
    chicken_acp::claude::install_adapter(home).await?;
    claude_status(home).await
}

/// Whether Claude Code and its ACP adapter are both installed.
pub async fn claude_status(home: &std::path::Path) -> Result<String> {
    let found = chicken_acp::claude::find_claude_install(home).await?;
    Ok(format!("{} ({})", found.claude.display(), found.version.as_deref().unwrap_or("unknown version")))
}

/// Options to open or resume either a Codex or ACP thread.
pub struct RuntimeOptions {
    pub cwd: PathBuf,
    pub home: PathBuf,
    pub model_info: ModelInfo,
    pub effort: ReasoningEffort,
    pub summary_mode: ReasoningSummaryMode,
    pub fast: bool,
    pub resume_session: Option<String>,
    pub connect_mcp: bool,
    pub http: reqwest::Client,
    pub fence: FenceMode,
    pub trust_workspace: bool,
    /// Optional Codex client override (e.g. `ScriptedModel` for `--demo`).
    pub codex_client: Option<Arc<dyn ModelClient>>,
    /// Cross-provider handoff text carried from the previous Chicken thread.
    pub initial_handoff: Option<String>,
}

/// Active thread driver owned by the CLI event loop.
pub enum AgentRuntime {
    Codex(Box<Engine>),
    Acp(Box<AcpEngine>),
}

/// Cheap, cloneable control handle for the UI.
#[derive(Clone)]
pub enum RuntimeHandle {
    Codex(EngineHandle),
    Acp(AcpHandle),
}

impl AgentRuntime {
    pub async fn open(
        opts: RuntimeOptions,
    ) -> Result<(Self, RuntimeHandle, mpsc::UnboundedReceiver<AgentEvent>)> {
        match opts.model_info.provider {
            ProviderKind::Codex => {
                let client = opts
                    .codex_client
                    .unwrap_or_else(|| Arc::new(crate::wire::CodexModel::new(opts.http.clone())));
                let mut eo = EngineOptions::new(opts.cwd, client);
                eo.home = opts.home;
                eo.http = opts.http;
                eo.effort = opts.effort;
                eo.summary_mode = opts.summary_mode;
                eo.fast = opts.fast;
                eo.model_info = opts.model_info;
                eo.fence = opts.fence;
                eo.trust_workspace = opts.trust_workspace;
                eo.connect_mcp = opts.connect_mcp;
                eo.resume_session = opts.resume_session;
                eo.initial_handoff = opts.initial_handoff;
                let (engine, handle, events) = Engine::new(eo).await?;
                Ok((
                    Self::Codex(Box::new(engine)),
                    RuntimeHandle::Codex(handle),
                    events,
                ))
            }
            provider @ (ProviderKind::Antigravity | ProviderKind::Claude) => {
                let acp_opts = AcpOptions {
                    cwd: opts.cwd,
                    home: opts.home,
                    profile: if provider == ProviderKind::Claude {
                        AcpProfile::claude()
                    } else {
                        AcpProfile::antigravity()
                    },
                    model_info: opts.model_info,
                    effort: opts.effort,
                    fast: opts.fast,
                    resume_session: opts.resume_session,
                    connect_mcp: opts.connect_mcp,
                    trust_workspace: opts.trust_workspace,
                    yolo: opts.fence.is_yolo(),
                    initial_handoff: opts.initial_handoff,
                };
                let (engine, handle, events) = AcpEngine::new(acp_opts).await?;
                Ok((
                    Self::Acp(Box::new(engine)),
                    RuntimeHandle::Acp(handle),
                    events,
                ))
            }
        }
    }

    pub async fn session_id(&self) -> String {
        match self {
            Self::Codex(e) => e.session_id().await,
            Self::Acp(e) => e.session_id(),
        }
    }

    pub async fn session_dir(&self) -> PathBuf {
        match self {
            Self::Codex(e) => e.session_dir().await,
            Self::Acp(e) => e.session_dir(),
        }
    }

    pub fn has_messages(&self) -> bool {
        match self {
            Self::Codex(e) => e.has_messages(),
            Self::Acp(e) => e.has_messages(),
        }
    }

    pub fn display_history(&self) -> &[HistoryItem] {
        match self {
            Self::Codex(e) => e.display_history(),
            Self::Acp(e) => e.display_history(),
        }
    }

    pub fn restored_subagents(&self) -> &[RestoredSubagent] {
        match self {
            Self::Codex(e) => e.restored_subagents(),
            Self::Acp(_) => &[],
        }
    }

    pub async fn run_turn(
        &mut self,
        text: &str,
        images: Vec<ImageAttachment>,
    ) -> Result<TurnReport> {
        self.run_turn_media(text, images, Vec::new()).await
    }

    pub async fn run_turn_media(
        &mut self,
        text: &str,
        images: Vec<ImageAttachment>,
        audio: Vec<AudioAttachment>,
    ) -> Result<TurnReport> {
        match self {
            Self::Codex(e) => e.run_turn_media(text, images, audio).await,
            Self::Acp(e) => e.run_turn_media(text, images, audio).await,
        }
    }

    pub async fn run_wakeup_turn(&mut self, wake: &Wakeup) -> Result<TurnReport> {
        match self {
            Self::Codex(e) => e.run_wakeup_turn(wake).await,
            Self::Acp(e) => e.run_wakeup_turn(wake).await,
        }
    }

    pub async fn continue_past_ceiling(&mut self) -> Result<TurnReport> {
        match self {
            Self::Codex(e) => e.continue_past_ceiling().await,
            Self::Acp(e) => e.run_turn_media("Continue.", Vec::new(), Vec::new()).await,
        }
    }

    pub async fn next_wakeup(&mut self) -> Wakeup {
        match self {
            Self::Codex(e) => e.next_wakeup().await,
            Self::Acp(e) => e.next_wakeup().await,
        }
    }

    pub async fn compact(&mut self) -> Result<()> {
        match self {
            Self::Codex(e) => e.compact().await,
            Self::Acp(e) => e.compact().await,
        }
    }

    pub async fn record_user_shell(
        &mut self,
        command: &str,
        output: &str,
        exit_code: Option<i32>,
        interrupted: bool,
    ) {
        match self {
            Self::Codex(e) => e.record_user_shell(command, output, exit_code, interrupted).await,
            Self::Acp(e) => e.record_user_shell(command, output, exit_code, interrupted).await,
        }
    }

    pub async fn running_jobs(&self) -> usize {
        match self {
            Self::Codex(e) => e.running_jobs().await,
            Self::Acp(_) => 0,
        }
    }

    /// Build a T3-style cross-provider handoff context linking this thread's `conversation.md`
    /// and `transcript.md` plus budgeted recent messages, so the new provider can pick up seamlessly.
    pub async fn build_provider_handoff(&self, handle: &RuntimeHandle, cwd: &std::path::Path) -> String {
        let prev_session_id = self.session_id().await;
        let dir = self.session_dir().await;
        let prev_conversation = dir.join("conversation.md");
        let prev_transcript = dir.join("transcript.md");
        let model = handle.model();
        let turns = extract_handoff_turns(self.display_history());
        let git_status = quick_git_status(cwd).await;
        provider_handoff_message(&ProviderHandoffFacts {
            prev_session_id: &prev_session_id,
            prev_provider: model.provider.label(),
            prev_model: &model.slug,
            turns: &turns,
            git_status: git_status.as_deref(),
            yolo: handle.yolo(),
            prev_conversation: &prev_conversation,
            prev_transcript: &prev_transcript,
        })
    }

    pub async fn shutdown(&mut self) {
        if let Self::Acp(e) = self {
            e.shutdown().await;
        }
    }
}

async fn quick_git_status(cwd: &std::path::Path) -> Option<String> {
    let out = tokio::time::timeout(
        Duration::from_secs(2),
        tokio::process::Command::new("git")
            .args(["status", "--short"])
            .current_dir(cwd)
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout).trim_end().to_owned();
    (!text.is_empty()).then_some(text)
}

impl RuntimeHandle {
    pub fn provider(&self) -> ProviderKind {
        self.model().provider
    }

    pub fn capabilities(&self) -> BackendCapabilities {
        self.provider().capabilities()
    }

    pub fn warm(&self) {
        match self {
            Self::Codex(h) => h.warm(),
            Self::Acp(h) => h.warm(),
        }
    }

    pub fn steer(&self, text: impl Into<String>) -> bool {
        self.steer_media(text, Vec::new(), Vec::new())
    }

    pub fn steer_media(
        &self,
        text: impl Into<String>,
        images: Vec<ImageAttachment>,
        audio: Vec<AudioAttachment>,
    ) -> bool {
        match self {
            Self::Codex(h) => h.steer_media(text, images, audio),
            Self::Acp(h) => h.steer_media(text.into(), images, audio),
        }
    }

    pub fn queued_steers(&self) -> Vec<String> {
        match self {
            Self::Codex(h) => h.queued_steers(),
            Self::Acp(_) => Vec::new(),
        }
    }

    pub fn take_queued_steers(&self) -> Vec<String> {
        match self {
            Self::Codex(h) => h.take_queued_steers(),
            Self::Acp(_) => Vec::new(),
        }
    }

    pub fn cancel(&self) {
        match self {
            Self::Codex(h) => h.cancel(),
            Self::Acp(h) => h.cancel(),
        }
    }

    pub async fn kill_background_jobs(&self) -> usize {
        match self {
            Self::Codex(h) => h.kill_background_jobs().await,
            Self::Acp(_) => 0,
        }
    }

    pub fn agents(&self) -> Vec<String> {
        match self {
            Self::Codex(h) => h.agents(),
            Self::Acp(_) => Vec::new(),
        }
    }

    pub fn steer_agent(&self, activity_id: &str, text: impl Into<String>) -> bool {
        match self {
            Self::Codex(h) => h.steer_agent(activity_id, text),
            Self::Acp(_) => false,
        }
    }

    pub fn stop_agent(&self, activity_id: &str) -> bool {
        match self {
            Self::Codex(h) => h.stop_agent(activity_id),
            Self::Acp(_) => false,
        }
    }

    pub fn close_agent(&self, activity_id: &str) -> bool {
        match self {
            Self::Codex(h) => h.close_agent(activity_id),
            Self::Acp(_) => false,
        }
    }

    pub fn detach_agents(&self) {
        if let Self::Codex(h) = self {
            h.detach_agents();
        }
    }

    pub fn agent_running(&self, activity_id: &str) -> bool {
        match self {
            Self::Codex(h) => h.agent_running(activity_id),
            Self::Acp(_) => false,
        }
    }

    pub fn session_id(&self) -> String {
        match self {
            Self::Codex(h) => h.session_id(),
            Self::Acp(h) => h.session_id(),
        }
    }

    pub fn is_running(&self) -> bool {
        match self {
            Self::Codex(h) => h.is_running(),
            Self::Acp(h) => h.is_running(),
        }
    }

    pub fn settings(&self) -> Settings {
        match self {
            Self::Codex(h) => h.settings(),
            Self::Acp(h) => h.settings(),
        }
    }

    pub fn update_settings(&self, f: impl FnOnce(&mut Settings)) {
        match self {
            Self::Codex(h) => h.update_settings(f),
            Self::Acp(h) => h.update_settings(f),
        }
    }

    pub fn model(&self) -> ModelInfo {
        match self {
            Self::Codex(h) => h.model(),
            Self::Acp(h) => h.model(),
        }
    }

    pub fn set_model(&self, info: ModelInfo) {
        match self {
            Self::Codex(h) => h.set_model(info),
            Self::Acp(h) => h.set_model(info),
        }
    }

    pub fn yolo(&self) -> bool {
        match self {
            Self::Codex(h) => h.yolo(),
            Self::Acp(h) => h.yolo(),
        }
    }

    pub fn set_yolo(&self, yolo: bool) {
        match self {
            Self::Codex(h) => h.set_yolo(yolo),
            Self::Acp(h) => h.set_yolo(yolo),
        }
    }

    pub fn enable_question_ui(&self) {
        match self {
            Self::Codex(h) => h.enable_question_ui(),
            Self::Acp(h) => h.enable_question_ui(),
        }
    }

    pub fn answer_question(&self, id: &str, response: QuestionResponse) -> bool {
        match self {
            Self::Codex(h) => h.answer_question(id, response),
            Self::Acp(h) => h.answer_question(id, response),
        }
    }

    pub fn add_loop(
        &self,
        interval: Duration,
        prompt: String,
        max_runs: Option<u64>,
    ) -> LoopSnapshot {
        match self {
            Self::Codex(h) => h.add_loop(interval, prompt, max_runs),
            Self::Acp(h) => h.add_loop(interval, prompt, max_runs),
        }
    }

    pub fn cancel_loop(&self, id: Option<&str>) -> Vec<String> {
        match self {
            Self::Codex(h) => h.cancel_loop(id),
            Self::Acp(h) => h.cancel_loop(id),
        }
    }

    pub fn list_loops(&self) -> Vec<LoopSnapshot> {
        match self {
            Self::Codex(h) => h.list_loops(),
            Self::Acp(h) => h.list_loops(),
        }
    }

    pub fn ask_btw(
        &self,
        question: String,
    ) -> (mpsc::UnboundedReceiver<BtwEvent>, watch::Sender<bool>) {
        match self {
            Self::Codex(h) => h.ask_btw(question),
            Self::Acp(h) => h.ask_btw(question),
        }
    }

    /// The signed-in account's rate limits with this model's provider.
    pub async fn account_usage(&self, http: &reqwest::Client) -> Result<crate::usage::AccountUsage> {
        match self {
            Self::Codex(_) => crate::usage::fetch_account_usage(http).await,
            Self::Acp(h) => h.account_usage().await,
        }
    }
}
