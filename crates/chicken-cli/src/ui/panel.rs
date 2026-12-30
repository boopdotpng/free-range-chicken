//! Shared chrome for bottom-anchored overlays. Keep the full outer rect for click dismissal.
use super::Canvas;
use super::theme::{accent, dim, ink, muted, paper, rule};
use super::wrap::truncate;
use ratatui::layout::Rect;
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Widget};
use unicode_width::UnicodeWidthStr as _;

pub(super) const BAR_CELLS: usize = 20;

impl Canvas<'_> {
    pub(super) fn clear_panel(&mut self, area: Rect, height: u16) -> Rect {
        let height = height.min(area.height);
        let panel = Rect::new(area.x, area.bottom() - height, area.width, height);
        self.overlay_rect = Some(panel);
        Clear.render(panel, self.buf);
        panel
    }

    /// Draw the two-row fallback instead if the full panel won't fit.
    pub(super) fn panel_fits(&mut self, area: Rect, w: u16, h: u16, fallback: &str) -> bool {
        if area.width >= w && area.height >= h {
            return true;
        }
        if area.width >= 12 && area.height >= 2 {
            let p = self.clear_panel(area, 2);
            let row = |i| Rect::new(p.x + 1, p.y + i, p.width - 2, 1);
            Line::styled(fallback, accent()).render(row(0), self.buf);
            Line::styled("esc back", dim()).render(row(1), self.buf);
        }
        false
    }

    pub(super) fn panel(&mut self, area: Rect, height: u16, title: &str, detail: &str) -> Rect {
        let p = self.clear_panel(area, height);
        Span::styled("─".repeat(p.width as usize), rule())
            .render(Rect::new(p.x, p.y, p.width, 1), self.buf);
        Line::from(vec![
            Span::styled("─ ", rule()),
            Span::styled(title, accent()).bold(),
            Span::styled(detail, dim()),
        ])
        .render(Rect::new(p.x, p.y, p.width - 2, 1), self.buf);
        p
    }

    /// Right-aligned badge on a panel's top rule, when enough width remains.
    pub(super) fn panel_badge(&mut self, p: Rect, text: &str, color: Color, min_margin: u16) {
        let w = text.width() as u16;
        if p.width > w + min_margin {
            Span::styled(text.to_owned(), color).render(
                Rect::new(p.right().saturating_sub(w + 2), p.y, w, 1),
                self.buf,
            );
        }
    }

    /// Model and thread pickers highlight the entire row, including the margins.
    pub(super) fn choice(&mut self, p: Rect, y: u16, active: bool, spans: Vec<Span<'static>>) {
        let width = p.width - 4;
        let mut line = Line::from(truncate(spans, width as usize));
        if active {
            self.buf
                .set_style(Rect::new(p.x, y, p.width, 1), Style::new().bg(paper()));
            line = line.bg(paper());
        }
        line.render(Rect::new(p.x + 2, y, width, 1), self.buf);
    }
}

pub(super) fn choice_style(active: bool) -> Style {
    if active {
        Style::new().fg(ink()).bold()
    } else {
        muted().into()
    }
}

pub(super) fn meter(ratio: f64, color: Color) -> [Span<'static>; 2] {
    let filled = ((ratio.clamp(0.0, 1.0) * BAR_CELLS as f64).round() as usize).min(BAR_CELLS);
    [
        Span::styled("▰".repeat(filled), color),
        Span::styled("▱".repeat(BAR_CELLS - filled), rule()),
    ]
}

pub(super) fn rows(p: Rect) -> impl Fn(u16) -> Rect {
    move |i| Rect::new(p.x + 2, p.y + i, p.width - 4, 1)
}
