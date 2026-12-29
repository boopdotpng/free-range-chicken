//! `/model`: compact bottom-anchored picker for model and reasoning effort together.
//! ↑↓ choose model, ←→ choose effort for that model, Enter applies both, Esc cancels.
use super::theme::{accent, chip, dim, ink, muted, paper, rule, straw};
use super::wrap::truncate;
use super::{Action, Canvas, Component, Cx, Outcome, Overlay};
use chicken_core::types::ReasoningEffort;
use chicken_view::models::{Picker, context_label, efforts};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Widget};

pub struct ModelList {
    pub picker: Picker,
    /// The effort currently staged in the picker (clamped per highlighted model when displayed).
    pub effort: ReasoningEffort,
    /// Clickable model rows: `(screen_row, model_index)`.
    model_hits: Vec<(u16, usize)>,
    /// Clickable effort pills: `(screen_row, x0, x1, effort)`.
    effort_hits: Vec<(u16, u16, u16, ReasoningEffort)>,
}

impl ModelList {
    pub fn new(picker: Picker, effort: ReasoningEffort) -> Self {
        Self {
            picker,
            effort,
            model_hits: Vec::new(),
            effort_hits: Vec::new(),
        }
    }

    fn active_effort(&self) -> ReasoningEffort {
        match self.picker.chosen() {
            Some(m) => m.clamp_effort(self.effort),
            None => self.effort,
        }
    }

    fn step_effort(&mut self, delta: isize) {
        let Some(m) = self.picker.chosen() else { return };
        let levels = efforts(m);
        if levels.is_empty() {
            return;
        }
        let cur = m.clamp_effort(self.effort);
        let idx = levels.iter().position(|&e| e == cur).unwrap_or(0) as isize;
        let next = (idx + delta).clamp(0, levels.len() as isize - 1) as usize;
        self.effort = levels[next];
    }
}

fn effort_pip(e: ReasoningEffort) -> &'static str {
    match e {
        ReasoningEffort::Low => "○",
        ReasoningEffort::Medium => "◐",
        ReasoningEffort::High => "◕",
        ReasoningEffort::Xhigh => "●",
        ReasoningEffort::Max | ReasoningEffort::Ultra | ReasoningEffort::Persistent => "◉",
    }
}

fn effort_short(e: ReasoningEffort, compact: bool) -> &'static str {
    if compact && e == ReasoningEffort::Medium {
        "med"
    } else {
        e.as_wire()
    }
}

impl Component for ModelList {
    fn render(&mut self, area: Rect, canvas: &mut Canvas, _cx: &Cx) {
        self.model_hits.clear();
        self.effort_hits.clear();
        if area.width < 12 || area.height < 2 {
            return;
        }
        if area.width < 28 || area.height < 6 {
            let panel_h = 2u16.min(area.height);
            let panel = Rect::new(area.x, area.bottom() - panel_h, area.width, panel_h);
            canvas.overlay_rect = Some(panel);
            Clear.render(panel, canvas.buf);
            Line::styled("Model & effort (widen)", accent())
                .render(Rect::new(panel.x + 1, panel.y, panel.width.saturating_sub(2), 1), canvas.buf);
            if panel_h > 1 {
                Line::styled("esc back", dim())
                    .render(Rect::new(panel.x + 1, panel.y + 1, panel.width.saturating_sub(2), 1), canvas.buf);
            }
            return;
        }
        let p = &self.picker;
        let max_list = area.height.saturating_sub(6) as usize;
        let list_rows = p.models.len().min(max_list).max(1);
        // Bottom-anchored compact panel: rule + blank + models + blank + effort + hint
        let panel_h = (list_rows as u16 + 6).min(area.height);
        let panel = Rect::new(area.x, area.bottom() - panel_h, area.width, panel_h);
        canvas.overlay_rect = Some(panel);
        Clear.render(panel, canvas.buf);

        let row = |i: u16| Rect::new(panel.x + 2, panel.y + i, panel.width.saturating_sub(4), 1);
        let width = panel.width.saturating_sub(4) as usize;

        // Top separator rule with inline title.
        let rule_fill = "─".repeat(panel.width as usize);
        Span::styled(rule_fill, rule()).render(Rect::new(panel.x, panel.y, panel.width, 1), canvas.buf);
        Line::from(vec![
            Span::styled("─ ", rule()),
            Span::styled("Model & effort ", Style::new().fg(accent()).add_modifier(Modifier::BOLD)),
        ])
        .render(Rect::new(panel.x, panel.y, panel.width.saturating_sub(2), 1), canvas.buf);

        let start = p
            .selected
            .saturating_sub(list_rows.saturating_sub(1))
            .min(p.models.len().saturating_sub(list_rows));
        let name_w = p
            .models
            .iter()
            .map(|m| m.display_name.chars().count())
            .max()
            .unwrap_or(0);

        for (i, m) in p.models.iter().enumerate().skip(start).take(list_rows) {
            let active = i == p.selected;
            let current = p.is_current(i);
            let sy = panel.y + 2 + (i - start) as u16;
            self.model_hits.push((sy, i));
            if active {
                canvas
                    .buf
                    .set_style(Rect::new(panel.x, sy, panel.width, 1), Style::new().bg(paper()));
            }
            let mut spans = vec![
                Span::styled(if active { "❯ " } else { "  " }, accent()),
                Span::styled(if current { "● " } else { "  " }, straw()),
                Span::styled(
                    format!("{:<name_w$}  ", m.display_name),
                    if active {
                        Style::new().fg(ink()).add_modifier(Modifier::BOLD)
                    } else {
                        Style::new().fg(muted())
                    },
                ),
                Span::styled(format!("{:>4}", context_label(m.context_window)), dim()),
            ];
            if m.accepts("audio") {
                spans.push(Span::styled("  audio", chip()));
            }
            if !m.accepts("image") {
                spans.push(Span::styled("  no images", dim()));
            }
            let mut line = Line::from(truncate(spans, width));
            if active {
                line = line.style(Style::new().bg(paper()));
            }
            line.render(Rect::new(panel.x + 2, sy, width as u16, 1), canvas.buf);
        }

        // Effort selector row for the highlighted model (adapts spacing on narrow panes so
        // all levels including `max` stay visible).
        let effort_y = panel.y + 2 + list_rows as u16 + 1;
        if let Some(m) = p.chosen() {
            let levels = efforts(m);
            let selected_e = m.clamp_effort(self.effort);
            let compact = width < 56;
            let prefix = if width < 44 {
                ""
            } else if compact {
                "Effort "
            } else {
                "  Effort   "
            };
            let gap = if compact { " " } else { "  " };
            let mut espans = Vec::new();
            let mut cursor_x = panel.x + 2;
            if !prefix.is_empty() {
                espans.push(Span::styled(prefix, dim()));
                cursor_x += prefix.chars().count() as u16;
            }
            for (idx, &e) in levels.iter().enumerate() {
                if idx > 0 {
                    espans.push(Span::raw(gap));
                    cursor_x += gap.len() as u16;
                }
                let on = e == selected_e;
                let text = if on {
                    format!(" {} {} ", effort_pip(e), effort_short(e, compact))
                } else {
                    format!("{} {}", effort_pip(e), effort_short(e, compact))
                };
                let w = unicode_width::UnicodeWidthStr::width(text.as_str()) as u16;
                self.effort_hits.push((effort_y, cursor_x, cursor_x + w, e));
                cursor_x += w;
                if on {
                    espans.push(Span::styled(
                        text,
                        Style::new()
                            .fg(accent())
                            .bg(paper())
                            .add_modifier(Modifier::BOLD),
                    ));
                } else {
                    espans.push(Span::styled(text, dim()));
                }
            }
            Line::from(truncate(espans, width)).render(row(effort_y - panel.y), canvas.buf);
        }

        // Footer key hint.
        let hint_y = panel.height.saturating_sub(1);
        Line::from(truncate(
            vec![Span::styled("↑↓ model · ←→ effort · ↵ apply · esc cancel", dim())],
            width,
        ))
        .render(row(hint_y), canvas.buf);
    }

    fn key(&mut self, key: &KeyEvent, _cx: &Cx) -> Outcome {
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            return Outcome::Ignored;
        }
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => self.picker.up(),
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => self.picker.down(),
            KeyCode::Left | KeyCode::Char('h') => self.step_effort(-1),
            KeyCode::Right | KeyCode::Char('l') => self.step_effort(1),
            KeyCode::Enter => {
                let effort = self.active_effort();
                return Outcome::Act(match self.picker.chosen() {
                    Some(m) => Action::PickModel(m.clone(), effort),
                    None => Action::Back,
                });
            }
            KeyCode::Esc | KeyCode::Char('q') => return Outcome::Act(Action::Back),
            _ => {}
        }
        Outcome::Handled
    }
}

impl Overlay for ModelList {
    fn click(&mut self, col: u16, row: u16) -> Outcome {
        if let Some(&(_, _, _, effort)) = self
            .effort_hits
            .iter()
            .find(|(y, x0, x1, _)| *y == row && col >= *x0 && col < *x1)
        {
            self.effort = effort;
            return Outcome::Handled;
        }
        if let Some(&(_, idx)) = self.model_hits.iter().find(|(y, _)| *y == row) {
            if self.picker.selected == idx {
                let effort = self.active_effort();
                return Outcome::Act(match self.picker.chosen() {
                    Some(m) => Action::PickModel(m.clone(), effort),
                    None => Action::Back,
                });
            }
            self.picker.selected = idx;
            return Outcome::Handled;
        }
        Outcome::Ignored
    }
}
