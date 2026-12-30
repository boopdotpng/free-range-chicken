//! Subagents: a persistent dock directly underneath the composer (Claude Code style) listing
//! `main` and every chick so you can arrow-navigate (`↓`) or click straight into any chat,
//! plus the header bar shown at the top of a chick's chat view.
use super::status::BOTTOM_INSET;
use super::theme::{accent, chip, dim, failed, ink, muted, paper, pulse_chick, rule};
use super::wrap::truncate;
use super::{Action, Canvas, Component, Cx, Outcome};
use chicken_view::format::{one_line, tokens, took_suffix};
use chicken_view::{AgentStatus, AgentView};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::{Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;
use std::sync::OnceLock;
use std::time::Instant;
use unicode_width::UnicodeWidthStr as _;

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
    /// Focus the dock: from a subagent view, land on `main` (row 0, the first box directly
    /// below the composer); from `main`, land on the first chick.
    pub fn focus(&mut self, cx: &Cx) {
        let all = cx.root.all_agents();
        if all.is_empty() {
            self.focused = false;
            return;
        }
        self.focused = true;
        self.confirm = None;
        self.selected = if cx.agent.is_some() { 0 } else { 1 };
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
                d * 2 + nick.width() + wire.as_ref().map_or(0, |w| w.width())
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

            let dot = if is_active { "● " } else { "○ " };
            let highlighted = is_active || is_sel;
            let name_style = |color| {
                if highlighted { Style::new().fg(ink()).bold() } else { Style::new().fg(color) }
            };
            let (target_id, left_spans, right_spans) = if idx == 0 {
                let running = cx.root.is_running();
                let color = if is_active || running { accent() } else { dim() };
                let left = vec![Span::styled(dot, color), Span::styled("main", name_style(muted()))];
                (None, left, Vec::new())
            } else {
                let (depth, agent) = all[idx - 1];
                let status = agent.status();
                let dot_color = match status {
                    AgentStatus::Running => chick_pulse,
                    AgentStatus::Failed(_) => failed(),
                    _ if is_active => chip(),
                    _ => dim(),
                };
                let (nick, wire) = chick_label(agent);
                let indent = "  ".repeat(depth);
                let color = if matches!(status, AgentStatus::Failed(_)) { failed() } else { muted() };
                let used = indent.len()
                    + nick.width()
                    + wire.as_ref().map_or(0, |w| w.width());
                let mut left = vec![
                    Span::styled(dot, dot_color),
                    Span::styled(format!("{indent}{nick}"), name_style(color)),
                ];
                if let Some(w) = wire {
                    left.push(Span::styled(w, dim()));
                }
                let task = one_line(&agent.task, 120);
                if !task.is_empty() {
                    left.push(Span::raw(" ".repeat(name_col_w.saturating_sub(used) + 2)));
                    left.push(Span::styled(task, if highlighted { muted() } else { dim() }));
                }
                let context_tokens = agent
                    .session
                    .usage
                    .as_ref()
                    .map_or(0, |u| u.input_tokens.saturating_add(u.output_tokens));
                let right = dock_columns(context_tokens, status);
                (Some(agent.activity_id.clone()), left, right)
            };

            self.hits.push((sy, target_id));

            let right_w = super::wrap::width(&right_spans);
            let left_room = if right_w > 0 {
                width.saturating_sub(right_w + 2).max(8)
            } else {
                width
            };
            let mut row_spans = truncate(left_spans, left_room);
            let left_w = super::wrap::width(&row_spans);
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
        if key.modifiers == KeyModifiers::SHIFT && matches!(key.code, KeyCode::Up | KeyCode::Down) {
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
                if let Some(a) = selected_agent {
                    if a.status() == AgentStatus::Closed {
                        return Outcome::Act(Action::CloseAgent(a.activity_id.clone()));
                    }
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

/// Right-aligned `tokens` and `status` columns for one dock row (`  42k  running`).
fn dock_columns(used_tokens: u64, status: AgentStatus) -> Vec<Span<'static>> {
    let tok = if used_tokens > 0 { tokens(used_tokens) } else { "—".to_owned() };
    let (label, color) = match &status {
        AgentStatus::Running => ("running", accent()),
        AgentStatus::Failed(_) => ("failed", failed()),
        s => (s.label(), dim()),
    };
    vec![
        Span::styled(format!("{tok:>6}  "), dim()),
        Span::styled(format!("{label:<7}"), color),
    ]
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

#[cfg(test)]
mod tests {
    use super::*;
    use chicken_core::types::{AgentEvent, TokenUsage};
    use ratatui::buffer::Buffer;

    #[test]
    fn dock_shows_name_description_tokens_and_running_or_idle() {
        let now = Instant::now();
        let mut root = chicken_view::Session::new();
        root.begin_turn(now);
        root.apply_at(
            &AgentEvent::UsageUpdated {
                usage: TokenUsage { input_tokens: 12_000, output_tokens: 2_000, ..Default::default() },
                cache_drop_warning: None,
            },
            now,
        );
        root.apply_at(
            &AgentEvent::SubagentSpawned {
                activity_id: "a1".into(),
                session_id: "s1".into(),
                prompt: "Trim bloat from view crate".into(),
                name: "agent-1".into(),
            },
            now,
        );
        root.apply_at(
            &AgentEvent::Subagent {
                activity_id: "a1".into(),
                event: Box::new(AgentEvent::TurnStarted { turn_id: 1 }),
            },
            now,
        );
        root.apply_at(
            &AgentEvent::Subagent {
                activity_id: "a1".into(),
                event: Box::new(AgentEvent::UsageUpdated {
                    usage: TokenUsage { input_tokens: 20_000, output_tokens: 1_000, ..Default::default() },
                    cache_drop_warning: None,
                }),
            },
            now,
        );
        root.apply_at(
            &AgentEvent::Subagent {
                activity_id: "a1".into(),
                event: Box::new(AgentEvent::UsageUpdated {
                    usage: TokenUsage { input_tokens: 40_000, output_tokens: 2_000, ..Default::default() },
                    cache_drop_warning: None,
                }),
            },
            now,
        );
        let model = chicken_core::models::ModelInfo::default_model();
        let gallery = crate::images::Gallery::new(tokio::sync::mpsc::unbounded_channel().0);
        let cx = Cx {
            now,
            session: &root,
            settings: chicken_core::engine::Settings {
                effort: model.default_effort,
                summary_mode: chicken_core::types::ReasoningSummaryMode::Off,
                fast: false,
                tool_mode: chicken_core::profile::ToolMode::Hybrid,
            },
            model: &model,
            gallery: &gallery,
            graphics: crate::images::Graphics::Halfblocks,
            details: false,
            yolo: false,
            dock_focused: false,
            quit_armed: None,
            quit_confirm: None,
            toast: None,
            stash: &[],
            reduced_motion: true,
            screen_height: 24,
            scrolled: false,
            mouse: true,
            root: &root,
            diffstat: None,
            agent: None,
        };
        let mut dock = AgentDock::default();
        let h = dock.height(90, &cx);
        let area = Rect::new(0, 0, 90, h);
        let mut buf = Buffer::empty(area);
        dock.render(area, &mut Canvas::new(&mut buf), &cx);
        let rows: Vec<String> = buf
            .content
            .chunks(90)
            .map(|r| r.iter().map(|c| c.symbol()).collect::<String>().trim_end().to_owned())
            .collect();
        assert!(rows[1].contains("main") && !rows[1].contains("14k") && !rows[1].contains("running"), "row 1: {}", rows[1]);
        assert!(rows[2].contains("Pip (agent-1)") && rows[2].contains("Trim bloat") && rows[2].contains("42k") && rows[2].contains("running"), "row 2: {}", rows[2]);
        assert!(!rows[2].contains("63k"), "chick should show current context, not cumulative: {}", rows[2]);
        assert!(!rows[2].contains("working"));
    }
}
