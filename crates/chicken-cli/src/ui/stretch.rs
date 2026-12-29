//! A stretch of tool calls rendered with Claude-Code-inspired breathing room and hierarchy:
//!
//! - 1 blank line separates distinct blocks (explore, edit, command, agent).
//! - Settled exploration (`  Read report.sh`, `  Explored 3 files, 1 search`) uses a quiet
//!   2-space indent with no `●` dot so it never competes with mutations or prose.
//! - Edits are one row (`● Edit(report.sh)  +1 −1`). Labeled shell blocks
//!   (`● Run carton tests · 2s` + `  ⎿  $ sh tests/run.sh  ✓`) use a bold header and a `⎿`
//!   detail row (live stdout tail while running, 1-line diagnostic on failure); without a
//!   label the command is the header (`● $ git status · 1s`).
//! - Stretches up to 5 folded beats stay inline with zero collapse snap; larger settled
//!   stretches fold into a single `●` receipt line (click or `Ctrl+O` to unfold every step).
use super::theme::{
    accent, blend, chip, dim, failed, green, honey, ink, muted, settled, straw, sunlight,
};
use super::{Cx, wrap};
use chicken_view::activity::StepKind;
use chicken_view::format::{one_line, took};
use chicken_view::stretch::{Beat, Step};
use chicken_view::tuning::{self, FAILED_GLYPH, SETTLED_INLINE_BEATS, STORYLINE_BEATS};
use chicken_view::{Ink, Outcome, Session, Stretch};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use std::time::Instant;

/// Leading marker width (`"● "` or `"  "` = 2 cols).
const BULLET: usize = 2;
/// Sub-line prefix (`"  ⎿  "` = 5 cols).
const DETAIL_PREFIX: &str = "  ⎿  ";
const DETAIL_CONT: &str = "     ";
const DETAIL_INDENT: usize = 5;
/// File names listed on an `Edit(...)` bullet before `+N`.
const ROW_TARGETS: usize = 3;
/// Rows a full command may wrap across when unfolded (`Ctrl+O`).
const COMMAND_ROWS: usize = 6;
/// Max rolling stdout/stderr tail lines shown beneath a running foreground command.
const LIVE_TAIL_LINES: usize = 2;

pub struct Laid {
    pub lines: Vec<Line<'static>>,
    /// Number of clickable stretch rows (all toggle expand/collapse unless a job/image row).
    pub receipt_rows: usize,
    /// Keep the failure signal steady on the bottom frontier.
    pub trouble: bool,
    /// True when the stretch contains a live pulsing bullet that should redraw on ticks.
    pub pulsing: bool,
    /// (row, activity ID) of subagent rows, to open that chick's view on click.
    pub agents: Vec<(usize, String)>,
    /// (row, job ID) of background job rows, to peek at its log tail on click.
    pub jobs: Vec<(usize, String)>,
    /// (row, label, path) of `read` image rows (click to expand).
    pub image_rows: Vec<(usize, String, std::path::PathBuf)>,
}

pub fn layout(
    st: &Stretch,
    session: &Session,
    open: bool,
    width: usize,
    expanded: bool,
    focus: bool,
    now: Instant,
    reduced_motion: bool,
) -> Laid {
    let live = st.live();
    let trouble = live && st.trouble();
    if focus && !expanded {
        return Laid {
            lines: Vec::new(),
            receipt_rows: 0,
            trouble,
            pulsing: false,
            agents: Vec::new(),
            jobs: Vec::new(),
            image_rows: Vec::new(),
        };
    }

    // Large settled stretches fold into a single `●` receipt line; small/medium stretches
    // (≤ 5 beats) keep their exact inline blocks so prose arrival never causes a visual snap.
    if !live && !expanded {
        let folded = st.beats(true);
        if folded.len() > SETTLED_INLINE_BEATS {
            let lines = receipt(st, session, width);
            let receipt_rows = lines.len();
            return Laid {
                lines,
                receipt_rows,
                trouble: false,
                pulsing: false,
                agents: Vec::new(),
                jobs: Vec::new(),
                image_rows: Vec::new(),
            };
        }
    }

    let current = st.current().filter(|s| {
        live && open
            && session.turn.is_some()
            && (s.outcome == Outcome::Running
                || (s.kind() == StepKind::Edit
                    && (s.preview_target.is_some()
                        || !s.targets.is_empty()
                        || s.live_diffstat.is_some())))
    });

    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut agents = Vec::new();
    let mut jobs = Vec::new();
    let mut image_rows = Vec::new();

    let mut beats = if expanded {
        st.beats(false)
    } else if live {
        let story = st.storyline(STORYLINE_BEATS);
        if let Some(earlier) = story.earlier {
            lines.push(earlier_line(&earlier.summary, width));
        }
        story
            .beats
            .into_iter()
            .filter(|b| {
                b.ok != Some(false) || !matches!(b.kind, StepKind::Read | StepKind::Search)
            })
            .collect()
    } else {
        st.beats(true)
    };

    let merged_live = if !expanded
        && let Some(step) = current
        && let Some(last_beat) = beats.last_mut()
        && merges_into_beat(last_beat, step)
    {
        merge_live_into_beat(last_beat, st, step);
        true
    } else {
        false
    };
    let separate_current = current.filter(|_| !merged_live);
    let pulsing = (merged_live || separate_current.is_some()) && !reduced_motion;

    // Separate distinct blocks with a blank row for calm scannability (tighten only on very
    // long `Ctrl+O` expanded lists so huge histories stay compact).
    let spaced = !expanded || beats.len() <= 8;

    let last = beats.len().saturating_sub(1);
    for (i, beat) in beats.iter().enumerate() {
        if spaced && !lines.is_empty() {
            lines.push(Line::default());
        }
        let row = lines.len();
        if let Some(path) = &beat.image_path {
            let label = path
                .file_name()
                .map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned());
            image_rows.push((row, label, path.clone()));
        }
        if let Some(id) = &beat.agent {
            agents.push((row, id.clone()));
        }
        if let Some(id) = &beat.job
            && session.jobs.iter().any(|j| j.id == *id)
        {
            jobs.push((row, id.clone()));
        }
        let is_live = merged_live && i == last;
        lines.extend(beat_lines(
            beat,
            session,
            is_live,
            expanded,
            width,
            st.started,
            now,
            reduced_motion,
        ));
    }

    if let Some(step) = separate_current {
        if spaced && !lines.is_empty() {
            lines.push(Line::default());
        }
        let row = lines.len();
        if let Some(id) = &step.agent {
            agents.push((row, id.clone()));
        }
        if let Some(id) = &step.job
            && session.jobs.iter().any(|j| j.id == *id)
        {
            jobs.push((row, id.clone()));
        }
        lines.extend(now_lines(st, step, width, now, reduced_motion));
    }

    let receipt_rows = lines.len();
    Laid {
        lines,
        receipt_rows,
        trouble,
        pulsing,
        agents,
        jobs,
        image_rows,
    }
}

/// `● Edited eggs.rs +4 −1 · ran cargo test ✓ · explored 5 files  ▸ 12 steps`
fn receipt(st: &Stretch, session: &Session, width: usize) -> Vec<Line<'static>> {
    let name = |id: &str| session.agents.get(id).map(chicken_view::AgentView::chick_title);
    let mut spans: Vec<Span<'static>> = st
        .receipt(&name)
        .into_iter()
        .map(|bit| Span::styled(bit.text, receipt_color(bit.ink)))
        .collect();
    let n = st.steps.len();
    if n > 1 {
        spans.push(Span::styled(format!("  ▸ {n} steps"), dim()));
    }
    let dot_color = if st.steps.iter().any(|s| s.failed() && s.is_check()) {
        failed()
    } else {
        dim()
    };
    wrap::wrap(&spans, width.saturating_sub(BULLET).max(4))
        .into_iter()
        .enumerate()
        .map(|(i, row)| {
            let mut line = vec![if i == 0 {
                Span::styled("● ", dot_color)
            } else {
                Span::raw("  ")
            }];
            line.extend(row);
            Line::from(line)
        })
        .collect()
}

fn receipt_color(ink_kind: Ink) -> Color {
    match ink_kind {
        Ink::Plain => muted(),
        Ink::Name => settled(),
        Ink::Added | Ink::Good => green(),
        Ink::Removed | Ink::Bad => failed(),
        Ink::Dim => dim(),
    }
}

/// How much of the just-finished glow is left, `1.0` to `0.0`. Only during a turn: nothing
/// redraws an idle screen, and a glow must never freeze halfway.
pub fn glow(st: &Stretch, cx: &Cx) -> Option<f64> {
    if cx.reduced_motion || cx.session.turn.is_none() {
        return None;
    }
    let age = cx.now.saturating_duration_since(st.ended?).as_secs_f64();
    let left = 1.0 - age / tuning::RECEIPT_GLOW.as_secs_f64();
    (left > 0.0).then_some(left * left)
}

/// Warm a resting color by what is left of the glow.
pub fn warm(color: Color, glow: f64) -> Color {
    blend(color, sunlight(), glow * 0.8)
}

fn pulse_color(since: Instant, now: Instant, reduced: bool) -> Color {
    if reduced {
        return accent();
    }
    let ms = now.saturating_duration_since(since).as_millis() as f64;
    let phase = (ms % 1200.0) / 1200.0;
    let k = 0.5 - 0.5 * (phase * std::f64::consts::TAU).cos();
    blend(honey(), sunlight(), k)
}

fn earlier_line(summary: &str, width: usize) -> Line<'static> {
    let spans = vec![
        Span::raw("  "),
        Span::styled(format!("Earlier · {summary}"), dim()),
    ];
    Line::from(wrap::truncate(spans, width))
}

fn quoted(pattern: &str) -> String {
    format!("\"{pattern}\"")
}

fn plural(n: usize, one: &str, many: &str) -> String {
    if n == 1 {
        format!("1 {one}")
    } else {
        format!("{n} {many}")
    }
}

/// Human-readable block header for a shell command: prefers the model's explicit `description`
/// (e.g. `"Run all workspace tests"`), falling back to a concise inferred label (`"Ran tests"`,
/// `"Ran cargo clippy"`, `"Ran git status"`).
fn bash_block_label(
    description: Option<&str>,
    targets: &[String],
    test_check: bool,
    is_live: bool,
) -> String {
    if let Some(desc) = description.map(str::trim).filter(|d| !d.is_empty()) {
        return desc.to_owned();
    }
    if test_check {
        return if is_live { "Running tests" } else { "Ran tests" }.into();
    }
    if let Some(first) = targets.first().filter(|t| !t.is_empty()) {
        return if is_live {
            format!("Running {first}")
        } else {
            format!("Ran {first}")
        };
    }
    if is_live {
        "Running shell command".into()
    } else {
        "Ran shell command".into()
    }
}

/// Clean human summary of an exploration beat (reads + searches).
fn explore_title(beat: &Beat, is_live: bool) -> String {
    let files: Vec<&str> = beat
        .targets
        .iter()
        .filter(|t| !t.ends_with('/'))
        .map(String::as_str)
        .collect();
    let dirs: Vec<&str> = beat
        .targets
        .iter()
        .filter(|t| t.ends_with('/'))
        .map(String::as_str)
        .collect();
    let pats: Vec<&str> = if beat.kind == StepKind::Search && beat.patterns.is_empty() {
        beat.targets.iter().map(String::as_str).collect()
    } else {
        beat.patterns.iter().map(String::as_str).collect()
    };

    let (v_read, v_search, v_explore, v_list) = if is_live {
        ("Reading", "Searching", "Exploring", "Listing")
    } else {
        ("Read", "Searched", "Explored", "Listed")
    };

    match (files.len(), pats.len()) {
        (0, 0) if !dirs.is_empty() => {
            let shown: Vec<&str> = dirs.iter().copied().take(3).collect();
            if dirs.len() > 3 {
                format!("{v_list} {} +{}", shown.join(", "), dirs.len() - 3)
            } else {
                format!("{v_list} {}", shown.join(", "))
            }
        }
        (0, 0) => format!("{v_explore} workspace"),
        (0, n) if n <= 2 => {
            let q: Vec<String> = pats.iter().map(|p| quoted(p)).collect();
            format!("{v_search} {}", q.join(", "))
        }
        (0, n) => format!("{v_search} {}", plural(n, "pattern", "patterns")),
        (n, 0) if n <= 2 => format!("{v_read} {}", files.join(", ")),
        (n, 0) => format!("{v_read} {}", plural(n, "file", "files")),
        (n, m) => format!(
            "{v_explore} {}, {}",
            plural(n, "file", "files"),
            plural(m, "search", "searches")
        ),
    }
}

/// Whether an in-progress step belongs to the same folded beat as `last` and should update
/// that row in place rather than popping out a temporary row below.
fn merges_into_beat(last: &Beat, step: &Step) -> bool {
    if last.background || last.ok != Some(true) {
        return false;
    }
    let is_explore = |k: StepKind| matches!(k, StepKind::Read | StepKind::Search);
    (is_explore(last.kind) && is_explore(step.kind()))
        || (last.kind == StepKind::Edit && step.kind() == StepKind::Edit)
}

/// Fold an active step's targets/patterns/live diffstat into the tail beat in place.
fn merge_live_into_beat(beat: &mut Beat, st: &Stretch, step: &Step) {
    let path_map = st.path_map();
    let kind = step.kind();
    if kind == StepKind::Search {
        for p in step.whats().iter().chain(&step.preview_target) {
            if !p.is_empty() && !beat.patterns.contains(p) {
                beat.patterns.push(p.clone());
            }
        }
    } else {
        let live_targets = if matches!(kind, StepKind::Read | StepKind::Edit) {
            let mut ts = step.display_targets(&path_map);
            if ts.is_empty()
                && let Some(p) = &step.preview_target
            {
                ts.push(p.clone());
            }
            ts
        } else {
            step.whats().to_vec()
        };
        for t in live_targets {
            if !t.is_empty() && !beat.targets.contains(&t) {
                beat.targets.push(t);
            }
        }
        for p in &step.patterns {
            if !p.is_empty() && !beat.patterns.contains(p) {
                beat.patterns.push(p.clone());
            }
        }
    }
    if kind == StepKind::Edit {
        if let Some((a, d)) = step.live_diffstat.or(step.diffstat) {
            let (pa, pd) = beat.diffstat.unwrap_or((0, 0));
            beat.diffstat = Some((pa + a, pd + d));
        }
    } else {
        beat.no_match = false;
    }
}

/// `  +12 −3`, leaving out a zero side.
fn diffstat_spans(add: usize, del: usize) -> Vec<Span<'static>> {
    let mut out = Vec::new();
    if add > 0 {
        out.push(Span::styled(format!("  +{add}"), green()));
    }
    if del > 0 {
        let gap = if add > 0 { " " } else { "  " };
        out.push(Span::styled(format!("{gap}−{del}"), failed()));
    }
    out
}

fn bold(color: Color) -> Style {
    Style::new().fg(color).add_modifier(Modifier::BOLD)
}

#[allow(clippy::too_many_arguments)]
fn beat_lines(
    beat: &Beat,
    session: &Session,
    is_live: bool,
    expanded: bool,
    width: usize,
    started: Instant,
    now: Instant,
    reduced_motion: bool,
) -> Vec<Line<'static>> {
    let bad = beat.ok == Some(false);
    let room = width.saturating_sub(BULLET).max(8);
    let detail_room = width.saturating_sub(DETAIL_INDENT).max(8);
    let quiet = Style::new().fg(dim()).add_modifier(Modifier::ITALIC);

    // 1. Folded exploration (`  Read report.sh`, `  Explored 3 files, 1 search`):
    //    Quiet 2-space indent when settled (no `●` dot); pulsing `●` while actively reading.
    if !expanded && matches!(beat.kind, StepKind::Read | StepKind::Search) {
        let title = explore_title(beat, is_live);
        let mut end = Vec::new();
        if beat.no_match {
            end.push(Span::styled("  no matches", dim()));
        }
        if bad {
            let reason = beat.reason.as_deref().unwrap_or("failed");
            end.push(Span::styled(format!("  {FAILED_GLYPH} {reason}"), failed()));
        }
        if beat.image_path.is_some() {
            end.push(Span::styled("  view", dim()));
        }
        let end_w = wrap::width(&end);
        let mut head = vec![if is_live {
            Span::styled("● ", pulse_color(started, now, reduced_motion))
        } else if bad {
            Span::styled("● ", failed())
        } else {
            Span::raw("  ")
        }];
        let title_color = if is_live || bad { ink() } else { muted() };
        head.extend(wrap::truncate(
            vec![Span::styled(title, title_color)],
            room.saturating_sub(end_w).max(8),
        ));
        head.extend(end);
        let mut out = vec![Line::from(wrap::truncate(head, width))];
        if bad
            && let Some(hint) = &beat.error_hint
        {
            let mut row = vec![Span::styled(DETAIL_PREFIX, dim())];
            row.extend(wrap::truncate(vec![Span::styled(hint.clone(), quiet)], detail_room));
            out.push(Line::from(wrap::truncate(row, width)));
        }
        return out;
    }

    // 2. Shell command block (`● Run carton tests · 2s` + `  ⎿  $ sh tests/run.sh  ✓`):
    if matches!(beat.kind, StepKind::Run | StepKind::Other) && beat.verb != "js" {
        let dot_color = if is_live {
            pulse_color(started, now, reduced_motion)
        } else if bad {
            failed()
        } else if beat.ok == Some(true) && beat.check {
            green()
        } else {
            dim()
        };
        let title_color = if is_live || bad || beat.check {
            ink()
        } else {
            settled()
        };
        let cmd_text = beat
            .command
            .as_deref()
            .filter(|c| !c.is_empty())
            .map(str::to_owned)
            .or_else(|| (!beat.targets.is_empty()).then(|| beat.targets.join(", ")));
        let labeled = beat.description.as_deref().is_some_and(|d| !d.trim().is_empty());
        let mut header = vec![Span::styled("● ", dot_color)];
        let mut tail = Vec::new();
        if let Some(dur) = beat.took_ms.and_then(took) {
            tail.push(Span::styled(format!(" · {dur}"), dim()));
        }
        if beat.count > 1 && !bad {
            tail.push(Span::styled(format!("  ×{}", beat.count), dim()));
        }
        if beat.background && beat.ok.is_none() {
            tail.push(Span::styled(format!(" · {} background", tuning::JOB_GLYPH), dim()));
        }
        // Without a label the command is the header: `● $ git status · 1s  ✓`.
        if !labeled
            && !expanded
            && let Some(cmd) = &cmd_text
        {
            // The outcome reads right after the command, before the duration.
            if beat.ok == Some(true) && beat.check {
                tail.insert(0, Span::styled("  ✓", green()));
            } else if bad {
                let reason = beat.reason.as_deref().unwrap_or("failed");
                let times = if beat.failed_count > 1 {
                    format!(" ×{}", beat.failed_count)
                } else {
                    String::new()
                };
                tail.insert(0, Span::styled(format!("  {FAILED_GLYPH} {reason}{times}"), failed()));
            }
            let cmd_room = room.saturating_sub(2 + wrap::width(&tail)).max(6);
            header.push(Span::styled("$ ", dim()));
            header.push(Span::styled(one_line(cmd, cmd_room), title_color));
            header.extend(tail);
            let mut out = vec![Line::from(wrap::truncate(header, width))];
            if bad
                && let Some(hint) = &beat.error_hint
            {
                let mut line = vec![Span::styled(DETAIL_PREFIX, dim())];
                line.extend(wrap::truncate(vec![Span::styled(hint.clone(), quiet)], detail_room));
                out.push(Line::from(wrap::truncate(line, width)));
            }
            return out;
        }
        let label = bash_block_label(
            beat.description.as_deref(),
            &beat.targets,
            beat.test_check,
            is_live,
        );
        header.push(Span::styled(label, bold(title_color)));
        header.extend(tail);
        let mut out = vec![Line::from(wrap::truncate(header, width))];

        // Sub-line: `  ⎿  $ <tidied command>  ✓` or `  ✗ exit 1`

        let mut outcome: Vec<Span<'static>> = Vec::new();
        if beat.ok == Some(true) && beat.check {
            outcome.push(Span::styled("  ✓", green()));
        } else if bad {
            let reason = beat.reason.as_deref().unwrap_or("failed");
            let times = if beat.failed_count > 1 {
                format!(" ×{}", beat.failed_count)
            } else {
                String::new()
            };
            outcome.push(Span::styled(format!("  {FAILED_GLYPH} {reason}{times}"), failed()));
        }
        let outcome_w = wrap::width(&outcome);

        let mut detail_started = false;
        if let Some(cmd) = cmd_text {
            detail_started = true;
            let cmd_color = if bad { ink() } else { muted() };
            if expanded {
                let spans = vec![
                    Span::styled("$ ", dim()),
                    Span::styled(cmd, cmd_color),
                ];
                let mut wrapped = wrap::wrap(&spans, detail_room);
                if wrapped.len() > COMMAND_ROWS {
                    wrapped.truncate(COMMAND_ROWS);
                    wrapped[COMMAND_ROWS - 1].push(Span::styled("…", dim()));
                }
                match wrapped.last_mut() {
                    Some(row) if wrap::width(row) + outcome_w <= detail_room => row.extend(outcome),
                    _ if !outcome.is_empty() => wrapped.push(wrap::truncate(outcome, detail_room)),
                    _ => {}
                }
                for (i, row) in wrapped.into_iter().enumerate() {
                    let prefix = if i == 0 { DETAIL_PREFIX } else { DETAIL_CONT };
                    let mut line = vec![Span::styled(prefix, dim())];
                    line.extend(row);
                    out.push(Line::from(wrap::truncate(line, width)));
                }
            } else {
                let cmd_room = detail_room.saturating_sub(2 + outcome_w).max(6);
                let mut line = vec![
                    Span::styled(DETAIL_PREFIX, dim()),
                    Span::styled("$ ", dim()),
                    Span::styled(one_line(&cmd, cmd_room), cmd_color),
                ];
                line.extend(outcome);
                out.push(Line::from(wrap::truncate(line, width)));
            }
        } else if !outcome.is_empty() {
            detail_started = true;
            let mut line = vec![Span::styled(DETAIL_PREFIX, dim())];
            line.extend(outcome);
            out.push(Line::from(wrap::truncate(line, width)));
        }

        if bad
            && let Some(hint) = &beat.error_hint
        {
            let prefix = if detail_started { DETAIL_CONT } else { DETAIL_PREFIX };
            detail_started = true;
            let mut line = vec![Span::styled(prefix, dim())];
            line.extend(wrap::truncate(vec![Span::styled(hint.clone(), quiet)], detail_room));
            out.push(Line::from(wrap::truncate(line, width)));
        }
        if expanded {
            for note in &beat.notes {
                let prefix = if detail_started { DETAIL_CONT } else { DETAIL_PREFIX };
                detail_started = true;
                let mut line = vec![Span::styled(prefix, dim())];
                line.extend(wrap::truncate(vec![Span::styled(note.clone(), quiet)], detail_room));
                out.push(Line::from(wrap::truncate(line, width)));
            }
        }
        return out;
    }

    // 3. Edit block (`● Edit(report.sh)  +1 −1`):
    if beat.kind == StepKind::Edit {
        let dot_color = if is_live {
            pulse_color(started, now, reduced_motion)
        } else if bad {
            failed()
        } else {
            straw()
        };
        let max = if expanded { usize::MAX } else { ROW_TARGETS };
        let shown: Vec<&str> = beat.targets.iter().take(max).map(String::as_str).collect();
        let more = beat.targets.len().saturating_sub(max);
        let arg = if shown.is_empty() {
            "file".to_owned()
        } else {
            shown.join(", ")
        };
        let mut suffix = Vec::new();
        if more > 0 {
            suffix.push(Span::styled(format!(" +{more}"), dim()));
        }
        if let Some((add, del)) = beat.diffstat {
            suffix.extend(diffstat_spans(add, del));
        }
        if bad {
            let reason = beat.reason.as_deref().unwrap_or("failed");
            suffix.push(Span::styled(format!("  {FAILED_GLYPH} {reason}"), failed()));
        }
        let suffix_w = wrap::width(&suffix);
        let arg_room = room.saturating_sub(6 + suffix_w).max(6);
        let mut header = vec![
            Span::styled("● ", dot_color),
            Span::styled("Edit", bold(ink())),
            Span::styled("(", dim()),
            Span::styled(one_line(&arg, arg_room), ink()),
            Span::styled(")", dim()),
        ];
        header.extend(suffix);
        let mut out = vec![Line::from(wrap::truncate(header, width))];

        let mut detail_started = false;
        if bad
            && let Some(hint) = &beat.error_hint
        {
            detail_started = true;
            let mut row = vec![Span::styled(DETAIL_PREFIX, dim())];
            row.extend(wrap::truncate(vec![Span::styled(hint.clone(), quiet)], detail_room));
            out.push(Line::from(wrap::truncate(row, width)));
        }
        if expanded {
            for note in &beat.notes {
                let prefix = if detail_started { DETAIL_CONT } else { DETAIL_PREFIX };
                detail_started = true;
                let mut row = vec![Span::styled(prefix, dim())];
                row.extend(wrap::truncate(vec![Span::styled(note.clone(), quiet)], detail_room));
                out.push(Line::from(wrap::truncate(row, width)));
            }
        }
        return out;
    }

    // 4. Other structured blocks (`Code`, `Agent`, `Message`, `MCP`, `Wait`, expanded `Read`/`Search`):
    let (tool, arg) = if let Some(agent) = beat.agent.as_ref().and_then(|id| session.agents.get(id)) {
        ("Agent", agent.chick_title())
    } else if beat.verb == "js" {
        (
            "Code",
            beat.targets
                .first()
                .cloned()
                .unwrap_or_else(|| "script".into()),
        )
    } else {
        match beat.kind {
            StepKind::Read => (
                "Read",
                if beat.targets.is_empty() {
                    "files".into()
                } else {
                    beat.targets.join(", ")
                },
            ),
            StepKind::Search => (
                "Search",
                beat.patterns
                    .first()
                    .or(beat.targets.first())
                    .map(|p| quoted(p))
                    .unwrap_or_else(|| "files".into()),
            ),
            StepKind::Agent => (
                "Agent",
                beat.targets
                    .first()
                    .map(|t| tuning::chick_name(t))
                    .unwrap_or_else(|| "chick".into()),
            ),
            StepKind::Message => (
                "Message",
                beat.targets
                    .first()
                    .map(|t| tuning::chick_name(t))
                    .unwrap_or_else(|| "chick".into()),
            ),
            StepKind::Mcp => (
                "MCP",
                beat.targets
                    .first()
                    .cloned()
                    .unwrap_or_else(|| "tool".into()),
            ),
            StepKind::Wait => (
                "Wait",
                beat.targets
                    .first()
                    .cloned()
                    .unwrap_or_else(|| "background work".into()),
            ),
            _ => ("Run", beat.targets.join(", ")),
        }
    };
    let is_chick = matches!(beat.kind, StepKind::Agent | StepKind::Message);
    let dot_color = if is_live {
        pulse_color(started, now, reduced_motion)
    } else if bad {
        failed()
    } else if is_chick {
        chip()
    } else {
        dim()
    };
    let name_color = if is_chick {
        chip()
    } else if is_live || bad {
        ink()
    } else {
        settled()
    };
    let arg_color = if is_chick { chip() } else { muted() };

    let mut end = Vec::new();
    if beat.no_match {
        end.push(Span::styled("  no matches", dim()));
    }
    if bad {
        let reason = beat.reason.as_deref().unwrap_or("failed");
        end.push(Span::styled(format!("  {FAILED_GLYPH} {reason}"), failed()));
    } else if let Some(dur) = beat.took_ms.and_then(took) {
        end.push(Span::styled(format!(" · {dur}"), dim()));
    }
    if beat.image_path.is_some() {
        end.push(Span::styled("  view", dim()));
    }
    let end_w = wrap::width(&end);
    let arg_room = room.saturating_sub(tool.len() + 2 + end_w).max(6);
    let mut header = vec![
        Span::styled("● ", dot_color),
        Span::styled(tool.to_owned(), bold(name_color)),
        Span::styled("(", dim()),
        Span::styled(one_line(&arg, arg_room), arg_color),
        Span::styled(")", dim()),
    ];
    header.extend(end);
    let mut out = vec![Line::from(wrap::truncate(header, width))];

    let mut detail_started = false;
    if bad
        && let Some(hint) = &beat.error_hint
    {
        detail_started = true;
        let mut row = vec![Span::styled(DETAIL_PREFIX, dim())];
        row.extend(wrap::truncate(vec![Span::styled(hint.clone(), quiet)], detail_room));
        out.push(Line::from(wrap::truncate(row, width)));
    }
    if expanded {
        for note in &beat.notes {
            let prefix = if detail_started { DETAIL_CONT } else { DETAIL_PREFIX };
            detail_started = true;
            let mut row = vec![Span::styled(prefix, dim())];
            row.extend(wrap::truncate(vec![Span::styled(note.clone(), quiet)], detail_room));
            out.push(Line::from(wrap::truncate(row, width)));
        }
    }
    out
}

/// Active step block (`●` pulsing yolk) plus live `⎿` command / diffstat / rolling tail.
fn now_lines(
    st: &Stretch,
    step: &Step,
    width: usize,
    now: Instant,
    reduced_motion: bool,
) -> Vec<Line<'static>> {
    let dot_color = pulse_color(step.started, now, reduced_motion);
    let kind = step.kind();
    let running = step.outcome == Outcome::Running;
    let room = width.saturating_sub(BULLET).max(8);
    let detail_room = width.saturating_sub(DETAIL_INDENT).max(8);

    let path_map = st.path_map();
    let target = if matches!(kind, StepKind::Read | StepKind::Edit) {
        step.display_targets(&path_map)
            .last()
            .filter(|t| !t.is_empty())
            .cloned()
    } else {
        step.whats().last().filter(|t| !t.is_empty()).cloned()
    }
    .or_else(|| step.preview_target.clone());

    let others = if running {
        st.steps
            .iter()
            .filter(|s| s.outcome == Outcome::Running)
            .count()
            .saturating_sub(1)
    } else {
        0
    };

    // Running shell command: `● Run carton tests · 3s` + `  ⎿  $ sh tests/run.sh` + live tail.
    if matches!(kind, StepKind::Run | StepKind::Other) && !(step.tool == "code" && step.ops.is_empty()) {
        let cmd = step
            .command
            .clone()
            .filter(|c| !c.is_empty())
            .or(target);
        let labeled = step.description.as_deref().is_some_and(|d| !d.trim().is_empty());
        let mut tail = Vec::new();
        if running {
            let run_ms = now
                .saturating_duration_since(step.run_started.unwrap_or(step.started))
                .as_millis() as u64;
            if let Some(dur) = took(run_ms) {
                tail.push(Span::styled(format!(" · {dur}"), dim()));
            }
        }
        if others > 0 {
            tail.push(Span::styled(format!(" +{others}"), dim()));
        }
        let mut header = vec![Span::styled("● ", dot_color)];
        let cmd = if !labeled && let Some(c) = &cmd {
            let cmd_room = room.saturating_sub(2 + wrap::width(&tail)).max(6);
            header.push(Span::styled("$ ", dim()));
            header.push(Span::styled(one_line(c, cmd_room), ink()));
            None
        } else {
            let label = bash_block_label(
                step.description.as_deref(),
                &step.targets,
                step.is_test_check(),
                true,
            );
            header.push(Span::styled(label, bold(ink())));
            cmd
        };
        header.extend(tail);
        let mut out = vec![Line::from(wrap::truncate(header, width))];

        let mut detail_started = false;
        if let Some(cmd) = cmd {
            detail_started = true;
            let cmd_room = detail_room.saturating_sub(2).max(6);
            let line = vec![
                Span::styled(DETAIL_PREFIX, dim()),
                Span::styled("$ ", dim()),
                Span::styled(one_line(&cmd, cmd_room), ink()),
            ];
            out.push(Line::from(wrap::truncate(line, width)));
        }
        if running && !step.live_tail.is_empty() {
            let tail: Vec<&String> = step
                .live_tail
                .iter()
                .filter(|l| !l.trim().is_empty())
                .rev()
                .take(LIVE_TAIL_LINES)
                .collect();
            for line_text in tail.into_iter().rev() {
                let prefix = if detail_started { DETAIL_CONT } else { DETAIL_PREFIX };
                detail_started = true;
                let mut row = vec![Span::styled(prefix, dim())];
                row.extend(wrap::truncate(
                    vec![Span::styled(one_line(line_text, detail_room), dim())],
                    detail_room,
                ));
                out.push(Line::from(wrap::truncate(row, width)));
            }
        }
        return out;
    }

    // Streaming or running Edit: `● Edit(report.sh)  +12 −3`, counting up as the patch streams.
    if kind == StepKind::Edit {
        let arg = target.unwrap_or_else(|| "file".into());
        let stat = step
            .live_diffstat
            .or(step.diffstat)
            .map(|(a, d)| diffstat_spans(a, d))
            .unwrap_or_default();
        let trimmed = one_line(&arg, room.saturating_sub(6 + wrap::width(&stat)).max(6));
        let mut header = vec![
            Span::styled("● ", dot_color),
            Span::styled("Edit", bold(ink())),
            Span::styled("(", dim()),
            Span::styled(trimmed, ink()),
            Span::styled(")", dim()),
        ];
        header.extend(stat);
        return vec![Line::from(wrap::truncate(header, width))];
    }

    // Active Read / Search / Code / Agent / Message / MCP / Wait:
    let mut head: Vec<Span<'static>> = vec![Span::styled("● ", dot_color)];
    match kind {
        StepKind::Read => {
            let label = match target {
                Some(t) => format!("Reading {t}"),
                None => "Reading…".into(),
            };
            head.extend(wrap::truncate(vec![Span::styled(label, ink())], room));
        }
        StepKind::Search => {
            let label = match target {
                Some(t) => format!("Searching {}", quoted(&t)),
                None => "Searching…".into(),
            };
            head.extend(wrap::truncate(vec![Span::styled(label, ink())], room));
        }
        StepKind::Agent => {
            let who = target
                .map(|t| tuning::chick_name(&t))
                .unwrap_or_else(|| "chick".into());
            head.push(Span::styled("Agent", bold(chip())));
            head.push(Span::styled("(", dim()));
            head.push(Span::styled(one_line(&who, room.saturating_sub(7).max(4)), chip()));
            head.push(Span::styled(")", dim()));
        }
        StepKind::Message => {
            let who = target
                .map(|t| tuning::chick_name(&t))
                .unwrap_or_else(|| "chick".into());
            head.push(Span::styled("Message", bold(chip())));
            head.push(Span::styled("(", dim()));
            head.push(Span::styled(one_line(&who, room.saturating_sub(9).max(4)), chip()));
            head.push(Span::styled(")", dim()));
        }
        StepKind::Mcp => {
            let what = target.unwrap_or_else(|| "tool".into());
            head.push(Span::styled("MCP", bold(ink())));
            head.push(Span::styled("(", dim()));
            head.push(Span::styled(one_line(&what, room.saturating_sub(5).max(4)), ink()));
            head.push(Span::styled(")", dim()));
        }
        StepKind::Wait => {
            let what = target.unwrap_or_else(|| "background work".into());
            head.push(Span::styled("Wait", bold(muted())));
            head.push(Span::styled("(", dim()));
            head.push(Span::styled(one_line(&what, room.saturating_sub(6).max(4)), muted()));
            head.push(Span::styled(")", dim()));
        }
        _ => {
            let hint = step
                .code_hint
                .clone()
                .or(target)
                .unwrap_or_else(|| "script".into());
            head.push(Span::styled("Code", bold(ink())));
            head.push(Span::styled("(", dim()));
            head.push(Span::styled(one_line(&hint, room.saturating_sub(6).max(4)), ink()));
            head.push(Span::styled(")", dim()));
        }
    }
    if others > 0 {
        head.push(Span::styled(format!(" +{others}"), dim()));
    }
    vec![Line::from(wrap::truncate(head, width))]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(lines: &[Line]) -> Vec<String> {
        lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    fn worked(now: Instant) -> Stretch {
        let mut st = Stretch::new(now);
        let mut add = |tool: &str, target: &str, command: Option<&str>, outcome: Outcome| {
            let mut s = Step::new(None, tool, now);
            s.targets.push(target.into());
            s.command = command.map(str::to_owned);
            s.finish(outcome, now);
            st.steps.push(s);
        };
        add("grep", "fn layout", None, Outcome::Ok);
        add("read", "a_file_with_quite_a_long_name.rs", None, Outcome::Ok);
        add("edit", "stretch.rs", None, Outcome::Ok);
        let long = "cargo test -p chicken-view --test session -- --nocapture receipts and more words";
        add("bash", "cargo test", Some(long), Outcome::Failed("exit 101".into()));
        st.steps[2].diffstat = Some((12, 3));
        st.steps[3].description = Some("Run view session tests".into());
        st.steps[3].error_hint = Some("error: something went wrong in a long-winded way".into());
        st.ended = Some(now);
        st
    }

    #[test]
    fn live_actions_space_blocks_and_show_labeled_command_with_tail() {
        let now = Instant::now();
        let mut session = Session::new();
        session.begin_turn(now);
        let mut st = Stretch::new(now);
        let mut step = Step::new(None, "read", now);
        step.outcome = Outcome::Running;
        step.targets.push("eggs.sh".into());
        st.steps.push(step);
        let rows = |st: &Stretch| text(&layout(st, &session, true, 80, false, false, now, true).lines);
        assert_eq!(rows(&st), ["● Reading eggs.sh"]);
        st.steps[0].finish(Outcome::Ok, now);
        // Settled exploration drops the `●` dot for a quiet 2-space indent.
        assert_eq!(rows(&st), ["  Read eggs.sh"]);
        // A second live read merges in place on the same row.
        let mut step2 = Step::new(None, "read", now);
        step2.outcome = Outcome::Running;
        step2.targets.push("report.sh".into());
        st.steps.push(step2);
        assert_eq!(rows(&st), ["● Reading eggs.sh, report.sh"]);
        st.steps[1].finish(Outcome::Ok, now);
        assert_eq!(rows(&st), ["  Read eggs.sh, report.sh"]);
        // Drafting a non-edit command doesn't pop an empty block prematurely.
        let draft_bash = Step::new(None, "bash", now);
        st.steps.push(draft_bash);
        assert_eq!(rows(&st), ["  Read eggs.sh, report.sh"]);
        // A running command gets a blank gap above it, a labeled header, `$ cmd`, and live tail.
        st.steps[2].outcome = Outcome::Running;
        st.steps[2].targets.push("cargo test".into());
        st.steps[2].command = Some("cargo test -p chicken-view".into());
        st.steps[2].description = Some("Run view tests".into());
        st.steps[2].live_tail = vec!["line 1".into(), "line 2".into(), "line 3".into()];
        assert_eq!(
            rows(&st),
            [
                "  Read eggs.sh, report.sh",
                "",
                "● Run view tests",
                "  ⎿  $ cargo test -p chicken-view",
                "     line 2",
                "     line 3",
            ]
        );
    }

    #[test]
    fn rows_fit_any_width_and_keep_the_outcome_live_and_settled() {
        let now = Instant::now();
        let st = worked(now);
        let session = Session::new();
        for width in [24, 40, 60, 100, 200] {
            for expanded in [false, true] {
                let laid = layout(&st, &session, false, width, expanded, false, now, true);
                for line in &laid.lines {
                    assert!(line.width() <= width, "{width}: {:?}", text(&laid.lines));
                }
                if width >= 40 {
                    let all = text(&laid.lines).join("\n");
                    assert!(all.contains("✗ exit 101"), "{width} expanded={expanded}: {all}");
                }
            }
        }
    }

    #[test]
    fn small_settled_stretches_space_blocks_and_large_ones_fold_to_receipt() {
        let now = Instant::now();
        let st = worked(now);
        let session = Session::new();
        let closed = text(&layout(&st, &session, false, 120, false, false, now, true).lines);
        assert_eq!(closed[0], "  Explored 1 file, 1 search");
        assert_eq!(closed[1], "");
        // An edit is one row: its diffstat sits on the header.
        assert_eq!(closed[2], "● Edit(stretch.rs)  +12 −3");
        assert_eq!(closed[3], "");
        assert_eq!(closed[4], "● Run view session tests");
        assert!(closed[5].starts_with("  ⎿  $ cargo test -p chicken-view"));
        assert!(closed[5].contains("✗ exit 101"));
        assert!(closed[6].starts_with("     error: something"));

        // Without a label, the command itself is the header.
        let mut plain = worked(now);
        plain.steps[3].description = None;
        let rows = text(&layout(&plain, &session, false, 120, false, false, now, true).lines);
        assert!(rows[4].starts_with("● $ cargo test -p chicken-view"), "{rows:?}");
        assert!(rows[4].contains("✗ exit 101"), "{rows:?}");
        assert!(rows[5].starts_with("  ⎿  error: something"), "{rows:?}");

        let focused = text(&layout(&st, &session, false, 100, false, true, now, true).lines);
        assert!(focused.is_empty(), "focus mode hides stretch rows");

        let open = text(&layout(&st, &session, false, 120, true, false, now, true).lines);
        assert_eq!(open[0], "● Search(\"fn layout\")");
        assert_eq!(open[1], "");
        assert_eq!(open[2], "● Read(a_file_with_quite_a_long_name.rs)");

        let mut big = Stretch::new(now);
        for i in 0..=SETTLED_INLINE_BEATS {
            let mut s = Step::new(None, "bash", now);
            s.targets.push(format!("cmd-{i}"));
            s.command = Some(format!("echo step-{i}"));
            s.finish(Outcome::Ok, now);
            big.steps.push(s);
        }
        big.ended = Some(now);
        let folded = text(&layout(&big, &session, false, 120, false, false, now, true).lines);
        assert_eq!(folded.len(), 1);
        assert!(folded[0].starts_with("● Ran "), "{}", folded[0]);
        assert!(folded[0].contains("▸ 6 steps"), "{}", folded[0]);
    }
}
