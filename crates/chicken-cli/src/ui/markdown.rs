//! Assistant prose as styled, wrapped lines. The chunker streams whole words,
//! holding unfinished spans and committing tables and fences by complete rows.
use super::blocks::{ImageBox, inline_frame};
use super::highlight;
use super::theme::{accent, code, dim, link, muted, row_rule, rule};
use super::wrap::{self, wrap};
use crate::images::Gallery;
use crate::math::{self, Extracted, Piece};
use crate::mermaid::{self, Ink};
use pulldown_cmark::{Alignment, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use std::path::{Path, PathBuf};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

const MD_THUMB_COLS: u16 = 40;
const MD_THUMB_ROWS: u16 = 9;

/// A rendered link segment within a Markdown block (coordinates relative to block row 0, col 0).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MdLink {
    pub row: usize,
    pub col: usize,
    pub text: String,
    pub url: String,
    pub fg: Option<Color>,
}

pub fn render(text: &str, width: usize) -> Vec<Line<'static>> {
    render_inner(text, width, None, None, 24).0
}

pub fn render_with_images(
    text: &str,
    width: usize,
    gallery: &Gallery,
    expanded_images: &std::collections::HashSet<PathBuf>,
    screen_height: u16,
) -> (Vec<Line<'static>>, Vec<ImageBox>, Vec<MdLink>) {
    render_inner(text, width, Some(gallery), Some(expanded_images), screen_height)
}

/// Auto-close trailing unclosed `**bold**` or `` `code` `` spans for live streaming blocks so
/// slow token streams glide smoothly without flashing raw markdown punctuation.
pub fn close_open_spans(text: &str) -> std::borrow::Cow<'_, str> {
    match math::close_open(text) {
        std::borrow::Cow::Borrowed(text) => close_markup(text),
        std::borrow::Cow::Owned(text) => close_markup(&text).into_owned().into(),
    }
}

fn in_fence(text: &str) -> bool {
    let fence = |l: &&str| l.trim_start().starts_with("```") || l.trim_start().starts_with("~~~");
    text.lines().filter(fence).count() % 2 == 1
}

fn close_markup(text: &str) -> std::borrow::Cow<'_, str> {
    if in_fence(text) {
        return std::borrow::Cow::Borrowed(text);
    }
    let tail = text.rsplit_once("\n\n").map_or(text, |(_, rest)| rest);
    let mut in_code = false;
    let mut in_bold = false;
    let mut bold_start = 0usize;
    let mut code_start = 0usize;
    let bytes = tail.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'`' => {
                in_code = !in_code;
                if in_code {
                    code_start = i + 1;
                }
                i += 1;
            }
            _ if in_code => i += 1,
            b'\\' if i + 1 < bytes.len() => i += 2,
            b'*' if i + 1 < bytes.len() && bytes[i + 1] == b'*' => {
                in_bold = !in_bold;
                if in_bold {
                    bold_start = i + 2;
                }
                i += 2;
            }
            _ => i += 1,
        }
    }
    let mut suffix = String::new();
    if in_code && code_start < tail.len() {
        suffix.push('`');
    }
    if in_bold && bold_start < tail.len() && !tail[bold_start..].trim().is_empty() {
        suffix.push_str("**");
    }
    if suffix.is_empty() {
        std::borrow::Cow::Borrowed(text)
    } else {
        let mut owned = String::with_capacity(text.len() + suffix.len());
        owned.push_str(text);
        owned.push_str(&suffix);
        std::borrow::Cow::Owned(owned)
    }
}

fn render_inner(
    text: &str,
    width: usize,
    gallery: Option<&Gallery>,
    expanded_images: Option<&std::collections::HashSet<PathBuf>>,
    screen_height: u16,
) -> (Vec<Line<'static>>, Vec<ImageBox>, Vec<MdLink>) {
    let (text, formulas) = Extracted::take(text);
    let mut md = Md {
        width: width.max(8),
        formulas,
        gallery,
        expanded_images,
        screen_height,
        ..Md::default()
    };
    let opts = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let open_fence = in_fence(&text);
    let end = text.trim_end().len();
    for (event, range) in Parser::new_ext(&text, opts).into_offset_iter() {
        md.open_code = open_fence && range.end >= end;
        md.event(event);
    }
    md.flush();
    (md.out, md.images, md.links)
}

#[derive(Default)]
struct Md<'a> {
    width: usize,
    gallery: Option<&'a Gallery>,
    expanded_images: Option<&'a std::collections::HashSet<PathBuf>>,
    screen_height: u16,
    formulas: Extracted,
    out: Vec<Line<'static>>,
    images: Vec<ImageBox>,
    links: Vec<MdLink>,
    /// Links `(non_ws_chars, dest_url)` queued during the current paragraph/item before `flush()`.
    pending_links: Vec<(String, String)>,
    spans: Vec<Span<'static>>,
    styles: Vec<Style>,
    /// Open lists: the next number for ordered ones.
    lists: Vec<Option<u64>>,
    /// The marker for the item whose first line hasn't been emitted yet.
    marker: Option<String>,
    quote: usize,
    code: Option<(String, String)>,
    /// The current event is in a code block that is still streaming in.
    open_code: bool,
    table: Option<Table>,
    link: Option<(String, usize)>,
    /// Collecting alt text for an open `![alt](dest_url)` image tag.
    image: Option<(String, String)>,
}

#[derive(Default)]
struct Table {
    aligns: Vec<Alignment>,
    rows: Vec<Vec<Vec<Span<'static>>>>,
    cell: Vec<Span<'static>>,
    head_rows: usize,
}

impl<'a> Md<'a> {
    fn style(&self) -> Style {
        self.styles.last().copied().unwrap_or_default()
    }

    fn push_style(&mut self, f: impl FnOnce(Style) -> Style) {
        let s = f(self.style());
        self.styles.push(s);
    }

    fn text(&mut self, text: &str, style: Style) {
        if let Some((_, alt)) = &mut self.image {
            alt.push_str(text);
            return;
        }
        let span = Span::styled(text.to_owned(), style);
        match &mut self.table {
            Some(t) => t.cell.push(span),
            None => self.spans.push(span),
        }
    }

    fn prose(&mut self, text: &str) {
        if self.image.is_some() || self.link.is_some() {
            let text = self.formulas.restore(text).into_owned();
            return self.text(&text, self.style());
        }
        let formulas = std::mem::take(&mut self.formulas);
        for piece in formulas.pieces(text) {
            match piece {
                Piece::Text(t) if self.spans.is_empty() && t.trim().is_empty() => {}
                Piece::Text(t) => self.text(t, self.style()),
                Piece::Math(src) if self.table.is_none() => self.emit_math(src),
                Piece::Math(src) => self.inline_math(src, src),
                Piece::Inline(src, raw) => self.inline_math(src, raw),
            }
        }
        self.formulas = formulas;
    }

    /// A formula in a line of text: typeset, or as it was written.
    fn inline_math(&mut self, src: &str, raw: &str) {
        match math::inline_tiles(src, self.width) {
            // Only the color: a bold or underlined tile means nothing.
            Some(tiles) => {
                let style = Style::new().fg(self.style().fg.unwrap_or(Color::Reset));
                self.text(&tiles, style);
            }
            // Too tall for the line: give it rows of its own.
            None if self.table.is_none() && math::tiles(src, self.width).is_some() => {
                self.emit_math(src);
            }
            None => self.text(raw, self.style().fg(code())),
        }
    }

    /// A formula on rows of its own: typeset and centered, or its source.
    fn emit_math(&mut self, src: &str) {
        self.flush();
        if self.marker.is_none() {
            self.gap();
        }
        let (first, rest) = self.prefixes();
        let avail = self.width.saturating_sub(wrap::width(&rest)).max(4);
        let rows: Vec<Vec<Span<'static>>> = match math::tiles(src, avail) {
            Some(rows) => {
                let pad = avail.saturating_sub(rows[0].width()) / 2;
                let style = Style::new().fg(self.style().fg.unwrap_or(Color::Reset));
                rows.into_iter()
                    .map(|row| vec![Span::raw(" ".repeat(pad)), Span::styled(row, style)])
                    .collect()
            }
            None => wrap(&[Span::styled(src.to_owned(), self.style().fg(code()))], avail),
        };
        for (i, row) in rows.into_iter().enumerate() {
            let mut line = if i == 0 { first.clone() } else { rest.clone() };
            line.extend(row);
            self.out.push(Line::from(line));
        }
    }

    /// One blank line before a top-level block (lists stay compact inside). Nested blocks
    /// (a quote's first paragraph) ask too, so it never doubles.
    fn gap(&mut self) {
        let blank = self.out.last().is_some_and(|l| l.width() == 0);
        if self.lists.is_empty() && !self.out.is_empty() && !blank {
            self.out.push(Line::default());
        }
    }

    fn event(&mut self, event: Event) {
        if let Some((_, code)) = &mut self.code {
            match event {
                Event::Text(t) => code.push_str(&self.formulas.restore(&t)),
                Event::End(TagEnd::CodeBlock) => self.end_code(),
                _ => {}
            }
            return;
        }
        match event {
            Event::Start(tag) => self.start(tag),
            Event::End(tag) => self.end(tag),
            Event::Text(t) => self.prose(&t),
            Event::Code(t) => {
                let t = self.formulas.restore(&t).into_owned();
                self.text(&t, self.style().fg(code()));
            }
            // Nothing to separate right after a formula, and a lone space would be a blank row.
            Event::SoftBreak if self.spans.is_empty() && self.table.is_none() => {}
            Event::SoftBreak => self.text(" ", self.style()),
            Event::HardBreak => self.text("\n", self.style()),
            Event::Rule => {
                self.flush();
                self.gap();
                let w = self.width.saturating_sub(self.quote * 2);
                self.out.push(Line::styled("─".repeat(w), rule()));
            }
            Event::TaskListMarker(done) => {
                self.text(if done { "☑ " } else { "☐ " }, self.style().fg(muted()))
            }
            Event::Html(t) | Event::InlineHtml(t) => self.text(&t, self.style()),
            Event::InlineMath(t) | Event::DisplayMath(t) => self.text(&t, self.style().fg(code())),
            Event::FootnoteReference(t) => self.text(&format!("[{t}]"), self.style()),
        }
    }

    fn start(&mut self, tag: Tag) {
        match tag {
            Tag::Paragraph => {
                if self.marker.is_none() && self.spans.is_empty() {
                    self.gap();
                }
            }
            Tag::Heading { level, .. } => {
                self.flush();
                self.gap();
                self.push_style(|s| match level {
                    HeadingLevel::H1 => s.add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
                    _ => s.add_modifier(Modifier::BOLD),
                });
            }
            Tag::BlockQuote(_) => {
                self.flush();
                if self.quote == 0 {
                    self.gap();
                }
                self.quote += 1;
                self.push_style(|s| s.fg(muted()).add_modifier(Modifier::ITALIC));
            }
            Tag::CodeBlock(kind) => {
                self.flush();
                self.gap();
                let lang = match kind {
                    CodeBlockKind::Fenced(l) => l.to_string(),
                    CodeBlockKind::Indented => String::new(),
                };
                self.code = Some((lang, String::new()));
            }
            Tag::List(start) => {
                self.flush();
                if self.lists.is_empty() {
                    self.gap();
                }
                self.lists.push(start);
            }
            Tag::Item => {
                self.flush();
                let marker = match self.lists.last_mut() {
                    Some(Some(n)) => {
                        *n += 1;
                        format!("{}. ", *n - 1)
                    }
                    _ => "• ".into(),
                };
                self.marker = Some(marker);
            }
            Tag::Emphasis => self.push_style(|s| s.add_modifier(Modifier::ITALIC)),
            Tag::Strong => self.push_style(|s| s.add_modifier(Modifier::BOLD)),
            Tag::Strikethrough => self.push_style(|s| s.add_modifier(Modifier::CROSSED_OUT)),
            Tag::Link { dest_url, .. } => {
                let start = match &self.table {
                    Some(t) => t.cell.len(),
                    None => self.spans.len(),
                };
                self.link = Some((dest_url.to_string(), start));
                self.push_style(|s| s.fg(link()).add_modifier(Modifier::UNDERLINED));
            }
            Tag::Image { dest_url, .. } => {
                self.image = Some((dest_url.to_string(), String::new()));
                self.styles.push(self.style());
            }
            Tag::Table(aligns) => {
                self.flush();
                self.gap();
                self.table = Some(Table {
                    aligns,
                    ..Table::default()
                });
            }
            Tag::TableHead | Tag::TableRow => {
                if let Some(t) = &mut self.table {
                    t.rows.push(Vec::new());
                }
            }
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph | TagEnd::Item => self.flush(),
            TagEnd::Heading(_) => {
                self.flush();
                self.styles.pop();
            }
            TagEnd::BlockQuote(_) => {
                self.flush();
                self.quote -= 1;
                self.styles.pop();
            }
            TagEnd::List(_) => {
                self.flush();
                self.lists.pop();
            }
            TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough => {
                self.styles.pop();
            }
            TagEnd::Image => {
                self.styles.pop();
                if let Some((dest_url, alt)) = self.image.take() {
                    self.emit_image(&dest_url, alt.trim());
                }
            }
            TagEnd::Link => {
                self.styles.pop();
                if let Some((url, start)) = self.link.take() {
                    let slice = match &self.table {
                        Some(t) => &t.cell[start.min(t.cell.len())..],
                        None => &self.spans[start.min(self.spans.len())..],
                    };
                    let shown: String = slice.iter().map(|s| s.content.as_ref()).collect();
                    let key: String = shown.chars().filter(|c| !c.is_whitespace()).collect();
                    if self.table.is_none() && !url.is_empty() && !key.is_empty() {
                        self.pending_links.push((key, url.clone()));
                    }
                    let bare = url.trim_start_matches("mailto:");
                    if !url.is_empty() && shown != url && shown != bare {
                        self.text(&format!(" ({url})"), Style::new().fg(dim()));
                    }
                }
            }
            TagEnd::TableCell => {
                if let Some(t) = &mut self.table {
                    let cell = std::mem::take(&mut t.cell);
                    if let Some(row) = t.rows.last_mut() {
                        row.push(cell);
                    }
                }
            }
            TagEnd::TableHead => {
                if let Some(t) = &mut self.table {
                    t.head_rows = t.rows.len();
                }
            }
            TagEnd::Table => {
                if let Some(t) = self.table.take() {
                    self.emit_table(t);
                }
            }
            _ => {}
        }
    }

    /// Prefix for a block's rows: quote bars and list indentation, with the item marker on
    /// the first row.
    fn prefixes(&mut self) -> (Vec<Span<'static>>, Vec<Span<'static>>) {
        let mut base = Vec::new();
        for _ in 0..self.quote {
            base.push(Span::styled("│ ", rule()));
        }
        let nest = self.lists.len().saturating_sub(1);
        if nest > 0 {
            base.push(Span::raw("  ".repeat(nest)));
        }
        let mut first = base.clone();
        let mut rest = base;
        if !self.lists.is_empty() {
            let marker = self.marker.take();
            let w = marker.as_ref().map_or(2, |m| m.width());
            match marker {
                Some(m) => first.push(Span::styled(m, muted())),
                None => first.push(Span::raw(" ".repeat(w))),
            }
            rest.push(Span::raw(" ".repeat(w)));
        }
        (first, rest)
    }

    fn emit_image(&mut self, dest_url: &str, alt: &str) {
        let raw_path = dest_url.strip_prefix("file://").unwrap_or(dest_url);
        let path = Path::new(raw_path);
        let local_image = self.table.is_none()
            && self.gallery.is_some()
            && path.is_file()
            && chicken_core::broker::image_mime_for_path(path).is_some();
        if local_image && let Some(gallery) = self.gallery {
            self.flush();
            self.gap();
            let label = if !alt.is_empty() {
                alt.to_owned()
            } else {
                path.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| raw_path.to_owned())
            };
            let is_expanded = self
                .expanded_images
                .is_some_and(|set| set.contains(path));
            let block_start = self.out.len();
            let caption = Line::from(wrap::truncate(
                vec![
                    Span::styled(label.clone(), Style::new().fg(muted())),
                    Span::styled(
                        if is_expanded {
                            " · click to shrink"
                        } else {
                            " · click to expand"
                        },
                        Style::new().fg(dim()),
                    ),
                ],
                self.width,
            ));
            self.out.push(caption);
            let avail_cols = self.width.saturating_sub(4) as u16;
            let row_start = self.out.len() + 1;
            let (frame, img_box) = inline_frame(
                path,
                label,
                None,
                gallery,
                is_expanded,
                self.screen_height,
                avail_cols,
                MD_THUMB_COLS,
                MD_THUMB_ROWS,
                0,
                block_start,
                row_start,
            );
            self.out.extend(frame);
            if let Some(img) = img_box {
                self.images.push(img);
            }
            return;
        }
        let fallback = if alt.is_empty() {
            format!("[image: {dest_url}]")
        } else {
            format!("[image: {alt} ({dest_url})]")
        };
        self.text(&fallback, self.style().fg(muted()));
    }

    /// Emit the pending inline spans as wrapped rows.
    fn flush(&mut self) {
        if self.spans.is_empty() {
            self.pending_links.clear();
            return;
        }
        let spans = std::mem::take(&mut self.spans);
        let pending = std::mem::take(&mut self.pending_links);
        let (first, rest) = self.prefixes();
        let avail = self.width.saturating_sub(wrap::width(&first)).max(4);
        let mut link_idx = 0usize;
        let mut matched_chars = 0usize;
        for (i, row) in wrap(&spans, avail).into_iter().enumerate() {
            let mut line = if i == 0 { first.clone() } else { rest.clone() };
            let prefix_w = wrap::width(&line);
            let row_idx = self.out.len();
            if !pending.is_empty() {
                let mut col = prefix_w;
                for sp in &row {
                    let text = sp.content.as_ref();
                    let w = text.width();
                    if link_idx < pending.len()
                        && sp.style.add_modifier.contains(Modifier::UNDERLINED)
                    {
                        let non_ws: usize = text.chars().filter(|c| !c.is_whitespace()).count();
                        if non_ws > 0 {
                            let url = pending[link_idx].1.clone();
                            // Merge contiguous underlined segments on the same row for the same URL.
                            if let Some(prev) = self.links.last_mut()
                                && prev.row == row_idx
                                && prev.url == url
                                && prev.col + prev.text.width() == col
                                && prev.fg == sp.style.fg
                            {
                                prev.text.push_str(text);
                            } else {
                                self.links.push(MdLink {
                                    row: row_idx,
                                    col,
                                    text: text.to_owned(),
                                    url,
                                    fg: sp.style.fg,
                                });
                            }
                            matched_chars += non_ws;
                            if matched_chars >= pending[link_idx].0.chars().count() {
                                link_idx += 1;
                                matched_chars = 0;
                            }
                        }
                    }
                    col += w;
                }
            }
            line.extend(row);
            self.out.push(Line::from(line));
        }
    }

    fn end_code(&mut self) {
        let Some((lang, code)) = self.code.take() else {
            return;
        };
        let (first, rest) = self.prefixes();
        if lang.split_whitespace().next().is_some_and(|l| l.eq_ignore_ascii_case("mermaid")) {
            let avail = self.width.saturating_sub(wrap::width(&rest));
            if let Some(rows) = mermaid::draw(&code, avail, self.open_code) {
                for (i, row) in rows.iter().enumerate() {
                    let mut out = if i == 0 { first.clone() } else { rest.clone() };
                    out.extend(mermaid::inks(row).into_iter().map(|(ink, text)| match ink {
                        Ink::Label => Span::raw(text),
                        Ink::Line => Span::styled(text, muted()),
                        Ink::Mark => Span::styled(text, Style::new().fg(accent())),
                    }));
                    self.out.push(Line::from(out));
                }
                return;
            }
        }
        let rail = Span::styled("▏ ", rule());
        let avail = self
            .width
            .saturating_sub(wrap::width(&rest) + 2)
            .max(4);
        let mut emitted_any = false;
        let lines: Vec<Vec<Span<'static>>> = match highlight::highlight(&lang, &code) {
            Some(lines) => lines
                .into_iter()
                .map(|l| l.into_iter().map(|(s, t)| Span::styled(t, s)).collect())
                .collect(),
            None => code
                .lines()
                .map(|l| vec![Span::styled(l.to_owned(), Style::new().fg(super::theme::code()))])
                .collect(),
        };
        for line in lines {
            // Code keeps its indentation and is cut into rows rather than word-wrapped.
            for row in chop(line, avail) {
                let mut out = if !emitted_any {
                    emitted_any = true;
                    first.clone()
                } else {
                    rest.clone()
                };
                out.push(rail.clone());
                out.extend(row);
                self.out.push(Line::from(out));
            }
        }
    }

    fn emit_table(&mut self, t: Table) {
        let (first, rest) = self.prefixes();
        let ncols = t.rows.iter().map(Vec::len).max().unwrap_or(0);
        if ncols == 0 {
            return;
        }
        let avail = self.width.saturating_sub(wrap::width(&rest));
        let chrome = ncols * 3 + 1;
        let mut widths: Vec<usize> = (0..ncols)
            .map(|c| {
                t.rows
                    .iter()
                    .filter_map(|r| r.get(c))
                    .map(|cell| wrap::width(cell))
                    .max()
                    .unwrap_or(0)
                    .max(1)
            })
            .collect();
        // Shrink the widest column until the table fits; fall back to pipes if it can't.
        while widths.iter().sum::<usize>() + chrome > avail {
            let (i, &w) = widths
                .iter()
                .enumerate()
                .max_by_key(|&(_, w)| *w)
                .expect("ncols > 0");
            if w <= 3 {
                let mut first_row = true;
                for row in &t.rows {
                    let cells: Vec<String> = row
                        .iter()
                        .map(|c| c.iter().map(|s| s.content.as_ref()).collect())
                        .collect();
                    let raw = Span::raw(format!("| {} |", cells.join(" | ")));
                    for wrapped in wrap(&[raw], avail.max(4)) {
                        let mut spans = if first_row {
                            first_row = false;
                            first.clone()
                        } else {
                            rest.clone()
                        };
                        spans.extend(wrapped);
                        self.out.push(Line::from(spans));
                    }
                }
                return;
            }
            widths[i] = w - 1;
        }
        let border = |l: &str, m: &str, r: &str, style: Color| {
            let mut s = String::from(l);
            for (i, w) in widths.iter().enumerate() {
                s.push_str(&"─".repeat(w + 2));
                s.push_str(if i + 1 == ncols { r } else { m });
            }
            Span::styled(s, style)
        };
        let laid: Vec<Vec<Vec<Vec<Span<'static>>>>> = t
            .rows
            .iter()
            .enumerate()
            .map(|(r, row)| {
                let head = r < t.head_rows;
                (0..ncols)
                    .map(|c| {
                        let mut cell = row.get(c).cloned().unwrap_or_default();
                        if head {
                            for s in &mut cell {
                                s.style = s.style.add_modifier(Modifier::BOLD);
                            }
                        }
                        wrap(&cell, widths[c])
                    })
                    .collect()
            })
            .collect();
        let height = |cells: &Vec<Vec<Vec<Span<'static>>>>| cells.iter().map(Vec::len).max().unwrap_or(1);
        // When any body row wraps, thin rules between body rows show where each one ends.
        let ruled = laid.iter().skip(t.head_rows).any(|cells| height(cells) > 1);
        let mut lines: Vec<Vec<Span<'static>>> = vec![vec![border("┌", "┬", "┐", rule())]];
        for (r, cells) in laid.iter().enumerate() {
            if r > 0 && r == t.head_rows {
                lines.push(vec![border("├", "┼", "┤", rule())]);
            } else if ruled && r > t.head_rows {
                lines.push(vec![border("├", "┼", "┤", row_rule())]);
            }
            let height = height(cells);
            for k in 0..height {
                let mut line = vec![Span::styled("│", rule())];
                for (c, cell) in cells.iter().enumerate() {
                    let content = cell.get(k).cloned().unwrap_or_default();
                    let pad = widths[c].saturating_sub(wrap::width(&content));
                    let (l, r) = match t.aligns.get(c) {
                        Some(Alignment::Right) => (pad, 0),
                        Some(Alignment::Center) => (pad / 2, pad - pad / 2),
                        _ => (0, pad),
                    };
                    line.push(Span::raw(" ".repeat(l + 1)));
                    line.extend(content);
                    line.push(Span::raw(" ".repeat(r + 1)));
                    line.push(Span::styled("│", rule()));
                }
                lines.push(line);
            }
        }
        lines.push(vec![border("└", "┴", "┘", rule())]);
        for (i, line) in lines.into_iter().enumerate() {
            let mut spans = if i == 0 { first.clone() } else { rest.clone() };
            spans.extend(line);
            self.out.push(Line::from(spans));
        }
    }
}

/// Cut a line into rows of `width` columns by grapheme.
fn chop(line: Vec<Span<'static>>, width: usize) -> Vec<Vec<Span<'static>>> {
    let mut rows = vec![Vec::new()];
    let mut cols = 0;
    for span in line {
        // Most highlighted tokens already fit. Keep the original String instead
        // of allocating and copying it one grapheme at a time.
        if cols + span.content.len() <= width && span.content.is_ascii()
            && !span.content.bytes().any(|b| b.is_ascii_control())
        {
            cols += span.content.len();
            rows.last_mut().expect("row").push(span);
            continue;
        }
        let mut text = String::new();
        for g in span.content.graphemes(true) {
            let chunk = if g == "\t" { "    " } else { g };
            let w = chunk.width();
            if cols + w > width && cols > 0 {
                rows.last_mut()
                    .expect("row")
                    .push(Span::styled(std::mem::take(&mut text), span.style));
                rows.push(Vec::new());
                cols = 0;
            }
            text.push_str(chunk);
            cols += w;
        }
        rows.last_mut()
            .expect("row")
            .push(Span::styled(text, span.style));
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(lines: &[Line]) -> Vec<String> {
        lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    #[test]
    fn inline_styles_drop_their_markers() {
        let lines = render("**Overall: strong.** Use `cargo test` and *care*.", 80);
        assert_eq!(plain(&lines), ["Overall: strong. Use cargo test and care."]);
        assert!(lines[0].spans[0].style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(lines[0].spans[2].style.fg, Some(code()));
    }

    #[test]
    fn blocks_get_one_blank_line() {
        let text = "# Title\n\nPara one.\n\n- a\n- b\n  1. nested\n\n> quoted\n\n---\nend";
        let rule = "─".repeat(40);
        assert_eq!(
            plain(&render(text, 40)),
            [
                "Title",
                "",
                "Para one.",
                "",
                "• a",
                "• b",
                "  1. nested",
                "",
                "│ quoted",
                "",
                rule.as_str(),
                "",
                "end"
            ]
        );
    }

    #[test]
    fn fences_render_as_code_not_inline_backticks() {
        let lines = render(
            "Run:\n\n```sh\ncargo run -p chicken-cli -- --demo\n  indented\n```\nok",
            80,
        );
        assert_eq!(
            plain(&lines),
            [
                "Run:",
                "",
                "▏ cargo run -p chicken-cli -- --demo",
                "▏   indented",
                "",
                "ok"
            ]
        );
    }

    #[test]
    fn tables_are_boxed_aligned_and_fit() {
        let text = "| Written | read() |\n|---|---:|\n| `a` | `a` |\n| long cell | b |\n";
        assert_eq!(
            plain(&render(text, 80)),
            [
                "┌───────────┬────────┐",
                "│ Written   │ read() │",
                "├───────────┼────────┤",
                "│ a         │      a │",
                "│ long cell │      b │",
                "└───────────┴────────┘",
            ]
        );
        // Narrow: cells wrap inside their columns.
        let narrow = render("| a | b |\n|---|---|\n| one two three | x |\n", 16);
        assert!(narrow.iter().all(|l| l.width() <= 16));
        assert!(plain(&narrow).iter().any(|l| l.contains("three")));
    }

    #[test]
    fn nothing_overflows_the_full_width() {
        let text = "Long link https://example.com/a/very/long/path/that/keeps/going/and/going/past/the/edge/of/the/terminal?query=1 and 中文字符测试中文字符测试中文字符测试中文字符测试中文字符测试中文字符测试 done.\n\n| name | description | notes |\n|---|---|---|\n| alpha | a long description that will need to wrap inside its column | 中文中文中文中文中文 |\n| beta | short | https://example.com/another/long/url/in/a/cell |\n\n```\nfn main() { println!(\"a very long line of code that goes on and on past the right edge of the screen\"); }\n```\n";
        // The transcript gives prose the full width minus the two-column `● ` marker.
        for width in [78, 98] {
            let lines = render(text, width);
            for l in &lines {
                assert!(l.width() <= width, "{width}: {:?}", plain(std::slice::from_ref(l)));
            }
        }
    }

    #[test]
    fn wrapped_body_rows_get_rules_between_them() {
        // One-line rows: no rules between body rows.
        let flat = plain(&render("| a | b |\n|---|---|\n| 1 | 2 |\n| 3 | 4 |\n", 40));
        assert_eq!(flat.iter().filter(|l| l.starts_with('├')).count(), 1);
        // A row wraps: every body row is separated.
        let text = "| a | b |\n|---|---|\n| one two three four | x |\n| y | z |\n| p | q |\n";
        let lines = render(text, 18);
        let rows = plain(&lines);
        assert!(lines.iter().all(|l| l.width() <= 18), "{rows:#?}");
        assert_eq!(rows.iter().filter(|l| l.starts_with('├')).count(), 3, "{rows:#?}");
        // The body rules are dimmer than the header's.
        let rules: Vec<_> = lines
            .iter()
            .filter(|l| l.spans.iter().any(|s| s.content.starts_with('├')))
            .map(|l| l.spans.iter().find(|s| s.content.starts_with('├')).unwrap().style.fg)
            .collect();
        assert_eq!(rules[0], Some(rule()));
        assert!(rules[1..].iter().all(|c| *c == Some(row_rule())));
    }

    #[test]
    fn display_math_gets_its_own_rows() {
        // Without a terminal that draws it, the source survives Markdown intact.
        let text = "Given\n\\[\na_1 * b_1\n- c\n\\]\nwhere *a* is.\n\n- item\n  $$x_1$$\n\n`\\[x\\]`";
        assert_eq!(
            plain(&render(text, 80)),
            ["Given", "", "a_1 * b_1 - c", "where a is.", "", "• item", "  x_1", "", "\\[x\\]"]
        );
        assert_eq!(close_open_spans("So:\n\n\\[ \\frac{a"), "So:\n\n\\[\\frac{a\\]");
        // Inline math keeps its delimiters, and its `*`, `_` and `|`.
        assert_eq!(plain(&render("If $a_1*b_1*c$ or \\(d\\), $5.", 80)), ["If $a_1*b_1*c$ or \\(d\\), $5."]);
        assert!(plain(&render("|a|\n|-|\n|$|x|$|", 80)).iter().any(|l| l.contains("$|x|$")));
    }

    #[test]
    fn links_show_their_target() {
        let lines = render("See [the docs](https://x.dev/d) or <https://y.dev>.", 80);
        assert_eq!(
            plain(&lines),
            ["See the docs (https://x.dev/d) or https://y.dev."]
        );
    }

    #[test]
    fn closes_trailing_open_bold_and_code_spans_for_live_streaming() {
        assert_eq!(close_open_spans("plain text"), "plain text");
        assert_eq!(close_open_spans("see **bold text"), "see **bold text**");
        assert_eq!(close_open_spans("run `cargo test"), "run `cargo test`");
        assert_eq!(
            close_open_spans("```rust\nlet x = `raw"),
            "```rust\nlet x = `raw"
        );
        // Once closed, raw markers disappear completely when rendered.
        let rendered = plain(&render(&close_open_spans("see **bold text"), 80));
        assert_eq!(rendered, ["see bold text"]);
    }

    #[test]
    fn mermaid_draws_and_falls_back_to_its_source() {
        let text = |md: &str| {
            render(md, 60).iter().map(|l| l.to_string()).collect::<Vec<_>>().join("\n")
        };
        let done = text("See:\n\n```mermaid\nflowchart LR\n  A[One] --> B[Two]\n```\n\nDone.");
        assert!(done.contains("│ One ├") && done.contains("Done.") && !done.contains("flowchart"), "{done}");
        // Still streaming: what is there so far.
        let open = text("```mermaid\nflowchart LR\n  A[One] --> B[Two]\n  B --> C[Thr");
        assert!(open.contains("│ Two │") && !open.contains("flowchart"), "{open}");
        let broken = text("```mermaid\nflowchart LR\n  A[One --> B{\n```");
        assert!(broken.contains("flowchart LR"), "{broken}");
    }
}
