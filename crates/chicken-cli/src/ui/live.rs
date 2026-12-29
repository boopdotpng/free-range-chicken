//! The living bottom frontier of a turn: pulsing sun, light-swept active phase/verb,
//! live edit diffstat, elapsed clock, and live streamed token counter.
use super::theme::{accent, blend, dim, failed, green, honey, sunlight};
use super::wrap;
use chicken_view::activity::StepKind;
use chicken_view::format::{one_line, tokens, took, took_suffix};
use chicken_view::stretch::Step;
use chicken_view::{Outcome, Phase, Session, Stretch, tuning};
use ratatui::style::Color;
use ratatui::text::{Line, Span};
use std::time::{Duration, Instant};

/// Pulsing 1-cell sun glyph.
pub fn sun(age: Duration, reduced: bool, trouble: bool) -> Span<'static> {
    let glyph = if reduced { '✦' } else { tuning::spinner(age) };
    let color = if trouble {
        failed()
    } else if reduced {
        accent()
    } else {
        let cycle = tuning::SPINNER_FRAME.as_millis() * tuning::SPINNER.len() as u128;
        let phase = (age.as_millis() % cycle) as f64 / cycle as f64;
        let warmth = 0.5 - 0.5 * (phase * std::f64::consts::TAU).cos();
        blend(honey(), sunlight(), warmth)
    };
    Span::styled(glyph.to_string(), color)
}

/// Smooth horizontal sunlight sweep across a label (static in reduced-motion mode).
pub fn shimmer(text: &str, age: Duration, base: Color, reduced: bool) -> Vec<Span<'static>> {
    if reduced || text.is_empty() {
        return vec![Span::styled(text.to_owned(), base)];
    }
    let chars: Vec<char> = text.chars().collect();
    let len = chars.len() as f64;
    // 1.6s sweep + 0.6s calm rest so the shimmer feels warm and organic.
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
            let k = (-d * d / 5.5).exp() * 0.92;
            Span::styled(ch.to_string(), blend(base, hi, k))
        })
        .collect()
}

/// What the bottom frontier names right now, plus any live streaming edit diffstat.
/// When `focus` is false and an active `●` bullet is already visible directly above (running
/// step or streaming edit with a target), keep the frontier verb concise so the target/command
/// is never repeated twice in a row.
fn active_label(
    session: &Session,
    open: Option<&Stretch>,
    focus: bool,
) -> (String, Option<(usize, usize)>) {
    if session.is_compacting() {
        return ("Compacting context…".into(), None);
    }
    if let Some(st) = open
        && let Some(step) = st.current()
    {
        return step_label(st, step, focus);
    }
    match session.turn.as_ref().map(|t| t.shown) {
        Some(Phase::Writing) => ("Responding…".into(), None),
        _ => {
            let steps = open.map_or(0, |s| s.steps.len());
            let verb = tuning::THINKING_VERBS[steps % tuning::THINKING_VERBS.len()];
            (verb.to_owned(), None)
        }
    }
}

fn step_label(st: &Stretch, step: &Step, focus: bool) -> (String, Option<(usize, usize)>) {
    let kind = step.kind();
    let bullet_visible = !focus
        && (step.outcome == Outcome::Running
            || (kind == StepKind::Edit
                && (step.preview_target.is_some()
                    || !step.targets.is_empty()
                    || step.live_diffstat.is_some())));

    if bullet_visible {
        let verb = match kind {
            StepKind::Edit => "Editing…",
            StepKind::Run => "Running…",
            StepKind::Read => "Reading…",
            StepKind::Search => "Searching…",
            StepKind::Agent => "Delegating…",
            StepKind::Message => "Messaging…",
            StepKind::Mcp => "Calling MCP…",
            StepKind::Wait => "Waiting…",
            StepKind::Other if step.tool == "code" => "Running script…",
            StepKind::Other => "Working…",
        };
        return (verb.to_owned(), None);
    }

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

    if step.outcome == Outcome::Running {
        let label = match kind {
            StepKind::Edit => match target {
                Some(t) => format!("Editing {t}"),
                None => "Editing…".into(),
            },
            StepKind::Run => {
                let cmd = step
                    .command
                    .as_deref()
                    .filter(|c| !c.is_empty())
                    .map(|c| one_line(c, 36))
                    .or(target);
                match cmd {
                    Some(c) => format!("Running {c}"),
                    None => "Running…".into(),
                }
            }
            StepKind::Read => match target {
                Some(t) => format!("Reading {t}"),
                None => "Exploring…".into(),
            },
            StepKind::Search => match target {
                Some(t) => format!("Searching \"{t}\""),
                None => "Searching…".into(),
            },
            StepKind::Agent => "Delegating…".into(),
            StepKind::Message => "Messaging…".into(),
            StepKind::Mcp => match target {
                Some(t) => format!("Calling {t}"),
                None => "Calling MCP…".into(),
            },
            StepKind::Wait => "Waiting…".into(),
            StepKind::Other if step.tool == "code" => "Running script…".into(),
            StepKind::Other => "Working…".into(),
        };
        let diff = (kind == StepKind::Edit).then(|| step.live_diffstat.or(step.diffstat)).flatten();
        return (label, diff);
    }

    // Outcome::Writing — streaming tool call arguments before a bullet appears.
    let label = match kind {
        StepKind::Edit => match target {
            Some(t) => format!("Editing {t}"),
            None => "Drafting edit…".into(),
        },
        StepKind::Run => match target {
            Some(t) => format!("Drafting {t}…"),
            None => "Drafting command…".into(),
        },
        StepKind::Read => match target {
            Some(t) => format!("Reading {t}…"),
            None => "Reading…".into(),
        },
        StepKind::Search => "Searching…".into(),
        StepKind::Agent => "Drafting task…".into(),
        StepKind::Message => "Writing message…".into(),
        StepKind::Mcp => match target {
            Some(t) => format!("Calling {t}…"),
            None => "Calling MCP…".into(),
        },
        StepKind::Wait | StepKind::Other if step.tool == "code" => "Drafting script…".into(),
        StepKind::Wait | StepKind::Other => "Preparing…".into(),
    };
    let diff = (kind == StepKind::Edit).then_some(step.live_diffstat).flatten();
    (label, diff)
}

/// The single living frontier pinned at the bottom of the transcript for the entire turn:
/// `✦ Pondering…  (18s · ↓ 420 tokens)` or, in `/focus`, `✦ Editing stretch.rs  +14 −3  (24s)`.
#[allow(clippy::too_many_arguments)]
pub fn frontier(
    session: &Session,
    open: Option<&Stretch>,
    trouble: bool,
    focus: bool,
    width: usize,
    now: Instant,
    reduced: bool,
) -> Line<'static> {
    let since = session
        .turn
        .as_ref()
        .map(|t| t.started)
        .or_else(|| open.map(|s| s.started))
        .unwrap_or(now);
    let age = now.saturating_duration_since(since);
    let (label, diffstat) = active_label(session, open, focus);
    let base = if trouble {
        failed()
    } else if reduced {
        accent()
    } else {
        honey()
    };

    let mut spans = vec![sun(age, reduced, trouble), Span::raw(" ")];
    spans.extend(shimmer(&label, age, base, reduced));

    if let Some((add, del)) = diffstat {
        if add > 0 {
            spans.push(Span::styled(format!("  +{add}"), green()));
        }
        if del > 0 {
            let gap = if add > 0 { " " } else { "  " };
            spans.push(Span::styled(format!("{gap}−{del}"), failed()));
        }
    }

    let mut meta: Vec<String> = Vec::new();
    if let Some(t) = took(age.as_millis() as u64) {
        meta.push(t);
    }
    let toks = session.turn.as_ref().map_or(0, |t| t.streamed_tokens());
    if toks >= 10 {
        meta.push(format!("↓ {} tokens", tokens(toks)));
    }
    if trouble {
        meta.push("↵ steer · esc stop".into());
    }
    if !meta.is_empty() {
        spans.push(Span::styled(format!("  ({})", meta.join(" · ")), dim()));
    }
    Line::from(wrap::truncate(spans, width.max(8)))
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
    let mut spans = vec![sun(age, reduced, false), Span::raw(" ")];
    spans.extend(shimmer(&label, age, if reduced { accent() } else { honey() }, reduced));
    let suffix = took_suffix(age.as_millis() as u64);
    if !suffix.is_empty() {
        spans.push(Span::styled(suffix, dim()));
    }
    Line::from(spans)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frontier_shows_compaction_and_live_tokens() {
        let mut session = Session::new();
        let start = Instant::now();
        session.begin_turn(start);
        session.apply_at(
            &chicken_core::types::AgentEvent::ToolInputDelta {
                call_id: "c1".into(),
                delta: "x".repeat(400),
            },
            start,
        );
        let now = start + Duration::from_secs(18);
        assert_eq!(
            frontier(&session, None, false, false, 80, now, true).to_string(),
            "✦ Thinking…  (18s · ↓ 100 tokens)"
        );
        // Background compaction stays quiet; blocking foreground compaction labels the frontier.
        session.apply_at(
            &chicken_core::types::AgentEvent::CompactionStarted { background: true },
            now,
        );
        assert_eq!(
            frontier(&session, None, false, false, 80, now, true).to_string(),
            "✦ Thinking…  (18s · ↓ 100 tokens)"
        );
        session.apply_at(
            &chicken_core::types::AgentEvent::CompactionStarted { background: false },
            now,
        );
        assert_eq!(
            frontier(&session, None, false, false, 80, now, true).to_string(),
            "✦ Compacting context…  (18s · ↓ 100 tokens)"
        );
    }

    #[test]
    fn frontier_shows_live_edit_and_shimmers() {
        let mut session = Session::new();
        let start = Instant::now();
        session.begin_turn(start);
        let mut st = Stretch::new(start);
        let mut step = Step::new(Some("c1".into()), "edit", start);
        step.preview_target = Some("live.rs".into());
        step.live_diffstat = Some((12, 3));
        st.steps.push(step);
        let now = start + Duration::from_secs(5);
        // Normal mode keeps the frontier concise because `● Edit(live.rs)  +12 −3` sits above it.
        assert_eq!(
            frontier(&session, Some(&st), false, false, 80, now, true).to_string(),
            "✦ Editing…  (5s)"
        );
        // Focus mode hides bullets, so the frontier carries the full target and diffstat.
        assert_eq!(
            frontier(&session, Some(&st), false, true, 80, now, true).to_string(),
            "✦ Editing live.rs  +12 −3  (5s)"
        );
        let trouble = frontier(&session, Some(&st), true, false, 80, now, true);
        assert!(trouble.to_string().contains("↵ steer · esc stop"));
        assert_eq!(trouble.spans[0].style.fg, Some(failed()));

        // Animated shimmer produces per-character spans when reduced motion is off.
        let anim = shimmer("Thinking…", Duration::from_millis(500), honey(), false);
        assert_eq!(anim.len(), "Thinking…".chars().count());
        let mut frames = std::collections::HashSet::new();
        for ms in (0..1400).step_by(50) {
            let age = Duration::from_millis(ms);
            let frame = sun(age, false, false);
            assert_eq!(frame.width(), 1);
            frames.insert(frame.content.to_string());
        }
        assert!(frames.len() > 1);
    }
}
