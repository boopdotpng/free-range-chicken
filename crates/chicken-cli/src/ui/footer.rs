//! Right-aligned status badge on the 1-row bottom bar directly underneath the composer's
//! bottom rule (matching Claude Code's placement, inset 2 cols so rounded corners never clip):
//! active subagent count, `⚡ fast` in yolk when on, pending model transitions,
//! and the model and effort (`6.3 Astra high`), or the quit prompt.
use super::status::BOTTOM_INSET;
use super::theme::{accent, chip, dim, failed, muted, rule};
use super::{Canvas, Component, Cx};
use chicken_core::engine::Settings;
use chicken_view::controls::{FastLabel, Shown, shown};
use chicken_view::tuning::EFFORT_PENDING;
use chicken_view::AgentStatus;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;

#[derive(Default)]
pub struct Footer {
    /// Settings at the first frame: what the thread uses until a request reports otherwise.
    initial: Option<Settings>,
    /// The model (slug) at the first frame, likewise.
    initial_model: Option<String>,
    /// Screen column span `(start_x, end_x)` of the entire rendered footer badge last frame.
    pub hit_cols: Option<(u16, u16)>,
    /// Screen column span `(start_x, end_x)` of the `◆ N working` subagent badge, if shown.
    pub agents_cols: Option<(u16, u16)>,
}

fn label(cx: &Cx, initial: Settings, initial_model: &str) -> (Vec<Span<'static>>, usize) {
    if let Some(key) = cx.quit_armed {
        let label = if key == 'd' {
            "Press Ctrl+D again to quit"
        } else {
            "Press Ctrl+C again to quit"
        };
        return (vec![Span::styled(label, accent())], 0);
    }
    let mut spans = Vec::new();
    let mut agents_width = 0usize;
    let working = cx
        .root
        .all_agents()
        .iter()
        .filter(|(_, a)| a.status() == AgentStatus::Running)
        .count();
    if working > 0 {
        let glyph = Span::styled("◆ ", chip());
        let text = Span::styled(format!("{working} working"), accent());
        agents_width = glyph.width() + text.width();
        spans.push(glyph);
        spans.push(text);
        spans.push(Span::styled(" · ", rule()));
    }
    if cx.yolo {
        spans.push(Span::styled("yolo", failed()));
        spans.push(Span::styled(" · ", rule()));
    }
    if cx.details {
        spans.push(Span::styled("details", dim()));
        spans.push(Span::styled(" · ", rule()));
    }
    let applied_fast = cx.session.applied.map(|a| a.fast);
    if let Some(fast_label) = FastLabel::from_shown(shown(cx.settings.fast, applied_fast, initial.fast)) {
        let (text, color) = match fast_label {
            FastLabel::On => (format!("⚡ {}", fast_label.text()), accent()),
            FastLabel::TurningOn => (format!("⚡ {}", fast_label.text()), muted()),
            FastLabel::TurningOff => (fast_label.text().to_owned(), dim()),
        };
        spans.push(Span::styled(text, Style::new().fg(color)));
        spans.push(Span::styled(" · ", rule()));
    }
    let model = chicken_view::models::label(
        &cx.model.slug,
        cx.session.model.as_deref(),
        initial_model,
    );
    match model {
        Shown::Settled(name) => spans.push(Span::styled(name, muted())),
        Shown::Pending { from, to } => {
            spans.push(Span::styled(from, dim()));
            spans.push(Span::styled(EFFORT_PENDING, muted()));
            spans.push(Span::styled(to, muted()));
        }
    }
    spans.push(Span::raw(" "));
    let applied = cx.session.applied.map(|a| a.effort);
    match shown(cx.settings.effort, applied, initial.effort) {
        Shown::Settled(e) => {
            spans.push(Span::styled(e.as_wire(), muted()));
        }
        Shown::Pending { from, to } => {
            spans.push(Span::styled(from.as_wire(), dim()));
            spans.push(Span::styled(EFFORT_PENDING, muted()));
            spans.push(Span::styled(to.as_wire(), muted()));
        }
    }
    (spans, agents_width)
}

impl Component for Footer {
    /// Right-aligned on the 1-row bottom bar underneath the composer's bottom rule.
    fn render(&mut self, area: Rect, canvas: &mut Canvas, cx: &Cx) {
        self.hit_cols = None;
        self.agents_cols = None;
        if area.height == 0 || cx.quit_confirm.is_some() {
            return;
        }
        let initial = *self.initial.get_or_insert(cx.settings);
        let initial_model = self.initial_model.get_or_insert_with(|| cx.model.slug.clone());
        let (spans, agents_width) = label(cx, initial, initial_model);
        let line = Line::from(spans);
        let w = line.width() as u16;
        if w + BOTTOM_INSET * 2 + 2 > area.width {
            return;
        }
        let x = area.x + area.width - w - BOTTOM_INSET;
        self.hit_cols = Some((x, x + w));
        if agents_width > 0 {
            self.agents_cols = Some((x, x + agents_width as u16));
        }
        line.render(Rect::new(x, area.y, w, 1), canvas.buf);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chicken_core::types::AgentEvent;
    use ratatui::buffer::Buffer;
    use std::time::Instant;

    fn render_footer(root: &chicken_view::Session) -> String {
        let mut out = String::new();
        crate::ui::with_test_cx(root, |cx| {
            let area = Rect::new(0, 0, 80, 1);
            let mut buf = Buffer::empty(area);
            let mut footer = Footer::default();
            footer.render(area, &mut Canvas::new(&mut buf), cx);
            out = buf
                .content
                .iter()
                .map(|c| c.symbol())
                .collect::<String>()
                .trim()
                .to_owned();
        });
        out
    }

    #[test]
    fn footer_shows_working_subagent_count_and_no_diffstat() {
        let now = Instant::now();
        let mut root = chicken_view::Session::new();
        assert!(!render_footer(&root).contains("working"));

        for (id, name) in [("a1", "agent-1"), ("a2", "agent-2")] {
            root.apply_at(
                &AgentEvent::SubagentSpawned {
                    activity_id: id.into(),
                    session_id: format!("s-{id}"),
                    prompt: "work".into(),
                    name: name.into(),
                },
                now,
            );
            root.apply_at(
                &AgentEvent::Subagent {
                    activity_id: id.into(),
                    event: Box::new(AgentEvent::TurnStarted { turn_id: 1 }),
                },
                now,
            );
        }
        let two = render_footer(&root);
        assert!(two.contains("◆ 2 working"), "{two}");

        // One finishes: count drops to 1.
        root.apply_at(
            &AgentEvent::Subagent {
                activity_id: "a1".into(),
                event: Box::new(AgentEvent::TurnFinished {
                    elapsed_ms: 1000,
                    summary: String::new(),
                    cancelled: false,
                }),
            },
            now,
        );
        let one = render_footer(&root);
        assert!(one.contains("◆ 1 working"), "{one}");

        // Both idle: badge disappears.
        root.apply_at(
            &AgentEvent::Subagent {
                activity_id: "a2".into(),
                event: Box::new(AgentEvent::TurnFinished {
                    elapsed_ms: 1000,
                    summary: String::new(),
                    cancelled: false,
                }),
            },
            now,
        );
        assert!(!render_footer(&root).contains("working"));
    }
}
