//! Image attachments in the terminal: clipboard and pasted-path intake, decoding off the input
//! path, and drawing. Unicode half blocks work everywhere (SSH, tmux); Kitty graphics and iTerm2
//! inline images are layered on top for previews where the terminal supports them.
use anyhow::{Context, Result, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use image::{RgbaImage, imageops::FilterType};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::mpsc::UnboundedSender;

pub const BORDER: Color = Color::Rgb(118, 113, 106);
/// Longest side kept for halfblock fallback rendering (5x any thumbnail, fast to downscale).
const HALFBLOCK_MAX_PX: u32 = 360;
/// Longest side kept for Retina protocol images (Kitty/iTerm2).
const PROTOCOL_MAX_PX: u32 = 2048;
/// Already-PNG files at or below this byte size are sent directly to Kitty/iTerm2 without
/// re-encoding on the CPU.
const RAW_PNG_PASSTHROUGH_BYTES: usize = 1_500_000;

pub fn mime_for(path: &Path) -> Option<&'static str> {
    chicken_core::broker::image_mime_for_path(path)
}

/// A decoded image prepared off the UI thread: a small RGBA buffer for halfblocks plus
/// pre-encoded Retina PNG base64 for Kitty/iTerm2 so `Term::draw` never resizes or encodes
/// PNGs on the main thread.
pub struct Thumb {
    pub img: RgbaImage,
    pub width: u32,
    pub height: u32,
    pub protocol_png_b64: String,
    pub protocol_png_len: usize,
}

pub fn load(path: &Path, data_base64: Option<&str>) -> Result<Thumb> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) => match data_base64 {
            Some(data) => BASE64.decode(data)?,
            None => return Err(e).with_context(|| path.display().to_string()),
        },
    };
    let is_png = bytes.starts_with(b"\x89PNG\r\n\x1a\n");
    let decoded = image::load_from_memory(&bytes)?;
    let (width, height) = (decoded.width(), decoded.height());

    // Pre-encode protocol PNG once off the UI thread. Reuse original PNG bytes directly when
    // already reasonably sized; otherwise downscale and encode with fast PNG compression.
    let (protocol_png_b64, protocol_png_len) =
        if is_png && bytes.len() <= RAW_PNG_PASSTHROUGH_BYTES && width.max(height) <= 2400 {
            let len = bytes.len();
            (BASE64.encode(&bytes), len)
        } else {
            let proto = if width.max(height) > PROTOCOL_MAX_PX {
                decoded.resize(PROTOCOL_MAX_PX, PROTOCOL_MAX_PX, FilterType::Triangle)
            } else {
                decoded.clone()
            };
            let rgba = proto.to_rgba8();
            let mut png = Vec::new();
            let encoder = image::codecs::png::PngEncoder::new_with_quality(
                &mut png,
                image::codecs::png::CompressionType::Fast,
                image::codecs::png::FilterType::NoFilter,
            );
            use image::ImageEncoder as _;
            encoder.write_image(
                rgba.as_raw(),
                rgba.width(),
                rgba.height(),
                image::ExtendedColorType::Rgba8,
            )?;
            let len = png.len();
            (BASE64.encode(&png), len)
        };

    let small = if width.max(height) > HALFBLOCK_MAX_PX {
        decoded.resize(HALFBLOCK_MAX_PX, HALFBLOCK_MAX_PX, FilterType::Triangle)
    } else {
        decoded
    };
    Ok(Thumb {
        img: small.to_rgba8(),
        width,
        height,
        protocol_png_b64,
        protocol_png_len,
    })
}

/// Cells for an image fitted inside `max_cols` x `max_rows`, aspect preserved. A half-block
/// cell shows 1x2 pixels, and cells are about twice as tall as wide, so pixels stay square.
/// Small images are not enlarged past one cell per pixel column.
pub fn fit(width: u32, height: u32, max_cols: u16, max_rows: u16) -> (u16, u16) {
    let (w, h) = (width.max(1) as f64, height.max(1) as f64);
    let scale = (max_cols as f64 / w).min(max_rows as f64 * 2. / h).min(1.);
    let cols = (w * scale).round().clamp(1., max_cols.max(1) as f64);
    let rows = (h * scale / 2.).ceil().clamp(1., max_rows.max(1) as f64);
    (cols as u16, rows as u16)
}

/// Upper half block: foreground is the top pixel, background the bottom one.
pub fn halfblocks(img: &RgbaImage, cols: u16, rows: u16) -> Vec<Line<'static>> {
    let small = image::imageops::resize(
        img,
        cols.max(1) as u32,
        rows.max(1) as u32 * 2,
        FilterType::Triangle,
    );
    let color = |x, y| {
        let p = small.get_pixel(x, y).0;
        (p[3] >= 128).then(|| Color::Rgb(p[0], p[1], p[2]))
    };
    (0..rows as u32)
        .map(|y| {
            Line::from(
                (0..cols as u32)
                    .map(|x| match (color(x, y * 2), color(x, y * 2 + 1)) {
                        (Some(top), Some(bottom)) => {
                            Span::styled("▀", Style::new().fg(top).bg(bottom))
                        }
                        (Some(top), None) => Span::styled("▀", Style::new().fg(top)),
                        (None, Some(bottom)) => Span::styled("▄", Style::new().fg(bottom)),
                        (None, None) => Span::raw(" "),
                    })
                    .collect::<Vec<_>>(),
            )
        })
        .collect()
}

/// A light rounded frame around rows that are `cols` wide.
pub fn boxed(inner: Vec<Line<'static>>, cols: u16, indent: usize) -> Vec<Line<'static>> {
    let pad = " ".repeat(indent);
    let edge = "─".repeat(cols as usize);
    let mut out = vec![Line::from(vec![
        Span::raw(pad.clone()),
        Span::styled(format!("╭{edge}╮"), BORDER),
    ])];
    for line in inner {
        let mut spans = vec![Span::raw(pad.clone()), Span::styled("│", BORDER)];
        spans.extend(line.spans);
        spans.push(Span::styled("│", BORDER));
        out.push(Line::from(spans));
    }
    out.push(Line::from(vec![
        Span::raw(pad),
        Span::styled(format!("╰{edge}╯"), BORDER),
    ]));
    out
}

/// A framed thumbnail, or a framed note while loading or after a failure.
/// When `blank_interior` is true (Kitty/iTerm2 will paint a real protocol image over the box),
/// skips halfblock downscaling entirely so drawing costs virtually zero CPU.
pub fn framed(
    thumb: Option<&Thumb>,
    note: &str,
    max_cols: u16,
    max_rows: u16,
    indent: usize,
) -> Vec<Line<'static>> {
    framed_with(thumb, note, max_cols, max_rows, indent, false)
}

pub fn framed_with(
    thumb: Option<&Thumb>,
    note: &str,
    max_cols: u16,
    max_rows: u16,
    indent: usize,
    blank_interior: bool,
) -> Vec<Line<'static>> {
    match thumb {
        Some(t) => {
            let (cols, rows) = fit(t.width, t.height, max_cols, max_rows);
            let inner = if blank_interior {
                let blank = " ".repeat(cols as usize);
                (0..rows).map(|_| Line::raw(blank.clone())).collect()
            } else {
                halfblocks(&t.img, cols, rows)
            };
            boxed(inner, cols, indent)
        }
        None => {
            let cols = (unicode_width::UnicodeWidthStr::width(note) as u16 + 2).min(max_cols);
            let text: String = note.chars().take(cols.saturating_sub(2) as usize).collect();
            let fill = cols as usize - 1 - unicode_width::UnicodeWidthStr::width(text.as_str());
            boxed(
                vec![Line::from(Span::styled(
                    format!(" {text}{}", " ".repeat(fill)),
                    BORDER,
                ))],
                cols,
                indent,
            )
        }
    }
}

#[derive(Clone)]
pub enum Slot {
    Loading,
    Ready(Arc<Thumb>),
    Failed(String),
}

pub enum Loaded {
    Thumb(PathBuf, Result<Arc<Thumb>, String>),
    /// A clipboard image saved to this path, or why there was none.
    Clipboard(Result<PathBuf, String>),
}

/// Decoded thumbnails by path. Decoding runs on the blocking pool; results come back as
/// `Loaded` messages so the UI owner stays the only writer. Requests take `&self` so drawing
/// can ask for exactly the images on screen.
pub struct Gallery {
    slots: RefCell<HashMap<PathBuf, Slot>>,
    tx: UnboundedSender<Loaded>,
}

impl Gallery {
    pub fn new(tx: UnboundedSender<Loaded>) -> Self {
        Self {
            slots: RefCell::default(),
            tx,
        }
    }

    pub fn request(&self, path: &Path, data_base64: Option<&str>) {
        if self.slots.borrow().contains_key(path) {
            return;
        }
        self.slots
            .borrow_mut()
            .insert(path.to_owned(), Slot::Loading);
        let data_base64 = data_base64.map(str::to_owned);
        let tx = self.tx.clone();
        let path = path.to_owned();
        tokio::task::spawn_blocking(move || {
            let result = load(&path, data_base64.as_deref())
                .map(Arc::new)
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(Loaded::Thumb(path, result));
        });
    }

    pub fn finish(&self, path: PathBuf, result: Result<Arc<Thumb>, String>) {
        self.slots.borrow_mut().insert(
            path,
            match result {
                Ok(t) => Slot::Ready(t),
                Err(e) => Slot::Failed(e),
            },
        );
    }

    pub fn get(&self, path: &Path) -> Option<Slot> {
        self.slots.borrow().get(path).cloned()
    }

    /// Changes when the slot does, for layout caches.
    pub fn tag(&self, path: &Path) -> u8 {
        match self.slots.borrow().get(path) {
            None => 0,
            Some(Slot::Loading) => 1,
            Some(Slot::Ready(_)) => 2,
            Some(Slot::Failed(_)) => 3,
        }
    }

    pub fn thumb(&self, path: &Path) -> Option<Arc<Thumb>> {
        match self.slots.borrow().get(path) {
            Some(Slot::Ready(t)) => Some(t.clone()),
            _ => None,
        }
    }

    pub fn read_clipboard(&self, dest: PathBuf) {
        let tx = self.tx.clone();
        tokio::task::spawn_blocking(move || {
            let result = clipboard_image(&dest).map_err(|e| format!("{e:#}"));
            let _ = tx.send(Loaded::Clipboard(result));
        });
    }
}

/// Save the clipboard's image to `dest`, using the SSH bridge (`chicken ssh`) when connected
/// remotely, else the local OS clipboard.
fn clipboard_image(dest: &Path) -> Result<PathBuf> {
    if crate::bridge::has_bridge() {
        return crate::bridge::fetch_clipboard_image(dest);
    }
    read_local_clipboard_image(dest)
}

/// Save this machine's local clipboard image to `dest`, or return the image file copied in Finder.
pub fn read_local_clipboard_image(dest: &Path) -> Result<PathBuf> {
    use std::process::{Command, Stdio};
    if cfg!(target_os = "macos") {
        // One osascript call checks for a Finder-copied file URL first, else writes clipboard PNG
        // straight to `dest` (avoids paying osascript startup twice).
        let escaped = dest
            .display()
            .to_string()
            .replace('\\', "\\\\")
            .replace('"', "\\\"");
        let script = format!(
            "try\n\
               return \"FILE:\" & (POSIX path of (the clipboard as «class furl»))\n\
             end try\n\
             set f to open for access (POSIX file \"{escaped}\") with write permission\n\
             try\n\
               write (the clipboard as «class PNGf») to f\n\
               close access f\n\
               return \"PNG\"\n\
             on error e\n\
               close access f\n\
               error e\n\
             end try"
        );
        let out = Command::new("osascript")
            .args(["-e", &script])
            .stderr(Stdio::null())
            .output()?;
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stdout = stdout.trim();
        if out.status.success()
            && let Some(p) = stdout.strip_prefix("FILE:")
        {
            let path = PathBuf::from(p);
            if mime_for(&path).is_some() && path.is_file() {
                return Ok(path);
            }
        }
        let ok = out.status.success()
            && stdout == "PNG"
            && std::fs::metadata(dest).is_ok_and(|m| m.len() > 8);
        if !ok {
            let _ = std::fs::remove_file(dest);
            bail!("no image in the clipboard");
        }
        return Ok(dest.to_owned());
    }
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
    let out = if wayland {
        Command::new("wl-paste")
            .args(["--no-newline", "--type", "image/png"])
            .stderr(Stdio::null())
            .output()
    } else {
        Command::new("xclip")
            .args(["-selection", "clipboard", "-t", "image/png", "-o"])
            .stderr(Stdio::null())
            .output()
    }
    .context(if wayland {
        "wl-paste is not installed"
    } else {
        "xclip is not installed"
    })?;
    if !out.status.success() || !out.stdout.starts_with(b"\x89PNG") {
        bail!("no image in the clipboard");
    }
    std::fs::write(dest, &out.stdout)?;
    Ok(dest.to_owned())
}

/// A paste that consists only of existing image paths: dropped files arrive as paths, often
/// quoted or with backslash-escaped spaces, several separated by spaces, or as file:// URLs.
pub fn pasted_image_paths(text: &str, cwd: &Path) -> Option<Vec<PathBuf>> {
    let text = text.trim();
    if text.is_empty() || text.len() > 8192 {
        return None;
    }
    // A single path containing plain spaces (e.g. a screenshot name) pasted unquoted.
    if let Some(path) = existing_image(text, cwd) {
        return Some(vec![path]);
    }
    let paths: Option<Vec<_>> = split_words(text)?
        .iter()
        .map(|w| existing_image(w, cwd))
        .collect();
    paths.filter(|p| !p.is_empty())
}

fn existing_image(word: &str, cwd: &Path) -> Option<PathBuf> {
    let word = match word.strip_prefix("file://") {
        Some(rest) => percent_decode(rest)?,
        None => word.to_owned(),
    };
    let path = match word.strip_prefix("~/") {
        Some(rest) => std::env::var_os("HOME").map(|h| PathBuf::from(h).join(rest))?,
        None => cwd.join(&word),
    };
    (mime_for(&path).is_some() && path.is_file()).then_some(path)
}

fn percent_decode(s: &str) -> Option<String> {
    let mut out = Vec::new();
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            out.push(u8::from_str_radix(s.get(i + 1..i + 3)?, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Shell-style words: quotes and backslash escapes. None for unbalanced quotes.
fn split_words(text: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quote = None;
    let mut in_word = false;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (None, '\\') => {
                word.push(chars.next()?);
                in_word = true;
            }
            (None, '\'' | '"') => {
                quote = Some(c);
                in_word = true;
            }
            (Some(q), c) if c == q => quote = None,
            (None, c) if c.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut word));
                    in_word = false;
                }
            }
            (_, c) => {
                word.push(c);
                in_word = true;
            }
        }
    }
    if quote.is_some() {
        return None;
    }
    if in_word {
        words.push(word);
    }
    Some(words)
}

/// Where pasted images are kept: the session's attachments directory when writable.
pub fn attachment_path(dir: &Path, n: usize, ext: &str) -> PathBuf {
    let dir = if std::fs::create_dir_all(dir).is_ok() {
        dir.to_owned()
    } else {
        let tmp = std::env::temp_dir().join("chicken-attachments");
        let _ = std::fs::create_dir_all(&tmp);
        tmp
    };
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S%3f");
    dir.join(format!("paste-{stamp}-{n}.{ext}"))
}

pub fn encode_attachment(
    chip: &chicken_view::draft::ImageChip,
) -> Result<chicken_core::types::ImageAttachment> {
    let bytes = std::fs::read(&chip.src).with_context(|| chip.src.display().to_string())?;
    Ok(chicken_core::types::ImageAttachment {
        path: chip.saved.display().to_string(),
        mime_type: chip.mime.into(),
        data_base64: BASE64.encode(bytes),
        label: Some(format!("Image #{}", chip.n)),
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Graphics {
    Halfblocks,
    Kitty,
    Iterm,
}

impl Graphics {
    /// From the environment; `CHICKEN_IMAGES=halfblocks|kitty|iterm` overrides. Multiplexers
    /// swallow graphics escapes, so they fall back to half blocks.
    pub fn detect() -> Self {
        let var = |k| std::env::var(k).unwrap_or_default();
        match var("CHICKEN_IMAGES").as_str() {
            "kitty" => return Self::Kitty,
            "iterm" => return Self::Iterm,
            "halfblocks" | "off" => return Self::Halfblocks,
            _ => {}
        }
        if !var("TMUX").is_empty() || !var("STY").is_empty() || var("TERM").starts_with("screen") {
            return Self::Halfblocks;
        }
        let program = var("TERM_PROGRAM");
        let term = var("TERM");
        let ssh_gfx = var("CHICKEN_SSH_GRAPHICS");
        if !var("KITTY_WINDOW_ID").is_empty()
            || term.contains("kitty")
            || term.contains("ghostty")
            || program == "ghostty"
            || ssh_gfx == "kitty"
        {
            Self::Kitty
        } else if program == "iTerm.app"
            || program == "WezTerm"
            || var("LC_TERMINAL") == "iTerm2"
            || ssh_gfx == "iterm"
        {
            Self::Iterm
        } else {
            Self::Halfblocks
        }
    }
}

/// Escape sequences placing a pre-encoded `Thumb` over a cell rectangle, with the cursor
/// saved and restored. Does zero image resizing or PNG encoding on the UI thread.
pub fn protocol_image(
    kind: Graphics,
    id: u32,
    thumb: &Thumb,
    x: u16,
    y: u16,
    cols: u16,
    rows: u16,
) -> Option<String> {
    if kind == Graphics::Halfblocks || cols == 0 || rows == 0 {
        return None;
    }
    let data = thumb.protocol_png_b64.as_str();
    let mut out = format!("\x1b7\x1b[{};{}H", y + 1, x + 1);
    match kind {
        Graphics::Halfblocks => return None,
        Graphics::Kitty => {
            let chunks: Vec<_> = data.as_bytes().chunks(4096).collect();
            for (i, chunk) in chunks.iter().enumerate() {
                let more = (i + 1 < chunks.len()) as u8;
                let chunk = std::str::from_utf8(chunk).ok()?;
                if i == 0 {
                    out.push_str(&format!(
                        "\x1b_Ga=T,f=100,q=2,C=1,i={id},p=1,c={cols},r={rows},m={more};{chunk}\x1b\\"
                    ));
                } else {
                    out.push_str(&format!("\x1b_Gm={more};{chunk}\x1b\\"));
                }
            }
        }
        Graphics::Iterm => out.push_str(&format!(
            "\x1b]1337;File=inline=1;size={};width={cols};height={rows};preserveAspectRatio=1:{data}\x07",
            thumb.protocol_png_len
        )),
    }
    out.push_str("\x1b8");
    Some(out)
}

/// Reposition an already-uploaded Kitty image (`a=p`) without re-transmitting PNG bytes.
pub fn protocol_reposition(
    kind: Graphics,
    id: u32,
    x: u16,
    y: u16,
    cols: u16,
    rows: u16,
) -> Option<String> {
    if kind != Graphics::Kitty || cols == 0 || rows == 0 {
        return None;
    }
    Some(format!(
        "\x1b_Ga=d,d=i,i={id},p=1,q=2\x1b\\\x1b7\x1b[{};{}H\x1b_Ga=p,C=1,i={id},p=1,c={cols},r={rows},q=2\x1b\\\x1b8",
        y + 1,
        x + 1
    ))
}

/// Remove a Kitty placement and its data. iTerm2 images are plain cells that the next diff
/// overwrites, because the half-block fallback under them always differs from what replaces it.
pub fn protocol_delete(kind: Graphics, id: u32) -> Option<String> {
    (kind == Graphics::Kitty).then(|| format!("\x1b_Ga=d,d=I,i={id},q=2\x1b\\"))
}

/// Remove all Kitty graphics placements (used on exit or suspend).
pub fn protocol_delete_all(kind: Graphics) -> Option<String> {
    (kind == Graphics::Kitty).then(|| "\x1b_Ga=d,d=A,q=2\x1b\\".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_preserves_aspect_and_caps() {
        // 1600x900 into 36x8: height-bound, 16 rows of pixels -> 8 rows, 28 cols.
        assert_eq!(fit(1600, 900, 36, 8), (28, 8));
        // Wide image: width-bound.
        assert_eq!(fit(4000, 500, 36, 8), (36, 3));
        // Tiny images are not blown up.
        assert_eq!(fit(10, 6, 36, 8), (10, 3));
        assert_eq!(fit(0, 0, 36, 8), (1, 1));
    }

    #[test]
    fn halfblocks_have_requested_size() {
        let img = RgbaImage::from_pixel(50, 40, image::Rgba([200, 10, 10, 255]));
        let lines = halfblocks(&img, 12, 5);
        assert_eq!(lines.len(), 5);
        assert!(lines.iter().all(|l| l.width() == 12));
        assert_eq!(lines[0].spans[0].style.fg, Some(Color::Rgb(200, 10, 10)));
        let framed = boxed(lines, 12, 4);
        assert_eq!(framed.len(), 7);
        assert!(framed.iter().all(|l| l.width() == 18));
    }

    #[test]
    fn detects_pasted_paths() {
        let dir = tempfile::tempdir().unwrap();
        let spaced = dir.path().join("Screen Shot 1.png");
        let plain = dir.path().join("b.jpg");
        std::fs::write(&spaced, b"x").unwrap();
        std::fs::write(&plain, b"x").unwrap();
        std::fs::write(dir.path().join("notes.txt"), b"x").unwrap();
        let cwd = dir.path();
        let s = spaced.display().to_string();
        assert_eq!(pasted_image_paths(&s, cwd), Some(vec![spaced.clone()]));
        assert_eq!(
            pasted_image_paths(&format!("'{s}' "), cwd),
            Some(vec![spaced.clone()])
        );
        assert_eq!(
            pasted_image_paths(&format!("{} b.jpg", s.replace(' ', "\\ ")), cwd),
            Some(vec![spaced.clone(), plain.clone()])
        );
        assert_eq!(
            pasted_image_paths(&format!("file://{}", s.replace(' ', "%20")), cwd),
            Some(vec![spaced])
        );
        assert_eq!(pasted_image_paths("notes.txt", cwd), None);
        assert_eq!(pasted_image_paths("b.jpg and some words", cwd), None);
        assert_eq!(pasted_image_paths("missing.png", cwd), None);
        assert_eq!(pasted_image_paths("", cwd), None);
    }

    #[test]
    fn protocol_images_emit_retina_kitty_and_iterm_sequences() {
        let thumb = Thumb {
            img: RgbaImage::from_pixel(40, 30, image::Rgba([220, 180, 90, 255])),
            width: 1200,
            height: 800,
            protocol_png_b64: "iVBORw0KGgo=".into(),
            protocol_png_len: 8,
        };
        let kitty = protocol_image(Graphics::Kitty, 0xC500, &thumb, 5, 3, 24, 8).unwrap();
        assert!(kitty.starts_with("\x1b7\x1b[4;6H\x1b_Ga=T,f=100,q=2,C=1,i=50432,p=1,c=24,r=8,"));
        assert!(kitty.ends_with("\x1b8"));
        let moved = protocol_reposition(Graphics::Kitty, 0xC500, 5, 2, 24, 8).unwrap();
        assert!(moved.contains("a=d,d=i,i=50432,p=1"));
        assert!(moved.contains("a=p,C=1,i=50432,p=1,c=24,r=8"));
        let iterm = protocol_image(Graphics::Iterm, 0xC500, &thumb, 5, 3, 24, 8).unwrap();
        assert!(iterm.contains("\x1b]1337;File=inline=1;"));
        assert!(iterm.contains("width=24;height=8;preserveAspectRatio=1:"));
        assert_eq!(protocol_image(Graphics::Halfblocks, 1, &thumb, 0, 0, 10, 5), None);
        assert_eq!(
            protocol_delete_all(Graphics::Kitty).as_deref(),
            Some("\x1b_Ga=d,d=A,q=2\x1b\\")
        );
    }
}
