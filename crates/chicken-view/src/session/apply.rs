//! Live `AgentEvent` and `Wakeup` reduction into [`Session`].
use super::{
    compaction_divider_text, fence_divider, job_row, question_block, step_at, AgentView, Applied,
    Block, Job, NowState, NowStep, PendingCompaction, Session, StreamArg, Tone, Voice,
};
use crate::activity::{self, StepKind};
use crate::format::{clean, one_line};
use crate::stretch::{Outcome, Step};
use chicken_core::broker::image_mime_for_path;
use chicken_core::engine::{InboxItem, PARENT_MESSAGE_PREFIX, Wakeup};
use chicken_core::types::AgentEvent;
use std::path::{Path, PathBuf};
use std::time::Instant;

impl Session {
    pub fn apply(&mut self, ev: &AgentEvent) {
        self.apply_at(ev, Instant::now());
    }

    pub fn apply_at(&mut self, ev: &AgentEvent, now: Instant) {
        use AgentEvent::*;
        self.rev += 1;
        match ev {
            ModelRequestStarted { .. } => {
                self.saw_text_delta = false;
                self.last_text_item = None;
                if let Some(turn) = &mut self.turn {
                    turn.tools_running = false;
                    turn.quiet_since = Some(now);
                    turn.reasoning_since = None;
                    turn.reasoning_summary = None;
                    turn.reasoning_buffer.clear();
                    turn.reasoning_tokens = 0;
                }
            }
            ReasoningStarted { .. } => {
                if let Some(turn) = &mut self.turn {
                    turn.reasoning_since.get_or_insert(now);
                    turn.quiet_since = None;
                }
            }
            ReasoningTokens { tokens, .. } => {
                self.note_stream(now);
                if let Some(turn) = &mut self.turn {
                    turn.reasoning_since.get_or_insert(now);
                    turn.reasoning_tokens = *tokens;
                }
            }
            ReasoningDone { .. } => {
                let pending = self.turn.as_mut().and_then(|turn| {
                    let elapsed = turn
                        .reasoning_since
                        .take()
                        .map(|s| now.saturating_duration_since(s).as_millis() as u64);
                    turn.reasoning_summary = None;
                    let text = std::mem::take(&mut turn.reasoning_buffer);
                    let tokens = std::mem::take(&mut turn.reasoning_tokens);
                    if !turn.tools_running && !turn.live_edit_running {
                        turn.quiet_since = Some(now);
                    }
                    (tokens > 0 || !text.trim().is_empty()).then_some((text, elapsed, tokens))
                });
                if let Some((text, elapsed_ms, tokens)) = pending {
                    self.push(
                        Block::Thought {
                            tokens,
                            text: clean(text.trim()),
                            elapsed_ms,
                        },
                        false,
                    );
                }
            }
            ModelWaiting { waiting } => {
                if let Some(turn) = &mut self.turn {
                    if *waiting {
                        turn.quiet_since.get_or_insert(now);
                        turn.reasoning_since = None;
                    } else {
                        turn.quiet_since = None;
                    }
                }
            }
            TurnStarted { .. } => {
                if self.turn.is_none() {
                    self.begin_turn(now);
                }
            }
            TextDelta { delta, phase } => {
                self.note_stream(now);
                if !delta.is_empty() {
                    self.saw_text_delta = true;
                }
                if let Some(turn) = &mut self.turn {
                    turn.reasoning_since = None;
                    turn.reasoning_summary = None;
                    turn.now_step = None;
                }
                self.voice = Voice::from_phase(phase.as_deref());
                if let Some(chunk) = self.text_chunks.push(delta, now) {
                    self.append_text(&chunk, now);
                }
            }
            TextDone { full, phase } => {
                let saw_delta = std::mem::take(&mut self.saw_text_delta);
                if let Some(turn) = &mut self.turn {
                    turn.reasoning_since = None;
                    turn.reasoning_summary = None;
                    turn.now_step = None;
                }
                self.voice = Voice::from_phase(phase.as_deref());
                self.flush_prose(now);
                let item = self.text.take().or_else(|| self.last_text_item.take());
                self.last_text_item = None;
                if let Some(i) = item {
                    if let Block::Assistant(_, voice) = &mut self.items[i].block
                        && *voice != self.voice
                    {
                        *voice = self.voice;
                        self.touch(i);
                    }
                } else if !saw_delta && !full.is_empty() {
                    self.close_stretch(now);
                    self.push(Block::Assistant(clean(full), self.voice), true);
                }
                self.flush_deferred_blocks();
            }
            ReasoningSummaryDelta { delta, .. } => {
                self.note_stream(now);
                if let Some(turn) = &mut self.turn {
                    turn.reasoning_since.get_or_insert(now);
                    turn.reasoning_buffer.push_str(delta);
                    if let Some(headline) = extract_thought_headline(&turn.reasoning_buffer) {
                        turn.reasoning_summary = Some(headline);
                    }
                }
            }
            ReasoningSummaryDone { full, .. } => {
                let tokens = self.turn.as_mut().map_or(0, |t| std::mem::take(&mut t.reasoning_tokens));
                let elapsed_ms = self.turn.as_mut().and_then(|turn| {
                    let elapsed = turn
                        .reasoning_since
                        .take()
                        .map(|s| now.saturating_duration_since(s).as_millis() as u64);
                    turn.reasoning_summary = None;
                    turn.reasoning_buffer.clear();
                    elapsed
                });
                let cleaned = clean(full.trim());
                if !cleaned.is_empty() {
                    self.push(
                        Block::Thought {
                            tokens,
                            text: cleaned,
                            elapsed_ms,
                        },
                        false,
                    );
                }
            }
            ToolInputDelta { call_id, delta } => {
                self.note_stream(now);
                if let Some(args) = self.message_args.get_mut(call_id) {
                    args.push_str(delta);
                }
                let Some(&at) = self.calls.get(call_id) else { return };
                let tool_name = step_at(&mut self.items, at).tool.clone();
                let mut now_update: Option<(String, usize)> = None;
                if let Some(arg) = self.call_args.get_mut(call_id) {
                    arg.push(delta);
                    let lines = arg.lines;
                    let preview = activity::peek_input(&tool_name, &arg.prefix);
                    let step = step_at(&mut self.items, at);
                    step.streaming_lines = lines;
                    if let Some(target) = preview {
                        step.preview_target = Some(target.clone());
                        now_update = Some((target, lines));
                    } else if let Some(prev) = step.preview_target.clone() {
                        now_update = Some((prev, lines));
                    }
                }
                if matches!(tool_name.as_str(), "edit" | "apply_patch" | "patch") {
                    let ph = self.patch_headers.entry(call_id.clone()).or_default();
                    let label = ph.push_patch(delta);
                    let files = ph.files.clone();
                    let added = ph.added;
                    let removed = ph.removed;
                    if let Some(label) = label {
                        step_at(&mut self.items, at).preview_target = Some(label);
                    }
                    if let Some(turn) = &mut self.turn {
                        turn.update_live_edit(&files, added, removed);
                    }
                } else if let Some((text, lines)) = now_update
                    && let Some(turn) = &mut self.turn
                    && let Some(ns) = &mut turn.now_step
                    && ns.call_id.as_deref() == Some(call_id.as_str())
                {
                    ns.text = text;
                    ns.lines = lines;
                    ns.updated = now;
                }
                self.touch(at.0);
            }
            ToolCallStarted { call_id, name } => {
                if name == "ask" {
                    return;
                }
                self.note_stream(now);
                if let Some(turn) = &mut self.turn {
                    turn.reasoning_since = None;
                    turn.reasoning_summary = None;
                }
                if name == "message" {
                    self.message_args.insert(call_id.clone(), String::new());
                }
                if activity::peeks_input(name) {
                    let raw = matches!(name.as_str(), "code" | "js");
                    self.call_args.insert(call_id.clone(), StreamArg::new(raw));
                }
                let kind = StepKind::from_tool(name);
                let at = self.add_step(Step::new(Some(call_id.clone()), name, now));
                self.calls.insert(call_id.clone(), at);
                if name == "code" {
                    self.code_steps.push_back(at);
                    if let Some(turn) = &mut self.turn {
                        turn.tools_running = true;
                    }
                }
                let extra = self
                    .stretch
                    .and_then(|i| match &self.items.get(i)?.block {
                        Block::Stretch(s) => Some(
                            s.steps
                                .iter()
                                .filter(|st| st.live() && st.base != StepKind::Edit)
                                .count()
                                .saturating_sub(1),
                        ),
                        _ => None,
                    })
                    .unwrap_or(0);
                if let Some(turn) = &mut self.turn {
                    if kind == StepKind::Edit {
                        turn.start_live_edit();
                    } else {
                        turn.now_step = Some(NowStep {
                            call_id: Some(call_id.clone()),
                            kind,
                            tool: name.clone(),
                            text: String::new(),
                            lines: 0,
                            extra,
                            state: NowState::Streaming,
                            updated: now,
                        });
                    }
                }
            }
            ToolActivityStarted {
                activity_id,
                call_id,
                category,
                label,
                target,
                from_code_mode,
            } => {
                let kind = StepKind::from_activity(*category, label);
                let is_spawn = label == "Subagent";
                self.activity_started(
                    activity_id,
                    call_id,
                    kind,
                    is_spawn,
                    target,
                    *from_code_mode,
                    now,
                );
            }
            ToolActivityFinished {
                activity_id,
                call_id,
                category,
                settled_label,
                detail,
                ok,
                ..
            } => {
                let Some((at, nested)) = self.activities.remove(activity_id) else {
                    return;
                };
                if let Some(agent) = self.agents.get_mut(activity_id)
                    && !ok
                    && !detail.contains("stopped")
                    && !detail.contains("interrupted")
                {
                    agent.failed = Some(one_line(detail, 100));
                }
                let kind = StepKind::from_activity(*category, "");
                let changes = (kind == StepKind::Edit && *ok).then(|| activity::edited_paths(detail));
                let edit_stat = (kind == StepKind::Edit && *ok)
                    .then(|| activity::edit_diffstat(detail))
                    .flatten();
                if let Some(turn) = &mut self.turn {
                    if let Some(paths) = &changes {
                        turn.record_edits(paths, edit_stat);
                    } else if kind == StepKind::Edit && !nested {
                        turn.finish_live_edit();
                    }
                }
                let step = step_at(&mut self.items, at);
                let message = step.base == StepKind::Message;
                let mark = if *ok { "" } else { "! " };
                if nested {
                    step.notes.push(format!("{mark}{}", one_line(settled_label, 120)));
                }
                if let Some(paths) = changes {
                    step.targets.extend(paths.iter().map(|p| activity::file_name(p)));
                    step.paths.extend(paths);
                    if let Some((a, d)) = edit_stat {
                        let (pa, pd) = step.diffstat.unwrap_or((0, 0));
                        step.diffstat = Some((pa + a, pd + d));
                    }
                }
                let mut finished_reason: Option<String> = None;
                let step_is_bg = step.job.is_some();
                if !nested {
                    let outcome = if *ok {
                        Outcome::Ok
                    } else {
                        let reason = activity::failure_reason(step.kind(), settled_label, detail);
                        let prefix = reason.trim_end_matches('…');
                        step.error_hint = activity::error_hint_line(detail)
                            .filter(|h| !h.starts_with(prefix) && !reason.starts_with(h.trim_end_matches('…')));
                        finished_reason = Some(reason.clone());
                        Outcome::Failed(reason)
                    };
                    step.finish(outcome, now);
                }
                if let Some(turn) = &mut self.turn {
                    if !nested && kind != StepKind::Edit {
                        if let Some(ns) = &mut turn.now_step {
                            let same_call = call_id.is_none()
                                || ns.call_id.is_none()
                                || ns.call_id.as_deref() == call_id.as_deref();
                            if same_call && ns.state != NowState::Background {
                                ns.state = if step_is_bg {
                                    NowState::Background
                                } else if let Some(reason) = finished_reason {
                                    NowState::Failed(reason)
                                } else {
                                    NowState::Done
                                };
                                ns.lines = 0;
                                ns.updated = now;
                            }
                        }
                    }
                    turn.tools_running = !self.activities.is_empty() || !self.code_steps.is_empty();
                    if !turn.tools_running && !turn.live_edit_running {
                        turn.quiet_since = Some(now);
                    }
                }
                if let Some(cid) = call_id {
                    self.call_args.remove(cid);
                    self.patch_headers.remove(cid);
                }
                self.touch(at.0);
                if message && *ok && !nested
                    && let Some(args) = call_id.as_ref().and_then(|c| self.message_args.remove(c))
                    && let Some((to, text)) = parse_message(&args)
                {
                    step_at(&mut self.items, at).notes.push(one_line(&text, 160));
                    self.touch(at.0);
                    self.message_sent(to, text, now);
                }
            }
            MessageSent { to, text } => {
                self.message_sent(to.clone(), clean(text), now);
            }
            CodeBlockExecuted {
                call_id,
                code,
                output_preview,
                ok,
                ..
            } => {
                let at = call_id
                    .as_ref()
                    .and_then(|cid| self.calls.get(cid).copied())
                    .inspect(|at| {
                        if let Some(pos) = self.code_steps.iter().position(|x| x == at) {
                            self.code_steps.remove(pos);
                        }
                    })
                    .or_else(|| self.code_steps.pop_front());
                let Some(at) = at else {
                    return;
                };
                let step = step_at(&mut self.items, at);
                let hint = activity::code_preview(code);
                if !hint.is_empty() {
                    step.code_hint = Some(hint);
                }
                let fail_reason = (!*ok).then(|| one_line(output_preview, 100));
                let outcome = match &fail_reason {
                    None => Outcome::Ok,
                    Some(r) => {
                        step.error_hint = activity::error_hint_line(output_preview);
                        Outcome::Failed(r.clone())
                    }
                };
                let step_is_bg = step.job.is_some();
                let step_call_id = step.call_id.clone();
                step.finish(outcome, now);
                if let Some(cid) = step_call_id.as_ref() {
                    self.call_args.remove(cid);
                }
                if let Some(turn) = &mut self.turn {
                    if let Some(ns) = &mut turn.now_step
                        && (ns.call_id.is_none() || ns.call_id == step_call_id)
                        && ns.state != NowState::Background
                    {
                        ns.state = if step_is_bg {
                            NowState::Background
                        } else if let Some(r) = fail_reason {
                            NowState::Failed(r)
                        } else {
                            NowState::Done
                        };
                        ns.lines = 0;
                        ns.updated = now;
                    }
                    turn.tools_running = !self.activities.is_empty() || !self.code_steps.is_empty();
                    if !turn.tools_running && !turn.live_edit_running {
                        turn.quiet_since = Some(now);
                    }
                }
                self.touch(at.0);
            }
            SubagentSpawned {
                activity_id,
                session_id,
                prompt,
                name,
            } => {
                let agent = self
                    .agents
                    .entry(activity_id.clone())
                    .or_insert_with(|| AgentView::new(activity_id, prompt));
                agent.session_id = Some(session_id.clone());
                agent.task = prompt.clone();
                agent.name = name.clone();
                if agent.session.items.is_empty() {
                    agent.session.push(Block::User(clean(prompt)), true);
                }
            }
            SubagentClosed { activity_id } => {
                self.closed_agents.insert(activity_id.clone());
                self.remove_agent(activity_id);
            }
            Subagent { activity_id, event } => self.subagent(activity_id, event, now),
            ImageDisplayed { image, caption } => {
                self.end_prose(now);
                // Close any open stretch first so standalone images stay in chronological
                // order and scroll up instead of pinning beneath a growing stretch.
                self.close_stretch(now);
                self.push_image(image, one_line(caption, 80));
            }
            UsageUpdated {
                usage,
                model,
                fast,
                ..
            } => {
                let slug = model
                    .as_deref()
                    .or(self.model.as_deref())
                    .unwrap_or("");
                let is_fast = fast.unwrap_or_else(|| self.applied.is_some_and(|a| a.fast));
                self.total_usage.add_usage(usage);
                self.usage_calls = self.usage_calls.saturating_add(1);
                self.total_cost_usd +=
                    chicken_core::usage::estimate_api_cost(slug, usage, is_fast);
                self.speed.record(usage);
                self.usage = Some(usage.clone());
                if usage.input_tokens > 0
                    && let Some(pc) = self.pending_compaction.take()
                    && let Some(item) = self.items.get_mut(pc.item_idx)
                    && let Block::Divider { text, .. } = &mut item.block
                {
                    *text = compaction_divider_text(
                        pc.tokens_before,
                        Some(usage.input_tokens),
                        true,
                        pc.waited_ms,
                    );
                    self.touch(pc.item_idx);
                }
            }
            ContextUpdated { used_tokens, context_window } => {
                self.reported_context = Some(*used_tokens);
                if *context_window > 0 {
                    self.context_window = Some(*context_window);
                }
            }
            CompactionUsage { usage, model, fast } => {
                self.total_usage.add_usage(usage);
                self.usage_calls = self.usage_calls.saturating_add(1);
                self.total_cost_usd +=
                    chicken_core::usage::estimate_api_cost(model, usage, *fast);
            }
            SettingsApplied { effort, fast, .. } => {
                self.applied = Some(Applied {
                    effort: *effort,
                    fast: *fast,
                });
            }
            TurnFinished {
                elapsed_ms,
                cancelled,
                ..
            } => {
                self.settle(*cancelled, now);
                if *cancelled {
                    let text = match crate::format::took(*elapsed_ms) {
                        Some(t) => format!("Interrupted after {t}"),
                        None => "Interrupted".to_owned(),
                    };
                    self.note(text, Tone::Muted);
                } else if let Some(t) = crate::format::took(*elapsed_ms) {
                    self.push(
                        Block::Divider {
                            text: format!("Worked for {t}"),
                            detail: String::new(),
                        },
                        true,
                    );
                }
                self.turn = None;
            }
            BackgroundJobStarted {
                job_id,
                command,
                log_path,
            } => {
                if let Some(i) = self.stretch
                    && let Block::Stretch(s) = &mut self.items[i].block
                {
                    s.jobs.push(job_id.clone());
                    // The call that backgrounded it is the newest command still running.
                    if let Some(step) = s
                        .steps
                        .iter_mut()
                        .rev()
                        .find(|st| st.live() && st.job.is_none() && crate::stretch::is_run(st.kind()))
                    {
                        step.job = Some(job_id.clone());
                    }
                    self.touch(i);
                }
                if let Some(turn) = &mut self.turn {
                    if self.code_steps.is_empty()
                        && let Some(ns) = &mut turn.now_step
                    {
                        if ns.text.is_empty() {
                            ns.text = activity::command_line(command);
                        }
                        ns.state = NowState::Background;
                        ns.lines = 0;
                        ns.updated = now;
                    }
                    turn.tools_running = !self.activities.is_empty() || !self.code_steps.is_empty();
                    if !turn.tools_running && !turn.live_edit_running {
                        turn.quiet_since = Some(now);
                    }
                }
                self.jobs.push(Job {
                    id: job_id.clone(),
                    command: command.clone(),
                    log_path: log_path.clone(),
                    since: now,
                });
            }
            BackgroundJobCompleted {
                job_id,
                exit_code,
                duration_ms,
                ..
            } => {
                // Part of the stretch that started it: no row of its own. If it wakes an idle
                // model, `apply_wakeup` adds one compact row.
                self.jobs.retain(|j| j.id != *job_id);
                let found = self.items.iter().rposition(
                    |it| matches!(&it.block, Block::Stretch(s) if s.jobs.contains(job_id)),
                );
                if let Some(i) = found {
                    if let Block::Stretch(s) = &mut self.items[i].block
                        && let Some(step) =
                            s.steps.iter_mut().find(|st| st.job.as_deref() == Some(job_id))
                    {
                        step.job_ended = Some((*exit_code, *duration_ms));
                        if let Some(status) = crate::format::exit_status(*exit_code) {
                            step.outcome = Outcome::Failed(status);
                        }
                    }
                    self.touch(i);
                }
            }
            SteerInjected { text } => {
                let delivered = self.queue.apply(ev);
                self.end_prose(now);
                self.close_stretch(now);
                // The parent's `message` reached this subagent mid-turn: the same message the
                // parent's call already showed here, if it was a direct call.
                if text.starts_with(PARENT_MESSAGE_PREFIX) {
                    let sep = format!("\n\n{PARENT_MESSAGE_PREFIX}");
                    for part in text.split(&sep) {
                        let said = clean(part.strip_prefix(PARENT_MESSAGE_PREFIX).unwrap_or(part));
                        if !said.is_empty() && !self.has_recent_message("parent", false, &said) {
                            self.push(
                                Block::Message {
                                    peer: "parent".to_owned(),
                                    outgoing: false,
                                    text: said,
                                },
                                true,
                            );
                        }
                    }
                } else if !delivered.is_empty() {
                    for (steer_text, images) in delivered {
                        self.push(Block::Steer(clean(&steer_text)), true);
                        for image in images {
                            self.push(Block::Image(image), false);
                        }
                    }
                } else {
                    self.push(Block::Steer(clean(text)), true);
                }
            }
            ContextFull {
                estimated_tokens,
                ceiling,
            } => {
                self.end_prose(now);
                self.close_stretch(now);
                self.context_full = true;
                let text = format!(
                    "context full · {} of {} · /compact · c continue at 2× cost · /new",
                    crate::format::tokens(*estimated_tokens),
                    crate::format::tokens(*ceiling)
                );
                self.note(text, Tone::Accent);
            }
            CompactionStarted { background } => {
                if !background
                    && let Some(turn) = &mut self.turn
                {
                    turn.compacting_since = Some(now);
                }
            }
            Compacted {
                prev_transcript_path,
                waited_ms,
                tokens_before,
                tokens_after,
                ..
            } => {
                if let Some(turn) = &mut self.turn {
                    turn.compacting_since = None;
                    turn.quiet_since = Some(now);
                }
                self.context_full = false;
                self.usage = None;
                self.reported_context = None;
                self.end_prose(now);
                self.close_stretch(now);
                let text = compaction_divider_text(
                    *tokens_before,
                    (*tokens_after > 0).then_some(*tokens_after),
                    false,
                    *waited_ms,
                );
                let detail = clean(prev_transcript_path);
                let item_idx = self.push(Block::Divider { text, detail }, true);
                self.pending_compaction = Some(PendingCompaction {
                    item_idx,
                    tokens_before: *tokens_before,
                    waited_ms: *waited_ms,
                });
            }
            ModelApplied {
                model,
                context_window,
            } => {
                // The engine reports the first request's model too; only a change gets a divider.
                let changed = self.model.as_deref().is_some_and(|m| m != model);
                self.model = Some(model.clone());
                self.context_window = Some(*context_window);
                if changed {
                    self.end_prose(now);
                    self.close_stretch(now);
                    let text = crate::models::applied_note(model, *context_window);
                    self.push(Block::Divider { text, detail: String::new() }, true);
                }
            }
            FenceChanged { yolo, agents_own } => {
                self.end_prose(now);
                self.close_stretch(now);
                self.push(fence_divider(*yolo, *agents_own), true);
            }
            QuestionRequested { .. } => {
                self.end_prose(now);
            }
            LoopsUpdated { loops } => {
                self.loops = loops.clone();
            }
            QuestionAnswered { response, .. } => {
                self.end_prose(now);
                self.close_stretch(now);
                self.push(question_block(response), true);
            }
            Error { message } => {
                self.end_prose(now);
                self.close_stretch(now);
                self.turn_errored = true;
                self.note(format!("! {message}"), Tone::Error);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn activity_started(
        &mut self,
        activity_id: &str,
        call_id: &Option<String>,
        kind: StepKind,
        is_spawn: bool,
        target: &Option<String>,
        from_code_mode: bool,
        now: Instant,
    ) {
        if kind == StepKind::Agent && is_spawn {
            let task = target.as_deref().unwrap_or("");
            self.agents
                .entry(activity_id.to_owned())
                .or_insert_with(|| AgentView::new(activity_id, task));
        }
        let owner = call_id.as_ref().and_then(|c| self.calls.get(c)).copied();
        let program = owner.or(self.code_steps.front().copied().filter(|_| from_code_mode));
        let nested = from_code_mode && program.is_some();
        let at = match program {
            Some(at) => at,
            // Work with no model call (e.g. a handoff) is its own step.
            None => {
                let mut step = Step::new(None, "", now);
                step.base = kind;
                self.add_step(step)
            }
        };
        let step = step_at(&mut self.items, at);
        let step_tool = step.tool.clone();
        let command = target.as_deref().filter(|_| kind == StepKind::Run).map(activity::command_line);
        let shown = match &command {
            Some(line) => one_line(line, activity::COMMAND_NAME_CHARS),
            None => target.as_deref().map(|t| activity::short_target(kind, t)).unwrap_or_default(),
        };
        let now_text = match &command {
            Some(line) => line.clone(),
            None if kind == StepKind::Search && !shown.is_empty() => format!("\"{shown}\""),
            None => shown.clone(),
        };
        step.outcome = Outcome::Running;
        if nested {
            // The first nested operation proves that the program has started executing.
            step.run_started.get_or_insert(now);
            step.ops.push(kind);
        } else {
            // A command that only searches or reads counts as that.
            if step.base == StepKind::Run && step.tool != "code" {
                step.base = kind;
            }
            step.command = command;
            step.run_started = Some(now);
        }
        if !shown.is_empty() && kind != StepKind::Agent {
            if nested && kind == StepKind::Search {
                step.patterns.push(shown);
            } else {
                step.targets.push(shown);
            }
        }
        if kind == StepKind::Read
            && let Some(raw) = target.as_deref()
        {
            let norm = activity::normalize_rel_path(raw);
            if !norm.is_empty() && !matches!(norm.as_str(), "." | "..") {
                step.paths.push(norm);
            }
            if image_mime_for_path(Path::new(raw)).is_some() {
                step.image_path = Some(PathBuf::from(raw));
            }
        }
        if let Some(turn) = &mut self.turn {
            turn.quiet_since = None;
            turn.tools_running = true;
            if kind == StepKind::Edit && !nested {
                turn.live_edit_active = true;
                turn.live_edit_running = true;
            } else if kind != StepKind::Edit {
                let can_replace = !nested
                    || turn.now_step.as_ref().is_none_or(|ns| {
                        !matches!(ns.state, NowState::Running { .. })
                            || now.saturating_duration_since(ns.updated) >= crate::tuning::NOW_HOLD
                    });
                if can_replace {
                    let prev_extra = turn.now_step.as_ref().map_or(0, |n| n.extra);
                    let text = if !now_text.is_empty() {
                        now_text
                    } else if let Some(prev) = turn.now_step.as_ref().map(|n| n.text.clone())
                        && !prev.is_empty()
                    {
                        prev
                    } else {
                        String::new()
                    };
                    turn.now_step = Some(NowStep {
                        call_id: call_id.clone(),
                        kind,
                        tool: step_tool,
                        text,
                        lines: 0,
                        extra: prev_extra,
                        state: NowState::Running { since: now },
                        updated: now,
                    });
                }
            }
        }
        if kind == StepKind::Agent && is_spawn {
            step.agent = Some(activity_id.to_owned());
            if let Block::Stretch(s) = &mut self.items[at.0].block {
                s.agents.push(activity_id.to_owned());
            }
        }
        self.activities
            .insert(activity_id.to_owned(), (at, nested));
        self.touch(at.0);
    }

    fn subagent(&mut self, activity_id: &str, event: &AgentEvent, now: Instant) {
        use AgentEvent::*;
        // A subagent's background commands outlive it and report to its parent, so every
        // ancestor tracks them in `self.jobs` without attaching them to the ancestor's own
        // live stretch steps.
        let mut inner = event;
        while let Subagent { event, .. } = inner {
            inner = event;
        }
        match inner {
            BackgroundJobStarted {
                job_id,
                command,
                log_path,
            } => {
                if !self.jobs.iter().any(|j| j.id == *job_id) {
                    self.jobs.push(Job {
                        id: job_id.clone(),
                        command: command.clone(),
                        log_path: log_path.clone(),
                        since: now,
                    });
                    self.rev += 1;
                }
            }
            BackgroundJobCompleted { job_id, .. } => {
                let before = self.jobs.len();
                self.jobs.retain(|j| j.id != *job_id);
                if self.jobs.len() != before {
                    self.rev += 1;
                }
            }
            _ => {}
        }
        if self.closed_agents.contains(activity_id) {
            if let CompactionUsage { usage, model, fast } = inner {
                self.total_usage.add_usage(usage);
                self.usage_calls = self.usage_calls.saturating_add(1);
                self.total_cost_usd +=
                    chicken_core::usage::estimate_api_cost(model, usage, *fast);
                self.rev += 1;
            }
            return;
        }
        let (from, to_parent, finished) = {
            let agent = self
                .agents
                .entry(activity_id.to_owned())
                .or_insert_with(|| AgentView::new(activity_id, ""));
            agent.session.apply_at(event, now);
            agent.last_active = Some(now);
            let mut finished = None;
            match event {
                TurnStarted { .. } => {
                    agent.stopped = false;
                    agent.failed = None;
                }
                Compacted { new_session_id, .. } => {
                    agent.session_id = Some(new_session_id.clone());
                }
                TurnFinished { cancelled, .. } => {
                    agent.stopped = *cancelled;
                    if !*cancelled && agent.failed.is_none() && !agent.name.is_empty() {
                        let report = agent
                            .session
                            .items
                            .iter()
                            .rev()
                            .find_map(|it| match &it.block {
                                Block::Assistant(text, _) if !text.trim().is_empty() => {
                                    Some(text.clone())
                                }
                                _ => None,
                            });
                        finished = Some((format!("{} finished", agent.name), report));
                    }
                }
                _ => {}
            }
            (
                agent.title(),
                std::mem::take(&mut agent.session.to_parent),
                finished,
            )
        };
        for text in to_parent {
            if !self.has_recent_message(&from, false, &text) {
                let block = Block::Message {
                    peer: from.clone(),
                    outgoing: false,
                    text,
                };
                if self.streaming_prose() {
                    self.deferred_blocks.push(block);
                } else {
                    self.end_prose(now);
                    self.close_stretch(now);
                    self.push(block, true);
                }
            }
        }
        if let Some((title, report)) = finished {
            let already = self.items.iter().rev().take(6).any(|it| {
                matches!(&it.block, Block::Status { text, failed: false, .. } if text == &title)
            }) || self.deferred_blocks.iter().any(|b| {
                matches!(b, Block::Status { text, failed: false, .. } if text == &title)
            });
            if !already {
                let block = Block::Status {
                    text: title,
                    failed: false,
                    detail: report,
                };
                if self.streaming_prose() {
                    self.deferred_blocks.push(block);
                } else {
                    self.end_prose(now);
                    self.close_stretch(now);
                    self.push(block, true);
                }
            }
        }
        // The stretch that started it shows its progress line.
        if let Some(i) = self.items.iter().rposition(|it| {
            matches!(&it.block, Block::Stretch(s) if s.agents.iter().any(|a| a == activity_id))
        }) {
            self.touch(i);
        }
    }

    /// A `message` delivered: show it outgoing in this thread and incoming in the recipient's view.
    fn message_sent(&mut self, to: String, text: String, now: Instant) {
        if !self.has_recent_message(&to, true, &text) {
            self.end_prose(now);
            self.close_stretch(now);
            self.push(
                Block::Message {
                    peer: to.clone(),
                    outgoing: true,
                    text: text.clone(),
                },
                true,
            );
        }
        if to == "parent" {
            self.to_parent.push(text);
        } else if let Some(agent) = self.agents.values_mut().find(|a| a.name == to)
            && !agent.session.has_recent_message("parent", false, &text)
        {
            agent.session.end_prose(now);
            agent.session.close_stretch(now);
            agent.session.push(
                Block::Message {
                    peer: "parent".to_owned(),
                    outgoing: false,
                    text,
                },
                true,
            );
        }
    }

    /// The same directional message is already among the last few items (or deferred).
    fn has_recent_message(&self, peer: &str, outgoing: bool, text: &str) -> bool {
        let matches_block = |b: &Block| {
            matches!(
                b,
                Block::Message { peer: p, outgoing: o, text: t }
                    if p == peer && *o == outgoing && t == text
            )
        };
        self.items.iter().rev().take(50).any(|it| matches_block(&it.block))
            || self.deferred_blocks.iter().any(matches_block)
    }

    /// What woke this idle thread. Job completions already arrived as events, and messages
    /// as their sender's `message` call, so mostly reports and failures add rows here.
    pub fn apply_wakeup(&mut self, wake: &Wakeup) {
        self.rev += 1;
        for job in &wake.jobs {
            let text = job_row(&job.command, job.exit_code, job.duration_ms);
            let failed = job.exit_code != Some(0);
            self.push(Block::Job { text, failed }, true);
        }
        for lp in &wake.loops {
            let every = chicken_core::loops::format_interval(lp.interval_secs);
            let text = format!(
                "loop every {every} · {}",
                one_line(&lp.prompt, 72)
            );
            self.push(Block::Job { text, failed: false }, true);
        }
        for item in &wake.inbox {
            match item {
                // Stopped by the user: not a failure; it stays and can be messaged.
                InboxItem::Stopped { from, .. } => {
                    let text = format!("{from} stopped");
                    self.push(
                        Block::Status {
                            text,
                            failed: false,
                            detail: None,
                        },
                        true,
                    );
                }
                InboxItem::Failed { from, error } => {
                    if let Some(agent) = self.agents.values_mut().find(|a| a.name == *from) {
                        agent.failed = Some(one_line(error, 100));
                    }
                    let text = format!("{from} failed: {}", one_line(error, 100));
                    self.push(
                        Block::Status {
                            text,
                            failed: true,
                            detail: None,
                        },
                        true,
                    );
                }
                InboxItem::Message { from, text } => {
                    let text = clean(text);
                    // Fallback when a message arrived without a live MessageSent event.
                    if !self.has_recent_message(from, false, &text) {
                        self.push(
                            Block::Message {
                                peer: from.clone(),
                                outgoing: false,
                                text,
                            },
                            true,
                        );
                    }
                }
                // Live `AgentEvent::QuestionAnswered` already pushed the `Block::Question`.
                InboxItem::Question { .. } => {}
            }
        }
    }
}

/// `to` and `text` of a `message` call's JSON arguments.
fn parse_message(args: &str) -> Option<(String, String)> {
    let v: serde_json::Value = serde_json::from_str(args).ok()?;
    Some((v.get("to")?.as_str()?.to_owned(), clean(v.get("text")?.as_str()?)))
}

/// Extract a concise live headline from a streaming reasoning trace:
/// prefers the latest Markdown bold heading (`**...**`) or `# Heading` (the pattern Gemini and
/// other thinking models use to label reasoning phases), falling back to the newest paragraph.
fn extract_thought_headline(buf: &str) -> Option<String> {
    let mut latest_heading: Option<&str> = None;
    let mut paragraph: Option<&str> = None;
    let mut fresh = true;
    for raw in buf.lines() {
        let line = raw.trim();
        if line.is_empty() {
            fresh = true;
            continue;
        }
        if std::mem::take(&mut fresh) {
            paragraph = Some(line);
        }
        if let Some(inner) = line
            .strip_prefix("**")
            .and_then(|s| s.strip_suffix("**"))
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.contains("**"))
        {
            latest_heading = Some(inner);
        } else if let Some(inner) = line
            .trim_start_matches('#')
            .strip_prefix(' ')
            .map(str::trim)
            .filter(|_| line.starts_with('#'))
            .filter(|s| !s.is_empty())
        {
            latest_heading = Some(inner);
        }
    }
    let picked = latest_heading.or(paragraph)?;
    let cleaned = picked
        .trim_matches('*')
        .trim_start_matches(['-', '•', ' '])
        .trim();
    (!cleaned.is_empty()).then(|| one_line(cleaned, 120))
}
