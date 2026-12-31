//! The 1-row bottom bar directly underneath the composer's bottom rule, inset 2 columns on
//! each side so rounded macOS terminal corners never clip the text.
//!
//! Left side shows (by priority): exit confirmation, transient toast (`✓ Copied…`), scroll
//! return, running background commands (arrow-focusable or clickable to peek log), or active
//! loops/context usage (click for stats). `Footer` draws the right side: active subagents,
//! `⚡ fast`, `model effort`.
use super::theme::{accent, dim, green, ink, muted, paper};
use super::wrap::truncate;
use super::{Action, Canvas, Component, Cx, Outcome};
use chicken_view::format::{one_line, took_suffix};
use chicken_view::tuning::JOB_GLYPH;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;

/// Horizontal inset on the bottom bar so rounded macOS/Ghostty corners never clip labels.
pub const BOTTOM_INSET: u16 = 2;

#[derive(Default)]
pub struct StatusLine {
    pub context_cols: Option<std::ops::Range<u16>>,
    pub jobs_cols: Option<std::ops::Range<u16>>,
    pub scroll_cols: Option<std::ops::Range<u16>>,
    pub agents_cols: Option<std::ops::Range<u16>>,
}

/// Show context usage in the UI bottom bar only once compaction is imminent (≥ 75%).
const CONTEXT_UI_RATIO: f64 = 0.75;

/// The last measured request, hidden until compaction is imminent (≥ 75% context window) so
/// routine turns keep the bottom bar quiet. `/stats` always shows exact usage.
fn context_label(session: &chicken_view::Session, default_window: u64) -> Option<Span<'static>> {
    let usage = session.usage.as_ref()?;
    let window = session.context_window.unwrap_or(default_window);
    let tokens = usage.input_tokens.saturating_add(usage.output_tokens);
    if window == 0 || tokens == 0 {
        return None;
    }
    let used = tokens.min(window) as f64 / window as f64;
    if used < CONTEXT_UI_RATIO {
        return None;
    }
    let color = if used >= 0.90 { accent() } else { muted() };
    let percent = super::stats::context_percent(used);
    Some(Span::styled(format!("{percent} context"), color))
}

impl Component for StatusLine {
    fn height(&mut self, _width: u16, _cx: &Cx) -> u16 {
        1
    }

    fn render(&mut self, area: Rect, canvas: &mut Canvas, cx: &Cx) {
        self.context_cols = None;
        self.jobs_cols = None;
        self.scroll_cols = None;
        self.agents_cols = None;
        if area.height == 0 || area.width <= BOTTOM_INSET * 2 {
            return;
        }
        let width = area.width.saturating_sub(BOTTOM_INSET * 2);
        let rect = Rect::new(area.x + BOTTOM_INSET, area.y, width, 1);

        let jobs = &cx.root.jobs;
        let loops = &cx.root.loops;
        if cx.jobs_focused && !jobs.is_empty() {
            canvas.cursor = None;
            let first = &jobs[0];
            let n = jobs.len();
            let ms = cx.now.saturating_duration_since(first.since).as_millis() as u64;
            let mut spans = vec![
                Span::styled(
                    format!(
                        "{JOB_GLYPH} {n} background command{}{}",
                        if n == 1 { "" } else { "s" },
                        took_suffix(ms)
                    ),
                    Style::new().fg(ink()).bold(),
                ),
                Span::styled(
                    if cx.root.all_agents().is_empty() {
                        " · ↵ peek · esc back"
                    } else {
                        " · ↵ peek · ↓ chats"
                    },
                    muted(),
                ),
            ];
            spans = truncate(spans, width as usize);
            let line = Line::from(spans).style(Style::new().bg(paper()));
            let hl_w = (line.width() as u16).min(width);
            self.jobs_cols = (hl_w > 0).then_some(rect.x..rect.x + hl_w);
            canvas
                .buf
                .set_style(Rect::new(rect.x, rect.y, hl_w, 1), Style::new().bg(paper()));
            line.render(rect, canvas.buf);
            return;
        }

        let mut pending_scroll_w = None;
        let mut pending_jobs: Option<(u16, u16)> = None;
        let mut pending_agents_w = None;

        let spans = if let Some(n) = cx.quit_confirm {
            let s = if n == 1 { "" } else { "s" };
            vec![
                Span::styled(
                    format!("{n} background task{s} running · kill & exit? "),
                    Style::new().fg(accent()).add_modifier(Modifier::BOLD),
                ),
                Span::styled("(y/n)", muted()),
            ]
        } else if let Some(msg) = cx.toast {
            vec![Span::styled(msg.to_owned(), green())]
        } else if cx.shell_mode {
            vec![
                Span::styled("! shell mode", super::theme::shell()),
                Span::styled(" · esc to exit", dim()),
            ]
        } else if cx.dock_focused {
            vec![Span::styled("↑↓ select · ↵ switch · s stop · x close · esc composer", dim())]
        } else if cx.scrolled {
            let scroll_span = Span::styled(
                if cx.mouse {
                    "↑ Scrolled · click to return"
                } else {
                    "↑ Scrolled · Alt+↓ to return"
                },
                muted(),
            );
            let scroll_w = scroll_span.width() as u16;
            pending_scroll_w = Some(scroll_w);
            let mut spans = vec![scroll_span];
            let nj = jobs.len();
            if nj > 0 {
                let sep = Span::styled("  · ", dim());
                let badge = Span::styled(format!("{JOB_GLYPH} {nj} bg"), dim());
                let start = rect.x.saturating_add(scroll_w).saturating_add(sep.width() as u16);
                let end = start.saturating_add(badge.width() as u16);
                pending_jobs = Some((start, end));
                spans.push(sep);
                spans.push(badge);
            }
            spans
        } else if let Some(first) = jobs.first() {
            let n = jobs.len();
            let ms = cx.now.saturating_duration_since(first.since).as_millis() as u64;
            let label = Span::styled(
                format!(
                    "{JOB_GLYPH} {n} background command{}{}",
                    if n == 1 { "" } else { "s" },
                    took_suffix(ms)
                ),
                muted(),
            );
            let label_w = label.width() as u16;
            let mut spans = vec![label];
            let hit_w = if let Some(lp) = loops.first() {
                let countdown = chicken_core::loops::format_countdown(lp.secs_until_next());
                let every = chicken_core::loops::format_interval(lp.interval_secs);
                spans.push(Span::styled(format!(" · ↻ {every} in {countdown}"), dim()));
                label_w
            } else if cx.details {
                for job in jobs {
                    spans.push(Span::styled(
                        format!(" · {}: {}", job.id, one_line(&job.command, 36)),
                        dim(),
                    ));
                }
                spans.iter().map(Span::width).sum::<usize>() as u16
            } else {
                label_w
            };
            pending_jobs = Some((rect.x, rect.x.saturating_add(hit_w)));
            spans
        } else if let Some(first) = loops.first() {
            let countdown = chicken_core::loops::format_countdown(first.secs_until_next());
            let label = if loops.len() == 1 {
                format!(
                    "every {} · next in {countdown}",
                    chicken_core::loops::format_interval(first.interval_secs)
                )
            } else {
                format!("{} loops · next in {countdown}", loops.len())
            };
            vec![
                Span::styled("↻ ", accent()),
                Span::styled(label, muted()),
                Span::styled(" · /loop stop", dim()),
            ]
        } else if cx.quit_armed.is_none()
            && let Some(label) = context_label(cx.session, cx.model.context_window)
            && label.width() <= width as usize
        {
            self.context_cols = Some(rect.x..rect.x + label.width() as u16);
            label.render(rect, canvas.buf);
            return;
        } else if !cx.root.all_agents().is_empty() {
            // The AgentDock below already shows every chick's live status.
            let span = Span::styled("↓ to switch chats", dim());
            pending_agents_w = Some(span.width() as u16);
            vec![span]
        } else {
            return;
        };
        let line = Line::from(truncate(spans, width as usize));
        let rendered_end = rect.x.saturating_add((line.width() as u16).min(width));
        if let Some(w) = pending_scroll_w {
            let end = rect.x.saturating_add(w).min(rendered_end);
            self.scroll_cols = (rect.x < end).then_some(rect.x..end);
        }
        if let Some((start, end)) = pending_jobs {
            let end = end.min(rendered_end);
            self.jobs_cols = (start < end).then_some(start..end);
        }
        if let Some(w) = pending_agents_w {
            let end = rect.x.saturating_add(w).min(rendered_end);
            self.agents_cols = (rect.x < end).then_some(rect.x..end);
        }
        line.render(rect, canvas.buf);
    }

    fn key(&mut self, key: &KeyEvent, cx: &Cx) -> Outcome {
        if !cx.jobs_focused {
            return Outcome::Ignored;
        }
        if cx.root.jobs.is_empty() {
            return Outcome::Act(Action::UnfocusJobs);
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && key.code != KeyCode::Char('t') {
            return Outcome::Ignored;
        }
        if key.modifiers == KeyModifiers::SHIFT && matches!(key.code, KeyCode::Up | KeyCode::Down) {
            return Outcome::Ignored;
        }
        match key.code {
            KeyCode::Char('t') if ctrl => Outcome::Act(Action::FocusDock),
            KeyCode::Esc | KeyCode::Tab | KeyCode::Char('q') | KeyCode::Up | KeyCode::Char('k') => {
                Outcome::Act(Action::UnfocusJobs)
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if !cx.root.all_agents().is_empty() {
                    Outcome::Act(Action::FocusDock)
                } else {
                    Outcome::Handled
                }
            }
            KeyCode::Enter | KeyCode::Char(' ' | 'o') | KeyCode::Right | KeyCode::Char('l') => {
                Outcome::Act(Action::OpenJob(None))
            }
            _ => Outcome::Handled,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chicken_core::types::TokenUsage;
    use chicken_view::Session;

    #[test]
    fn context_stays_hidden_until_compaction_is_imminent() {
        let mut session = Session::new();
        let label = |s: &Session| context_label(s, 1000);
        assert!(label(&session).is_none());
        session.usage = Some(TokenUsage { input_tokens: 3, ..Default::default() });
        assert!(label(&session).is_none());
        session.usage = Some(TokenUsage {
            input_tokens: 600,
            cached_input_tokens: 400,
            output_tokens: 100,
            ..Default::default()
        });
        assert!(label(&session).is_none(), "70% is still below compaction hint threshold");
        session.usage = Some(TokenUsage {
            input_tokens: 720,
            cached_input_tokens: 500,
            output_tokens: 40,
            ..Default::default()
        });
        let warm = label(&session).unwrap();
        assert_eq!(warm.content, "76% context");
        assert_eq!(warm.style.fg, Some(muted()));
        session.context_window = Some(800);
        let high = label(&session).unwrap();
        assert_eq!(high.content, "95% context");
        assert_eq!(high.style.fg, Some(accent()));
        session.context_window = Some(500);
        assert_eq!(label(&session).unwrap().content, "100% context");
    }

    #[test]
    fn background_commands_bar_omits_click_to_peek_and_supports_arrow_keys() {
        use chicken_core::types::AgentEvent;
        use ratatui::buffer::Buffer;
        use std::time::Instant;

        let now = Instant::now();
        let mut root = Session::new();
        root.apply_at(
            &AgentEvent::BackgroundJobStarted {
                job_id: "job_1".into(),
                command: "cargo test".into(),
                log_path: "/tmp/job_1.log".into(),
            },
            now,
        );
        root.apply_at(
            &AgentEvent::BackgroundJobStarted {
                job_id: "job_2".into(),
                command: "pytest".into(),
                log_path: "/tmp/job_2.log".into(),
            },
            now,
        );

        crate::ui::with_test_cx(&root, |cx| {
            cx.now = now;
            let area = Rect::new(0, 0, 80, 1);
            let mut buf = Buffer::empty(area);
            let mut status = StatusLine::default();
            status.render(area, &mut Canvas::new(&mut buf), cx);
            let line: String = buf.content.iter().map(|c| c.symbol()).collect();
            assert!(line.contains("2 background commands"), "{line}");
            assert!(!line.contains("click to peek"), "{line}");

            // Focused state handles Enter -> OpenJob, Up/Esc -> UnfocusJobs.
            cx.jobs_focused = true;
            let mut buf2 = Buffer::empty(area);
            status.render(area, &mut Canvas::new(&mut buf2), cx);
            let focused_line: String = buf2.content.iter().map(|c| c.symbol()).collect();
            assert!(focused_line.contains("2 background commands") && focused_line.contains("peek"), "{focused_line}");

            let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
            assert_eq!(status.key(&key(KeyCode::Enter), cx), Outcome::Act(Action::OpenJob(None)));
            assert_eq!(status.key(&key(KeyCode::Up), cx), Outcome::Act(Action::UnfocusJobs));
            assert_eq!(status.key(&key(KeyCode::Esc), cx), Outcome::Act(Action::UnfocusJobs));
            assert_eq!(status.key(&key(KeyCode::Down), cx), Outcome::Handled);
        });

        // With a subagent present, Down moves from background commands bar into the dock.
        root.apply_at(
            &AgentEvent::SubagentSpawned {
                activity_id: "a1".into(),
                session_id: "s1".into(),
                prompt: "work".into(),
                name: "agent-1".into(),
            },
            now,
        );
        crate::ui::with_test_cx(&root, |cx| {
            cx.jobs_focused = true;
            let mut status = StatusLine::default();
            let down = KeyEvent::new(KeyCode::Down, KeyModifiers::NONE);
            assert_eq!(status.key(&down, cx), Outcome::Act(Action::FocusDock));
        });
    }

    #[test]
    fn background_jobs_click_bounds_match_rendered_label_only() {
        use chicken_core::types::AgentEvent;
        use ratatui::buffer::Buffer;
        use std::time::Instant;

        let now = Instant::now();
        let mut root = Session::new();
        root.apply_at(
            &AgentEvent::BackgroundJobStarted {
                job_id: "job_1".into(),
                command: "sleep 30".into(),
                log_path: "/tmp/job_1.log".into(),
            },
            now,
        );

        crate::ui::with_test_cx(&root, |cx| {
            cx.now = now;
            let area = Rect::new(0, 0, 100, 1);
            let mut buf = Buffer::empty(area);
            let mut status = StatusLine::default();
            status.render(area, &mut Canvas::new(&mut buf), cx);

            let cols = status.jobs_cols.clone().expect("jobs_cols should be set");
            assert_eq!(cols.start, BOTTOM_INSET);
            let expected = format!("{JOB_GLYPH} 1 background command");
            assert_eq!(cols.end, BOTTOM_INSET + unicode_width::UnicodeWidthStr::width(expected.as_str()) as u16);
            assert!(!cols.contains(&0));
            assert!(!cols.contains(&1));
            assert!(cols.contains(&BOTTOM_INSET));
            assert!(!cols.contains(&cols.end));
            assert!(!cols.contains(&80));

            // While scrolled, only the compact `~ 1 bg` badge is clickable for jobs.
            cx.scrolled = true;
            let mut buf2 = Buffer::empty(area);
            status.render(area, &mut Canvas::new(&mut buf2), cx);
            let scroll_cols = status.scroll_cols.clone().expect("scroll_cols should be set");
            let bg_cols = status.jobs_cols.clone().expect("scrolled jobs_cols should be set");
            assert!(scroll_cols.end < bg_cols.start);
            assert!(!bg_cols.contains(&scroll_cols.start));
            assert!(!bg_cols.contains(&80));

            // When a toast hides the jobs label, clicking the bar does not open jobs.
            cx.scrolled = false;
            cx.toast = Some("Copied");
            let mut buf3 = Buffer::empty(area);
            status.render(area, &mut Canvas::new(&mut buf3), cx);
            assert!(status.jobs_cols.is_none());
        });
    }
}
