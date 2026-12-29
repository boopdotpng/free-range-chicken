//! `/model`: compact bottom-anchored picker for model and reasoning effort together.
//! ↑↓ choose model, ←→ choose effort for that model, Enter applies both, Esc cancels.
use super::theme::{accent, chip, dim, ink, muted, paper, rule, straw};
use super::wrap::truncate;
use super::{Action, Canvas, Component, Cx, Outcome, Overlay};
use chicken_core::types::ReasoningEffort;
use chicken_view::models::{Picker, context_label, efforts};
use crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Widget};

pub struct ModelList {
    pub picker: Picker,
    /// The effort currently staged in the picker (clamped per highlighted model when displayed).
    pub effort: ReasoningEffort,
}

impl ModelList {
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

impl Component for ModelList {
    fn render(&mut self, area: Rect, canvas: &mut Canvas, _cx: &Cx) {
        if area.width < 28 || area.height < 6 {
            return;
        }
        let p = &self.picker;
        let max_list = area.height.saturating_sub(6) as usize;
        let list_rows = p.models.len().min(max_list).max(1);
        // Bottom-anchored compact panel: rule + title + blank + models + blank + effort + hint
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

        // Effort selector row for the highlighted model.
        let effort_y = panel.y + 2 + list_rows as u16 + 1;
        if let Some(m) = p.chosen() {
            let levels = efforts(m);
            let selected_e = m.clamp_effort(self.effort);
            let mut espans = vec![Span::styled("  Effort   ", dim())];
            for (idx, &e) in levels.iter().enumerate() {
                if idx > 0 {
                    espans.push(Span::raw("  "));
                }
                let on = e == selected_e;
                if on {
                    espans.push(Span::styled(
                        format!(" {} {} ", effort_pip(e), e.as_wire()),
                        Style::new()
                            .fg(accent())
                            .bg(paper())
                            .add_modifier(Modifier::BOLD),
                    ));
                } else {
                    espans.push(Span::styled(
                        format!("{} {}", effort_pip(e), e.as_wire()),
                        dim(),
                    ));
                }
            }
            Line::from(truncate(espans, width)).render(row(effort_y - panel.y), canvas.buf);
        }

        // Footer key hint.
        let hint_y = panel.height.saturating_sub(1);
        Line::styled("↑↓ model · ←→ effort · ↵ apply · esc cancel", dim())
            .render(row(hint_y), canvas.buf);
    }

    fn key(&mut self, key: &KeyEvent, _cx: &Cx) -> Outcome {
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

impl Overlay for ModelList {}
