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

/// A clickable hyperlink within a laid-out block (coordinates relative to block row 0, col 0).
#[derive(Clone, Debug)]
pub struct LinkSpan {
    pub row: usize,
    pub col: usize,
    pub text: String,
    pub osc_url: String,
    pub target: crate::links::OpenTarget,
    pub fg: Option<ratatui::style::Color>,
    pub underlined: bool,
}

#[derive(Default)]
pub struct Laid {
    pub lines: Vec<Line<'static>>,
    /// Hyperlinks in this block (emitted as OSC 8 + clickable with left-click).
    pub links: Vec<LinkSpan>,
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
            let (md_lines, mut md_images, md_links) = markdown::render_with_images(
                &shown,
                width.saturating_sub(2),
                gallery,
                expanded_images,
                cx.screen_height,
            );
            for img in &mut md_images {
                img.col_start += 2; // hanging `"● "` / `"  "` indent
            }
            laid.images = md_images;
            let ssh = crate::links::ssh_host();
            for ml in md_links {
                if let Some(resolved) = crate::links::resolve(&ml.url, cx.cwd, ssh) {
                    laid.links.push(LinkSpan {
                        row: ml.row,
                        col: ml.col + 2, // hanging `"● "` / `"  "` indent
                        text: ml.text,
                        osc_url: resolved.osc_url,
                        target: resolved.open_target,
                        fg: ml.fg,
                        underlined: true,
                    });
                }
            }
            // The answer gets the yolk; words said along the way a quieter dot.
            let dot = match voice {
                Voice::Answer => accent(),
                Voice::Aside => muted(),
            };
            hanging("● ", Style::new().fg(dot), md_lines)
        }
        Block::Thought { text, elapsed_ms, tokens } => {
            // Collapsed by default (surfaced in the focus summary above the answer);
            // Ctrl+O reveals the full thought trace.
            if !cx.details || (text.trim().is_empty() && *tokens == 0) {
                return Laid::default();
            }
            let mut header = match elapsed_ms.and_then(chicken_view::format::took) {
                Some(dur) => format!("Thought · {dur}"),
                None => "Thought".to_owned(),
            };
            if *tokens > 0 {
                header += &format!(" · {} tokens", chicken_view::format::tokens(*tokens));
            }
            let mut lines = vec![Line::from(vec![
                Span::styled("◇ ", dim()),
                Span::styled(header, Style::new().fg(dim())),
            ])];
            let inner_w = width.saturating_sub(2).max(4);
            for raw in text.lines() {
                if raw.trim().is_empty() {
                    lines.push(Line::default());
                    continue;
                }
                let span = [Span::styled(raw.to_owned(), dim())];
                for wrapped in wrap(&span, inner_w) {
                    let mut row = Vec::with_capacity(wrapped.len() + 1);
                    row.push(Span::raw("  "));
                    row.extend(wrapped);
                    lines.push(Line::from(row));
                }
            }
            lines
        }
        Block::Stretch(st) => {
            let s = stretch::layout(st, cx.session, width, expanded);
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
            let mut lines = prefixed("◆ ", "  ", Style::new().fg(dot), &spans, width);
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
            prefixed(
                &glyph,
                "  ",
                Style::new().fg(color),
                &[Span::styled(text.clone(), color)],
                width,
            )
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
                prefixed(arrow, "  ", Style::new().fg(arrow_color), &spans, width)
            }
        }
        Block::Note(text, tone) => {
            let color = match tone {
                Tone::Muted => muted(),
                Tone::Accent => super::theme::accent(),
                Tone::Good => super::theme::green(),
                Tone::Error => theme::failed(),
            };
            prefixed("", "", Style::default(), &[Span::styled(text.clone(), color)], width)
        }
        Block::Divider { text, .. } if text.starts_with("Worked for ") => prefixed(
            "✦ ",
            "  ",
            Style::new().fg(ink()),
            &[Span::styled(text.clone(), Style::new().fg(super::theme::dim()))],
            width,
        ),
        Block::Divider { text, detail } => {
            let dim = Style::new().fg(super::theme::dim());
            let mut lines = prefixed(
                "── ",
                "   ",
                Style::new().fg(super::theme::rule()),
                &[Span::styled(text.clone(), dim)],
                width,
            );
            // Ctrl+O: where the thread before it lives.
            if cx.details && !detail.is_empty() {
                let row = lines.len();
                lines.extend(prefixed(
                    "   ",
                    "   ",
                    Style::default(),
                    &[Span::styled(detail.clone(), dim)],
                    width,
                ));
                if let Some(resolved) =
                    crate::links::resolve(&detail, cx.cwd, crate::links::ssh_host())
                {
                    laid.links.push(LinkSpan {
                        row,
                        col: 3,
                        text: detail.clone(),
                        osc_url: resolved.osc_url,
                        target: resolved.open_target,
                        fg: Some(super::theme::dim()),
                        underlined: false,
                    });
                }
            }
            lines
        }
        Block::Question { entries, outcome } => {
            let answered = *outcome == QuestionOutcome::Answered;
            let rail_color = if answered { accent() } else { rule() };
            let rail = Style::new().fg(rail_color);
            let bg = Style::new().bg(theme::paper());
            let rail_line = |spans: &[Span<'static>]| -> Vec<Line<'static>> {
                prefixed("▎ ", "▎ ", rail, spans, width)
                    .into_iter()
                    .map(|l| l.style(bg))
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
        Block::Shell {
            command,
            output,
            exit_code,
            running,
            interrupted,
        } => {
            let mut head_spans = vec![Span::styled(command.clone(), ink())];
            if *running {
                head_spans.push(Span::styled(" · running", dim()));
            } else if *interrupted {
                head_spans.push(Span::styled(" · interrupted", dim()));
            } else if let Some(code) = exit_code {
                if *code != 0 {
                    head_spans.push(Span::styled(
                        format!("  {} exit {code}", chicken_view::tuning::FAILED_GLYPH),
                        theme::failed(),
                    ));
                }
            } else {
                head_spans.push(Span::styled(
                    format!("  {} signal", chicken_view::tuning::FAILED_GLYPH),
                    theme::failed(),
                ));
            }
            let bg = Style::new().bg(theme::paper());
            let mut out: Vec<Line<'static>> = prefixed(
                "! ",
                "  ",
                Style::new().fg(theme::shell()),
                &head_spans,
                width,
            )
            .into_iter()
            .map(|l| l.style(bg))
            .collect();
            let raw_lines: Vec<&str> = output
                .trim_end_matches('\n')
                .lines()
                .collect();
            if raw_lines.is_empty() {
                if !*running {
                    out.push(Line::from(vec![
                        Span::styled("  ⎿  ", dim()),
                        Span::styled("(no output)", dim()),
                    ]));
                }
            } else {
                let limit = if cx.details { raw_lines.len() } else { 12 };
                let shown = raw_lines.len().min(limit);
                let body_room = width.saturating_sub(5).max(8);
                for (i, line_str) in raw_lines[..shown].iter().enumerate() {
                    let prefix = if i == 0 { "  ⎿  " } else { "     " };
                    let mut spans = vec![Span::styled(prefix, dim())];
                    spans.extend(super::wrap::truncate(
                        vec![Span::styled(
                            chicken_view::format::clean(line_str),
                            muted(),
                        )],
                        body_room,
                    ));
                    out.push(Line::from(spans));
                }
                if raw_lines.len() > shown {
                    let more = raw_lines.len() - shown;
                    out.push(Line::from(vec![
                        Span::styled("     ", dim()),
                        Span::styled(format!("… +{more} more lines · ctrl+o"), dim()),
                    ]));
                }
            }
            out
        }
        Block::Image(img) => {
            if let Some(resolved) = crate::links::resolve(
                &img.link.display().to_string(),
                cx.cwd,
                crate::links::ssh_host(),
            ) {
                laid.links.push(LinkSpan {
                    row: 0,
                    col: 4,
                    text: img.label.clone(),
                    osc_url: resolved.osc_url,
                    target: resolved.open_target,
                    fg: Some(chip()),
                    underlined: false,
                });
            }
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
    prefixed(marker, "  ", Style::new().fg(muted()), &ink, width)
        .into_iter()
        .map(|line| line.style(Style::new().bg(theme::paper())))
        .collect()
}

pub(super) fn prefixed(
    first: &str,
    rest: &str,
    prefix_style: Style,
    spans: &[Span<'static>],
    width: usize,
) -> Vec<Line<'static>> {
    let avail = width
        .saturating_sub(unicode_width::UnicodeWidthStr::width(first))
        .max(1);
    wrap(spans, avail)
        .into_iter()
        .enumerate()
        .map(|(i, row)| {
            let lead = if i == 0 { first } else { rest };
            let mut line = vec![Span::styled(lead.to_owned(), prefix_style)];
            line.extend(row);
            Line::from(line)
        })
        .collect()
}

/// Already-wrapped lines under a marker, indented to match it.
pub(super) fn hanging(
    marker: &str,
    style: Style,
    lines: Vec<Line<'static>>,
) -> Vec<Line<'static>> {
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

/// Shared inline thumbnail framing for `Block::Image` and assistant Markdown images.
#[allow(clippy::too_many_arguments)]
pub(super) fn inline_frame(
    path: &std::path::Path,
    label: String,
    data_base64: Option<&str>,
    gallery: &Gallery,
    expanded: bool,
    screen_height: u16,
    avail_cols: u16,
    thumb_cols: u16,
    thumb_rows: u16,
    indent: usize,
    block_start: usize,
    row_start: usize,
) -> (Vec<Line<'static>>, Option<ImageBox>) {
    gallery.request(path, data_base64);
    let (thumb, note) = match gallery.get(path) {
        Some(Slot::Ready(t)) => (Some(t), String::new()),
        Some(Slot::Failed(e)) => (None, format!("can't show image: {e}")),
        _ => (None, "loading…".into()),
    };
    let (cols, rows) = if expanded {
        (
            avail_cols.min(110),
            ((screen_height as usize * 60) / 100).clamp(14, 28) as u16,
        )
    } else {
        (thumb_cols.min(avail_cols), thumb_rows)
    };
    if cols < 4 {
        return (Vec::new(), None);
    }
    let tag = gallery.tag(path);
    let (fit_cols, fit_rows, ready) = match &thumb {
        Some(t) => {
            let (c, r) = images::fit(t.width, t.height, cols, rows);
            (c, r, true)
        }
        None => (cols, 1, false),
    };
    let frame = images::framed(thumb.as_deref(), &note, cols, rows, indent);
    let img_box = ImageBox {
        label,
        path: path.to_path_buf(),
        tag,
        block_start,
        block_rows: 1 + frame.len(),
        row_start,
        col_start: (indent + 1) as u16,
        cols: fit_cols,
        rows: fit_rows,
        ready,
    };
    (frame, Some(img_box))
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
    let (frame, img_box) = inline_frame(
        &img.path,
        img.label.clone(),
        img.data_base64.as_deref(),
        gallery,
        expanded,
        screen_height,
        width.saturating_sub(8) as u16,
        THUMB_COLS,
        THUMB_ROWS,
        4,
        0,
        2,
    );
    lines.extend(frame);
    (lines, img_box)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn agent_messages_are_compact_one_liners_in_focus_and_expand_with_details() {
        let session = chicken_view::Session::new();
        crate::ui::with_test_cx(&session, |cx| {
            let long = "My edits are complete across auth, session, wire, and MCP. All 52 tests passed and no further edits are planned.";
            let incoming = Block::Message { peer: "agent-1".into(), outgoing: false, text: long.into() };
            let outgoing = Block::Message { peer: "agent-1".into(), outgoing: true, text: long.into() };

            let compact_in = layout(&incoming, false, 48, false, &HashSet::new(), cx);
            assert!(compact_in.lines.is_empty(), "hidden in main default view");

            let compact_out = layout(&outgoing, false, 48, false, &HashSet::new(), cx);
            assert!(compact_out.lines.is_empty(), "hidden in main default view");

            let status = Block::Status {
                text: "agent-1 finished".into(),
                failed: false,
                detail: Some("All 41 checks passed.".into()),
            };
            let compact_status = layout(&status, false, 48, false, &HashSet::new(), cx);
            assert_eq!(compact_status.lines.len(), 1);
            assert!(compact_status.lines[0].to_string().contains("Pip finished"));
            assert!(compact_status.lines[0].to_string().contains("ctrl+o"));

            cx.details = true;
            let full_in = layout(&incoming, false, 48, true, &HashSet::new(), cx);
            assert!(full_in.lines.len() >= 3);
            assert!(full_in.lines[0].to_string().starts_with("← Pip: "));

            let full_status = layout(&status, false, 48, true, &HashSet::new(), cx);
            assert!(full_status.lines.len() >= 2);
            assert!(full_status.lines[1].to_string().contains("All 41 checks passed."));
        });
    }
}
