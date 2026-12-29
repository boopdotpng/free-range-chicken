//! Subagents: a persistent dock directly underneath the composer (Claude Code style) listing
//! `main` and every chick so you can arrow-navigate (`↓`) or click straight into any chat,
//! plus the header bar shown at the top of a chick's chat view.
use super::status::BOTTOM_INSET;
use super::theme::{accent, chip, dim, failed, ink, muted, paper, pulse_chick, rule};
use super::wrap::truncate;
use super::{Action, Canvas, Component, Cx, Outcome};
use chicken_view::format::{one_line, took_suffix};
use chicken_view::{AgentStatus, AgentView};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;
use std::sync::OnceLock;
use std::time::Instant;

/// Maximum chat rows (`main` + chicks) shown in the dock before scrolling.
const MAX_DOCK_ROWS: usize = 6;

fn anim_epoch(now: Instant) -> Instant {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    *EPOCH.get_or_init(|| now)
}

/// Display label with wire ID when nicknamed (`Pip (agent-1)`), so model prose referencing
/// `agent-1` maps cleanly to the chick.
fn chick_label(agent: &AgentView) -> (String, Option<String>) {
    let nick = agent.chick_title();
    let wire = (!agent.name.is_empty() && agent.name != nick).then(|| format!(" ({})", agent.name));
    (nick, wire)
}

/// `working · 12 steps · reading cache.rs · 34s`: the facts shown for an agent in its header.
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
    if !matches!(status, AgentStatus::Closed)
        && let Some(t) = agent.elapsed(now)
    {
        rest.push_str(&took_suffix(t.as_millis() as u64));
    }
    vec![Span::styled(label, color), Span::styled(rest, muted())]
}

/// Persistent subagent dock directly below the composer/status bar.
/// Shows `main` plus every subagent; `↓` from the composer focuses it, `↑↓` select, `↵`
/// switches straight into that chat's composer, `s` stops, `x` closes, clicks switch immediately.
#[derive(Default)]
pub struct AgentDock {
    pub focused: bool,
    selected: usize,
    /// Activity ID waiting for a second `x` to close.
    confirm: Option<String>,
    /// Clickable rows drawn last frame: `(screen_row, None = main | Some(activity_id))`.
    hits: Vec<(u16, Option<String>)>,
}

impl AgentDock {
    /// Focus the dock, highlighting the first chick when currently on `main`, or the current
    /// chick when already inside one.
    pub fn focus(&mut self, cx: &Cx) {
        let all = cx.root.all_agents();
        if all.is_empty() {
            self.focused = false;
            return;
        }
        self.focused = true;
        self.confirm = None;
        self.selected = match cx.agent {
            Some(cur) => all
                .iter()
                .position(|(_, a)| a.activity_id == cur.activity_id)
                .map_or(0, |i| i + 1),
            None => 1,
        };
    }

    pub fn unfocus(&mut self) {
        self.focused = false;
        self.confirm = None;
    }

    /// Clicking any row in the dock immediately switches to `main` or that chick.
    pub fn click(&mut self, row: u16) -> Outcome {
        let Some((_, target)) = self.hits.iter().find(|(y, _)| *y == row).cloned() else {
            return Outcome::Ignored;
        };
        self.unfocus();
        match target {
            None => Outcome::Act(Action::SelectMain),
            Some(id) => Outcome::Act(Action::OpenAgent(id)),
        }
    }
}

impl Component for AgentDock {
    fn height(&mut self, _width: u16, cx: &Cx) -> u16 {
        let n = cx.root.all_agents().len();
        if n == 0 {
            self.focused = false;
            self.confirm = None;
            return 0;
        }
        let rows = (1 + n).min(MAX_DOCK_ROWS) as u16;
        let extra = u16::from(self.confirm.is_some());
        // 1 blank row separating the status bar from the dock, then rows, plus optional confirm.
        1 + rows + extra
    }

    fn render(&mut self, area: Rect, canvas: &mut Canvas, cx: &Cx) {
        self.hits.clear();
        let all = cx.root.all_agents();
        if all.is_empty() || area.height < 2 || area.width <= BOTTOM_INSET * 2 + 6 {
            return;
        }
        if self.focused {
            canvas.cursor = None;
        }
        let total = 1 + all.len();
        self.selected = self.selected.min(total - 1);
        let active_idx = match cx.agent {
            Some(cur) => all
                .iter()
                .position(|(_, a)| a.activity_id == cur.activity_id)
                .map_or(0, |i| i + 1),
            None => 0,
        };
        let confirm_row = u16::from(self.confirm.is_some());
        let avail_rows = area.height.saturating_sub(1 + confirm_row).min(MAX_DOCK_ROWS as u16) as usize;
        if avail_rows == 0 {
            return;
        }
        let anchor = if self.focused { self.selected } else { active_idx };
        let start = anchor
            .saturating_sub(avail_rows.saturating_sub(1))
            .min(total.saturating_sub(avail_rows));

        let x = area.x + BOTTOM_INSET;
        let width = area.width.saturating_sub(BOTTOM_INSET * 2) as usize;
        let chick_pulse = pulse_chick(anim_epoch(cx.now), cx.now, cx.reduced_motion);

        // Column width for the name column so chick task summaries align neatly.
        let name_col_w = all
            .iter()
            .map(|(d, a)| {
                let (nick, wire) = chick_label(a);
                d * 2 + nick.chars().count() + wire.as_ref().map_or(0, |w| w.chars().count())
            })
            .max()
            .unwrap_or(4)
            .clamp(4, 24);

        for slot in 0..avail_rows {
            let idx = start + slot;
            if idx >= total {
                break;
            }
            let sy = area.y + 1 + slot as u16;
            let is_active = idx == active_idx;
            let is_sel = self.focused && idx == self.selected;
            if is_sel {
                canvas
                    .buf
                    .set_style(Rect::new(area.x, sy, area.width, 1), Style::new().bg(paper()));
            }

            let (target_id, left_spans, right_spans) = if idx == 0 {
                let dot_color = if is_active {
                    accent()
                } else if cx.root.is_running() {
                    accent()
                } else {
                    dim()
                };
                let dot = if is_active { "● " } else { "○ " };
                let name_style = if is_active || is_sel {
                    Style::new().fg(ink()).add_modifier(Modifier::BOLD)
                } else {
                    Style::new().fg(muted())
                };
                let left = vec![
                    Span::styled(dot, dot_color),
                    Span::styled("main", name_style),
                ];
                let right = if let Some(turn) = &cx.root.turn {
                    let ms = cx.now.saturating_duration_since(turn.started).as_millis() as u64;
                    vec![
                        Span::styled("working", accent()),
                        Span::styled(took_suffix(ms), dim()),
                    ]
                } else {
                    Vec::new()
                };
                (None, left, right)
            } else {
                let (depth, agent) = all[idx - 1];
                let status = agent.status();
                let dot = if is_active { "● " } else { "○ " };
                let dot_color = match status {
                    AgentStatus::Running => chick_pulse,
                    AgentStatus::Failed(_) => failed(),
                    _ if is_active => chip(),
                    _ => dim(),
                };
                let (nick, wire) = chick_label(agent);
                let indent = "  ".repeat(depth);
                let name_style = if is_active || is_sel {
                    Style::new().fg(ink()).add_modifier(Modifier::BOLD)
                } else if matches!(status, AgentStatus::Failed(_)) {
                    Style::new().fg(failed())
                } else {
                    Style::new().fg(muted())
                };
                let used = indent.len()
                    + nick.chars().count()
                    + wire.as_ref().map_or(0, |w| w.chars().count());
                let pad = " ".repeat(name_col_w.saturating_sub(used) + 2);
                let mut left = vec![
                    Span::styled(dot, dot_color),
                    Span::styled(format!("{indent}{nick}"), name_style),
                ];
                if let Some(w) = wire {
                    left.push(Span::styled(w, dim()));
                }
                let task = one_line(&agent.task, 120);
                if !task.is_empty() {
                    left.push(Span::raw(pad));
                    left.push(Span::styled(
                        task,
                        if is_active || is_sel { muted() } else { dim() },
                    ));
                }
                let right = dock_status(agent, cx.now);
                (Some(agent.activity_id.clone()), left, right)
            };

            self.hits.push((sy, target_id));

            let right_w: usize = right_spans
                .iter()
                .map(|s| unicode_width::UnicodeWidthStr::width(s.content.as_ref()))
                .sum();
            let left_room = if right_w > 0 {
                width.saturating_sub(right_w + 2).max(8)
            } else {
                width
            };
            let left_trimmed = truncate(left_spans, left_room);
            let left_w: usize = left_trimmed
                .iter()
                .map(|s| unicode_width::UnicodeWidthStr::width(s.content.as_ref()))
                .sum();

            let mut row_spans = left_trimmed;
            if right_w > 0 && left_w + right_w < width {
                row_spans.push(Span::raw(" ".repeat(width - left_w - right_w)));
                row_spans.extend(right_spans);
            }
            let mut line = Line::from(row_spans);
            if is_sel {
                line = line.style(Style::new().bg(paper()));
            }
            line.render(Rect::new(x, sy, width as u16, 1), canvas.buf);
        }

        if let Some(id) = &self.confirm {
            let title = cx
                .root
                .find_agent(id)
                .map(AgentView::chick_title)
                .unwrap_or_else(|| "chick".into());
            let sy = area.y + area.height - 1;
            let line = Line::from(truncate(
                vec![
                    Span::styled(format!("Close {title} for good? "), accent()),
                    Span::styled("x to confirm · esc cancel", muted()),
                ],
                width,
            ));
            line.render(Rect::new(x, sy, width as u16, 1), canvas.buf);
        }
    }

    fn key(&mut self, key: &KeyEvent, cx: &Cx) -> Outcome {
        if !self.focused {
            return Outcome::Ignored;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && key.code != KeyCode::Char('t') {
            return Outcome::Ignored;
        }
        if let Some(target) = self.confirm.take() {
            return if matches!(key.code, KeyCode::Char('x' | 'y') | KeyCode::Enter) {
                Outcome::Act(Action::CloseAgent(target))
            } else {
                Outcome::Handled
            };
        }
        let all = cx.root.all_agents();
        let total = 1 + all.len();
        self.selected = self.selected.min(total.saturating_sub(1));
        let selected_agent = self.selected.checked_sub(1).and_then(|i| all.get(i)).map(|(_, a)| *a);
        match key.code {
            KeyCode::Esc | KeyCode::Tab | KeyCode::Char('q') => {
                return Outcome::Act(Action::UnfocusDock);
            }
            KeyCode::Char('t') if ctrl => return Outcome::Act(Action::UnfocusDock),
            KeyCode::Up | KeyCode::Char('k') => {
                if self.selected == 0 {
                    return Outcome::Act(Action::UnfocusDock);
                }
                self.selected -= 1;
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if self.selected + 1 < total {
                    self.selected += 1;
                }
            }
            KeyCode::Enter => {
                self.unfocus();
                return match selected_agent {
                    None => Outcome::Act(Action::SelectMain),
                    Some(a) => Outcome::Act(Action::OpenAgent(a.activity_id.clone())),
                };
            }
            KeyCode::Char('s') => match selected_agent {
                None if cx.root.is_running() => return Outcome::Act(Action::StopMain),
                Some(a) if a.status() == AgentStatus::Running => {
                    return Outcome::Act(Action::StopAgent(a.activity_id.clone()));
                }
                _ => {}
            },
            KeyCode::Char('x') => {
                if let Some(a) = selected_agent
                    && a.status() != AgentStatus::Closed
                {
                    self.confirm = Some(a.activity_id.clone());
                }
            }
            KeyCode::Char('o') => {
                if let Some(a) = selected_agent
                    && a.status() == AgentStatus::Closed
                    && let Some(sid) = a.session_id.clone()
                {
                    self.unfocus();
                    return Outcome::Act(Action::OpenThread(sid));
                }
            }
            _ => {}
        }
        Outcome::Handled
    }
}

/// Compact right-aligned status for one chick row in the dock.
fn dock_status(agent: &AgentView, now: Instant) -> Vec<Span<'static>> {
    let status = agent.status();
    match &status {
        AgentStatus::Running => {
            let mut spans = Vec::new();
            if let Some(doing) = agent.doing() {
                spans.push(Span::styled(doing, muted()));
            } else {
                spans.push(Span::styled("working", accent()));
            }
            if let Some(t) = agent.elapsed(now) {
                spans.push(Span::styled(took_suffix(t.as_millis() as u64), dim()));
            }
            spans
        }
        AgentStatus::Failed(_) => vec![Span::styled("failed", failed())],
        s => vec![Span::styled(s.label().to_owned(), dim())],
    }
}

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
        let (nick, wire) = chick_label(agent);
        let mut spans = vec![
            Span::styled("◆ ", chip()),
            Span::styled(nick, chip()).bold(),
        ];
        if let Some(w) = wire {
            spans.push(Span::styled(w, dim()));
        }
        spans.push(Span::styled(" · ", muted()));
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
