//! A stretch of tool calls, told quietly so the model's own words stand out.
//!
//! Live: one heading with the turn's clock, then a short storyline (`│`), folded so a long
//! silent run stays compact, and a last row (`└`) for what is happening this moment.
//! Settled: a one-line receipt that names what changed and how it ended. Clicking the receipt
//! or pressing Ctrl+O lists every step in the same three columns: rail, verb, what.
use super::theme::{accent, blend, chip, dim, failed, green, ink, muted, pulse_chick, rule, settled, sunlight};
use super::{Cx, live, wrap};
use chicken_view::activity::{StepKind, classify_command};
use chicken_view::format::{took, took_suffix};
use chicken_view::stretch::{Beat, Step};
use chicken_view::tuning::{self, FAILED_GLYPH, STORYLINE_BEATS};
use chicken_view::{AgentStatus, Ink, Outcome, Session, Stretch, Turn};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use std::sync::OnceLock;
use std::time::Instant;

/// Columns of the rail and of the verb after it; everything else lines up behind them.
const RAIL: usize = 4;
const VERB: usize = 10;
/// Names listed on one storyline row before `+N`.
const ROW_TARGETS: usize = 3;
/// Rows a full command may take when unfolded.
const COMMAND_ROWS: usize = 6;

fn anim_epoch(now: Instant) -> Instant {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    *EPOCH.get_or_init(|| now)
}

pub struct Laid {
    pub lines: Vec<Line<'static>>,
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
    now: Instant,
    reduced_motion: bool,
) -> Laid {
    let live = st.live();
    let trouble = live && st.trouble();
    let mut lines = if live {
        // Reserve exactly one row. The transcript paints the heading at draw time so an
        // animation tick never needs to measure the storyline again.
        vec![Line::default()]
    } else {
        receipt(st, session, width, now)
    };
    let turn = session.turn.as_ref().filter(|_| live && open);
    let mut image_rows = Vec::new();
    if live || expanded {
        let beats = if expanded {
            st.beats(false)
        } else {
            let story = st.storyline(STORYLINE_BEATS);
            if let Some(earlier) = story.earlier {
                lines.push(earlier_line(&earlier.summary, width));
            }
            story.beats
        };
        let last = beats.len().saturating_sub(1);
        for (i, beat) in beats.iter().enumerate() {
            if let Some(path) = &beat.image_path {
                let label = path
                    .file_name()
                    .map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned());
                image_rows.push((lines.len(), label, path.clone()));
            }
            let tail = turn.is_none() && i == last;
            lines.extend(beat_lines(beat, session, tail, expanded, width));
        }
        if let Some(turn) = turn {
            lines.extend(now_lines(st, turn, trouble, width));
        }
    }
    let kids = children(st, session, width, now, reduced_motion);
    let base = lines.len();
    let agents = kids.agents.into_iter().map(|(r, id)| (base + r, id)).collect();
    let jobs = kids.jobs.into_iter().map(|(r, id)| (base + r, id)).collect();
    lines.extend(kids.lines);
    Laid {
        lines,
        trouble,
        agents,
        jobs,
        image_rows,
    }
}

/// `  Edited eggs.rs +4 −1 · ran cargo test ✓ 14s · explored 5 files · 48s`
fn receipt(st: &Stretch, session: &Session, width: usize, now: Instant) -> Vec<Line<'static>> {
    let name = |id: &str| session.agents.get(id).map(chicken_view::AgentView::chick_title);
    let mut spans: Vec<Span<'static>> = st
        .receipt(&name)
        .into_iter()
        .map(|bit| Span::styled(bit.text, receipt_color(bit.ink)))
        .collect();
    let elapsed = took_suffix(st.elapsed(now).as_millis() as u64);
    if !elapsed.is_empty() {
        spans.push(Span::styled(elapsed, dim()));
    }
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

/// The live heading: `✷ Foraging… 34s`. One moving thing and one clock, which counts the whole
/// turn and so never jumps back between steps.
pub fn header(st: &Stretch, trouble: bool, cx: &Cx) -> Line<'static> {
    let turn = cx.session.turn.as_ref();
    let since = turn.map_or(st.started, |t| t.started);
    let mut spans = if trouble {
        vec![
            Span::styled("● ", failed()),
            Span::styled(tuning::TROUBLE_VERB, ink()).bold(),
        ]
    } else {
        let verb = turn.map_or(tuning::turn_verb(0), |t| t.verb);
        live::heading(verb, cx.now.saturating_duration_since(since), cx.reduced_motion)
    };
    spans.push(live::clock(since, cx.now));
    Line::from(spans)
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

/// What a beat acted on, with how many more there were.
fn beat_what(beat: &Beat, session: &Session, expanded: bool) -> (String, usize) {
    if let Some(agent) = beat.agent.as_ref().and_then(|id| session.agents.get(id)) {
        return (agent.chick_title(), 0);
    }
    if beat.kind == StepKind::Run
        && let Some(command) = &beat.command
    {
        return (command.clone(), 0);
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
    let max = if expanded { usize::MAX } else { ROW_TARGETS };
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

/// One storyline row: rail, verb, what, outcome. A failure adds its first error line below;
/// unfolded, long commands wrap and messages and programs say what they did.
fn beat_lines(
    beat: &Beat,
    session: &Session,
    is_tail: bool,
    expanded: bool,
    width: usize,
) -> Vec<Line<'static>> {
    let bad = beat.ok == Some(false);
    let (what, more) = beat_what(beat, session, expanded);
    let color = match beat.kind {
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
        Some(false) => {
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
    if let Some(t) = beat.took_ms.and_then(took) {
        end.push(Span::styled(format!("  {t}"), dim()));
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
    if let Some(hint) = &beat.error_hint {
        rows.push(wrap::truncate(vec![Span::styled(hint.clone(), quiet)], room));
    }
    if expanded {
        for note in &beat.notes {
            rows.push(wrap::truncate(vec![Span::styled(note.clone(), quiet)], room));
        }
    }

    let rail_color = if bad { failed() } else { rule() };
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
                Span::styled(format!("{verb:<VERB$}"), dim()),
            ];
            line.extend(row);
            Line::from(wrap::truncate(line, width))
        })
        .collect()
}

/// The verb while a call's arguments stream in: nothing has run yet, so never "running".
fn drafting(step: &Step) -> &'static str {
    match step.kind() {
        StepKind::Edit => "editing",
        StepKind::Read => "read",
        StepKind::Search => "search",
        StepKind::Run if step.tool == "code" => "js",
        StepKind::Run => "run",
        StepKind::Agent => "chick",
        StepKind::Message => "message",
        StepKind::Mcp => "mcp",
        StepKind::Wait | StepKind::Other => "call",
    }
}

/// The bottom live row (`└`) of an open stretch, plus up to 3 dim rolling output lines while a
/// foreground command runs.
fn now_lines(st: &Stretch, turn: &Turn, trouble: bool, width: usize) -> Vec<Line<'static>> {
    let mut spans = vec![Span::styled("  └ ", accent())];
    let mut tail_lines: Vec<Line<'static>> = Vec::new();
    if let Some(step) = st.current() {
        let running = step.outcome == Outcome::Running;
        let verb = if running { tuning::doing(step.kind()) } else { drafting(step) };
        spans.push(Span::styled(format!("{verb:<VERB$}"), accent()));
        let command = step.command.as_ref().filter(|_| step.kind() == StepKind::Run);
        let what = command
            .or(step.whats().last().filter(|t| !t.is_empty()))
            .or(step.preview_target.as_ref());
        match what {
            Some(t) => {
                let t = match step.kind() {
                    StepKind::Agent | StepKind::Message => tuning::chick_name(t),
                    StepKind::Search => quoted(t),
                    _ => t.clone(),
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
            for line in step.live_tail.iter().take(3) {
                let row = vec![
                    Span::raw(" ".repeat(RAIL + VERB)),
                    Span::styled(line.clone(), dim()),
                ];
                tail_lines.push(Line::from(wrap::truncate(row, width)));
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
    } else {
        spans.push(Span::styled(live::phase(turn), muted()));
    }
    if trouble {
        spans.push(Span::styled("   ↵ steer · esc stop", dim()));
    }
    let mut out = vec![Line::from(wrap::truncate(spans, width))];
    out.extend(tail_lines);
    out
}

struct Children {
    lines: Vec<Line<'static>>,
    agents: Vec<(usize, String)>,
    jobs: Vec<(usize, String)>,
}

/// Subagents (named chicks) and background jobs started in this stretch, one compact line each.
fn children(
    st: &Stretch,
    session: &Session,
    width: usize,
    now: Instant,
    reduced_motion: bool,
) -> Children {
    let mut out = Vec::new();
    let mut rows = Vec::new();
    let mut job_rows = Vec::new();
    let chick_dot = pulse_chick(anim_epoch(now), now, reduced_motion);
    for id in &st.agents {
        let Some(agent) = session.agents.get(id) else {
            continue;
        };
        let status = agent.status();
        let n = agent.steps();
        let mut rest = format!(" · {n} step{}", if n == 1 { "" } else { "s" });
        match (&status, agent.doing()) {
            (AgentStatus::Running, Some(doing)) => rest.push_str(&format!(" · {doing}")),
            (AgentStatus::Failed(e), _) => rest.push_str(&format!(" · failed: {e}")),
            (s, _) => rest.push_str(&format!(" · {}", s.label())),
        }
        if matches!(status, AgentStatus::Running)
            && let Some(turn) = &agent.session.turn
        {
            let ms = now.saturating_duration_since(turn.shown_since).as_millis() as u64;
            rest.push_str(&took_suffix(ms));
        }
        let (name_color, rest_color) = if matches!(status, AgentStatus::Failed(_)) {
            (failed(), failed())
        } else {
            (chip(), muted())
        };
        rows.push((out.len(), id.clone()));
        // Running background chicks inherit a breathing heartbeat even after the parent settles.
        let lead = if matches!(status, AgentStatus::Running) {
            Span::styled("  ◆ ", chick_dot)
        } else {
            Span::styled("  ◆ ", if st.live() { chip() } else { rule() })
        };
        out.push(Line::from(wrap::truncate(
            vec![
                lead,
                Span::styled(agent.chick_title(), name_color),
                Span::styled(rest, rest_color),
            ],
            width,
        )));
    }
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
        agents: rows,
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
    fn rows_fit_any_width_and_keep_the_outcome() {
        let now = Instant::now();
        let st = worked(now);
        let session = Session::new();
        for width in [24, 40, 60, 100, 200] {
            for expanded in [false, true] {
                let laid = layout(&st, &session, false, width, expanded, now, true);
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
        let closed = text(&layout(&st, &session, false, 100, false, now, true).lines);
        assert_eq!(
            closed,
            ["  Edited stretch.rs +12 −3 · ran cargo test ✗ exit 101 · explored 1 file, 1 search"]
        );
        let open = text(&layout(&st, &session, false, 120, true, now, true).lines);
        assert_eq!(open[1], "  │ searched  \"fn layout\"");
        assert!(open[4].starts_with("  └ ran       cargo test -p chicken-view --test session"));
        assert!(open.last().unwrap().trim_start().starts_with("error: something"));
    }
}
