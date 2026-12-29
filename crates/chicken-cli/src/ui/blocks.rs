//! Layout for one timeline block at one width. Pure apart from asking the gallery to decode an
//! image it is about to show; the transcript caches the result per item revision.
use super::{Cx, markdown, stretch};
use super::theme::{CHIP, DIM, FAILED, INK, MUTED, PAPER, SETTLED};
use super::wrap::wrap;
use crate::images::{self, Gallery, Slot};
use chicken_view::tuning::chick_name;
use chicken_view::{Block, ImageRef, Tone};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use std::path::PathBuf;

/// Transcript thumbnails: about this wide, never taller.
const THUMB_COLS: u16 = 36;
const THUMB_ROWS: u16 = 8;
/// Rows of a message between threads before it is cut short (Ctrl+O shows all).
const MESSAGE_ROWS: usize = 3;

/// Interior cell box of an inline `Block::Image` frame, relative to the block's first line.
#[derive(Clone, Debug)]
pub struct ImageBox {
    pub path: PathBuf,
    pub row_start: usize,
    pub col_start: u16,
    pub cols: u16,
    pub rows: u16,
}

#[derive(Default)]
pub struct Laid {
    pub lines: Vec<Line<'static>>,
    /// (row, column, label, url) of a label to hyperlink.
    pub link: Option<(usize, usize, String, String)>,
    /// The first line's dot breathes.
    pub live: bool,
    /// Changes with time (a live stretch's timers and breathing pip): lay out every frame.
    pub volatile: bool,
    /// (row, activity ID) of subagent lines, to open that chick's view on click.
    pub agents: Vec<(usize, String)>,
    /// (row, job ID) of background job lines, to peek at the log tail on click.
    pub jobs: Vec<(usize, String)>,
    /// True for stretches (row 0 is clickable to fold/unfold just that stretch).
    pub stretch: bool,
    /// Inline protocol image placement box inside the thumbnail frame, once decoded.
    pub image: Option<ImageBox>,
}

/// `open`: this block is the session's open stretch, which shows the model's current phase.
/// `expanded`: show full per-step breakdown for this block (global Ctrl+O or per-stretch click).
pub fn layout(
    block: &Block,
    open: bool,
    width: usize,
    expanded: bool,
    cx: &Cx,
) -> Laid {
    let gallery = cx.gallery;
    let mut laid = Laid::default();
    laid.lines = match block {
        Block::User(text) => paper("❯ ", text, width),
        Block::Steer(text) => paper("↳ ", text, width),
        Block::Assistant(text) => {
            hanging("● ", Style::new().fg(INK), markdown::render(text, width.saturating_sub(2)))
        }
        Block::Stretch(st) => {
            let s = stretch::layout(st, cx.session, open, width, expanded, cx.now);
            laid.live = s.breathing;
            laid.volatile = st.live() || !st.agents.is_empty() || !st.jobs.is_empty();
            laid.agents = s.agents;
            laid.jobs = s.jobs;
            laid.stretch = true;
            s.lines
        }
        Block::Status { text, failed } => {
            let dot = if *failed { FAILED } else { MUTED };
            let shown = rewrite_chick_prefix(text);
            let mut lines = prefixed("● ", "  ", &[Span::styled(shown, SETTLED)], width);
            if let Some(first) = lines.first_mut().and_then(|l| l.spans.first_mut()) {
                first.style = Style::new().fg(dot);
            }
            lines
        }
        Block::Job { text, failed } => {
            let color = if *failed { FAILED } else { DIM };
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
        Block::Message { from, text } => {
            let sender = chick_name(from);
            let spans = [
                Span::styled(format!("{sender}: "), Style::new().fg(CHIP)),
                Span::styled(text.trim_end().to_owned(), INK),
            ];
            let mut lines = prefixed("✉ ", "  ", &spans, width);
            if let Some(first) = lines.first_mut().and_then(|l| l.spans.first_mut()) {
                first.style = Style::new().fg(CHIP);
            }
            // A compact row; Ctrl+O shows the whole message.
            if !cx.details && lines.len() > MESSAGE_ROWS {
                lines.truncate(MESSAGE_ROWS);
                if let Some(last) = lines.last_mut() {
                    last.spans.push(Span::styled(" …", Style::new().fg(MUTED)));
                }
            }
            lines
        }
        Block::Note(text, tone) => {
            let color = match tone {
                Tone::Muted => MUTED,
                Tone::Accent => super::theme::ACCENT,
                Tone::Good => super::theme::GREEN,
                Tone::Error => FAILED,
            };
            prefixed("", "", &[Span::styled(text.clone(), color)], width)
        }
        Block::Divider { text, detail } => {
            let dim = Style::new().fg(super::theme::DIM);
            let mut lines = prefixed("── ", "   ", &[Span::styled(text.clone(), dim)], width);
            if let Some(first) = lines.first_mut().and_then(|l| l.spans.first_mut()) {
                first.style = Style::new().fg(super::theme::RULE);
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
        Block::Image(img) => {
            laid.link = Some((
                0,
                4,
                img.label.clone(),
                format!("file://{}", img.link.display()),
            ));
            let (lines, img_box) = image(img, width, gallery);
            laid.image = img_box;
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
    let ink = [Span::styled(text.trim_end().to_owned(), INK)];
    prefixed(marker, "  ", &ink, width)
        .into_iter()
        .map(|mut line| {
            if let Some(first) = line.spans.first_mut() {
                first.style = Style::new().fg(MUTED);
            }
            line.style(Style::new().bg(PAPER))
        })
        .collect()
}

fn prefixed(first: &str, rest: &str, spans: &[Span<'static>], width: usize) -> Vec<Line<'static>> {
    let avail = width.saturating_sub(first.chars().count()).max(1);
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
    let indent = " ".repeat(marker.chars().count());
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
/// Retina Kitty/iTerm2 protocol rendering.
fn image(img: &ImageRef, width: usize, gallery: &Gallery) -> (Vec<Line<'static>>, Option<ImageBox>) {
    gallery.request(&img.path, img.data_base64.as_deref());
    let mut lines = vec![Line::from(vec![
        Span::styled("  └ ", MUTED),
        Span::styled(img.label.clone(), INK),
    ])];
    let (thumb, note) = match gallery.get(&img.path) {
        Some(Slot::Ready(t)) => (Some(t), String::new()),
        Some(Slot::Failed(e)) => (None, format!("can't show image: {e}")),
        _ => (None, "loading…".into()),
    };
    let indent = 4usize;
    let cols = THUMB_COLS.min(width.saturating_sub(8) as u16);
    let mut img_box = None;
    if cols >= 4 {
        if let Some(t) = &thumb {
            let (fit_cols, fit_rows) = images::fit(t.width, t.height, cols, THUMB_ROWS);
            // Row 0 is `  └ [Image #N]`, row 1 is `    ╭──╮`, rows 2..2+fit_rows are the image.
            img_box = Some(ImageBox {
                path: img.path.clone(),
                row_start: 2,
                col_start: (indent + 1) as u16,
                cols: fit_cols,
                rows: fit_rows,
            });
        }
        lines.extend(images::framed(thumb.as_deref(), &note, cols, THUMB_ROWS, indent));
    }
    (lines, img_box)
}
