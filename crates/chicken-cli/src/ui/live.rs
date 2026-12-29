//! One sun and one clock, from submit through the last tool. The storyline below names
//! actual work; pauses between steps don't need a label of their own.
use super::theme::{accent, blend, dim, failed, honey, muted, sunlight};
use chicken_view::Session;
use chicken_view::format::{took, took_suffix};
use chicken_view::tuning;
use ratatui::text::{Line, Span};
use std::time::{Duration, Instant};

fn sun(age: Duration, reduced: bool, trouble: bool) -> Span<'static> {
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

pub fn heading(
    session: &Session,
    since: Instant,
    now: Instant,
    reduced: bool,
    trouble: bool,
) -> Line<'static> {
    let age = now.saturating_duration_since(since);
    let mut spans = vec![
        sun(age, reduced, trouble),
        Span::styled(" Working", muted()),
    ];
    if let Some(t) = took(age.as_millis() as u64) {
        spans.push(Span::styled(format!(" {t}"), dim()));
    }
    if session.is_compacting() {
        spans.push(Span::raw("  "));
        spans.push(Span::styled(tuning::COMPACTING, muted()));
    }
    Line::from(spans)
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
        format!(" Waiting on {name} (+{extra})…")
    } else {
        format!(" Waiting on {name}…")
    };
    Line::from(vec![
        sun(age, reduced, false),
        Span::styled(label, accent()),
        Span::styled(took_suffix(age.as_millis() as u64), dim()),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compaction_sits_beside_the_turn_clock() {
        let mut session = Session::new();
        let start = Instant::now();
        session.begin_turn(start);
        let now = start + Duration::from_secs(40);
        // Background compaction stays quiet; blocking foreground compaction labels the clock.
        session.apply_at(
            &chicken_core::types::AgentEvent::CompactionStarted { background: true },
            now,
        );
        assert_eq!(heading(&session, start, now, true, false).to_string(), "✦ Working 40s");
        session.apply_at(
            &chicken_core::types::AgentEvent::CompactionStarted { background: false },
            now,
        );
        assert_eq!(
            heading(&session, start, now, true, false).to_string(),
            "✦ Working 40s  compacting…"
        );
    }

    #[test]
    fn only_the_sun_and_turn_clock_show_between_steps() {
        let session = Session::new();
        let start = Instant::now();
        assert_eq!(heading(&session, start, start, true, false).to_string(), "✦ Working");
        let now = start + Duration::from_secs(18);
        let still = heading(&session, start, now, true, false);
        let trouble = heading(&session, start, now, true, true);
        assert_eq!(still.to_string(), "✦ Working 18s");
        assert_eq!(trouble.to_string(), still.to_string());
        assert_eq!(trouble.spans[0].style.fg, Some(failed()));
        let mut frames = std::collections::HashSet::new();
        for ms in (0..1400).step_by(50) {
            let age = Duration::from_millis(ms);
            let frame = sun(age, false, false);
            assert_eq!(frame.width(), 1);
            frames.insert(frame.content.to_string());
            assert_eq!(sun(age, true, false), still.spans[0]);
        }
        assert!(frames.len() > 1);
    }
}
