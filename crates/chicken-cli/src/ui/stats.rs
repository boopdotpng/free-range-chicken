//! `/stats`: compact bottom-anchored panel matching `/model` and `The flock` — context meter,
//! cumulative thread tokens/cache/API cost (across compactions and subagents), speed, activity,
//! and current model/effort. Works at any time.
use super::panel::BAR_CELLS;
use super::theme::{accent, dim, failed, green, ink, muted, rule, straw};
use super::wrap::truncate;
use super::{Action, Canvas, Component, Cx, Outcome, Overlay};
use chicken_core::usage::format_usd;
use chicken_view::activity::StepKind;
use chicken_view::format::tokens;
use chicken_view::stretch::is_run;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;

pub struct StatsPanel;

/// Shared with the bottom bar: don't round a small conversation down to zero.
pub(super) fn context_percent(ratio: f64) -> String {
    if ratio > 0.0 && ratio < 0.01 {
        "<1%".to_owned()
    } else {
        format!("{:.0}%", ratio * 100.0)
    }
}

/// `850ms`, `1.4s`, `12s`.
fn seconds(ms: u64) -> String {
    match ms {
        0..1000 => format!("{ms}ms"),
        1000..10_000 => format!("{:.1}s", ms as f64 / 1000.0),
        _ => format!("{}s", ms / 1000),
    }
}

impl Component for StatsPanel {
    fn render(&mut self, area: Rect, canvas: &mut Canvas, cx: &Cx) {
        if !canvas.panel_fits(area, 32, 11, "Stats (widen)") {
            return;
        }
        let panel = canvas.panel(area, 11, "Stats ", "");
        let row = super::panel::rows(panel);
        let width = (panel.width - 4) as usize;

        // Row 2: Context bar (focused thread's current context window).
        let window = cx
            .session
            .context_window
            .unwrap_or(cx.model.context_window)
            .max(1);
        let context_line = match cx.session.context_tokens() {
            Some(used) => {
                let ratio = (used as f64 / window as f64).clamp(0.0, 1.0);
                let fill_color = if ratio >= 0.9 {
                    failed()
                } else if ratio >= 0.75 {
                    accent()
                } else {
                    straw()
                };
                let [bar_fill, bar_empty] = super::panel::meter(ratio, fill_color);
                vec![
                    Span::styled("Context   ", dim()),
                    bar_fill,
                    bar_empty,
                    Span::styled(
                        format!(
                            "  {} / {} ({})",
                            tokens(used),
                            tokens(window),
                            context_percent(ratio)
                        ),
                        ink(),
                    ),
                ]
            }
            None => vec![
                Span::styled("Context   ", dim()),
                Span::styled("▱".repeat(BAR_CELLS), rule()),
                Span::styled(format!("  0 / {}", tokens(window)), muted()),
            ],
        };
        Line::from(truncate(context_line, width)).render(row(2), canvas.buf);

        // Cumulative thread totals (main + compactions + all subagents & their compactions).
        let summary = cx.root.session_usage();
        let tot = &summary.usage;

        // Row 3: Cumulative tokens.
        let tokens_line = if summary.calls == 0 && tot.input_tokens == 0 && tot.output_tokens == 0 {
            vec![
                Span::styled("Tokens    ", dim()),
                Span::styled("no requests yet", muted()),
            ]
        } else {
            let mut spans = vec![
                Span::styled("Tokens    ", dim()),
                Span::styled(format!("{} in", tokens(tot.input_tokens)), ink()),
                Span::styled(" · ", rule()),
                Span::styled(format!("{} out", tokens(tot.output_tokens)), ink()),
            ];
            if tot.reasoning_output_tokens > 0 {
                spans.push(Span::styled(
                    format!(" ({} reasoning)", tokens(tot.reasoning_output_tokens)),
                    muted(),
                ));
            }
            if summary.calls > 0 {
                spans.push(Span::styled(
                    format!(
                        " · {} request{}",
                        summary.calls,
                        if summary.calls == 1 { "" } else { "s" }
                    ),
                    dim(),
                ));
            }
            spans
        };
        Line::from(truncate(tokens_line, width)).render(row(3), canvas.buf);

        // Row 4: Cumulative cache breakdown.
        let cache_line = if tot.input_tokens > 0 {
            let pct = 100.0 * tot.cache_hit_ratio();
            let pct_color = if pct >= 70.0 {
                green()
            } else if pct >= 35.0 {
                straw()
            } else {
                muted()
            };
            vec![
                Span::styled("Cache     ", dim()),
                Span::styled(format!("{pct:.0}% hit"), pct_color),
                Span::styled(
                    format!(
                        " · {} cached · {} uncached",
                        tokens(tot.cached_input_tokens),
                        tokens(tot.uncached_input_tokens()),
                    ),
                    muted(),
                ),
            ]
        } else {
            vec![
                Span::styled("Cache     ", dim()),
                Span::styled("—", dim()),
            ]
        };
        Line::from(truncate(cache_line, width)).render(row(4), canvas.buf);

        // Row 5: Estimated API cost (summed per request by model and fast tier).
        // Some models, such as Codex's internal ones, have no published price.
        let cost_line = if summary.cost_usd <= 0.0 {
            vec![
                Span::styled("API cost  ", dim()),
                Span::styled("—", dim()),
            ]
        } else {
            vec![
                Span::styled("API cost  ", dim()),
                Span::styled(format!("~{}", format_usd(summary.cost_usd)), ink()),
                Span::styled(" est.", muted()),
            ]
        };
        Line::from(truncate(cost_line, width)).render(row(5), canvas.buf);

        // Row 6: Output speed, measured from first output to completion of each response.
        let speed = &cx.session.speed;
        let speed_line = match speed.average_rate() {
            Some(avg) => {
                let mut spans = vec![
                    Span::styled("Speed     ", dim()),
                    Span::styled(format!("{avg:.0} tok/s"), ink()),
                ];
                if let Some(last) = speed.last_rate {
                    spans.push(Span::styled(format!(" · last {last:.0}"), muted()));
                }
                if let Some(ms) = speed.median_first_output_ms() {
                    spans.push(Span::styled(
                        format!(" · {} to first output", seconds(ms)),
                        muted(),
                    ));
                }
                spans
            }
            None => vec![
                Span::styled("Speed     ", dim()),
                Span::styled("no timed responses yet", muted()),
            ],
        };
        Line::from(truncate(speed_line, width)).render(row(6), canvas.buf);

        // Row 7: Activity summary for the focused thread (excluding directory listings from reads).
        let (mut reads, mut searches, mut runs, mut run_fails, mut edits) = (0usize, 0, 0, 0, 0);
        for st in cx.session.stretches() {
            for s in &st.steps {
                match s.kind() {
                    StepKind::Read => {
                        let dir_only = !s.targets.is_empty()
                            && s.targets.iter().all(|t| t.ends_with('/'));
                        if !dir_only {
                            reads += 1;
                        }
                    }
                    StepKind::Search => searches += 1,
                    StepKind::Edit => edits += 1,
                    k if is_run(k) => {
                        runs += 1;
                        run_fails += usize::from(s.failed());
                    }
                    _ => {}
                }
            }
        }
        let mut parts = Vec::new();
        for (n, label, plural, failures) in [
            (reads, "read", "s", 0),
            (searches, "search", "es", 0),
            (runs, "command", "s", run_fails),
            (edits, "edit", "s", 0),
            (cx.root.all_agents().len(), "chick", "s", 0),
        ] {
            if n == 0 {
                continue;
            }
            let mut part = format!("{n} {label}{}", if n == 1 { "" } else { plural });
            if failures > 0 {
                part.push_str(&format!(" ({failures} failed)"));
            }
            parts.push(part);
        }
        let session_text = if parts.is_empty() {
            "no activity yet".to_owned()
        } else {
            parts.join(" · ")
        };
        Line::from(truncate(
            vec![
                Span::styled("Session   ", dim()),
                Span::styled(session_text, muted()),
            ],
            width,
        ))
        .render(row(7), canvas.buf);

        // Row 8: Model + effort + fast.
        let mut model_spans = vec![
            Span::styled("Model     ", dim()),
            Span::styled(cx.model.display_name.clone(), ink()),
            Span::styled(format!(" · {}", cx.settings.effort.as_wire()), muted()),
        ];
        if cx.settings.fast {
            model_spans.push(Span::styled(" · ⚡ fast", accent()));
        }
        let jobs = cx.root.jobs.len();
        if jobs > 0 {
            model_spans.push(Span::styled(
                format!(" · {jobs} background job{}", if jobs == 1 { "" } else { "s" }),
                dim(),
            ));
        }
        Line::from(truncate(model_spans, width)).render(row(8), canvas.buf);

        // Bottom hint.
        Line::styled("esc back", dim()).render(row(panel.height.saturating_sub(1)), canvas.buf);
    }

    fn key(&mut self, key: &KeyEvent, _cx: &Cx) -> Outcome {
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            return Outcome::Ignored;
        }
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Enter => Outcome::Act(Action::Back),
            _ => Outcome::Handled,
        }
    }
}

impl Overlay for StatsPanel {}

#[cfg(test)]
mod tests {
    use super::*;
    use chicken_core::types::{AgentEvent, TokenUsage};
    use ratatui::buffer::Buffer;
    use std::time::Instant;

    #[test]
    fn stats_panel_renders_cumulative_tokens_cache_and_per_request_cost() {
        let now = Instant::now();
        let mut root = chicken_view::Session::new();
        root.apply_at(
            &AgentEvent::UsageUpdated {
                usage: TokenUsage {
                    input_tokens: 1_000_000,
                    cached_input_tokens: 800_000,
                    output_tokens: 100_000,
                    reasoning_output_tokens: 20_000,
                    ..Default::default()
                },
                model: Some("gpt-6.3-astra".into()),
                fast: Some(false),
                cache_drop_warning: None,
            },
            now,
        );
        root.apply_at(
            &AgentEvent::CompactionUsage {
                usage: TokenUsage {
                    input_tokens: 500_000,
                    cached_input_tokens: 500_000,
                    output_tokens: 0,
                    ..Default::default()
                },
                model: "gpt-5.4-mini".into(),
                fast: false,
            },
            now,
        );
        crate::ui::with_test_cx(&root, |cx| {
            let area = Rect::new(0, 0, 90, 14);
            let mut buf = Buffer::empty(area);
            StatsPanel.render(area, &mut Canvas::new(&mut buf), cx);
            let text: String = buf
                .content
                .chunks(90)
                .map(|r| r.iter().map(|c| c.symbol()).collect::<String>().trim_end().to_owned())
                .collect::<Vec<_>>()
                .join("\n");
            assert!(text.contains("Context"), "{text}");
            assert!(text.contains("Tokens") && text.contains("2 requests"), "{text}");
            assert!(text.contains("Cache") && text.contains("hit"), "{text}");
            // $9.84 (long request) + $0.0375 = $9.8775 -> ~$9.88 est.
            assert!(text.contains("API cost") && text.contains("~$9.88 est."), "{text}");
            assert!(text.contains("Speed") && text.contains("Session") && text.contains("Model"), "{text}");
        });
    }
}
