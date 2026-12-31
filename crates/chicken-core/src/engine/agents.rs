//! Subagent actor task and parent-side handle entry.
use super::{Engine, EngineHandle, InboxItem, ParentChannel, Steer};
use crate::broker::{JobNotification, SubagentReport};
use anyhow::{Result, anyhow};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, oneshot};

pub(super) struct AgentEntry {
    /// How models address it: `agent-1`, `agent-2`, ... per parent.
    pub(super) name: String,
    pub(super) task: String,
    pub(super) transcript: Arc<Mutex<PathBuf>>,
    pub(super) handle: EngineHandle,
    /// Wakes the idle subagent with a new turn. Dropping it ends the subagent.
    pub(super) mailbox: mpsc::UnboundedSender<String>,
    /// True from spawn / wake delivery until the subagent finishes its turn and goes idle.
    pub(super) active: Arc<AtomicBool>,
    /// Queued mailbox messages not yet picked up by `run_agent`.
    pub(super) pending_mail: Arc<AtomicUsize>,
    /// Incremented whenever this specific subagent delivers an item to its parent's inbox.
    pub(super) inbox_seq: Arc<AtomicU64>,
    /// Set when the user or parent stopped this subagent alone, so the parent hears why.
    pub(super) stopped: Arc<AtomicBool>,
    /// Set when the parent itself called `agents("stop", ...)`, suppressing a redundant wakeup.
    pub(super) stopped_by_parent: Arc<AtomicBool>,
    /// Last turn failure message, if the most recent turn errored.
    pub(super) last_error: Arc<Mutex<Option<String>>>,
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
    pub(super) transcript: Arc<Mutex<PathBuf>>,
    /// A foreground `agent` call waiting for the first turn; later turns use `message("parent", ...)`.
    pub(super) first: Option<oneshot::Sender<Result<SubagentReport>>>,
    pub(super) mailbox: mpsc::UnboundedReceiver<String>,
    pub(super) active: Arc<AtomicBool>,
    pub(super) pending_mail: Arc<AtomicUsize>,
    pub(super) stopped: Arc<AtomicBool>,
    pub(super) stopped_by_parent: Arc<AtomicBool>,
    pub(super) last_error: Arc<Mutex<Option<String>>>,
    pub(super) parent_channel: ParentChannel,
    pub(super) parent_jobs: mpsc::UnboundedSender<JobNotification>,
    /// Initial prompt for a freshly spawned subagent; `None` for a subagent restored idle on `/resume`.
    pub(super) initial_task: Option<String>,
}

/// A subagent's life: run turns when given work, then idle until messaged or woken by its own
/// jobs/subagents. It stays alive until explicitly closed (`agents("close", ...)` or `x` in UI)
/// or until its parent goes away. Subagents communicate with their parent via `message("parent", ...)`.
pub(super) async fn run_agent(mut a: AgentActor) {
    let mut next_turn = a.initial_task.take();
    loop {
        if let Some(text) = next_turn.take() {
            if a.mailbox.is_closed() || a.child.is_closed() {
                break;
            }
            a.active.store(true, Ordering::SeqCst);
            a.stopped.store(false, Ordering::SeqCst);
            a.stopped_by_parent.store(false, Ordering::SeqCst);
            *a.last_error.lock().unwrap() = None;
            let result = a.child.run_turn(&text, Vec::new()).await;
            let transcript = a.child.transcript_path().await;
            *a.transcript.lock().unwrap() = transcript.clone();
            let stopped = a.stopped.swap(false, Ordering::SeqCst);
            let stopped_by_parent = a.stopped_by_parent.swap(false, Ordering::SeqCst);
            let was_cancelled = matches!(&result, Ok(r) if r.cancelled);
            let sent = a.parent_channel.finish_waiting_first();
            let outcome = match result {
                Ok(r) if r.cancelled && stopped => Err(anyhow!("the user stopped this subagent")),
                Ok(r) if r.cancelled => Err(anyhow!("interrupted by user")),
                Ok(r) if r.context_full => Err(anyhow!(
                    "its context is full ({}k of {}k tokens); it stopped before its next request",
                    a.child.estimated_next_input() / 1000,
                    a.child.ceiling() / 1000
                )),
                Ok(r) => {
                    let mut parts = sent.clone();
                    let final_trimmed = r.final_text.trim();
                    if !final_trimmed.is_empty()
                        && parts.last().map(|s| s.trim()) != Some(final_trimmed)
                    {
                        parts.push(r.final_text);
                    }
                    if !parts.is_empty() {
                        Ok(parts.join("\n\n"))
                    } else {
                        Ok("(the subagent went idle without messaging parent)".to_string())
                    }
                }
                Err(e) => Err(e),
            };
            // Drain any steers accepted into the child turn that didn't get consumed before the
            // turn ended/errored, so parent messages aren't stranded until a future unrelated turn.
            let leftover_steers = a.child.take_leftover_steers();
            if !was_cancelled && !a.mailbox.is_closed() && !a.child.is_closed() {
                let queued: Vec<String> = leftover_steers
                    .into_iter()
                    .filter(|s| !s.text.trim().is_empty())
                    .map(|s| s.text)
                    .collect();
                if !queued.is_empty() {
                    next_turn = Some(queued.join("\n\n"));
                }
            }
            let mark_idle = |active: &AtomicBool, pending: &AtomicUsize, has_next: bool| {
                if !has_next && pending.load(Ordering::SeqCst) == 0 {
                    active.store(false, Ordering::SeqCst);
                }
            };
            match a.first.take() {
                Some(tx) => {
                    let outcome = match outcome {
                        Ok(text) => Ok(text),
                        Err(e) => {
                            let err_text = if sent.is_empty() {
                                format!("{e:#}")
                            } else {
                                // Carry partial messages inline in the error rather than pushing
                                // to the parent's inbox (which would re-wake an interrupted parent).
                                format!(
                                    "{e:#}\n\n[messages sent before stopping]\n{}",
                                    sent.join("\n\n")
                                )
                            };
                            *a.last_error.lock().unwrap() = Some(err_text.clone());
                            Err(anyhow!(err_text))
                        }
                    };
                    mark_idle(&a.active, &a.pending_mail, next_turn.is_some());
                    a.parent_channel.wake_notify.notify_waiters();
                    let _ = tx.send(outcome.map(|text| SubagentReport {
                        name: a.name.clone(),
                        text,
                        transcript,
                    }));
                }
                None => {
                    if let Err(e) = outcome {
                        let error = format!("{e:#}");
                        if !(was_cancelled && stopped_by_parent) {
                            *a.last_error.lock().unwrap() = Some(error.clone());
                        }
                        mark_idle(&a.active, &a.pending_mail, next_turn.is_some());
                        // Don't emit a spurious failure/stop wakeup if this subagent was closed
                        // or stopped by its own parent (`agents("stop", ...)`).
                        if !a.mailbox.is_closed()
                            && !a.child.is_closed()
                            && !(was_cancelled && stopped_by_parent)
                        {
                            let item = if was_cancelled {
                                InboxItem::Stopped {
                                    from: a.name.clone(),
                                    reason: error,
                                }
                            } else {
                                InboxItem::Failed {
                                    from: a.name.clone(),
                                    error,
                                }
                            };
                            let _ = a.parent_channel.send(item);
                        } else {
                            a.parent_channel.wake_notify.notify_waiters();
                        }
                    } else {
                        mark_idle(&a.active, &a.pending_mail, next_turn.is_some());
                        a.parent_channel.wake_notify.notify_waiters();
                    }
                }
            }
            if next_turn.is_some() {
                continue;
            }
        }
        next_turn = tokio::select! {
            biased;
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
                    Some(text)
                }
                None => break,
            },
            wake = a.child.next_wakeup() => {
                a.child.next_turn_is_wake = true;
                Some(wake.text())
            }
        };
    }
    a.active.store(false, Ordering::SeqCst);
    a.parent_channel.wake_notify.notify_waiters();
    // Closed: anything still running in the background now reports to the parent.
    a.child.hand_over_jobs(&a.parent_jobs).await;
}
