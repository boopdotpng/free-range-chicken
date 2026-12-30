//! Engine-side `ToolBroker` operations: subagents, `message`, `wait`, `ask`, and `loop`.
use super::agents::{AgentActor, AgentEntry, run_agent};
use super::{Engine, EngineOptions, InboxItem, PARENT_MESSAGE_PREFIX, ParentChannel, Shared};
use crate::broker::{LoopRequest, SubagentReport, ToolBroker, truncate_one_line, truncate_preview};
use crate::loops::{format_interval, parse_interval};
use crate::profile;
use crate::session::ParentLink;
use crate::types::{
    ActivityCategory, AgentEvent, QuestionAnswer, QuestionResponse, QuestionSpec, ReasoningEffort,
    ReasoningSummaryMode,
};
use crate::wire::ModelClient;
use anyhow::{Result, anyhow, bail};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};

/// Engine-only state attached once to [`ToolBroker`] after construction.
pub(crate) struct EngineCtx {
    pub(super) shared: Weak<Shared>,
    pub(super) model: Arc<dyn ModelClient>,
    pub(super) http: reqwest::Client,
    pub(super) depth: u32,
    pub(super) self_name: String,
    pub(super) parent_channel: Option<ParentChannel>,
    pub(super) trust_workspace: bool,
}

impl EngineCtx {
    fn shared(&self) -> Result<Arc<Shared>> {
        self.shared.upgrade().ok_or_else(|| anyhow!("engine is gone"))
    }
}

impl ToolBroker {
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
        self.stats.subagents.fetch_add(1, Ordering::SeqCst);
        let res = self
            .run_subagent_inner(prompt, fork, effort, background, activity.id.clone())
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

    fn run_subagent_inner<'a>(
        &'a self,
        prompt: String,
        fork: Option<bool>,
        effort: Option<String>,
        background: bool,
        activity_id: String,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<SubagentReport>> + Send + 'a>> {
        Box::pin(async move {
        let ctx = self.engine_ctx("subagent")?;
        if ctx.depth >= profile::MAX_SUBAGENT_DEPTH {
            bail!(
                "subagents can only be nested {} levels deep",
                profile::MAX_SUBAGENT_DEPTH
            );
        }
        let shared = ctx
            .shared
            .upgrade()
            .ok_or_else(|| anyhow!("parent engine is gone"))?;
        let settings = *shared.settings.lock().unwrap();
        let fork = fork.unwrap_or(true);

        let mut opts = EngineOptions::new(self.cwd.clone(), ctx.model.fork());
        opts.home = self.chicken_home.clone();
        opts.effort = effort
            .as_deref()
            .and_then(ReasoningEffort::from_str_loose)
            .unwrap_or(settings.effort);
        opts.summary_mode = ReasoningSummaryMode::Off;
        opts.fast = settings.fast;
        opts.model_info = shared.model.lock().unwrap().clone();
        opts.mcp = Some(self.mcp.clone());
        opts.http = ctx.http.clone();
        opts.depth = ctx.depth + 1;
        opts.job_table = Some(self.job_table.clone());
        opts.fence = *self.fence.lock().unwrap();
        opts.shared_fence = Some(self.fence.clone());
        opts.trust_workspace = ctx.trust_workspace;
        let name = format!("agent-{}", shared.agent_seq.fetch_add(1, Ordering::SeqCst));
        if fork {
            opts.initial_history = Some(shared.history_snapshot.lock().unwrap().clone());
            opts.prompt_cache_key = Some(shared.session_id.lock().unwrap().clone());
        }

        let agent_inbox_seq = Arc::new(AtomicU64::new(0));
        let parent_channel = ParentChannel {
            inbox: shared.inbox_tx.clone(),
            from: name.clone(),
            parent_name: ctx.self_name.clone(),
            inbox_seq: shared.inbox_seq.clone(),
            agent_inbox_seq: agent_inbox_seq.clone(),
            wake_notify: shared.wake_notify.clone(),
        };
        opts.parent = Some(ParentLink {
            session_id: shared.session_id.lock().unwrap().clone(),
            title: prompt.clone(),
        });
        opts.parent_channel = Some(parent_channel.clone());
        let (child, child_handle, mut events) = Engine::new(opts).await?;
        let transcript = child.transcript_path().await;
        let _ = self.events_tx.send(AgentEvent::SubagentSpawned {
            activity_id: activity_id.clone(),
            session_id: child.session_id().await,
            prompt: prompt.clone(),
            name: name.clone(),
        });
        let parent_events = self.events_tx.clone();
        let fwd_id = activity_id.clone();
        tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                let wrapped = AgentEvent::Subagent {
                    activity_id: fwd_id.clone(),
                    event: Box::new(event),
                };
                if parent_events.send(wrapped).is_err() {
                    break;
                }
            }
        });

        let (mailbox, mailbox_rx) = mpsc::unbounded_channel();
        let active = Arc::new(AtomicBool::new(true));
        let pending_mail = Arc::new(AtomicUsize::new(0));
        let stopped = Arc::new(AtomicBool::new(false));
        shared.agents.lock().unwrap().insert(
            activity_id,
            AgentEntry {
                name: name.clone(),
                handle: child_handle.clone(),
                mailbox,
                active: active.clone(),
                pending_mail: pending_mail.clone(),
                inbox_seq: agent_inbox_seq,
                stopped: stopped.clone(),
            },
        );
        let (first_tx, first_rx) = oneshot::channel();
        tokio::spawn(run_agent(AgentActor {
            child,
            name: name.clone(),
            transcript: transcript.clone(),
            first: (!background).then_some(first_tx),
            mailbox: mailbox_rx,
            active,
            pending_mail,
            stopped,
            parent_channel,
            parent_jobs: self.job_done_tx.clone(),
            task: prompt,
        }));
        drop(shared);

        if background {
            return Ok(SubagentReport {
                name,
                text: String::new(),
                transcript,
            });
        }
        let gen0 = self.cancel_gen();
        tokio::pin!(first_rx);
        let first = tokio::select! {
            r = &mut first_rx => r,
            _ = self.cancelled_since(gen0) => {
                // Let the child stop its own stream, processes and JS, and close its history.
                child_handle.cancel();
                first_rx.await
            }
        };
        first.map_err(|_| anyhow!("the subagent ended unexpectedly"))?
        })
    }

    pub async fn send_message(
        &self,
        to: &str,
        text: String,
        from_code_mode: bool,
    ) -> Result<String> {
        let activity = self.emit_start(
            ActivityCategory::Agent,
            "Message",
            Some(to.to_string()),
            from_code_mode,
        );
        let res = async {
            let ctx = self.engine_ctx("message")?;
            if to == "parent" {
                let Some(parent) = &ctx.parent_channel else {
                    bail!("there is no parent: this is the top-level agent");
                };
                parent
                    .send(InboxItem::Message {
                        from: parent.from.clone(),
                        text: text.clone(),
                    })
                    .map_err(|_| anyhow!("the parent is gone"))?;
            } else {
                let shared = ctx.shared()?;
                let agents = shared.agents.lock().unwrap();
                let Some(agent) = agents.values().find(|a| a.name == to) else {
                    let mut names: Vec<_> = agents.values().map(|a| a.name.as_str()).collect();
                    names.sort();
                    bail!(
                        "no subagent named {to:?}; yours: {}",
                        if names.is_empty() { "none".into() } else { names.join(", ") }
                    );
                };
                if !agent.deliver(format!("{PARENT_MESSAGE_PREFIX}{text}"), true) {
                    bail!("the subagent is gone");
                }
            }
            let _ = self.events_tx.send(AgentEvent::MessageSent { to: to.to_owned(), text });
            Ok(format!("Sent to {to}."))
        }
        .await;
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
        let gen0 = self.cancel_gen();
        let res = self.wait_for_inner(job, agent, timeout_ms, gen0).await;
        activity.report(format!("Waited for {target}"), res)
    }

    async fn wait_for_inner(
        &self,
        job: Option<String>,
        agent: Option<String>,
        timeout_ms: Option<u64>,
        gen0: u64,
    ) -> Result<Value> {
        let shared = self.engine_ctx("wait")?.shared()?;
        let start_inbox = shared.inbox_seq.load(Ordering::SeqCst);
        let start_question = shared.question_done_seq.load(Ordering::SeqCst);
        let start_target_inbox = agent.as_ref().and_then(|name| {
            shared
                .agents
                .lock()
                .unwrap()
                .values()
                .find(|a| a.name == *name)
                .map(|a| a.inbox_seq.load(Ordering::SeqCst))
        });
        let untargeted = job.is_none() && agent.is_none();
        let (watched_jobs, watched_agents) = match (job, agent) {
            (Some(id), _) => (vec![id], Vec::new()),
            (_, Some(name)) => (Vec::new(), vec![name]),
            _ => (
                self.job_table.running_job_ids().await,
                shared
                    .agents
                    .lock()
                    .unwrap()
                    .values()
                    .filter(|a| a.active.load(Ordering::SeqCst))
                    .map(|a| a.name.clone())
                    .collect(),
            ),
        };
        let deadline = timeout_ms.map(|ms| tokio::time::Instant::now() + Duration::from_millis(ms));
        let job_notify = self.job_table.notify();
        let cancelled = self.cancelled_since(gen0);
        tokio::pin!(cancelled);

        loop {
            let wake_fut = shared.wake_notify.notified();
            let job_fut = job_notify.notified();
            tokio::pin!(wake_fut, job_fut);
            wake_fut.as_mut().enable();
            job_fut.as_mut().enable();

            if !shared.input.lock().unwrap().steers.is_empty() {
                return Ok(json!({ "event": "steer" }));
            }

            for jid in &watched_jobs {
                match self.job_table.job_status(jid).await {
                    None if !untargeted => bail!("unknown job {jid}"),
                    Some((false, exit, duration_ms)) => {
                        return Ok(json!({
                            "event": "job_completed",
                            "job_id": jid,
                            "exit": exit,
                            "duration_ms": duration_ms,
                        }));
                    }
                    _ => {}
                }
            }
            if !watched_agents.is_empty() {
                let agents = shared.agents.lock().unwrap();
                for name in &watched_agents {
                    match agents.values().find(|a| a.name == *name) {
                        None if !untargeted => bail!("unknown subagent {name:?}"),
                        Some(a) if a.active.load(Ordering::SeqCst) => {}
                        _ => return Ok(json!({ "event": "agent_finished", "agent": name })),
                    }
                }
            }
            if untargeted {
                if shared.question_done_seq.load(Ordering::SeqCst) != start_question {
                    return Ok(json!({ "event": "question_answered" }));
                }
                if shared.inbox_seq.load(Ordering::SeqCst) != start_inbox {
                    return Ok(json!({ "event": "agent_message" }));
                }
                let has_pending_questions = !shared.pending_questions.lock().unwrap().is_empty();
                if watched_jobs.is_empty() && watched_agents.is_empty() && !has_pending_questions {
                    return Ok(json!({ "event": "idle" }));
                }
            } else if let Some(name) = watched_agents.first()
                && let Some(start) = start_target_inbox
                && shared
                    .agents
                    .lock()
                    .unwrap()
                    .values()
                    .find(|a| a.name == *name)
                    .is_some_and(|a| a.inbox_seq.load(Ordering::SeqCst) != start)
            {
                return Ok(json!({ "event": "agent_message", "agent": name }));
            }

            tokio::select! {
                _ = &mut cancelled => bail!("interrupted by user"),
                _ = &mut wake_fut => {}
                _ = &mut job_fut => {}
                _ = async {
                    match deadline {
                        Some(d) => tokio::time::sleep_until(d).await,
                        None => std::future::pending::<()>().await,
                    }
                } => return Ok(json!({ "event": "timeout" })),
            }
        }
    }

    pub async fn ask_user(&self, questions: Vec<QuestionSpec>) -> Result<String> {
        let ctx = self.engine_ctx("question")?;
        let shared = ctx.shared()?;
        if ctx.depth > 0 {
            bail!("subagents cannot ask the user directly; report your question to the parent instead");
        }
        if !shared.has_question_ui.load(Ordering::SeqCst) {
            bail!(
                "no interactive user is attached to answer questions right now; proceed with your best judgment or ask in your final message"
            );
        }
        let seq = shared.question_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let id = format!("q_{seq}");
        let (tx, rx) = oneshot::channel();
        shared.pending_questions.lock().unwrap().insert(id.clone(), tx);
        let _ = self.events_tx.send(AgentEvent::QuestionRequested {
            id: id.clone(),
            questions: questions.clone(),
        });

        let weak_shared = Arc::downgrade(&shared);
        let events_tx = self.events_tx.clone();
        let timeout = shared.question_timeout;
        let watch_id = id.clone();
        tokio::spawn(async move {
            let unanswered = |timed_out| QuestionResponse {
                answers: Vec::new(),
                cancelled: true,
                timed_out,
            };
            let (mut response, wake) = tokio::select! {
                res = rx => match res {
                    Ok(resp) => (resp, true),
                    Err(_) => (unanswered(false), false),
                },
                _ = tokio::time::sleep(timeout) => {
                    let Some(shared) = weak_shared.upgrade() else { return };
                    if shared.pending_questions.lock().unwrap().remove(&watch_id).is_none() {
                        return;
                    }
                    (unanswered(true), true)
                }
            };
            if response.answers.is_empty() {
                response.answers = questions
                    .into_iter()
                    .map(|q| QuestionAnswer {
                        question: q.question,
                        header: q.header,
                        selected: Vec::new(),
                        other: None,
                    })
                    .collect();
            }
            if !wake {
                let _ = events_tx.send(AgentEvent::QuestionAnswered { id: watch_id, response });
                return;
            }
            let _ = events_tx.send(AgentEvent::QuestionAnswered {
                id: watch_id.clone(),
                response: response.clone(),
            });
            if let Some(shared) = weak_shared.upgrade() {
                let _ = shared.inbox_tx.send(InboxItem::Question {
                    id: watch_id,
                    response,
                });
                shared.inbox_seq.fetch_add(1, Ordering::SeqCst);
                shared.question_done_seq.fetch_add(1, Ordering::SeqCst);
                shared.wake_notify.notify_waiters();
            }
        });

        Ok(id)
    }

    pub async fn loop_control(&self, req: LoopRequest) -> Result<Value> {
        let ctx = self.engine_ctx("loop")?;
        let shared = ctx.shared()?;
        if ctx.depth > 0 {
            bail!("loops belong to the main thread; ask the parent to schedule recurring wakeups");
        }
        let action = req.action.trim().to_ascii_lowercase();
        let action = match action.as_str() {
            "" if req.interval.is_some() || req.prompt.is_some() => "add",
            "" if req.id.is_some() => "cancel",
            "" => "list",
            action => action,
        };
        match action {
            "add" => {
                let raw_interval = req
                    .interval
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| anyhow!("loop add needs an `interval` (e.g. 5m, 1h, 1h20m)"))?;
                let interval = parse_interval(raw_interval)?;
                let prompt = req
                    .prompt
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| anyhow!("loop add needs a `prompt`"))?
                    .to_owned();
                let snap = shared.loops.add(interval, prompt, req.max_runs);
                shared.loops_updated();
                Ok(json!({
                    "id": snap.id,
                    "every": format_interval(snap.interval_secs),
                    "interval_secs": snap.interval_secs,
                    "prompt": snap.prompt,
                    "remaining": snap.remaining,
                }))
            }
            "list" => {
                let list: Vec<Value> = shared
                    .loops
                    .list()
                    .into_iter()
                    .map(|l| {
                        json!({
                            "id": l.id,
                            "every": format_interval(l.interval_secs),
                            "next_in_secs": l.secs_until_next(),
                            "fired": l.fired,
                            "remaining": l.remaining,
                            "prompt": l.prompt,
                        })
                    })
                    .collect();
                Ok(Value::Array(list))
            }
            "cancel" | "stop" | "remove" => {
                let removed = shared.loops.cancel(req.id.as_deref());
                shared.loops_updated();
                Ok(json!({
                    "cancelled": removed,
                    "active": shared.loops.list().len(),
                }))
            }
            other => bail!("unknown loop action {other:?} (expected add, list, or cancel)"),
        }
    }
}
