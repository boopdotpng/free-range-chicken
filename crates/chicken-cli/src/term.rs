//! The one terminal writer. Frames are diffed by ratatui inside a synchronized update; what
//! ratatui can't express (OSC 8 links, Kitty/iTerm2 images) is written after the diff in the
//! same update.
//!
//! Mouse reporting uses button-event tracking (`?1002`, SGR `?1006`) so clicks, scroll wheel,
//! and in-TUI drag-to-select (auto-copying to the clipboard) all work directly without needing
//! a modifier key; holding Shift (or Option) still passes through to native terminal selection.
use crate::images::{self, Gallery, Graphics};
use crate::ui::{Canvas, Placement};
use crossterm::event::{DisableBracketedPaste, EnableBracketedPaste};
use crossterm::terminal::EndSynchronizedUpdate;
use ratatui::backend::{Backend as _, CrosstermBackend};
use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use std::io::{self, Write as _};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

const MAX_KITTY_CACHED: usize = 64;

/// A full-width vertical region whose content shifted by `delta` rows (`> 0`: content moved
/// down / scrolled toward older lines; `< 0`: content moved up / scrolled toward newer lines).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScrollHint {
    pub rect: Rect,
    pub delta: i32,
}

/// In-memory writer backing `CrosstermBackend` so an entire synchronized frame (sync-begin,
/// optional `DECSTBM` shift, cell diff, cursor, OSC 8 links, images, sync-end) goes out in one
/// `write_all` + one `flush`.
#[derive(Clone, Default)]
struct FrameBuf(Arc<Mutex<Vec<u8>>>);

impl FrameBuf {
    fn clear(&self) {
        self.0.lock().unwrap().clear();
    }

    fn push_str(&self, s: &str) {
        self.0.lock().unwrap().extend_from_slice(s.as_bytes());
    }

    fn flush_to_stdout(&self) -> io::Result<()> {
        let buf = self.0.lock().unwrap();
        if buf.is_empty() {
            return Ok(());
        }
        let mut stdout = io::stdout().lock();
        stdout.write_all(&buf)?;
        stdout.flush()
    }
}

impl io::Write for FrameBuf {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

const MOUSE_ON: &str = "\x1b[?1002h\x1b[?1006h";
const MOUSE_OFF: &str = "\x1b[?1006l\x1b[?1002l";
const FOCUS_ON: &str = "\x1b[?1004h";
const FOCUS_OFF: &str = "\x1b[?1004l";
const PROGRESS_CLEAR: &str = "\x1b]9;4;0\x07";
const PROGRESS_WORKING: &str = "\x1b]9;4;3\x07";
const PROGRESS_ERROR: &str = "\x1b]9;4;2;100\x07";
/// Ghostty auto-clears OSC 9;4 progress indicators after ~15s without an update.
const PROGRESS_REFRESH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

/// Native terminal progress indicator state (OSC 9;4, supported by Ghostty, iTerm2, Windows Terminal).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Progress {
    Hidden,
    Working,
    Error,
}

pub struct Term {
    frame_buf: FrameBuf,
    backend: CrosstermBackend<FrameBuf>,
    prev_buf: Buffer,
    curr_buf: Buffer,
    hidden_cursor: bool,
    prev_had_links: bool,
    graphics: Graphics,
    mouse: bool,
    /// Protocol images currently visible on screen, with the screen size they were placed at.
    placed: Vec<(Placement, Rect)>,
    /// Kitty image IDs whose PNG bytes are still resident in terminal RAM (LRU order, oldest first).
    kitty_uploaded: Vec<(u32, PathBuf)>,
    /// True when an iTerm2/WezTerm protocol image upload was deferred while actively scrolling.
    deferred_iterm: bool,
    /// Formulas the terminal knows.
    math: crate::math::Registered,
    last_title: String,
    last_progress: Progress,
    last_progress_sent: std::time::Instant,
}

fn strip_ctrl(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).collect()
}

fn enter_screen(mouse: bool) -> io::Result<()> {
    crossterm::terminal::enable_raw_mode()?;
    let mut out = io::stdout();
    crossterm::execute!(
        out,
        crossterm::terminal::EnterAlternateScreen,
        EnableBracketedPaste
    )?;
    out.write_all(FOCUS_ON.as_bytes())?;
    if mouse {
        out.write_all(MOUSE_ON.as_bytes())?;
    }
    out.flush()
}

fn leave_screen(graphics: Option<Graphics>, reset_title: bool) -> io::Result<()> {
    let mut out = io::stdout();
    if let Some(seq) = graphics.and_then(images::protocol_delete_all) {
        out.write_all(seq.as_bytes())?;
    }
    out.write_all(PROGRESS_CLEAR.as_bytes())?;
    if reset_title {
        out.write_all(b"\x1b]0;\x07")?;
    }
    out.write_all(FOCUS_OFF.as_bytes())?;
    out.write_all(MOUSE_OFF.as_bytes())?;
    crossterm::execute!(
        out,
        EndSynchronizedUpdate,
        DisableBracketedPaste,
        crossterm::cursor::Show,
        crossterm::terminal::LeaveAlternateScreen
    )?;
    crossterm::terminal::disable_raw_mode()
}

/// Idempotent full terminal restoration (used both on normal drop and in the panic hook).
pub fn restore_terminal() {
    let _ = leave_screen(Some(Graphics::detect()), true);
}

/// Restores the terminal however the app exits, panics included.
pub struct Restore;

impl Drop for Restore {
    fn drop(&mut self) {
        restore_terminal();
    }
}

impl Term {
    /// Enter the alternate screen. Keep the returned guard alive for as long as the UI runs.
    pub fn enter(mouse: bool) -> io::Result<(Self, Restore)> {
        // Install a single panic hook once per process (instead of stacking hooks on every `/new`).
        static PANIC_HOOK: std::sync::Once = std::sync::Once::new();
        PANIC_HOOK.call_once(|| {
            let prev = std::panic::take_hook();
            std::panic::set_hook(Box::new(move |info| {
                restore_terminal();
                prev(info);
            }));
        });
        let restore = Restore;
        enter_screen(mouse)?;
        let frame_buf = FrameBuf(Arc::new(Mutex::new(Vec::with_capacity(64 * 1024))));
        let backend = CrosstermBackend::new(frame_buf.clone());
        let (cols, rows) = crossterm::terminal::size().unwrap_or((80, 24));
        let area = Rect::new(0, 0, cols, rows);
        Ok((
            Self {
                frame_buf,
                backend,
                prev_buf: Buffer::empty(area),
                curr_buf: Buffer::empty(area),
                hidden_cursor: false,
                prev_had_links: false,
                graphics: Graphics::detect(),
                mouse,
                placed: Vec::new(),
                kitty_uploaded: Vec::new(),
                deferred_iterm: false,
                math: Default::default(),
                last_title: String::new(),
                last_progress: Progress::Hidden,
                last_progress_sent: std::time::Instant::now(),
            },
            restore,
        ))
    }

    /// Detect whether the host terminal currently uses a light background.
    /// Must be called after raw mode is enabled and before `EventStream` starts reading stdin.
    /// Priority: `CHICKEN_THEME` env -> DSR `?996n` / OSC 11 query -> `COLORFGBG` -> macOS OS theme.
    pub fn detect_light_mode(&self) -> (bool, bool) {
        if let Ok(v) = std::env::var("CHICKEN_THEME") {
            match v.trim().to_ascii_lowercase().as_str() {
                "light" => return (true, false),
                "dark" => return (false, false),
                _ => {}
            }
        }
        let queried = query_terminal_light_mode().or_else(colorfgbg_is_light);
        let os = os_light_mode();
        match (queried, os) {
            (Some(term_light), Some(os_light)) => {
                // Follow live macOS appearance flips only when the terminal itself tracks OS mode.
                (term_light, term_light == os_light)
            }
            (Some(term_light), None) => (term_light, false),
            (None, Some(os_light)) => (os_light, true),
            (None, None) => (false, false),
        }
    }

    /// Find out whether the terminal typesets math. Same calling rules as `detect_light_mode`.
    pub fn detect_math(&self) {
        let on = match std::env::var("CHICKEN_MATH").as_deref() {
            Ok("off") => false,
            Ok("on") => true,
            // Anything that can draw it also has Kitty graphics, and detecting those already
            // rules out multiplexers.
            _ => self.graphics == Graphics::Kitty && query_terminal_math(),
        };
        note_cell_size();
        crate::math::set_enabled(on);
    }

    pub fn graphics(&self) -> Graphics {
        self.graphics
    }

    pub fn has_deferred_iterm(&self) -> bool {
        self.deferred_iterm
    }

    /// Update the terminal window/tab title (OSC 0) and native progress indicator (OSC 9;4),
    /// emitting escapes only when either actually changes.
    pub fn set_chrome(&mut self, title: &str, progress: Progress) -> io::Result<()> {
        let clean_title = strip_ctrl(title);
        let mut out = String::new();
        if clean_title != self.last_title {
            out.push_str(&format!("\x1b]0;{clean_title}\x07"));
            self.last_title = clean_title;
        }
        let now = std::time::Instant::now();
        let refresh = progress != Progress::Hidden
            && now.saturating_duration_since(self.last_progress_sent) >= PROGRESS_REFRESH_INTERVAL;
        if progress != self.last_progress || refresh {
            let seq = match progress {
                Progress::Hidden => PROGRESS_CLEAR,
                Progress::Working => PROGRESS_WORKING,
                Progress::Error => PROGRESS_ERROR,
            };
            out.push_str(seq);
            self.last_progress = progress;
            self.last_progress_sent = now;
        }
        if !out.is_empty() {
            let mut stdout = io::stdout();
            stdout.write_all(out.as_bytes())?;
            stdout.flush()?;
        }
        Ok(())
    }

    /// Send a native desktop notification (OSC 9, supported by Ghostty/iTerm2) when a long
    /// turn finishes while the terminal is unfocused.
    pub fn notify(&mut self, message: &str) -> io::Result<()> {
        let clean = strip_ctrl(message);
        let mut stdout = io::stdout();
        write!(stdout, "\x1b]9;{clean}\x07")?;
        // Force a fresh OSC 9;4 progress update on the next draw in case the terminal
        // cleared or superseded its progress state on OSC 9.
        if self.last_progress != Progress::Hidden {
            self.last_progress_sent = std::time::Instant::now()
                .checked_sub(PROGRESS_REFRESH_INTERVAL)
                .unwrap_or_else(std::time::Instant::now);
        }
        stdout.flush()
    }

    pub fn draw(
        &mut self,
        gallery: &Gallery,
        scrolling: bool,
        paint: impl FnOnce(Rect, &mut Canvas) -> Option<ScrollHint>,
    ) -> io::Result<()> {
        let (cols, rows) = crossterm::terminal::size()?;
        let area = Rect::new(0, 0, cols, rows);
        let resized = area != self.curr_buf.area;
        if resized {
            note_cell_size();
            self.prev_buf = Buffer::empty(area);
            self.curr_buf = Buffer::empty(area);
        } else {
            self.curr_buf.reset();
        }

        let mut canvas = Canvas::new(&mut self.curr_buf);
        let scroll_hint = paint(area, &mut canvas);
        let cursor = canvas.cursor;
        let links = std::mem::take(&mut canvas.links);
        let placements = std::mem::take(&mut canvas.placements);

        self.frame_buf.clear();
        self.frame_buf.push_str("\x1b[?2026h");
        if resized {
            // `CSI 2J` may free unplaced graphics in Kitty/Ghostty; reset our upload cache and
            // explicitly clear prior placements so visible images re-upload cleanly after resize.
            if (!self.placed.is_empty() || !self.kitty_uploaded.is_empty())
                && let Some(del) = images::protocol_delete_all(self.graphics)
            {
                self.frame_buf.push_str(&del);
            }
            self.placed.clear();
            self.kitty_uploaded.clear();
            self.frame_buf.push_str("\x1b[0m\x1b[2J");
        }

        let mut want: Vec<_> = placements.into_iter().map(|p| (p, area)).collect();

        let formulas = self.math.sync(&self.curr_buf);
        self.frame_buf.push_str(&formulas);

        // Hardware scroll-region optimization (`DECSTBM` + `IL`/`DL`): shift unchanged transcript
        // rows on the terminal and in `prev_buf`, then let `diff_iter` paint only newly exposed
        // (or changed) cells. Self-healing even if any cell inside the region also changed.
        if !resized
            && !self.prev_had_links
            && links.is_empty()
            && self.placed.is_empty()
            && want.is_empty()
            && let Some(hint) = scroll_hint
            && can_scroll_region(area, hint)
        {
            self.frame_buf.push_str(&decstbm_shift_seq(hint.rect, hint.delta));
            shift_buffer_rows(
                &mut self.prev_buf,
                hint.rect.top(),
                hint.rect.bottom(),
                hint.delta,
            );
        }

        let updates: Vec<_> = self.prev_buf.diff_iter(&self.curr_buf).collect();
        // iTerm2 inline images live in terminal cells, so any diff update touching a placed
        // image rect (e.g. mouse drag selection / clear) overwrites pixels; force re-upload.
        let iterm_touched = self.graphics == Graphics::Iterm
            && !self.placed.is_empty()
            && self.placed.iter().any(|(p, _)| {
                updates
                    .iter()
                    .any(|(x, y, _)| p.rect.contains(Position { x: *x, y: *y }))
            });
        self.backend.draw(updates.into_iter())?;
        if iterm_touched {
            self.placed.clear();
        }
        match cursor {
            None => {
                if !self.hidden_cursor {
                    self.backend.hide_cursor()?;
                    self.hidden_cursor = true;
                }
            }
            Some((x, y)) => {
                self.backend.set_cursor_position(Position { x, y })?;
                if self.hidden_cursor {
                    self.backend.show_cursor()?;
                    self.hidden_cursor = false;
                }
            }
        }
        std::mem::swap(&mut self.prev_buf, &mut self.curr_buf);

        // Links go out after every drawn frame: the diff may have rewritten their cells.
        for link in &links {
            let url = strip_ctrl(&link.url);
            let text = strip_ctrl(&link.text);
            let mut sgr = String::from("\x1b[0");
            if link.underlined {
                sgr.push_str(";4");
            }
            if let Some(ratatui::style::Color::Rgb(r, g, b)) = link.fg {
                sgr.push_str(&format!(";38;2;{r};{g};{b}"));
            }
            sgr.push('m');
            self.frame_buf.push_str(&format!(
                "\x1b7\x1b[{};{}H{sgr}\x1b]8;;{}\x1b\\{}\x1b]8;;\x1b\\\x1b[0m\x1b8",
                link.y + 1,
                link.x + 1,
                url,
                text
            ));
        }
        self.prev_had_links = !links.is_empty();

        match self.graphics {
            Graphics::Halfblocks => {
                self.placed.clear();
                self.deferred_iterm = false;
            }
            Graphics::Kitty => {
                self.deferred_iterm = false;
                if want != self.placed {
                    let mut seq = String::new();
                    // Hide placements that scrolled out (`d=i`) while keeping PNG bytes in terminal RAM.
                    for (old, _) in &self.placed {
                        let kept = want
                            .iter()
                            .any(|(w, _)| w.id == old.id && w.path == old.path);
                        if !kept
                            && let Some(s) = images::protocol_hide(Graphics::Kitty, old.id)
                        {
                            seq.push_str(&s);
                        }
                    }
                    let mut retained = Vec::with_capacity(want.len());
                    for entry in want {
                        if self.placed.contains(&entry) {
                            touch_kitty(&mut self.kitty_uploaded, entry.0.id, &entry.0.path);
                            retained.push(entry);
                            continue;
                        }
                        let (p, _) = &entry;
                        let Rect { x, y, width, height } = p.rect;
                        let already_uploaded = self
                            .kitty_uploaded
                            .iter()
                            .any(|(id, path)| *id == p.id && *path == p.path);
                        if already_uploaded {
                            if let Some(s) = images::protocol_reposition(
                                Graphics::Kitty,
                                p.id,
                                x,
                                y,
                                width,
                                height,
                            ) {
                                seq.push_str(&s);
                                touch_kitty(&mut self.kitty_uploaded, p.id, &p.path);
                                retained.push(entry);
                            }
                            continue;
                        }
                        // If a different image reused this ID, free the stale upload first.
                        if let Some(pos) = self.kitty_uploaded.iter().position(|(id, _)| *id == p.id) {
                            self.kitty_uploaded.remove(pos);
                            if let Some(s) = images::protocol_delete(Graphics::Kitty, p.id) {
                                seq.push_str(&s);
                            }
                        }
                        let Some(thumb) = gallery.thumb(&p.path) else { continue };
                        let Some(s) = images::protocol_image(
                            Graphics::Kitty,
                            p.id,
                            &thumb,
                            x,
                            y,
                            width,
                            height,
                        ) else {
                            continue;
                        };
                        seq.push_str(&s);
                        self.kitty_uploaded.push((p.id, p.path.clone()));
                        retained.push(entry);
                    }
                    // Evict oldest off-screen Kitty uploads past the RAM cap.
                    while self.kitty_uploaded.len() > MAX_KITTY_CACHED {
                        let evict = self.kitty_uploaded.iter().position(|(id, path)| {
                            !retained.iter().any(|(p, _)| p.id == *id && p.path == *path)
                        });
                        let Some(idx) = evict else { break };
                        let (evict_id, _) = self.kitty_uploaded.remove(idx);
                        if let Some(s) = images::protocol_delete(Graphics::Kitty, evict_id) {
                            seq.push_str(&s);
                        }
                    }
                    self.placed = retained;
                    self.frame_buf.push_str(&seq);
                }
            }
            Graphics::Iterm => {
                if want != self.placed {
                    if scrolling && !want.is_empty() {
                        // Defer multi-MB base64 PNG uploads while actively scrolling; halfblocks
                        // render smoothly underneath and the settle timer uploads once at rest.
                        self.placed.clear();
                        self.deferred_iterm = true;
                    } else {
                        self.deferred_iterm = false;
                        let mut seq = String::new();
                        want.retain(|(p, _)| {
                            let Rect { x, y, width, height } = p.rect;
                            let Some(thumb) = gallery.thumb(&p.path) else { return false };
                            let Some(s) = images::protocol_image(
                                Graphics::Iterm,
                                p.id,
                                &thumb,
                                x,
                                y,
                                width,
                                height,
                            ) else {
                                return false;
                            };
                            seq.push_str(&s);
                            true
                        });
                        self.placed = want;
                        self.frame_buf.push_str(&seq);
                    }
                } else if !scrolling {
                    self.deferred_iterm = false;
                }
            }
        }

        self.frame_buf.push_str("\x1b[?2026l");
        self.frame_buf.flush_to_stdout()
    }

    /// Hand the terminal to another program (Vim) and take it back afterwards.
    pub async fn suspend<T>(&mut self, run: impl Future<Output = T>) -> io::Result<T> {
        let had_images = !self.placed.is_empty() || !self.kitty_uploaded.is_empty();
        self.placed.clear();
        self.kitty_uploaded.clear();
        self.math.clear();
        self.deferred_iterm = false;
        self.last_progress = Progress::Hidden;
        leave_screen(had_images.then_some(self.graphics), false)?;
        let result = run.await;
        enter_screen(self.mouse)?;
        // Start with an empty diff buffer so the first frame back repaints everything cleanly.
        self.frame_buf.clear();
        let (cols, rows) = crossterm::terminal::size().unwrap_or((80, 24));
        let area = Rect::new(0, 0, cols, rows);
        self.prev_buf = Buffer::empty(area);
        self.curr_buf = Buffer::empty(area);
        self.hidden_cursor = false;
        self.prev_had_links = false;
        Ok(result)
    }
}

fn touch_kitty(lru: &mut Vec<(u32, PathBuf)>, id: u32, path: &std::path::Path) {
    if let Some(pos) = lru.iter().position(|(i, p)| *i == id && p == path) {
        let entry = lru.remove(pos);
        lru.push(entry);
    }
}

fn can_scroll_region(area: Rect, hint: ScrollHint) -> bool {
    let shift = hint.delta.unsigned_abs();
    hint.delta != 0
        && area.width > 0
        && hint.rect.x == 0
        && hint.rect.width == area.width
        && hint.rect.height >= 4
        && hint.rect.bottom() <= area.height
        && shift < (hint.rect.height as u32 / 2).max(1)
}

/// VT102 `DECSTBM` + `IL`/`DL` sequence to shift a full-width horizontal band in-place.
fn decstbm_shift_seq(rect: Rect, delta: i32) -> String {
    let top = rect.top() + 1;
    let bot = rect.bottom();
    let n = delta.unsigned_abs();
    let op = if delta > 0 { 'L' } else { 'M' };
    format!("\x1b[0m\x1b[{top};{bot}r\x1b[{top};1H\x1b[{n}{op}\x1b[r")
}

/// Shift rows in `buf` within `top..bottom` by `delta` (`> 0` moves content down, `< 0` moves up),
/// clearing newly revealed rows to `Cell::default()`, matching [`decstbm_shift_seq`].
fn shift_buffer_rows(buf: &mut Buffer, top: u16, bottom: u16, delta: i32) {
    let w = buf.area.width as usize;
    if w == 0 || top >= bottom || delta == 0 {
        return;
    }
    let h = (bottom - top) as usize;
    let shift = delta.unsigned_abs() as usize;
    if shift >= h {
        return;
    }
    let start = top as usize * w;
    let end = bottom as usize * w;
    let slice = &mut buf.content[start..end];
    let cells = shift * w;
    if delta > 0 {
        for i in (cells..slice.len()).rev() {
            slice[i] = slice[i - cells].clone();
        }
        for c in &mut slice[..cells] {
            c.reset();
        }
    } else {
        for i in 0..(slice.len() - cells) {
            slice[i] = slice[i + cells].clone();
        }
        let tail = slice.len() - cells;
        for c in &mut slice[tail..] {
            c.reset();
        }
    }
}

/// Edit `draft` in Vim. `Ok(None)`: unchanged or quit without saving.
pub async fn vim(draft: &str) -> io::Result<Option<String>> {
    let file = tempfile::Builder::new()
        .prefix("chicken-")
        .suffix(".md")
        .tempfile()?;
    let mut initial = draft.to_owned();
    if !initial.is_empty() {
        initial.push('\n');
    }
    std::fs::write(file.path(), &initial)?;
    let status = tokio::process::Command::new("vim")
        .args([
            "-n",
            "-i",
            "NONE",
            "-c",
            "setlocal nomodeline noundofile",
            "+$",
        ])
        .arg(file.path())
        .kill_on_drop(true)
        .status()
        .await?;
    if !status.success() {
        return Ok(None);
    }
    let text = std::fs::read_to_string(file.path())?.replace("\r\n", "\n");
    if text == initial {
        return Ok(None);
    }
    Ok(Some(text.strip_suffix('\n').unwrap_or(&text).to_owned()))
}

/// Put `text` on the system clipboard: `pbcopy` on macOS, else OSC 52 (most terminals, also
/// over SSH).
pub fn copy_to_clipboard(text: &str) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::process::{Command, Stdio};
        let mut child = Command::new("pbcopy").stdin(Stdio::piped()).spawn()?;
        child.stdin.take().expect("piped").write_all(text.as_bytes())?;
        if child.wait()?.success() {
            return Ok(());
        }
    }
    use base64::Engine as _;
    let b64 = base64::engine::general_purpose::STANDARD.encode(text);
    let mut out = io::stdout().lock();
    write!(out, "\x1b]52;c;{b64}\x07")?;
    out.flush()
}

#[cfg(unix)]
fn poll_stdin_into(buf: &mut Vec<u8>, timeout_ms: libc::c_int) -> bool {
    use std::io::Read as _;
    let mut pfd = libc::pollfd {
        fd: 0,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: valid pollfd pointing to stdin fd 0.
    if unsafe { libc::poll(&mut pfd, 1, timeout_ms) } <= 0 {
        return false;
    }
    let mut tmp = [0u8; 64];
    match io::stdin().read(&mut tmp) {
        Ok(n) if n > 0 => {
            buf.extend_from_slice(&tmp[..n]);
            true
        }
        _ => false,
    }
}

/// Query the terminal's current color scheme (DSR `?996n`, supported by Ghostty/Kitty/WezTerm)
/// and background RGB color (OSC 11, supported by nearly all modern terminals) with a short
/// non-blocking timeout so unsupported or slow terminals never stall startup.
#[cfg(unix)]
fn query_terminal_light_mode() -> Option<bool> {
    use std::time::{Duration, Instant};

    let mut out = io::stdout();
    if out.write_all(b"\x1b[?996n\x1b]11;?\x07").is_err() || out.flush().is_err() {
        return None;
    }
    let is_ssh = std::env::var_os("SSH_CONNECTION").is_some()
        || std::env::var_os("SSH_TTY").is_some();
    let timeout_ms: u64 = if is_ssh { 350 } else { 80 };
    let drain_ms: u64 = if is_ssh { 40 } else { 12 };
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let mut buf = Vec::with_capacity(128);
    loop {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() || !poll_stdin_into(&mut buf, rem.as_millis().min(timeout_ms as u128) as libc::c_int) {
            break;
        }
        if let Some(light) = parse_terminal_theme_reply(&buf) {
            // If the terminal answered both probes already, don't wait for a third.
            // Otherwise drain the other reply so it doesn't leak into `EventStream`.
            let drain_until = Instant::now() + Duration::from_millis(drain_ms);
            while !both_theme_replies(&buf) && Instant::now() < drain_until && poll_stdin_into(&mut buf, 5) {}
            return Some(light);
        }
    }
    parse_terminal_theme_reply(&buf)
}

#[cfg(unix)]
fn query_terminal_math() -> bool {
    use std::time::{Duration, Instant};

    let mut out = io::stdout();
    if out.write_all(crate::math::PROBE.as_bytes()).is_err() || out.flush().is_err() {
        return false;
    }
    // Every terminal answers, so this only runs out when the connection is very slow.
    let deadline = Instant::now() + Duration::from_secs(1);
    let mut buf = Vec::with_capacity(128);
    loop {
        if let Some(supported) = crate::math::parse_probe(&buf) {
            return supported;
        }
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() || !poll_stdin_into(&mut buf, rem.as_millis() as libc::c_int) {
            return false;
        }
    }
}

#[cfg(not(unix))]
fn query_terminal_math() -> bool {
    false
}

fn note_cell_size() {
    if let Ok(s) = crossterm::terminal::window_size()
        && s.columns > 0
        && s.rows > 0
    {
        crate::math::set_cell_size(
            s.width as f64 / s.columns as f64,
            s.height as f64 / s.rows as f64,
        );
    }
}

#[cfg(unix)]
fn both_theme_replies(bytes: &[u8]) -> bool {
    let s = String::from_utf8_lossy(bytes);
    (s.contains("\x1b[?997;1n") || s.contains("\x1b[?997;2n"))
        && s.split_once("11;rgb:").is_some_and(|(_, tail)| {
            tail.contains('\x07') || tail.contains("\x1b\\")
        })
}

#[cfg(not(unix))]
fn query_terminal_light_mode() -> Option<bool> {
    None
}

/// Parse DSR `?997;<1|2>n` or OSC 11 `rgb:RRRR/GGGG/BBBB` replies into `Some(is_light)`.
pub fn parse_terminal_theme_reply(bytes: &[u8]) -> Option<bool> {
    let s = String::from_utf8_lossy(bytes);
    if s.contains("\x1b[?997;2n") {
        return Some(true);
    }
    if s.contains("\x1b[?997;1n") {
        return Some(false);
    }
    if let Some(idx) = s.find("11;rgb:") {
        let rest = &s[idx + "11;rgb:".len()..];
        let end = rest
            .find(['\x07', '\x1b'])
            .unwrap_or(rest.len());
        let mut parts = rest[..end].split('/');
        let r = parse_hex_channel(parts.next()?)?;
        let g = parse_hex_channel(parts.next()?)?;
        let b = parse_hex_channel(parts.next()?)?;
        // Relative luminance (sRGB approx): > 0.5 means light background.
        let lum = 0.2126 * r + 0.7152 * g + 0.0722 * b;
        return Some(lum > 0.5);
    }
    None
}

fn parse_hex_channel(hex: &str) -> Option<f64> {
    if hex.is_empty() || hex.len() > 4 {
        return None;
    }
    let val = u32::from_str_radix(hex, 16).ok()?;
    let max = ((1u32 << (hex.len() * 4)) - 1) as f64;
    Some(val as f64 / max)
}

fn colorfgbg_is_light() -> Option<bool> {
    let v = std::env::var("COLORFGBG").ok()?;
    let bg: u32 = v.rsplit(';').next()?.trim().parse().ok()?;
    Some(bg == 7 || bg >= 10)
}

/// Check macOS system appearance (locally via `NSUserDefaults`, or over `chicken ssh` via the
/// bridge when running on a remote Linux host).
pub fn os_light_mode() -> Option<bool> {
    #[cfg(target_os = "macos")]
    {
        use objc2_foundation::{NSUserDefaults, ns_string};
        objc2::rc::autoreleasepool(|_| {
            let style = NSUserDefaults::standardUserDefaults()
                .stringForKey(ns_string!("AppleInterfaceStyle"));
            // Light mode normally has no AppleInterfaceStyle key.
            Some(!style.is_some_and(|s| s.to_string().eq_ignore_ascii_case("dark")))
        })
    }
    #[cfg(not(target_os = "macos"))]
    {
        if crate::bridge::has_bridge() {
            crate::bridge::query_remote_light_mode()
        } else {
            None
        }
    }
}

/// The same inclusive, clamped rows for painting and copying a drag selection.
pub fn selection_rows(area: Rect, a: (u16, u16), b: (u16, u16)) -> impl Iterator<Item = Rect> {
    let right = area.right().saturating_sub(1).max(area.x);
    let bottom = area.bottom().saturating_sub(1).max(area.y);
    let clamp = |(c, r): (u16, u16)| (r.clamp(area.y, bottom), c.clamp(area.x, right));
    let (a, b) = (clamp(a), clamp(b));
    let ((r0, c0), (r1, c1)) = (a.min(b), a.max(b));
    (r0..=r1).take_while(move |_| !area.is_empty()).map(move |row| {
        let start = if row == r0 { c0 } else { area.x };
        let end = if row == r1 { c1 } else { right };
        Rect::new(start, row, end - start + 1, 1)
    })
}

/// Extract plain text from a rendered ratatui buffer between two `(col, row)` endpoints.
pub fn extract_selection_from_buffer(
    buf: &ratatui::buffer::Buffer,
    a: (u16, u16),
    b: (u16, u16),
) -> String {
    let mut text = String::new();
    let mut math = crate::math::Unrender::default();
    for row in selection_rows(buf.area, a, b) {
        let start = text.len();
        let mut tiles = false;
        for col in row.x..row.right() {
            let symbol = buf[(col, row.y)].symbol();
            tiles |= crate::math::Unrender::is_tile(symbol);
            text.push_str(&math.cell(symbol));
        }
        text.truncate(start + text[start..].trim_end().len());
        if tiles && text.len() == start {
            // Only the rest of a formula that is already copied.
            continue;
        }
        if !text.is_empty() {
            text.push('\n');
        }
    }
    // Trim accidental trailing blank rows.
    text.truncate(text.trim_end_matches('\n').len());
    text
}

#[cfg(test)]
mod theme_tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn stop_draining_only_after_both_complete_replies() {
        assert!(!both_theme_replies(b"\x1b[?997;1n"));
        assert!(!both_theme_replies(b"\x1b[?997;1n\x1b]11;rgb:0/0/0\x1b"));
        assert!(both_theme_replies(b"\x1b[?997;1n\x1b]11;rgb:0/0/0\x1b\\"));
        assert!(both_theme_replies(b"\x1b]11;rgb:f/f/f\x07\x1b[?997;2n"));
    }

    #[test]
    fn parses_dsr_and_osc11_replies() {
        assert_eq!(parse_terminal_theme_reply(b"\x1b[?997;2n"), Some(true));
        assert_eq!(parse_terminal_theme_reply(b"\x1b[?997;1n"), Some(false));
        assert_eq!(
            parse_terminal_theme_reply(b"\x1b]11;rgb:ffff/fafa/f0f0\x07"),
            Some(true)
        );
        assert_eq!(
            parse_terminal_theme_reply(b"\x1b]11;rgb:1818/1818/1818\x1b\\"),
            Some(false)
        );
        assert_eq!(parse_terminal_theme_reply(b"garbage"), None);
    }

    #[test]
    fn extracts_single_and_multiline_selection() {
        let mut buf = ratatui::buffer::Buffer::empty(Rect::new(0, 0, 20, 4));
        buf.set_string(2, 0, "hello world", ratatui::style::Style::default());
        buf.set_string(2, 1, "second line", ratatui::style::Style::default());
        buf.set_string(2, 2, "third line", ratatui::style::Style::default());

        assert_eq!(extract_selection_from_buffer(&buf, (2, 0), (6, 0)), "hello");
        // Reverse drag order works identically.
        assert_eq!(extract_selection_from_buffer(&buf, (12, 0), (8, 0)), "world");
        // Multi-line drag spans full inner rows and trims trailing whitespace.
        assert_eq!(
            extract_selection_from_buffer(&buf, (8, 0), (6, 2)),
            "world\n  second line\n  third"
        );
    }

    #[test]
    fn decstbm_scroll_shifts_prev_buffer_and_emits_vt102_sequences() {
        let area = Rect::new(0, 0, 6, 6);
        let region = Rect::new(0, 1, 6, 4);
        assert!(can_scroll_region(area, ScrollHint { rect: region, delta: 1 }));
        assert!(!can_scroll_region(area, ScrollHint { rect: region, delta: 2 }));
        assert_eq!(
            decstbm_shift_seq(region, 1),
            "\x1b[0m\x1b[2;5r\x1b[2;1H\x1b[1L\x1b[r"
        );
        assert_eq!(
            decstbm_shift_seq(region, -1),
            "\x1b[0m\x1b[2;5r\x1b[2;1H\x1b[1M\x1b[r"
        );

        // Shift content down by 1 (scroll up toward older lines): row 1 cleared, rows 1..4 shift to 2..5.
        let mut buf = Buffer::with_lines(["HDR   ", "row 1 ", "row 2 ", "row 3 ", "row 4 ", "FTR   "]);
        shift_buffer_rows(&mut buf, region.top(), region.bottom(), 1);
        assert_eq!(
            buf,
            Buffer::with_lines(["HDR   ", "      ", "row 1 ", "row 2 ", "row 3 ", "FTR   "])
        );

        // Shift content up by 1 (scroll down toward newer lines): row 4 cleared, rows 2..5 shift to 1..4.
        let mut buf2 = Buffer::with_lines(["HDR   ", "row 1 ", "row 2 ", "row 3 ", "row 4 ", "FTR   "]);
        shift_buffer_rows(&mut buf2, region.top(), region.bottom(), -1);
        assert_eq!(
            buf2,
            Buffer::with_lines(["HDR   ", "row 2 ", "row 3 ", "row 4 ", "      ", "FTR   "])
        );

        // Zero-width terminal never attempts a scroll-region shift.
        assert!(!can_scroll_region(
            Rect::new(0, 0, 0, 6),
            ScrollHint { rect: Rect::new(0, 1, 0, 4), delta: 1 }
        ));

        // Wide CJK cells + styled background rows shift intact without corrupting skip cells.
        let mut wide = Buffer::empty(Rect::new(0, 0, 6, 4));
        let bg = ratatui::style::Style::new().bg(ratatui::style::Color::Rgb(20, 20, 20));
        wide.set_string(0, 1, "你好ab", bg);
        wide.set_string(0, 2, "世界cd", bg);
        shift_buffer_rows(&mut wide, 0, 4, 1);
        assert_eq!(wide[(0, 2)].symbol(), "你");
        assert_eq!(wide[(2, 2)].symbol(), "好");
        assert_eq!(wide[(4, 2)].symbol(), "a");
        assert_eq!(wide[(0, 2)].bg, ratatui::style::Color::Rgb(20, 20, 20));
        assert_eq!(wide[(0, 0)].symbol(), " ");
        assert_eq!(wide[(0, 0)].bg, ratatui::style::Color::Reset);
    }
}
