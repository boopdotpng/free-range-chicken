//! Interactive multiple-choice question card (`ask` tool), drawn cleanly in Chicken's
//! warm paper/yolk/ink aesthetic right in place of the composer while waiting for the user.
//!
//! - Single-select: `↑↓` move, `1`–`9` pick immediately, `Enter` confirm, `Esc` skip.
//! - Multi-select: `↑↓` move, `Space` or `1`–`9` toggle, `Enter` confirm.
//! - Multi-question: `←→` or `Tab`/`Shift+Tab` switch tabs; answering auto-advances.
//! - Every question includes a built-in `"Other…"` row with inline free-text editing (just start
//!   typing while hovering `"Other…"` or press `Enter` on it).
//! - Full mouse support: click tabs, click options, click `"Other…"`, click `Submit`/`Skip`.

use super::theme::{accent, dim, green, ink, muted, paper, rule};
use super::wrap::{truncate, wrap};
use super::{Action, Canvas, Component, Cx, Outcome};
use chicken_core::types::{QuestionAnswer, QuestionResponse, QuestionSpec};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Widget};
use std::ops::Range;
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Debug)]
struct TabState {
    spec: QuestionSpec,
    /// Highlighted row: `0..spec.options.len()` are options, `spec.options.len()` is `"Other…"`.
    cursor: usize,
    /// Chosen option indices (`len <= 1` when `!spec.multi_select`).
    selected: Vec<usize>,
    /// Free-text entry for `"Other…"`.
    other_text: String,
    /// Byte cursor inside `other_text`.
    other_cursor: usize,
    /// Whether the user has explicitly answered this tab (for green `✓` step indicator).
    answered: bool,
}

impl TabState {
    fn new(spec: QuestionSpec) -> Self {
        Self {
            spec,
            cursor: 0,
            selected: Vec::new(),
            other_text: String::new(),
            other_cursor: 0,
            answered: false,
        }
    }

    fn other_index(&self) -> usize {
        self.spec.options.len()
    }

    fn row_count(&self) -> usize {
        self.spec.options.len() + 1
    }

    fn title(&self, idx: usize) -> String {
        if let Some(h) = &self.spec.header
            && !h.trim().is_empty()
        {
            return h.trim().to_owned();
        }
        format!("Q{}", idx + 1)
    }

    fn to_answer(&self, cancelled: bool) -> QuestionAnswer {
        let mut answer = QuestionAnswer {
            question: self.spec.question.clone(),
            header: self.spec.header.clone(),
            selected: Vec::new(),
            other: None,
        };
        if !cancelled {
            for &i in &self.selected {
                if let Some(opt) = self.spec.options.get(i) {
                    answer.selected.push(opt.label.clone());
                }
            }
            let other = self.other_text.trim();
            answer.other = (!other.is_empty()).then(|| other.to_owned());
        }
        answer
    }
}

pub struct QuestionPrompt {
    pub id: String,
    tabs: Vec<TabState>,
    active: usize,
    /// True when typing inside the active tab's `"Other…"` inline input.
    editing_other: bool,
    /// Follow the selection unless the user is paging through a long question.
    viewport: Rect,
    top: usize,
    max_top: usize,
    paging: bool,
    /// Click targets populated during `render`.
    tab_hits: Vec<(u16, u16, u16, usize)>,
    option_hits: Vec<(u16, u16, usize)>,
    submit_hit: Option<(u16, u16, u16)>,
    skip_hit: Option<(u16, u16, u16)>,
}

impl QuestionPrompt {
    pub fn new(id: String, questions: Vec<QuestionSpec>) -> Self {
        let tabs = questions.into_iter().map(TabState::new).collect();
        Self {
            id,
            tabs,
            active: 0,
            editing_other: false,
            viewport: Rect::default(),
            top: 0,
            max_top: 0,
            paging: false,
            tab_hits: Vec::new(),
            option_hits: Vec::new(),
            submit_hit: None,
            skip_hit: None,
        }
    }

    fn tab(&self) -> &TabState {
        &self.tabs[self.active]
    }

    fn tab_mut(&mut self) -> &mut TabState {
        &mut self.tabs[self.active]
    }

    fn build_response(&self, cancelled: bool) -> QuestionResponse {
        QuestionResponse {
            answers: self.tabs.iter().map(|t| t.to_answer(cancelled)).collect(),
            cancelled,
            timed_out: false,
        }
    }

    fn submit_action(&self, cancelled: bool) -> Outcome {
        Outcome::Act(Action::AnswerQuestion {
            id: self.id.clone(),
            response: self.build_response(cancelled),
        })
    }

    /// Advance to the next unanswered tab, wrapping around once.
    fn advance_or_submit(&mut self) -> Outcome {
        self.editing_other = false;
        let mut rest = (self.active + 1..self.tabs.len()).chain(0..self.active);
        if let Some(next) = rest.find(|&i| !self.tabs[i].answered) {
            self.active = next;
            Outcome::Handled
        } else {
            self.submit_action(false)
        }
    }

    /// Pick or toggle option `idx` (`0..options.len()` or `other_index()`).
    fn activate_option(&mut self, idx: usize) -> Outcome {
        let other_idx = self.tab().other_index();
        if idx > other_idx {
            return Outcome::Ignored;
        }
        self.tab_mut().cursor = idx;
        if idx == other_idx {
            self.editing_other = true;
            let len = self.tab().other_text.len();
            self.tab_mut().other_cursor = len;
            return Outcome::Handled;
        }
        if self.tab().spec.multi_select {
            let tab = self.tab_mut();
            if let Some(pos) = tab.selected.iter().position(|&x| x == idx) {
                tab.selected.remove(pos);
            } else {
                tab.selected.push(idx);
                tab.selected.sort_unstable();
            }
            tab.answered = !tab.selected.is_empty() || !tab.other_text.trim().is_empty();
            Outcome::Handled
        } else {
            let tab = self.tab_mut();
            tab.selected.clear();
            tab.selected.push(idx);
            tab.other_text.clear();
            tab.other_cursor = 0;
            tab.answered = true;
            self.advance_or_submit()
        }
    }

    fn confirm_current(&mut self) -> Outcome {
        let editing = self.editing_other;
        let tab = self.tab_mut();
        let has_text = !tab.other_text.trim().is_empty();
        if editing {
            if !has_text && tab.selected.is_empty() {
                self.editing_other = false;
                return Outcome::Handled;
            }
            if !tab.spec.multi_select && has_text {
                tab.selected.clear();
            }
        } else if tab.cursor == tab.other_index() {
            if !has_text {
                self.editing_other = true;
                return Outcome::Handled;
            }
        } else if !tab.spec.multi_select {
            let cursor = tab.cursor;
            return self.activate_option(cursor);
        } else if !has_text && tab.selected.is_empty() {
            // Enter with nothing checked picks the highlighted option and advances.
            tab.selected.push(tab.cursor);
        }
        tab.answered = true;
        self.advance_or_submit()
    }

    /// Paste text directly into `"Other…"` when typing (or hovering `"Other…"`).
    pub fn paste(&mut self, text: &str) -> bool {
        let clean: String = text
            .chars()
            .map(|c| if matches!(c, '\n' | '\r' | '\t') { ' ' } else { c })
            .filter(|c| !c.is_control())
            .collect();
        if clean.is_empty() {
            return false;
        }
        if !self.editing_other && self.tab().cursor != self.tab().other_index() {
            return false;
        }
        self.paging = false;
        self.editing_other = true;
        let tab = self.tab_mut();
        tab.cursor = tab.other_index();
        let pos = tab.other_cursor.min(tab.other_text.len());
        tab.other_text.insert_str(pos, &clean);
        tab.other_cursor = pos + clean.len();
        true
    }

    /// Handle left-click inside the question card.
    pub fn click(&mut self, col: u16, row: u16) -> Outcome {
        self.paging = false;
        for &(r, x0, x1, idx) in &self.tab_hits {
            if row == r && col >= x0 && col < x1 {
                self.editing_other = false;
                self.active = idx;
                return Outcome::Handled;
            }
        }
        let hit = |(r, x0, x1)| row == r && col >= x0 && col < x1;
        if self.submit_hit.is_some_and(hit) {
            return self.confirm_current();
        }
        if self.skip_hit.is_some_and(hit) {
            return self.submit_action(true);
        }
        for &(y0, y1, idx) in &self.option_hits {
            if row >= y0 && row < y1 {
                self.editing_other = false;
                return self.activate_option(idx);
            }
        }
        Outcome::Ignored
    }

    fn key_editing_other(&mut self, key: &KeyEvent) -> Outcome {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let tab = self.tab_mut();
        let text = &mut tab.other_text;
        let pos = tab.other_cursor;
        match key.code {
            KeyCode::Esc => self.editing_other = false,
            KeyCode::Enter => return self.confirm_current(),
            KeyCode::Up => {
                tab.cursor = tab.cursor.saturating_sub(1);
                self.editing_other = false;
            }
            KeyCode::Left | KeyCode::Backspace => {
                let prev = text[..pos].char_indices().next_back().map_or(0, |(i, _)| i);
                if key.code == KeyCode::Backspace {
                    text.drain(prev..pos);
                }
                tab.other_cursor = prev;
            }
            KeyCode::Right | KeyCode::Delete => {
                let next = pos + text[pos..].chars().next().map_or(0, char::len_utf8);
                if key.code == KeyCode::Delete {
                    text.drain(pos..next);
                } else {
                    tab.other_cursor = next;
                }
            }
            KeyCode::Home | KeyCode::Char('a') if key.code == KeyCode::Home || ctrl => {
                tab.other_cursor = 0;
            }
            KeyCode::End | KeyCode::Char('e') if key.code == KeyCode::End || ctrl => {
                tab.other_cursor = text.len();
            }
            KeyCode::Char('u' | 'w') if ctrl => {
                let start = if key.code == KeyCode::Char('w') {
                    text[..pos]
                        .trim_end()
                        .char_indices()
                        .rev()
                        .find(|(_, c)| c.is_whitespace())
                        .map_or(0, |(i, c)| i + c.len_utf8())
                } else {
                    0
                };
                text.drain(start..pos);
                tab.other_cursor = start;
            }
            KeyCode::Char(c) if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) => {
                text.insert(pos, c);
                tab.other_cursor += c.len_utf8();
            }
            _ => return Outcome::Ignored,
        }
        Outcome::Handled
    }

    /// Measure and paint from the same rows, including wrapped option hit targets.
    fn layout_rows(&self, width: usize) -> QuestionBody {
        let inner = width.saturating_sub(4).max(1);
        let tab = self.tab();
        let bold = Style::new().fg(ink()).add_modifier(Modifier::BOLD);
        let mut question = vec![Span::styled(tab.spec.question.clone(), bold)];
        let multi = tab.spec.multi_select;
        if multi {
            question.push(Span::styled("  (pick any)", dim()));
        }
        let mut body = QuestionBody {
            rows: wrap(&question, inner),
            ..Default::default()
        };
        body.rows.push(Vec::new());

        // Reserve the actual prefix, including the check mark on answered tabs and digit width.
        let answered =
            !tab.selected.is_empty() || (!self.editing_other && !tab.other_text.trim().is_empty());
        let num_digits = tab.row_count().to_string().len();
        let num_w = num_digits + 2;
        let prefix_w = 2 + if multi { 4 } else if answered { 2 } else { 0 } + num_w;
        let room = inner.saturating_sub(prefix_w).max(1);
        let label_w = tab
            .spec
            .options
            .iter()
            .map(|o| o.label.width())
            .chain(["Other…".width()])
            .max()
            .unwrap();
        let desc_col = label_w + 3;
        let columns = room >= desc_col + 20;

        for idx in 0..tab.row_count() {
            let start = body.rows.len();
            let active = idx == tab.cursor;
            let other = idx == tab.other_index();
            let checked = if other {
                !tab.other_text.trim().is_empty()
            } else {
                tab.selected.contains(&idx)
            };
            let mut prefix = vec![Span::styled(if active { "❯ " } else { "  " }, accent())];
            if multi {
                prefix.push(if checked {
                    Span::styled("[✓] ", green())
                } else {
                    Span::styled("[ ] ", dim())
                });
            } else if answered {
                prefix.push(Span::styled(if checked { "✓ " } else { "  " }, green()));
            }
            prefix.push(Span::styled(
                format!("{:>num_digits$}  ", idx + 1),
                if active { accent() } else { dim() },
            ));

            if other && self.editing_other {
                let label = if room > 8 { "Other: " } else { "" };
                prefix.push(Span::styled(label, muted()));
                let avail = room - label.width();
                let before = &tab.other_text[..tab.other_cursor];
                let mut left = 0;
                let mut offset = tab.other_cursor;
                for (i, ch) in before.char_indices().rev() {
                    let w = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
                    if left + w >= avail {
                        break;
                    }
                    left += w;
                    offset = i;
                }
                body.cursor_col = Some(prefix_w + label.width() + left);
                prefix.push(if tab.other_text.is_empty() {
                    Span::styled("type your answer…", dim())
                } else {
                    Span::styled(tab.other_text[offset..].to_owned(), ink())
                });
                body.rows.push(truncate(prefix, inner));
            } else {
                let (label, desc) = if let Some(opt) = tab.spec.options.get(idx) {
                    (opt.label.clone(), opt.description.as_deref())
                } else if checked {
                    (format!("Other: {}", tab.other_text.trim()), None)
                } else {
                    ("Other…".into(), columns.then_some("Type your own answer"))
                };
                let style = if active {
                    bold
                } else if other {
                    Style::new().fg(muted())
                } else {
                    Style::new().fg(ink())
                };
                let mut lines = wrap(&[Span::styled(label, style)], room);
                if let Some(desc) = desc.filter(|s| !s.is_empty()) {
                    let indent = if columns && lines.len() == 1 {
                        desc_col
                    } else {
                        0
                    };
                    let color = if other { dim() } else { muted() };
                    let mut desc =
                        wrap(&[Span::styled(desc.to_owned(), color)], room - indent).into_iter();
                    if indent > 0 {
                        let pad = indent.saturating_sub(super::wrap::width(&lines[0]));
                        lines[0].push(Span::raw(" ".repeat(pad)));
                        lines[0].extend(desc.next().unwrap_or_default());
                    }
                    for mut row in desc {
                        row.insert(0, Span::raw(" ".repeat(indent)));
                        lines.push(row);
                    }
                }
                let mut lines = lines.into_iter();
                prefix.extend(lines.next().unwrap_or_default());
                body.rows.push(prefix);
                for mut row in lines {
                    row.insert(0, Span::raw(" ".repeat(prefix_w)));
                    body.rows.push(row);
                }
            }
            body.options.push(start..body.rows.len());
        }
        body
    }

    pub fn scroll_at(&mut self, row: u16, delta: i32) -> bool {
        if self.max_top == 0 || !(self.viewport.y..self.viewport.bottom()).contains(&row) {
            return false;
        }
        self.paging = true;
        self.top = self
            .top
            .saturating_add_signed(-(delta as isize))
            .min(self.max_top);
        true
    }

    fn draw_card(&mut self, area: Rect, canvas: &mut Canvas) {
        self.viewport = Rect::default();
        self.tab_hits.clear();
        self.option_hits.clear();
        self.submit_hit = None;
        self.skip_hit = None;
        if self.tabs.is_empty() || area.height < 4 || area.width < 16 {
            return;
        }
        Clear.render(area, canvas.buf);

        let w = area.width as usize;
        // 1. Top separator rule with inline title & multi-question step pills.
        Span::styled("─".repeat(w), rule())
            .render(Rect::new(area.x, area.y, area.width, 1), canvas.buf);
        let mut hdr = vec![
            Span::styled("─ ", rule()),
            Span::styled("✦ ", accent()),
            Span::styled(
                "Question ",
                Style::new().fg(accent()).add_modifier(Modifier::BOLD),
            ),
        ];
        if self.tabs.len() > 1 {
            let mut col = area.x + super::wrap::width(&hdr) as u16;
            for (i, t) in self.tabs.iter().enumerate() {
                let active = i == self.active;
                let (pip, pip_color) = if active {
                    ("● ", accent())
                } else if t.answered {
                    ("✓ ", green())
                } else {
                    ("○ ", dim())
                };
                let title = format!("{} {} ", i + 1, t.title(i));
                let span_w = (pip.width() + title.width() + 1) as u16;
                if col + span_w + 2 < area.right() {
                    hdr.push(Span::raw(" "));
                    let x0 = col + 1;
                    hdr.push(Span::styled(pip, pip_color));
                    let style = if active {
                        Style::new().fg(ink()).add_modifier(Modifier::BOLD)
                    } else if t.answered {
                        Style::new().fg(muted())
                    } else {
                        Style::new().fg(dim())
                    };
                    hdr.push(Span::styled(title, style));
                    let x1 = col + span_w;
                    self.tab_hits.push((area.y, x0, x1, i));
                    col = x1;
                }
            }
        }
        Line::from(truncate(hdr, w.saturating_sub(1)))
            .render(Rect::new(area.x, area.y, area.width, 1), canvas.buf);

        // Bottom rule sits on the last row so the status/footer bar stays visually anchored.
        let bottom_rule_y = area.bottom() - 1;
        Span::styled("─".repeat(w), rule())
            .render(Rect::new(area.x, bottom_rule_y, area.width, 1), canvas.buf);

        // Hint row directly above the bottom rule.
        let hint_y = bottom_rule_y.saturating_sub(1);
        let (n_opts, is_multi) = {
            let tab = self.tab();
            (tab.row_count(), tab.spec.multi_select)
        };
        let mut hint_spans = if self.editing_other {
            vec![Span::styled(
                "type your answer · ↵ confirm · esc back",
                dim(),
            )]
        } else {
            let mut s = if is_multi {
                format!("↑↓ move · space toggle · 1–{n_opts} toggle · ↵ confirm")
            } else {
                format!("↑↓ move · 1–{n_opts} pick · ↵ confirm")
            };
            if self.tabs.len() > 1 {
                s.push_str(" · ←→ tabs");
            }
            vec![Span::styled(s, dim())]
        };
        let skip_label = "esc skip";
        let hint_w = area.width.saturating_sub(4) as usize;
        let mut used_w: usize = super::wrap::width(&hint_spans);
        if used_w + skip_label.len() + 3 <= hint_w {
            hint_spans.push(Span::styled(" · ", rule()));
            let x0 = area.x + 2 + (used_w + 3) as u16;
            let x1 = x0 + skip_label.len() as u16;
            self.skip_hit = Some((hint_y, x0, x1));
            hint_spans.push(Span::styled(skip_label, dim()));
            used_w += 3 + skip_label.len();
        }
        Line::from(truncate(hint_spans, hint_w)).render(
            Rect::new(area.x + 2, hint_y, area.width.saturating_sub(4), 1),
            canvas.buf,
        );

        // Right-aligned clickable confirm pill when multi-select or multi-question.
        if !self.editing_other && (is_multi || self.tabs.len() > 1) {
            let btn = if self.active + 1 < self.tabs.len() && !self.tabs.iter().all(|t| t.answered)
            {
                "Next ↵"
            } else {
                "Submit ↵"
            };
            let bw = btn.width() as u16;
            if area.width > bw + 6 {
                let bx = area.right() - 2 - bw;
                if bx > area.x + 2 + used_w as u16 + 2 {
                    self.submit_hit = Some((hint_y, bx, bx + bw));
                    Span::styled(btn, Style::new().fg(accent()).add_modifier(Modifier::BOLD))
                        .render(Rect::new(bx, hint_y, bw, 1), canvas.buf);
                }
            }
        }

        // Drop the two padding rows before hiding content on a short screen.
        let body = self.layout_rows(w);
        let pad = u16::from(body.rows.len() + 5 <= area.height as usize);
        let y = area.y + 1 + pad;
        let height = (hint_y - pad - y) as usize;
        self.viewport = Rect::new(area.x, y, area.width, height as u16);
        self.max_top = body.rows.len().saturating_sub(height);
        let active = self.tab().cursor;
        if !self.paging {
            let selected = &body.options[active];
            self.top = selected.end.saturating_sub(height).min(selected.start);
        }
        self.top = self.top.min(self.max_top);
        let end = self.top + height;
        for (idx, range) in body.options.iter().enumerate() {
            let lo = range.start.max(self.top);
            let hi = range.end.min(end);
            if lo >= hi {
                continue;
            }
            let row = y + (lo - self.top) as u16;
            let h = (hi - lo) as u16;
            self.option_hits.push((row, row + h, idx));
            if idx == active {
                canvas.buf.set_style(
                    Rect::new(area.x, row, area.width, h),
                    Style::new().bg(paper()),
                );
                if let Some(col) = body.cursor_col {
                    canvas.cursor = Some((area.x + 2 + col as u16, row));
                }
            }
        }
        for (i, line) in body
            .rows
            .into_iter()
            .skip(self.top)
            .take(height)
            .enumerate()
        {
            Line::from(line).render(
                Rect::new(area.x + 2, y + i as u16, area.width - 4, 1),
                canvas.buf,
            );
        }
        if self.top > 0 {
            Span::styled("↑", muted()).render(Rect::new(area.right() - 1, y, 1, 1), canvas.buf);
        }
        if self.top < self.max_top {
            Span::styled("↓", muted()).render(
                Rect::new(area.right() - 1, y + height as u16 - 1, 1, 1),
                canvas.buf,
            );
        }
    }
}

#[derive(Default)]
struct QuestionBody {
    rows: Vec<Vec<Span<'static>>>,
    options: Vec<Range<usize>>,
    cursor_col: Option<usize>,
}

impl Component for QuestionPrompt {
    fn height(&mut self, width: u16, cx: &Cx) -> u16 {
        if self.tabs.is_empty() {
            return 0;
        }
        // Two rules, two blank rows and the keyboard hint. Leave space for the status bar.
        let wanted = self.layout_rows(width as usize).rows.len() + 5;
        wanted.min(cx.screen_height.saturating_sub(1) as usize) as u16
    }

    fn render(&mut self, area: Rect, canvas: &mut Canvas, _cx: &Cx) {
        self.draw_card(area, canvas);
    }

    fn key(&mut self, key: &KeyEvent, _cx: &Cx) -> Outcome {
        if self.tabs.is_empty() {
            return self.submit_action(true);
        }
        if matches!(key.code, KeyCode::PageUp | KeyCode::PageDown) {
            let page = self.viewport.height.saturating_sub(1).max(1) as i32;
            let delta = if key.code == KeyCode::PageUp { page } else { -page };
            if self.scroll_at(self.viewport.y, delta) {
                return Outcome::Handled;
            }
        }
        self.paging = false;
        if self.editing_other {
            return self.key_editing_other(key);
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        match key.code {
            KeyCode::Up | KeyCode::Char('k') if !ctrl && !alt && !shift => {
                let tab = self.tab_mut();
                tab.cursor = tab.cursor.checked_sub(1).unwrap_or(tab.other_index());
                Outcome::Handled
            }
            KeyCode::Down | KeyCode::Char('j') if !ctrl && !alt && !shift => {
                let tab = self.tab_mut();
                tab.cursor = (tab.cursor + 1) % tab.row_count();
                Outcome::Handled
            }
            KeyCode::Left | KeyCode::BackTab if self.tabs.len() > 1 => {
                self.active = self.active.checked_sub(1).unwrap_or(self.tabs.len() - 1);
                Outcome::Handled
            }
            KeyCode::Right | KeyCode::Tab if self.tabs.len() > 1 => {
                self.active = (self.active + 1) % self.tabs.len();
                Outcome::Handled
            }
            KeyCode::Char(' ') if self.tab().spec.multi_select => {
                let cur = self.tab().cursor;
                self.activate_option(cur)
            }
            KeyCode::Enter => self.confirm_current(),
            KeyCode::Esc => self.submit_action(true),
            KeyCode::Char(d @ '1'..='9') if !ctrl && !alt => {
                let idx = (d as u8 - b'1') as usize;
                if idx < self.tab().row_count() {
                    self.activate_option(idx)
                } else {
                    Outcome::Handled
                }
            }
            // Start typing directly when hovering on `"Other…"`!
            KeyCode::Char(_) if !ctrl && !alt && self.tab().cursor == self.tab().other_index() => {
                self.editing_other = true;
                self.key_editing_other(key)
            }
            _ => Outcome::Ignored,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chicken_core::types::QuestionOption;

    fn sample_questions() -> Vec<QuestionSpec> {
        vec![
            QuestionSpec {
                question: "Which storage backend?".into(),
                header: Some("Storage".into()),
                multi_select: false,
                options: vec![
                    QuestionOption {
                        label: "SQLite".into(),
                        description: Some("Local single file".into()),
                    },
                    QuestionOption {
                        label: "Postgres".into(),
                        description: Some("Shared server".into()),
                    },
                ],
            },
            QuestionSpec {
                question: "Which auth methods?".into(),
                header: Some("Auth".into()),
                multi_select: true,
                options: vec![
                    QuestionOption {
                        label: "OAuth".into(),
                        description: None,
                    },
                    QuestionOption {
                        label: "API keys".into(),
                        description: None,
                    },
                ],
            },
        ]
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn render_card(q: &mut QuestionPrompt, width: u16, height: u16) -> Vec<String> {
        let area = Rect::new(0, 0, width, height);
        let mut buf = ratatui::buffer::Buffer::empty(area);
        q.draw_card(area, &mut Canvas::new(&mut buf));
        buf.content
            .chunks(width as usize)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect())
            .collect()
    }

    #[test]
    fn descriptions_wrap_in_their_column_and_continuations_are_clickable() {
        let mut spec = sample_questions().remove(0);
        spec.question = "Which version should I put on both machines?".into();
        spec.options[0] = QuestionOption {
            label: "Muted live command".into(),
            description: Some(
                "Show one running Bash command after 1s, then clear it. No new transcript rows."
                    .into(),
            ),
        };
        let mut q = QuestionPrompt::new("q".into(), vec![spec]);
        let height = q.layout_rows(80).rows.len() as u16 + 5;
        let rows = render_card(&mut q, 80, height);
        let (start, end, _) = q.option_hits[0];
        assert_eq!(end - start, 2, "{rows:#?}");
        let first = &rows[start as usize];
        let next = &rows[start as usize + 1];
        assert_eq!(
            first.split_once("Show").unwrap().0.width(),
            next.width() - next.trim_start().width()
        );
        assert_eq!(
            format!("{} {}", first.trim_end(), next.trim())
                .split_once("Show ")
                .unwrap()
                .1,
            "one running Bash command after 1s, then clear it. No new transcript rows."
        );
        let Outcome::Act(Action::AnswerQuestion { response, .. }) = q.click(35, start + 1) else {
            panic!("wrapped text should select its option");
        };
        assert_eq!(response.answers[0].selected, ["Muted live command"]);
    }

    #[test]
    fn narrow_card_wraps_labels_and_scrolls_to_the_selected_option() {
        let mut spec = sample_questions().remove(1);
        spec.options[0] = QuestionOption {
            label: "A very long option with 日本語".into(),
            description: Some("A description that needs several lines to show in full.".into()),
        };
        let mut q = QuestionPrompt::new("q".into(), vec![spec]);
        let body = q.layout_rows(32);
        let lines = &body.rows[body.options[0].clone()];
        assert!(lines.iter().all(|row| super::super::wrap::width(row) <= 28));
        let text = lines
            .iter()
            .map(|row| Line::from(row.clone()).to_string())
            .collect::<Vec<_>>()
            .join(" ");
        let words = text.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(words.contains("with 日本語 A description"));
        assert!(words.ends_with("in full."));

        render_card(&mut q, 32, 9);
        assert!(q.scroll_at(q.viewport.y, -100));
        let rows = render_card(&mut q, 32, 9);
        assert!(rows.iter().any(|row| row.contains("Other…")));
        let (y, _, idx) = *q.option_hits.last().unwrap();
        assert_eq!(idx, q.tab().other_index());
        assert_eq!(q.click(5, y), Outcome::Handled);
        assert!(q.editing_other);
        let rows = render_card(&mut q, 32, 8);
        assert!(rows.iter().any(|row| row.contains("Other:")));
        assert_eq!(q.top, q.max_top);
    }

    #[test]
    fn single_and_multi_question_keyboard_flow() {
        let mut q = QuestionPrompt::new("q1".into(), sample_questions());
        let dummy = || unreachable!();
        let _ = dummy;
        // Pick option 1 ("SQLite") via number key -> advances to tab 2 ("Auth").
        let out = q.activate_option(0);
        assert_eq!(out, Outcome::Handled);
        assert_eq!(q.active, 1);

        // Toggle both OAuth and API keys on tab 2, then confirm -> submits both answers.
        assert_eq!(q.activate_option(0), Outcome::Handled);
        assert_eq!(q.activate_option(1), Outcome::Handled);
        let done = q.confirm_current();
        let Outcome::Act(Action::AnswerQuestion { id, response }) = done else {
            panic!("expected AnswerQuestion, got {done:?}");
        };
        assert_eq!(id, "q1");
        assert!(!response.cancelled);
        assert_eq!(response.answers[0].selected, vec!["SQLite"]);
        assert_eq!(response.answers[1].selected, vec!["OAuth", "API keys"]);
    }

    #[test]
    fn other_free_text_entry_submits_custom_answer() {
        let mut q = QuestionPrompt::new("q2".into(), vec![sample_questions().remove(0)]);
        // Select "Other…" (index 2) and type "DuckDB".
        assert_eq!(q.activate_option(2), Outcome::Handled);
        assert!(q.editing_other);
        for c in "DuckDB".chars() {
            assert_eq!(
                q.key_editing_other(&key(KeyCode::Char(c))),
                Outcome::Handled
            );
        }
        let Outcome::Act(Action::AnswerQuestion { response, .. }) =
            q.key_editing_other(&key(KeyCode::Enter))
        else {
            panic!("expected submit");
        };
        assert_eq!(response.answers[0].other.as_deref(), Some("DuckDB"));
        assert_eq!(response.format_for_model(), "Storage: DuckDB");
    }
}
