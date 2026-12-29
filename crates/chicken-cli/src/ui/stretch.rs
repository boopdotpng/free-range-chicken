//! A stretch of tool calls, told quietly so the model's own words stand out.
//!
//! Live: one heading with the turn's clock, then a short storyline (`│`), folded so a long
//! silent run stays compact, and a last row (`└`) for what is happening this moment.
//! Settled: a one-line receipt that names what changed and how it ended. Clicking the receipt
//! or pressing Ctrl+O lists every step in the same three columns: rail, verb, what.
use super::theme::{accent, blend, chip, dim, failed, green, ink, muted, rule, settled, sunlight};
use super::{Cx, live, wrap};
use chicken_view::activity::{StepKind, classify_command};
use chicken_view::format::took_suffix;
use chicken_view::stretch::{Beat, Step};
use chicken_view::tuning::{self, FAILED_GLYPH, STORYLINE_BEATS};
use chicken_view::{Ink, Outcome, Session, Stretch};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use std::time::Instant;

/// Columns of the rail and of the verb after it; everything else lines up behind them.
const RAIL: usize = 4;
const VERB: usize = 10;
/// Names listed on one storyline row before `+N`.
const ROW_TARGETS: usize = 3;
/// Rows a full command may take when unfolded.
const COMMAND_ROWS: usize = 6;

pub struct Laid {
    pub lines: Vec<Line<'static>>,
    /// Number of header/receipt rows (all clickable and warmed by the settled glow).
    pub receipt_rows: usize,
    /// Keep the failure signal steady in place of the animated header.
    pub trouble: bool,
    /// (row, activity ID) of each `◆ Pip · …` line, to open that chick's view.
    pub agents: Vec<(usize, String)>,
    /// (row, job ID) of each `~ <cmd> · …` line, to peek at its log tail.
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
    // In `/focus` mode: zero receipts for settled stretches, and just the live `✦ Working 14s`
    // heading (plus any active background chicks/jobs) while working.
    if focus && !expanded {
        let mut lines = if live && open && session.turn.is_some() {
            vec![Line::default()]
        } else {
            Vec::new()
        };
        let kids = children(st, session, width, now, reduced_motion);
        let base = lines.len();
        let agents = kids.agents.into_iter().map(|(r, id)| (base + r, id)).collect();
        let jobs = kids.jobs.into_iter().map(|(r, id)| (base + r, id)).collect();
        lines.extend(kids.lines);
        return Laid {
            lines,
            receipt_rows: 0,
            trouble,
            agents,
            jobs,
            image_rows: Vec::new(),
        };
    }
    let mut lines = if live {
        // Reserve exactly one row. The transcript paints the heading at draw time so an
        // animation tick never needs to measure the storyline again.
        vec![Line::default()]
    } else {
        receipt(st, session, width)
    };
    let receipt_rows = lines.len();
    // Only show a live step once it is actually running, or while an edit is streaming
    // with a known target/diffstat — never flash a premature `run …` row before dispatch.
    let current = st.current().filter(|s| {
        live && open
            && session.turn.is_some()
            && (s.outcome == Outcome::Running
                || (s.kind() == StepKind::Edit
                    && (s.preview_target.is_some()
                        || !s.targets.is_empty()
                        || s.live_diffstat.is_some())))
    });
    let mut image_rows = Vec::new();
    if live || expanded {
        let mut beats = if expanded {
            st.beats(false)
        } else {
            let story = st.storyline(STORYLINE_BEATS);
            if let Some(earlier) = story.earlier {
                lines.push(earlier_line(&earlier.summary, width));
            }
            // Keep the live storyboard focused on actual progress, not transient tool errors
            // (failed patch hunks, missing-file probes, etc.) that the model recovers from.
            story
                .beats
                .into_iter()
                .filter(|b| b.ok != Some(false) || b.check)
                .collect()
        };
        // If the live step will fold into the last completed beat when it finishes (e.g.
        // another read/search during exploration, or another edit), update that beat in place
        // instead of popping out a temporary row below only to yank it back up moments later.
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
        let last = beats.len().saturating_sub(1);
        for (i, beat) in beats.iter().enumerate() {
            if let Some(path) = &beat.image_path {
                let label = path
                    .file_name()
                    .map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned());
                image_rows.push((lines.len(), label, path.clone()));
            }
            let tail = separate_current.is_none() && i == last;
            let live_tail_beat = merged_live && i == last;
            lines.extend(beat_lines(beat, session, tail, live_tail_beat, expanded, width));
        }
        if let Some(step) = separate_current {
            lines.extend(now_lines(st, step, trouble, width));
        }
    }
    let kids = children(st, session, width, now, reduced_motion);
    let base = lines.len();
    let agents = kids.agents.into_iter().map(|(r, id)| (base + r, id)).collect();
    let jobs = kids.jobs.into_iter().map(|(r, id)| (base + r, id)).collect();
    lines.extend(kids.lines);
    Laid {
        lines,
        receipt_rows,
        trouble,
        agents,
        jobs,
        image_rows,
    }
}

/// `  Edited eggs.rs +4 −1 · tested cargo test ✓ · explored 5 files`
fn receipt(st: &Stretch, session: &Session, width: usize) -> Vec<Line<'static>> {
    let name = |id: &str| session.agents.get(id).map(chicken_view::AgentView::chick_title);
    let spans: Vec<Span<'static>> = st
        .receipt(&name)
        .into_iter()
        .map(|bit| Span::styled(bit.text, receipt_color(bit.ink)))
        .collect();
    wrap::wrap(&spans, width.saturating_sub(2).max(4))
        .into_iter()
        .map(|row| {
            let mut line = vec![Span::raw("  ")];
            line.extend(row);
            Line::from(line)
        })
        .collect()
}

fn receipt_color(ink: Ink) -> Color {
    match ink {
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

/// Keep the same sun and clock when the first step arrives.
pub fn header(st: &Stretch, trouble: bool, cx: &Cx) -> Line<'static> {
    let since = cx.session.turn.as_ref().map_or(st.started, |t| t.started);
    live::heading(cx.session, since, cx.now, cx.reduced_motion, trouble)
}

fn earlier_line(summary: &str, width: usize) -> Line<'static> {
    let spans = vec![
        Span::styled("  ┆ ", rule()),
        Span::styled(format!("{:<VERB$}", "earlier"), dim()),
        Span::styled(summary.to_owned(), dim()),
    ];
    Line::from(wrap::truncate(spans, width))
}

fn quoted(pattern: &str) -> String {
    format!("\"{pattern}\"")
}

/// What a beat acted on, with how many more targets were omitted.
/// Live story beats stay intent-level (files, patterns, short check names); unfolded rows
/// (`expanded = true`) show the tidied command for any bash-derived step.
fn beat_what(beat: &Beat, session: &Session, expanded: bool) -> (String, usize) {
    if let Some(agent) = beat.agent.as_ref().and_then(|id| session.agents.get(id)) {
        return (agent.chick_title(), 0);
    }
    if expanded
        && let Some(command) = &beat.command
    {
        return (command.clone(), 0);
    }
    let max = if expanded { usize::MAX } else { ROW_TARGETS };
    // Folded exploration beat can carry both files/dirs (`targets`) and search `patterns`.
    if !beat.patterns.is_empty() {
        let mut parts = Vec::new();
        let mut more = 0usize;
        if !beat.targets.is_empty() {
            // Put files before directory listings when showing a mixed exploration beat.
            let mut ordered: Vec<&String> = beat
                .targets
                .iter()
                .filter(|t| !t.ends_with('/'))
                .collect();
            ordered.extend(beat.targets.iter().filter(|t| t.ends_with('/')));
            let shown: Vec<&str> = ordered.iter().take(max).map(|s| s.as_str()).collect();
            more = ordered.len().saturating_sub(max);
            parts.push(shown.join(", "));
        }
        let max_pats = if beat.targets.is_empty() { max } else { 2 };
        let pats: Vec<String> = beat
            .patterns
            .iter()
            .take(max_pats)
            .map(|p| quoted(p))
            .collect();
        let pat_more = beat.patterns.len().saturating_sub(max_pats);
        let mut pat_text = pats.join(", ");
        if pat_more > 0 {
            pat_text.push_str(&format!(" +{pat_more}"));
        }
        parts.push(pat_text);
        if more > 0 && parts.len() > 1 {
            parts[0].push_str(&format!(" +{more}"));
            more = 0;
        }
        return (parts.join(" · "), more);
    }
    if beat.targets.is_empty() {
        let label = match beat.kind {
            StepKind::Search if beat.count > 1 => format!("{} patterns", beat.count),
            StepKind::Search => "files".into(),
            StepKind::Agent => "a chick".into(),
            StepKind::Edit => "a file".into(),
            _ if beat.verb == "js" => "script".into(),
            _ => "command".into(),
        };
        return (label, 0);
    }
    let shown: Vec<String> = beat
        .targets
        .iter()
        .take(max)
        .map(|t| match beat.kind {
            StepKind::Search => quoted(t),
            StepKind::Agent | StepKind::Message => tuning::chick_name(t),
            _ => t.clone(),
        })
        .collect();
    (shown.join(", "), beat.targets.len().saturating_sub(max))
}

/// Whether an in-progress step belongs to the same folded story beat as `last` and should
/// update that row in place rather than popping out a temporary row below.
fn merges_into_beat(last: &Beat, step: &Step) -> bool {
    if last.background || last.ok != Some(true) {
        return false;
    }
    let is_explore = |k: StepKind| matches!(k, StepKind::Read | StepKind::Search);
    (is_explore(last.kind) && is_explore(step.kind()))
        || (last.kind == StepKind::Edit && step.kind() == StepKind::Edit)
}

/// Fold an active step's targets/patterns/live diffstat into the tail beat in place so the
/// row evolves smoothly in present tense (`exploring` / `editing`) without vertical jumping.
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
        beat.verb = "editing".to_owned();
        if let Some((a, d)) = step.live_diffstat.or(step.diffstat) {
            let (pa, pd) = beat.diffstat.unwrap_or((0, 0));
            beat.diffstat = Some((pa + a, pd + d));
        }
    } else {
        let has_files = beat.targets.iter().any(|t| !t.ends_with('/'));
        let has_dirs = beat.targets.iter().any(|t| t.ends_with('/'));
        let has_patterns = !beat.patterns.is_empty();
        beat.verb = if has_files && !has_dirs && !has_patterns && beat.kind == StepKind::Read && kind == StepKind::Read {
            "reading".to_owned()
        } else if !has_files && !has_dirs && beat.kind == StepKind::Search && kind == StepKind::Search {
            "searching".to_owned()
        } else {
            "exploring".to_owned()
        };
        beat.no_match = false;
    }
}

/// One storyline row: rail, verb, what, outcome. A failure adds its first error line below;
/// unfolded, long commands wrap and messages and programs say what they did.
fn beat_lines(
    beat: &Beat,
    session: &Session,
    is_tail: bool,
    is_live: bool,
    expanded: bool,
    width: usize,
) -> Vec<Line<'static>> {
    let bad = expanded && beat.ok == Some(false);
    let (what, more) = beat_what(beat, session, expanded);
    let color = match beat.kind {
        _ if is_live => ink(),
        _ if bad => ink(),
        StepKind::Edit => ink(),
        StepKind::Agent | StepKind::Message => chip(),
        StepKind::Run | StepKind::Mcp => settled(),
        _ => muted(),
    };
    let mut end = Vec::new();
    if more > 0 {
        end.push(Span::styled(format!(" +{more}"), dim()));
    }
    if let Some((add, del)) = beat.diffstat {
        end.push(Span::styled(format!("  +{add}"), green()));
        if del > 0 {
            end.push(Span::styled(format!(" −{del}"), failed()));
        }
    }
    if beat.no_match {
        end.push(Span::styled("  no matches", dim()));
    }
    match beat.ok {
        Some(true) if beat.check => {
            end.push(Span::styled("  ✓", green()));
        }
        Some(false) if expanded => {
            let reason = beat.reason.as_deref().unwrap_or("failed");
            let times = if beat.failed_count > 1 {
                format!(" ×{}", beat.failed_count)
            } else {
                String::new()
            };
            end.push(Span::styled(format!("  {FAILED_GLYPH} {reason}{times}"), failed()));
        }
        _ => {}
    }
    if beat.background {
        end.push(Span::styled(format!("  {}", tuning::BACKGROUND_NOTE), dim()));
    }
    if beat.image_path.is_some() {
        end.push(Span::styled("  view", dim()));
    }

    // The outcome always fits: a long command gives way to it, or wraps when unfolded.
    let room = width.saturating_sub(RAIL + VERB).max(8);
    let end_width = wrap::width(&end);
    let mut rows: Vec<Vec<Span<'static>>> = if expanded {
        let mut rows = wrap::wrap(&[Span::styled(what, color)], room);
        if rows.len() > COMMAND_ROWS {
            rows.truncate(COMMAND_ROWS);
            rows[COMMAND_ROWS - 1].push(Span::styled("…", dim()));
        }
        rows
    } else {
        let what = vec![Span::styled(what, color)];
        vec![wrap::truncate(what, room.saturating_sub(end_width).max(8))]
    };
    match rows.last_mut() {
        Some(row) if wrap::width(row) + end_width <= room => row.extend(end),
        _ => rows.push(wrap::truncate(end, room)),
    }
    let quiet = Style::new().fg(dim()).add_modifier(Modifier::ITALIC);
    if expanded && let Some(hint) = &beat.error_hint {
        rows.push(wrap::truncate(vec![Span::styled(hint.clone(), quiet)], room));
    }
    if expanded {
        for note in &beat.notes {
            rows.push(wrap::truncate(vec![Span::styled(note.clone(), quiet)], room));
        }
    }

    let rail_color = if is_live {
        accent()
    } else if bad {
        failed()
    } else {
        rule()
    };
    let verb_color = if is_live { accent() } else { dim() };
    rows.into_iter()
        .enumerate()
        .map(|(i, row)| {
            let (rail, verb) = match (i, is_tail) {
                (0, true) => ("  └ ", beat.verb.as_str()),
                (0, false) => ("  │ ", beat.verb.as_str()),
                (_, true) => ("    ", ""),
                (_, false) => ("  │ ", ""),
            };
            let mut line = vec![
                Span::styled(rail, if i == 0 { rail_color } else { rule() }),
                Span::styled(format!("{verb:<VERB$}"), verb_color),
            ];
            line.extend(row);
            Line::from(wrap::truncate(line, width))
        })
        .collect()
}

/// The bottom live row (`└`) of an open stretch: always one calm line (no temporary
/// stdout tail popups that abruptly collapse when a command finishes).
fn now_lines(st: &Stretch, step: &Step, trouble: bool, width: usize) -> Vec<Line<'static>> {
    let mut spans = vec![Span::styled("  └ ", accent())];
    let running = step.outcome == Outcome::Running;
    let verb = if step.kind() == StepKind::Edit {
        "editing"
    } else if step.is_test_check() {
        "testing"
    } else if step.is_check() {
        "checking"
    } else {
        tuning::doing(step.kind())
    };
    spans.push(Span::styled(format!("{verb:<VERB$}"), accent()));
    let path_map = st.path_map();
    let shown_targets = step.display_targets(&path_map);
    let what = if matches!(step.kind(), StepKind::Read | StepKind::Edit) {
        shown_targets.last().filter(|t| !t.is_empty()).cloned()
    } else {
        step.whats().last().filter(|t| !t.is_empty()).cloned()
    }
    .or_else(|| step.preview_target.clone());
    match what {
        Some(t) => {
            let t = match step.kind() {
                StepKind::Agent | StepKind::Message => tuning::chick_name(&t),
                StepKind::Search => quoted(&t),
                _ => t,
            };
            spans.push(Span::styled(t, ink()));
        }
        None => spans.push(Span::styled("…", muted())),
    }
    if running {
        let others = st.steps.iter().filter(|s| s.outcome == Outcome::Running).count() - 1;
        if others > 0 {
            spans.push(Span::styled(format!(" +{others}"), dim()));
        }
    } else if let Some((add, del)) = step.live_diffstat {
        // Edits and heredocs: watch the line counts climb.
        if add > 0 {
            spans.push(Span::styled(format!("  +{add}"), green()));
        }
        if del > 0 {
            let gap = if add > 0 { " " } else { "  " };
            spans.push(Span::styled(format!("{gap}−{del}"), failed()));
        }
    }
    if trouble {
        spans.push(Span::styled("   ↵ steer · esc stop", dim()));
    }
    vec![Line::from(wrap::truncate(spans, width))]
}

struct Children {
    lines: Vec<Line<'static>>,
    agents: Vec<(usize, String)>,
    jobs: Vec<(usize, String)>,
}

/// Background jobs started in this stretch, one compact line each.
/// Subagents live in the persistent dock underneath the prompt instead of inline here.
fn children(
    st: &Stretch,
    session: &Session,
    _width: usize,
    now: Instant,
    _reduced_motion: bool,
) -> Children {
    let mut out = Vec::new();
    let mut job_rows = Vec::new();
    for job in session.jobs.iter().filter(|j| st.jobs.contains(&j.id)) {
        let (_, name) = classify_command(&job.command);
        let name = if name.is_empty() {
            job.command
                .split_whitespace()
                .next()
                .unwrap_or("command")
                .to_owned()
        } else {
            name
        };
        let ms = now.saturating_duration_since(job.since).as_millis() as u64;
        job_rows.push((out.len(), job.id.clone()));
        out.push(Line::from(vec![Span::styled(
            format!("  {} {name}{}", tuning::JOB_GLYPH, took_suffix(ms)),
            dim(),
        )]));
    }
    Children {
        lines: out,
        agents: Vec::new(),
        jobs: job_rows,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(lines: &[Line]) -> Vec<String> {
        lines.iter().map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect()).collect()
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
        st.steps[3].error_hint = Some("error: something went wrong in a long-winded way".into());
        st.ended = Some(now);
        st
    }

    #[test]
    fn the_last_step_keeps_its_row_between_calls() {
        let now = Instant::now();
        let mut session = Session::new();
        session.begin_turn(now);
        let mut st = Stretch::new(now);
        let mut step = Step::new(None, "read", now);
        step.outcome = Outcome::Running;
        step.targets.push("eggs.sh".into());
        st.steps.push(step);
        let rows = |st: &Stretch| text(&layout(st, &session, true, 80, false, false, now, true).lines);
        assert_eq!(rows(&st), ["", "  └ reading   eggs.sh"]);
        st.steps[0].finish(Outcome::Ok, now);
        assert_eq!(rows(&st), ["", "  └ read      eggs.sh"]);
        // A second live read merges in place on the same row instead of popping a row below.
        let mut step2 = Step::new(None, "read", now);
        step2.outcome = Outcome::Running;
        step2.targets.push("report.sh".into());
        st.steps.push(step2);
        assert_eq!(rows(&st), ["", "  └ reading   eggs.sh, report.sh"]);
        st.steps[1].finish(Outcome::Ok, now);
        assert_eq!(rows(&st), ["", "  └ read      eggs.sh, report.sh"]);
        // Drafting a non-edit command never flashes a premature `run …` row.
        let draft_bash = Step::new(None, "bash", now);
        st.steps.push(draft_bash);
        assert_eq!(rows(&st), ["", "  └ read      eggs.sh, report.sh"]);
        // A running command stays a single calm row even while output streams in.
        st.steps[2].outcome = Outcome::Running;
        st.steps[2].targets.push("cargo test".into());
        st.steps[2].live_tail = vec!["line 1".into(), "line 2".into(), "line 3".into()];
        assert_eq!(
            rows(&st),
            ["", "  │ read      eggs.sh, report.sh", "  └ testing   cargo test"]
        );
    }

    #[test]
    fn rows_fit_any_width_and_keep_the_outcome() {
        let now = Instant::now();
        let st = worked(now);
        let session = Session::new();
        for width in [24, 40, 60, 100, 200] {
            for expanded in [false, true] {
                let laid = layout(&st, &session, false, width, expanded, false, now, true);
                for line in &laid.lines {
                    assert!(line.width() <= width, "{width}: {:?}", text(&laid.lines));
                }
                if expanded && width >= 40 {
                    let all = text(&laid.lines).join("\n");
                    assert!(all.contains("✗ exit 101"), "{width}: {all}");
                }
            }
        }
    }

    #[test]
    fn unfolding_spells_out_what_the_receipt_sums_up() {
        let now = Instant::now();
        let st = worked(now);
        let session = Session::new();
        let closed = text(&layout(&st, &session, false, 100, false, false, now, true).lines);
        assert_eq!(
            closed,
            ["  Edited stretch.rs +12 −3 · tested cargo test ✗ exit 101 · explored 1 file, 1 search"]
        );
        let focused = text(&layout(&st, &session, false, 100, false, true, now, true).lines);
        assert!(focused.is_empty(), "focus mode shows zero receipts");
        let open = text(&layout(&st, &session, false, 120, true, false, now, true).lines);
        assert_eq!(open[1], "  │ searched  \"fn layout\"");
        assert!(open[4].starts_with("  └ tested    cargo test -p chicken-view --test session"));
        assert!(open.last().unwrap().trim_start().starts_with("error: something"));
    }
}
