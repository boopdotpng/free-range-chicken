//! `/stats`: compact bottom-anchored panel matching `/model` and `The flock` — context meter,
//! cache hit rate, session activity counts, and current model/effort. Works at any time.
use super::theme::{accent, dim, failed, green, ink, muted, rule, straw};
use super::wrap::truncate;
use super::{Action, Canvas, Component, Cx, Outcome, Overlay};
use chicken_view::activity::StepKind;
use chicken_view::format::tokens;
use chicken_view::stretch::is_run;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Widget};

pub struct StatsPanel;

const BAR_CELLS: usize = 20;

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
        if area.width < 12 || area.height < 2 {
            return;
        }
        if area.width < 32 || area.height < 8 {
            let panel_h = 2u16.min(area.height);
            let panel = Rect::new(area.x, area.bottom() - panel_h, area.width, panel_h);
            canvas.overlay_rect = Some(panel);
            Clear.render(panel, canvas.buf);
            Line::styled("Stats (widen)", accent())
                .render(Rect::new(panel.x + 1, panel.y, panel.width.saturating_sub(2), 1), canvas.buf);
            if panel_h > 1 {
                Line::styled("esc back", dim())
                    .render(Rect::new(panel.x + 1, panel.y + 1, panel.width.saturating_sub(2), 1), canvas.buf);
            }
            return;
        }
        let panel_h = 8u16.min(area.height);
        let panel = Rect::new(area.x, area.bottom() - panel_h, area.width, panel_h);
        canvas.overlay_rect = Some(panel);
        Clear.render(panel, canvas.buf);

        let row = |i: u16| Rect::new(panel.x + 2, panel.y + i, panel.width.saturating_sub(4), 1);
        let width = panel.width.saturating_sub(4) as usize;

        // Top separator rule with inline title.
        Span::styled("─".repeat(panel.width as usize), rule())
            .render(Rect::new(panel.x, panel.y, panel.width, 1), canvas.buf);
        Line::from(vec![
            Span::styled("─ ", rule()),
            Span::styled("Stats ", Style::new().fg(accent()).add_modifier(Modifier::BOLD)),
        ])
        .render(Rect::new(panel.x, panel.y, panel.width.saturating_sub(2), 1), canvas.buf);

        // Row 2: Context bar.
        let window = cx
            .session
            .context_window
            .unwrap_or(cx.model.context_window)
            .max(1);
        let context_line = match &cx.session.usage {
            Some(u) => {
                let used = u.input_tokens.saturating_add(u.output_tokens);
                let ratio = (used as f64 / window as f64).clamp(0.0, 1.0);
                let filled = ((ratio * BAR_CELLS as f64).round() as usize).min(BAR_CELLS);
                let empty = BAR_CELLS - filled;
                let fill_color = if ratio >= 0.9 {
                    failed()
                } else if ratio >= 0.75 {
                    accent()
                } else {
                    straw()
                };
                vec![
                    Span::styled("Context   ", dim()),
                    Span::styled("▰".repeat(filled), fill_color),
                    Span::styled("▱".repeat(empty), rule()),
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

        // Row 3: Cache & tokens from the last request.
        let cache_line = match &cx.session.usage {
            Some(u) => {
                let pct = 100.0 * u.cached_input_tokens as f64 / u.input_tokens.max(1) as f64;
                let uncached = u.input_tokens.saturating_sub(u.cached_input_tokens);
                let pct_color = if pct >= 70.0 { green() } else { muted() };
                let mut spans = vec![
                    Span::styled("Cache     ", dim()),
                    Span::styled(format!("{pct:.0}% cached"), pct_color),
                    Span::styled(
                        format!(
                            " · {} hit · {} fresh · {} out",
                            tokens(u.cached_input_tokens),
                            tokens(uncached),
                            tokens(u.output_tokens),
                        ),
                        muted(),
                    ),
                ];
                if u.reasoning_output_tokens > 0 {
                    spans.push(Span::styled(
                        format!(" · {} reasoning", tokens(u.reasoning_output_tokens)),
                        dim(),
                    ));
                }
                spans
            }
            None => vec![
                Span::styled("Cache     ", dim()),
                Span::styled("no requests yet", muted()),
            ],
        };
        Line::from(truncate(cache_line, width)).render(row(3), canvas.buf);

        // Row 4: Output speed, measured from first output to completion of each response.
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
        Line::from(truncate(speed_line, width)).render(row(4), canvas.buf);

        // Row 5: Activity summary for the focused thread (excluding directory listings from reads).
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
        if reads > 0 {
            parts.push(format!("{reads} read{}", if reads == 1 { "" } else { "s" }));
        }
        if searches > 0 {
            parts.push(format!(
                "{searches} search{}",
                if searches == 1 { "" } else { "es" }
            ));
        }
        if runs > 0 {
            let base = format!("{runs} command{}", if runs == 1 { "" } else { "s" });
            if run_fails > 0 {
                parts.push(format!("{base} ({run_fails} failed)"));
            } else {
                parts.push(base);
            }
        }
        if edits > 0 {
            parts.push(format!("{edits} edit{}", if edits == 1 { "" } else { "s" }));
        }
        let chicks = cx.root.all_agents().len();
        if chicks > 0 {
            parts.push(format!("{chicks} chick{}", if chicks == 1 { "" } else { "s" }));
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
        .render(row(5), canvas.buf);

        // Row 6: Model + effort + fast.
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
        Line::from(truncate(model_spans, width)).render(row(6), canvas.buf);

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
