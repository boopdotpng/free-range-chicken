//! `/image N` or Ctrl+O on a chip: one image across the whole screen. Any key closes it.
use super::theme::MUTED;
use super::{Action, Canvas, Component, Cx, Link, Outcome, Overlay, Placement};
use crate::images::{self, Graphics, Slot};
use crossterm::event::KeyEvent;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Widget};
use std::path::PathBuf;

/// Kitty image id for the expanded view.
pub const EXPANDED_ID: u32 = 0xC41D;

pub struct ExpandedImage {
    pub label: String,
    pub path: PathBuf,
}

impl Component for ExpandedImage {
    fn render(&mut self, area: Rect, canvas: &mut Canvas, cx: &Cx) {
        if area.width < 8 || area.height < 6 {
            return;
        }
        Clear.render(area, canvas.buf);
        let title = Line::from(vec![
            Span::raw(format!("{} ", self.label)),
            Span::styled(format!("{} · any key to close", self.path.display()), MUTED),
        ]);
        title.render(Rect::new(area.x + 1, area.y, area.width - 2, 1), canvas.buf);
        canvas.links.push(Link {
            x: area.x + 1,
            y: area.y,
            text: self.label.clone(),
            url: format!("file://{}", self.path.display()),
        });
        cx.gallery.request(&self.path, None);
        let thumb = cx.gallery.thumb(&self.path);
        let note = match cx.gallery.get(&self.path) {
            Some(Slot::Failed(e)) => format!("can't show image: {e}"),
            _ => "loading…".into(),
        };
        let blank_interior = thumb.is_some() && cx.graphics != Graphics::Halfblocks;
        let lines = images::framed_with(
            thumb.as_deref(),
            &note,
            area.width - 4,
            area.height - 4,
            0,
            blank_interior,
        );
        let h = lines.len() as u16;
        let w = lines.first().map_or(0, |l| l.width()) as u16;
        let rect = Rect::new(area.x + (area.width - w) / 2, area.y + 2, w, h);
        for (i, line) in lines.into_iter().enumerate() {
            line.render(Rect::new(rect.x, rect.y + i as u16, w, 1), canvas.buf);
        }
        if thumb.is_some() && cx.graphics != Graphics::Halfblocks && w > 2 && h > 2 {
            canvas.placements.push(Placement {
                id: EXPANDED_ID,
                path: self.path.clone(),
                rect: Rect::new(rect.x + 1, rect.y + 1, w - 2, h - 2),
            });
        }
    }

    fn key(&mut self, _key: &KeyEvent, _cx: &Cx) -> Outcome {
        Outcome::Act(Action::Back)
    }
}

impl Overlay for ExpandedImage {
    fn fullscreen(&self) -> bool {
        true
    }
}
