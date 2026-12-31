//! `/usage`: live Codex subscription rate-limit bars (5-hour and weekly windows + reset times)
//! and account credits.
use super::theme::{accent, dim, failed, green, ink, muted};
use super::wrap::truncate;
use super::{Action, Canvas, Component, Cx, Outcome, Overlay};
use chicken_core::usage::{AccountUsage, RateWindow};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;
use std::sync::{Arc, Mutex};
use unicode_width::UnicodeWidthStr as _;

const LABEL_COL: usize = 12;

#[derive(Clone, Debug)]
pub enum UsageFetch {
    Loading,
    Ready(AccountUsage),
    Failed(String),
    Demo,
}

pub struct UsagePanel {
    pub state: Arc<Mutex<UsageFetch>>,
}

impl UsagePanel {
    pub fn new(state: Arc<Mutex<UsageFetch>>) -> Self {
        Self { state }
    }
}

fn rate_bar_line(label: &str, w: &RateWindow, width: usize) -> Line<'static> {
    let rem = w.remaining_percent();
    let (bar_color, pct_color) = if rem <= 10.0 {
        (failed(), failed())
    } else if rem <= 25.0 {
        (accent(), accent())
    } else {
        (green(), ink())
    };
    let [bar_fill, bar_empty] = super::panel::meter(rem / 100.0, bar_color);
    let spans = vec![
        Span::styled(format!("{label:<LABEL_COL$}"), dim()),
        bar_fill,
        bar_empty,
        Span::styled(format!("  {:>3.0}% left", rem), pct_color),
        Span::styled(format!(" · {}", w.reset_label()), muted()),
    ];
    Line::from(truncate(spans, width))
}

impl Component for UsagePanel {
    fn render(&mut self, area: Rect, canvas: &mut Canvas, _cx: &Cx) {
        if !canvas.panel_fits(area, 34, 5, "Usage (widen)") {
            return;
        }

        let fetched = self.state.lock().unwrap().clone();
        let width = area.width.saturating_sub(4) as usize;

        // Build subscription limit lines dynamically so extra buckets/credits never clip.
        let mut limit_lines: Vec<Line<'static>> = Vec::new();
        let mut plan_badge: Option<String> = None;
        let info = |label: &str, text| {
            let label = Span::styled(format!("{label:<LABEL_COL$}"), dim());
            Line::from(truncate(vec![label, text], width))
        };
        match &fetched {
            UsageFetch::Loading => limit_lines.push(info(
                "Limits",
                Span::styled("fetching Codex subscription usage…", muted()),
            )),
            UsageFetch::Demo => limit_lines.push(info(
                "Limits",
                Span::styled("offline demo (no account probe)", dim()),
            )),
            UsageFetch::Failed(err) => limit_lines.push(info(
                "Limits",
                Span::styled(format!("unavailable ({err})"), failed()),
            )),
            UsageFetch::Ready(acct) => {
                plan_badge = acct.plan_label();
                for w in acct.primary.iter().chain(&acct.secondary) {
                    limit_lines.push(rate_bar_line(&w.label(), w, width));
                }
                for extra in &acct.additional {
                    if let Some(w) = extra.primary.as_ref().or(extra.secondary.as_ref()) {
                        let name = extra.name.rsplit('-').next().unwrap_or(&extra.name);
                        let label = if name.width() + 1 < LABEL_COL { name } else { "Extra" };
                        limit_lines.push(rate_bar_line(label, w, width));
                    }
                }
                if let Some(c) = &acct.credits {
                    if c.unlimited {
                        limit_lines.push(info("Credits", Span::styled("unlimited", green())));
                    } else if c.has_credits
                        && let Some(bal) = &c.balance
                    {
                        let pretty = match bal.trim().parse::<f64>() {
                            Ok(v) if v.is_finite() => format!("{v:.2}"),
                            _ => bal.trim().to_owned(),
                        };
                        let value = Span::styled(format!("{pretty} remaining"), ink());
                        limit_lines.push(info("Credits", value));
                    }
                }
                if limit_lines.is_empty() {
                    let message = if acct.limit_reached || !acct.allowed {
                        Span::styled("limit reached", failed())
                    } else {
                        Span::styled("no rate-limit windows reported", muted())
                    };
                    limit_lines.push(info("Limits", message));
                }
            }
        }

        // Rows: 0 top rule, 1 blank, 2..2+limits, blank, hint.
        let panel = canvas.panel(area, (limit_lines.len() + 4) as u16, "Usage ", "");
        let row = super::panel::rows(panel);
        if let Some(plan) = plan_badge {
            canvas.panel_badge(panel, &format!(" {plan} "), muted(), 14);
        }

        // Row 2+: Subscription rate-limit bars.
        let hint_y = panel.height.saturating_sub(1);
        for (i, line) in limit_lines.into_iter().enumerate() {
            let y = 2 + i as u16;
            if y >= hint_y {
                break;
            }
            line.render(row(y), canvas.buf);
        }

        // Bottom hint.
        let hint = if matches!(fetched, UsageFetch::Demo) {
            "esc back"
        } else {
            "r refresh · esc back"
        };
        Line::styled(hint, dim()).render(row(hint_y), canvas.buf);
    }

    fn key(&mut self, key: &KeyEvent, _cx: &Cx) -> Outcome {
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            return Outcome::Ignored;
        }
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Enter => Outcome::Act(Action::Back),
            KeyCode::Char('r') => Outcome::Act(Action::RefreshUsage),
            _ => Outcome::Handled,
        }
    }
}

impl Overlay for UsagePanel {}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::buffer::Buffer;

    #[test]
    fn usage_panel_shows_subscription_limits_only() {
        let root = chicken_view::Session::new();
        let acct = AccountUsage {
            plan_type: Some("pro".into()),
            allowed: true,
            limit_reached: false,
            primary: Some(RateWindow {
                used_percent: 20.0,
                limit_window_seconds: 18_000,
                reset_after_seconds: 3_600,
                reset_at: 0,
            }),
            secondary: Some(RateWindow {
                used_percent: 40.0,
                limit_window_seconds: 604_800,
                reset_after_seconds: 86_400,
                reset_at: 0,
            }),
            additional: Vec::new(),
            credits: None,
        };
        let mut panel = UsagePanel::new(Arc::new(Mutex::new(UsageFetch::Ready(acct))));
        crate::ui::with_test_cx(&root, |cx| {
            let area = Rect::new(0, 0, 90, 12);
            let mut buf = Buffer::empty(area);
            panel.render(area, &mut Canvas::new(&mut buf), cx);
            let text: String = buf
                .content
                .chunks(90)
                .map(|r| r.iter().map(|c| c.symbol()).collect::<String>().trim_end().to_owned())
                .collect::<Vec<_>>()
                .join("\n");
            assert!(text.contains("Pro 200"), "{text}");
            assert!(text.contains("5h limit") && text.contains("80% left"), "{text}");
            assert!(text.contains("Weekly") && text.contains("60% left"), "{text}");
            assert!(!text.contains("Chat") && !text.contains("API cost") && !text.contains("Cache"), "{text}");
        });
    }
}
