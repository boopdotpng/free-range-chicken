//! Right-aligned status badge on the 1-row bottom bar directly underneath the composer's
//! bottom rule (matching Claude Code's placement, inset 2 cols so rounded corners never clip):
//! `compacting…`, `⚡ fast` in yolk when on, pending model transitions,
//! and the effort dial (`◕ high`), or the quit prompt.
use super::status::BOTTOM_INSET;
use super::theme::{accent, dim, muted, rule, straw};
use super::{Canvas, Component, Cx};
use chicken_core::engine::Settings;
use chicken_core::types::ReasoningEffort;
use chicken_view::controls::{EffortShown, Shown, effort_shown};
use chicken_view::tuning::{COMPACTING, EFFORT_PENDING};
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
    /// Screen column span `(start_x, end_x)` of the rendered footer badge last frame (for clicks).
    pub hit_cols: Option<(u16, u16)>,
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
        return vec![Span::styled("Press Ctrl+C again to quit", accent())];
    }
    let mut spans = Vec::new();
    if cx.session.compacting
        || cx.session.turn.as_ref().is_some_and(|t| t.shown == chicken_view::Phase::Compacting)
    {
        spans.push(Span::styled(COMPACTING, dim()));
        spans.push(Span::styled(" · ", rule()));
    }
    if cx.settings.fast {
        spans.push(Span::styled("⚡ fast", Style::new().fg(accent())));
        spans.push(Span::styled(" · ", rule()));
    }
    let model = chicken_view::models::label(
        &cx.model.slug,
        cx.session.model.as_deref(),
        initial_model,
    );
    match model {
        None => {}
        Some(Shown::Settled(name)) => {
            spans.push(Span::styled(name, muted()));
            spans.push(Span::styled(" · ", rule()));
        }
        Some(Shown::Pending { from, to }) => {
            spans.push(Span::styled(from, dim()));
            spans.push(Span::styled(EFFORT_PENDING, rule()));
            spans.push(Span::styled(to, dim()));
            spans.push(Span::styled(" · ", rule()));
        }
    }
    let applied = cx.session.applied.map(|a| a.effort);
    match effort_shown(cx.settings.effort, applied, initial.effort) {
        EffortShown::Settled(e) => {
            spans.push(Span::styled(effort_pip(e), straw()));
            spans.push(Span::styled(e.as_wire(), muted()));
        }
        EffortShown::Pending { from, to } => {
            spans.push(Span::styled(effort_pip(to), dim()));
            spans.push(Span::styled(from.as_wire(), dim()));
            spans.push(Span::styled(EFFORT_PENDING, rule()));
            spans.push(Span::styled(to.as_wire(), muted()));
        }
    }
    spans
}

impl Component for Footer {
    /// Right-aligned on the 1-row bottom bar underneath the composer's bottom rule.
    fn render(&mut self, area: Rect, canvas: &mut Canvas, cx: &Cx) {
        self.hit_cols = None;
        if area.height == 0 || cx.quit_confirm.is_some() {
            return;
        }
        let initial = *self.initial.get_or_insert(cx.settings);
        let initial_model = self.initial_model.get_or_insert_with(|| cx.model.slug.clone());
        let line = Line::from(label(cx, initial, initial_model));
        let w = line.width() as u16;
        if w + BOTTOM_INSET * 2 + 2 > area.width {
            return;
        }
        let x = area.x + area.width - w - BOTTOM_INSET;
        self.hit_cols = Some((x, x + w));
        line.render(Rect::new(x, area.y, w, 1), canvas.buf);
    }
}
