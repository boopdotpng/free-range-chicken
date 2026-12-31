//! Remote control handle (`EngineHandle`) for driving a running [`Engine`] from the UI.
use super::agents::AgentEntry;
use super::{Settings, Shared, Steer, YOLO_DISABLED_NOTICE, YOLO_ENABLED_NOTICE};
use crate::broker::ToolBroker;
use crate::loops::LoopSnapshot;
use crate::repl::CodeRepl;
use crate::security::FenceMode;
use crate::types::{
    AgentEvent, AudioAttachment, HistoryItem, ImageAttachment, QuestionResponse, UserSource,
};
use crate::wire::{ModelClient, RequestConfig, WireEvent};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, watch};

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
    pub(super) shared: Arc<Shared>,
    pub(super) client: Arc<dyn ModelClient>,
    pub(super) broker: Arc<ToolBroker>,
    pub(super) repl: Arc<CodeRepl>,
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
        self.queue_steer(Steer { text: text.into(), images, audio, from_parent: false })
    }

    pub(super) fn queue_steer(&self, steer: Steer) -> bool {
        let mut input = self.shared.input.lock().unwrap();
        if !input.running || *self.shared.cancel_tx.borrow()
            || (steer.text.trim().is_empty() && steer.images.is_empty() && steer.audio.is_empty())
        {
            return false;
        }
        input.steers.push(steer);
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

    /// Interrupt the current turn, or record a sticky cancel if the turn hasn't entered
    /// `run_turn_core` yet (used when Esc cancels a freshly spawned foreground subagent).
    pub(super) fn cancel_sticky(&self) {
        let mut input = self.shared.input.lock().unwrap();
        if input.running {
            self.shared.cancel_tx.send_replace(true);
            self.repl.interrupt();
        } else {
            input.pending_cancel = true;
        }
        drop(input);
        self.shared.pending_questions.lock().unwrap().clear();
    }

    /// Permanently prevent any new turn from starting on this engine and interrupt any in-flight
    /// turn. Locking `input` synchronizes with `run_turn_media`'s start check.
    pub(super) fn mark_closed_and_cancel(&self) {
        let input = self.shared.input.lock().unwrap();
        self.shared.closed.store(true, Ordering::SeqCst);
        if input.running {
            self.shared.cancel_tx.send_replace(true);
            self.repl.interrupt();
        }
        drop(input);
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
        self.with_agent(activity_id, |a| a.deliver(text, false)).unwrap_or(false)
    }

    /// Stop one subagent's running turn; the parent goes on and is told the user stopped it.
    /// The subagent stays and can be messaged again.
    pub fn stop_agent(&self, activity_id: &str) -> bool {
        self.with_agent(activity_id, |a| {
            let input = a.handle.shared.input.lock().unwrap();
            if input.running {
                a.stopped.store(true, Ordering::SeqCst);
                a.handle.shared.cancel_tx.send_replace(true);
                a.handle.repl.interrupt();
            }
            drop(input);
            a.handle.shared.pending_questions.lock().unwrap().clear();
        })
        .is_some()
    }

    /// Stop a subagent (and all of its nested descendants) for good: running turns are
    /// cancelled, sessions are marked closed on disk (so `/resume` won't resurrect them), and
    /// they can't be messaged again. Background jobs carry on and report to the parent.
    pub fn close_agent(&self, activity_id: &str) -> bool {
        let Some(owner) = self.agent_owner(activity_id) else {
            return false;
        };
        let Some(a) = owner.agents.lock().unwrap().remove(activity_id) else {
            return false;
        };
        // Mark `closed` BEFORE draining descendants so any in-flight grandchild spawn sees
        // `closed == true` under the `agents` lock and aborts instead of creating an orphan.
        a.handle.mark_closed_and_cancel();
        a.handle.close_descendants_permanently();
        crate::session::mark_session_closed(&owner.home, &a.handle.session_id());
        a.stopped.store(true, Ordering::SeqCst);
        let _ = owner.events_tx.send(AgentEvent::SubagentClosed {
            activity_id: activity_id.to_owned(),
        });
        true
    }

    pub(super) fn close_descendants_permanently(&self) {
        self.shared.closed.store(true, Ordering::SeqCst);
        let children: Vec<(String, AgentEntry)> =
            self.shared.agents.lock().unwrap().drain().collect();
        for (aid, child) in children {
            child.handle.mark_closed_and_cancel();
            child.handle.close_descendants_permanently();
            crate::session::mark_session_closed(&self.shared.home, &child.handle.session_id());
            child.stopped.store(true, Ordering::SeqCst);
            let _ = self
                .shared
                .events_tx
                .send(AgentEvent::SubagentClosed { activity_id: aid });
        }
    }

    /// Cleanly stop all live subagent actors on app exit or thread switch WITHOUT marking them
    /// closed on disk, so `/resume` re-attaches them intact.
    pub fn detach_agents(&self) {
        self.shared.closed.store(true, Ordering::SeqCst);
        let children: Vec<AgentEntry> = self
            .shared
            .agents
            .lock()
            .unwrap()
            .drain()
            .map(|(_, a)| a)
            .collect();
        for child in children {
            child.handle.mark_closed_and_cancel();
            child.handle.detach_agents();
            child.stopped.store(true, Ordering::SeqCst);
        }
    }

    /// Live telemetry snapshot for parent `agents()` observability.
    pub(super) fn live_stats(&self) -> (u64, u64, u64, Option<String>, std::time::Instant) {
        let tokens = self.shared.context_tokens.load(Ordering::SeqCst);
        let window = self.shared.model.lock().unwrap().context_window;
        let steps = self.shared.steps.load(Ordering::SeqCst);
        let doing = self.shared.current_activity.lock().unwrap().clone();
        let last_at = *self.shared.last_activity_at.lock().unwrap();
        (tokens, window, steps, doing, last_at)
    }

    /// Whether a subagent is in a turn (or waking up for one) right now.
    pub fn agent_running(&self, activity_id: &str) -> bool {
        self.with_agent(activity_id, |a| {
            a.active.load(Ordering::SeqCst) || a.handle.is_running()
        })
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
        let _ = self.shared.events_tx.send(AgentEvent::FenceChanged { yolo, agents_own: false });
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
        let mut pending = self.shared.pending_questions.lock().unwrap();
        pending.remove(id).is_some_and(|tx| tx.send(response).is_ok())
    }

    /// Schedule a recurring wakeup loop on this thread.
    pub fn add_loop(
        &self,
        interval: Duration,
        prompt: String,
        max_runs: Option<u64>,
    ) -> LoopSnapshot {
        let snap = self.shared.loops.add(interval, prompt, max_runs);
        self.shared.loops_updated();
        snap
    }

    /// Cancel one loop by ID, or all loops when `id` is `None` / `Some("all")`.
    pub fn cancel_loop(&self, id: Option<&str>) -> Vec<String> {
        let removed = self.shared.loops.cancel(id);
        self.shared.loops_updated();
        removed
    }

    /// Active recurring loops on this thread, ordered by next firing.
    pub fn list_loops(&self) -> Vec<LoopSnapshot> {
        self.shared.loops.list()
    }

    /// Ask an ephemeral side question (`/btw`) against the thread's committed KV-cached history
    /// without touching `engine.history`, `events.jsonl`, or any running turn. Uses `tool_choice:
    /// "none"` with the thread's tools and current effort; cancel via the returned `watch::Sender<bool>`.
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
        let mut history = self.shared.snapshot_for_model(&model.slug);
        history.push(HistoryItem::notice(
            UserSource::Human,
            format!(
                "[Side question (/btw): not added to the main thread; no tools available.]\n\n{}",
                question.trim()
            ),
        ));
        let cfg = RequestConfig {
            model: model.slug.clone(),
            effort: settings.effort,
            summary_mode: settings.summary_mode,
            fast_tier: settings.fast,
            session_id,
            // Pass the exact tool definitions with `tool_choice: "none"` so the KV cache prefix
            // matches the main thread while disallowing tool calls.
            tools: crate::profile::tool_definitions(self.shared.has_mcp),
            tool_choice: Some("none".into()),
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
            let _ = tx.send(match res {
                Ok(_) => BtwEvent::Done,
                Err(e) => BtwEvent::Error(format!("{e:#}")),
            });
        });
        (rx, cancel_tx)
    }
}
