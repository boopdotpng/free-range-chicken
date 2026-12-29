//! The living bottom frontier of a turn: pulsing sun, stream-reactive sunlight shimmer,
//! elapsed time, and live streamed token count.
use super::theme::{accent, blend, dim, failed, honey, sunlight};
use super::wrap;
use chicken_view::format::{one_line, tokens, took, took_suffix};
use chicken_view::{Outcome, Session, Stretch, tuning};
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

fn label(session: &Session, open: Option<&Stretch>) -> String {
    if session.is_compacting() {
        return "Compacting…".into();
    }
    // If the model voluntarily supplied a short `description` on a running command, surface it.
    if let Some(step) = open.and_then(Stretch::current)
        && step.outcome == Outcome::Running
        && let Some(desc) = step.description.as_deref()
    {
        let desc = one_line(desc, 48);
        if !desc.is_empty() {
            return desc;
        }
    }
    "Working…".into()
}

/// The single living frontier pinned at the bottom of the transcript for the entire turn:
/// `✦ Working…  18s · ↓ 420 tokens`
pub fn frontier(
    session: &Session,
    open: Option<&Stretch>,
    trouble: bool,
    width: usize,
    now: Instant,
    reduced: bool,
) -> Line<'static> {
    let turn = session.turn.as_ref();
    let since = turn
        .map(|t| t.started)
        .or_else(|| open.map(|s| s.started))
        .unwrap_or(now);
    let age = now.saturating_duration_since(since);
    let streaming = turn.is_some_and(|t| t.streaming(now));
    let text = label(session, open);
    let base = if trouble {
        failed()
    } else if reduced {
        accent()
    } else {
        honey()
    };

    let mut spans = vec![sun(age, reduced, trouble), Span::raw(" ")];
    spans.extend(shimmer(&text, age, base, streaming, reduced));

    let mut meta: Vec<String> = Vec::new();
    if let Some(t) = took(age.as_millis() as u64) {
        meta.push(t);
    }
    let toks = turn.map_or(0, |t| t.streamed_tokens());
    if toks >= 10 {
        meta.push(format!("↓ {} tokens", tokens(toks)));
    }
    if trouble {
        meta.push("↵ steer · esc stop".into());
    }
    if !meta.is_empty() {
        spans.push(Span::styled(format!("  {}", meta.join(" · ")), dim()));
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
    spans.extend(shimmer(
        &label,
        age,
        if reduced { accent() } else { honey() },
        false,
        reduced,
    ));
    let suffix = took_suffix(age.as_millis() as u64);
    if !suffix.is_empty() {
        spans.push(Span::styled(suffix, dim()));
    }
    Line::from(spans)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chicken_view::stretch::Step;

    #[test]
    fn frontier_shows_working_timer_tokens_and_compaction() {
        let mut session = Session::new();
        let start = Instant::now();
        session.begin_turn(start);
        assert_eq!(
            frontier(&session, None, false, 80, start, true).to_string(),
            "✦ Working…"
        );
        session.apply_at(
            &chicken_core::types::AgentEvent::ToolInputDelta {
                call_id: "c1".into(),
                delta: "x".repeat(400),
            },
            start,
        );
        let now = start + Duration::from_secs(18);
        assert_eq!(
            frontier(&session, None, false, 80, now, true).to_string(),
            "✦ Working…  18s · ↓ 100 tokens"
        );
        session.apply_at(
            &chicken_core::types::AgentEvent::CompactionStarted { background: true },
            now,
        );
        assert_eq!(
            frontier(&session, None, false, 80, now, true).to_string(),
            "✦ Working…  18s · ↓ 100 tokens"
        );
        session.apply_at(
            &chicken_core::types::AgentEvent::CompactionStarted { background: false },
            now,
        );
        assert_eq!(
            frontier(&session, None, false, 80, now, true).to_string(),
            "✦ Compacting…  18s · ↓ 100 tokens"
        );
    }

    #[test]
    fn frontier_uses_optional_description_and_shimmers() {
        let mut session = Session::new();
        let start = Instant::now();
        session.begin_turn(start);
        let mut st = Stretch::new(start);
        let mut step = Step::new(Some("c1".into()), "bash", start);
        step.outcome = Outcome::Running;
        step.description = Some("Run workspace tests".into());
        st.steps.push(step);
        let now = start + Duration::from_secs(5);
        assert_eq!(
            frontier(&session, Some(&st), false, 80, now, true).to_string(),
            "✦ Run workspace tests  5s"
        );
        let trouble = frontier(&session, Some(&st), true, 80, now, true);
        assert!(trouble.to_string().contains("↵ steer · esc stop"));
        assert_eq!(trouble.spans[0].style.fg, Some(failed()));

        let anim = shimmer("Working…", Duration::from_millis(500), honey(), true, false);
        assert_eq!(anim.len(), "Working…".chars().count());
    }
}
