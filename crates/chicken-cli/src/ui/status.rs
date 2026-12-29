//! The 1-row bottom bar directly underneath the composer's bottom rule, inset 2 columns on
//! each side so rounded macOS terminal corners never clip the text.
//!
//! Left side shows (by priority): exit confirmation, transient toast (`✓ Copied…`), scroll
//! return, running background commands (clickable to peek log), or active background chicks
//! (clickable to open), then context usage (click for stats). `Footer` draws the right side:
//! `compacting…`, `⚡ fast`, `model`, `◕ effort`.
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

/// The last measured request, never an estimate of the text in the composer.
fn context_label(session: &chicken_view::Session, default_window: u64) -> Option<Span<'static>> {
    let usage = session.usage.as_ref()?;
    let window = session.context_window.unwrap_or(default_window);
    let tokens = usage.input_tokens.saturating_add(usage.output_tokens);
    if window == 0 || tokens == 0 {
        return None;
    }
    let used = tokens.min(window) as f64 / window as f64;
    let color = if used >= 0.90 {
        accent()
    } else if used >= 0.75 {
        muted()
    } else {
        dim()
    };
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
            if cx.details {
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

        if cx.agent.is_none() {
            let running_chicks = cx
                .root
                .all_agents()
                .iter()
                .filter(|(_, a)| a.session.is_running())
                .count();
            if running_chicks > 0 {
                let s = if running_chicks == 1 { "" } else { "s" };
                let spans = vec![
                    Span::styled("◆ ", chip()),
                    Span::styled(format!("{running_chicks} chick{s} working"), muted()),
                    Span::styled(" · Ctrl+T", dim()),
                ];
                Line::from(truncate(spans, width as usize)).render(rect, canvas.buf);
                return;
            }
        }

        if !cx.quit_armed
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
    fn context_uses_the_last_measurement_and_applied_window() {
        let mut session = Session::new();
        let label = |s: &Session| context_label(s, 1000);
        assert!(label(&session).is_none());
        session.usage = Some(TokenUsage { input_tokens: 3, ..Default::default() });
        assert_eq!(label(&session).unwrap().content, "<1% context");
        session.usage = Some(TokenUsage {
            input_tokens: 160,
            cached_input_tokens: 100,
            output_tokens: 20,
            ..Default::default()
        });
        let low = label(&session).unwrap();
        assert_eq!(low.content, "18% context");
        assert_eq!(low.style.fg, Some(dim()));
        session.context_window = Some(200);
        let high = label(&session).unwrap();
        assert_eq!(high.content, "90% context");
        assert_eq!(high.style.fg, Some(accent()));
        session.context_window = Some(100);
        assert_eq!(label(&session).unwrap().content, "100% context");
    }
}
