//! The row above the composer, after a blank one that keeps it off the transcript. While a
//! turn runs with no stretch open (waiting for the first token, thinking, writing prose) it
//! says what the model is doing; while a stretch is open, it keeps `esc to interrupt` steadily
//! anchored so the hint never jumps away. When scrolled up, a click (or Alt+Down) returns to
//! the bottom.
use super::stretch::phase_spans;
use super::theme::{ACCENT, DIM, MUTED, pulse};
use super::{Canvas, Component, Cx};
use chicken_view::tuning::{LIVE_PIP, spinner};
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;

pub struct StatusLine;

impl Component for StatusLine {
    fn height(&mut self, _width: u16, _cx: &Cx) -> u16 {
        2
    }

    fn render(&mut self, area: Rect, canvas: &mut Canvas, cx: &Cx) {
        let rect = Rect::new(
            area.x + chicken_view::tuning::TRANSCRIPT_MARGIN,
            area.y + area.height - 1,
            area.width.saturating_sub(2 * chicken_view::tuning::TRANSCRIPT_MARGIN),
            1,
        );
        if let Some(n) = cx.quit_confirm {
            let s = if n == 1 { "" } else { "s" };
            let line = Line::from(vec![
                Span::styled(
                    format!("{n} background task{s} running · kill & exit? "),
                    Style::new().fg(ACCENT).add_modifier(Modifier::BOLD),
                ),
                Span::styled("(y/n)", MUTED),
            ]);
            line.render(rect, canvas.buf);
            return;
        }
        let line = match &cx.session.turn {
            _ if cx.scrolled && cx.mouse => Line::styled("↑ Scrolled · click to return", MUTED),
            _ if cx.scrolled => Line::styled("↑ Scrolled · Alt+↓ to return", MUTED),
            Some(turn) if cx.session.open_stretch().is_none() => {
                let elapsed = cx.now.saturating_duration_since(turn.started);
                let glyph = if cx.reduced_motion { LIVE_PIP } else { spinner(elapsed) };
                let color = pulse(turn.started, cx.now, cx.reduced_motion);
                let mut spans = vec![Span::styled(format!("{glyph} "), color)];
                spans.extend(phase_spans(turn, None, cx.now));
                if cx.agent.is_none() {
                    spans.push(Span::styled(" · esc to interrupt", DIM));
                }
                Line::from(spans)
            }
            Some(_) if cx.agent.is_none() => Line::from(vec![
                Span::styled("  esc to interrupt", DIM),
                Span::styled(" · ctrl+o details", DIM),
            ]),
            _ => Line::default(),
        };
        line.render(rect, canvas.buf);
    }
}
