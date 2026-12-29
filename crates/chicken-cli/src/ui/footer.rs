//! Right-aligned status badge on the row just above the composer's top rule (matching Claude
//! Code's clean placement, leaving both composer rules unbroken): a subtle effort dial + level,
//! `fast` in yolk when on, context once >= 75%, `compacting…`, pending transitions (`high →
//! xhigh`, `astra → sol 6.2`), or the quit prompt.
use super::theme::{ACCENT, DIM, MUTED, RULE, STRAW};
use super::{Canvas, Component, Cx};
use chicken_core::engine::Settings;
use chicken_core::types::ReasoningEffort;
use chicken_view::controls::{EffortShown, Shown, effort_shown};
use chicken_view::tuning::{COMPACTING, EFFORT_PENDING};
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;

/// Show context use from here on.
const CONTEXT_SHOWN_FROM: f64 = 0.75;

#[derive(Default)]
pub struct Footer {
    /// Settings at the first frame: what the thread uses until a request reports otherwise.
    initial: Option<Settings>,
    /// The model (slug) at the first frame, likewise.
    initial_model: Option<String>,
}

fn effort_pip(e: ReasoningEffort) -> &'static str {
    match e {
        ReasoningEffort::Low => "○ ",
        ReasoningEffort::Medium => "◐ ",
        ReasoningEffort::High => "◕ ",
        ReasoningEffort::Xhigh => "● ",
        ReasoningEffort::Max | ReasoningEffort::Ultra | ReasoningEffort::Persistent => "◉ ",
    }
}

fn label(cx: &Cx, initial: Settings, initial_model: &str) -> Vec<Span<'static>> {
    if cx.quit_armed {
        return vec![Span::styled("Press Ctrl+C again to quit", ACCENT)];
    }
    let mut spans = Vec::new();
    if let Some(u) = &cx.session.usage {
        let window = cx.session.context_window.unwrap_or(cx.model.context_window).max(1);
        let used = (u.input_tokens + u.output_tokens) as f64 / window as f64;
        if used >= CONTEXT_SHOWN_FROM {
            let color = if used >= 0.9 { ACCENT } else { MUTED };
            spans.push(Span::styled(format!("{:.0}% context", used * 100.), color));
            spans.push(Span::styled(" · ", RULE));
        }
    }
    if cx.session.compacting {
        spans.push(Span::styled(COMPACTING, DIM));
        spans.push(Span::styled(" · ", RULE));
    }
    if cx.settings.fast {
        spans.push(Span::styled("⚡ fast", Style::new().fg(ACCENT)));
        spans.push(Span::styled(" · ", RULE));
    }
    let model = chicken_view::models::label(
        &cx.model.slug,
        cx.session.model.as_deref(),
        initial_model,
    );
    match model {
        None => {}
        Some(Shown::Settled(name)) => {
            spans.push(Span::styled(name, MUTED));
            spans.push(Span::styled(" · ", RULE));
        }
        Some(Shown::Pending { from, to }) => {
            spans.push(Span::styled(from, DIM));
            spans.push(Span::styled(EFFORT_PENDING, RULE));
            spans.push(Span::styled(to, DIM));
            spans.push(Span::styled(" · ", RULE));
        }
    }
    let applied = cx.session.applied.map(|a| a.effort);
    match effort_shown(cx.settings.effort, applied, initial.effort) {
        EffortShown::Settled(e) => {
            spans.push(Span::styled(effort_pip(e), STRAW));
            spans.push(Span::styled(e.as_wire(), MUTED));
        }
        EffortShown::Pending { from, to } => {
            spans.push(Span::styled(effort_pip(to), DIM));
            spans.push(Span::styled(from.as_wire(), DIM));
            spans.push(Span::styled(EFFORT_PENDING, RULE));
            spans.push(Span::styled(to.as_wire(), MUTED));
        }
    }
    spans
}

impl Component for Footer {
    /// Right-aligned on the status row just above the composer's top rule.
    fn render(&mut self, area: Rect, canvas: &mut Canvas, cx: &Cx) {
        if area.height == 0 || cx.quit_confirm.is_some() {
            return;
        }
        let initial = *self.initial.get_or_insert(cx.settings);
        let initial_model = self.initial_model.get_or_insert_with(|| cx.model.slug.clone());
        let line = Line::from(label(cx, initial, initial_model));
        let w = line.width() as u16;
        if w + 4 > area.width {
            return;
        }
        let x = area.x + area.width - w - 1;
        line.render(Rect::new(x, area.y, w, 1), canvas.buf);
    }
}
