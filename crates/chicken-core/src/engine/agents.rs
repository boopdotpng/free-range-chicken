//! Subagent actor task and parent-side handle entry.
use super::{Engine, EngineHandle, InboxItem, ParentChannel, Steer};
use crate::broker::{JobNotification, SubagentReport};
use anyhow::{Result, anyhow};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};

pub(super) struct AgentEntry {
    /// How models address it: `agent-1`, `agent-2`, ... per parent.
    pub(super) name: String,
    pub(super) handle: EngineHandle,
    /// Wakes the idle subagent with a new turn. Dropping it ends the subagent.
    pub(super) mailbox: mpsc::UnboundedSender<String>,
    /// True from spawn / wake delivery until the subagent finishes its turn and reports.
    pub(super) active: Arc<AtomicBool>,
    /// Queued mailbox messages not yet picked up by `run_agent`.
    pub(super) pending_mail: Arc<AtomicUsize>,
    /// Incremented whenever this specific subagent delivers an item to its parent's inbox.
    pub(super) inbox_seq: Arc<AtomicU64>,
    /// Set when the user stopped this subagent alone, so the parent hears why.
    pub(super) stopped: Arc<AtomicBool>,
}

impl AgentEntry {
    /// Into the running turn at its next step, or as a new turn if it's idle.
    pub(super) fn deliver(&self, text: String, from_parent: bool) -> bool {
        if text.trim().is_empty() {
            return false;
        }
        if self.handle.queue_steer(Steer {
            text: text.clone(),
            images: Vec::new(),
            audio: Vec::new(),
            from_parent,
        }) {
            return true;
        }
        self.pending_mail.fetch_add(1, Ordering::SeqCst);
        self.active.store(true, Ordering::SeqCst);
        if self.mailbox.send(text).is_ok() {
            true
        } else {
            if self.pending_mail.fetch_sub(1, Ordering::SeqCst) == 1 {
                self.active.store(false, Ordering::SeqCst);
            }
            false
        }
    }
}


pub(super) struct AgentActor {
    pub(super) child: Engine,
    pub(super) name: String,
    pub(super) transcript: PathBuf,
    /// A foreground `agent` call waiting for the first report; later reports go to the inbox.
    pub(super) first: Option<oneshot::Sender<Result<SubagentReport>>>,
    pub(super) mailbox: mpsc::UnboundedReceiver<String>,
    pub(super) active: Arc<AtomicBool>,
    pub(super) pending_mail: Arc<AtomicUsize>,
    pub(super) stopped: Arc<AtomicBool>,
    pub(super) parent_channel: ParentChannel,
    pub(super) parent_jobs: mpsc::UnboundedSender<JobNotification>,
    pub(super) task: String,
}

/// A subagent's life: run a turn, report, then idle until a message or one of its own jobs
/// or subagents wakes it. It ends when the parent closes it or goes away. The subagent decides
/// when a turn is done (by answering); the parent or the user decides when it's done for good.
pub(super) async fn run_agent(mut a: AgentActor) {
    let mut text = a.task;
    loop {
        a.active.store(true, Ordering::SeqCst);
        let result = a.child.run_turn(&text, Vec::new()).await;
        a.transcript = a.child.transcript_path().await;
        let stopped = a.stopped.swap(false, Ordering::SeqCst);
        let outcome = match result {
            Ok(r) if r.cancelled && stopped => Err(anyhow!("the user stopped this subagent")),
            Ok(r) if r.cancelled => Err(anyhow!("interrupted by user")),
            Ok(r) if r.context_full => Err(anyhow!(
                "its context is full ({}k of {}k tokens); it stopped before its next request",
                a.child.estimated_next_input() / 1000,
                a.child.ceiling() / 1000
            )),
            Ok(r) if r.final_text.trim().is_empty() => {
                Ok("(the subagent finished without a final message)".to_string())
            }
            Ok(r) => Ok(r.final_text),
            Err(e) => Err(e),
        };
        let mark_idle = |active: &AtomicBool, pending: &AtomicUsize| {
            if pending.load(Ordering::SeqCst) == 0 {
                active.store(false, Ordering::SeqCst);
            }
        };
        match a.first.take() {
            Some(tx) => {
                mark_idle(&a.active, &a.pending_mail);
                a.parent_channel.wake_notify.notify_waiters();
                let _ = tx.send(outcome.map(|text| SubagentReport {
                    name: a.name.clone(),
                    text,
                    transcript: a.transcript.clone(),
                }));
            }
            None => {
                let item = match outcome {
                    Ok(text) => InboxItem::Finished {
                        from: a.name.clone(),
                        text,
                        transcript: a.transcript.clone(),
                    },
                    Err(e) => InboxItem::Failed {
                        from: a.name.clone(),
                        error: format!("{e:#}"),
                    },
                };
                mark_idle(&a.active, &a.pending_mail);
                let _ = a.parent_channel.send(item);
            }
        }
        text = tokio::select! {
            msg = a.mailbox.recv() => match msg {
                Some(mut text) => {
                    let mut drained = 1usize;
                    // Several messages while idle become one turn.
                    while let Ok(more) = a.mailbox.try_recv() {
                        drained += 1;
                        text.push_str("\n\n");
                        text.push_str(&more);
                    }
                    a.pending_mail.fetch_sub(drained, Ordering::SeqCst);
                    text
                }
                None => break,
            },
            wake = a.child.next_wakeup() => {
                a.child.next_turn_is_wake = true;
                wake.text()
            }
        };
    }
    a.active.store(false, Ordering::SeqCst);
    a.parent_channel.wake_notify.notify_waiters();
    // Closed: anything still running in the background now reports to the parent.
    a.child.hand_over_jobs(&a.parent_jobs).await;
}
