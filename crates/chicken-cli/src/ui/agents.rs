//! Subagents: the Ctrl+T list of every subagent at any depth, and the header of one
//! subagent's view (a pushed pane that reuses the transcript and composer).
use super::theme::{accent, chip, dim, failed, ink, muted, paper, rule};
use super::wrap::truncate;
use super::{Action, Canvas, Component, Cx, Outcome, Overlay};
use chicken_view::format::{duration, one_line};
use chicken_view::{AgentStatus, AgentView};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Widget};
use std::time::Instant;

/// `working · 12 steps · reading cache.rs · 34s`: the facts shown for an agent in the list
/// and in its view's header.
pub fn facts(agent: &AgentView, now: Instant) -> Vec<Span<'static>> {
    let status = agent.status();
    let color = match status {
        AgentStatus::Running => accent(),
        AgentStatus::Failed(_) => failed(),
        _ => muted(),
    };
    let label = match &status {
        AgentStatus::Failed(e) => format!("failed: {}", one_line(e, 60)),
        s => s.label().to_owned(),
    };
    let n = agent.steps();
    let mut rest = format!(" · {n} step{}", if n == 1 { "" } else { "s" });
    if status == AgentStatus::Running
        && let Some(doing) = agent.doing()
    {
        rest.push_str(&format!(" · {doing}"));
    }
    if let Some(t) = agent.elapsed(now) {
        rest.push_str(&format!(" · {}", duration(t.as_secs() * 1000)));
    }
    vec![Span::styled(label, color), Span::styled(rest, muted())]
}

/// Ctrl+T: every subagent with its status. Enter opens one, `s` stops its turn, `x` closes it
/// (asks first), `o` continues a closed one as its own thread.
#[derive(Default)]
pub struct AgentList {
    selected: usize,
    /// Activity ID waiting for a second `x`.
    confirm: Option<String>,
}

impl AgentList {
    fn selected<'a>(&self, cx: &Cx<'a>) -> Option<&'a AgentView> {
        let all = cx.root.all_agents();
        let i = self.selected.min(all.len().checked_sub(1)?);
        Some(all[i].1)
    }
}

impl Component for AgentList {
    fn render(&mut self, area: Rect, canvas: &mut Canvas, cx: &Cx) {
        if area.width < 24 || area.height < 5 {
            return;
        }
        let all = cx.root.all_agents();
        self.selected = self.selected.min(all.len().saturating_sub(1));
        let max_list = area.height.saturating_sub(4) as usize;
        let list_rows = all.len().max(1).min(max_list);
        // Compact bottom-anchored panel matching `/model`: top rule + blank + rows + blank + hint.
        let panel_h = (list_rows as u16 + 4).min(area.height);
        let panel = Rect::new(area.x, area.bottom() - panel_h, area.width, panel_h);
        canvas.overlay_rect = Some(panel);
        Clear.render(panel, canvas.buf);

        let row = |i: u16| Rect::new(panel.x + 2, panel.y + i, panel.width.saturating_sub(4), 1);
        let width = panel.width.saturating_sub(4) as usize;

        // Top separator rule with inline title.
        Span::styled("─".repeat(panel.width as usize), rule())
            .render(Rect::new(panel.x, panel.y, panel.width, 1), canvas.buf);
        Line::from(vec![
            Span::styled("─ ", rule()),
            Span::styled(
                "The flock ",
                Style::new().fg(accent()).add_modifier(Modifier::BOLD),
            ),
        ])
        .render(Rect::new(panel.x, panel.y, panel.width.saturating_sub(2), 1), canvas.buf);

        if all.is_empty() {
            Span::styled("  No chicks yet", muted()).render(row(2), canvas.buf);
        }
        let start = self
            .selected
            .saturating_sub(list_rows.saturating_sub(1))
            .min(all.len().saturating_sub(list_rows));
        let name_w = all
            .iter()
            .map(|(d, a)| d * 2 + a.chick_title().chars().count())
            .max()
            .unwrap_or(0)
            .min(30);
        for (i, (depth, agent)) in all.iter().enumerate().skip(start).take(list_rows) {
            let active = i == self.selected;
            let sy = panel.y + 2 + (i - start) as u16;
            if active {
                canvas
                    .buf
                    .set_style(Rect::new(panel.x, sy, panel.width, 1), Style::new().bg(paper()));
            }
            let name = format!("{}{}", "  ".repeat(*depth), agent.chick_title());
            let mut spans = vec![
                Span::styled(if active { "❯ " } else { "  " }, accent()),
                Span::styled(
                    format!("{name:<name_w$}  "),
                    if active {
                        Style::new().fg(ink()).add_modifier(Modifier::BOLD)
                    } else {
                        Style::new().fg(chip())
                    },
                ),
            ];
            spans.extend(facts(agent, cx.now));
            let mut line = Line::from(truncate(spans, width));
            if active {
                line = line.style(Style::new().bg(paper()));
            }
            line.render(Rect::new(panel.x + 2, sy, width as u16, 1), canvas.buf);
        }
        let hint = match (&self.confirm, self.selected(cx)) {
            (Some(_), Some(agent)) => Line::from(vec![
                Span::styled(format!("Close {} for good? ", agent.chick_title()), accent()),
                Span::styled("x to confirm · esc to cancel", muted()),
            ]),
            (_, Some(agent)) => {
                let mut keys = vec!["↵ open"];
                match agent.status() {
                    AgentStatus::Running => keys.extend(["s stop", "x close"]),
                    AgentStatus::Closed if agent.session_id.is_some() => {
                        keys.push("o open as its own thread")
                    }
                    AgentStatus::Closed => {}
                    _ => keys.push("x close"),
                }
                keys.push("esc back");
                Line::styled(keys.join(" · "), dim())
            }
            (_, None) => Line::styled("esc back", dim()),
        };
        hint.render(row(panel.height.saturating_sub(1)), canvas.buf);
    }

    fn key(&mut self, key: &KeyEvent, cx: &Cx) -> Outcome {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && key.code != KeyCode::Char('t') {
            // Ctrl+C / Ctrl+D still reach the app.
            return Outcome::Ignored;
        }
        let selected = self.selected(cx);
        let id = selected.map(|a| a.activity_id.clone());
        if self.confirm.is_some() {
            let confirmed = matches!(key.code, KeyCode::Char('x' | 'y') | KeyCode::Enter);
            let target = self.confirm.take();
            return match target.filter(|_| confirmed) {
                Some(id) => Outcome::Act(Action::CloseAgent(id)),
                None => Outcome::Handled,
            };
        }
        let status = selected.map(AgentView::status);
        match key.code {
            KeyCode::Esc | KeyCode::Char('q' | 't') => return Outcome::Act(Action::Back),
            KeyCode::Up | KeyCode::Char('k') => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => self.selected += 1,
            KeyCode::Enter => {
                if let Some(id) = id {
                    return Outcome::Act(Action::OpenAgent(id));
                }
            }
            KeyCode::Char('s') if status == Some(AgentStatus::Running) => {
                if let Some(id) = id {
                    return Outcome::Act(Action::StopAgent(id));
                }
            }
            KeyCode::Char('x') if status.is_some() && status != Some(AgentStatus::Closed) => {
                self.confirm = id;
            }
            KeyCode::Char('o') if status == Some(AgentStatus::Closed) => {
                if let Some(sid) = selected.and_then(|a| a.session_id.clone()) {
                    return Outcome::Act(Action::OpenThread(sid));
                }
            }
            _ => {}
        }
        Outcome::Handled
    }
}

impl Overlay for AgentList {}

/// The top row of a subagent's view: name, status, and its task on one line.
pub struct AgentHeader;

impl Component for AgentHeader {
    fn height(&mut self, _width: u16, cx: &Cx) -> u16 {
        if cx.agent.is_some() { 2 } else { 0 }
    }

    fn render(&mut self, area: Rect, canvas: &mut Canvas, cx: &Cx) {
        let Some(agent) = cx.agent else { return };
        if area.height == 0 || area.width < 4 {
            return;
        }
        let width = area.width as usize - 2;
        let mut spans = vec![
            Span::styled("◆ ", chip()),
            Span::styled(agent.chick_title(), chip()).bold(),
            Span::styled(" · ", muted()),
        ];
        spans.extend(facts(agent, cx.now));
        spans.push(Span::styled(
            format!("  {}", one_line(&agent.task, 200)),
            dim(),
        ));
        Line::from(truncate(spans, width))
            .render(Rect::new(area.x + 1, area.y, area.width - 2, 1), canvas.buf);
        if area.height > 1 {
            Span::styled("─".repeat(area.width as usize), rule())
                .render(Rect::new(area.x, area.y + 1, area.width, 1), canvas.buf);
        }
    }
}
