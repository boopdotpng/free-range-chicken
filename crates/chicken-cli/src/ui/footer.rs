//! Right-aligned status badge on the 1-row bottom bar directly underneath the composer's
//! bottom rule (matching Claude Code's placement, inset 2 cols so rounded corners never clip):
//! `⚡ fast` in yolk when on, pending model transitions,
//! and the model and effort (`6.3 Astra high`), or the quit prompt.
use super::status::BOTTOM_INSET;
use super::theme::{accent, dim, failed, green, muted, rule};
use super::{Canvas, Component, Cx};
use chicken_core::engine::Settings;
use chicken_view::controls::{EffortShown, FastLabel, Shown, effort_shown, fast_shown};
use chicken_view::tuning::EFFORT_PENDING;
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

fn label(cx: &Cx, initial: Settings, initial_model: &str) -> Vec<Span<'static>> {
    if let Some(key) = cx.quit_armed {
        let label = if key == 'd' {
            "Press Ctrl+D again to quit"
        } else {
            "Press Ctrl+C again to quit"
        };
        return vec![Span::styled(label, accent())];
    }
    let mut spans = Vec::new();
    if let Some((added, removed)) = cx.root.session_diffstat() {
        spans.push(Span::styled(format!("+{added}"), green()));
        spans.push(Span::raw(" "));
        let del_color = if removed > 0 { failed() } else { dim() };
        spans.push(Span::styled(format!("−{removed}"), del_color));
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
    if let Some(fast_label) = FastLabel::from_shown(fast_shown(cx.settings.fast, applied_fast, initial.fast)) {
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
    match effort_shown(cx.settings.effort, applied, initial.effort) {
        EffortShown::Settled(e) => {
            spans.push(Span::styled(e.as_wire(), muted()));
        }
        EffortShown::Pending { from, to } => {
            spans.push(Span::styled(from.as_wire(), dim()));
            spans.push(Span::styled(EFFORT_PENDING, muted()));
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
