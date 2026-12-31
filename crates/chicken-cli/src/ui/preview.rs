//! A thumbnail floating above the composer while the cursor touches an image chip, or a
//! one-line summary for an audio chip.
use super::theme::{chip, rule};
use super::{Canvas, Component, Cx, Placement};
use crate::images::{self, Graphics, Slot};
use chicken_view::draft::AudioChip;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Widget};
use std::path::PathBuf;
use unicode_width::UnicodeWidthStr;

/// Kitty image id for the preview.
pub const PREVIEW_ID: u32 = 0xC41C;

#[derive(Default)]
pub struct ImagePreview {
    /// The chip's image; set by the app from the focused composer before each frame.
    pub path: Option<PathBuf>,
    /// The chip's voice note; set the same way.
    pub audio: Option<AudioChip>,
    /// Cached framed lines so halfblock rendering never repeats on every keystroke/tick.
    cached: Option<(PathBuf, u8, Graphics, Vec<Line<'static>>)>,
}

/// `♪ 0:12 · 584 KB · Ctrl+O play` for an audio chip.
pub fn audio_summary(a: &AudioChip) -> String {
    let size = if a.bytes >= 1024 * 1024 {
        format!("{:.1} MB", a.bytes as f64 / (1024. * 1024.))
    } else {
        format!("{} KB", a.bytes.div_ceil(1024))
    };
    let play = if cfg!(target_os = "macos") {
        " · Ctrl+O play"
    } else {
        ""
    };
    format!("♪ {} · {size}{play}", a.clock())
}

impl Component for ImagePreview {
    /// `area`'s bottom row is where the preview's bottom edge sits.
    fn render(&mut self, area: Rect, canvas: &mut Canvas, cx: &Cx) {
        if let Some(a) = &self.audio {
            let text = audio_summary(a);
            let w = text.width() as u16 + 4;
            if area.height < 1 || w + 2 > area.width {
                return;
            }
            let rect = Rect::new(area.x + area.width - w - 2, area.bottom() - 1, w, 1);
            Clear.render(rect, canvas.buf);
            Line::from(vec![
                Span::styled("│ ", rule()),
                Span::styled(text, Style::new().fg(chip())),
                Span::styled(" │", rule()),
            ])
            .render(rect, canvas.buf);
            return;
        }
        let Some(path) = &self.path else { return };
        cx.gallery.request(path, None);
        let tag = cx.gallery.tag(path);
        let thumb = cx.gallery.thumb(path);
        let hit = self
            .cached
            .as_ref()
            .is_some_and(|(p, t, g, _)| p == path && *t == tag && *g == cx.graphics);
        if !hit {
            let note = match cx.gallery.get(path) {
                Some(Slot::Pasting) => "pasting…",
                Some(Slot::Failed(_)) => "can't preview",
                _ => "loading…",
            };
            // Always render half-block fallback inside the frame; `draw.rs` blanks the interior
            // only for surviving Kitty placements so overlays never expose an empty frame.
            let lines = images::framed(thumb.as_deref(), note, 30, 8, 0);
            self.cached = Some((path.clone(), tag, cx.graphics, lines));
        }
        let lines = &self.cached.as_ref().expect("populated").3;
        let h = lines.len() as u16;
        let w = lines.first().map_or(0, |l| l.width()) as u16;
        if h > area.height || w + 4 > area.width {
            return;
        }
        let rect = Rect::new(
            area.x + area.width - w - 2,
            area.y + area.height - h,
            w,
            h,
        );
        Clear.render(rect, canvas.buf);
        // Drop any transcript image placement behind this floating preview so neither Kitty's
        // z-order/cell-blanking nor iTerm2's cell writes paint over the preview box.
        canvas.placements.retain(|p| !p.rect.intersects(rect));
        for (i, line) in lines.iter().enumerate() {
            line.clone().render(Rect::new(rect.x, rect.y + i as u16, w, 1), canvas.buf);
        }
        if thumb.is_some() && cx.graphics != Graphics::Halfblocks && w > 2 && h > 2 {
            canvas.placements.push(Placement {
                id: PREVIEW_ID,
                path: path.clone(),
                rect: Rect::new(rect.x + 1, rect.y + 1, w - 2, h - 2),
                skip: 0,
                rows: h - 2,
            });
        }
    }
}
