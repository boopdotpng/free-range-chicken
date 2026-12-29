//! The scrollable timeline of one session: the main thread, a subagent or a continued thread.
//! Each item is laid out once per revision, width and detail setting; a frame only lays out
//! items that changed and draws the rows on screen.
use super::blocks::{self, Laid};
use super::stretch::phase_spans;
use super::theme::{ACCENT, DIM, INK, MUTED, pulse};
use super::{Canvas, Component, Cx, Link, Placement};
use crate::images::Graphics;
use crate::mascot::{self, Breed, Pose};
use chicken_view::activity::StepKind;
use chicken_view::tuning::{BANNER_MARGIN, TRANSCRIPT_MARGIN};
use chicken_view::{Block, Phase};
use ratatui::layout::Rect;
use ratatui::style::{Style, Stylize};
use ratatui::text::Span;
use ratatui::widgets::Widget;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Instant;

/// Base Kitty image ID for inline transcript thumbnails (offset by item index).
const INLINE_IMAGE_BASE: u32 = 0xC500;

struct Cached {
    rev: u64,
    /// Gallery state for image items, so a finished decode re-lays them out.
    tag: u8,
    expanded: bool,
    laid: Laid,
}

pub struct TranscriptView {
    cache: Vec<Option<Cached>>,
    width: usize,
    details: bool,
    /// Rows scrolled up from the bottom; 0 follows new output.
    pub scroll: usize,
    /// Total rows last frame, to keep a scrolled reader's place as output grows below.
    total: usize,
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
    job_hits: Vec<(u16, String)>,
    /// (screen row, item index) of stretch header rows drawn last frame, for click-to-unfold.
    stretch_hits: Vec<(u16, usize)>,
    /// (screen rect, label, path) of inline images drawn last frame, for click-to-expand.
    image_hits: Vec<(Rect, String, PathBuf)>,
    /// Stretches toggled open/closed individually (XOR with global `cx.details`).
    toggled: HashSet<usize>,
}

impl TranscriptView {
    pub fn new(banner: Option<String>) -> Self {
        let breed = Breed::for_workspace(banner.as_deref().unwrap_or("chicken"));
        Self {
            cache: Vec::new(),
            width: 0,
            details: false,
            scroll: 0,
            total: 0,
            max_scroll: 0,
            banner,
            breed,
            pose: mascot::CUES.len(),
            epoch: Instant::now(),
            hits: Vec::new(),
            job_hits: Vec::new(),
            stretch_hits: Vec::new(),
            image_hits: Vec::new(),
            toggled: HashSet::new(),
        }
    }

    /// The inline image at this screen position, if any (for click-to-expand).
    pub fn image_at(&self, col: u16, row: u16) -> Option<(&str, &Path)> {
        self.image_hits
            .iter()
            .find(|(r, _, _)| col >= r.x && col < r.right() && row >= r.y && row < r.bottom())
            .map(|(_, label, path)| (label.as_str(), path.as_path()))
    }

    /// The subagent whose line is on this screen row, if any.
    pub fn agent_at(&self, row: u16) -> Option<&str> {
        self.hits
            .iter()
            .find(|(y, _)| *y == row)
            .map(|(_, id)| id.as_str())
    }

    /// The background job whose line is on this screen row, if any.
    pub fn job_at(&self, row: u16) -> Option<&str> {
        self.job_hits
            .iter()
            .find(|(y, _)| *y == row)
            .map(|(_, id)| id.as_str())
    }

    /// Toggle an individual stretch open/closed when the user clicks its header row.
    pub fn toggle_stretch_at(&mut self, row: u16) -> bool {
        let Some(&(_, idx)) = self.stretch_hits.iter().find(|(y, _)| *y == row) else {
            return false;
        };
        if !self.toggled.remove(&idx) {
            self.toggled.insert(idx);
        }
        true
    }

    pub fn scroll_by(&mut self, rows: i32) {
        self.scroll = self
            .scroll
            .saturating_add_signed(rows as isize)
            .min(self.max_scroll);
    }

    /// Lay out stale items; returns the total row count including gaps.
    fn layout(&mut self, cx: &Cx) -> usize {
        let items = &cx.session.items;
        self.cache.resize_with(items.len(), || None);
        let mut total = 0;
        for (i, item) in items.iter().enumerate() {
            let tag = match &item.block {
                Block::Image(img) => cx.gallery.tag(&img.path),
                _ => 0,
            };
            let expanded = cx.details ^ self.toggled.contains(&i);
            let stale = self.cache[i].as_ref().is_none_or(|c| {
                c.rev != item.rev
                    || c.tag != tag
                    || c.expanded != expanded
                    || c.laid.volatile
                    || c.laid
                        .images
                        .iter()
                        .any(|img| cx.gallery.tag(&img.path) != img.tag)
            });
            if stale {
                let open = cx.session.open_stretch() == Some(i);
                let laid = blocks::layout(&item.block, open, self.width, expanded, cx);
                // The decode may have started (or finished) during layout.
                let tag = match &item.block {
                    Block::Image(img) => cx.gallery.tag(&img.path),
                    _ => 0,
                };
                self.cache[i] = Some(Cached {
                    rev: item.rev,
                    tag,
                    expanded,
                    laid,
                });
            }
            let lines = self.cache[i].as_ref().map_or(0, |c| c.laid.lines.len());
            total += lines + usize::from(item.gap && i > 0);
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
        if cx.session.compacting
            || cx
                .session
                .turn
                .as_ref()
                .is_some_and(|t| t.shown == Phase::Compacting)
        {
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
            Span::styled("chicken", ACCENT).bold().render(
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
        if area.right().saturating_sub(text_x) < 12 {
            return;
        }
        let label = match line {
            1 => Span::styled("chicken", INK).bold(),
            2 => Span::styled(
                format!("{} · {}", cx.model.display_name, cx.settings.effort.as_wire()),
                MUTED,
            ),
            3 => Span::styled(cwd.clone(), DIM),
            _ => return,
        };
        label.render(
            Rect::new(text_x, y, area.right().saturating_sub(text_x), 1),
            canvas.buf,
        );
    }
}

impl Component for TranscriptView {
    fn render(&mut self, area: Rect, canvas: &mut Canvas, cx: &Cx) {
        let width = area.width.saturating_sub(2 * TRANSCRIPT_MARGIN) as usize;
        if width != self.width || cx.details != self.details {
            self.width = width;
            if cx.details != self.details {
                // Global Ctrl+O resets individual per-stretch overrides so all match.
                self.toggled.clear();
            }
            self.details = cx.details;
            self.cache.clear();
        }
        let glow = pulse(self.epoch, cx.now, cx.reduced_motion);
        let total = self.layout(cx);
        self.hits.clear();
        self.job_hits.clear();
        self.stretch_hits.clear();
        self.image_hits.clear();
        if self.scroll > 0 && total > self.total {
            self.scroll += total - self.total;
        }
        self.total = total;
        let height = area.height as usize;
        let banner = self.banner_rows(area);
        // Inline `● waiting` / `● thinking` / `● writing` right below the latest block whenever
        // a turn is running with no stretch open, so it morphs in place into `● Working` instead
        // of jumping from the composer up to the top of the screen.
        let inline_turn = cx
            .session
            .turn
            .as_ref()
            .filter(|_| cx.session.open_stretch().is_none());
        let inline_gap = usize::from(inline_turn.is_some() && total > 0);
        let inline_rows = inline_gap + usize::from(inline_turn.is_some());
        let rows = total + banner + inline_rows;
        self.max_scroll = rows.saturating_sub(height);
        self.scroll = self.scroll.min(self.max_scroll);
        let top = rows.saturating_sub(height + self.scroll);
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
        for (i, item) in cx.session.items.iter().enumerate() {
            if y >= bottom {
                break;
            }
            let Some(cached) = &self.cache[i] else { continue };
            let n = cached.laid.lines.len() + usize::from(item.gap && i > 0);
            // Skip whole items above the screen.
            if v + n <= top {
                v += n;
                continue;
            }
            if item.gap && i > 0 {
                put(&mut v, &mut y);
            }
            let mut img_top: Vec<Option<u16>> = vec![None; cached.laid.images.len()];
            let mut img_vis: Vec<u16> = vec![0; cached.laid.images.len()];
            let mut hit_top: Vec<Option<u16>> = vec![None; cached.laid.images.len()];
            let mut hit_bot: Vec<Option<u16>> = vec![None; cached.laid.images.len()];
            for (li, line) in cached.laid.lines.iter().enumerate() {
                let Some(sy) = put(&mut v, &mut y) else { continue };
                if li == 0 && cached.laid.stretch {
                    self.stretch_hits.push((sy, i));
                }
                if let Some((_, id)) = cached.laid.agents.iter().find(|(r, _)| *r == li) {
                    self.hits.push((sy, id.clone()));
                }
                if let Some((_, id)) = cached.laid.jobs.iter().find(|(r, _)| *r == li) {
                    self.job_hits.push((sy, id.clone()));
                }
                for (k, img_box) in cached.laid.images.iter().enumerate() {
                    if li >= img_box.row_start && li < img_box.row_start + img_box.rows as usize {
                        if li == img_box.row_start {
                            img_top[k] = Some(sy);
                        }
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
                if li == 0 && cached.laid.live {
                    let mut line = line.clone();
                    if let Some(dot) = line.spans.first_mut() {
                        dot.style = Style::new().fg(glow);
                    }
                    line.render(rect, canvas.buf);
                } else {
                    line.render(rect, canvas.buf);
                }
                if let Some((row, col, text, url)) = &cached.laid.link
                    && *row == li
                    && col + unicode_width::UnicodeWidthStr::width(text.as_str()) < width
                {
                    canvas.links.push(Link {
                        x: area.x + TRANSCRIPT_MARGIN + *col as u16,
                        y: sy,
                        text: text.clone(),
                        url: url.clone(),
                    });
                }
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
                    ));
                }
                // Place a crisp Retina Kitty/iTerm2 image whenever all interior rows fit on screen.
                if cx.graphics != Graphics::Halfblocks
                    && img_box.ready
                    && let Some(sy) = img_top[k]
                    && img_vis[k] == img_box.rows
                    && cx.gallery.thumb(&img_box.path).is_some()
                {
                    let x = area.x + TRANSCRIPT_MARGIN + img_box.col_start;
                    if x + img_box.cols <= area.right() && sy + img_box.rows <= bottom {
                        canvas.placements.push(Placement {
                            id: INLINE_IMAGE_BASE + (i as u32) * 32 + k as u32,
                            path: img_box.path.clone(),
                            rect: Rect::new(x, sy, img_box.cols, img_box.rows),
                        });
                    }
                }
            }
        }
        if let Some(turn) = inline_turn {
            if inline_gap > 0 {
                put(&mut v, &mut y);
            }
            if let Some(sy) = put(&mut v, &mut y) {
                let mut spans = vec![Span::styled("● ", Style::new().fg(glow))];
                spans.extend(phase_spans(turn, cx.now));
                ratatui::text::Line::from(spans).render(
                    Rect::new(area.x + TRANSCRIPT_MARGIN, sy, width as u16, 1),
                    canvas.buf,
                );
            }
        }
    }
}
