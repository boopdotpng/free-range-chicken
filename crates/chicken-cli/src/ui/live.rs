//! The living bottom frontier of a turn: pulsing sun, stream-reactive sunlight shimmer,
//! rolling edits and one muted foreground command.
use super::theme::{accent, blend, dim, failed, honey, muted, sunlight};
use super::wrap;
use chicken_view::activity::StepKind;
use chicken_view::{Block, Outcome, Session, Stretch, Voice, tuning};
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
/// Runs calmly throughout a turn and glows brighter while bytes are actively arriving.
pub fn shimmer(
    text: &str,
    age: Duration,
    base: Color,
    streaming: bool,
    reduced: bool,
) -> Vec<Span<'static>> {
    if reduced || text.is_empty() {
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
    let peak = if streaming { 0.95 } else { 0.55 };
    chars
        .into_iter()
        .enumerate()
        .map(|(i, ch)| {
            let d = i as f64 - center;
            let k = (-d * d / 5.5).exp() * peak;
            Span::styled(ch.to_string(), blend(base, hi, k))
        })
        .collect()
}

/// Stay on the oldest running command so parallel calls don't flicker. Time spent
/// streaming arguments doesn't count toward the one-second delay.
fn running_command(open: &Stretch, now: Instant) -> Option<&str> {
    open.steps.iter().find_map(|step| {
        if step.outcome != Outcome::Running
            || step.job.is_some()
            || now.saturating_duration_since(step.run_started?) < Duration::from_secs(1)
        {
            return None;
        }
        step.command
            .as_deref()
            .filter(|s| !s.is_empty() && !s.contains(char::is_control))
    })
}

fn editing(open: &Stretch) -> Option<&str> {
    open.steps
        .iter()
        .rev()
        .filter(|s| s.base == StepKind::Edit && s.live())
        .find_map(|s| s.preview_target.as_ref().or_else(|| s.targets.first()))
        .map(String::as_str)
}

fn live_step_label(open: &Stretch) -> Option<(&'static str, Option<String>)> {
    let step = open.steps.iter().rev().find(|s| s.live())?;
    let target = step
        .targets
        .last()
        .or(step.preview_target.as_ref())
        .filter(|s| !s.is_empty() && !s.contains(char::is_control))
        .cloned();
    let verb = match step.kind() {
        StepKind::Edit => "Editing",
        StepKind::Read => "Reading",
        StepKind::Search => "Searching",
        StepKind::Agent => "Starting agent",
        StepKind::Message => "Messaging",
        StepKind::Wait => "Waiting",
        StepKind::Run | StepKind::Mcp | StepKind::Other => return None,
    };
    let target = match step.kind() {
        StepKind::Search => target.map(|t| format!("\"{t}\"")),
        StepKind::Edit | StepKind::Read => target,
        _ => None,
    };
    Some((verb, target))
}

fn phase_label(phase: chicken_view::Phase) -> Option<&'static str> {
    use chicken_view::Phase;
    match phase {
        Phase::Writing => None,
        Phase::Waiting | Phase::Thinking => Some("Thinking…"),
        Phase::Compacting => Some("Compacting…"),
        Phase::Calling(StepKind::Edit) => Some("Editing…"),
        Phase::Calling(StepKind::Read) => Some("Reading…"),
        Phase::Calling(StepKind::Search) => Some("Searching…"),
        Phase::Calling(StepKind::Agent) => Some("Starting agent…"),
        Phase::Calling(_) | Phase::Running(_) => Some("Working…"),
    }
}

/// Calm, expressive focus-mode frontier: pulsing sun + active or rolling file activity,
/// with a sustained foreground command tucked on the row below.
pub fn frontier(
    session: &Session,
    open: Option<&Stretch>,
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
    let mut head = vec![sun(age, reduced, trouble)];
    let line = |spans| Line::from(wrap::truncate(spans, width));
    let label = |text: &str| {
        shimmer(
            text,
            age,
            if reduced { accent() } else { honey() },
            turn.streaming(now),
            reduced,
        )
    };
    if trouble {
        head.push(Span::styled(" ↵ steer · esc stop", dim()));
    } else if session.is_compacting() {
        head.push(Span::raw(" "));
        head.extend(label("Compacting…"));
    } else if let Some(since) = turn.waiting_since {
        head.push(Span::raw(" "));
        head.extend(label("Waiting on model…"));
        let secs = now.saturating_duration_since(since).as_secs();
        if !reduced && secs > 0 {
            head.push(Span::styled(format!(" {secs}s"), dim()));
        }
    } else if !details
        && !session
            .items
            .last()
            .is_some_and(|item| matches!(item.block, Block::Assistant(_, Voice::Answer)))
    {
        let command = open.and_then(|s| running_command(s, now));
        let active_edit = open
            .and_then(editing)
            .filter(|n| !n.contains(char::is_control))
            .map(|name| ("Editing", Some(name.to_owned())));
        let active = active_edit.or_else(|| open.and_then(live_step_label));
        let rolling_edit = turn
            .edited_summary()
            .filter(|n| !n.contains(char::is_control))
            .map(|names| ("Edited", Some(names.to_owned())));
        let rolling_read = turn
            .last_read()
            .map(|name| ("Read", Some(name.to_owned())));
        let fallback = if command.is_some() {
            Some(("Running command", None))
        } else {
            phase_label(turn.shown).map(|verb| (verb, None))
        };
        if let Some((verb, target)) = active.or(rolling_edit).or(rolling_read).or(fallback) {
            head.push(Span::raw(" "));
            head.extend(label(verb));
            if let Some(target) = target {
                head.push(Span::styled(format!(" {target}"), muted()));
            }
        }
        if let Some(command) = command {
            let sub = vec![
                Span::styled("  ⎿  ", dim()),
                Span::styled(command.to_owned(), muted()),
            ];
            return vec![line(head), line(sub)];
        }
    }
    vec![line(head)]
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
    spans.extend(shimmer(
        &label,
        age,
        if reduced { accent() } else { honey() },
        false,
        reduced,
    ));
    Line::from(spans)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frontier_shows_status_compacting_and_model_waiting_without_a_normal_clock() {
        let mut session = Session::new();
        let start = Instant::now();
        session.begin_turn(start);
        let now = start + Duration::from_secs(18);
        let status = |s: &Session| frontier(s, None, false, 80, now, true)[0].to_string();
        assert_eq!(status(&session), "✦ Thinking…");
        // Waiting on a quiet stream is surfaced explicitly.
        session.apply_at(
            &chicken_core::types::AgentEvent::ModelWaiting { waiting: true },
            now,
        );
        assert_eq!(status(&session), "✦ Waiting on model…");
        session.apply_at(
            &chicken_core::types::AgentEvent::ModelWaiting { waiting: false },
            now,
        );
        // Reads persist across intermediate updates so the sun is never mysteriously blank.
        session.apply_at(
            &chicken_core::types::AgentEvent::ToolActivityStarted {
                activity_id: "r1".into(),
                call_id: None,
                category: chicken_core::types::ActivityCategory::Read,
                label: "Read".into(),
                target: Some("src/main.rs".into()),
                from_code_mode: false,
            },
            start,
        );
        session.apply_at(
            &chicken_core::types::AgentEvent::TextDone {
                phase: Some("commentary".into()),
                full: "Checking main.".into(),
            },
            now,
        );
        assert_eq!(status(&session), "✦ Read main.rs");
        for background in [true, false] {
            session.apply_at(
                &chicken_core::types::AgentEvent::CompactionStarted { background },
                now,
            );
            assert_eq!(
                status(&session),
                if background {
                    "✦ Read main.rs"
                } else {
                    "✦ Compacting…"
                }
            );
        }
        assert_eq!(
            waiting_job("test", start, 0, now, true).to_string(),
            "✦ Waiting on test…"
        );
    }

    #[test]
    fn only_sustained_foreground_commands_get_a_line_below_edits() {
        let mut session = Session::new();
        let start = Instant::now();
        session.begin_turn(start);
        let mut st = Stretch::new(start);
        let mut step = chicken_view::Step::new(None, "bash", start);
        step.command = Some("cargo test -p chicken-view".into());
        step.outcome = Outcome::Running;
        step.run_started = Some(start + Duration::from_secs(4));
        st.steps.push(step);
        let now = start + Duration::from_secs(5);
        let lines = |s: &Stretch, at, w| frontier(&session, Some(s), false, w, at, true);
        assert_eq!(lines(&st, now - Duration::from_millis(1), 80).len(), 1);
        let visible = lines(&st, now, 80);
        assert_eq!(visible.len(), 2);
        assert_eq!(visible[0].to_string(), "✦ Running command");
        assert_eq!(visible[1].to_string(), "  ⎿  cargo test -p chicken-view");
        assert_eq!(visible[1].spans.last().unwrap().style.fg, Some(muted()));
        let mut edit = chicken_view::Step::new(None, "edit", start);
        edit.preview_target = Some("live.rs".into());
        st.steps.push(edit);
        let visible = lines(&st, now, 80);
        assert_eq!(visible[0].to_string(), "✦ Editing live.rs");
        assert_eq!(visible[1].to_string(), "  ⎿  cargo test -p chicken-view");
        assert!(lines(&st, now, 20)[1].to_string().ends_with('…'));
        assert_eq!(
            frontier(&session, Some(&st), true, 80, now, true)[0].to_string(),
            "✦"
        );
        st.steps[0].job = Some("j".into());
        assert_eq!(lines(&st, now, 80).len(), 1);
        st.steps[0].job = None;
        st.steps[0].finish(Outcome::Ok, now);
        assert_eq!(lines(&st, now, 80).len(), 1);
        st.steps[1].finish(Outcome::Failed("not found".into()), now);
        assert_eq!(lines(&st, now, 80)[0].to_string(), "✦ Thinking…");
    }

    #[test]
    fn frontier_shows_trouble_and_shimmers() {
        let mut session = Session::new();
        let start = Instant::now();
        session.begin_turn(start);
        let mut st = Stretch::new(start);
        for _ in 0..tuning::TROUBLE_STREAK {
            let mut step = chicken_view::Step::new(None, "bash", start);
            step.finish(Outcome::Failed("exit 1".into()), start);
            st.steps.push(step);
        }
        let trouble = frontier(&session, Some(&st), false, 80, start, true);
        assert!(trouble[0].to_string().contains("↵ steer · esc stop"));
        assert_eq!(trouble[0].spans[0].style.fg, Some(failed()));
        let anim = shimmer("Editing", Duration::from_millis(500), honey(), true, false);
        assert_eq!(anim.len(), "Editing".chars().count());
    }
}
