//! Frame layout and rendering for [`App`].
use super::{App, Focused, ITERM_SCROLL_DEBOUNCE};
use crate::term::{self, ScrollHint};
use crate::ui::queue::QueueLines;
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
        let now = Instant::now();
        if self.frame_due.is_some_and(|due| now < due) {
            return Ok(());
        }
        self.frame_due = None;
        self.dirty = false;
        self.last_draw = now;
        let scrolling = self
            .last_scroll
            .is_some_and(|t| now.saturating_duration_since(t) < ITERM_SCROLL_DEBOUNCE);
        let prev_scroll_view = self.last_scroll_view.clone();
        let active_agent = self.active_agent.clone();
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
            mut cx, term, dock, overlay, question, transcript, composer, menu, stash_line, status, footer, preview,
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
        let mut overlay_rect = None;
        let mut next_scroll_view = None;
        term.draw(cx.gallery, scrolling, |area, canvas: &mut Canvas| {
            cx.screen_height = area.height;
            let mut queue = QueueLines;
            // Above composer: queued steers, stashed prompt indicator, and `/` menu (0 rows when inactive).
            // While an `ask` question is active, it cleanly takes the composer's slot.
            // Below composer/question: status/footer bar, then the persistent subagent dock.
            let bottom: &mut [&mut dyn Component] = if let Some(q) = question {
                stash_line.row = None;
                &mut [q, status, dock]
            } else {
                &mut [&mut queue, stash_line, menu, composer, status, dock]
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
                    let width = footer.hit_cols.map_or(area.width, |(x, _)| x - area.x);
                    c.render(Rect::new(area.x, y, width, h), canvas, &cx);
                } else {
                    c.render(Rect::new(area.x, y, area.width, h), canvas, &cx);
                }
                y += h;
            }
            let has_preview = preview.path.is_some() || preview.audio.is_some();
            preview.render(Rect::new(area.x, area.y, area.width, main.bottom()), canvas, &cx);
            let has_overlay = overlay.is_some();
            if let Some(o) = overlay {
                // Overlays cover the transcript, so clear inline placements and OSC 8 links underneath them.
                canvas.placements.clear();
                canvas.links.clear();
                canvas.cursor = None;
                o.render(main, canvas, &cx);
                overlay_rect = canvas.overlay_rect;
            }
            // Under Kitty, blank hidden RGB halfblock cells ONLY for placements that actually
            // survive to be painted (so opening a bottom overlay keeps halfblocks visible in
            // upper transcript images instead of leaving hollow frames).
            if cx.graphics == crate::images::Graphics::Kitty {
                for p in &canvas.placements {
                    for ry in p.rect.top()..p.rect.bottom() {
                        for rx in p.rect.left()..p.rect.right() {
                            if rx < area.right() && ry < area.bottom() {
                                canvas.buf[(rx, ry)].reset();
                            }
                        }
                    }
                }
            }
            let has_selection = selection.is_some_and(|s| s.anchor != s.focus);
            if let Some(sel) = selection
                && sel.anchor != sel.focus
            {
                let style = ratatui::style::Style::new().bg(crate::ui::theme::select_bg());
                for row in term::selection_rows(area, sel.anchor, sel.focus) {
                    canvas.buf.set_style(row, style);
                }
                selected_text = term::extract_selection_from_buffer(canvas.buf, sel.anchor, sel.focus);
            }
            if !has_overlay && !has_selection && !has_preview
                && let Some((rect, top)) = transcript.last_viewport
            {
                next_scroll_view = Some((active_agent.clone(), rect, top));
                if let Some((prev_agent, prev_rect, prev_top)) = &prev_scroll_view
                    && *prev_agent == active_agent
                    && *prev_rect == rect
                {
                    let delta = (*prev_top as isize - top as isize)
                        .clamp(i32::MIN as isize, i32::MAX as isize) as i32;
                    if delta != 0 {
                        return Some(ScrollHint { rect, delta });
                    }
                }
            }
            None
        })?;
        self.screen_height = cx.screen_height;
        self.selected_text = selected_text;
        self.bottom_row = bottom_row;
        self.overlay_rect = overlay_rect;
        self.last_scroll_view = next_scroll_view;
        self.sync_terminal_chrome();
        Ok(())
    }
}
