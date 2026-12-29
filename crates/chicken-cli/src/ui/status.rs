//! The 1-row bottom bar directly underneath the composer's bottom rule, inset 2 columns on
//! each side so rounded macOS terminal corners never clip the text.
//!
//! Left side shows (by priority): exit confirmation, transient toast (`✓ Copied…`), scroll
//! return, running background commands (clickable to peek log), or active background chicks
//! (clickable to open), then context usage (click for stats). `Footer` draws the right side:
//! `⚡ fast`, `model effort`.
use super::theme::{accent, chip, dim, green, muted};
use super::wrap::truncate;
use super::{Canvas, Component, Cx};
use chicken_view::format::{one_line, took_suffix};
use chicken_view::tuning::JOB_GLYPH;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;

/// Horizontal inset on the bottom bar so rounded macOS/Ghostty corners never clip labels.
pub const BOTTOM_INSET: u16 = 2;

#[derive(Default)]
pub struct StatusLine {
    pub context_cols: Option<std::ops::Range<u16>>,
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
        if area.height == 0 || area.width <= BOTTOM_INSET * 2 {
            return;
        }
        let width = area.width.saturating_sub(BOTTOM_INSET * 2);
        let rect = Rect::new(area.x + BOTTOM_INSET, area.y, width, 1);

        if let Some(n) = cx.quit_confirm {
            let s = if n == 1 { "" } else { "s" };
            let line = Line::from(truncate(
                vec![
                    Span::styled(
                        format!("{n} background task{s} running · kill & exit? "),
                        Style::new().fg(accent()).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled("(y/n)", muted()),
                ],
                width as usize,
            ));
            line.render(rect, canvas.buf);
            return;
        }

        if let Some(msg) = cx.toast {
            Line::from(truncate(
                vec![Span::styled(msg.to_owned(), green())],
                width as usize,
            ))
            .render(rect, canvas.buf);
            return;
        }

        if cx.dock_focused {
            Line::from(truncate(
                vec![Span::styled(
                    "↑↓ select · ↵ switch · s stop · x close · esc composer",
                    dim(),
                )],
                width as usize,
            ))
            .render(rect, canvas.buf);
            return;
        }

        if cx.scrolled {
            let mut spans = vec![Span::styled(
                if cx.mouse {
                    "↑ Scrolled · click to return"
                } else {
                    "↑ Scrolled · Alt+↓ to return"
                },
                muted(),
            )];
            let nj = cx.session.jobs.len();
            if nj > 0 {
                spans.push(Span::styled(format!("  · {JOB_GLYPH} {nj} bg"), dim()));
            }
            Line::from(truncate(spans, width as usize)).render(rect, canvas.buf);
            return;
        }

        let jobs = &cx.session.jobs;
        let loops = &cx.root.loops;
        if let Some(first) = jobs.first() {
            let n = jobs.len();
            let ms = cx.now.saturating_duration_since(first.since).as_millis() as u64;
            let mut spans = vec![Span::styled(
                format!(
                    "{JOB_GLYPH} {n} background command{}{}",
                    if n == 1 { "" } else { "s" },
                    took_suffix(ms)
                ),
                muted(),
            )];
            if let Some(lp) = loops.first() {
                let countdown = chicken_core::loops::format_countdown(lp.secs_until_next());
                let every = chicken_core::loops::format_interval(lp.interval_secs);
                spans.push(Span::styled(format!(" · ↻ {every} in {countdown}"), dim()));
            } else if cx.details {
                for job in jobs {
                    spans.push(Span::styled(
                        format!(" · {}: {}", job.id, one_line(&job.command, 36)),
                        dim(),
                    ));
                }
            } else if cx.mouse {
                spans.push(Span::styled(" · click to peek", dim()));
            }
            Line::from(truncate(spans, width as usize)).render(rect, canvas.buf);
            return;
        }

        if let Some(first) = loops.first() {
            let countdown = chicken_core::loops::format_countdown(first.secs_until_next());
            let label = if loops.len() == 1 {
                format!(
                    "every {} · next in {countdown}",
                    chicken_core::loops::format_interval(first.interval_secs)
                )
            } else {
                format!("{} loops · next in {countdown}", loops.len())
            };
            let spans = vec![
                Span::styled("↻ ", accent()),
                Span::styled(label, muted()),
                Span::styled(" · /loop stop", dim()),
            ];
            Line::from(truncate(spans, width as usize)).render(rect, canvas.buf);
            return;
        }

        let all_chicks = cx.root.all_agents();
        if !all_chicks.is_empty() {
            let running_chicks = all_chicks
                .iter()
                .filter(|(_, a)| a.status() == chicken_view::AgentStatus::Running)
                .count();
            let spans = if running_chicks > 0 {
                let s = if running_chicks == 1 { "" } else { "s" };
                vec![
                    Span::styled("◆ ", chip()),
                    Span::styled(format!("{running_chicks} chick{s} working"), muted()),
                    Span::styled(" · ↓ to switch", dim()),
                ]
            } else {
                vec![Span::styled("↓ to switch chats", dim())]
            };
            Line::from(truncate(spans, width as usize)).render(rect, canvas.buf);
            return;
        }

        if cx.quit_armed.is_none()
            && let Some(label) = context_label(cx.session, cx.model.context_window)
            && label.width() <= width as usize
        {
            self.context_cols = Some(rect.x..rect.x + label.width() as u16);
            label.render(rect, canvas.buf);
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
}
