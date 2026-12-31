//! The scrollable timeline of one session: the main thread, a subagent or a continued thread.
//! Each item is laid out once per revision, width and detail setting; a frame only lays out
//! items that changed and draws the rows on screen.
use super::blocks::{self, Laid};
use super::theme::{accent, blend, dim, ink, muted};
use super::{Canvas, Component, Cx, Link, Placement, live};
use crate::images::Graphics;
use crate::mascot::{self, Breed, Pose};
use chicken_view::activity::{StepKind, command_line};
use chicken_view::tuning::{BANNER_MARGIN, INK_FADE, TRANSCRIPT_MARGIN};
use chicken_view::Block;
use ratatui::layout::Rect;
use ratatui::buffer::Buffer;
use ratatui::style::{Color, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Instant;

/// Base Kitty image ID for inline transcript thumbnails (offset by item index).
const INLINE_IMAGE_BASE: u32 = 0xC500;

/// Most blank rows held at the bottom after a live block folds up.
const MAX_HELD_ROWS: usize = 14;

/// Warm just-committed prose from dim to full ink. `rows` are its screen rows, top to bottom;
/// characters are counted back from the end, so Markdown markers that vanished in rendering
/// only make the fade reach a letter or two further.
fn fade_in(buf: &mut Buffer, rows: &[Rect], cx: &Cx) {
    let mut fresh = cx.session.fresh().rev();
    let mut left = 0usize;
    let mut k = 1.0;
    for rect in rows.iter().rev() {
        for x in (rect.x + 2..rect.right()).rev() {
            let cell = &mut buf[(x, rect.y)];
            if cell.symbol().trim().is_empty() {
                continue;
            }
            while left == 0 {
                let Some(f) = fresh.next() else { return };
                let age = cx.now.saturating_duration_since(f.at);
                if age >= INK_FADE {
                    return;
                }
                left = f.chars;
                k = age.as_secs_f64() / INK_FADE.as_secs_f64();
            }
            left -= 1;
            if crate::math::Unrender::is_tile(cell.symbol()) {
                // Fading some cells of a formula would cut it into pieces.
                continue;
            }
            let full = if cell.fg == Color::Reset { ink() } else { cell.fg };
            cell.fg = blend(dim(), full, k);
        }
    }
}

struct Cached {
    rev: u64,
    /// Separate so inline image and Markdown coordinates stay relative to the answer.
    summary: Option<Line<'static>>,
    /// Gallery state for image items, so a finished decode re-lays them out.
    tag: u8,
    expanded: bool,
    streaming: bool,
    /// Generation of `expanded_images` when this item was laid out.
    img_gen: u64,
    laid: Laid,
}

impl Cached {
    fn height(&self) -> usize {
        self.laid.lines.len() + if self.summary.is_some() { 2 } else { 0 }
    }
}

pub struct TranscriptView {
    cache: Vec<Option<Cached>>,
    width: usize,
    details: bool,
    light: bool,
    /// Rows scrolled up from the bottom; 0 follows new output.
    pub scroll: usize,
    /// Rows last frame (blank ones held at the bottom included), so what's on screen stays
    /// put while things below it change height. `None` after a relayout.
    rows: Option<usize>,
    /// Items last frame; fewer means another thread took this view over.
    items: usize,
    /// The user just folded a stretch: close the space at once instead of holding it.
    folded: bool,
    /// How far up there was to scroll last frame.
    max_scroll: usize,
    /// The mascot header (main thread only), its workspace breed, and the intro animation step.
    pub banner: Option<String>,
    breed: Breed,
    pub pose: usize,
    epoch: Instant,
    /// (screen row, activity ID) of subagent lines drawn last frame, for clicks.
    hits: Vec<(u16, String)>,
    /// (screen row, job ID) of background job lines drawn last frame, for log peek clicks.
    /// Clickable background job rows: `(row, col_start, col_end, job_id)`.
    job_hits: Vec<(u16, u16, u16, String)>,
    /// (screen rect, label, path, is_inline_frame) of images drawn last frame.
    image_hits: Vec<(Rect, String, PathBuf, bool)>,
    /// Screen rows of the live frontier and settled focus summaries (click to toggle details).
    expand_rows: Vec<u16>,
    /// Clickable link hitboxes `(row, col_start, col_end, target)` drawn last frame.
    link_hits: Vec<(u16, u16, u16, crate::links::OpenTarget)>,
    /// Inline transcript images currently expanded in-place (click to toggle, Claude Code style).
    expanded_images: HashSet<PathBuf>,
    /// Incremented whenever `expanded_images` changes so image blocks re-layout.
    img_gen: u64,
    /// `(screen_rect, top_virtual_row)` rendered last frame, for `DECSTBM` scroll-region diffs.
    pub last_viewport: Option<(Rect, usize)>,
}

impl TranscriptView {
    pub fn new(banner: Option<String>) -> Self {
        let breed = Breed::for_workspace(banner.as_deref().unwrap_or("chicken"));
        Self {
            cache: Vec::new(),
            width: 0,
            details: false,
            light: super::theme::is_light(),
            scroll: 0,
            rows: None,
            items: 0,
            folded: false,
            max_scroll: 0,
            banner,
            breed,
            pose: mascot::CUES.len(),
            epoch: Instant::now(),
            hits: Vec::new(),
            job_hits: Vec::new(),
            image_hits: Vec::new(),
            expand_rows: Vec::new(),
            link_hits: Vec::new(),
            expanded_images: HashSet::new(),
            img_gen: 0,
            last_viewport: None,
        }
    }

    /// Toggle an inline transcript image frame expanded/collapsed in place.
    /// Returns `true` if an inline image frame was hit and toggled.
    pub fn toggle_image_at(&mut self, col: u16, row: u16) -> bool {
        let Some(path) = self
            .image_hits
            .iter()
            .find(|(r, _, _, inline)| {
                *inline && col >= r.x && col < r.right() && row >= r.y && row < r.bottom()
            })
            .map(|(_, _, path, _)| path.clone())
        else {
            return false;
        };
        if !self.expanded_images.remove(&path) {
            self.expanded_images.insert(path);
        }
        self.img_gen = self.img_gen.wrapping_add(1);
        self.folded = true;
        true
    }

    /// A non-inline image row (e.g. a `read image.png view` step) at this screen position.
    pub fn image_at(&self, col: u16, row: u16) -> Option<(&str, &Path)> {
        self.image_hits
            .iter()
            .find(|(r, _, _, inline)| {
                !*inline && col >= r.x && col < r.right() && row >= r.y && row < r.bottom()
            })
            .map(|(_, label, path, _)| (label.as_str(), path.as_path()))
    }

    /// Whether `row` is a live frontier or settled focus summary line (click to toggle details).
    pub fn is_expand_row(&self, row: u16) -> bool {
        self.expand_rows.contains(&row)
    }

    /// Clickable hyperlink target at `(col, row)`, if any.
    pub fn link_at(&self, col: u16, row: u16) -> Option<&crate::links::OpenTarget> {
        self.link_hits
            .iter()
            .find(|(r, c0, c1, _)| *r == row && col >= *c0 && col < *c1)
            .map(|(_, _, _, target)| target)
    }

    /// The subagent whose line is on this screen row, if any.
    pub fn agent_at(&self, row: u16) -> Option<&str> {
        self.hits
            .iter()
            .find(|(y, _)| *y == row)
            .map(|(_, id)| id.as_str())
    }

    /// The background job whose rendered text covers `(col, row)`, if any.
    pub fn job_at(&self, col: u16, row: u16) -> Option<&str> {
        self.job_hits
            .iter()
            .find(|(y, c0, c1, _)| *y == row && col >= *c0 && col < *c1)
            .map(|(_, _, _, id)| id.as_str())
    }

    pub fn scroll_by(&mut self, rows: i32) -> bool {
        let before = self.scroll;
        self.scroll = self
            .scroll
            .saturating_add_signed(rows as isize)
            .min(self.max_scroll);
        self.scroll != before
    }

    /// Total rows to scroll over, given `real` rows of content. While a turn is running, a live
    /// stretch folding into its receipt would yank the page down several rows just as an answer
    /// starts, so the space it leaves is held as blank rows and the new prose grows into it.
    /// Once the turn settles (`running == false`), held blanks release so no phantom empty gap
    /// sits permanently above the composer.
    fn steady(&mut self, real: usize, items: usize, running: bool) -> usize {
        let prev = self.rows.filter(|_| items >= self.items);
        let folded = std::mem::take(&mut self.folded);
        let rows = match prev {
            Some(p) if !folded && running => real + p.saturating_sub(real).min(MAX_HELD_ROWS),
            _ => real,
        };
        // A scrolled reader keeps their place whichever way the height below them went.
        if self.scroll > 0
            && let Some(p) = prev
        {
            self.scroll = self.scroll.saturating_add_signed(rows as isize - p as isize);
        }
        self.rows = Some(rows);
        self.items = items;
        rows
    }

    /// Lay out stale items; returns the total row count including gaps.
    fn layout(&mut self, cx: &Cx) -> usize {
        let items = &cx.session.items;
        self.cache.resize_with(items.len(), || None);
        let mut total = 0;
        let mut prev_was_message = false;
        for (i, item) in items.iter().enumerate() {
            let tag = match &item.block {
                Block::Image(img) => cx.gallery.tag(&img.path),
                _ => 0,
            };
            let expanded = cx.details;
            let streaming = cx.session.is_running()
                && cx.session.prose_rev().is_some()
                && i + 1 == items.len()
                && matches!(item.block, Block::Assistant(..));
            let open = cx.session.open_stretch() == Some(i) || streaming;
            let rev = if cx.session.open_stretch() == Some(i) {
                cx.session.rev()
            } else {
                item.rev
            };
            let stale = self.cache[i].as_ref().is_none_or(|c| {
                c.rev != rev
                    || c.tag != tag
                    || c.expanded != expanded
                    || c.streaming != streaming
                    || c.laid.volatile
                    || (!c.laid.images.is_empty() && c.img_gen != self.img_gen)
                    || c.laid
                        .images
                        .iter()
                        .any(|img| cx.gallery.tag(&img.path) != img.tag)
            });
            if stale {
                let laid = blocks::layout(
                    &item.block,
                    open,
                    self.width,
                    expanded,
                    &self.expanded_images,
                    cx,
                );
                // The decode may have started (or finished) during layout.
                let tag = match &item.block {
                    Block::Image(img) => cx.gallery.tag(&img.path),
                    _ => 0,
                };
                let summary = if !cx.details
                    && matches!(item.block, Block::Assistant(_, chicken_view::Voice::Answer))
                {
                    super::stretch::focus_summary(&items[..i], self.width)
                } else {
                    None
                };
                self.cache[i] = Some(Cached {
                    rev,
                    summary,
                    tag,
                    expanded,
                    streaming,
                    img_gen: self.img_gen,
                    laid,
                });
            }
            let lines = self.cache[i].as_ref().map_or(0, Cached::height);
            if lines > 0 {
                let is_msg = matches!(item.block, Block::Message { .. });
                let compact_msg_run = !cx.details && is_msg && prev_was_message;
                total += lines + usize::from(item.gap && total > 0 && !compact_msg_run);
                prev_was_message = is_msg;
            }
        }
        total
    }

    /// A blank row, the mascot, and a blank row before the first block (the same one-row gap
    /// blocks keep between each other); just the name, then the gap, when there's no room.
    fn banner_rows(&self, area: Rect) -> usize {
        match &self.banner {
            Some(_)
                if self.width >= mascot::COLS + BANNER_MARGIN as usize
                    && area.height as usize > mascot::ROWS + 1 =>
            {
                mascot::ROWS + 2
            }
            Some(_) => 2,
            None => 0,
        }
    }

    /// Reactive launch-screen bird pose: intro animation first, then subtle reactions while the
    /// banner is still on screen (still when idle; respects reduced motion).
    fn banner_pose(&self, cx: &Cx) -> Pose {
        if self.pose < mascot::CUES.len() {
            return Pose::from_intro_step(self.pose);
        }
        if cx.reduced_motion {
            return Pose::Idle;
        }
        if cx.session.is_compacting() {
            return Pose::Nap;
        }
        if let Some(i) = cx.session.open_stretch()
            && let Some(item) = cx.session.items.get(i)
            && let Block::Stretch(st) = &item.block
        {
            if st.trouble() {
                return Pose::Alert;
            }
            let active_kind = st.current().map(chicken_view::stretch::Step::kind);
            if matches!(active_kind, Some(StepKind::Read | StepKind::Edit)) {
                let phase = (cx.now.saturating_duration_since(self.epoch).as_millis() / 420) % 4;
                if phase == 1 {
                    return Pose::Peck;
                }
            }
        }
        Pose::Idle
    }

    fn draw_banner(&self, row: usize, y: u16, area: Rect, canvas: &mut Canvas, cx: &Cx) {
        let Some(cwd) = &self.banner else { return };
        let x = area.x + TRANSCRIPT_MARGIN + BANNER_MARGIN;
        if self.banner_rows(area) == 2 {
            if row > 0 {
                return;
            }
            Line::from(vec![
                Span::styled("chicken", accent()).bold(),
                Span::styled(concat!(" v", env!("CARGO_PKG_VERSION")), dim()),
            ])
            .render(
                Rect::new(x, y, area.width.saturating_sub(x - area.x), 1),
                canvas.buf,
            );
            return;
        }
        if row == 0 || row > mascot::ROWS {
            return;
        }
        let line = row - 1;
        let pose = self.banner_pose(cx);
        mascot::draw_row(canvas.buf, x, y, line, pose, self.breed);
        let text_x = x + mascot::COLS as u16 + 2;
        let right_edge = area.right().saturating_sub(BANNER_MARGIN);
        let avail = right_edge.saturating_sub(text_x) as usize;
        if avail < 12 {
            return;
        }
        let (left, right) = match line {
            1 => (
                Line::from(vec![
                    Span::styled("chicken", ink()).bold(),
                    Span::styled(concat!(" v", env!("CARGO_PKG_VERSION")), dim()),
                ]),
                Some(Line::from(Span::styled(
                    format!("{} · {}", cx.model.display_name, cx.settings.effort.as_wire()),
                    muted(),
                ))),
            ),
            3 => (
                Line::from(super::wrap::truncate(
                    vec![Span::styled(
                        "“Treat the models like free-range chickens.”",
                        ratatui::style::Style::new()
                            .fg(dim())
                            .add_modifier(ratatui::style::Modifier::ITALIC),
                    )],
                    avail,
                )),
                Some(Line::from(Span::styled(cwd.clone(), dim()))),
            ),
            _ => return,
        };
        let left_end = text_x.saturating_add(left.width() as u16);
        left.render(Rect::new(text_x, y, avail as u16, 1), canvas.buf);
        if let Some(right) = right {
            let rw = right.width() as u16;
            if right_edge >= left_end.saturating_add(4 + rw) {
                right.render(Rect::new(right_edge - rw, y, rw, 1), canvas.buf);
            }
        }
    }
}

impl Component for TranscriptView {
    fn render(&mut self, area: Rect, canvas: &mut Canvas, cx: &Cx) {
        let width = area.width.saturating_sub(2 * TRANSCRIPT_MARGIN) as usize;
        let light = super::theme::is_light();
        if width != self.width || cx.details != self.details || light != self.light {
            self.width = width;
            self.details = cx.details;
            self.light = light;
            self.cache.clear();
            self.rows = None;
        }
        let total = self.layout(cx);
        self.hits.clear();
        self.job_hits.clear();
        self.image_hits.clear();
        self.expand_rows.clear();
        self.link_hits.clear();
        let height = area.height as usize;
        let banner = self.banner_rows(area);
        // Keep the living frontier pinned at the very bottom for the entire turn (never jumping
        // to the top of a stretch when tool calls start).
        let open_stretch = cx.session.open_stretch().and_then(|i| {
            match &cx.session.items.get(i)?.block {
                Block::Stretch(s) => Some(s),
                _ => None,
            }
        });
        let inline_turn = cx.session.turn.as_ref();
        let frontier_lines = if inline_turn.is_some() {
            live::frontier(
                cx.session,
                open_stretch,
                &cx.model.display_name,
                cx.details,
                width,
                cx.now,
                cx.reduced_motion,
            )
        } else {
            Vec::new()
        };
        let waiting_job = if inline_turn.is_none() {
            cx.session.jobs.first()
        } else {
            None
        };
        let inline_body = frontier_lines.len().max(usize::from(waiting_job.is_some()));
        let inline_gap = usize::from(inline_body > 0 && total > 0);
        let inline_rows = inline_gap + inline_body;
        let content_rows = total + banner + inline_rows;
        let bottom_pad = usize::from(content_rows > 0);
        let rows = self.steady(
            content_rows + bottom_pad,
            cx.session.items.len(),
            cx.session.is_running(),
        );
        self.max_scroll = rows.saturating_sub(height);
        self.scroll = self.scroll.min(self.max_scroll);
        let top = rows.saturating_sub(height + self.scroll);
        self.last_viewport = Some((area, top));
        // Walk the virtual rows from the top of the screen.
        let mut v = 0usize;
        let mut y = area.y;
        let bottom = area.y + area.height;
        let put = |v: &mut usize, y: &mut u16| -> Option<u16> {
            let here = *v;
            *v += 1;
            (here >= top && *y < bottom).then(|| {
                *y += 1;
                *y - 1
            })
        };
        for row in 0..banner {
            if let Some(sy) = put(&mut v, &mut y) {
                self.draw_banner(row, sy, area, canvas, cx);
            }
        }
        // Only the last prose block can still be streaming, and only a turn redraws often enough
        // to finish a fade.
        let fading = (!cx.reduced_motion && cx.session.turn.is_some())
            .then(|| cx.session.items.len().checked_sub(1))
            .flatten();
        let mut any_visible_before = false;
        let mut prev_was_message = false;
        for (i, item) in cx.session.items.iter().enumerate() {
            if y >= bottom {
                break;
            }
            let Some(cached) = &self.cache[i] else { continue };
            if cached.height() == 0 {
                continue;
            }
            let is_msg = matches!(item.block, Block::Message { .. });
            let compact_msg_run = !cx.details && is_msg && prev_was_message;
            let has_gap = item.gap && any_visible_before && !compact_msg_run;
            any_visible_before = true;
            prev_was_message = is_msg;
            let n = cached.height() + usize::from(has_gap);
            // Skip whole items above the screen.
            if v + n <= top {
                v += n;
                continue;
            }
            if has_gap {
                put(&mut v, &mut y);
            }
            if let Some(summary) = &cached.summary {
                if let Some(sy) = put(&mut v, &mut y) {
                    self.expand_rows.push(sy);
                    summary.render(
                        Rect::new(area.x + TRANSCRIPT_MARGIN, sy, width as u16, 1),
                        canvas.buf,
                    );
                }
                put(&mut v, &mut y);
            }
            let mut prose_rows: Vec<Rect> = Vec::new();
            let mut end_shown = false;
            // Where each image starts to show, and how many of its rows are above that.
            let mut img_top: Vec<Option<(u16, u16)>> = vec![None; cached.laid.images.len()];
            let mut img_vis: Vec<u16> = vec![0; cached.laid.images.len()];
            let mut hit_top: Vec<Option<u16>> = vec![None; cached.laid.images.len()];
            let mut hit_bot: Vec<Option<u16>> = vec![None; cached.laid.images.len()];
            for (li, line) in cached.laid.lines.iter().enumerate() {
                let Some(sy) = put(&mut v, &mut y) else { continue };
                if let Some((_, id)) = cached.laid.agents.iter().find(|(r, _)| *r == li) {
                    self.hits.push((sy, id.clone()));
                }
                if let Some((_, id)) = cached.laid.jobs.iter().find(|(r, _)| *r == li) {
                    let x0 = area.x + TRANSCRIPT_MARGIN;
                    let w = (line.width() as u16).min(width as u16);
                    if w > 0 {
                        self.job_hits.push((sy, x0, x0 + w, id.clone()));
                    }
                }
                if let Some((_, label, path)) =
                    cached.laid.image_rows.iter().find(|(r, _, _)| *r == li)
                {
                    self.image_hits.push((
                        Rect::new(area.x + TRANSCRIPT_MARGIN, sy, width as u16, 1),
                        label.clone(),
                        path.clone(),
                        false,
                    ));
                }
                for (k, img_box) in cached.laid.images.iter().enumerate() {
                    if li >= img_box.row_start && li < img_box.row_start + img_box.rows as usize {
                        img_top[k].get_or_insert((sy, (li - img_box.row_start) as u16));
                        img_vis[k] += 1;
                    }
                    if li >= img_box.block_start && li < img_box.block_start + img_box.block_rows {
                        if hit_top[k].is_none() {
                            hit_top[k] = Some(sy);
                        }
                        hit_bot[k] = Some(sy);
                    }
                }
                if line.style.bg.is_some() {
                    canvas
                        .buf
                        .set_style(Rect::new(area.x, sy, area.width, 1), line.style);
                }
                let rect = Rect::new(area.x + TRANSCRIPT_MARGIN, sy, width as u16, 1);
                line.render(rect, canvas.buf);
                if fading == Some(i) && matches!(item.block, Block::Assistant(..)) {
                    prose_rows.push(rect);
                    end_shown = li + 1 == cached.laid.lines.len();
                }
                for lnk in &cached.laid.links {
                    let link_w = unicode_width::UnicodeWidthStr::width(lnk.text.as_str());
                    if lnk.row == li && lnk.col + link_w <= width {
                        let x0 = area.x + TRANSCRIPT_MARGIN + lnk.col as u16;
                        let x1 = x0 + link_w as u16;
                        self.link_hits.push((sy, x0, x1, lnk.target.clone()));
                        canvas.links.push(Link {
                            x: x0,
                            y: sy,
                            text: lnk.text.clone(),
                            url: lnk.osc_url.clone(),
                            fg: lnk.fg,
                            underlined: lnk.underlined,
                        });
                    }
                }
            }
            // New words land at the end of the block; with that scrolled away, nothing fades.
            if end_shown {
                fade_in(canvas.buf, &prose_rows, cx);
            }
            for (k, img_box) in cached.laid.images.iter().enumerate() {
                // Record clickable hit box across the image frame & caption.
                if let (Some(top_y), Some(bot_y)) = (hit_top[k], hit_bot[k]) {
                    let x = area.x + TRANSCRIPT_MARGIN;
                    let w = (img_box.col_start + img_box.cols + 2).min(width as u16);
                    self.image_hits.push((
                        Rect::new(x, top_y, w, bot_y - top_y + 1),
                        img_box.label.clone(),
                        img_box.path.clone(),
                        true,
                    ));
                }
                // Place a crisp Retina image over the rows on screen. iTerm2 can't show part of
                // one, so there it has to fit.
                if cx.graphics != Graphics::Halfblocks
                    && img_box.ready
                    && let Some((sy, skip)) = img_top[k]
                    && (img_vis[k] == img_box.rows || cx.graphics == Graphics::Kitty)
                    && cx.gallery.thumb(&img_box.path).is_some()
                {
                    let x = area.x + TRANSCRIPT_MARGIN + img_box.col_start;
                    if x + img_box.cols <= area.right() && sy + img_vis[k] <= bottom {
                        canvas.placements.push(Placement {
                            id: INLINE_IMAGE_BASE + (i as u32) * 32 + k as u32,
                            path: img_box.path.clone(),
                            rect: Rect::new(x, sy, img_box.cols, img_vis[k]),
                            skip,
                            rows: img_box.rows,
                        });
                    }
                }
            }
        }
        if !frontier_lines.is_empty() {
            if inline_gap > 0 {
                put(&mut v, &mut y);
            }
            for line in frontier_lines {
                if let Some(sy) = put(&mut v, &mut y) {
                    self.expand_rows.push(sy);
                    line.render(
                        Rect::new(area.x + TRANSCRIPT_MARGIN, sy, width as u16, 1),
                        canvas.buf,
                    );
                }
            }
        } else if let Some(job) = waiting_job {
            if inline_gap > 0 {
                put(&mut v, &mut y);
            }
            if let Some(sy) = put(&mut v, &mut y) {
                let name = chicken_view::format::one_line(&command_line(&job.command), 40);
                let extra = cx.session.jobs.len().saturating_sub(1);
                let line = live::waiting_job(&name, job.since, extra, cx.now, cx.reduced_motion);
                let x0 = area.x + TRANSCRIPT_MARGIN;
                let w = (line.width() as u16).min(width as u16);
                if w > 0 {
                    self.job_hits.push((sy, x0, x0 + w, job.id.clone()));
                }
                line.render(Rect::new(x0, sy, width as u16, 1), canvas.buf);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_context(session: &chicken_view::Session, area: Rect, run: impl FnOnce(&mut Cx)) {
        crate::ui::with_test_cx(session, |cx| {
            cx.screen_height = area.height;
            run(cx);
        });
    }

    #[test]
    fn progress_stays_in_place_and_one_summary_precedes_the_answer() {
        use chicken_core::types::AgentEvent;
        use chicken_view::{Outcome, Step, Stretch};
        let now = Instant::now();
        let mut session = chicken_view::Session::new();
        session.push_user("Fix the bug", vec![]);
        session.begin_turn(now);
        for (phase, text) in [("commentary", "Checking files."), ("final_answer", "All fixed.")] {
            let mut st = Stretch::new();
            for name in ["read", if phase == "commentary" { "edit" } else { "bash" }] {
                let mut step = Step::new(None, name, now);
                if name == "bash" {
                    step.command = Some("cargo test".into());
                } else {
                    step.paths.push("src/main.rs".into());
                }
                if name == "edit" {
                    step.diffstat = Some((2, 1));
                }
                step.finish(Outcome::Ok, now);
                st.steps.push(step);
            }
            st.ended = Some(now);
            session.items.push(chicken_view::Item {
                block: Block::Stretch(st),
                gap: true,
                rev: 1,
            });
            session.apply_at(&AgentEvent::TextDone {
                phase: Some(phase.into()),
                full: text.into(),
            }, now);
        }
        session.end_turn(None);
        let area = Rect::new(0, 0, 80, 24);
        with_context(&session, area, |cx| {
            let mut view = TranscriptView::new(None);
            let summary = "Edited 1 file +2 −1, read 1 file, ran 1 shell command";
            for details in [false, true, false] {
                cx.details = details;
                let mut buf = Buffer::empty(area);
                view.render(area, &mut Canvas::new(&mut buf), cx);
                let text: String = buf.content.iter().map(|cell| cell.symbol()).collect();
                let progress = text.find("● Checking files.").unwrap();
                let answer = text.find("● All fixed.").unwrap();
                assert_eq!(text.contains("cargo test"), details);
                assert_eq!(text.matches(summary).count(), usize::from(!details));
                if !details {
                    assert!(text[progress..answer].contains(summary));
                }
            }
        });
    }

    #[test]
    fn scrolling_never_paints_over_the_last_letter_of_prose() {
        use chicken_core::types::HistoryItem;

        // With the bullet and indent, the last `t` in `context` lands in column 92.
        let message = HistoryItem::AssistantMessage {
            id: None,
            phase: Some("final_answer".into()),
            text: "Yes. The footer already tracks context but hides it until 75%. I’d put a quiet `18% context` on the left.".into(),
        };
        let mut session = chicken_view::Session::new();
        session.restore(&vec![message; 5]);
        let area = Rect::new(0, 0, 92, 6);
        with_context(&session, area, |cx| {
            let mut view = TranscriptView::new(None);
            for delta in [0, 100, -100] {
                view.scroll_by(delta);
                cx.scrolled = view.scroll > 0;
                let mut buf = Buffer::empty(area);
                view.render(area, &mut Canvas::new(&mut buf), cx);
                assert_eq!(view.scroll > 0, delta > 0);
                let rows: Vec<String> = buf
                    .content
                    .chunks(area.width as usize)
                    .map(|row| row.iter().map(|cell| cell.symbol()).collect())
                    .collect();
                assert_eq!(rows.iter().filter(|r| r.ends_with("18% context")).count(), 2);
                assert!(rows.iter().all(|r| !r.contains(['┃', '│'])));
            }
        });
    }

    #[test]
    fn the_page_holds_still_when_a_live_block_folds() {
        let mut t = TranscriptView::new(None);
        assert_eq!(t.steady(60, 3, true), 60);
        // Nine rows fold away during a turn: they stay as blanks, and prose grows into them.
        assert_eq!(t.steady(51, 4, true), 60);
        assert_eq!(t.steady(55, 4, true), 60);
        assert_eq!(t.steady(63, 4, true), 63);
        // Never more than a few blank rows, and none once the turn settles or the user folds.
        assert_eq!(t.steady(20, 4, true), 20 + MAX_HELD_ROWS);
        assert_eq!(t.steady(20, 4, false), 20);
        assert_eq!(t.steady(40, 4, true), 40);
        t.folded = true;
        assert_eq!(t.steady(20, 4, true), 20);
        // A new thread in the same view starts clean.
        assert_eq!(t.steady(2, 0, false), 2);
    }

    #[test]
    fn a_scrolled_reader_keeps_their_place() {
        let mut t = TranscriptView::new(None);
        t.steady(100, 5, true);
        t.scroll = 30;
        let top = |rows: usize, t: &TranscriptView| rows - t.scroll;
        let before = top(100, &t);
        let rows = t.steady(108, 5, true);
        assert_eq!(top(rows, &t), before);
        t.folded = true;
        let rows = t.steady(95, 5, true);
        assert_eq!(top(rows, &t), before);
    }

    #[test]
    fn job_click_hit_box_only_covers_rendered_text() {
        use chicken_core::types::AgentEvent;
        use ratatui::buffer::Buffer;
        use std::time::Instant;

        let now = Instant::now();
        let mut session = chicken_view::Session::new();
        session.apply_at(
            &AgentEvent::BackgroundJobStarted {
                job_id: "job_1".into(),
                command: "sleep 30".into(),
                log_path: "/tmp/job_1.log".into(),
            },
            now,
        );
        let area = Rect::new(2, 0, 100, 10);
        let mut buf = Buffer::empty(area);
        let mut view = TranscriptView::new(None);
        with_context(&session, area, |cx| {
            cx.now = now;
            view.render(area, &mut Canvas::new(&mut buf), cx);
        });
        assert_eq!(view.job_hits.len(), 1);
        let (row, x0, x1, _) = &view.job_hits[0];
        assert_eq!(*x0, area.x + TRANSCRIPT_MARGIN);
        assert!(*x1 < area.x + 40, "hit box should end after label text, got {x0}..{x1}");
        assert_eq!(view.job_at(*x0 - 1, *row), None);
        assert_eq!(view.job_at(*x0, *row), Some("job_1"));
        assert_eq!(view.job_at(*x1 - 1, *row), Some("job_1"));
        assert_eq!(view.job_at(*x1, *row), None);
        assert_eq!(view.job_at(area.x + 80, *row), None);
    }
}
