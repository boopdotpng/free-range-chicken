//! `/usage`: open-chat token breakdown, estimated API cost, and live Codex subscription
//! usage bars (5-hour and weekly rate-limit windows + reset times).
use super::theme::{accent, dim, failed, green, ink, muted, rule, straw};
use super::wrap::truncate;
use super::{Action, Canvas, Component, Cx, Outcome, Overlay};
use chicken_core::usage::{AccountUsage, RateWindow, estimate_api_cost, format_usd};
use chicken_view::format::tokens;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Widget};
use std::sync::{Arc, Mutex};

const BAR_CELLS: usize = 20;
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

fn fmt_toks(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else {
        tokens(n)
    }
}

fn rate_bar_line(label: &str, w: &RateWindow, width: usize) -> Line<'static> {
    let rem = w.remaining_percent();
    let filled = ((rem / 100.0) * BAR_CELLS as f64).round() as usize;
    let filled = filled.min(BAR_CELLS);
    let empty = BAR_CELLS - filled;
    let bar_color = if rem <= 10.0 {
        failed()
    } else if rem <= 25.0 {
        accent()
    } else {
        green()
    };
    let pct_color = if rem <= 10.0 {
        failed()
    } else if rem <= 25.0 {
        accent()
    } else {
        ink()
    };
    let spans = vec![
        Span::styled(format!("{label:<LABEL_COL$}"), dim()),
        Span::styled("▰".repeat(filled), bar_color),
        Span::styled("▱".repeat(empty), rule()),
        Span::styled(format!("  {:>3.0}% left", rem), pct_color),
        Span::styled(format!(" · {}", w.reset_label()), muted()),
    ];
    Line::from(truncate(spans, width))
}

impl Component for UsagePanel {
    fn render(&mut self, area: Rect, canvas: &mut Canvas, cx: &Cx) {
        if area.width < 12 || area.height < 2 {
            return;
        }
        if area.width < 34 || area.height < 8 {
            let panel_h = 2u16.min(area.height);
            let panel = Rect::new(area.x, area.bottom() - panel_h, area.width, panel_h);
            canvas.overlay_rect = Some(panel);
            Clear.render(panel, canvas.buf);
            Line::styled("Usage (widen)", accent()).render(
                Rect::new(panel.x + 1, panel.y, panel.width.saturating_sub(2), 1),
                canvas.buf,
            );
            if panel_h > 1 {
                Line::styled("esc back", dim()).render(
                    Rect::new(panel.x + 1, panel.y + 1, panel.width.saturating_sub(2), 1),
                    canvas.buf,
                );
            }
            return;
        }

        let fetched = self.state.lock().unwrap().clone();
        let width = area.width.saturating_sub(4) as usize;

        // Build subscription limit lines dynamically so extra buckets/credits never clip.
        let mut limit_lines: Vec<Line<'static>> = Vec::new();
        let mut plan_badge: Option<String> = None;
        match &fetched {
            UsageFetch::Loading => {
                limit_lines.push(Line::from(truncate(
                    vec![
                        Span::styled(format!("{:<LABEL_COL$}", "Limits"), dim()),
                        Span::styled("fetching Codex subscription usage…", muted()),
                    ],
                    width,
                )));
            }
            UsageFetch::Demo => {
                limit_lines.push(Line::from(truncate(
                    vec![
                        Span::styled(format!("{:<LABEL_COL$}", "Limits"), dim()),
                        Span::styled("offline demo (no account probe)", dim()),
                    ],
                    width,
                )));
            }
            UsageFetch::Failed(err) => {
                limit_lines.push(Line::from(truncate(
                    vec![
                        Span::styled(format!("{:<LABEL_COL$}", "Limits"), dim()),
                        Span::styled(format!("unavailable ({err})"), failed()),
                    ],
                    width,
                )));
            }
            UsageFetch::Ready(acct) => {
                plan_badge = acct.plan_label();
                if let Some(p) = &acct.primary {
                    limit_lines.push(rate_bar_line(&p.label(), p, width));
                }
                if let Some(s) = &acct.secondary {
                    limit_lines.push(rate_bar_line(&s.label(), s, width));
                }
                for extra in &acct.additional {
                    let short_name = extra
                        .name
                        .split('-')
                        .next_back()
                        .unwrap_or(&extra.name);
                    if let Some(w) = extra.primary.as_ref().or(extra.secondary.as_ref()) {
                        let lbl = if short_name.len() + 1 < LABEL_COL {
                            short_name.to_owned()
                        } else {
                            "Extra".to_owned()
                        };
                        limit_lines.push(rate_bar_line(&lbl, w, width));
                    }
                }
                if let Some(c) = &acct.credits {
                    if c.unlimited {
                        limit_lines.push(Line::from(truncate(
                            vec![
                                Span::styled(format!("{:<LABEL_COL$}", "Credits"), dim()),
                                Span::styled("unlimited", green()),
                            ],
                            width,
                        )));
                    } else if c.has_credits
                        && let Some(bal) = &c.balance
                    {
                        let pretty = match bal.trim().parse::<f64>() {
                            Ok(v) if v.is_finite() => format!("{v:.2}"),
                            _ => bal.trim().to_owned(),
                        };
                        limit_lines.push(Line::from(truncate(
                            vec![
                                Span::styled(format!("{:<LABEL_COL$}", "Credits"), dim()),
                                Span::styled(format!("{pretty} remaining"), ink()),
                            ],
                            width,
                        )));
                    }
                }
                if limit_lines.is_empty() {
                    let msg = if acct.limit_reached || !acct.allowed {
                        "limit reached"
                    } else {
                        "no rate-limit windows reported"
                    };
                    let style = if acct.limit_reached || !acct.allowed {
                        failed()
                    } else {
                        muted()
                    };
                    limit_lines.push(Line::from(truncate(
                        vec![
                            Span::styled(format!("{:<LABEL_COL$}", "Limits"), dim()),
                            Span::styled(msg, style),
                        ],
                        width,
                    )));
                }
            }
        }

        // Rows: 0 top rule, 1 blank, 2..=4 chat/cache/cost, 5 blank, 6..6+limits, blank, hint.
        let desired_h = (6 + limit_lines.len() + 2) as u16;
        let panel_h = desired_h.min(area.height);
        let panel = Rect::new(area.x, area.bottom() - panel_h, area.width, panel_h);
        canvas.overlay_rect = Some(panel);
        Clear.render(panel, canvas.buf);

        let row = |i: u16| Rect::new(panel.x + 2, panel.y + i, panel.width.saturating_sub(4), 1);

        // Top separator rule with inline title (+ optional right-aligned plan badge).
        Span::styled("─".repeat(panel.width as usize), rule())
            .render(Rect::new(panel.x, panel.y, panel.width, 1), canvas.buf);
        Line::from(vec![
            Span::styled("─ ", rule()),
            Span::styled("Usage ", Style::new().fg(accent()).add_modifier(Modifier::BOLD)),
        ])
        .render(
            Rect::new(panel.x, panel.y, panel.width.saturating_sub(2), 1),
            canvas.buf,
        );
        if let Some(plan) = plan_badge {
            let badge = format!(" {plan} ");
            let bw = badge.len() as u16;
            if panel.width > bw + 14 {
                let bx = panel.right().saturating_sub(bw + 2);
                Span::styled(badge, Style::new().fg(muted()))
                    .render(Rect::new(bx, panel.y, bw, 1), canvas.buf);
            }
        }

        // Open chat cumulative tokens (main + any subagents).
        let (tot, calls) = cx.root.session_usage();
        let slug = cx.session.model.as_deref().unwrap_or(&cx.model.slug);
        let fast = cx.session.applied.map_or(cx.settings.fast, |a| a.fast);
        let cost = estimate_api_cost(slug, &tot, fast);

        // Row 2: Chat tokens.
        let chat_line = if calls == 0 && tot.input_tokens == 0 && tot.output_tokens == 0 {
            vec![
                Span::styled(format!("{:<LABEL_COL$}", "Chat"), dim()),
                Span::styled("no requests yet", muted()),
            ]
        } else {
            let mut spans = vec![
                Span::styled(format!("{:<LABEL_COL$}", "Chat"), dim()),
                Span::styled(format!("{} in", fmt_toks(tot.input_tokens)), ink()),
                Span::styled(" · ", rule()),
                Span::styled(format!("{} out", fmt_toks(tot.output_tokens)), ink()),
            ];
            if tot.reasoning_output_tokens > 0 {
                spans.push(Span::styled(
                    format!(" ({} reasoning)", fmt_toks(tot.reasoning_output_tokens)),
                    muted(),
                ));
            }
            if calls > 0 {
                spans.push(Span::styled(
                    format!(" · {calls} request{}", if calls == 1 { "" } else { "s" }),
                    dim(),
                ));
            }
            spans
        };
        if panel_h > 2 {
            Line::from(truncate(chat_line, width)).render(row(2), canvas.buf);
        }

        // Row 3: Cache breakdown.
        let cache_line = if tot.input_tokens > 0 {
            let pct = 100.0 * tot.cached_input_tokens as f64 / tot.input_tokens.max(1) as f64;
            let uncached = tot.input_tokens.saturating_sub(tot.cached_input_tokens);
            let pct_color = if pct >= 70.0 {
                green()
            } else if pct >= 35.0 {
                straw()
            } else {
                muted()
            };
            vec![
                Span::styled(format!("{:<LABEL_COL$}", "Cache"), dim()),
                Span::styled(format!("{pct:.0}% hit"), pct_color),
                Span::styled(
                    format!(
                        " · {} cached · {} uncached",
                        fmt_toks(tot.cached_input_tokens),
                        fmt_toks(uncached),
                    ),
                    muted(),
                ),
            ]
        } else {
            vec![
                Span::styled(format!("{:<LABEL_COL$}", "Cache"), dim()),
                Span::styled("—", dim()),
            ]
        };
        if panel_h > 3 {
            Line::from(truncate(cache_line, width)).render(row(3), canvas.buf);
        }

        // Row 4: Estimated API cost.
        let mut cost_spans = vec![
            Span::styled(format!("{:<LABEL_COL$}", "API cost"), dim()),
            Span::styled(format!("~{}", format_usd(cost)), ink()),
            Span::styled(format!(" est. · {}", cx.model.display_name), muted()),
        ];
        if fast {
            cost_spans.push(Span::styled(" · 2× fast", accent()));
        }
        if panel_h > 4 {
            Line::from(truncate(cost_spans, width)).render(row(4), canvas.buf);
        }

        // Row 6+: Subscription rate-limit bars.
        let hint_y = panel.height.saturating_sub(1);
        for (i, line) in limit_lines.into_iter().enumerate() {
            let y = 6 + i as u16;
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
