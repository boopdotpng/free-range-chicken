//! Compact inline-style image viewer: opened by Ctrl+O on an image chip or clicking a
//! `read image.png view` step. Anchored cleanly inside the transcript area (never hijacks the
//! whole terminal or hides the composer). Click anywhere or press any key to close.
use super::theme::{dim, ink, muted, rule};
use super::wrap;
use super::{Action, Canvas, Component, Cx, Link, Outcome, Overlay, Placement};
use crate::images::{self, Graphics, Slot};
use crossterm::event::KeyEvent;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Widget};
use std::path::PathBuf;
use unicode_width::UnicodeWidthStr as _;

/// Kitty image id for the expanded view.
pub const EXPANDED_ID: u32 = 0xC41D;

pub struct ExpandedImage {
    pub label: String,
    pub path: PathBuf,
}

impl Component for ExpandedImage {
    fn render(&mut self, area: Rect, canvas: &mut Canvas, cx: &Cx) {
        if area.width < 10 || area.height < 6 {
            return;
        }
        cx.gallery.request(&self.path, None);
        let thumb = cx.gallery.thumb(&self.path);
        let note = match cx.gallery.get(&self.path) {
            Some(Slot::Failed(e)) => format!("can't show image: {e}"),
            _ => "loading…".into(),
        };
        let blank_interior = thumb.is_some() && cx.graphics != Graphics::Halfblocks;
        // Keep the preview comfortably smaller than the terminal so surrounding chat stays visible.
        let max_cols = ((area.width as usize * 75) / 100)
            .clamp(24, 104)
            .min(area.width.saturating_sub(6) as usize) as u16;
        let max_rows = ((area.height as usize * 70) / 100)
            .clamp(10, 24)
            .min(area.height.saturating_sub(4) as usize) as u16;
        let lines = images::framed_with(
            thumb.as_deref(),
            &note,
            max_cols,
            max_rows,
            0,
            blank_interior,
        );
        let img_h = lines.len() as u16;
        let img_w = lines.first().map_or(0, |l| l.width()) as u16;
        let panel_h = (img_h + 3).min(area.height);
        let panel = Rect::new(area.x, area.bottom() - panel_h, area.width, panel_h);
        canvas.overlay_rect = Some(panel);
        Clear.render(panel, canvas.buf);

        Span::styled("─".repeat(panel.width as usize), rule())
            .render(Rect::new(panel.x, panel.y, panel.width, 1), canvas.buf);

        let header_w = panel.width.saturating_sub(4) as usize;
        let title = Line::from(wrap::truncate(
            vec![
                Span::styled(self.label.clone(), ink()),
                Span::styled(format!("  {}", self.path.display()), muted()),
                Span::styled(" · click or esc to close", dim()),
            ],
            header_w,
        ));
        title.render(
            Rect::new(panel.x + 2, panel.y + 1, panel.width.saturating_sub(4), 1),
            canvas.buf,
        );
        if self.label.width() <= header_w {
            canvas.links.push(Link {
                x: panel.x + 2,
                y: panel.y + 1,
                text: self.label.clone(),
                url: format!("file://{}", self.path.display()),
            });
        }

        let img_x = panel.x + 2;
        let img_y = panel.y + 2;
        let avail_img_h = panel.bottom().saturating_sub(img_y);
        for (i, line) in lines.into_iter().take(avail_img_h as usize).enumerate() {
            line.render(
                Rect::new(img_x, img_y + i as u16, img_w.min(panel.width.saturating_sub(4)), 1),
                canvas.buf,
            );
        }
        if thumb.is_some()
            && cx.graphics != Graphics::Halfblocks
            && img_w > 2
            && img_h > 2
            && img_y + img_h <= panel.bottom()
        {
            canvas.placements.push(Placement {
                id: EXPANDED_ID,
                path: self.path.clone(),
                rect: Rect::new(img_x + 1, img_y + 1, img_w - 2, img_h - 2),
            });
        }
    }

    fn key(&mut self, _key: &KeyEvent, _cx: &Cx) -> Outcome {
        Outcome::Act(Action::Back)
    }
}

impl Overlay for ExpandedImage {
    fn fullscreen(&self) -> bool {
        false
    }

    fn click(&mut self, _col: u16, _row: u16) -> Outcome {
        Outcome::Act(Action::Back)
    }
}
