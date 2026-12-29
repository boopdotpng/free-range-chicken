//! One visual beat, whether the turn is on its own or heading a stretch. The clock starts
//! at submit, not on a token or tool transition. Only the marker and label catch the light.
use super::theme::{accent, dim, honey, sunlight, blend};
use chicken_view::format::{took, took_suffix};
use chicken_view::{Phase, Turn, tuning};
use ratatui::style::Stylize;
use ratatui::text::{Line, Span};
use std::time::{Duration, Instant};

/// Say what a wait is for once it lasts this long.
const LONG_WAIT: Duration = Duration::from_secs(4);

pub fn heading(label: &str, age: Duration, reduced: bool) -> Vec<Span<'static>> {
    if reduced {
        return vec![
            Span::styled("✦ ", accent()),
            Span::styled(label.to_owned(), accent()).bold(),
        ];
    }
    let cycle = tuning::SPINNER_FRAME.as_millis() * tuning::SPINNER.len() as u128;
    let phase = (age.as_millis() % cycle) as f64 / cycle as f64;
    let warmth = 0.5 - 0.5 * (phase * std::f64::consts::TAU).cos();
    let sun = blend(honey(), sunlight(), warmth);
    let mut spans = vec![Span::styled(format!("{} ", tuning::spinner(age)), sun)];

    // One soft, right-to-left glint every other breath. The text stays legible at rest.
    let sweep = (age.as_millis() % (2 * cycle)) as f64 / cycle as f64;
    let base = blend(honey(), accent(), 0.45);
    if sweep >= 1.0 {
        spans.push(Span::styled(label.to_owned(), base).bold());
    } else {
        let center = (label.chars().count() as f64 + 4.0) * (1.0 - sweep) - 2.5;
        for (i, ch) in label.chars().enumerate() {
            let distance = ((i as f64 - center) / 2.5).clamp(-1.0, 1.0);
            let light = 0.5 + 0.5 * (distance * std::f64::consts::PI).cos();
            spans.push(Span::styled(ch.to_string(), blend(base, sunlight(), light)).bold());
        }
    }
    spans
}

/// What the model is doing between steps, said plainly beside the turn's playful verb.
pub fn phase(turn: &Turn) -> &'static str {
    match turn.shown {
        Phase::Thinking => "thinking",
        Phase::Writing => "writing",
        Phase::Compacting => "compacting",
        Phase::Waiting | Phase::Running(_) | Phase::Calling(_) => "waiting for the model",
    }
}

/// ` 34s` since `since`, or nothing in the first second.
pub fn clock(since: Instant, now: Instant) -> Span<'static> {
    let ms = now.saturating_duration_since(since).as_millis() as u64;
    Span::styled(took(ms).map(|t| format!(" {t}")).unwrap_or_default(), dim())
}

/// The heading with no stretch under it. Same verb, sun and clock as over a stretch, so the
/// first tool call grows out of this row instead of replacing it.
pub fn inline(turn: &Turn, now: Instant, reduced: bool) -> Line<'static> {
    let mut spans = heading(turn.verb, now.saturating_duration_since(turn.started), reduced);
    spans.push(clock(turn.started, now));
    // The wait before the first token speaks for itself until it gets long.
    let waited = now.saturating_duration_since(turn.shown_since);
    if turn.shown != Phase::Waiting || waited >= LONG_WAIT {
        spans.push(Span::styled(format!("  {}", phase(turn)), dim()));
    }
    Line::from(spans)
}

/// Calm inline heartbeat shown when the model's turn has ended while a background command
/// is still running and will wake it automatically upon completion.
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
    let mut spans = heading(&label, age, reduced);
    spans.push(Span::styled(took_suffix(age.as_millis() as u64), dim()));
    Line::from(spans)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn motion_never_changes_label_width_and_reduced_is_static() {
        let label = "Working…";
        let still = heading(label, Duration::ZERO, true);
        let mut frames = std::collections::HashSet::new();
        for ms in (0..2800).step_by(50) {
            let age = Duration::from_millis(ms);
            let frame = heading(label, age, false);
            assert_eq!(frame[0].width(), 2);
            frames.insert(frame[0].content.to_string());
            assert_eq!(Line::from(frame).width(), 10);
            assert_eq!(heading(label, age, true), still);
        }
        assert!(frames.len() > 1);
    }
}
