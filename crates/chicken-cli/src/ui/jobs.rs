//! Compact bottom-anchored log-tail overlay (`JobLog`) opened by clicking the bottom bar's
//! background-command indicator or a `~ <cmd>` line in a stretch.
use super::theme::{accent, dim, ink, muted, rule};
use super::wrap::truncate;
use super::{Action, Canvas, Component, Cx, Outcome, Overlay};
use chicken_view::activity::classify_command;
use chicken_view::format::{clean, one_line, took_suffix};
use chicken_view::tuning::JOB_GLYPH;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Widget};
use std::io::{Read, Seek, SeekFrom};

/// Compact bottom-anchored log-tail peek for a running background job.
pub struct JobLog {
    pub selected: usize,
    /// Waiting for a second `x` to confirm stopping background commands.
    confirm_kill: bool,
}

impl JobLog {
    pub fn for_id(jobs: &[chicken_view::Job], id: Option<&str>) -> Self {
        let selected = id
            .and_then(|target| jobs.iter().position(|j| j.id == target))
            .unwrap_or(0);
        Self {
            selected,
            confirm_kill: false,
        }
    }
}

/// Read the last `max_lines` lines from the tail of a log file (capped at 16 KB from EOF).
fn read_tail(path: &str, max_lines: usize) -> Vec<String> {
    let Ok(mut f) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let start = len.saturating_sub(16 * 1024);
    if f.seek(SeekFrom::Start(start)).is_err() {
        return Vec::new();
    }
    let mut buf = Vec::new();
    if f.read_to_end(&mut buf).is_err() {
        return Vec::new();
    }
    let text = clean(&String::from_utf8_lossy(&buf));
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    if start > 0 && !lines.is_empty() {
        // Drop potentially truncated first line when seeking into the middle of a large log.
        lines.remove(0);
    }
    if lines.len() > max_lines {
        lines.drain(..lines.len() - max_lines);
    }
    lines
}

impl Component for JobLog {
    fn render(&mut self, area: Rect, canvas: &mut Canvas, cx: &Cx) {
        if area.width < 12 || area.height < 2 {
            return;
        }
        if area.width < 28 || area.height < 6 {
            let panel_h = 2u16.min(area.height);
            let panel = Rect::new(area.x, area.bottom() - panel_h, area.width, panel_h);
            canvas.overlay_rect = Some(panel);
            Clear.render(panel, canvas.buf);
            Line::styled("Jobs (widen)", accent())
                .render(Rect::new(panel.x + 1, panel.y, panel.width.saturating_sub(2), 1), canvas.buf);
            if panel_h > 1 {
                Line::styled("esc back", dim())
                    .render(Rect::new(panel.x + 1, panel.y + 1, panel.width.saturating_sub(2), 1), canvas.buf);
            }
            return;
        }
        let jobs = &cx.session.jobs;
        let max_log_rows = area.height.saturating_sub(6).min(12) as usize;
        let panel_h = (max_log_rows as u16 + 6).min(area.height);
        let panel = Rect::new(area.x, area.bottom() - panel_h, area.width, panel_h);
        canvas.overlay_rect = Some(panel);
        Clear.render(panel, canvas.buf);

        let row = |i: u16| Rect::new(panel.x + 2, panel.y + i, panel.width.saturating_sub(4), 1);
        let width = panel.width.saturating_sub(4) as usize;

        Span::styled("─".repeat(panel.width as usize), rule())
            .render(Rect::new(panel.x, panel.y, panel.width, 1), canvas.buf);

        if jobs.is_empty() {
            Line::from(vec![
                Span::styled("─ ", rule()),
                Span::styled("Background job ", Style::new().fg(accent()).add_modifier(Modifier::BOLD)),
            ])
            .render(Rect::new(panel.x, panel.y, panel.width.saturating_sub(2), 1), canvas.buf);
            Span::styled("No background commands running", muted()).render(row(2), canvas.buf);
            Line::styled("esc back", dim()).render(row(panel.height - 1), canvas.buf);
            return;
        }

        self.selected = self.selected.min(jobs.len() - 1);
        let job = &jobs[self.selected];
        let (_, name) = classify_command(&job.command);
        let name = if name.is_empty() {
            job.command.split_whitespace().next().unwrap_or("command").to_owned()
        } else {
            name
        };
        let ms = cx.now.saturating_duration_since(job.since).as_millis() as u64;
        let count_tag = if jobs.len() > 1 {
            format!(" ({}/{})", self.selected + 1, jobs.len())
        } else {
            String::new()
        };
        Line::from(vec![
            Span::styled("─ ", rule()),
            Span::styled(
                format!("{JOB_GLYPH} {name}{} ", took_suffix(ms)),
                Style::new().fg(accent()).add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!("{}{count_tag} ", job.id), dim()),
        ])
        .render(Rect::new(panel.x, panel.y, panel.width.saturating_sub(2), 1), canvas.buf);

        Line::from(truncate(
            vec![Span::styled(one_line(&job.command, width), dim())],
            width,
        ))
        .render(row(1), canvas.buf);

        let tail = read_tail(&job.log_path, max_log_rows.max(1));
        if tail.is_empty() {
            Span::styled("(no output yet)", dim()).render(row(3), canvas.buf);
        } else {
            for (i, line) in tail.iter().enumerate() {
                let y = 3 + i as u16;
                if y >= panel.height.saturating_sub(1) {
                    break;
                }
                Line::from(truncate(vec![Span::styled(line.clone(), ink())], width))
                    .render(row(y), canvas.buf);
            }
        }

        let hint = if self.confirm_kill {
            Line::from(vec![
                Span::styled("Stop all background jobs? ", accent()),
                Span::styled("x to confirm · esc cancel", muted()),
            ])
        } else if jobs.len() > 1 {
            Line::styled("←→ switch job · x stop jobs · esc back", dim())
        } else {
            Line::styled("x stop jobs · esc back", dim())
        };
        hint.render(row(panel.height.saturating_sub(1)), canvas.buf);
    }

    fn key(&mut self, key: &KeyEvent, cx: &Cx) -> Outcome {
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            return Outcome::Ignored;
        }
        let n = cx.session.jobs.len();
        if self.confirm_kill {
            self.confirm_kill = false;
            return if matches!(key.code, KeyCode::Char('x' | 'y') | KeyCode::Enter) {
                Outcome::Act(Action::KillJobs)
            } else {
                Outcome::Handled
            };
        }
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => return Outcome::Act(Action::Back),
            KeyCode::Left | KeyCode::Up | KeyCode::Char('h' | 'k') => {
                if n > 0 {
                    self.selected = (self.selected + n - 1) % n;
                }
            }
            KeyCode::Right | KeyCode::Down | KeyCode::Char('l' | 'j') => {
                if n > 0 {
                    self.selected = (self.selected + 1) % n;
                }
            }
            KeyCode::Char('x') if n > 0 => self.confirm_kill = true,
            _ => {}
        }
        Outcome::Handled
    }
}

impl Overlay for JobLog {}
