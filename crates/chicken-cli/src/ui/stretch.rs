//! A stretch of tool calls.
//!
//! Live, it renders a compact **vertical condensed storyline**: a header with inline grain pips
//! (carrying a gentle traveling golden highlight) and a single block clock, up to four
//! chronological beats (consecutive reads/searches or repeated failures fold into one row,
//! older beats roll up into `┆ N earlier`), and a single live bottom row (`└`) peeking at the
//! active step. Short completed stretches collapse to a single summary line; longer ones retain
//! their quiet grain-pip trail, and clicking the header or pressing Ctrl+O unfolds every step.
use super::theme::{
    ACCENT, CHIP, DIM, FAILED, GREEN, INK, MUTED, RULE, SETTLED, STRAW, blend, pulse_chick,
};
use super::wrap;
use chicken_view::activity::{StepKind, classify_command};
use chicken_view::format::{took, took_suffix};
use chicken_view::stretch::{Beat, Step};
use chicken_view::tuning::{self, FAILED_GLYPH, STORYLINE_BEATS};
use chicken_view::{AgentStatus, Outcome, Phase, Session, Stretch, Turn};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use std::sync::OnceLock;
use std::time::Instant;

/// Max grain pips shown inline on the live `Working` header before rolling older ones into `…`.
const INLINE_PIPS: usize = 16;
/// Short settled stretches (<= this many steps) collapse to just their summary line.
const SHORT_SETTLED_STEPS: usize = 3;

fn anim_epoch(now: Instant) -> Instant {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    *EPOCH.get_or_init(|| now)
}

pub struct Laid {
    pub lines: Vec<Line<'static>>,
    /// The header dot breathes (a live stretch that isn't in trouble).
    pub breathing: bool,
    /// (row, activity ID) of each `└ Pip · …` line, to open that chick's view.
    pub agents: Vec<(usize, String)>,
    /// (row, job ID) of each `~ <cmd> · …` line, to peek at its log tail.
    pub jobs: Vec<(usize, String)>,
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
    let elapsed = took_suffix(st.elapsed(now).as_millis() as u64);
    let mut lines = Vec::new();
    let dot = if trouble { FAILED } else { MUTED };
    if live {
        let n = st.steps.len();
        let s = if n == 1 { "" } else { "s" };
        let mut header = vec![
            Span::styled("● ", dot),
            Span::styled("Working", Style::new().fg(INK).add_modifier(Modifier::BOLD)),
        ];
        if !st.steps.is_empty() {
            header.push(Span::raw("  "));
            header.extend(inline_pips(st, now, reduced_motion));
        }
        header.push(Span::styled(format!("  {n} step{s}{elapsed}"), MUTED));
        lines.extend(indented(header, width));
    } else {
        let name = |id: &str| session.agents.get(id).map(chicken_view::AgentView::chick_title);
        let header = format!("{}{elapsed}", st.summary_named(&name));
        lines.extend(indented(
            vec![Span::styled("● ", dot), Span::styled(header, SETTLED)],
            width,
        ));
        // Collapse short completed activities completely; keep the trail for longer runs or Ctrl+O.
        if expanded || st.steps.len() > SHORT_SETTLED_STEPS {
            lines.push(strip(st, width));
        }
    }
    if expanded {
        lines.push(legend(width));
        lines.extend(steps(st, width, now));
        // Avoid duplicating the live step already listed in `steps()`; only show `now_line` when
        // between steps (e.g. thinking/waiting).
        if live
            && open
            && st.current().is_none()
            && let Some(turn) = &session.turn
        {
            lines.push(now_line(st, turn, trouble, width, now));
        }
    } else if live {
        let story = st.storyline(STORYLINE_BEATS);
        if let Some(earlier) = story.earlier {
            lines.push(earlier_line(earlier.steps, &earlier.summary, width));
        }
        let has_now = open && session.turn.is_some();
        let last_idx = story.beats.len().saturating_sub(1);
        for (bi, beat) in story.beats.iter().enumerate() {
            let is_tail = !has_now && bi == last_idx;
            lines.extend(beat_lines(beat, session, is_tail, width));
        }
        if has_now
            && let Some(turn) = &session.turn
        {
            lines.push(now_line(st, turn, trouble, width, now));
        }
    }
    let kids = children(st, session, width, now, reduced_motion);
    let base = lines.len();
    let agents = kids.agents.into_iter().map(|(r, id)| (base + r, id)).collect();
    let jobs = kids.jobs.into_iter().map(|(r, id)| (base + r, id)).collect();
    lines.extend(kids.lines);
    Laid {
        lines,
        breathing: live && !trouble,
        agents,
        jobs,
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
        (FAILED_GLYPH, FAILED)
    } else if step.live() {
        ('●', ACCENT)
    } else {
        let kind = step.kind();
        let color = match kind {
            StepKind::Read | StepKind::Search => DIM,
            StepKind::Edit => STRAW,
            StepKind::Agent | StepKind::Message => CHIP,
            StepKind::Run if is_check_command(step) => GREEN,
            StepKind::Run | StepKind::Mcp | StepKind::Wait | StepKind::Other => MUTED,
        };
        (tuning::glyph(kind), color)
    }
}

/// Inline grain pips on the live `Working` header: preserves each completed step's semantic
/// color while sweeping a gentle traveling golden highlight across the most recent pips,
/// followed by a calm pause.
fn inline_pips(st: &Stretch, now: Instant, reduced_motion: bool) -> Vec<Span<'static>> {
    let total = st.steps.len();
    let skip = total.saturating_sub(INLINE_PIPS);
    let mut spans = Vec::new();
    if skip > 0 {
        spans.push(Span::styled("…", DIM));
    }
    let slice = &st.steps[skip..];
    let len = slice.len();
    // Sweep across the last up-to-6 pips over 720ms, then pause 1180ms (1900ms total cycle).
    let wave_pos: Option<f64> = if reduced_motion || st.trouble() || len == 0 {
        None
    } else {
        let ms = now.saturating_duration_since(anim_epoch(now)).as_millis() % 1900;
        if ms < 720 {
            let window = len.min(6) as f64;
            let start = len as f64 - window;
            Some(start + (ms as f64 / 720.0) * window)
        } else {
            None
        }
    };
    for (i, step) in slice.iter().enumerate() {
        let (c, base) = step_pip(step);
        let color = if !step.failed()
            && let Some(pos) = wave_pos
        {
            let dist = (i as f64 - pos).abs();
            if dist < 1.6 {
                let k = 0.5 * (1.0 + (dist / 1.6 * std::f64::consts::PI).cos());
                blend(base, ACCENT, k * 0.65)
            } else {
                base
            }
        } else {
            base
        };
        spans.push(Span::styled(c.to_string(), Style::new().fg(color)));
    }
    spans
}

/// Settled / expanded grain-pip EKG strip for longer stretches.
fn strip(st: &Stretch, width: usize) -> Line<'static> {
    let avail = width.saturating_sub(2).max(2);
    let skip = st.steps.len().saturating_sub(avail);
    let mut spans = vec![Span::raw("  ")];
    if skip > 0 {
        spans.push(Span::styled("…", DIM));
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

/// `  ┆ 24 earlier · read 12, ran 11 (2 failed), edited 1`
fn earlier_line(steps: usize, summary: &str, width: usize) -> Line<'static> {
    let spans = vec![
        Span::styled("  ┆ ", RULE),
        Span::styled(format!("{steps} earlier · {summary}"), DIM),
    ];
    Line::from(wrap::truncate(spans, width))
}

/// One chronological beat row (plus an optional dim italic error hint underneath if failed).
fn beat_lines(beat: &Beat, session: &Session, is_tail: bool, width: usize) -> Vec<Line<'static>> {
    let failed = beat.ok == Some(false);
    let rail = if is_tail { "  └ " } else { "  │ " };
    let rail_color = if failed { FAILED } else { RULE };
    let mut spans = vec![
        Span::styled(rail, rail_color),
        Span::styled(format!("{:<7} ", beat.verb), DIM),
    ];

    let max_targets = 3usize;
    let target_color = if beat.kind == StepKind::Edit || failed {
        INK
    } else if beat.kind == StepKind::Agent || beat.kind == StepKind::Message {
        CHIP
    } else {
        MUTED
    };
    if let Some(aid) = &beat.agent
        && let Some(agent) = session.agents.get(aid)
    {
        spans.push(Span::styled(agent.chick_title(), CHIP));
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
                } else {
                    t.clone()
                }
            })
            .collect();
        spans.push(Span::styled(shown.join(", "), target_color));
        if beat.targets.len() > max_targets {
            spans.push(Span::styled(
                format!(" +{}", beat.targets.len() - max_targets),
                DIM,
            ));
        }
    }

    if let Some((add, del)) = beat.diffstat {
        spans.push(Span::styled(format!("  +{add}"), GREEN));
        if del > 0 {
            spans.push(Span::styled(format!(" −{del}"), FAILED));
        }
    }

    match beat.ok {
        Some(true) if beat.kind == StepKind::Run || beat.verb == "js" => {
            spans.push(Span::styled("  ✓", GREEN));
            if let Some(t) = beat.took_ms.and_then(took) {
                spans.push(Span::styled(format!(" {t}"), DIM));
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
            spans.push(Span::styled(tail, FAILED));
            if let Some(t) = beat.took_ms.and_then(took) {
                spans.push(Span::styled(format!(" · {t}"), DIM));
            }
        }
        _ => {}
    }

    if beat.background {
        spans.push(Span::styled(format!(" {}", tuning::BACKGROUND_NOTE), DIM));
    }

    let mut out = vec![Line::from(wrap::truncate(spans, width))];
    if let Some(hint) = &beat.error_hint {
        let style = Style::new().fg(DIM).add_modifier(Modifier::ITALIC);
        out.push(Line::from(wrap::truncate(
            vec![
                Span::styled("  │ ", RULE),
                Span::raw("        "),
                Span::styled(hint.clone(), style),
            ],
            width,
        )));
    }
    out
}

/// The bottom live row (`└`) of an open stretch: shows the exact active step, peeking at
/// streaming targets while the model writes arguments. The header carries the block's one clock.
fn now_line(st: &Stretch, turn: &Turn, trouble: bool, width: usize, now: Instant) -> Line<'static> {
    let mut spans = vec![Span::styled("  └ ", ACCENT)];
    let live_step = st.current();

    if let Some(step) = live_step {
        match step.outcome {
            Outcome::Running => {
                let verb = tuning::doing(step.kind());
                spans.push(Span::styled(format!("{verb:<7} "), ACCENT));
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
                    spans.push(Span::styled(target, INK));
                }
                let running_others = st
                    .steps
                    .iter()
                    .filter(|s| matches!(s.outcome, Outcome::Running))
                    .count()
                    .saturating_sub(1);
                if running_others > 0 {
                    spans.push(Span::styled(format!(" +{running_others}"), DIM));
                }
            }
            Outcome::Writing => {
                spans.push(Span::styled(format!("{:<7} ", "writing"), ACCENT));
                let kind_noun = match step.kind() {
                    StepKind::Read => "read",
                    StepKind::Search => "search",
                    StepKind::Edit => "edit",
                    StepKind::Run if step.tool == "code" => "js",
                    StepKind::Run => "command",
                    StepKind::Agent => "chick",
                    StepKind::Message => "message",
                    StepKind::Mcp => "mcp",
                    StepKind::Wait | StepKind::Other => "call",
                };
                if let Some(target) = &step.preview_target {
                    let target = if step.kind() == StepKind::Message {
                        tuning::chick_name(target)
                    } else {
                        target.clone()
                    };
                    spans.push(Span::styled(format!("{kind_noun} → {target}"), INK));
                } else {
                    spans.push(Span::styled(kind_noun, MUTED));
                }
            }
            _ => {
                spans.extend(phase_spans(turn, now));
            }
        }
    } else {
        spans.extend(phase_spans(turn, now));
    }

    if trouble {
        spans.push(Span::styled("   ↵ steer · esc stop", DIM));
    }
    Line::from(wrap::truncate(spans, width))
}

/// `writing · 6s`, shared with the inline transcript phase line.
pub fn phase_spans(turn: &Turn, now: Instant) -> Vec<Span<'static>> {
    let label = match turn.shown {
        Phase::Waiting => "waiting",
        Phase::Thinking => "thinking",
        Phase::Writing => "writing",
        Phase::Calling(kind) => tuning::writing(kind),
        Phase::Running(kind) => tuning::doing(kind),
        Phase::Compacting => "compacting",
    };
    let held = took_suffix(now.saturating_duration_since(turn.shown_since).as_millis() as u64);
    vec![Span::styled(label.to_owned(), MUTED), Span::styled(held, DIM)]
}

/// Ctrl+O / unfolded stretch: what the grain pips mean.
fn legend(width: usize) -> Line<'static> {
    let mut spans = vec![Span::raw("  ")];
    for (i, (g, what)) in tuning::GLYPH_LEGEND.iter().enumerate() {
        if i > 0 {
            spans.push(Span::raw("  "));
        }
        let color = match *g {
            '·' => DIM,
            '•' => STRAW,
            '◆' => CHIP,
            c if c == FAILED_GLYPH => FAILED,
            _ => MUTED,
        };
        spans.push(Span::styled(format!("{g} "), color));
        spans.push(Span::styled(*what, DIM));
    }
    Line::from(wrap::truncate(spans, width))
}

/// Ctrl+O / unfolded stretch: every step chronologically with its outcome, diffstat, and time.
fn steps(st: &Stretch, width: usize, now: Instant) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    for step in &st.steps {
        let kind = step.kind();
        let (glyph, color) = if step.failed() {
            (FAILED_GLYPH, FAILED)
        } else {
            let c = match kind {
                StepKind::Read | StepKind::Search => DIM,
                StepKind::Edit => STRAW,
                StepKind::Agent | StepKind::Message => CHIP,
                StepKind::Run if is_check_command(step) => GREEN,
                _ => MUTED,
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
            Outcome::Writing => "writing".to_owned(),
            Outcome::Running => "running".to_owned(),
        };
        let status_color = match &step.outcome {
            Outcome::Ok => GREEN,
            Outcome::Failed(_) => FAILED,
            _ => ACCENT,
        };
        let ms = match step.job_ended {
            Some((_, ms)) => ms,
            None => step.duration(now).as_millis() as u64,
        };
        let mut row = vec![
            Span::styled(format!("  {glyph} "), color),
            Span::styled(target, if step.failed() { FAILED } else { MUTED }),
        ];
        if let Some((add, del)) = step.diffstat {
            row.push(Span::styled(format!("  +{add}"), GREEN));
            if del > 0 {
                row.push(Span::styled(format!(" −{del}"), FAILED));
            }
        }
        row.push(Span::styled(format!("  {status}"), status_color));
        // Only show per-step duration on settled steps; the header carries the live block clock.
        if !step.live() {
            let suffix = took_suffix(ms);
            if !suffix.is_empty() {
                row.push(Span::styled(suffix, DIM));
            }
        }
        if step.job.is_some() {
            row.push(Span::styled(format!(" {}", tuning::BACKGROUND_NOTE), DIM));
        }
        out.push(Line::from(wrap::truncate(row, width)));
        for d in &step.details {
            let style = Style::new().fg(DIM).add_modifier(Modifier::ITALIC);
            out.push(Line::from(wrap::truncate(
                vec![Span::styled(format!("      {d}"), style)],
                width,
            )));
        }
    }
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
            (FAILED, FAILED)
        } else {
            (CHIP, MUTED)
        };
        rows.push((out.len(), id.clone()));
        // Running background chicks inherit a breathing heartbeat even after the parent settles.
        let lead = if matches!(status, AgentStatus::Running) {
            Span::styled("  ◆ ", chick_dot)
        } else if st.live() {
            Span::styled("  ◆ ", CHIP)
        } else {
            Span::styled("  └ ", RULE)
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
            DIM,
        )]));
    }
    Children {
        lines: out,
        agents: rows,
        jobs: job_rows,
    }
}
