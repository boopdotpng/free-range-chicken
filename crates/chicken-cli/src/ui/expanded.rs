//! Fullscreen image lightbox: opened by clicking any image in the transcript, `/image N`, or
//! Ctrl+O on an image chip. Click anywhere or press any key to close.
use super::theme::{dim, ink, muted};
use super::wrap;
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
        let header_w = area.width.saturating_sub(2) as usize;
        let title = Line::from(wrap::truncate(
            vec![
                Span::styled(self.label.clone(), ink()),
                Span::styled(format!("  {}", self.path.display()), muted()),
                Span::styled(" · click or press any key to close", dim()),
            ],
            header_w,
        ));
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
        let max_cols = area.width.saturating_sub(4);
        let max_rows = area.height.saturating_sub(3);
        let lines = images::framed_with(
            thumb.as_deref(),
            &note,
            max_cols,
            max_rows,
            0,
            blank_interior,
        );
        let h = lines.len() as u16;
        let w = lines.first().map_or(0, |l| l.width()) as u16;
        let top = area.y + 1 + area.height.saturating_sub(1).saturating_sub(h) / 2;
        let rect = Rect::new(area.x + area.width.saturating_sub(w) / 2, top, w, h);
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

    fn click(&mut self, _col: u16, _row: u16) -> Outcome {
        Outcome::Act(Action::Back)
    }
}
