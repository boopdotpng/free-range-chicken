//! Turn loop, model streaming + retry, and tool call scheduling / dispatch.
use super::{Engine, MODEL_RETRIES, PastCeiling, Steer, TurnReport};
use crate::broker::{LoopRequest, ToolBroker, clip_shell_output, truncate_one_line};
use crate::handoff::UserWords;
use crate::profile;
use crate::repl::CodeRepl;
use crate::types::{
    AgentEvent, AudioAttachment, HistoryItem, ImageAttachment, UserSource, WireToolCall,
    parse_questions_value,
};
use crate::wire::{TurnOutput, WireEvent};
use anyhow::{Result, anyhow, bail};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot, watch};

impl Engine {
    /// Run one user turn to completion (or cancel).
    pub async fn run_turn(
        &mut self,
        text: &str,
        images: Vec<ImageAttachment>,
    ) -> Result<TurnReport> {
        self.run_turn_media(text, images, Vec::new()).await
    }

    /// Like `run_turn`, with recorded voice notes attached to the user message.
    pub async fn run_turn_media(
        &mut self,
        text: &str,
        images: Vec<ImageAttachment>,
        audio: Vec<AudioAttachment>,
    ) -> Result<TurnReport> {
        self.run_turn_core(Some((text, images, audio))).await
    }

    /// Continue from a `ContextFull` pause without fabricating an extra user message in history.
    pub async fn continue_past_ceiling(&mut self) -> Result<TurnReport> {
        self.past_ceiling = PastCeiling::UntilCompaction;
        self.run_turn_core(None).await
    }

    async fn run_turn_core(
        &mut self,
        user_input: Option<(&str, Vec<ImageAttachment>, Vec<AudioAttachment>)>,
    ) -> Result<TurnReport> {
        {
            let mut input = self.shared.input.lock().unwrap();
            if self.shared.closed.load(Ordering::SeqCst) || std::mem::take(&mut input.pending_cancel) {
                return Ok(TurnReport {
                    final_text: String::new(),
                    cancelled: true,
                    elapsed_ms: 0,
                    summary: String::new(),
                    context_full: false,
                });
            }
            // Between model calls there may be no watchers. `send` would lose the reset.
            self.shared.cancel_tx.send_replace(false);
            input.running = true;
        }
        let started = Instant::now();
        let res = self.run_turn_inner(user_input).await;
        if matches!(&res, Ok((_, false, false))) {
            self.maybe_compact(true).await;
        }
        let snap_model = self
            .applied_model
            .clone()
            .unwrap_or_else(|| self.shared.model.lock().unwrap().slug.clone());
        *self.shared.history_snapshot.lock().unwrap() = (snap_model, self.history.clone());
        *self.shared.current_activity.lock().unwrap() = None;
        *self.shared.last_activity_at.lock().unwrap() = Instant::now();
        self.shared.input.lock().unwrap().running = false;
        if let Err(e) = &res {
            self.emit(AgentEvent::Error {
                message: format!("{e:#}"),
            });
        }
        let elapsed_ms = started.elapsed().as_millis() as u64;
        let summary = self.broker.stats.summary();
        self.emit(AgentEvent::TurnFinished {
            elapsed_ms,
            summary: summary.clone(),
            cancelled: matches!(&res, Ok((_, true, _))),
        });
        res.map(|(final_text, cancelled, context_full)| TurnReport {
            final_text,
            cancelled,
            elapsed_ms,
            summary,
            context_full,
        })
    }

    async fn run_turn_inner(
        &mut self,
        user_input: Option<(&str, Vec<ImageAttachment>, Vec<AudioAttachment>)>,
    ) -> Result<(String, bool, bool)> {
        self.broker.stats.reset();
        self.compactions_this_turn = 0;
        if let Some((text, images, audio)) = user_input {
            let source = if std::mem::take(&mut self.next_turn_is_wake) {
                UserSource::Wakeup
            } else {
                self.record_user_words(text).await;
                UserSource::Human
            };
            let questions = std::mem::take(&mut self.next_turn_questions);
            self.flush_pending_notices().await;
            self.push(HistoryItem::User {
                source,
                text: text.to_string(),
                images,
                audio,
                questions,
            })
            .await;
        }
        self.emit(AgentEvent::TurnStarted {
            turn_id: self.model_calls + 1,
        });

        loop {
            self.flush_pending_notices().await;
            self.maybe_compact(false).await;
            if *self.shared.cancel_tx.borrow() {
                return Ok((String::new(), true, false));
            }
            let estimate = self.estimated_next_input();
            if estimate >= self.ceiling() && self.past_ceiling == PastCeiling::No {
                self.emit(AgentEvent::ContextFull {
                    estimated_tokens: estimate,
                    ceiling: self.ceiling(),
                });
                return Ok((String::new(), false, true));
            }

            let request_len = self.history.len();
            self.model_calls += 1;
            self.broker.begin_turn(self.model_calls);
            let snap_model = self
                .applied_model
                .clone()
                .unwrap_or_else(|| self.shared.model.lock().unwrap().slug.clone());
            *self.shared.history_snapshot.lock().unwrap() = (snap_model, self.history.clone());
            let call_started = Instant::now();

            let (out, results, meta) = self.model_call_with_tools().await?;
            let wall_ms = call_started.elapsed().as_millis() as u64;
            // The user may interrupt after the stream finished, while tools were running.
            let cancelled = out.cancelled || *self.shared.cancel_tx.borrow();

            // Telemetry for every model call, including cancelled ones, attributed to the exact
            // model/effort/fast tier sent on the wire.
            {
                let session = self.session.lock().await;
                let _ = session.record_turn_telemetry(
                    &meta.model,
                    meta.effort.as_wire(),
                    meta.fast,
                    &out.usage,
                    self.broker.tool_calls_this_turn.load(Ordering::SeqCst),
                    self.broker.tool_errors_this_turn.load(Ordering::SeqCst),
                    self.broker.duplicate_reads_this_turn.load(Ordering::SeqCst),
                    wall_ms,
                    cancelled,
                );
            }
            if !out.cancelled {
                self.sent_len = request_len;
                self.last_usage = out.usage.clone();
                self.shared.context_tokens.store(
                    out.usage.input_tokens + out.usage.output_tokens,
                    Ordering::SeqCst,
                );
                *self.shared.last_activity_at.lock().unwrap() = Instant::now();
                self.emit(AgentEvent::UsageUpdated {
                    usage: out.usage,
                    model: Some(meta.model),
                    fast: Some(meta.fast),
                    cache_drop_warning: out.cache_drop_warning,
                });
            }

            let had_tool_calls = !results.is_empty();
            let first_item = self.history.len();
            for item in out.items {
                self.push(item).await;
            }
            for (call_id, is_custom, result) in results {
                self.push(HistoryItem::ToolOutput {
                    call_id,
                    is_custom,
                    output: result.output,
                    images: result.images,
                })
                .await;
            }

            if cancelled {
                self.push(HistoryItem::notice(
                    UserSource::Interrupted,
                    "[The user interrupted this turn.]".into(),
                ))
                .await;
                return Ok((String::new(), true, false));
            }

            if had_tool_calls {
                // Finished jobs, subagent mail, due loops, and question answers go to the model now.
                let wake = self.take_wakeup();
                if !wake.is_empty() {
                    self.push(HistoryItem::wakeup(wake.text(), wake.question_responses()))
                        .await;
                }
            }

            let steers = self.take_steers_or_finish(had_tool_calls);
            if !steers.is_empty() {
                self.inject_steers(steers).await;
            } else if !had_tool_calls {
                let answer = self.history[first_item..].iter().rev().find_map(|item| match item {
                    HistoryItem::AssistantMessage { text, .. } => Some(text.clone()),
                    _ => None,
                });
                return Ok((answer.unwrap_or_default(), false, false));
            }
        }
    }

    async fn inject_steers(&mut self, steers: Vec<Steer>) {
        // Parent mail is already visible via MessageSent. Acknowledge only human drafts,
        // even when both kinds of message arrive at the same boundary.
        let mut messages = Vec::with_capacity(steers.len());
        let mut drafts = Vec::new();
        let mut images = Vec::new();
        let mut audio = Vec::new();
        for steer in steers {
            if !steer.from_parent {
                self.record_user_words(&steer.text).await;
                drafts.push(steer.text.clone());
            }
            messages.push(steer.text);
            images.extend(steer.images);
            audio.extend(steer.audio);
        }
        self.push(HistoryItem::User {
            source: UserSource::Human,
            text: messages.join("\n\n"),
            images,
            audio,
            questions: Vec::new(),
        })
        .await;
        if !drafts.is_empty() {
            self.emit(AgentEvent::SteerInjected { text: drafts.join("\n\n") });
        }
    }

    async fn flush_pending_notices(&mut self) {
        let notices = std::mem::take(&mut *self.shared.pending_notices.lock().unwrap());
        for text in notices {
            self.push(HistoryItem::notice(UserSource::Context, text))
                .await;
        }
    }

    async fn record_user_words(&self, text: &str) {
        let words = UserWords {
            time: chrono::Local::now().format("%H:%M").to_string(),
            text: text.to_string(),
        };
        let _ = self.session.lock().await.record_user_words(&words);
    }

    /// One model call with overlapping tool execution, plus retries for failures that happen
    /// before anything was streamed.
    async fn model_call_with_tools(&mut self) -> Result<ModelCall> {
        let mut attempt = 0;
        loop {
            attempt += 1;
            let (res, streamed_anything) = self.model_call_once().await;
            match res {
                Ok(v) => return Ok(v),
                Err(e) if !streamed_anything && attempt <= MODEL_RETRIES && is_retryable(&e) => {
                    let wait = Duration::from_millis(1000 * (1 << (attempt - 1)));
                    self.emit(AgentEvent::Error {
                        message: format!(
                            "model request failed ({}); retrying in {}s",
                            truncate_one_line(&format!("{e:#}"), 160),
                            wait.as_secs()
                        ),
                    });
                    let mut cancel_rx = self.shared.cancel_tx.subscribe();
                    tokio::select! {
                        _ = tokio::time::sleep(wait) => {}
                        _ = cancel_rx.wait_for(|c| *c) => {
                            let s = *self.shared.settings.lock().unwrap();
                            let model = self.shared.model.lock().unwrap().slug.clone();
                            let meta = CallMeta { model, effort: s.effort, fast: s.fast };
                            return Ok((TurnOutput::cancelled(Vec::new()), Vec::new(), meta));
                        }
                    }
                    // Deliver any queued steers or wakeups that arrived while the failed
                    // request was hanging, so retries never leave user messages stuck behind.
                    let wake = self.take_wakeup();
                    if !wake.is_empty() {
                        self.push(HistoryItem::wakeup(wake.text(), wake.question_responses()))
                            .await;
                    }
                    let steers = self.take_steers_or_finish(true);
                    if !steers.is_empty() {
                        self.inject_steers(steers).await;
                    }
                }
                Err(e) => return Err(e),
            }
        }
    }

    async fn model_call_once(&mut self) -> (Result<ModelCall>, bool) {
        let cfg = self.request_config();
        let meta = CallMeta {
            model: cfg.model.clone(),
            effort: cfg.effort,
            fast: cfg.fast_tier,
        };
        self.emit(AgentEvent::ModelRequestStarted {
            model_call: self.model_calls,
        });
        let exec = ToolExec {
            broker: self.broker.clone(),
            repl: self.repl.clone(),
            cancel: self.shared.cancel_tx.subscribe(),
            generation: self.broker.cancel_gen(),
        };
        let (wtx, mut wrx) = mpsc::unbounded_channel::<WireEvent>();
        let cancel_rx = self.shared.cancel_tx.subscribe();
        let model = self.model.clone();
        let history = &self.history;
        let events_tx = self.events_tx.clone();
        let stream = async move { model.stream_turn(&cfg, history, wtx, cancel_rx).await };

        let (seq_tx, mut seq_rx) =
            mpsc::unbounded_channel::<(WireToolCall, oneshot::Sender<ToolResult>)>();
        let worker = tokio::spawn(async move {
            let mut running = tokio::task::JoinSet::new();
            let mut group = None;
            while let Some((tc, tx)) = seq_rx.recv().await {
                let g = profile::concurrency_group(&tc.name);
                // A call outside the running group is a barrier, including backfilled calls.
                if g.is_none() || g != group {
                    while running.join_next().await.is_some() {}
                }
                group = g;
                if g.is_some() {
                    let exec = exec.clone();
                    running.spawn(async move {
                        let _ = tx.send(exec.run(tc).await);
                    });
                } else {
                    let _ = tx.send(exec.run(tc).await);
                }
            }
            while running.join_next().await.is_some() {}
        });
        let dispatch = async {
            let mut streamed_anything = false;
            let mut pending = Vec::new();
            let mut dispatched = HashSet::new();
            let mut item_to_call: HashMap<String, String> = HashMap::new();

            while let Some(ev) = wrx.recv().await {
                let event = match ev {
                    WireEvent::ModelWaiting { waiting } => AgentEvent::ModelWaiting { waiting },
                    WireEvent::ReasoningStarted { item_id } => AgentEvent::ReasoningStarted { item_id },
                    WireEvent::ReasoningDone { item_id } => AgentEvent::ReasoningDone { item_id },
                    WireEvent::ReasoningSummaryDelta { item_id, delta } => {
                        streamed_anything = true;
                        AgentEvent::ReasoningSummaryDelta { item_id, delta }
                    }
                    WireEvent::ReasoningSummaryDone { item_id, full } => {
                        AgentEvent::ReasoningSummaryDone { item_id, full }
                    }
                    WireEvent::TextDelta { phase, delta, .. } => {
                        streamed_anything = true;
                        AgentEvent::TextDelta { phase, delta }
                    }
                    WireEvent::TextDone { phase, full, .. } => AgentEvent::TextDone { phase, full },
                    WireEvent::ToolCallStarted { id, call_id, name, .. } => {
                        streamed_anything = true;
                        item_to_call.insert(id, call_id.clone());
                        AgentEvent::ToolCallStarted { call_id, name }
                    }
                    WireEvent::ToolCallArgsDelta { item_id, delta } => {
                        let call_id = item_to_call.get(&item_id).cloned().unwrap_or(item_id);
                        AgentEvent::ToolInputDelta { call_id, delta }
                    }
                    WireEvent::ToolCallReady(tc) => {
                        streamed_anything = true;
                        if dispatched.insert(tc.call_id.clone()) {
                            pending.push(schedule(&seq_tx, tc, false));
                        }
                        continue;
                    }
                };
                let _ = events_tx.send(event);
            }
            (pending, dispatched, streamed_anything)
        };

        let (out, (mut pending, mut dispatched, streamed_anything)) =
            tokio::join!(stream, dispatch);

        let out = match out {
            Ok(o) => o,
            Err(e) => {
                drop(seq_tx);
                // The response is lost, but tools may already have run: wait for them and tell
                // the model what happened so history matches reality.
                if !pending.is_empty() {
                    let mut lines = Vec::with_capacity(pending.len());
                    for p in pending {
                        let r = p.rx.await.unwrap_or_else(|_| ToolResult::error("tool task failed"));
                        lines.push(format!(
                            "- {}({}) -> {}",
                            p.name,
                            truncate_one_line(&p.arguments, 120),
                            truncate_one_line(&r.output, 200)
                        ));
                    }
                    let _ = worker.await;
                    // Tools were reduced to 200-char notices, so don't claim the model saw full reads.
                    self.broker.clear_read_cache().await;
                    self.push(HistoryItem::notice(
                        UserSource::Recovery,
                        format!(
                            "[The previous response failed mid-stream ({}). These tool calls had already run:\n{}]",
                            truncate_one_line(&format!("{e:#}"), 200),
                            lines.join("\n")
                        ),
                    ))
                    .await;
                }
                return (Err(e), streamed_anything);
            }
        };

        // Any tool call in the final items that never got a ready event (e.g. backfilled from
        // response.completed) still has to run, unless the turn was cancelled.
        for item in &out.items {
            if let HistoryItem::ToolCall {
                id,
                call_id,
                name,
                is_custom,
                arguments,
            } = item
            {
                if !dispatched.insert(call_id.clone()) {
                    continue;
                }
                let tc = WireToolCall {
                    id: id.clone(),
                    call_id: call_id.clone(),
                    name: name.clone(),
                    is_custom: *is_custom,
                    arguments: arguments.clone(),
                };
                pending.push(schedule(&seq_tx, tc, out.cancelled));
            }
        }
        drop(seq_tx);

        let mut results = Vec::with_capacity(pending.len());
        for p in pending {
            let r = if out.cancelled {
                match tokio::time::timeout(Duration::from_secs(5), p.rx).await {
                    Ok(Ok(r)) => r,
                    _ => ToolResult::error("interrupted by user"),
                }
            } else {
                p.rx.await
                    .unwrap_or_else(|_| ToolResult::error("tool task failed"))
            };
            results.push((p.call_id, p.is_custom, r));
        }
        if !out.cancelled {
            let _ = worker.await;
        }
        (Ok((out, results, meta)), streamed_anything)
    }
}

fn is_retryable(e: &anyhow::Error) -> bool {
    let s = format!("{e:#}").to_ascii_lowercase();
    let fatal = [
        "not logged in",
        "expired",
        "401",
        "403",
        "invalid_request",
        "context_length",
        "context window",
        "prefix_mismatch",
        "unsupported",
    ];
    !fatal.iter().any(|f| s.contains(f))
}

// ---------------------------------------------------------------------------------------------
// Tool execution

#[derive(Debug, Clone)]
pub struct ToolResult {
    pub output: String,
    pub images: Vec<ImageAttachment>,
    pub ok: bool,
}

impl ToolResult {
    fn ok(output: String) -> Self {
        Self {
            output,
            images: Vec::new(),
            ok: true,
        }
    }
    fn error(msg: impl std::fmt::Display) -> Self {
        Self {
            output: format!("Error: {msg:#}"),
            images: Vec::new(),
            ok: false,
        }
    }
}

/// The exact request parameters sent on the wire for one model call.
struct CallMeta {
    model: String,
    effort: crate::types::ReasoningEffort,
    fast: bool,
}

/// Stream output, tool results in call order, and the wire parameters used.
type ModelCall = (TurnOutput, Vec<(String, bool, ToolResult)>, CallMeta);

struct PendingCall {
    call_id: String,
    is_custom: bool,
    name: String,
    arguments: String,
    rx: oneshot::Receiver<ToolResult>,
}

fn schedule(
    seq_tx: &mpsc::UnboundedSender<(WireToolCall, oneshot::Sender<ToolResult>)>,
    tc: WireToolCall,
    cancelled: bool,
) -> PendingCall {
    let (tx, rx) = oneshot::channel();
    let pending = PendingCall {
        call_id: tc.call_id.clone(),
        is_custom: tc.is_custom,
        name: tc.name.clone(),
        arguments: tc.arguments.clone(),
        rx,
    };
    if cancelled {
        let _ = tx.send(ToolResult::error(INTERRUPTED_CALL));
    } else {
        let _ = seq_tx.send((tc, tx));
    }
    pending
}

const INTERRUPTED_CALL: &str = "not run: the user interrupted this turn";

// Freeform tools also accept a JSON wrapper with the input under `code` or `patch`.
fn freeform(raw: String, key: &str) -> String {
    serde_json::from_str::<Value>(&raw)
        .ok()
        .and_then(|v| v[key].as_str().map(str::to_owned))
        .unwrap_or(raw)
}

fn parse_args(raw: &str) -> Result<Value> {
    if raw.trim().is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_str(raw).map_err(|e| {
        anyhow!("arguments are not valid JSON ({e}): {}", truncate_one_line(raw, 200))
    })
}

#[derive(Clone)]
struct ToolExec {
    broker: Arc<ToolBroker>,
    repl: Arc<CodeRepl>,
    cancel: watch::Receiver<bool>,
    generation: u64,
}

impl ToolExec {
    async fn run(&self, tc: WireToolCall) -> ToolResult {
        // Never start a queued call after the user interrupted.
        if *self.cancel.borrow() || self.broker.cancel_gen() != self.generation {
            return ToolResult::error(INTERRUPTED_CALL);
        }
        let mut r = crate::broker::CALL_ID
            .scope(tc.call_id, self.dispatch(&tc.name, tc.arguments))
            .await
            .unwrap_or_else(ToolResult::error);
        r.output = self
            .broker
            .clip_and_log(&tc.name, r.output, profile::TOOL_OUTPUT_MAX_BYTES)
            .await;
        r
    }

    async fn dispatch(&self, name: &str, raw: String) -> Result<ToolResult> {
        let output = match name {
            "code" => {
                let o = self.repl.eval_at(freeform(raw, "code"), self.generation).await?;
                return Ok(ToolResult { output: o.output, images: o.images, ok: o.ok });
            }
            "edit" => {
                let deltas = self.broker.edit_patch(&freeform(raw, "patch"), false).await?;
                crate::patch::render_receipt(&deltas)
            }
            "read" => {
                let args = parse_args(&raw)?;
                let path = args["path"].as_str().ok_or_else(|| anyhow!("read needs a `path`"))?;
                let line = |key: &str| args[key].as_u64().map(|n| n as usize);
                let full = args["full"].as_bool().unwrap_or(false);
                let rr = self.broker.read_file(
                    path, line("start_line"), line("end_line"), false, full, false,
                ).await?;
                return Ok(ToolResult {
                    output: rr.text,
                    images: rr.image.into_iter().collect(),
                    ok: true,
                });
            }
            "bash" => return self.bash(&parse_args(&raw)?).await,
            "mcp" => return self.mcp(&parse_args(&raw)?).await,
            "agent" => {
                let args = parse_args(&raw)?;
                let prompt = args["prompt"].as_str().ok_or_else(|| anyhow!("agent needs a `prompt`"))?;
                let fork = args["fork"].as_bool();
                let background = args["background"].as_bool().unwrap_or(false);
                let r = self.broker.run_subagent(prompt.to_owned(), fork, None, background, false).await?;
                let path = r.transcript.display();
                if background {
                    format!(
                        "Started {} in the background. It communicates via message(\"parent\", ...). Transcript: {path}",
                        r.name
                    )
                } else {
                    format!("{}\n\n[{} · subagent transcript: {path}]", r.text, r.name)
                }
            }
            "message" => {
                let args = parse_args(&raw)?;
                let (Some(to), Some(text)) = (args["to"].as_str(), args["text"].as_str()) else {
                    bail!("message needs `to` and `text`");
                };
                self.broker.send_message(to, text.to_owned(), false).await?
            }
            "ask" => {
                let questions = parse_questions_value(&parse_args(&raw)?)?;
                let id = self.broker.ask_user(questions).await?;
                format!("Question sent to the user ({id}). Their answer will arrive when they respond.")
            }
            "loop" => {
                let req: LoopRequest = serde_json::from_value(parse_args(&raw)?)
                    .map_err(|e| anyhow!("invalid loop arguments: {e}"))?;
                let v = self.broker.loop_control(req).await?;
                serde_json::to_string_pretty(&v).unwrap_or_else(|_| v.to_string())
            }
            other => {
                let has_mcp = self
                    .broker
                    .engine
                    .get()
                    .and_then(|e| e.shared.upgrade())
                    .is_some_and(|s| s.has_mcp);
                let list = if has_mcp {
                    "read, bash, edit, agent, message, ask, loop, mcp, code"
                } else {
                    "read, bash, edit, agent, message, ask, loop, code"
                };
                bail!("unknown tool '{other}'. Available tools: {list}.");
            }
        };
        Ok(ToolResult::ok(output))
    }

    async fn bash(&self, args: &Value) -> Result<ToolResult> {
        let command = args["command"].as_str().ok_or_else(|| anyhow!("bash needs a `command`"))?;
        let timeout = args["timeout_ms"].as_u64();
        let cwd = args["cwd"].as_str();
        let stdin_pipe = args["stdin"].as_bool().unwrap_or(false);
        let raw = args["raw"].as_bool().unwrap_or(false);
        let r = self.broker.bash_run(command, cwd, timeout, stdin_pipe, false).await?;
        let (shown_out, shown_err) = if raw {
            (std::borrow::Cow::Borrowed(r.stdout.as_str()), std::borrow::Cow::Borrowed(r.stderr.as_str()))
        } else {
            (
                crate::runs::scrub_terminal_noise(&r.stdout),
                crate::runs::scrub_terminal_noise(&r.stderr),
            )
        };
        let body = clip_shell_output(&shown_out, &shown_err, profile::BASH_OUTPUT_MAX_BYTES);
        let seconds = r.duration_ms as f64 / 1000.0;
        let id_suffix = if r.id > 0 { format!(" · #{}", r.id) } else { String::new() };
        let mut output = match (&r.job_id, r.exit) {
            (Some(job), _) => {
                let tag = if r.id > 0 { format!("{job} (#{})", r.id) } else { job.clone() };
                format!("running in background as {tag} (after {seconds:.1}s); exit notification arrives on completion\n")
            }
            (None, Some(code)) => format!("exit {code} · {seconds:.1}s{id_suffix}\n"),
            (None, None) => format!("killed by a signal · {seconds:.1}s{id_suffix}\n"),
        };
        output.push_str(if body.is_empty() { "(no output)" } else { &body });
        if let Some(hint) = &r.fence_hint {
            if !output.ends_with('\n') {
                output.push('\n');
            }
            output.push_str(hint);
        }
        if shown_out.len() + shown_err.len() > profile::BASH_OUTPUT_MAX_BYTES {
            if r.id > 0 {
                output.push_str(&format!("\n[full output: #{} · {}]", r.id, r.log));
            } else {
                output.push_str(&format!("\n[full output: {}]", r.log));
            }
        }
        Ok(ToolResult {
            output,
            images: Vec::new(),
            ok: r.exit.map(|c| c == 0).unwrap_or(r.job_id.is_some()),
        })
    }

    async fn mcp(&self, args: &Value) -> Result<ToolResult> {
        let server = args["server"].as_str().ok_or_else(|| anyhow!("mcp needs a `server`"))?;
        let Some(tool) = args["tool"].as_str() else {
            return self.broker.mcp.describe_server(server).await.map(ToolResult::ok);
        };
        if args["describe"].as_bool() == Some(true) {
            return self.broker.mcp.describe_tool(server, tool).await.map(ToolResult::ok);
        }
        let arguments = args.get("arguments").cloned().unwrap_or_else(|| json!({}));
        let timeout_ms = args["timeout_ms"].as_u64();
        let (out, images) = self
            .broker
            .mcp_call(server, tool, arguments, timeout_ms, false)
            .await?;
        // Preserve multi-block / structuredContent envelopes without concatenating JSON + notices.
        let output = if out.structured_content.is_some() || out.content.len() > 1 {
            let mut env = json!({ "content": out.content, "isError": out.is_error });
            if let Some(sc) = out.structured_content {
                env["structuredContent"] = sc;
            }
            serde_json::to_string_pretty(&env).unwrap_or(out.text)
        } else {
            out.text
        };
        Ok(ToolResult { output, images, ok: !out.is_error })
    }
}
