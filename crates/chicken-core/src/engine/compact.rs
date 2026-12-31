//! Automatic background compaction, manual `/compact`, and session rollover.
use super::{
    CompactionRollover, Compactor, Engine, PastCeiling, approx_tokens, base_history,
};
use crate::handoff::{COMPACTION_HEADER, HandoffFacts, UserWords, handoff_message};
use crate::session::SessionStore;
use crate::types::{AgentEvent, HistoryItem, TokenUsage, UserSource};
use crate::wire::{ModelClient, RequestConfig};
use crate::workspace::git_status_short;
use anyhow::{Result, anyhow, bail};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::{Mutex, mpsc, watch};

/// Asks the model for a compaction of `history` (one request with a trigger item appended),
/// recording its telemetry and emitting `CompactionUsage` so cumulative thread stats include it.
async fn compact_history(
    model: Arc<dyn ModelClient>,
    cfg: RequestConfig,
    mut history: Vec<HistoryItem>,
    cancel_rx: watch::Receiver<bool>,
    session: Arc<Mutex<SessionStore>>,
    events_tx: mpsc::UnboundedSender<AgentEvent>,
) -> Result<HistoryItem> {
    history.push(HistoryItem::CompactionTrigger);
    let (tx, _rx) = mpsc::unbounded_channel();
    let started = Instant::now();
    let out = model.stream_turn(&cfg, &history, tx, cancel_rx).await?;
    let wall_ms = started.elapsed().as_millis() as u64;
    {
        let s = session.lock().await;
        let _ = s.record_turn_telemetry(
            &cfg.model,
            cfg.effort.as_wire(),
            cfg.fast_tier,
            &out.usage,
            0,
            0,
            0,
            wall_ms,
            out.cancelled,
        );
    }
    if out.cancelled {
        bail!("interrupted by user");
    }
    let _ = events_tx.send(AgentEvent::CompactionUsage {
        usage: out.usage,
        model: cfg.model,
        fast: cfg.fast_tier,
    });
    out.items
        .into_iter()
        .find(|i| matches!(i, HistoryItem::Compaction { .. }))
        .ok_or_else(|| anyhow!("the compaction request returned no compaction item"))
}


impl Engine {
    /// User-initiated compaction (`/compact`): summarize the conversation now and roll over to a
    /// compacted context while keeping JS state and background jobs alive.
    pub async fn compact(&mut self) -> Result<()> {
        if !self.has_messages() {
            bail!("nothing to compact yet");
        }
        let summary = self.prepare_rollover(true).await?;
        self.roll_over(summary).await
    }

    /// A manual compaction covers the entire history. Automatic swaps can keep a verbatim tail.
    async fn prepare_rollover(&mut self, require_full: bool) -> Result<CompactionRollover> {
        let waited = Instant::now();
        let mut cancel_rx = self.shared.cancel_tx.subscribe();
        if *cancel_rx.borrow() {
            bail!("interrupted by user");
        }
        let usable = |epoch, covered| {
            epoch == self.epoch && (!require_full || covered == self.history.len())
        };
        let ready = match self.compactor.take() {
            Some(Compactor::Ready { epoch, covered, item }) if usable(epoch, covered) => {
                Some((covered, item))
            }
            Some(Compactor::Running { epoch, covered, mut task }) if usable(epoch, covered) => {
                self.emit(AgentEvent::CompactionStarted { background: false });
                tokio::select! {
                    res = &mut task => res.ok().and_then(Result::ok).map(|item| (covered, item)),
                    _ = cancel_rx.wait_for(|&c| c) => {
                        task.abort();
                        bail!("interrupted by user");
                    }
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
                let item = compact_history(
                    self.model.fork(),
                    self.build_config(),
                    self.history.clone(),
                    self.shared.cancel_tx.subscribe(),
                    self.session.clone(),
                    self.events_tx.clone(),
                )
                .await?;
                (self.history.len(), item)
            }
        };
        if *self.shared.cancel_tx.borrow() {
            bail!("interrupted by user");
        }
        Ok(CompactionRollover { item, covered, waited_ms: waited.elapsed().as_millis() as u64 })
    }

    /// Automatic compaction, checked before every request (`idle == false`) and after a turn.
    /// Never fails the turn: if compaction is impossible, the ceiling check decides.
    pub(super) async fn maybe_compact(&mut self, idle: bool) {
        let Some(at) = self.compact_at() else { return };
        // Collect a finished background summary; drop one made for a replaced history.
        if matches!(&self.compactor, Some(Compactor::Running { task, .. }) if task.is_finished())
            && let Some(Compactor::Running { epoch, covered, task }) = self.compactor.take()
        {
            match task.await {
                Ok(Ok(item)) => self.compactor = Some(Compactor::Ready { epoch, covered, item }),
                Ok(Err(e)) => tracing::warn!("background compaction failed: {e:#}"),
                Err(e) => tracing::warn!("background compaction panicked: {e}"),
            }
        }
        if self.compactor.as_ref().is_some_and(|c| c.epoch() != self.epoch)
            && let Some(Compactor::Running { task, .. }) = self.compactor.take()
        {
            task.abort();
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
            if idle && !ready_now {
                // Never make an idle user wait; just make sure a summary is on its way.
                if self.compactor.is_none() {
                    self.start_background_compaction();
                }
                return;
            }
            match self.prepare_rollover(false).await {
                Err(e) => tracing::warn!("compaction failed: {e:#}"),
                Ok(summary) => match self.roll_over(summary).await {
                    Ok(()) => self.compactions_this_turn += 1,
                    Err(e) => tracing::warn!("could not switch to the compacted context: {e:#}"),
                },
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
        let (_bg_cancel_tx, bg_cancel_rx) = watch::channel(false);
        self.compactor = Some(Compactor::Running {
            epoch: self.epoch,
            covered: snapshot.len(),
            task: tokio::spawn(compact_history(
                model,
                cfg,
                snapshot,
                bg_cancel_rx,
                self.session.clone(),
                self.events_tx.clone(),
            )),
        });
        self.emit(AgentEvent::CompactionStarted { background: true });
    }

    /// Replace the history with a compacted context in a new session file: the summary item,
    /// verbatim user words across the session chain, and everything after the snapshot.
    async fn roll_over(&mut self, how: CompactionRollover) -> Result<()> {
        const MAX_CARRIED_USER_WORDS: usize = 24;
        if self.shared.closed.load(Ordering::SeqCst) {
            bail!("engine closed during compaction");
        }
        let tokens_before = self.estimated_next_input();
        let (prev_session_id, chain_id, runs_chain_id, prev_transcript, prev_conversation, all_user_words, prev_origin) = {
            let s = self.session.lock().await;
            (
                s.session_id.clone(),
                s.chain_id.clone(),
                s.runs_chain_id.clone(),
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
        for l in self.shared.loops.list() {
            let every = crate::loops::format_interval(l.interval_secs);
            live.push(format!(
                "loop {} (every {every}) · {}",
                l.id,
                crate::broker::truncate_one_line(&l.prompt, 80)
            ));
        }
        let git = git_status_short(&self.cwd, &self.home, self.broker.fence_mode()).await;

        let new_session = SessionStore::open(
            &self.home,
            None,
            &self.cwd,
            &self.shared.model.lock().unwrap().slug.clone(),
            self.parent.as_ref(),
            Some(&chain_id),
            Some(&runs_chain_id),
            Some(&prev_session_id),
            Some(tail.len()),
        )?;
        if self.shared.closed.load(Ordering::SeqCst) {
            crate::session::mark_session_closed(&self.home, &new_session.session_id);
            bail!("engine closed during compaction");
        }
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
            recent: &recent,
            live: &live,
            git_status: git.as_deref(),
            latest_run_id: self.broker.run_store.latest_id(),
            repl_preserved: true,
            yolo: self.broker.fence_mode() == crate::security::FenceMode::Yolo,
            prev_conversation: &prev_conversation,
            prev_transcript: &prev_transcript,
            overflow_dir: &new_session.session_dir.join("handoff"),
        });
        let new_id = new_session.session_id.clone();
        self._writer = writer;
        *self.session.lock().await = new_session;
        *self.shared.session_id.lock().unwrap() = new_id.clone();
        self.broker.clear_read_cache().await;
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
        // Re-inject the subagent identity notice after compaction so it retains its
        // `message("parent", ...)` instructions across compactions.
        if let Some(pc) = self.broker.engine.get().and_then(|e| e.parent_channel.as_ref()) {
            self.push(HistoryItem::notice(
                UserSource::Context,
                super::agent_identity_notice(&pc.from, &pc.parent_name),
            ))
            .await;
        }
        for i in tail {
            self.push(i).await;
        }
        let snap_model = self.shared.model.lock().unwrap().slug.clone();
        *self.shared.history_snapshot.lock().unwrap() = (snap_model, self.history.clone());
        let tokens_after: u64 = self.history.iter().map(approx_tokens).sum();
        self.shared
            .context_tokens
            .store(tokens_after, Ordering::SeqCst);
        self.emit(AgentEvent::Compacted {
            new_session_id: new_id,
            prev_transcript_path: prev_transcript.display().to_string(),
            waited_ms: how.waited_ms,
            tokens_before,
            tokens_after,
        });
        Ok(())
    }
}
