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

    fn to_answer(&self) -> QuestionAnswer {
        let mut selected = Vec::new();
        for &i in &self.selected {
            if let Some(opt) = self.spec.options.get(i) {
                selected.push(opt.label.clone());
            }
        }
        let other = (!self.other_text.trim().is_empty()).then(|| self.other_text.trim().to_owned());
        QuestionAnswer {
            question: self.spec.question.clone(),
            header: self.spec.header.clone(),
            selected,
            other,
        }
    }
}

pub struct QuestionPrompt {
    pub id: String,
    tabs: Vec<TabState>,
    active: usize,
    /// True when typing inside the active tab's `"Other…"` inline input.
    editing_other: bool,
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
        if cancelled {
            return QuestionResponse {
                answers: self
                    .tabs
                    .iter()
                    .map(|t| QuestionAnswer {
                        question: t.spec.question.clone(),
                        header: t.spec.header.clone(),
                        selected: Vec::new(),
                        other: None,
                    })
                    .collect(),
                cancelled: true,
                timed_out: false,
            };
        }
        QuestionResponse {
            answers: self.tabs.iter().map(TabState::to_answer).collect(),
            cancelled: false,
            timed_out: false,
        }
    }

    fn submit_action(&self, cancelled: bool) -> Outcome {
        Outcome::Act(Action::AnswerQuestion {
            id: self.id.clone(),
            response: self.build_response(cancelled),
        })
    }

    /// Advance to the next unanswered tab, or submit if every tab is answered (or we're on the last).
    fn advance_or_submit(&mut self) -> Outcome {
        self.editing_other = false;
        if self.tabs.len() == 1 {
            return self.submit_action(false);
        }
        if let Some(next) = ((self.active + 1)..self.tabs.len()).find(|&i| !self.tabs[i].answered) {
            self.active = next;
            return Outcome::Handled;
        }
        if self.tabs.iter().all(|t| t.answered) {
            return self.submit_action(false);
        }
        if let Some(next) = (0..self.active).find(|&i| !self.tabs[i].answered) {
            self.active = next;
            return Outcome::Handled;
        }
        self.submit_action(false)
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
        let cursor = self.tab().cursor;
        let other_idx = self.tab().other_index();
        if self.editing_other {
            let has_text = !self.tab().other_text.trim().is_empty();
            let multi = self.tab().spec.multi_select;
            if !multi && has_text {
                self.tab_mut().selected.clear();
            }
            if has_text || !self.tab().selected.is_empty() {
                self.tab_mut().answered = true;
                return self.advance_or_submit();
            }
            self.editing_other = false;
            return Outcome::Handled;
        }
        if cursor == other_idx {
            if !self.tab().other_text.trim().is_empty() {
                self.tab_mut().answered = true;
                return self.advance_or_submit();
            }
            self.editing_other = true;
            return Outcome::Handled;
        }
        if self.tab().spec.multi_select {
            let has_any =
                !self.tab().selected.is_empty() || !self.tab().other_text.trim().is_empty();
            if !has_any {
                // Pressing Enter with nothing checked picks the highlighted option and advances.
                self.tab_mut().selected.push(cursor);
            }
            self.tab_mut().answered = true;
            return self.advance_or_submit();
        }
        self.activate_option(cursor)
    }

    /// Paste text directly into `"Other…"` when typing (or hovering `"Other…"`).
    pub fn paste(&mut self, text: &str) -> bool {
        let clean: String = text
            .chars()
            .map(|c| if c == '\n' || c == '\r' || c == '\t' { ' ' } else { c })
            .filter(|c| !c.is_control())
            .collect();
        if clean.is_empty() {
            return false;
        }
        if !self.editing_other && self.tab().cursor != self.tab().other_index() {
            return false;
        }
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
        for &(r, x0, x1, idx) in &self.tab_hits {
            if row == r && col >= x0 && col < x1 {
                self.editing_other = false;
                self.active = idx;
                return Outcome::Handled;
            }
        }
        if let Some((r, x0, x1)) = self.submit_hit
            && row == r
            && col >= x0
            && col < x1
        {
            return self.confirm_current();
        }
        if let Some((r, x0, x1)) = self.skip_hit
            && row == r
            && col >= x0
            && col < x1
        {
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
        match key.code {
            KeyCode::Esc => {
                self.editing_other = false;
                Outcome::Handled
            }
            KeyCode::Enter => self.confirm_current(),
            KeyCode::Up => {
                self.editing_other = false;
                if self.tab().cursor > 0 {
                    self.tab_mut().cursor -= 1;
                }
                Outcome::Handled
            }
            KeyCode::Left => {
                if tab.other_cursor > 0 {
                    let prev = tab.other_text[..tab.other_cursor]
                        .char_indices()
                        .next_back()
                        .map_or(0, |(i, _)| i);
                    tab.other_cursor = prev;
                }
                Outcome::Handled
            }
            KeyCode::Right => {
                if tab.other_cursor < tab.other_text.len() {
                    let next = tab.other_text[tab.other_cursor..]
                        .chars()
                        .next()
                        .map_or(0, char::len_utf8);
                    tab.other_cursor += next;
                }
                Outcome::Handled
            }
            KeyCode::Home | KeyCode::Char('a') if key.code == KeyCode::Home || ctrl => {
                tab.other_cursor = 0;
                Outcome::Handled
            }
            KeyCode::End | KeyCode::Char('e') if key.code == KeyCode::End || ctrl => {
                tab.other_cursor = tab.other_text.len();
                Outcome::Handled
            }
            KeyCode::Char('u') if ctrl => {
                tab.other_text.drain(..tab.other_cursor);
                tab.other_cursor = 0;
                Outcome::Handled
            }
            KeyCode::Char('w') if ctrl => {
                let before = &tab.other_text[..tab.other_cursor];
                let trimmed = before.trim_end();
                let start = trimmed
                    .rfind(char::is_whitespace)
                    .map_or(0, |i| i + 1);
                tab.other_text.drain(start..tab.other_cursor);
                tab.other_cursor = start;
                Outcome::Handled
            }
            KeyCode::Backspace => {
                if tab.other_cursor > 0 {
                    let prev = tab.other_text[..tab.other_cursor]
                        .char_indices()
                        .next_back()
                        .map_or(0, |(i, _)| i);
                    tab.other_text.drain(prev..tab.other_cursor);
                    tab.other_cursor = prev;
                }
                Outcome::Handled
            }
            KeyCode::Delete => {
                if tab.other_cursor < tab.other_text.len() {
                    let next = tab.other_text[tab.other_cursor..]
                        .chars()
                        .next()
                        .map_or(0, char::len_utf8);
                    tab.other_text.drain(tab.other_cursor..tab.other_cursor + next);
                }
                Outcome::Handled
            }
            KeyCode::Char(c) if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) => {
                let pos = tab.other_cursor.min(tab.other_text.len());
                tab.other_text.insert(pos, c);
                tab.other_cursor = pos + c.len_utf8();
                Outcome::Handled
            }
            _ => Outcome::Ignored,
        }
    }

    /// Build wrapped rows for the current tab's question text and each option (so `height` and
    /// `render` agree 100%).
    fn layout_rows(&self, width: usize) -> (Vec<Vec<Span<'static>>>, Vec<OptionLayout>) {
        let inner = width.saturating_sub(4).max(8);
        let tab = self.tab();
        let mut q_spans = vec![Span::styled(
            tab.spec.question.clone(),
            Style::new().fg(ink()).add_modifier(Modifier::BOLD),
        )];
        if tab.spec.multi_select {
            q_spans.push(Span::styled("  (pick any)", dim()));
        }
        let q_lines = wrap(&q_spans, inner);

        let max_label = tab
            .spec
            .options
            .iter()
            .map(|o| o.label.width())
            .max()
            .unwrap_or(6)
            .max("Other…".width())
            .min(inner / 2);

        let mut opts = Vec::with_capacity(tab.row_count());
        let multi = tab.spec.multi_select;
        let prefix_w = if multi { 9 } else { 5 }; // `❯ [✓] 1  ` vs `❯ 1  `
        let side_by_side = inner >= prefix_w + max_label + 20;

        for (i, opt) in tab.spec.options.iter().enumerate() {
            let desc_lines = match &opt.description {
                Some(d) if !side_by_side => {
                    wrap(&[Span::styled(d.clone(), muted())], inner.saturating_sub(prefix_w).max(8))
                }
                _ => Vec::new(),
            };
            opts.push(OptionLayout {
                idx: i,
                side_by_side,
                label_col: max_label,
                extra_desc: desc_lines,
            });
        }
        // Built-in "Other…" row
        opts.push(OptionLayout {
            idx: tab.other_index(),
            side_by_side,
            label_col: max_label,
            extra_desc: Vec::new(),
        });
        (q_lines, opts)
    }
}

struct OptionLayout {
    idx: usize,
    side_by_side: bool,
    label_col: usize,
    extra_desc: Vec<Vec<Span<'static>>>,
}

impl Component for QuestionPrompt {
    fn height(&mut self, width: u16, cx: &Cx) -> u16 {
        let (q_lines, opts) = self.layout_rows(width as usize);
        let opt_rows: usize = opts.iter().map(|o| 1 + o.extra_desc.len()).sum();
        // Top rule (1) + blank (1) + question + blank (1) + options + blank (1) + footer hint (1) + bottom rule (1)
        let wanted = 1 + 1 + q_lines.len() + 1 + opt_rows + 1 + 1 + 1;
        let cap = (cx.screen_height / 2).max(9) as usize;
        wanted.min(cap).max(7) as u16
    }

    fn render(&mut self, area: Rect, canvas: &mut Canvas, _cx: &Cx) {
        self.tab_hits.clear();
        self.option_hits.clear();
        self.submit_hit = None;
        self.skip_hit = None;
        if area.height < 4 || area.width < 16 {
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
            let mut col = area.x + hdr.iter().map(|s| s.content.width()).sum::<usize>() as u16;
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
            vec![Span::styled("type your answer · ↵ confirm · esc back", dim())]
        } else if is_multi {
            let mut s = format!("↑↓ move · space toggle · 1–{n_opts} toggle · ↵ confirm");
            if self.tabs.len() > 1 {
                s.push_str(" · ←→ tabs");
            }
            vec![Span::styled(s, dim())]
        } else {
            let mut s = format!("↑↓ move · 1–{n_opts} pick · ↵ confirm");
            if self.tabs.len() > 1 {
                s.push_str(" · ←→ tabs");
            }
            vec![Span::styled(s, dim())]
        };
        let skip_label = "esc skip";
        let hint_w = area.width.saturating_sub(4) as usize;
        let used_w: usize = hint_spans.iter().map(|s| s.content.width()).sum();
        if used_w + skip_label.len() + 3 <= hint_w {
            hint_spans.push(Span::styled(" · ", rule()));
            let x0 = area.x + 2 + (used_w + 3) as u16;
            let x1 = x0 + skip_label.len() as u16;
            self.skip_hit = Some((hint_y, x0, x1));
            hint_spans.push(Span::styled(skip_label, dim()));
        }
        Line::from(truncate(hint_spans, hint_w))
            .render(Rect::new(area.x + 2, hint_y, area.width.saturating_sub(4), 1), canvas.buf);

        // Right-aligned clickable confirm pill when multi-select or multi-question.
        if !self.editing_other && (is_multi || self.tabs.len() > 1) {
            let btn = if self.active + 1 < self.tabs.len() && !self.tabs.iter().all(|t| t.answered) {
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

        // 2. Question prompt + options in the interior `[area.y + 2 .. hint_y - 1]`.
        let body_top = area.y + 2;
        let body_bottom = hint_y.saturating_sub(1);
        if body_top >= body_bottom {
            return;
        }
        let (q_lines, opts) = self.layout_rows(w);
        let mut y = body_top;
        for row in q_lines {
            if y >= body_bottom {
                break;
            }
            Line::from(truncate(row, hint_w))
                .render(Rect::new(area.x + 2, y, area.width.saturating_sub(4), 1), canvas.buf);
            y += 1;
        }
        if y < body_bottom {
            y += 1; // breathing room between question and options
        }

        let mut option_hits = Vec::new();
        {
            let tab = self.tab();
            let multi = tab.spec.multi_select;
            let other_idx = tab.other_index();
            let editing_other = self.editing_other;

            for ol in opts {
                if y >= body_bottom {
                    break;
                }
                let row_start = y;
                let active = ol.idx == tab.cursor;
                let checked = if ol.idx == other_idx {
                    !tab.other_text.trim().is_empty()
                } else {
                    tab.selected.contains(&ol.idx)
                };

                if active {
                    let highlight_h = (1 + ol.extra_desc.len() as u16).min(body_bottom - y);
                    canvas.buf.set_style(
                        Rect::new(area.x, y, area.width, highlight_h),
                        Style::new().bg(paper()),
                    );
                }

                let num = ol.idx + 1;
                let mut spans = vec![Span::styled(if active { "❯ " } else { "  " }, accent())];
                if multi {
                    let box_str = if checked { "[✓] " } else { "[ ] " };
                    let box_color = if checked { green() } else { dim() };
                    spans.push(Span::styled(box_str, box_color));
                } else if checked {
                    spans.push(Span::styled("✓ ", green()));
                }
                spans.push(Span::styled(
                    format!("{num}  "),
                    if active { accent() } else { dim() },
                ));

                if ol.idx == other_idx {
                    if editing_other {
                        let prefix_cols: usize = spans.iter().map(|s| s.content.width()).sum();
                        let label = "Other: ";
                        spans.push(Span::styled(label, muted()));
                        let text_start_x = area.x + 2 + (prefix_cols + label.width()) as u16;
                        let avail = area
                            .right()
                            .saturating_sub(2)
                            .saturating_sub(text_start_x) as usize;
                        let before_cursor = &tab.other_text[..tab.other_cursor.min(tab.other_text.len())];
                        let shown_text = if tab.other_text.is_empty() {
                            spans.push(Span::styled("type your answer…", dim()));
                            0u16
                        } else {
                            spans.push(Span::styled(tab.other_text.clone(), ink()));
                            before_cursor.width().min(avail.saturating_sub(1)) as u16
                        };
                        Line::from(truncate(spans, hint_w)).render(
                            Rect::new(area.x + 2, y, area.width.saturating_sub(4), 1),
                            canvas.buf,
                        );
                        let cx_pos = (text_start_x + shown_text).min(area.right().saturating_sub(2));
                        canvas.cursor = Some((cx_pos, y));
                    } else {
                        let label_style = if active {
                            Style::new().fg(ink()).add_modifier(Modifier::BOLD)
                        } else {
                            Style::new().fg(muted())
                        };
                        if !tab.other_text.trim().is_empty() {
                            spans.push(Span::styled("Other: ", muted()));
                            spans.push(Span::styled(tab.other_text.trim().to_owned(), label_style));
                        } else {
                            let pad = ol.label_col.saturating_sub("Other…".width());
                            spans.push(Span::styled("Other…", label_style));
                            if ol.side_by_side {
                                spans.push(Span::raw(" ".repeat(pad + 3)));
                                spans.push(Span::styled("Type your own answer", dim()));
                            }
                        }
                        Line::from(truncate(spans, hint_w)).render(
                            Rect::new(area.x + 2, y, area.width.saturating_sub(4), 1),
                            canvas.buf,
                        );
                    }
                } else {
                    let opt = &tab.spec.options[ol.idx];
                    let label_style = if active {
                        Style::new().fg(ink()).add_modifier(Modifier::BOLD)
                    } else {
                        Style::new().fg(ink())
                    };
                    spans.push(Span::styled(opt.label.clone(), label_style));
                    if ol.side_by_side
                        && let Some(desc) = &opt.description
                    {
                        let pad = ol.label_col.saturating_sub(opt.label.width());
                        spans.push(Span::raw(" ".repeat(pad + 3)));
                        spans.push(Span::styled(desc.clone(), muted()));
                    }
                    Line::from(truncate(spans, hint_w)).render(
                        Rect::new(area.x + 2, y, area.width.saturating_sub(4), 1),
                        canvas.buf,
                    );
                }
                y += 1;

                for extra in ol.extra_desc {
                    if y >= body_bottom {
                        break;
                    }
                    let indent = if multi { 9 } else { 5 };
                    let mut row = vec![Span::raw(" ".repeat(indent))];
                    row.extend(extra);
                    Line::from(truncate(row, hint_w)).render(
                        Rect::new(area.x + 2, y, area.width.saturating_sub(4), 1),
                        canvas.buf,
                    );
                    y += 1;
                }
                option_hits.push((row_start, y, ol.idx));
            }
        }
        self.option_hits = option_hits;
    }

    fn key(&mut self, key: &KeyEvent, _cx: &Cx) -> Outcome {
        if self.editing_other {
            return self.key_editing_other(key);
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        match key.code {
            KeyCode::Up | KeyCode::Char('k') if !ctrl && !alt && !shift => {
                let tab = self.tab_mut();
                if tab.cursor > 0 {
                    tab.cursor -= 1;
                } else {
                    tab.cursor = tab.row_count().saturating_sub(1);
                }
                Outcome::Handled
            }
            KeyCode::Down | KeyCode::Char('j') if !ctrl && !alt && !shift => {
                let tab = self.tab_mut();
                tab.cursor = (tab.cursor + 1) % tab.row_count();
                Outcome::Handled
            }
            KeyCode::Left | KeyCode::BackTab if self.tabs.len() > 1 => {
                self.active = if self.active == 0 {
                    self.tabs.len() - 1
                } else {
                    self.active - 1
                };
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
            KeyCode::Char(c)
                if !ctrl
                    && !alt
                    && self.tab().cursor == self.tab().other_index() =>
            {
                self.editing_other = true;
                let tab = self.tab_mut();
                let pos = tab.other_cursor.min(tab.other_text.len());
                tab.other_text.insert(pos, c);
                tab.other_cursor = pos + c.len_utf8();
                Outcome::Handled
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
                    QuestionOption { label: "OAuth".into(), description: None },
                    QuestionOption { label: "API keys".into(), description: None },
                ],
            },
        ]
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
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
            assert_eq!(q.key_editing_other(&key(KeyCode::Char(c))), Outcome::Handled);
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
