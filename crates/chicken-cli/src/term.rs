//! The one terminal writer. Frames are diffed by ratatui inside a synchronized update; what
//! ratatui can't express (OSC 8 links, Kitty/iTerm2 images) is written after the diff in the
//! same update.
//!
//! Mouse reporting is button-press only (`?1000`, SGR `?1006`), so the wheel scrolls the
//! transcript while drags stay with the terminal: hold Shift (Option in iTerm2 and
//! Terminal.app) to select text natively.
use crate::images::{self, Gallery, Graphics};
use crate::ui::{Canvas, Placement};
use crossterm::event::{DisableBracketedPaste, EnableBracketedPaste};
use crossterm::terminal::{BeginSynchronizedUpdate, EndSynchronizedUpdate};
use ratatui::DefaultTerminal;
use ratatui::layout::Rect;
use std::io::{self, Write as _};

const MOUSE_ON: &str = "\x1b[?1000h\x1b[?1006h";
const MOUSE_OFF: &str = "\x1b[?1006l\x1b[?1000l";

pub struct Term {
    term: DefaultTerminal,
    graphics: Graphics,
    /// Protocol images currently on screen, with the screen size they were placed at.
    placed: Vec<(Placement, Rect)>,
}

/// Restores the terminal however the app exits, panics included.
pub struct Restore;

impl Drop for Restore {
    fn drop(&mut self) {
        let mut out = io::stdout();
        if let Some(seq) = images::protocol_delete_all(Graphics::detect()) {
            let _ = out.write_all(seq.as_bytes());
        }
        let _ = out.write_all(MOUSE_OFF.as_bytes());
        let _ = crossterm::execute!(out, EndSynchronizedUpdate, DisableBracketedPaste);
        ratatui::restore();
    }
}

impl Term {
    /// Enter the alternate screen. Keep the returned guard alive for as long as the UI runs.
    pub fn enter(mouse: bool) -> io::Result<(Self, Restore)> {
        let term = ratatui::try_init()?;
        let restore = Restore;
        crossterm::execute!(io::stdout(), EnableBracketedPaste)?;
        if mouse {
            io::stdout().write_all(MOUSE_ON.as_bytes())?;
        }
        Ok((
            Self {
                term,
                graphics: Graphics::detect(),
                placed: Vec::new(),
            },
            restore,
        ))
    }

    pub fn graphics(&self) -> Graphics {
        self.graphics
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
            out.push_str(&format!(
                "\x1b7\x1b[{};{}H\x1b[0m\x1b]8;;{}\x1b\\{}\x1b]8;;\x1b\\\x1b8",
                link.y + 1,
                link.x + 1,
                link.url,
                link.text
            ));
        }
        let want: Vec<(Placement, Rect)> = placements.into_iter().map(|p| (p, area)).collect();
        if want != self.placed {
            // Delete placements that disappeared or changed path; keep image data in Kitty RAM
            // when the same (id, path) merely scrolled to a new row so reposition is instant.
            for (old, old_area) in &self.placed {
                let unchanged = want.iter().any(|(w, wa)| w == old && wa == old_area);
                let same_image_moved = self.graphics == Graphics::Kitty
                    && want
                        .iter()
                        .any(|(w, _)| w.id == old.id && w.path == old.path);
                if !unchanged
                    && !same_image_moved
                    && let Some(seq) = images::protocol_delete(self.graphics, old.id)
                {
                    out.push_str(&seq);
                }
            }
            let mut next_placed = Vec::with_capacity(want.len());
            for (p, a) in want {
                let already = self.placed.iter().any(|(old, oa)| old == &p && oa == &a);
                if already && self.graphics == Graphics::Kitty {
                    next_placed.push((p, a));
                    continue;
                }
                let same_uploaded = self.graphics == Graphics::Kitty
                    && self
                        .placed
                        .iter()
                        .any(|(old, _)| old.id == p.id && old.path == p.path);
                if same_uploaded
                    && let Some(seq) = images::protocol_reposition(
                        self.graphics,
                        p.id,
                        p.rect.x,
                        p.rect.y,
                        p.rect.width,
                        p.rect.height,
                    )
                {
                    out.push_str(&seq);
                    next_placed.push((p, a));
                    continue;
                }
                if let Some(thumb) = gallery.thumb(&p.path)
                    && let Some(seq) = images::protocol_image(
                        self.graphics,
                        p.id,
                        &thumb,
                        p.rect.x,
                        p.rect.y,
                        p.rect.width,
                        p.rect.height,
                    )
                {
                    out.push_str(&seq);
                    next_placed.push((p, a));
                }
            }
            self.placed = next_placed;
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
        io::stdout().write_all(MOUSE_ON.as_bytes())?;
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
