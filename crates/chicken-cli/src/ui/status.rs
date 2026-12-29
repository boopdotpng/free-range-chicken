//! The row above the composer, after a blank one that keeps it off the transcript. Shows
//! steady interrupt hints while running, the exit confirmation prompt when background tasks are
//! active, or the scroll-return notice when scrolled up. Live `waiting`/`thinking`/`writing`
//! phase status lives inline in the transcript so it never jumps from composer to top.
use super::theme::{ACCENT, DIM, MUTED};
use super::{Canvas, Component, Cx};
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
            Some(_) if cx.agent.is_none() => Line::from(vec![
                Span::styled("  esc to interrupt", DIM),
                Span::styled(" · ctrl+o details", DIM),
            ]),
            _ => Line::default(),
        };
        line.render(rect, canvas.buf);
    }
}
