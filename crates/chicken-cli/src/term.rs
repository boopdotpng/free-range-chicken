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
use crossterm::terminal::{BeginSynchronizedUpdate, EndSynchronizedUpdate};
use ratatui::DefaultTerminal;
use ratatui::layout::Rect;
use std::io::{self, Write as _};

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
    term: DefaultTerminal,
    graphics: Graphics,
    mouse: bool,
    /// Protocol images currently on screen, with the screen size they were placed at.
    placed: Vec<(Placement, Rect)>,
    last_title: String,
    last_progress: Progress,
    last_progress_sent: std::time::Instant,
}

/// Idempotent full terminal restoration (used both on normal drop and in the panic hook).
pub fn restore_terminal() {
    let mut out = io::stdout();
    if let Some(seq) = images::protocol_delete_all(Graphics::detect()) {
        let _ = out.write_all(seq.as_bytes());
    }
    let _ = out.write_all(PROGRESS_CLEAR.as_bytes());
    let _ = out.write_all(b"\x1b]0;\x07");
    let _ = out.write_all(FOCUS_OFF.as_bytes());
    let _ = out.write_all(MOUSE_OFF.as_bytes());
    let _ = crossterm::execute!(
        out,
        EndSynchronizedUpdate,
        DisableBracketedPaste,
        crossterm::cursor::Show,
        crossterm::terminal::LeaveAlternateScreen
    );
    let _ = crossterm::terminal::disable_raw_mode();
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
        crossterm::terminal::enable_raw_mode()?;
        let restore = Restore;
        crossterm::execute!(
            io::stdout(),
            crossterm::terminal::EnterAlternateScreen,
            EnableBracketedPaste
        )?;
        let term =
            DefaultTerminal::new(ratatui::backend::CrosstermBackend::new(io::stdout()))?;
        let mut out = io::stdout();
        out.write_all(FOCUS_ON.as_bytes())?;
        if mouse {
            out.write_all(MOUSE_ON.as_bytes())?;
        }
        out.flush()?;
        Ok((
            Self {
                term,
                graphics: Graphics::detect(),
                mouse,
                placed: Vec::new(),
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

    pub fn graphics(&self) -> Graphics {
        self.graphics
    }

    /// Update the terminal window/tab title (OSC 0) and native progress indicator (OSC 9;4),
    /// emitting escapes only when either actually changes.
    pub fn set_chrome(&mut self, title: &str, progress: Progress) -> io::Result<()> {
        let clean_title: String = title.chars().filter(|c| !c.is_control()).collect();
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
        let clean: String = message.chars().filter(|c| !c.is_control()).collect();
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

    pub fn draw(&mut self, gallery: &Gallery, paint: impl FnOnce(Rect, &mut Canvas)) -> io::Result<()> {
        crossterm::execute!(io::stdout(), BeginSynchronizedUpdate)?;
        let mut links = Vec::new();
        let mut placements = Vec::new();
        let mut area = Rect::default();
        let result = self.term.draw(|frame| {
            area = frame.area();
            let mut canvas = Canvas::new(frame.buffer_mut());
            paint(area, &mut canvas);
            let cursor = canvas.cursor;
            links = std::mem::take(&mut canvas.links);
            placements = std::mem::take(&mut canvas.placements);
            if let Some(c) = cursor {
                frame.set_cursor_position(c);
            }
        });
        let mut out = String::new();
        // Links go out after every drawn frame: the diff may have rewritten their cells.
        for link in &links {
            let url: String = link.url.chars().filter(|c| !c.is_control()).collect();
            let text: String = link.text.chars().filter(|c| !c.is_control()).collect();
            out.push_str(&format!(
                "\x1b7\x1b[{};{}H\x1b[0m\x1b]8;;{}\x1b\\{}\x1b]8;;\x1b\\\x1b8",
                link.y + 1,
                link.x + 1,
                url,
                text
            ));
        }
        let mut want: Vec<_> = placements.into_iter().map(|p| (p, area)).collect();
        if want != self.placed {
            // Keep image data in Kitty RAM when the same (id, path) merely scrolled.
            let kitty = self.graphics == Graphics::Kitty;
            let uploaded = |list: &[(Placement, Rect)], p: &Placement| {
                kitty && list.iter().any(|(other, _)| other.id == p.id && other.path == p.path)
            };
            for (old, _) in &self.placed {
                if !uploaded(&want, old)
                    && let Some(seq) = images::protocol_delete(self.graphics, old.id)
                {
                    out.push_str(&seq);
                }
            }
            want.retain(|entry| {
                if kitty && self.placed.contains(entry) {
                    return true;
                }
                let (p, _) = entry;
                let Rect { x, y, width, height } = p.rect;
                if uploaded(&self.placed, p)
                    && let Some(seq) = images::protocol_reposition(self.graphics, p.id, x, y, width, height)
                {
                    out.push_str(&seq);
                    return true;
                }
                let Some(thumb) = gallery.thumb(&p.path) else { return false };
                let Some(seq) = images::protocol_image(self.graphics, p.id, &thumb, x, y, width, height)
                    else { return false };
                out.push_str(&seq);
                true
            });
            self.placed = want;
        }
        let mut stdout = io::stdout();
        stdout.write_all(out.as_bytes())?;
        crossterm::execute!(stdout, EndSynchronizedUpdate)?;
        result.map(|_| ())
    }

    /// Hand the terminal to another program (Vim) and take it back afterwards.
    pub async fn suspend<T>(&mut self, run: impl Future<Output = T>) -> io::Result<T> {
        let mut out = io::stdout();
        if !self.placed.is_empty() {
            self.placed.clear();
            if let Some(seq) = images::protocol_delete_all(self.graphics) {
                out.write_all(seq.as_bytes())?;
            }
        }
        out.write_all(PROGRESS_CLEAR.as_bytes())?;
        self.last_progress = Progress::Hidden;
        out.write_all(FOCUS_OFF.as_bytes())?;
        out.write_all(MOUSE_OFF.as_bytes())?;
        crossterm::execute!(out, DisableBracketedPaste, crossterm::cursor::Show)?;
        ratatui::try_restore()?;
        let result = run.await;
        crossterm::terminal::enable_raw_mode()?;
        crossterm::execute!(
            io::stdout(),
            crossterm::terminal::EnterAlternateScreen,
            EnableBracketedPaste
        )?;
        let mut out = io::stdout();
        out.write_all(FOCUS_ON.as_bytes())?;
        if self.mouse {
            out.write_all(MOUSE_ON.as_bytes())?;
        }
        out.flush()?;
        // Start with an empty diff buffer. Terminal::clear asks the TTY for a cursor
        // position, which can block over SSH or consume input meant for the composer.
        self.term =
            DefaultTerminal::new(ratatui::backend::CrosstermBackend::new(io::stdout()))?;
        Ok(result)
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

/// Query the terminal's current color scheme (DSR `?996n`, supported by Ghostty/Kitty/WezTerm)
/// and background RGB color (OSC 11, supported by nearly all modern terminals) with a short
/// non-blocking timeout so unsupported or slow terminals never stall startup.
#[cfg(unix)]
fn query_terminal_light_mode() -> Option<bool> {
    use std::io::Read as _;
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
    let mut stdin = io::stdin();
    let mut tmp = [0u8; 64];
    loop {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            break;
        }
        let mut pfd = libc::pollfd {
            fd: 0,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: valid pollfd pointing to stdin fd 0.
        let rc = unsafe {
            libc::poll(&mut pfd, 1, rem.as_millis().min(timeout_ms as u128) as libc::c_int)
        };
        if rc <= 0 {
            break;
        }
        let Ok(n) = stdin.read(&mut tmp) else { break };
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(light) = parse_terminal_theme_reply(&buf) {
            // If the terminal answered both probes already, don't wait for a third.
            // Otherwise drain the other reply so it doesn't leak into `EventStream`.
            let drain_until = Instant::now() + Duration::from_millis(drain_ms);
            while !both_theme_replies(&buf) && Instant::now() < drain_until {
                let mut pfd = libc::pollfd {
                    fd: 0,
                    events: libc::POLLIN,
                    revents: 0,
                };
                let rc = unsafe { libc::poll(&mut pfd, 1, 5) };
                if rc <= 0 {
                    break;
                }
                let n = stdin.read(&mut tmp).unwrap_or(0);
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
            }
            return Some(light);
        }
    }
    parse_terminal_theme_reply(&buf)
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
    for row in selection_rows(buf.area, a, b) {
        let start = text.len();
        for col in row.x..row.right() {
            text.push_str(buf[(col, row.y)].symbol());
        }
        text.truncate(start + text[start..].trim_end().len());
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
}
