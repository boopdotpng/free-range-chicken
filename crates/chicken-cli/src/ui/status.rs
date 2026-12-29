//! The row directly above the composer's top rule. Shows the exit confirmation prompt when
//! background tasks are active, a brief `Copied` notice after a mouse drag selection, or the
//! scroll-return notice when scrolled up. Right-aligned effort/fast status is drawn on the
//! same row by `Footer`.
use super::theme::{ACCENT, GREEN, MUTED};
use super::{Canvas, Component, Cx};
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;

pub struct StatusLine;

impl Component for StatusLine {
    fn height(&mut self, _width: u16, cx: &Cx) -> u16 {
        // Keep one breathing row off the transcript when neither queue nor jobs sits above us.
        if cx.session.queue.items.is_empty() && cx.session.jobs.is_empty() {
            2
        } else {
            1
        }
    }

    fn render(&mut self, area: Rect, canvas: &mut Canvas, cx: &Cx) {
        if area.height == 0 {
            return;
        }
        let rect = Rect::new(
            area.x + chicken_view::tuning::TRANSCRIPT_MARGIN,
            area.y + area.height - 1,
            area.width
                .saturating_sub(2 * chicken_view::tuning::TRANSCRIPT_MARGIN),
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
        let line = if let Some(msg) = cx.toast {
            Line::styled(msg.to_owned(), GREEN)
        } else if cx.scrolled && cx.mouse {
            Line::styled("↑ Scrolled · click to return", MUTED)
        } else if cx.scrolled {
            Line::styled("↑ Scrolled · Alt+↓ to return", MUTED)
        } else {
            Line::default()
        };
        line.render(rect, canvas.buf);
    }
}
