//! Compact bottom-anchored log-tail overlay (`JobLog`) opened by clicking the bottom bar's
//! background-command indicator or a `~ <cmd>` line in a stretch.
use super::theme::{accent, dim, ink, muted};
use super::wrap::truncate;
use super::{Action, Canvas, Component, Cx, Outcome, Overlay};
use chicken_view::activity::command_line;
use chicken_view::format::{clean, one_line, took_suffix};
use chicken_view::tuning::JOB_GLYPH;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;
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
    // Drop the potentially truncated first line, then own only the visible tail.
    let mut lines = text.lines();
    if start > 0 {
        lines.next();
    }
    let mut tail: Vec<_> = lines.rev().take(max_lines).map(str::to_owned).collect();
    tail.reverse();
    tail
}

impl Component for JobLog {
    fn render(&mut self, area: Rect, canvas: &mut Canvas, cx: &Cx) {
        if !canvas.panel_fits(area, 28, 6, "Jobs (widen)") {
            return;
        }
        let jobs = &cx.root.jobs;
        let max_log_rows = (area.height - 6).min(12);
        let height = max_log_rows + 6;
        if jobs.is_empty() {
            let panel = canvas.panel(area, height, "Background job ", "");
            let row = super::panel::rows(panel);
            Span::styled("No background commands running", muted()).render(row(2), canvas.buf);
            Line::styled("esc back", dim()).render(row(panel.height - 1), canvas.buf);
            return;
        }

        self.selected = self.selected.min(jobs.len() - 1);
        let job = &jobs[self.selected];
        let name = command_line(&job.command);
        let ms = cx.now.saturating_duration_since(job.since).as_millis() as u64;
        let count_tag = if jobs.len() > 1 {
            format!(" ({}/{})", self.selected + 1, jobs.len())
        } else {
            String::new()
        };
        let title = format!("{JOB_GLYPH} {name}{} ", took_suffix(ms));
        let detail = format!("{}{count_tag} ", job.id);
        let panel = canvas.panel(area, height, &title, &detail);
        let row = super::panel::rows(panel);
        let width = (panel.width - 4) as usize;

        Line::from(truncate(
            vec![Span::styled(one_line(&job.command, width), dim())],
            width,
        ))
        .render(row(1), canvas.buf);

        let tail = read_tail(&job.log_path, max_log_rows.max(1) as usize);
        if tail.is_empty() {
            Span::styled("(no output yet)", dim()).render(row(3), canvas.buf);
        } else {
            for (i, line) in tail.into_iter().enumerate() {
                Line::from(truncate(vec![Span::styled(line, ink())], width))
                    .render(row(3 + i as u16), canvas.buf);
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
        let n = cx.root.jobs.len();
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
