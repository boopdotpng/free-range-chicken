//! The living bottom frontier of a turn: liveness carried by the sun, real nouns carried by
//! text (`Editing`/`Edited` files with live diffstat + current/recent command or step).
use super::theme::{accent, blend, dim, failed, green, honey, muted, settled, sunlight};
use super::wrap;
use chicken_view::activity::StepKind;
use chicken_view::format::{one_line, tokens};
use chicken_view::{
    Block, FilesDisplay, NowState, NowStep, Outcome, Session, Step, Stretch, Voice, tuning,
};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use std::time::{Duration, Instant};

/// Narrow terminals collapse the two-row frontier into one line.
const NARROW_WIDTH: usize = 40;
/// Cap command/step text in focus mode so long commands never sprawl across wide terminals.
const MAX_NOW_COLS: usize = 52;

/// 1-cell sun glyph: pulses while bytes arrive or a tool runs; holds still when waiting on the API.
pub fn sun(age: Duration, alive: bool, reduced: bool, trouble: bool) -> Span<'static> {
    let glyph = if reduced || !alive || trouble {
        '✦'
    } else {
        tuning::spinner(age)
    };
    let color = if trouble {
        failed()
    } else if reduced || !alive {
        accent()
    } else {
        let cycle = tuning::SPINNER_FRAME.as_millis() * tuning::SPINNER.len() as u128;
        let phase = (age.as_millis() % cycle) as f64 / cycle as f64;
        let warmth = 0.5 - 0.5 * (phase * std::f64::consts::TAU).cos();
        blend(honey(), sunlight(), warmth)
    };
    Span::styled(glyph.to_string(), color)
}

/// Smooth horizontal sunlight sweep across a live `Editing` label while bytes are flowing.
pub fn shimmer(
    text: &str,
    age: Duration,
    base: Color,
    streaming: bool,
    reduced: bool,
) -> Vec<Span<'static>> {
    if reduced || !streaming || text.is_empty() {
        return vec![Span::styled(text.to_owned(), base)];
    }
    let chars: Vec<char> = text.chars().collect();
    let len = chars.len() as f64;
    let period_ms = 2200.0;
    let sweep_ms = 1600.0;
    let t = (age.as_millis() as f64) % period_ms;
    if t > sweep_ms {
        return vec![Span::styled(text.to_owned(), base)];
    }
    let frac = t / sweep_ms;
    let center = -3.0 + frac * (len + 6.0);
    let hi = sunlight();
    chars
        .into_iter()
        .enumerate()
        .map(|(i, ch)| {
            let d = i as f64 - center;
            let k = (-d * d / 5.5).exp() * 0.95;
            Span::styled(ch.to_string(), blend(base, hi, k))
        })
        .collect()
}

fn diffstat_spans(added: usize, removed: usize) -> Vec<Span<'static>> {
    let mut out = Vec::new();
    if added > 0 {
        out.push(Span::styled(format!(" +{added}"), green()));
    }
    if removed > 0 {
        out.push(Span::styled(format!(" −{removed}"), failed()));
    }
    out
}

fn files_spans(
    files: &FilesDisplay,
    age: Duration,
    streaming: bool,
    reduced: bool,
    narrow: bool,
    room: usize,
) -> Vec<Span<'static>> {
    let stat = diffstat_spans(files.added, files.removed);
    let stat_w = wrap::width(&stat);
    let mut out = Vec::new();
    if files.editing {
        let base = if reduced { accent() } else { honey() };
        out.extend(shimmer("Editing", age, base, streaming, reduced));
    } else {
        out.push(Span::styled("Edited", muted()));
    }
    let name_color = if files.editing { settled() } else { muted() };
    let verb_w = wrap::width(&out);
    let avail = room.saturating_sub(verb_w + stat_w);
    if !files.names.is_empty() && avail > 2 {
        let compact = format!(
            "{} file{}",
            files.count,
            if files.count == 1 { "" } else { "s" }
        );
        let label = if narrow || files.names.len() + 1 > avail {
            if compact.len() + 1 <= avail {
                compact
            } else {
                one_line(&files.names, avail.saturating_sub(1))
            }
        } else {
            files.names.clone()
        };
        if !label.is_empty() {
            out.push(Span::styled(format!(" {label}"), name_color));
        }
    }
    out.extend(stat);
    out
}

fn now_spans(now_step: &NowStep, now: Instant, reduced: bool, room: usize) -> Option<Vec<Span<'static>>> {
    let clean_text = one_line(&now_step.text, MAX_NOW_COLS * 2);
    if clean_text.is_empty() {
        return None;
    }
    let mut suffix = Vec::new();
    match &now_step.state {
        NowState::Streaming => {
            if now_step.lines > 1 {
                suffix.push(Span::styled(format!(" … {} lines", now_step.lines), dim()));
            }
            if now_step.extra > 0 {
                suffix.push(Span::styled(format!(" +{}", now_step.extra), dim()));
            }
        }
        NowState::Running { since } => {
            if now_step.extra > 0 {
                suffix.push(Span::styled(format!(" +{}", now_step.extra), dim()));
            }
            let elapsed = now.saturating_duration_since(*since);
            if !reduced && elapsed >= tuning::COMMAND_ELAPSED_AFTER {
                suffix.push(Span::styled(format!("  {}s", elapsed.as_secs()), dim()));
            }
        }
        NowState::Background => {
            suffix.push(Span::styled(
                format!("  {} background", tuning::JOB_GLYPH),
                dim(),
            ));
        }
        NowState::Failed(reason) => {
            let short = one_line(reason, 32);
            suffix.push(Span::styled(
                format!("  {} {short}", tuning::FAILED_GLYPH),
                failed(),
            ));
        }
        NowState::Done => {}
    }
    let suffix_w = wrap::width(&suffix);
    let text_room = room.saturating_sub(suffix_w).min(MAX_NOW_COLS).max(6);
    let color = match now_step.state {
        NowState::Streaming | NowState::Running { .. } => settled(),
        NowState::Done | NowState::Background | NowState::Failed(_) => dim(),
    };
    let mut out = wrap::truncate(vec![Span::styled(clean_text, color)], text_room);
    out.extend(suffix);
    Some(out)
}

fn live_detail_lines(
    sun_span: Span<'static>,
    step: &Step,
    files: Option<&FilesDisplay>,
    now: Instant,
    reduced: bool,
    width: usize,
) -> Vec<Line<'static>> {
    let room = width.saturating_sub(2).max(8);
    let tool = if step.tool == "code" {
        "Code"
    } else {
        match step.kind() {
            StepKind::Edit => "Edit",
            StepKind::Read => "Read",
            StepKind::Search => "Search",
            StepKind::Run | StepKind::Other => "Bash",
            StepKind::Agent => "Agent",
            StepKind::Message => "Message",
            StepKind::Mcp => "MCP",
            StepKind::Wait => "Wait",
        }
    };
    let arg = step
        .command
        .as_deref()
        .or(step.preview_target.as_deref())
        .or_else(|| step.targets.last().map(String::as_str))
        .filter(|s| !s.is_empty())
        .map(|s| one_line(s, room * 6))
        .unwrap_or_default();

    let mut suffix = Vec::new();
    if step.kind() == StepKind::Edit
        && let Some(f) = files
        && f.editing
    {
        suffix.extend(diffstat_spans(f.added, f.removed));
    } else if step.outcome == Outcome::Writing && step.streaming_lines > 1 {
        suffix.push(Span::styled(format!(" … {} lines", step.streaming_lines), dim()));
    } else if step.outcome == Outcome::Running
        && !reduced
        && let Some(since) = step.run_started
    {
        let elapsed = now.saturating_duration_since(since);
        if elapsed >= tuning::COMMAND_ELAPSED_AFTER {
            suffix.push(Span::styled(format!("  {}s", elapsed.as_secs()), dim()));
        }
    }
    let mut full = vec![Span::styled(
        tool.to_owned(),
        Style::new().fg(settled()).add_modifier(Modifier::BOLD),
    )];
    if !arg.is_empty() {
        full.push(Span::styled("(", dim()));
        full.push(Span::styled(arg, muted()));
        full.push(Span::styled(")", dim()));
    }
    let mut wrapped = wrap::wrap(&full, room);
    const MAX_DETAIL_ROWS: usize = 6;
    if wrapped.len() > MAX_DETAIL_ROWS {
        wrapped.truncate(MAX_DETAIL_ROWS);
        wrapped[MAX_DETAIL_ROWS - 1].push(Span::styled("…", dim()));
    }
    let suffix_w = wrap::width(&suffix);
    if !suffix.is_empty() {
        match wrapped.last_mut() {
            Some(row) if wrap::width(row) + suffix_w <= room => row.extend(suffix),
            _ => wrapped.push(wrap::truncate(suffix, room)),
        }
    }
    wrapped
        .into_iter()
        .enumerate()
        .map(|(i, row)| {
            let mut line = if i == 0 {
                vec![sun_span.clone(), Span::raw(" ")]
            } else {
                vec![Span::raw("  ")]
            };
            line.extend(row);
            Line::from(wrap::truncate(line, width))
        })
        .collect()
}

/// Calm, truthful turn frontier: sun carries liveness, text carries concrete nouns
/// (`Editing`/`Edited` files + current/recent command or step), never `"Thinking…"` or `"Working…"`.
pub fn frontier(
    session: &Session,
    open: Option<&Stretch>,
    model_name: &str,
    details: bool,
    width: usize,
    now: Instant,
    reduced: bool,
) -> Vec<Line<'static>> {
    let Some(turn) = &session.turn else {
        return Vec::new();
    };
    let age = now.saturating_duration_since(turn.started);
    let trouble = open.is_some_and(Stretch::trouble);
    let alive = turn.alive(now);
    let streaming = turn.streaming(now);
    let mut head = vec![sun(age, alive, reduced, trouble)];
    let line = |spans| Line::from(wrap::truncate(spans, width));
    let head_room = width.saturating_sub(2);

    if trouble {
        if let Some(reason) = open.and_then(|s| {
            s.steps.iter().rev().find_map(|st| match &st.outcome {
                Outcome::Failed(why) if !why.trim().is_empty() => Some(one_line(why, 48)),
                _ => None,
            })
        }) {
            head.push(Span::styled(format!(" {reason} ·"), failed()));
        }
        head.push(Span::styled(" ↵ steer · esc stop", dim()));
        return vec![line(head)];
    }

    if let Some(since) = turn.compacting_since {
        let base = if reduced { accent() } else { honey() };
        head.push(Span::raw(" "));
        head.extend(shimmer("Compacting context", age, base, true, reduced));
        let secs = now.saturating_duration_since(since).as_secs();
        if secs > 0 {
            head.push(Span::styled(format!(" · {secs}s"), dim()));
        } else {
            head.push(Span::styled("…", base));
        }
        return vec![line(head)];
    }

    if details {
        if let Some(step) = open.and_then(Stretch::current) {
            let files = turn.files_display();
            return live_detail_lines(head[0].clone(), step, files.as_ref(), now, reduced, width);
        } else if let Some(secs) = turn.stall_secs(now) {
            let who = if model_name.is_empty() { "model" } else { model_name };
            head.push(Span::styled(format!(" waiting on {who} · {secs}s"), dim()));
        }
        return vec![line(head)];
    }

    // While final answer prose is actively streaming, show just the sun.
    if session
        .items
        .last()
        .is_some_and(|item| matches!(item.block, Block::Assistant(_, Voice::Answer)))
    {
        return vec![line(head)];
    }

    // Genuine model silence past 10s: calm dim notice (never honey).
    if let Some(secs) = turn.stall_secs(now) {
        let who = if model_name.is_empty() { "model" } else { model_name };
        head.push(Span::styled(format!(" waiting on {who} · {secs}s"), dim()));
        return vec![line(head)];
    }

    let narrow = width < NARROW_WIDTH;
    let files = turn.files_display();
    let now_step = turn.now_step.as_ref();
    let reasoning = turn
        .reasoning_headline(now)
        .filter(|_| {
            now_step.is_none_or(|n| !matches!(n.state, NowState::Streaming | NowState::Running { .. }))
        });

    let now_row = if let Some(r) = reasoning {
        let elapsed = turn.reasoning_elapsed_secs(now);
        let mut suffix = elapsed
            .map(|s| format!(" · {}", chicken_core::types::format_duration_secs(s)))
            .unwrap_or_default();
        if turn.reasoning_tokens > 0 {
            suffix += &format!(" · ↓ {} tokens", tokens(turn.reasoning_tokens));
        }
        let text_room = head_room.saturating_sub(suffix.chars().count()).max(8);
        let mut spans = vec![Span::styled(one_line(r, text_room), muted())];
        if !suffix.is_empty() {
            spans.push(Span::styled(suffix, dim()));
        }
        Some(spans)
    } else {
        now_step.and_then(|ns| {
            let sub_room = if files.is_some() && !narrow {
                width.saturating_sub(5)
            } else {
                head_room
            };
            now_spans(ns, now, reduced, sub_room)
        })
    };

    match (files, now_row) {
        (Some(f), Some(n)) if !narrow => {
            head.push(Span::raw(" "));
            head.extend(files_spans(&f, age, streaming, reduced, false, head_room));
            let mut sub = vec![Span::styled("  ⎿  ", dim())];
            sub.extend(n);
            vec![line(head), line(sub)]
        }
        (Some(f), Some(n)) => {
            // Narrow terminal: one row, preferring active edit, then active command, then files.
            head.push(Span::raw(" "));
            let now_active = now_step
                .is_some_and(|ns| matches!(ns.state, NowState::Streaming | NowState::Running { .. }));
            if f.editing || !now_active {
                head.extend(files_spans(&f, age, streaming, reduced, true, head_room));
            } else {
                head.extend(n);
            }
            vec![line(head)]
        }
        (Some(f), None) => {
            head.push(Span::raw(" "));
            head.extend(files_spans(&f, age, streaming, reduced, narrow, head_room));
            vec![line(head)]
        }
        (None, Some(n)) => {
            head.push(Span::raw(" "));
            head.extend(n);
            vec![line(head)]
        }
        (None, None) => vec![line(head)],
    }
}

/// When the turn has ended but a background job will wake it, name the actual wait.
pub fn waiting_job(
    name: &str,
    since: Instant,
    extra: usize,
    now: Instant,
    reduced: bool,
) -> Line<'static> {
    let age = now.saturating_duration_since(since);
    let label = if extra > 0 {
        format!("Waiting on {name} (+{extra})…")
    } else {
        format!("Waiting on {name}…")
    };
    let mut spans = vec![sun(age, true, reduced, false), Span::raw(" ")];
    spans.extend(shimmer(
        &label,
        age,
        if reduced { accent() } else { honey() },
        true,
        reduced,
    ));
    Line::from(spans)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chicken_core::types::{ActivityCategory, AgentEvent};

    #[test]
    fn frontier_shows_bare_sun_then_streaming_command_then_dimmed_command_and_stall() {
        let mut session = Session::new();
        let start = Instant::now();
        session.begin_turn(start);
        let status = |s: &Session, at: Instant| {
            frontier(s, None, "6.3 Astra", false, 80, at, true)[0].to_string()
        };
        // Start of turn: bare sun, never "Thinking…" or premature stall during normal thinking.
        assert_eq!(status(&session, start + Duration::from_secs(1)), "✦");
        assert_eq!(status(&session, start + Duration::from_secs(12)), "✦");
        // After STALL_AFTER (25s) of silence: dim stall label.
        assert_eq!(
            status(&session, start + Duration::from_secs(27)),
            "✦ waiting on 6.3 Astra · 27s"
        );
        // Streaming a bash command shows it immediately before the closing quote.
        let t1 = start + Duration::from_secs(28);
        session.apply_at(
            &AgentEvent::ToolCallStarted {
                call_id: "c1".into(),
                name: "bash".into(),
            },
            t1,
        );
        session.apply_at(
            &AgentEvent::ToolInputDelta {
                call_id: "c1".into(),
                delta: r#"{"command":"git status --short"#.into(),
            },
            t1,
        );
        assert_eq!(status(&session, t1), "✦ git status --short");

        // Running >5s shows elapsed seconds when motion is on.
        let t_run = t1 + Duration::from_millis(200);
        session.apply_at(
            &AgentEvent::ToolActivityStarted {
                activity_id: "a1".into(),
                call_id: Some("c1".into()),
                category: ActivityCategory::Bash,
                label: "Bash".into(),
                target: Some("cargo build".into()),
                from_code_mode: false,
            },
            t_run,
        );
        let slow = frontier(
            &session,
            None,
            "6.3 Astra",
            false,
            80,
            t_run + Duration::from_secs(7),
            false,
        );
        assert!(slow[0].to_string().ends_with("cargo build  7s"), "{}", slow[0]);

        // Failure stays visible until the next step starts.
        let t_done = t_run + Duration::from_secs(8);
        session.apply_at(
            &AgentEvent::ToolActivityFinished {
                activity_id: "a1".into(),
                call_id: Some("c1".into()),
                category: ActivityCategory::Bash,
                settled_label: "`cargo build` exited 101".into(),
                detail: "error".into(),
                duration_ms: 8000,
                ok: false,
                from_code_mode: false,
            },
            t_done,
        );
        assert_eq!(status(&session, t_done), "✦ cargo build  ✗ exit 101");

        // Foreground compaction gets an honest clock; background compaction stays invisible.
        session.apply_at(&AgentEvent::CompactionStarted { background: true }, t_done);
        assert_eq!(status(&session, t_done), "✦ cargo build  ✗ exit 101");
        session.apply_at(&AgentEvent::CompactionStarted { background: false }, t_done);
        assert_eq!(
            status(&session, t_done + Duration::from_secs(4)),
            "✦ Compacting context · 4s"
        );
    }

    #[test]
    fn frontier_shows_live_edit_diffstat_and_stacks_command_under_files() {
        let mut session = Session::new();
        let start = Instant::now();
        session.begin_turn(start);
        session.apply_at(
            &AgentEvent::ToolCallStarted {
                call_id: "e1".into(),
                name: "edit".into(),
            },
            start,
        );
        session.apply_at(
            &AgentEvent::ToolInputDelta {
                call_id: "e1".into(),
                delta: "*** Begin Patch\n*** Update File: src/demo.rs\n@@\n-old\n+new1\n+new2\n"
                    .into(),
            },
            start,
        );
        let editing = frontier(&session, None, "6.3 Astra", false, 80, start, true);
        assert_eq!(editing.len(), 1);
        assert_eq!(editing[0].to_string(), "✦ Editing demo.rs +2 −1");

        session.apply_at(
            &AgentEvent::ToolActivityStarted {
                activity_id: "ea1".into(),
                call_id: Some("e1".into()),
                category: ActivityCategory::Edit,
                label: "Edit".into(),
                target: Some("src/demo.rs".into()),
                from_code_mode: false,
            },
            start,
        );
        session.apply_at(
            &AgentEvent::ToolActivityFinished {
                activity_id: "ea1".into(),
                call_id: Some("e1".into()),
                category: ActivityCategory::Edit,
                settled_label: "Edited demo.rs".into(),
                detail: "updated src/demo.rs (+2 -1)".into(),
                duration_ms: 20,
                ok: true,
                from_code_mode: false,
            },
            start,
        );
        let edited = frontier(&session, None, "6.3 Astra", false, 80, start, true);
        assert_eq!(edited.len(), 1);
        assert_eq!(edited[0].to_string(), "✦ Edited demo.rs +2 −1");

        // Now a bash command starts: files stay on row 1, command goes on row 2 under `⎿`.
        session.apply_at(
            &AgentEvent::ToolCallStarted {
                call_id: "b1".into(),
                name: "bash".into(),
            },
            start,
        );
        session.apply_at(
            &AgentEvent::ToolInputDelta {
                call_id: "b1".into(),
                delta: r#"{"command":"python3 - <<'PY'\nprint(1)\nprint(2)\nPY"#.into(),
            },
            start,
        );
        let stacked = frontier(&session, None, "6.3 Astra", false, 80, start, true);
        assert_eq!(stacked.len(), 2);
        assert_eq!(stacked[0].to_string(), "✦ Edited demo.rs +2 −1");
        assert_eq!(stacked[1].to_string(), "  ⎿  python3 - <<'PY' … 4 lines");

        // Long commands are capped at MAX_NOW_COLS even on wide terminals.
        session.apply_at(
            &AgentEvent::ToolCallStarted {
                call_id: "b2".into(),
                name: "bash".into(),
            },
            start,
        );
        session.apply_at(
            &AgentEvent::ToolInputDelta {
                call_id: "b2".into(),
                delta: r#"{"command":"mkdir ../learn-backup && mv .github .gitignore .lake lake-manifest.json lakefile.toml lean-toolchain Main.lean"#.into(),
            },
            start,
        );
        let wide = frontier(&session, None, "6.3 Astra", false, 160, start, true);
        assert!(wide[1].width() <= 5 + MAX_NOW_COLS + 4, "got {} cols: {}", wide[1].width(), wide[1]);
        assert!(wide[1].to_string().contains('…'), "{}", wide[1]);
    }

    #[test]
    fn frontier_shows_trouble_details_live_row_and_shimmer() {
        let mut session = Session::new();
        let start = Instant::now();
        session.begin_turn(start);
        let mut st = Stretch::new();
        let mut live = Step::new(Some("c1".into()), "bash", start);
        live.preview_target = Some("sed -n 1,20p live.rs".into());
        st.steps.push(live);
        let det = frontier(&session, Some(&st), "6.3 Astra", true, 80, start, true);
        assert_eq!(det[0].to_string(), "✦ Bash(sed -n 1,20p live.rs)");

        let mut bad_st = Stretch::new();
        for _ in 0..tuning::TROUBLE_STREAK {
            let mut step = Step::new(None, "bash", start);
            step.finish(Outcome::Failed("exit 1".into()), start);
            bad_st.steps.push(step);
        }
        let trouble = frontier(&session, Some(&bad_st), "6.3 Astra", false, 80, start, true);
        assert!(trouble[0].to_string().contains("↵ steer · esc stop"));
        assert_eq!(trouble[0].spans[0].style.fg, Some(failed()));

        let anim = shimmer("Editing", Duration::from_millis(500), honey(), true, false);
        assert_eq!(anim.len(), "Editing".chars().count());
    }

    #[test]
    fn stall_notice_never_fires_during_code_wait_parallel_tools_or_open_reasoning() {
        let mut session = Session::new();
        let start = Instant::now();
        session.begin_turn(start);
        let status = |s: &Session, at: Instant| {
            frontier(s, None, "6.3 Astra", false, 80, at, true)[0].to_string()
        };

        // Open reasoning item keeps turn alive and never shows "waiting on ...".
        session.apply_at(
            &AgentEvent::ReasoningStarted {
                item_id: "rs_1".into(),
            },
            start,
        );
        assert!(!status(&session, start + Duration::from_secs(30)).contains("waiting on"));
        session.apply_at(
            &AgentEvent::ReasoningDone {
                item_id: "rs_1".into(),
            },
            start + Duration::from_secs(30),
        );

        // `code` running a background job then awaiting `wait(...)` stays alive, not stalled.
        let t_code = start + Duration::from_secs(31);
        session.apply_at(
            &AgentEvent::ToolCallStarted {
                call_id: "c_code".into(),
                name: "code".into(),
            },
            t_code,
        );
        session.apply_at(
            &AgentEvent::BackgroundJobStarted {
                job_id: "job_1".into(),
                command: "cargo test".into(),
                log_path: "/tmp/job_1.log".into(),
            },
            t_code + Duration::from_secs(1),
        );
        assert!(!status(&session, t_code + Duration::from_secs(40)).contains("waiting on"));
        session.apply_at(
            &AgentEvent::CodeBlockExecuted {
                call_id: Some("c_code".into()),
                code: "await wait({job:1})".into(),
                output_preview: "ok".into(),
                duration_ms: 40_000,
                ok: true,
            },
            t_code + Duration::from_secs(41),
        );

        // Two parallel tools: finishing one does not mark the model stalled while the other runs.
        let t_par = t_code + Duration::from_secs(42);
        session.apply_at(
            &AgentEvent::ToolActivityStarted {
                activity_id: "a_fast".into(),
                call_id: Some("c_fast".into()),
                category: ActivityCategory::Bash,
                label: "Bash".into(),
                target: Some("ls".into()),
                from_code_mode: false,
            },
            t_par,
        );
        session.apply_at(
            &AgentEvent::ToolActivityStarted {
                activity_id: "a_slow".into(),
                call_id: Some("c_slow".into()),
                category: ActivityCategory::Agent,
                label: "Subagent".into(),
                target: Some("Mochi".into()),
                from_code_mode: false,
            },
            t_par,
        );
        session.apply_at(
            &AgentEvent::ToolActivityFinished {
                activity_id: "a_fast".into(),
                call_id: Some("c_fast".into()),
                category: ActivityCategory::Bash,
                settled_label: "ls".into(),
                detail: String::new(),
                duration_ms: 50,
                ok: true,
                from_code_mode: false,
            },
            t_par + Duration::from_millis(50),
        );
        assert!(!status(&session, t_par + Duration::from_secs(40)).contains("waiting on"));
    }

    #[test]
    fn thinking_shows_the_newest_thought_and_its_tokens() {
        let mut session = Session::new();
        let start = Instant::now();
        session.begin_turn(start);
        let at = |s: u64| start + Duration::from_secs(s);
        let id = || "r".to_string();
        let status = |s: &Session, t| frontier(s, None, "Opus 5.6", false, 80, t, true)[0].to_string();
        session.apply_at(&AgentEvent::ReasoningStarted { item_id: id() }, at(0));
        session.apply_at(&AgentEvent::ReasoningTokens { item_id: id(), tokens: 2_600 }, at(18));
        assert_eq!(status(&session, at(19)), "✦ Thinking · 19s · ↓ 2.6k tokens");
        for (t, delta) in [(20, "First idea.\n\n"), (23, "Second idea,\nstill going")] {
            session.apply_at(&AgentEvent::ReasoningSummaryDelta { item_id: id(), delta: delta.into() }, at(t));
        }
        assert_eq!(status(&session, at(24)), "✦ Second idea, · 24s · ↓ 2.6k tokens");
        session.apply_at(&AgentEvent::ReasoningDone { item_id: id() }, at(25));
        assert!(session.items.iter().any(|i| matches!(i.block, Block::Thought { tokens: 2_600, .. })));
        assert_eq!(session.turn.as_ref().unwrap().reasoning_tokens, 0);
    }
}
