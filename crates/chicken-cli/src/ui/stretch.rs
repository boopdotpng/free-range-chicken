//! A stretch of tool calls.
//!
//! Live, it renders a compact **vertical condensed storyline**: a header with inline grain pips
//! and a single block clock, up to four chronological beats (consecutive reads/searches
//! or repeated failures fold into one row,
//! older beats roll up into `┆ N earlier`), and a single live bottom row (`└`) peeking at the
//! active step. Completed stretches collapse to a single summary line;
//! clicking the header or pressing Ctrl+O unfolds every step.
use super::theme::{
    accent, chip, dim, failed, green, ink, muted, rule, settled, straw, blend, pulse_chick,
};
use super::{Cx, live, wrap};
use chicken_view::activity::{StepKind, classify_command};
use chicken_view::format::{took, took_suffix};
use chicken_view::stretch::{Beat, Step};
use chicken_view::tuning::{self, FAILED_GLYPH, STORYLINE_BEATS};
use chicken_view::{AgentStatus, Outcome, Session, Stretch, Turn};
use ratatui::style::{Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use std::sync::OnceLock;
use std::time::Instant;

/// Max grain pips shown inline on the live `Working` header before rolling older ones into `…`.
const INLINE_PIPS: usize = 16;

fn anim_epoch(now: Instant) -> Instant {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    *EPOCH.get_or_init(|| now)
}

pub struct Laid {
    pub lines: Vec<Line<'static>>,
    /// Keep the failure signal steady in place of the animated header.
    pub trouble: bool,
    /// (row, activity ID) of each `└ Pip · …` line, to open that chick's view.
    pub agents: Vec<(usize, String)>,
    /// (row, job ID) of each `~ <cmd> · …` line, to peek at its log tail.
    pub jobs: Vec<(usize, String)>,
    /// (row, label, path) of `read` image beats/steps (Option A: click to expand).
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
    let mut lines = Vec::new();
    if live {
        // Reserve exactly one row. The transcript paints the clock, sun and pips at draw
        // time so an animation tick never needs to measure the storyline again.
        lines.push(Line::default());
    } else {
        let elapsed = took_suffix(st.elapsed(now).as_millis() as u64);
        let name = |id: &str| session.agents.get(id).map(chicken_view::AgentView::chick_title);
        let header = format!("{}{elapsed}", st.summary_named(&name));
        lines.extend(indented(
            vec![Span::styled("● ", muted()), Span::styled(header, settled())],
            width,
        ));
        // Settled stretches collapse to their plain-English summary; click or Ctrl+O unfolds
        // the grain-pip trail alongside its legend and per-step breakdown.
        if expanded {
            lines.push(strip(st, width));
        }
    }
    let mut image_rows = Vec::new();
    if expanded {
        lines.push(legend(width));
        let (step_lines, step_imgs) = steps(st, width, now);
        let base = lines.len();
        image_rows.extend(step_imgs.into_iter().map(|(r, l, p)| (base + r, l, p)));
        lines.extend(step_lines);
        // Avoid duplicating the live step already listed in `steps()`; only show `now_line` when
        // between steps (e.g. thinking/waiting).
        if live
            && open
            && st.current().is_none()
            && let Some(turn) = &session.turn
        {
            lines.extend(now_lines(st, turn, trouble, width));
        }
    } else if live {
        let story = st.storyline(STORYLINE_BEATS);
        if let Some(earlier) = story.earlier {
            lines.push(earlier_line(&earlier.summary, width));
        }
        let has_now = open && session.turn.is_some();
        let last_idx = story.beats.len().saturating_sub(1);
        for (bi, beat) in story.beats.iter().enumerate() {
            let is_tail = !has_now && bi == last_idx;
            let row_idx = lines.len();
            if let Some(path) = &beat.image_path {
                let label = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path.display().to_string());
                image_rows.push((row_idx, label, path.clone()));
            }
            lines.extend(beat_lines(beat, session, is_tail, width));
        }
        if has_now
            && let Some(turn) = &session.turn
        {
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

/// Wrap a line with a two-column hanging indent.
fn indented(spans: Vec<Span<'static>>, width: usize) -> Vec<Line<'static>> {
    wrap::wrap(&spans, width.saturating_sub(2).max(4))
        .into_iter()
        .enumerate()
        .map(|(i, row)| {
            let mut out = if i == 0 { vec![] } else { vec![Span::raw("  ")] };
            out.extend(row);
            Line::from(out)
        })
        .collect()
}

/// Semantic glyph & base color for a completed step pip.
fn step_pip(step: &Step) -> (char, ratatui::style::Color) {
    if step.failed() {
        (FAILED_GLYPH, failed())
    } else if step.live() {
        ('●', accent())
    } else {
        let kind = step.kind();
        let color = match kind {
            StepKind::Read | StepKind::Search => dim(),
            StepKind::Edit => straw(),
            StepKind::Agent | StepKind::Message => chip(),
            StepKind::Run if is_check_command(step) => green(),
            StepKind::Run | StepKind::Mcp | StepKind::Wait | StepKind::Other => muted(),
        };
        (tuning::glyph(kind), color)
    }
}

/// Always one row: on small terminals drop old pips before sacrificing the clock or count.
pub fn header(st: &Stretch, trouble: bool, width: usize, cx: &Cx) -> Line<'static> {
    let epoch = cx.session.turn.as_ref().map_or(st.started, |t| t.started);
    let mut spans = if trouble {
        vec![Span::styled("● ", failed()), Span::styled("Working…", ink()).bold()]
    } else {
        live::heading("Working…", cx.now.saturating_duration_since(epoch), cx.reduced_motion)
    };
    let n = st.steps.len();
    let elapsed = took_suffix(st.elapsed(cx.now).as_millis() as u64);
    let count = format!("  {n} step{}", if n == 1 { "" } else { "s" });
    let remaining = width.saturating_sub(wrap::width(&spans) + elapsed.chars().count());
    if count.len() <= remaining {
        spans.push(Span::styled(count, muted()));
    }
    spans.push(Span::styled(elapsed, dim()));
    let slots = width.saturating_sub(wrap::width(&spans) + 2).min(INLINE_PIPS);
    if slots > 0 && n > 0 {
        spans.push(Span::raw("  "));
        if n > slots && slots > 1 {
            spans.push(Span::styled("…", dim()));
        }
        let shown = if n > slots { (slots - 1).max(1) } else { n };
        for step in &st.steps[n - shown..] {
            let (pip, mut color) = step_pip(step);
            // A small reward for real progress, not a second looping animation.
            if !cx.reduced_motion && !trouble && !step.failed()
                && let Some(end) = step.ended
            {
                let age = cx.now.saturating_duration_since(end).as_secs_f64();
                color = blend(color, accent(), 1.0 - age / 0.65);
            }
            spans.push(Span::styled(pip.to_string(), color));
        }
    }
    Line::from(spans)
}

/// Settled / expanded grain-pip EKG strip for longer stretches.
fn strip(st: &Stretch, width: usize) -> Line<'static> {
    let avail = width.saturating_sub(2).max(2);
    let skip = st.steps.len().saturating_sub(avail);
    let mut spans = vec![Span::raw("  ")];
    if skip > 0 {
        spans.push(Span::styled("…", dim()));
    }
    let skip = if skip > 0 { skip + 1 } else { 0 };
    for step in st.steps.iter().skip(skip) {
        let (c, color) = step_pip(step);
        spans.push(Span::styled(c.to_string(), Style::new().fg(color)));
    }
    Line::from(spans)
}

fn is_check_command(step: &Step) -> bool {
    step.targets.iter().any(|t| {
        t.contains("test")
            || t.contains("check")
            || t.contains("clippy")
            || t.contains("pytest")
            || t.contains("build")
    })
}

/// `  ┆ earlier · 12 reads, 11 commands (2 failed), 1 edit`
fn earlier_line(summary: &str, width: usize) -> Line<'static> {
    let spans = vec![
        Span::styled("  ┆ ", rule()),
        Span::styled(format!("earlier · {summary}"), dim()),
    ];
    Line::from(wrap::truncate(spans, width))
}

/// One chronological beat row (plus an optional dim italic error hint underneath if failed).
fn beat_lines(beat: &Beat, session: &Session, is_tail: bool, width: usize) -> Vec<Line<'static>> {
    let is_failed = beat.ok == Some(false);
    let rail = if is_tail { "  └ " } else { "  │ " };
    let rail_color = if is_failed { failed() } else { rule() };
    let mut spans = vec![
        Span::styled(rail, rail_color),
        Span::styled(format!("{:<7} ", beat.verb), dim()),
    ];

    let max_targets = 3usize;
    let target_color = if beat.kind == StepKind::Edit || is_failed {
        ink()
    } else if beat.kind == StepKind::Agent || beat.kind == StepKind::Message {
        chip()
    } else {
        muted()
    };
    if let Some(aid) = &beat.agent
        && let Some(agent) = session.agents.get(aid)
    {
        spans.push(Span::styled(agent.chick_title(), chip()));
    } else if beat.targets.is_empty() {
        let label = match beat.kind {
            StepKind::Search => {
                if beat.count == 1 {
                    "1 pattern".to_owned()
                } else {
                    format!("{} patterns", beat.count)
                }
            }
            StepKind::Agent => "chick".to_owned(),
            _ if beat.verb == "js" => "script".to_owned(),
            _ if beat.count > 1 => format!("{} steps", beat.count),
            _ => "command".to_owned(),
        };
        spans.push(Span::styled(label, target_color));
    } else {
        let shown: Vec<String> = beat
            .targets
            .iter()
            .take(max_targets)
            .map(|t| {
                if beat.kind == StepKind::Agent || beat.kind == StepKind::Message {
                    tuning::chick_name(t)
                } else if beat.kind == StepKind::Read && t == "." {
                    "./".to_owned()
                } else {
                    t.clone()
                }
            })
            .collect();
        spans.push(Span::styled(shown.join(", "), target_color));
        if beat.targets.len() > max_targets {
            spans.push(Span::styled(
                format!(" +{}", beat.targets.len() - max_targets),
                dim(),
            ));
        }
    }

    if let Some((add, del)) = beat.diffstat {
        spans.push(Span::styled(format!("  +{add}"), green()));
        if del > 0 {
            spans.push(Span::styled(format!(" −{del}"), failed()));
        }
    }

    match beat.ok {
        Some(true) if beat.kind == StepKind::Run || beat.verb == "js" => {
            spans.push(Span::styled("  ✓", green()));
            if let Some(t) = beat.took_ms.and_then(took) {
                spans.push(Span::styled(format!(" {t}"), dim()));
            }
        }
        Some(false) => {
            let mut tail = format!("  {FAILED_GLYPH}");
            if let Some(r) = &beat.reason {
                tail.push_str(&format!(" {r}"));
            }
            if beat.failed_count > 1 {
                tail.push_str(&format!(" ×{}", beat.failed_count));
            }
            spans.push(Span::styled(tail, failed()));
            if let Some(t) = beat.took_ms.and_then(took) {
                spans.push(Span::styled(format!(" · {t}"), dim()));
            }
        }
        _ => {}
    }

    if beat.background {
        spans.push(Span::styled(format!(" {}", tuning::BACKGROUND_NOTE), dim()));
    }
    if beat.image_path.is_some() {
        spans.push(Span::styled("  · view", dim()));
    }

    let mut out = vec![Line::from(wrap::truncate(spans, width))];
    if let Some(hint) = &beat.error_hint {
        let style = Style::new().fg(dim()).add_modifier(Modifier::ITALIC);
        out.push(Line::from(wrap::truncate(
            vec![
                Span::styled("  │ ", rule()),
                Span::raw("        "),
                Span::styled(hint.clone(), style),
            ],
            width,
        )));
    }
    out
}

/// The bottom live row (`└`) of an open stretch, plus up to 3 dim rolling stdout/stderr lines
/// while a foreground shell command is running. The header carries the block's one clock.
fn now_lines(st: &Stretch, turn: &Turn, trouble: bool, width: usize) -> Vec<Line<'static>> {
    let mut spans = vec![Span::styled("  └ ", accent())];
    let mut tail_lines: Vec<Line<'static>> = Vec::new();
    let live_step = st.current();

    if let Some(step) = live_step {
        match step.outcome {
            Outcome::Running => {
                let verb = tuning::doing(step.kind());
                spans.push(Span::styled(format!("{verb:<7} "), accent()));
                let target = step
                    .targets
                    .last()
                    .or(step.preview_target.as_ref())
                    .cloned()
                    .unwrap_or_default();
                if !target.is_empty() {
                    let target = if step.kind() == StepKind::Agent || step.kind() == StepKind::Message {
                        tuning::chick_name(&target)
                    } else {
                        target
                    };
                    spans.push(Span::styled(target, ink()));
                }
                let running_others = st
                    .steps
                    .iter()
                    .filter(|s| matches!(s.outcome, Outcome::Running))
                    .count()
                    .saturating_sub(1);
                if running_others > 0 {
                    spans.push(Span::styled(format!(" +{running_others}"), dim()));
                }
                // Show a calm 2–3 line rolling preview of live shell output while executing.
                for line in step.live_tail.iter().take(3) {
                    tail_lines.push(Line::from(wrap::truncate(
                        vec![
                            Span::styled("      ", dim()),
                            Span::styled(line.clone(), dim()),
                        ],
                        width,
                    )));
                }
            }
            Outcome::Writing => {
                // Reserve "writing" for final prose; tool-argument streaming uses the step's verb.
                let verb = match step.kind() {
                    StepKind::Edit => "edit",
                    StepKind::Read => "read",
                    StepKind::Search => "search",
                    StepKind::Run if step.tool == "code" => "js",
                    StepKind::Run => "run",
                    StepKind::Agent => "chick",
                    StepKind::Message => "message",
                    StepKind::Mcp => "mcp",
                    StepKind::Wait | StepKind::Other => "call",
                };
                spans.push(Span::styled(format!("{verb:<7} "), accent()));
                if let Some(target) = &step.preview_target {
                    let shown = if step.kind() == StepKind::Message {
                        tuning::chick_name(target)
                    } else {
                        target.clone()
                    };
                    spans.push(Span::styled(shown, ink()));
                } else if step.kind() == StepKind::Run && step.tool != "code" {
                    spans.push(Span::styled("command…", muted()));
                } else {
                    spans.push(Span::styled("…", muted()));
                }
                // For edits & heredocs, watch real `+N` / `−M` line counts climb live instead
                // of showing noisy raw byte counts.
                if let Some((add, del)) = step.live_diffstat {
                    if add > 0 {
                        spans.push(Span::styled(format!("  +{add}"), green()));
                    }
                    if del > 0 {
                        let sep = if add > 0 { " " } else { "  " };
                        spans.push(Span::styled(format!("{sep}−{del}"), failed()));
                    }
                }
            }
            _ => unreachable!("current step must be live"),
        }
    } else {
        spans.push(Span::styled(live::phase(turn).to_lowercase(), muted()));
    }

    if trouble {
        spans.push(Span::styled("   ↵ steer · esc stop", dim()));
    }
    let mut out = vec![Line::from(wrap::truncate(spans, width))];
    out.extend(tail_lines);
    out
}

/// Ctrl+O / unfolded stretch: what the grain pips mean.
fn legend(width: usize) -> Line<'static> {
    let mut spans = vec![Span::raw("  ")];
    for (i, (g, what)) in tuning::GLYPH_LEGEND.iter().enumerate() {
        if i > 0 {
            spans.push(Span::raw("  "));
        }
        let color = match *g {
            '·' => dim(),
            '•' => straw(),
            '◆' => chip(),
            c if c == FAILED_GLYPH => failed(),
            _ => muted(),
        };
        spans.push(Span::styled(format!("{g} "), color));
        spans.push(Span::styled(*what, dim()));
    }
    Line::from(wrap::truncate(spans, width))
}

/// Ctrl+O / unfolded stretch: every step chronologically with its outcome, diffstat, and time.
fn steps(
    st: &Stretch,
    width: usize,
    now: Instant,
) -> (Vec<Line<'static>>, Vec<(usize, String, std::path::PathBuf)>) {
    let mut out = Vec::new();
    let mut image_rows = Vec::new();
    for step in &st.steps {
        let kind = step.kind();
        let (glyph, color) = if step.failed() {
            (FAILED_GLYPH, failed())
        } else {
            let c = match kind {
                StepKind::Read | StepKind::Search => dim(),
                StepKind::Edit => straw(),
                StepKind::Agent | StepKind::Message => chip(),
                StepKind::Run if is_check_command(step) => green(),
                _ => muted(),
            };
            (tuning::glyph(kind), c)
        };
        let target = if step.targets.is_empty() {
            step.code_hint
                .clone()
                .or_else(|| step.preview_target.clone())
                .unwrap_or_else(|| step.tool.clone())
        } else {
            step.targets
                .iter()
                .map(|t| {
                    if kind == StepKind::Agent || kind == StepKind::Message {
                        tuning::chick_name(t)
                    } else {
                        t.clone()
                    }
                })
                .collect::<Vec<_>>()
                .join(", ")
        };
        let status = match &step.outcome {
            Outcome::Ok => "✓".to_owned(),
            Outcome::Failed(r) => format!("{FAILED_GLYPH} {r}"),
            Outcome::Writing => "drafting".to_owned(),
            Outcome::Running => "running".to_owned(),
        };
        let status_color = match &step.outcome {
            Outcome::Ok => green(),
            Outcome::Failed(_) => failed(),
            _ => accent(),
        };
        let ms = match step.job_ended {
            Some((_, ms)) => ms,
            None => step.duration(now).as_millis() as u64,
        };
        let mut row = vec![
            Span::styled(format!("  {glyph} "), color),
            Span::styled(target, if step.failed() { failed() } else { muted() }),
        ];
        if let Some((add, del)) = step.diffstat {
            row.push(Span::styled(format!("  +{add}"), green()));
            if del > 0 {
                row.push(Span::styled(format!(" −{del}"), failed()));
            }
        }
        row.push(Span::styled(format!("  {status}"), status_color));
        // Only show per-step duration on settled steps; the header carries the live block clock.
        if !step.live() {
            let suffix = took_suffix(ms);
            if !suffix.is_empty() {
                row.push(Span::styled(suffix, dim()));
            }
        }
        if step.job.is_some() {
            row.push(Span::styled(format!(" {}", tuning::BACKGROUND_NOTE), dim()));
        }
        if let Some(path) = &step.image_path {
            let label = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string());
            image_rows.push((out.len(), label, path.clone()));
            row.push(Span::styled("  · view", dim()));
        }
        out.push(Line::from(wrap::truncate(row, width)));
        for d in &step.details {
            let style = Style::new().fg(dim()).add_modifier(Modifier::ITALIC);
            out.push(Line::from(wrap::truncate(
                vec![Span::styled(format!("      {d}"), style)],
                width,
            )));
        }
    }
    (out, image_rows)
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
        } else if st.live() {
            Span::styled("  ◆ ", chip())
        } else {
            Span::styled("  └ ", rule())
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
