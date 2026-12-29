//! Quiet 1-line indicator directly above the composer's top rule when the thread has one or
//! more prompts stashed via `Ctrl+S`. Clicking it or pressing `Ctrl+S` on an empty composer
//! pops the top stash back into the input box.
use super::theme::{dim, muted};
use super::wrap::truncate;
use super::{Canvas, Component, Cx};
use chicken_view::format::one_line;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;

#[derive(Default)]
pub struct StashLine {
    /// Screen row drawn last frame, for click-to-restore hit testing.
    pub row: Option<u16>,
}

impl Component for StashLine {
    fn height(&mut self, _width: u16, cx: &Cx) -> u16 {
        if cx.stash.is_empty() {
            self.row = None;
            return 0;
        }
        // Leave a 1-row gap above only when no queued steers are already creating one.
        if cx.session.queue.items.is_empty() { 2 } else { 1 }
    }

    fn render(&mut self, area: Rect, canvas: &mut Canvas, cx: &Cx) {
        self.row = None;
        let Some(top) = cx.stash.last() else {
            return;
        };
        if area.height == 0 || area.width <= 6 {
            return;
        }
        let y = area.bottom() - 1;
        self.row = Some(y);
        let margin = chicken_view::tuning::TRANSCRIPT_MARGIN;
        let width = area.width.saturating_sub(2 * margin) as usize;
        let count = cx.stash.len();
        let heading = if count > 1 {
            format!("Stashed ({count}): ")
        } else {
            "Stashed: ".to_owned()
        };
        let hint = "  · ctrl+s restore";
        let prefix_w = 2 + heading.len();
        let preview_room = width.saturating_sub(prefix_w + hint.len()).max(8);
        let raw_preview = one_line(&top.text, preview_room);
        let preview = if top.text.trim().lines().count() > 1 && !raw_preview.ends_with('…') {
            let clipped = one_line(&top.text, preview_room.saturating_sub(1).max(1));
            if clipped.ends_with('…') {
                clipped
            } else {
                format!("{clipped}…")
            }
        } else {
            raw_preview
        };
        let spans = vec![
            Span::styled("› ", dim()),
            Span::styled(heading, muted()),
            Span::styled(preview, dim()),
            Span::styled(hint, dim()),
        ];
        Line::from(truncate(spans, width)).render(
            Rect::new(area.x + margin, y, width as u16, 1),
            canvas.buf,
        );
    }
}
