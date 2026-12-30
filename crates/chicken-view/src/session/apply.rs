//! Live `AgentEvent` and `Wakeup` reduction into [`Session`].
use super::{
    accumulate, compaction_divider_text, fence_divider, is_image_path, job_row, question_block,
    step_at, AgentView, Applied, Block, Job, PendingCompaction, Phase, Session, Tone, Voice,
};
use crate::activity::{self, StepKind};
use crate::format::{clean, one_line};
use crate::stretch::{Outcome, Step};
use chicken_core::engine::{InboxItem, Wakeup};
use chicken_core::types::AgentEvent;
use std::path::PathBuf;
use std::time::Instant;

impl Session {
    pub fn apply(&mut self, ev: &AgentEvent) {
        self.apply_at(ev, Instant::now());
    }

    pub fn apply_at(&mut self, ev: &AgentEvent, now: Instant) {
        use AgentEvent::*;
        self.rev += 1;
        self.track_phase(ev, now);
        match ev {
            ModelRequestStarted { .. } | ReasoningStarted { .. } | ReasoningDone { .. } => {
                if let Some(turn) = &mut self.turn {
                    turn.waiting_since = None;
                }
            }
            ModelWaiting { waiting } => {
                if let Some(turn) = &mut self.turn {
                    turn.waiting_since = if *waiting {
                        Some(turn.waiting_since.unwrap_or(now))
                    } else {
                        None
                    };
                }
            }
            TurnStarted { .. } => {
                if self.turn.is_none() {
                    self.begin_turn(now);
                }
            }
            TextDelta { delta, phase } => {
                self.count(delta.len(), now);
                self.voice = Voice::from_phase(phase.as_deref());
                if let Some(chunk) = self.text_chunks.push(delta, now) {
                    self.append_text(&chunk, now);
                }
            }
            TextDone { full, phase } => {
                self.voice = Voice::from_phase(phase.as_deref());
                self.flush_prose(now);
                if let Some(i) = self.text.take() {
                    if let Block::Assistant(_, voice) = &mut self.items[i].block
                        && *voice != self.voice
                    {
                        *voice = self.voice;
                        self.touch(i);
                    }
                } else if !full.is_empty() {
                    self.close_stretch(now);
                    self.push(Block::Assistant(clean(full), self.voice), true);
                }
            }
            // Reasoning summaries aren't shown; they only feed the live token estimate.
            ReasoningSummaryDelta { delta, .. } => self.count(delta.len(), now),
            ReasoningSummaryDone { .. } => {}
            ToolInputDelta { call_id, delta } => {
                self.count(delta.len(), now);
                if let Some(args) = self.message_args.get_mut(call_id) {
                    args.push_str(delta);
                }
                let Some(&at) = self.calls.get(call_id) else { return };
                let step = step_at(&mut self.items, at);
                step.written += delta.len();
                // Don't keep parsing the same first kilobyte throughout a long edit.
                if let Some(buf) = self.call_args.get_mut(call_id).filter(|s| s.len() < 1024) {
                    buf.push_str(&delta[..delta.ceil_char_boundary(1024 - buf.len())]);
                    // After the first edit header, PatchCounter follows the latest file.
                    if (step.base != StepKind::Edit || step.preview_target.is_none())
                        && let Some((kind, target)) = activity::peek_input(&step.tool, buf)
                    {
                        step.base = kind.unwrap_or(step.base);
                        step.preview_target = Some(target);
                    }
                }
                if matches!(step.tool.as_str(), "edit" | "apply_patch" | "patch")
                    && let Some(label) = self
                        .patch_headers
                        .entry(call_id.clone())
                        .or_default()
                        .push_patch(delta)
                {
                    step.preview_target = Some(label);
                }
                self.touch(at.0);
            }
            ToolCallStarted { call_id, name } => {
                if name == "ask" {
                    return;
                }
                if name == "message" {
                    self.message_args.insert(call_id.clone(), String::new());
                }
                self.call_args.insert(call_id.clone(), String::new());
                let at = self.add_step(Step::new(Some(call_id.clone()), name, now));
                self.calls.insert(call_id.clone(), at);
                if name == "code" {
                    self.code_steps.push_back(at);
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
                self.activity_started(activity_id, call_id, kind, target, *from_code_mode, now);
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
                if let (Some(turn), Some(paths)) = (&mut self.turn, &changes) {
                    turn.record_edits(paths);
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
                    if let Some((a, d)) = activity::edit_diffstat(detail) {
                        let (pa, pd) = step.diffstat.unwrap_or((0, 0));
                        step.diffstat = Some((pa + a, pd + d));
                    }
                }
                if nested {
                    step.failed_ops += usize::from(!ok);
                } else {
                    let outcome = if *ok {
                        Outcome::Ok
                    } else {
                        let reason = activity::failure_reason(step.kind(), settled_label, detail);
                        let prefix = reason.trim_end_matches('…');
                        step.error_hint = activity::error_hint_line(detail)
                            .filter(|h| !h.starts_with(prefix) && !reason.starts_with(h.trim_end_matches('…')));
                        Outcome::Failed(reason)
                    };
                    step.finish(outcome, now);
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
                let outcome = if *ok {
                    Outcome::Ok
                } else {
                    step.error_hint = activity::error_hint_line(output_preview);
                    Outcome::Failed(one_line(output_preview, 100))
                };
                step.finish(outcome, now);
                if let Some(cid) = step.call_id.clone() {
                    self.call_args.remove(&cid);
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
                cache_drop_warning,
            } => {
                if let Some(turn) = &mut self.turn {
                    turn.tokens += usage.output_tokens;
                    turn.streamed_bytes = 0;
                }
                accumulate(&mut self.total_usage, usage);
                self.usage_calls += 1;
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
                if let Some(warning) = cache_drop_warning {
                    self.end_prose(now);
                    self.close_stretch(now);
                    self.note(format!("↳ {warning}"), Tone::Accent);
                }
            }
            SettingsApplied {
                effort,
                summary_mode,
                fast,
            } => {
                self.applied = Some(Applied {
                    effort: *effort,
                    summary_mode: *summary_mode,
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
                if text.starts_with(PARENT_PREFIX) {
                    let sep = format!("\n\n{PARENT_PREFIX}");
                    for part in text.split(&sep) {
                        let said = clean(part.strip_prefix(PARENT_PREFIX).unwrap_or(part));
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
            CompactionStarted { background } => self.compacting = *background,
            Compacted {
                prev_transcript_path,
                waited_ms,
                tokens_before,
                tokens_after,
                ..
            } => {
                self.compacting = false;
                self.context_full = false;
                self.usage = None;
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
            FenceChanged { yolo } => {
                self.end_prose(now);
                self.close_stretch(now);
                self.push(fence_divider(*yolo), true);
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
            HandoffTriggered { .. } => {
                self.context_full = false;
                self.usage = None;
                self.end_prose(now);
                self.close_stretch(now);
                self.note("Continued in a fresh thread", Tone::Muted);
            }
            Error { message } => {
                self.end_prose(now);
                self.close_stretch(now);
                self.note(format!("! {message}"), Tone::Error);
            }
        }
    }

    fn track_phase(&mut self, ev: &AgentEvent, now: Instant) {
        use AgentEvent::*;
        let phase = match ev {
            ModelRequestStarted { .. } | ReasoningDone { .. } => Phase::Waiting,
            ReasoningStarted { .. } | ReasoningSummaryDelta { .. } => Phase::Thinking,
            TextDelta { .. } => Phase::Writing,
            CompactionStarted { background: false } => Phase::Compacting,
            Compacted { .. } => Phase::Waiting,
            ToolCallStarted { name, .. } => Phase::Calling(StepKind::from_tool(name)),
            ToolActivityStarted {
                category,
                label,
                from_code_mode: false,
                ..
            } => Phase::Running(StepKind::from_activity(*category, label)),
            _ => return,
        };
        if let Some(turn) = &mut self.turn {
            turn.enter(phase, now);
        }
    }

    fn activity_started(
        &mut self,
        activity_id: &str,
        call_id: &Option<String>,
        kind: StepKind,
        target: &Option<String>,
        from_code_mode: bool,
        now: Instant,
    ) {
        if kind == StepKind::Agent {
            let task = target.as_deref().unwrap_or("");
            let agent = self
                .agents
                .entry(activity_id.to_owned())
                .or_insert_with(|| AgentView::new(activity_id, task));
            agent.from_code = from_code_mode;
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
        let command = target.as_deref().filter(|_| kind == StepKind::Run).map(activity::command_line);
        let shown = match &command {
            Some(line) => one_line(line, activity::COMMAND_NAME_CHARS),
            None => target.as_deref().map(|t| activity::short_target(kind, t)).unwrap_or_default(),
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
        let read_name = (kind == StepKind::Read && !shown.is_empty()).then(|| shown.clone());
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
            if is_image_path(raw) {
                step.image_path = Some(PathBuf::from(raw));
            }
        }
        if let (Some(turn), Some(name)) = (&mut self.turn, read_name) {
            turn.record_read(&name);
        }
        if kind == StepKind::Agent {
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
                self.end_prose(now);
                self.close_stretch(now);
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
        if let Some((title, report)) = finished {
            let already = self.items.iter().rev().take(6).any(|it| {
                matches!(&it.block, Block::Status { text, failed: false, .. } if text == &title)
            });
            if !already {
                self.end_prose(now);
                self.close_stretch(now);
                self.push(
                    Block::Status {
                        text: title,
                        failed: false,
                        detail: report,
                    },
                    true,
                );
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

    /// The same directional message is already among the last few items.
    fn has_recent_message(&self, peer: &str, outgoing: bool, text: &str) -> bool {
        self.items.iter().rev().take(50).any(|it| {
            matches!(
                &it.block,
                Block::Message { peer: p, outgoing: o, text: t }
                    if p == peer && *o == outgoing && t == text
            )
        })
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
                InboxItem::Finished { from, text, .. } => {
                    let title = format!("{from} finished");
                    let report = clean(text);
                    let report = (!report.trim().is_empty()).then_some(report);
                    // Update an existing status emitted on TurnFinished rather than duplicating.
                    if let Some((i, item)) = self.items.iter_mut().enumerate().rev().take(6).find(
                        |(_, it)| matches!(&it.block, Block::Status { text, failed: false, .. } if text == &title),
                    ) {
                        if let Block::Status { detail, .. } = &mut item.block
                            && detail.is_none()
                        {
                            *detail = report;
                            self.touch(i);
                        }
                    } else {
                        self.push(
                            Block::Status {
                                text: title,
                                failed: false,
                                detail: report,
                            },
                            true,
                        );
                    }
                }
                // Stopped by the user: not a failure; it stays and can be messaged.
                InboxItem::Failed { from, error }
                    if error.contains("stopped") || error.contains("interrupted") =>
                {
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

/// How the engine signs a parent's message to a subagent.
const PARENT_PREFIX: &str = "[message from parent]: ";

/// `to` and `text` of a `message` call's JSON arguments.
fn parse_message(args: &str) -> Option<(String, String)> {
    let v: serde_json::Value = serde_json::from_str(args).ok()?;
    Some((v.get("to")?.as_str()?.to_owned(), clean(v.get("text")?.as_str()?)))
}
