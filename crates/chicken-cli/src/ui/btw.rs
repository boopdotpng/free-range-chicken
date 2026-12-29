//! `/btw <question>`: ephemeral scrollable side-question card that streams a concise reply
//! against the thread's cached context without touching conversation history or interrupting
//! a running turn.
use super::markdown;
use super::theme::{accent, dim, failed, ink, muted, paper, rule};
use super::wrap::{truncate, wrap};
use super::{Action, Canvas, Component, Cx, Outcome, Overlay};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Widget};
use std::sync::{Arc, Mutex};

#[derive(Clone, Debug)]
pub struct BtwState {
    pub question: String,
    pub answer: String,
    pub done: bool,
    pub error: Option<String>,
}

impl BtwState {
    pub fn new(question: String) -> Self {
        Self {
            question,
            answer: String::new(),
            done: false,
            error: None,
        }
    }
}

pub struct BtwPanel {
    pub state: Arc<Mutex<BtwState>>,
    /// Lines scrolled down from the top of the rendered card body.
    scroll: usize,
    /// Last computed max scroll offset, updated during `render`.
    max_scroll: usize,
    /// True once the user manually scrolled (stops auto-following streamed lines).
    pinned: bool,
}

impl BtwPanel {
    pub fn new(state: Arc<Mutex<BtwState>>) -> Self {
        Self {
            state,
            scroll: 0,
            max_scroll: 0,
            pinned: false,
        }
    }

    fn scroll_by(&mut self, delta: i32) {
        let next = self
            .scroll
            .saturating_add_signed(delta as isize)
            .min(self.max_scroll);
        self.scroll = next;
        self.pinned = next < self.max_scroll;
    }
}

impl Component for BtwPanel {
    fn render(&mut self, area: Rect, canvas: &mut Canvas, cx: &Cx) {
        if area.width < 14 || area.height < 5 {
            return;
        }
        let st = self.state.lock().unwrap().clone();
        let inner_w = area.width.saturating_sub(4) as usize;
        if inner_w < 8 {
            return;
        }

        // Build body rows: question header, blank gap, then live Markdown answer.
        let mut body: Vec<Line<'static>> = Vec::new();
        let q_spans = [Span::styled(st.question.trim().to_owned(), muted())];
        for (i, row) in wrap(&q_spans, inner_w.saturating_sub(2).max(1))
            .into_iter()
            .enumerate()
        {
            let mut spans = vec![Span::styled(if i == 0 { "❯ " } else { "  " }, dim())];
            spans.extend(row);
            body.push(Line::from(spans).style(Style::new().bg(paper())));
        }
        body.push(Line::default());

        if let Some(err) = &st.error {
            for row in wrap(&[Span::styled(err.clone(), failed())], inner_w.saturating_sub(2).max(1))
            {
                let mut spans = vec![Span::styled("! ", failed())];
                spans.extend(row);
                body.push(Line::from(spans));
            }
        } else if st.answer.is_empty() {
            let glyph = if cx.reduced_motion {
                "✦".to_owned()
            } else {
                let ms = cx.now.elapsed().as_millis();
                chicken_view::tuning::spinner(std::time::Duration::from_millis(ms as u64)).to_string()
            };
            body.push(Line::from(vec![
                Span::styled(format!("{glyph} "), accent()),
                Span::styled("thinking…", muted()),
            ]));
        } else {
            let md = markdown::render(&st.answer, inner_w.saturating_sub(2).max(4));
            for (i, line) in md.into_iter().enumerate() {
                let mut spans = vec![Span::styled(
                    if i == 0 { "● " } else { "  " },
                    Style::new().fg(accent()),
                )];
                spans.extend(line.spans);
                body.push(Line::from(spans).style(line.style));
            }
        }

        // Cap height at ~55% of the transcript area so it stays a crisp, airy card.
        let max_panel_h = ((area.height as usize * 55) / 100)
            .clamp(8, 28)
            .min(area.height as usize) as u16;
        // Chrome: row 0 top rule, row 1 blank, body rows, blank, last row hint.
        let desired_h = (body.len() as u16).saturating_add(4);
        let panel_h = desired_h.min(max_panel_h).max(6).min(area.height);
        let panel = Rect::new(area.x, area.bottom() - panel_h, area.width, panel_h);
        canvas.overlay_rect = Some(panel);
        Clear.render(panel, canvas.buf);

        let body_top = panel.y + 2;
        let hint_y = panel.bottom() - 1;
        let visible_rows = hint_y.saturating_sub(body_top + 1).max(1) as usize;
        self.max_scroll = body.len().saturating_sub(visible_rows);
        if !self.pinned && !st.done {
            self.scroll = self.max_scroll;
        } else {
            self.scroll = self.scroll.min(self.max_scroll);
        }

        // Top separator rule with inline `btw` title + scroll or streaming badge.
        Span::styled("─".repeat(panel.width as usize), rule())
            .render(Rect::new(panel.x, panel.y, panel.width, 1), canvas.buf);
        let mut head = vec![
            Span::styled("─ ", rule()),
            Span::styled("btw ", Style::new().fg(accent()).add_modifier(Modifier::BOLD)),
        ];
        if !st.done && st.error.is_none() {
            head.push(Span::styled("· answering… ", dim()));
        }
        Line::from(head).render(
            Rect::new(panel.x, panel.y, panel.width.saturating_sub(2), 1),
            canvas.buf,
        );
        if self.max_scroll > 0 {
            let tag = format!(
                " {}-{} of {} ",
                self.scroll + 1,
                (self.scroll + visible_rows).min(body.len()),
                body.len()
            );
            let tw = tag.len() as u16;
            if panel.width > tw + 16 {
                Span::styled(tag, dim()).render(
                    Rect::new(panel.right().saturating_sub(tw + 2), panel.y, tw, 1),
                    canvas.buf,
                );
            }
        }

        // Render visible body slice.
        for (i, line) in body
            .iter()
            .skip(self.scroll)
            .take(visible_rows)
            .enumerate()
        {
            let sy = body_top + i as u16;
            if line.style.bg.is_some() {
                canvas
                    .buf
                    .set_style(Rect::new(panel.x + 2, sy, inner_w as u16, 1), line.style);
            }
            line.clone().render(
                Rect::new(panel.x + 2, sy, inner_w as u16, 1),
                canvas.buf,
            );
        }

        // Bottom hint row.
        let mut hints = Vec::new();
        if self.max_scroll > 0 {
            hints.push("↑↓ scroll");
        }
        if !st.answer.trim().is_empty() {
            hints.push("c copy");
        }
        hints.push("esc dismiss");
        Line::from(truncate(
            vec![Span::styled(hints.join(" · "), dim())],
            inner_w,
        ))
        .render(Rect::new(panel.x + 2, hint_y, inner_w as u16, 1), canvas.buf);

        // Keep `ink` used cleanly if needed in future styling.
        let _ = ink();
    }

    fn key(&mut self, key: &KeyEvent, _cx: &Cx) -> Outcome {
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            return Outcome::Ignored;
        }
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => Outcome::Act(Action::Back),
            KeyCode::Enter if self.max_scroll == 0 => Outcome::Act(Action::Back),
            KeyCode::Up | KeyCode::Char('k') => {
                self.scroll_by(-1);
                Outcome::Handled
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.scroll_by(1);
                Outcome::Handled
            }
            KeyCode::PageUp => {
                self.scroll_by(-8);
                Outcome::Handled
            }
            KeyCode::PageDown => {
                self.scroll_by(8);
                Outcome::Handled
            }
            KeyCode::Home | KeyCode::Char('g') => {
                self.scroll = 0;
                self.pinned = self.max_scroll > 0;
                Outcome::Handled
            }
            KeyCode::End | KeyCode::Char('G') => {
                self.scroll = self.max_scroll;
                self.pinned = false;
                Outcome::Handled
            }
            KeyCode::Char('c') => {
                let text = self.state.lock().unwrap().answer.trim().to_owned();
                if text.is_empty() {
                    Outcome::Handled
                } else {
                    Outcome::Act(Action::CopyText(text))
                }
            }
            _ => Outcome::Handled,
        }
    }
}

impl Overlay for BtwPanel {
    fn scroll(&mut self, delta: i32) -> bool {
        // Wheel up passes positive delta in `app.rs` (`WHEEL_ROWS`), meaning move viewport up.
        self.scroll_by(-delta);
        true
    }
}
