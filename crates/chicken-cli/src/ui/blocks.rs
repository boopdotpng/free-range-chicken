//! Layout for one timeline block at one width. Pure apart from asking the gallery to decode an
//! image it is about to show; the transcript caches the result per item revision.
use super::{Cx, markdown, stretch};
use super::theme::{self, accent, chip, dim, green, ink, muted, rule, settled};
use super::wrap::wrap;
use crate::images::{self, Gallery, Slot};
use chicken_view::tuning::chick_name;
use chicken_view::{Block, ImageRef, QuestionOutcome, Tone, Voice};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use std::path::PathBuf;

/// Transcript thumbnails: about this wide, never taller.
const THUMB_COLS: u16 = 36;
const THUMB_ROWS: u16 = 8;

/// Interior cell box of an inline image frame, relative to the block's first line.
#[derive(Clone, Debug)]
pub struct ImageBox {
    pub label: String,
    pub path: PathBuf,
    pub tag: u8,
    pub block_start: usize,
    pub block_rows: usize,
    pub row_start: usize,
    pub col_start: u16,
    pub cols: u16,
    pub rows: u16,
    pub ready: bool,
}

#[derive(Default)]
pub struct Laid {
    pub lines: Vec<Line<'static>>,
    /// (row, column, label, url) of a label to hyperlink.
    pub link: Option<(usize, usize, String, String)>,
    /// A streak of failures turns the sun red.
    pub trouble: bool,
    /// Child rows have independent clocks and heartbeats.
    pub volatile: bool,
    /// (row, activity ID) of subagent lines, to open that chick's view on click.
    pub agents: Vec<(usize, String)>,
    /// (row, job ID) of background job lines, to peek at the log tail on click.
    pub jobs: Vec<(usize, String)>,
    /// (row, label, path) of `read` image beats/steps (click to expand).
    pub image_rows: Vec<(usize, String, PathBuf)>,
    /// Inline image frames inside this block (for Retina placement + click-to-expand).
    pub images: Vec<ImageBox>,
}

/// `open`: this block is the session's open stretch, which shows the current step.
/// `expanded`: show full per-step breakdown for this block (global Ctrl+O or per-stretch click).
pub fn layout(
    block: &Block,
    open: bool,
    width: usize,
    expanded: bool,
    expanded_images: &std::collections::HashSet<PathBuf>,
    cx: &Cx,
) -> Laid {
    let gallery = cx.gallery;
    let mut laid = Laid::default();
    laid.lines = match block {
        Block::User(text) => paper("❯ ", text, width),
        Block::Steer(text) => paper("↳ ", text, width),
        Block::Assistant(text, voice) => {
            let shown = if open {
                markdown::close_open_spans(text)
            } else {
                std::borrow::Cow::Borrowed(text.as_str())
            };
            let (md_lines, md_images) = markdown::render_with_images(
                &shown,
                width.saturating_sub(2),
                gallery,
                expanded_images,
                cx.screen_height,
            );
            laid.images = md_images
                .into_iter()
                .map(|img| ImageBox {
                    label: img.label,
                    path: img.path,
                    tag: img.tag,
                    block_start: img.block_start,
                    block_rows: img.block_rows,
                    row_start: img.row_start,
                    col_start: img.col_start + 2, // hanging `"● "` / `"  "` indent
                    cols: img.cols,
                    rows: img.rows,
                    ready: img.ready,
                })
                .collect();
            // The answer gets the yolk; words said along the way a quieter dot.
            let dot = match voice {
                Voice::Answer => accent(),
                Voice::Aside => muted(),
            };
            hanging("● ", Style::new().fg(dot), md_lines)
        }
        Block::Stretch(st) => {
            let s = stretch::layout(st, cx.session, width, expanded);
            laid.trouble = s.trouble;
            laid.volatile = !s.jobs.is_empty();
            laid.agents = s.agents;
            laid.jobs = s.jobs;
            laid.image_rows = s.image_rows;
            s.lines
        }
        Block::Status { text, failed, detail } => {
            let dot = if *failed { theme::failed() } else { muted() };
            let shown = rewrite_chick_prefix(text);
            let mut spans = vec![Span::styled(shown, settled())];
            if !cx.details && detail.is_some() {
                spans.push(Span::styled(" · ctrl+o", dim()));
            }
            let mut lines = prefixed("◆ ", "  ", &spans, width);
            if let Some(first) = lines.first_mut().and_then(|l| l.spans.first_mut()) {
                first.style = Style::new().fg(dot);
            }
            if cx.details
                && let Some(report) = detail.as_deref()
                && !report.trim().is_empty()
            {
                let inner_w = width.saturating_sub(2).max(4);
                let md = markdown::render(report, inner_w);
                lines.extend(hanging("  ", Style::default(), md));
            }
            lines
        }
        Block::Job { text, failed } => {
            let color = if *failed { theme::failed() } else { dim() };
            let glyph = format!("{} ", chicken_view::tuning::JOB_GLYPH);
            prefixed(&glyph, "  ", &[Span::styled(text.clone(), color)], width)
                .into_iter()
                .map(|mut l| {
                    if let Some(first) = l.spans.first_mut() {
                        first.style = Style::new().fg(color);
                    }
                    l
                })
                .collect()
        }
        Block::Message { peer, outgoing, text } => {
            // Hide subagent ↔ main chatter in main's default view; Ctrl+O reveals every message.
            if !cx.details && cx.agent.is_none() {
                return Laid::default();
            }
            let peer_name = chick_name(peer);
            if !cx.details {
                let self_name = cx
                    .agent
                    .map_or_else(|| "main".to_owned(), chicken_view::AgentView::chick_title);
                let (from, to, from_color, to_color) = if *outgoing {
                    (self_name, peer_name, muted(), chip())
                } else {
                    (peer_name, self_name, chip(), muted())
                };
                let spans = vec![
                    Span::raw("  "),
                    Span::styled(from, from_color),
                    Span::styled(" → ", dim()),
                    Span::styled(to, to_color),
                ];
                vec![Line::from(super::wrap::truncate(spans, width))]
            } else {
                let (arrow, arrow_color, name_color) = if *outgoing {
                    ("→ ", dim(), muted())
                } else {
                    ("← ", chip(), chip())
                };
                let spans = [
                    Span::styled(format!("{peer_name}: "), Style::new().fg(name_color)),
                    Span::styled(text.trim_end().to_owned(), ink()),
                ];
                let mut lines = prefixed(arrow, "  ", &spans, width);
                if let Some(first) = lines.first_mut().and_then(|l| l.spans.first_mut()) {
                    first.style = Style::new().fg(arrow_color);
                }
                lines
            }
        }
        Block::Note(text, tone) => {
            let color = match tone {
                Tone::Muted => muted(),
                Tone::Accent => super::theme::accent(),
                Tone::Good => super::theme::green(),
                Tone::Error => theme::failed(),
            };
            prefixed("", "", &[Span::styled(text.clone(), color)], width)
        }
        Block::Divider { text, detail } => {
            let dim = Style::new().fg(super::theme::dim());
            let mut lines = prefixed("── ", "   ", &[Span::styled(text.clone(), dim)], width);
            if let Some(first) = lines.first_mut().and_then(|l| l.spans.first_mut()) {
                first.style = Style::new().fg(super::theme::rule());
            }
            // Ctrl+O: where the thread before it lives.
            if cx.details && !detail.is_empty() {
                let row = lines.len();
                lines.extend(prefixed(
                    "   ",
                    "   ",
                    &[Span::styled(detail.clone(), dim)],
                    width,
                ));
                laid.link = Some((row, 3, detail.clone(), format!("file://{detail}")));
            }
            lines
        }
        Block::Question { entries, outcome } => {
            let answered = *outcome == QuestionOutcome::Answered;
            let rail_color = if answered { accent() } else { rule() };
            let rail = Style::new().fg(rail_color);
            let bg = Style::new().bg(theme::paper());
            let rail_line = |spans: &[Span<'static>]| -> Vec<Line<'static>> {
                prefixed("▎ ", "▎ ", spans, width)
                    .into_iter()
                    .map(|mut l| {
                        if let Some(first) = l.spans.first_mut() {
                            first.style = rail;
                        }
                        l.style(bg)
                    })
                    .collect()
            };
            let mut out = Vec::new();
            for (i, entry) in entries.iter().enumerate() {
                if i > 0 {
                    out.push(Line::from(Span::styled("▎", rail)).style(bg));
                }
                let mut q_spans = Vec::new();
                if let Some(h) = &entry.header
                    && h != &entry.question
                {
                    q_spans.push(Span::styled(format!("{h} · "), dim()));
                }
                let q_text = if !entry.question.is_empty() {
                    entry.question.clone()
                } else {
                    entry.header.clone().unwrap_or_default()
                };
                if !q_text.is_empty() {
                    q_spans.push(Span::styled(q_text, muted()));
                    out.extend(rail_line(&q_spans));
                }
                if answered {
                    let ans = if entry.answer.is_empty() {
                        "—".to_owned()
                    } else {
                        entry.answer.clone()
                    };
                    out.extend(rail_line(&[
                        Span::styled("✓ ", green()),
                        Span::styled(ans, ink()),
                    ]));
                }
            }
            match outcome {
                QuestionOutcome::Answered if out.is_empty() => {
                    out.extend(rail_line(&[Span::styled("Answered", dim())]));
                }
                QuestionOutcome::Skipped => {
                    let label = if out.is_empty() {
                        "Question skipped"
                    } else {
                        "skipped"
                    };
                    out.extend(rail_line(&[Span::styled(label, dim())]));
                }
                QuestionOutcome::TimedOut => {
                    let label = if out.is_empty() {
                        "Question unanswered"
                    } else {
                        "did not answer"
                    };
                    out.extend(rail_line(&[Span::styled(label, dim())]));
                }
                QuestionOutcome::Answered => {}
            }
            out
        }
        Block::Image(img) => {
            laid.link = Some((
                0,
                4,
                img.label.clone(),
                format!("file://{}", img.link.display()),
            ));
            let img_expanded = expanded_images.contains(&img.path);
            let (lines, img_box) = image(img, width, gallery, img_expanded, cx.screen_height);
            if let Some(b) = img_box {
                laid.images.push(b);
            }
            lines
        }
    };
    laid
}

/// Turn `"agent-1 finished"` into `"Pip finished"` for presentation only.
fn rewrite_chick_prefix(text: &str) -> String {
    if let Some((first, rest)) = text.split_once(' ')
        && first.starts_with("agent-")
    {
        return format!("{} {rest}", chick_name(first));
    }
    text.to_owned()
}

/// A user message or delivered steer: a marker and text on a full-width paper background.
fn paper(marker: &str, text: &str, width: usize) -> Vec<Line<'static>> {
    let ink = [Span::styled(text.trim_end().to_owned(), ink())];
    prefixed(marker, "  ", &ink, width)
        .into_iter()
        .map(|mut line| {
            if let Some(first) = line.spans.first_mut() {
                first.style = Style::new().fg(muted());
            }
            line.style(Style::new().bg(theme::paper()))
        })
        .collect()
}

fn prefixed(first: &str, rest: &str, spans: &[Span<'static>], width: usize) -> Vec<Line<'static>> {
    let avail = width
        .saturating_sub(unicode_width::UnicodeWidthStr::width(first))
        .max(1);
    wrap(spans, avail)
        .into_iter()
        .enumerate()
        .map(|(i, row)| {
            let mut line = vec![Span::raw(if i == 0 { first } else { rest }.to_owned())];
            line.extend(row);
            Line::from(line)
        })
        .collect()
}

/// Already-wrapped lines under a marker, indented to match it.
fn hanging(marker: &str, style: Style, lines: Vec<Line<'static>>) -> Vec<Line<'static>> {
    let indent = " ".repeat(unicode_width::UnicodeWidthStr::width(marker));
    lines
        .into_iter()
        .enumerate()
        .map(|(i, line)| {
            let head = if i == 0 {
                Span::styled(marker.to_owned(), style)
            } else {
                Span::raw(indent.clone())
            };
            let mut spans = vec![head];
            spans.extend(line.spans);
            Line::from(spans).style(line.style)
        })
        .collect()
}

/// `  └ [Image #N]`, then a framed thumbnail indented under it, plus the interior rect for
/// Retina Kitty/iTerm2 protocol rendering. Clicking toggles inline expansion.
fn image(
    img: &ImageRef,
    width: usize,
    gallery: &Gallery,
    expanded: bool,
    screen_height: u16,
) -> (Vec<Line<'static>>, Option<ImageBox>) {
    gallery.request(&img.path, img.data_base64.as_deref());
    let mut lines = vec![Line::from(vec![
        Span::styled("  └ ", muted()),
        Span::styled(img.label.clone(), ink()),
        Span::styled(
            if expanded {
                " · click to shrink"
            } else {
                " · click to expand"
            },
            dim(),
        ),
    ])];
    let (thumb, note) = match gallery.get(&img.path) {
        Some(Slot::Ready(t)) => (Some(t), String::new()),
        Some(Slot::Failed(e)) => (None, format!("can't show image: {e}")),
        _ => (None, "loading…".into()),
    };
    let indent = 4usize;
    let avail_cols = width.saturating_sub(8) as u16;
    let (cols, rows) = if expanded {
        let c = avail_cols.min(110);
        let r = ((screen_height as usize * 60) / 100).clamp(14, 28) as u16;
        (c, r)
    } else {
        (THUMB_COLS.min(avail_cols), THUMB_ROWS)
    };
    let mut img_box = None;
    if cols >= 4 {
        let tag = gallery.tag(&img.path);
        let (fit_cols, fit_rows, ready) = match &thumb {
            Some(t) => {
                let (c, r) = images::fit(t.width, t.height, cols, rows);
                (c, r, true)
            }
            None => (cols, 1, false),
        };
        lines.extend(images::framed(thumb.as_deref(), &note, cols, rows, indent));
        img_box = Some(ImageBox {
            label: img.label.clone(),
            path: img.path.clone(),
            tag,
            block_start: 0,
            block_rows: lines.len(),
            row_start: 2,
            col_start: (indent + 1) as u16,
            cols: fit_cols,
            rows: fit_rows,
            ready,
        });
    }
    (lines, img_box)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn agent_messages_are_compact_one_liners_in_focus_and_expand_with_details() {
        let session = chicken_view::Session::new();
        let model = chicken_core::models::ModelInfo::default_model();
        let gallery = crate::images::Gallery::new(tokio::sync::mpsc::unbounded_channel().0);
        let mut cx = Cx {
            now: std::time::Instant::now(),
            session: &session,
            settings: chicken_core::engine::Settings {
                effort: model.default_effort,
                summary_mode: chicken_core::types::ReasoningSummaryMode::Off,
                fast: false,
                tool_mode: chicken_core::profile::ToolMode::Hybrid,
            },
            model: &model,
            gallery: &gallery,
            graphics: crate::images::Graphics::Halfblocks,
            details: false,
            yolo: false,
            dock_focused: false,
            quit_armed: None,
            quit_confirm: None,
            toast: None,
            stash: &[],
            reduced_motion: true,
            screen_height: 24,
            scrolled: false,
            mouse: true,
            root: &session,
            diffstat: None,
            agent: None,
        };
        let long = "My edits are complete across auth, session, wire, and MCP. All 52 tests passed and no further edits are planned.";
        let incoming = Block::Message { peer: "agent-1".into(), outgoing: false, text: long.into() };
        let outgoing = Block::Message { peer: "agent-1".into(), outgoing: true, text: long.into() };

        let compact_in = layout(&incoming, false, 48, false, &HashSet::new(), &cx);
        assert!(compact_in.lines.is_empty(), "hidden in main default view");

        let compact_out = layout(&outgoing, false, 48, false, &HashSet::new(), &cx);
        assert!(compact_out.lines.is_empty(), "hidden in main default view");

        let status = Block::Status {
            text: "agent-1 finished".into(),
            failed: false,
            detail: Some("All 41 checks passed.".into()),
        };
        let compact_status = layout(&status, false, 48, false, &HashSet::new(), &cx);
        assert_eq!(compact_status.lines.len(), 1);
        assert!(compact_status.lines[0].to_string().contains("Pip finished"));
        assert!(compact_status.lines[0].to_string().contains("ctrl+o"));

        cx.details = true;
        let full_in = layout(&incoming, false, 48, true, &HashSet::new(), &cx);
        assert!(full_in.lines.len() >= 3);
        assert!(full_in.lines[0].to_string().starts_with("← Pip: "));

        let full_status = layout(&status, false, 48, true, &HashSet::new(), &cx);
        assert!(full_status.lines.len() >= 2);
        assert!(full_status.lines[1].to_string().contains("All 41 checks passed."));
    }
}
