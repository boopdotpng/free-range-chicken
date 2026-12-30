//! Frame layout and rendering for [`App`].
use super::{App, Focused};
use crate::term;
use crate::ui::queue::QueueLines;
use crate::ui::stash::StashLine;
use crate::ui::{Canvas, Component};
use anyhow::Result;
use chicken_view::draft::Chip;
use ratatui::layout::Rect;
use std::time::Instant;

impl App {
    pub(super) fn draw(&mut self) -> Result<()> {
        if !self.dirty {
            return Ok(());
        }
        self.dirty = false;
        let now = Instant::now();
        self.last_draw = now;
        let model = self.handle.model();
        let quit_armed = self
            .quit_until
            .and_then(|(k, t)| (now < t).then_some(k));
        let bg_count = self.background_task_count();
        if self.quit_confirm && bg_count == 0 {
            self.quit_confirm = false;
        }
        let quit_confirm = self.quit_confirm.then_some(bg_count);
        if self.toast.as_ref().is_some_and(|(_, until)| now >= *until) {
            self.toast = None;
        }
        let toast = self.toast.as_ref().map(|(msg, _)| msg.clone());
        let selection = self.selection;
        let mut selected_text = String::new();
        let recording = self.voice.view();
        let Focused {
            mut cx, term, dock, overlay, question, transcript, composer, menu, status, footer, preview,
        } = self.components(now, &model);
        cx.quit_armed = quit_armed;
        cx.quit_confirm = quit_confirm;
        cx.toast = toast.as_deref();
        let near = composer.model.draft.chip_near_cursor().and_then(|i| composer.model.chips.get(i));
        (preview.path, preview.audio) = match near {
            Some(Chip::Image(img)) => (Some(img.src.clone()), None),
            Some(Chip::Audio(a)) => (None, Some(a.clone())),
            _ => (None, None),
        };
        composer.recording = recording;
        menu.draft.clone_from(&composer.model.draft.text);
        let mut bottom_row = None;
        let mut footer_cols = None;
        let mut stash_row = None;
        let mut overlay_rect = None;
        term.draw(cx.gallery, |area, canvas: &mut Canvas| {
            cx.screen_height = area.height;
            let mut queue = QueueLines;
            let mut stash_line = StashLine::default();
            // Above composer: queued steers, stashed prompt indicator, and `/` menu (0 rows when inactive).
            // While an `ask` question is active, it cleanly takes the composer's slot.
            // Below composer/question: status/footer bar, then the persistent subagent dock.
            let bottom: &mut [&mut dyn Component] = if let Some(q) = question {
                &mut [q, status, dock]
            } else {
                &mut [&mut queue, &mut stash_line, menu, composer, status, dock]
            };
            let status_idx = bottom.len() - 2;
            let heights: Vec<u16> = bottom.iter_mut().map(|c| c.height(area.width, &cx)).collect();
            let used = heights.iter().sum::<u16>().min(area.height);
            let main = Rect::new(area.x, area.y, area.width, area.height - used);
            let mut header = crate::ui::agents::AgentHeader;
            let head = header.height(area.width, &cx).min(main.height);
            header.render(Rect::new(main.x, main.y, main.width, head), canvas, &cx);
            let below = Rect::new(main.x, main.y + head, main.width, main.height - head);
            transcript.render(below, canvas, &cx);
            // Update `scrolled` after `transcript.render` clamps `scroll` to `max_scroll`
            // so collapsing details never leaves `↑ Scrolled` stuck on the bottom bar.
            cx.scrolled = transcript.scroll > 0;
            let mut y = main.bottom();
            for (idx, (c, h)) in bottom.iter_mut().zip(&heights).enumerate() {
                let h = (*h).min(area.bottom() - y);
                if idx == status_idx && h > 0 {
                    bottom_row = Some(y);
                    // Reserve the badge before laying out status, even on a narrow terminal.
                    footer.render(Rect::new(area.x, y, area.width, 1), canvas, &cx);
                    footer_cols = footer.hit_cols;
                    let width = footer_cols.map_or(area.width, |(x, _)| x - area.x);
                    c.render(Rect::new(area.x, y, width, h), canvas, &cx);
                } else {
                    c.render(Rect::new(area.x, y, area.width, h), canvas, &cx);
                }
                y += h;
            }
            stash_row = stash_line.row;
            preview.render(Rect::new(area.x, area.y, area.width, main.bottom()), canvas, &cx);
            if let Some(o) = overlay {
                let rect = if o.fullscreen() { area } else { main };
                // Overlays cover the transcript, so clear inline placements and OSC 8 links underneath them.
                canvas.placements.clear();
                canvas.links.clear();
                canvas.cursor = None;
                o.render(rect, canvas, &cx);
                overlay_rect = canvas.overlay_rect;
            }
            if let Some(sel) = selection
                && sel.anchor != sel.focus
            {
                let style = ratatui::style::Style::new().bg(crate::ui::theme::select_bg());
                for row in term::selection_rows(area, sel.anchor, sel.focus) {
                    canvas.buf.set_style(row, style);
                }
                selected_text = term::extract_selection_from_buffer(canvas.buf, sel.anchor, sel.focus);
            }
        })?;
        self.screen_height = cx.screen_height;
        self.selected_text = selected_text;
        self.bottom_row = bottom_row;
        self.footer_cols = footer_cols;
        self.stash_row = stash_row;
        self.overlay_rect = overlay_rect;
        self.sync_terminal_chrome();
        Ok(())
    }
}
