//! Compact bottom-anchored log-tail overlay (`JobLog`) opened by clicking the bottom bar's
//! background-command indicator or a `~ <cmd>` line in a stretch.
use super::theme::{accent, dim, ink, muted};
use super::wrap::truncate;
use super::{Action, Canvas, Component, Cx, Outcome, Overlay};
use chicken_view::activity::{COMMAND_NAME_CHARS, command_line};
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
    let mut tail: Vec<_> = lines
        .rev()
        .skip_while(|l| l.trim().is_empty())
        .take(max_lines)
        .map(str::to_owned)
        .collect();
    tail.reverse();
    tail
}

impl Component for JobLog {
    fn render(&mut self, area: Rect, canvas: &mut Canvas, cx: &Cx) {
        if !canvas.panel_fits(area, 28, 5, "Jobs (widen)") {
            return;
        }
        let jobs = &cx.root.jobs;
        if jobs.is_empty() {
            let panel = canvas.panel(area, 5, "Background job ", "");
            let row = super::panel::rows(panel);
            Span::styled("No background commands running", muted()).render(row(2), canvas.buf);
            Line::styled("esc back", dim()).render(row(panel.height - 1), canvas.buf);
            return;
        }

        self.selected = self.selected.min(jobs.len() - 1);
        let job = &jobs[self.selected];
        let name = one_line(&command_line(&job.command), COMMAND_NAME_CHARS);
        let ms = cx.now.saturating_duration_since(job.since).as_millis() as u64;
        let count_tag = if jobs.len() > 1 {
            format!(" ({}/{})", self.selected + 1, jobs.len())
        } else {
            String::new()
        };
        let title = format!("{JOB_GLYPH} {name}{} ", took_suffix(ms));
        let detail = format!("{}{count_tag} ", job.id);

        let width = (area.width - 4) as usize;
        let full_cmd = one_line(&job.command, width);
        let show_cmd = full_cmd != name && area.height >= 6;
        let log_start: u16 = if show_cmd { 3 } else { 2 };
        // Chrome: top rule, optional full command, blank gap, blank gap, bottom hint.
        let chrome = log_start + 2;
        let cap = (area.height / 2).clamp(1, 10);
        let max_log_rows = area.height.saturating_sub(chrome).min(cap).max(1) as usize;
        let tail = read_tail(&job.log_path, max_log_rows);
        let log_rows = tail.len().max(1) as u16;
        let height = (chrome + log_rows).min(area.height);

        let panel = canvas.panel(area, height, &title, &detail);
        let row = super::panel::rows(panel);

        if show_cmd {
            Line::from(truncate(vec![Span::styled(full_cmd, dim())], width))
                .render(row(1), canvas.buf);
        }

        if tail.is_empty() {
            Span::styled("(no output yet)", dim()).render(row(log_start), canvas.buf);
        } else {
            for (i, line) in tail.into_iter().enumerate() {
                Line::from(truncate(vec![Span::styled(line, ink())], width))
                    .render(row(log_start + i as u16), canvas.buf);
            }
        }

        let hint = if self.confirm_kill {
            let prompt = if jobs.len() > 1 {
                "Stop all background jobs? "
            } else {
                "Stop background job? "
            };
            Line::from(vec![
                Span::styled(prompt, accent()),
                Span::styled("x to confirm · esc cancel", muted()),
            ])
        } else if jobs.len() > 1 {
            Line::styled("←→ switch job · x stop jobs · esc back", dim())
        } else {
            Line::styled("x stop job · esc back", dim())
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

#[cfg(test)]
mod tests {
    use super::*;
    use chicken_core::types::AgentEvent;
    use ratatui::buffer::Buffer;
    use std::time::Instant;

    fn render_job_log(root: &chicken_view::Session, area: Rect) -> (Rect, String) {
        let mut rect = Rect::default();
        let mut text = String::new();
        crate::ui::with_test_cx(root, |cx| {
            let mut buf = Buffer::empty(area);
            let mut canvas = Canvas::new(&mut buf);
            let mut overlay = JobLog::for_id(&root.jobs, None);
            overlay.render(area, &mut canvas, cx);
            rect = canvas.overlay_rect.expect("overlay_rect should be set");
            text = buf
                .content
                .chunks(area.width as usize)
                .skip(rect.y as usize)
                .take(rect.height as usize)
                .map(|r| r.iter().map(|c| c.symbol()).collect::<String>().trim_end().to_owned())
                .collect::<Vec<_>>()
                .join("\n");
        });
        (rect, text)
    }

    #[test]
    fn job_log_sizes_compactly_to_output_and_caps_tall_logs() {
        let now = Instant::now();
        let area = Rect::new(0, 0, 80, 30);

        // No jobs -> 5-row compact panel.
        let empty = chicken_view::Session::new();
        let (rect, text) = render_job_log(&empty, area);
        assert_eq!(rect.height, 5, "{text}");
        assert!(text.contains("No background commands running"), "{text}");

        // 1 short job with no output -> 5 rows (no wasted blank lines or duplicate command row).
        let log_path = std::env::temp_dir().join(format!("chicken_job_log_test_{}.log", std::process::id()));
        let _ = std::fs::remove_file(&log_path);
        let mut root = chicken_view::Session::new();
        root.apply_at(
            &AgentEvent::BackgroundJobStarted {
                job_id: "job_1".into(),
                command: "sleep 30".into(),
                log_path: log_path.to_string_lossy().into_owned(),
            },
            now,
        );
        let (rect, text) = render_job_log(&root, area);
        assert_eq!(rect.height, 5, "{text}");
        assert!(text.contains("(no output yet)"), "{text}");
        assert!(text.contains("x stop job · esc back"), "{text}");

        // 1 short job with 2 lines of output (+ trailing blank line) -> 6 rows.
        std::fs::write(&log_path, "line one\nline two\n\n").unwrap();
        let (rect, text) = render_job_log(&root, area);
        assert_eq!(rect.height, 6, "{text}");
        assert!(text.contains("line one") && text.contains("line two"), "{text}");

        // 1 short job with 30 lines of output -> capped at 10 log rows (14 rows total).
        let many: String = (1..=30).map(|i| format!("out {i}\n")).collect();
        std::fs::write(&log_path, many).unwrap();
        let (rect, text) = render_job_log(&root, area);
        assert_eq!(rect.height, 14, "{text}");
        assert!(text.contains("out 30") && !text.contains("out 1\n"), "{text}");

        // Long command (> 40 chars) with 1 output line -> includes full command row (6 rows).
        std::fs::write(&log_path, "ready\n").unwrap();
        let mut long_root = chicken_view::Session::new();
        long_root.apply_at(
            &AgentEvent::BackgroundJobStarted {
                job_id: "job_2".into(),
                command: "cargo test --workspace --all-targets -- --nocapture".into(),
                log_path: log_path.to_string_lossy().into_owned(),
            },
            now,
        );
        let (rect, text) = render_job_log(&long_root, area);
        assert_eq!(rect.height, 6, "{text}");
        assert!(text.contains("cargo test --workspace --all-targets -- --nocapture"), "{text}");
        assert!(text.contains("ready"), "{text}");

        let _ = std::fs::remove_file(&log_path);
    }
}
