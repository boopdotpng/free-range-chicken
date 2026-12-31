//! Math, typeset by the terminal.
//!
//! Terminals with the math protocol (our Ghostty build) draw LaTeX themselves. We register a
//! formula's source under an ID and print ordinary cells that each name one tile of it, so the
//! transcript scrolls, clips, fades and selects formulas like any other text. The protocol is
//! documented in Ghostty's `src/terminal/apc/math.zig`. Elsewhere the source is shown.
use base64::Engine as _;
use ratatui::buffer::Buffer;
use ratex_layout::{LayoutOptions, layout, to_display_list, validate_layout};
use ratex_types::math_style::MathStyle;
use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{LazyLock, Mutex};

/// Asks whether the terminal draws math, then for its device attributes. Every terminal
/// answers the second, so its reply means the first isn't coming.
pub const PROBE: &str = "\x1b_2211;s\x1b\\\x1b[c";
const SUPPORTED: &str = "\x1b_2211;s;v=1";

const TILE: char = '\u{102211}';
const DIGIT: u32 = 0xE0100;
const BASE: u32 = 240;
const MAX_SOURCE: usize = 4096;
/// An em is this many columns wide, whatever the font.
const EM_COLS: f64 = 2.;
/// Below this scale a formula is harder to read than its source.
const MIN_SCALE: f64 = 0.6;
/// How much an inline formula may shrink to save a column that would mostly be a gap.
const SNUG: f64 = 0.87;
/// How many formulas we count on the terminal remembering. It keeps 1024.
const MAX_LIVE: usize = 1000;
/// How many measurements to remember.
const MAX_SIZES: usize = 8192;
/// Stands in for the nth formula while Markdown is parsed.
const MARK: u32 = 0xF0000;
const MAX_MARKS: usize = 0x1000;

static ENABLED: AtomicBool = AtomicBool::new(false);
/// Cell height over cell width, in thousandths.
static ASPECT: AtomicU32 = AtomicU32::new(2000);
static STORE: LazyLock<Mutex<Store>> = LazyLock::new(Mutex::default);

#[derive(Default)]
struct Store {
    /// Natural width and height in ems, `None` if it isn't valid math.
    sizes: HashMap<(String, bool), Option<(f64, f64)>>,
    ids: HashMap<Formula, u32>,
    formulas: HashMap<u32, Formula>,
    next: u32,
    /// The unfinished formula last shown: its source so far, and what was typeset.
    partial: Option<(String, String)>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct Formula {
    src: String,
    /// On rows of its own rather than in a line of text.
    display: bool,
    cols: u8,
    rows: u8,
}

fn store() -> std::sync::MutexGuard<'static, Store> {
    STORE.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn set_enabled(on: bool) {
    ENABLED.store(on, Ordering::Relaxed);
}

/// The reply to `PROBE`: `None` until it is complete.
pub fn parse_probe(reply: &[u8]) -> Option<bool> {
    let s = String::from_utf8_lossy(reply);
    let done = s
        .match_indices("\x1b[?")
        .any(|(i, p)| s[i + p.len()..].trim_start_matches(|c: char| c.is_ascii_digit() || c == ';').starts_with('c'));
    done.then(|| s.contains(SUPPORTED))
}

/// Note the size of a cell in pixels, which decides how many rows formulas need.
pub fn set_cell_size(width: f64, height: f64) {
    if width > 0. && height > 0. {
        let aspect = (height / width * 1000.).clamp(500., 5000.);
        ASPECT.store(aspect as u32, Ordering::Relaxed);
    }
}

fn size(store: &mut Store, src: &str, display: bool) -> Option<(f64, f64)> {
    let key = (src.to_owned(), display);
    if let Some(size) = store.sizes.get(&key) {
        return *size;
    }
    // Every step of a streamed formula ends up here.
    if store.sizes.len() >= MAX_SIZES {
        store.sizes.clear();
    }
    let size = measure(src, display);
    store.sizes.insert(key, size);
    size
}

fn measure(src: &str, display: bool) -> Option<(f64, f64)> {
    let style = if display { MathStyle::Display } else { MathStyle::Text };
    let measured = std::panic::catch_unwind(|| {
        let ast = ratex_parser::parser::parse(src).ok()?;
        let root = layout(&ast, &LayoutOptions::default().with_style(style));
        validate_layout(&root).ok()?;
        let list = to_display_list(&root);
        Some((list.width, list.height.max(0.) + list.depth.max(0.)))
    });
    let (w, h) = measured.ok()??;
    (w > 0. && h > 0. && w.is_finite() && h.is_finite()).then_some((w, h))
}

/// The rows of cells that show `src` in at most `max_cols` columns, or `None` to show the
/// source instead.
pub fn tiles(src: &str, max_cols: usize) -> Option<Vec<String>> {
    ENABLED.load(Ordering::Relaxed).then(|| place(src, true, max_cols)).flatten()
}

/// The cells that show `src` within a line of text, or `None` to show the source instead.
pub fn inline_tiles(src: &str, max_cols: usize) -> Option<String> {
    ENABLED.load(Ordering::Relaxed).then(|| place_inline(src, max_cols)).flatten()
}

fn place_inline(src: &str, max_cols: usize) -> Option<String> {
    let rows = place(src, false, max_cols).or_else(|| {
        // Display style is too tall for a line of text.
        let compact = src
            .replace("\\displaystyle", "\\textstyle")
            .replace("\\dfrac", "\\tfrac")
            .replace("\\limits", "\\nolimits");
        (compact != src).then(|| place(&compact, false, max_cols)).flatten()
    });
    rows?.into_iter().next()
}

fn place(src: &str, display: bool, max_cols: usize) -> Option<Vec<String>> {
    if src.len() > MAX_SOURCE {
        return None;
    }
    let mut store = store();
    let (w, h) = size(&mut store, src, display)?;
    let max = max_cols.min(BASE as usize) as f64;
    let aspect = ASPECT.load(Ordering::Relaxed) as f64 / 1000.;
    let mut scale = (max / (w * EM_COLS)).min(1.);
    if !display {
        // It has to fit the row the text is on.
        scale = scale.min(aspect / (h * EM_COLS));
    }
    if scale < MIN_SCALE {
        return None;
    }
    let natural = w * EM_COLS * scale;
    let snug = !display && natural.floor() >= natural * SNUG;
    let cols = if snug { natural.floor() } else { natural.ceil() }.clamp(1., max.max(1.));
    // The terminal shrinks what doesn't fit, so don't spend a row on a sliver.
    let rows = if display { (h * EM_COLS * scale / aspect - 0.08).ceil().max(1.) } else { 1. };
    if rows > BASE as f64 {
        return None;
    }
    let id = store.id(Formula { src: src.to_owned(), display, cols: cols as u8, rows: rows as u8 });
    let digit = |n: u32| char::from_u32(DIGIT + n).expect("digits are valid characters");
    Some(
        (0..rows as u32)
            .map(|r| {
                (0..cols as u32)
                    .flat_map(|c| [TILE, digit(r), digit(c), digit(id % BASE), digit(id / BASE)])
                    .collect()
            })
            .collect(),
    )
}

impl Store {
    fn id(&mut self, key: Formula) -> u32 {
        if let Some(id) = self.ids.get(&key) {
            return *id;
        }
        self.next = self.next % (BASE * BASE - 1) + 1;
        let id = self.next;
        if let Some(old) = self.formulas.insert(id, key.clone()) {
            self.ids.remove(&old);
        }
        self.ids.insert(key, id);
        id
    }
}

/// The formula and position a cell shows.
fn decode(symbol: &str) -> Option<(u32, u32, u32)> {
    // Nearly every cell fails on its first byte.
    let rest = symbol.strip_prefix(TILE)?;
    let mut digits = rest.chars().map(|c| (c as u32).checked_sub(DIGIT).filter(|d| *d < BASE));
    let mut next = || digits.next().flatten();
    let (row, col, lo, hi) = (next()?, next()?, next()?, next()?);
    Some((hi * BASE + lo, row, col))
}

/// Which formulas the terminal currently knows, oldest first.
#[derive(Default)]
pub struct Registered(VecDeque<u32>);

impl Registered {
    pub fn clear(&mut self) {
        self.0.clear();
    }

    /// Escapes that register the formulas in `buf` the terminal doesn't know. They must reach
    /// it no later than the cells do.
    pub fn sync(&mut self, buf: &Buffer) -> String {
        let mut out = String::new();
        let mut last = 0;
        for cell in &buf.content {
            let Some((id, _, _)) = decode(cell.symbol()) else { continue };
            if id == last {
                continue;
            }
            last = id;
            if self.0.contains(&id) {
                continue;
            }
            let store = store();
            let Some(Formula { src, display, cols, rows }) = store.formulas.get(&id) else { continue };
            let data = base64::engine::general_purpose::STANDARD.encode(src);
            let display = if *display { "d=1;" } else { "" };
            out.push_str(&format!("\x1b_2211;r;id={id};c={cols};r={rows};{display}{data}\x1b\\"));
            self.0.push_back(id);
            if self.0.len() > MAX_LIVE {
                self.0.pop_front();
            }
        }
        out
    }
}

/// Turns the tiles in copied rows back into LaTeX, once per formula.
#[derive(Default)]
pub struct Unrender {
    last: Option<(u32, u32, u32)>,
}

impl Unrender {
    /// The text a cell stands for.
    pub fn cell<'a>(&mut self, symbol: &'a str) -> Cow<'a, str> {
        if !symbol.starts_with(TILE) {
            return Cow::Borrowed(symbol);
        }
        let Some(tile @ (id, row, col)) = decode(symbol) else { return Cow::Borrowed("") };
        let inside = self.last.is_some_and(|(i, r, c)| i == id && (row, col) > (r, c));
        self.last = Some(tile);
        if inside {
            return Cow::Borrowed("");
        }
        match store().formulas.get(&id) {
            Some(f) if f.display => Cow::Owned(format!("$${}$$", f.src)),
            Some(f) => Cow::Owned(format!("${}$", f.src)),
            None => Cow::Borrowed(""),
        }
    }

    pub fn is_tile(symbol: &str) -> bool {
        symbol.starts_with(TILE)
    }
}

/// Math cut out of Markdown, whose own syntax would mangle it.
#[derive(Default)]
pub struct Extracted {
    blocks: Vec<Block>,
}

struct Block {
    src: String,
    /// The text it was written as, delimiters and all.
    raw: String,
    display: bool,
}

/// A run of text, or a formula.
pub enum Piece<'a> {
    Text(&'a str),
    Math(&'a str),
    /// A formula in a line of text: its LaTeX, and how it was written.
    Inline(&'a str, &'a str),
}

/// Whether `text` could have any math in it.
fn maybe(text: &str) -> bool {
    text.contains('$') || text.contains("\\[") || text.contains("\\(")
}

impl Extracted {
    /// Replace `\[…\]`, `$$…$$`, `\(…\)` and `$…$` outside of code with marks.
    pub fn take(text: &str) -> (Cow<'_, str>, Self) {
        let mut found = Self::default();
        if !maybe(text) {
            return (Cow::Borrowed(text), found);
        }
        let mut out = String::with_capacity(text.len());
        let mut pos = 0;
        while let Some(open) = find_open(text, pos) {
            let Some(end) = open.end.filter(|_| found.blocks.len() < MAX_MARKS) else {
                // Not closed: leave the delimiter alone and look after it.
                out.push_str(&text[pos..open.start + open.len]);
                pos = open.start + open.len;
                continue;
            };
            out.push_str(&text[pos..open.start]);
            out.push(char::from_u32(MARK + found.blocks.len() as u32).expect("private use"));
            found.blocks.push(Block {
                src: clean(&text[open.start + open.len..end - open.len]),
                raw: text[open.start..end].to_owned(),
                display: open.display,
            });
            pos = end;
        }
        out.push_str(&text[pos..]);
        (Cow::Owned(out), found)
    }

    fn get(&self, c: char) -> Option<&Block> {
        self.blocks.get((c as u32).checked_sub(MARK)? as usize)
    }

    /// Split text from the parser at its marks.
    pub fn pieces<'a>(&'a self, text: &'a str) -> Vec<Piece<'a>> {
        let mut out = Vec::new();
        let mut start = 0;
        if !self.blocks.is_empty() {
            for (i, c) in text.char_indices() {
                let Some(block) = self.get(c) else { continue };
                if start < i {
                    out.push(Piece::Text(&text[start..i]));
                }
                out.push(if block.display {
                    Piece::Math(&block.src)
                } else {
                    Piece::Inline(&block.src, &block.raw)
                });
                start = i + c.len_utf8();
            }
        }
        if start < text.len() {
            out.push(Piece::Text(&text[start..]));
        }
        out
    }

    /// Put back what was written, where a formula can't go.
    pub fn restore<'a>(&self, text: &'a str) -> Cow<'a, str> {
        if self.blocks.is_empty() || !text.contains(|c| self.get(c).is_some()) {
            return Cow::Borrowed(text);
        }
        let mut out = String::new();
        for c in text.chars() {
            match self.get(c) {
                Some(block) => out.push_str(&block.raw),
                None => out.push(c),
            }
        }
        Cow::Owned(out)
    }
}

/// While a message streams, close the formula that isn't finished so it can be shown as it
/// grows, or leave it out until there is something to show.
pub fn close_open(text: &str) -> Cow<'_, str> {
    if !maybe(text) {
        return Cow::Borrowed(text);
    }
    let mut pos = 0;
    while let Some(open) = find_open(text, pos) {
        let body = &text[open.start + open.len..];
        match open.end {
            Some(end) => pos = end,
            // Something this long, or with a paragraph break, was never a formula.
            None if !open.likely || body.len() > MAX_SOURCE || body.contains("\n\n") => {
                pos = open.start + open.len;
            }
            None => {
                let before = &text[..open.start];
                let delimiter = &text[open.start..open.start + open.len];
                let body = clean(body);
                // What follows a lone dollar sign could still be a shell variable.
                let unsure = open.len == 1
                    && (!body.contains(['\\', '^', '_', '=', '{'])
                        || body.chars().all(|c| c.is_ascii_uppercase() || c == '_'));
                let shown = if unsure {
                    None
                } else if ENABLED.load(Ordering::Relaxed) {
                    complete(&body, open.display)
                } else {
                    // The source is shown, so it only has to stay inside its delimiters.
                    let body = body.trim_end_matches(['\\', '$']).trim_end();
                    (!body.is_empty()).then(|| body.to_owned())
                };
                let Some(shown) = shown else { return Cow::Borrowed(before.trim_end()) };
                let close = match delimiter {
                    "\\[" => "\\]",
                    "\\(" => "\\)",
                    dollars => dollars,
                };
                return Cow::Owned(format!("{before}{delimiter}{shown}{close}"));
            }
        }
    }
    Cow::Borrowed(text)
}

/// Something open in LaTeX, and so what closes it.
#[derive(Clone)]
enum Group {
    /// An argument, with how many more its command takes after it.
    Brace(usize),
    Left,
    Env(String),
}

/// A place to cut a formula.
struct Cut {
    end: usize,
    groups: Vec<Group>,
    /// How many arguments the command before it still takes.
    args: usize,
}

/// Commands that take two arguments, which mean nothing with one.
const TWO_ARGS: [&str; 13] = [
    "frac", "dfrac", "tfrac", "cfrac", "binom", "dbinom", "tbinom", "stackrel", "overset",
    "underset", "textcolor", "colorbox", "raisebox",
];

/// How far back to look for a prefix that can be typeset.
const MAX_BACK: usize = 24;

/// Turn the beginning of a formula into one that can be typeset, by closing what is open and
/// leaving out what can't be shown yet.
fn complete(src: &str, display: bool) -> Option<String> {
    let mut found = None;
    'cuts: for Cut { end, groups, args } in cuts(src).into_iter().rev() {
        let head = src[..end].trim_end();
        let mut tail = "{}".repeat(args);
        for group in groups.iter().rev() {
            match group {
                Group::Brace(args) => tail.push_str(&format!("}}{}", "{}".repeat(*args))),
                Group::Left => tail.push_str("\\right."),
                Group::Env(name) => tail.push_str(&format!("\\end{{{name}}}")),
            }
        }
        // Any other command may still be waiting for an argument.
        for args in ["", "{}"] {
            let candidate = format!("{head}{args}{tail}");
            if size(&mut store(), &candidate, display).is_some() {
                found = Some(candidate);
                break 'cuts;
            }
        }
    }
    let mut store = store();
    if let Some(found) = found {
        store.partial = Some((src.to_owned(), found.clone()));
        return Some(found);
    }
    // Keep showing what there was rather than blinking.
    let (before, shown) = store.partial.as_ref()?;
    src.starts_with(before.as_str()).then(|| shown.clone())
}

/// The last places `src` can be cut without splitting a token, with the groups open there.
fn cuts(src: &str) -> VecDeque<Cut> {
    let bytes = src.as_bytes();
    let mut groups: Vec<Group> = Vec::new();
    let mut cuts = VecDeque::new();
    let mut args = 0usize;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                let letters = bytes[i + 1..].iter().take_while(|b| b.is_ascii_alphabetic()).count();
                let name = &src[i + 1..i + 1 + letters];
                i += 1 + letters;
                if letters == 0 {
                    // A one character command, like `\\` or `\{`.
                    let Some(c) = src[i..].chars().next() else { break };
                    i += c.len_utf8();
                } else if i == bytes.len() {
                    // The rest of its name may be on the way.
                    break;
                }
                args = args.saturating_sub(1);
                match name {
                    name if TWO_ARGS.contains(&name) => args = 2,
                    "left" | "right" => {
                        let Some(end) = delimiter(src, i) else { break };
                        i = end;
                        if name == "left" {
                            groups.push(Group::Left);
                        } else if matches!(groups.last(), Some(Group::Left)) {
                            groups.pop();
                        }
                    }
                    "begin" | "end" => {
                        let Some(len) = src[i..].find('}') else { break };
                        let env = src[i..i + len].trim_start().trim_start_matches('{');
                        i += len + 1;
                        if name == "begin" {
                            groups.push(Group::Env(env.to_owned()));
                        } else if matches!(groups.last(), Some(Group::Env(_))) {
                            groups.pop();
                        }
                    }
                    _ => {}
                }
            }
            b'{' => {
                groups.push(Group::Brace(args.saturating_sub(1)));
                args = 0;
                i += 1;
            }
            b'}' => {
                if let Some(Group::Brace(more)) = groups.last() {
                    args = *more;
                    groups.pop();
                }
                i += 1;
            }
            // Nothing to attach yet.
            b'^' | b'_' => {
                i += 1;
                continue;
            }
            b' ' => i += 1,
            _ => {
                args = args.saturating_sub(1);
                i += src[i..].chars().next().map_or(1, char::len_utf8);
            }
        }
        cuts.push_back(Cut { end: i, groups: groups.clone(), args });
        if cuts.len() > MAX_BACK {
            cuts.pop_front();
        }
    }
    cuts
}

/// The end of the delimiter that follows `\left` or `\right`.
fn delimiter(src: &str, from: usize) -> Option<usize> {
    let rest = src[from..].trim_start();
    let start = src.len() - rest.len();
    let Some(command) = rest.strip_prefix('\\') else {
        return Some(start + rest.chars().next()?.len_utf8());
    };
    let letters = command.bytes().take_while(u8::is_ascii_alphabetic).count();
    if letters == 0 {
        return Some(start + 1 + command.chars().next()?.len_utf8());
    }
    (letters < command.len()).then_some(start + 1 + letters)
}

struct Open {
    start: usize,
    /// Bytes in each delimiter.
    len: usize,
    display: bool,
    /// If it isn't closed, whether it still looks like math that will be.
    likely: bool,
    /// Past the closing delimiter.
    end: Option<usize>,
}

/// The next math delimiter at or after `from` that isn't in code. Dollar signs are also money
/// and shell variables, so those have to look like math.
fn find_open(text: &str, from: usize) -> Option<Open> {
    let bytes = text.as_bytes();
    let mut fence: Option<&str> = None;
    let mut at = 0;
    for line in text.split_inclusive('\n') {
        let (start, end) = (at, at + line.len());
        at = end;
        let body = line.trim_start();
        let ticks = ["```", "~~~"].into_iter().find(|f| body.starts_with(f));
        if let Some(open) = fence {
            if ticks == Some(open) {
                fence = None;
            }
            continue;
        }
        if ticks.is_some() {
            fence = ticks;
            continue;
        }
        let mut i = start;
        let mut lead = true;
        while i < end {
            match bytes[i] {
                b'`' => {
                    // Skip the code span, which may end on a later line.
                    let run = bytes[i..].iter().take_while(|b| **b == b'`').count();
                    let close = text[i + run..end].find(&text[i..i + run]);
                    i += run + close.map_or(0, |c| c + run);
                    lead = false;
                }
                b'\\' if bytes.get(i + 1) == Some(&b'[') && i >= from => {
                    let end = find_close(text, i, "\\]");
                    return Some(Open { start: i, len: 2, display: true, likely: true, end });
                }
                b'\\' if bytes.get(i + 1) == Some(&b'(') && i >= from => {
                    let end = find_close(text, i, "\\)")
                        .filter(|end| !text[i..*end].contains("\n\n"));
                    return Some(Open { start: i, len: 2, display: false, likely: true, end });
                }
                b'\\' => {
                    // Step over an escaped ASCII character; anything longer isn't one.
                    i += if bytes.get(i + 1).is_some_and(u8::is_ascii) { 2 } else { 1 };
                    lead = false;
                }
                b'$' if lead && bytes.get(i + 1) == Some(&b'$') && i >= from => {
                    let end = find_close(text, i, "$$")
                        .filter(|end| !text[i..*end].contains("\n\n"));
                    return Some(Open { start: i, len: 2, display: true, likely: true, end });
                }
                b'$' => {
                    let len = bytes[i..end].iter().take_while(|b| **b == b'$').count();
                    let after_word = i > 0 && bytes[i - 1].is_ascii_alphanumeric();
                    if i >= from && len <= 2 && !after_word {
                        let close = close_dollars(&text[..end], i, len);
                        let likely = close.is_none() && len == 1 && end == text.len()
                            && maybe_dollars(&text[i + 1..]);
                        if close.is_some() || likely {
                            let display = len == 2;
                            return Some(Open { start: i, len, display, likely, end: close });
                        }
                    }
                    i += len;
                    lead = false;
                }
                b => {
                    // List markers and quotes can come before a formula.
                    lead &= b.is_ascii_whitespace() || b.is_ascii_digit() || b"-*+>.)".contains(&b);
                    i += 1;
                }
            }
        }
    }
    None
}

/// The end of dollar math on one line. Like Pandoc, no space just inside the delimiters and no
/// letter or digit after them, which rules out prices and `$A:$B`.
fn close_dollars(line: &str, open: usize, len: usize) -> Option<usize> {
    let bytes = line.as_bytes();
    let start = open + len;
    if bytes.get(start).is_none_or(u8::is_ascii_whitespace) {
        return None;
    }
    let mut i = start;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'`' => return None,
            b'$' => {
                let run = bytes[i..].iter().take_while(|b| **b == b'$').count();
                let next = bytes.get(i + run);
                let ok = run == len
                    && !bytes[i - 1].is_ascii_whitespace()
                    && !next.is_some_and(u8::is_ascii_alphanumeric);
                return ok.then_some(i + run);
            }
            _ => i += 1,
        }
    }
    None
}

/// Whether the text after a dollar sign, so far, reads like math.
fn maybe_dollars(rest: &str) -> bool {
    let rest = rest.trim_end_matches('\n');
    !rest.starts_with(|c: char| c.is_whitespace() || c.is_ascii_digit())
        && rest.len() < 200
        && (!rest.contains(' ') || rest.contains(['\\', '^', '_', '=']))
}

fn find_close(text: &str, open: usize, close: &str) -> Option<usize> {
    let mut i = open + 2;
    loop {
        let at = i + text[i..].find(close)?;
        // `\\]` is a line break and a bracket, `\$$` a dollar sign.
        let slashes = text.as_bytes()[open + 2..at].iter().rev().take_while(|b| **b == b'\\').count();
        if slashes % 2 == 0 {
            let empty = text[open + 2..at].trim().is_empty();
            return (!empty && at - open <= MAX_SOURCE).then_some(at + 2);
        }
        i = at + 1;
    }
}

/// One line of LaTeX without comments or quote markers.
fn clean(src: &str) -> String {
    let mut out = String::with_capacity(src.len());
    for line in src.lines() {
        let mut line = line.trim();
        let mut from = 0;
        while let Some(at) = line[from..].find('%').map(|i| i + from) {
            if at == 0 || line.as_bytes()[at - 1] != b'\\' {
                line = line[..at].trim_end();
                break;
            }
            from = at + 1;
        }
        if line.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(line);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::layout::Rect;
    use unicode_segmentation::UnicodeSegmentation;
    use unicode_width::UnicodeWidthStr;

    fn blocks(text: &str) -> Vec<String> {
        Extracted::take(text).1.blocks.into_iter().map(|b| b.src).collect()
    }

    #[test]
    fn finds_display_math_outside_code() {
        assert_eq!(blocks(r"so \[x^2\] and"), ["x^2"]);
        assert_eq!(blocks("a\n\\[\nx\n- y % note\n\\]\nb"), ["x - y"]);
        assert_eq!(blocks("$$\na \\\\\nb\n$$"), [r"a \\ b"]);
        assert_eq!(blocks("- $$x$$\n> $$y$$\n1. $$z$$"), ["x", "y", "z"]);
        assert_eq!(blocks(r"\[ a \\[2pt] b \]"), [r"a \\[2pt] b"]);
        assert_eq!(blocks(r"\[ 5\% \]"), [r"5\%"]);
        for none in [
            "echo $$ and kill $$",
            "`\\[x\\]` and `$$x$$`",
            "```\n$$x$$\n\\[y\\]\n```",
            r"costs $5 or $10",
            "$5-$10, $A:$B, $HOME/$USER and a$b$",
            "$ x $ and $x\ny$",
            r"\\[x\\]",
            r"\[ \]",
            "$$a\n\nb$$",
            r"é \é \[ open",
        ] {
            assert!(blocks(none).is_empty(), "{none:?}");
        }
    }

    #[test]
    fn finds_inline_math() {
        let text = r"If $x^2$ and \(y_i\), then $\$5 = |z|$. So $$w=1$$ holds.";
        let (marked, found) = Extracted::take(text);
        let got: Vec<_> = found.blocks.iter().map(|b| (b.src.as_str(), b.display)).collect();
        assert_eq!(got, [("x^2", false), ("y_i", false), (r"\$5 = |z|", false), ("w=1", true)]);
        assert_eq!(found.restore(&marked), text);
    }

    #[test]
    fn inline_formulas_take_one_snug_row() {
        let width = |src| place(src, false, 80).map(|rows| (rows.len(), rows[0].width()));
        assert_eq!(width("x"), Some((1, 1)));
        assert_eq!(width(r"\frac{a}{b}").unwrap().0, 1);
        assert_eq!(width(r"\begin{pmatrix} a \\ b \\ c \\ d \end{pmatrix}"), None);
        let tile = place("x", false, 80).unwrap().remove(0);
        assert_eq!(Unrender::default().cell(&tile), "$x$");
    }

    #[test]
    fn unfinished_formulas_close_while_streaming() {
        // Where the source is shown, it streams as it is.
        assert_eq!(close_open("So:\n\n\\[ \\frac{a}"), "So:\n\n\\[\\frac{a}\\]");
        assert_eq!(close_open("So:\n$$ x \\"), "So:\n$$x$$");
        assert_eq!(close_open(r"where \(a + "), r"where \(a +\)");
        assert_eq!(close_open(r"\[x\] then \["), r"\[x\] then");
        assert_eq!(close_open("the $HOME_D"), "the");
        for whole in ["costs $5 a", "set $HOME to", "$x$ is", "plain", r"\[x\] done", "kill $$ now", "`\\[`", "\\[ no\n\nsuch formula"] {
            assert_eq!(close_open(whole), whole);
        }
    }

    #[test]
    fn completes_the_beginning_of_a_formula() {
        let done = |src| complete(src, true).unwrap();
        assert_eq!(done(r"\frac{a"), r"\frac{a}{}");
        assert_eq!(done(r"\frac{a}{b"), r"\frac{a}{b}");
        assert_eq!(done(r"\frac{\sqrt{a"), r"\frac{\sqrt{a}}{}");
        assert_eq!(done(r"\frac12"), r"\frac12");
        assert_eq!(done(r"x^"), "x");
        assert_eq!(done(r"x + \alp"), "x +");
        assert_eq!(done(r"\sqrt{\left( x"), r"\sqrt{\left( x\right.}");
        assert_eq!(done(r"\left\langle x \right\ran"), r"\left\langle x\right.");
        assert_eq!(done(r"\begin{aligned} a &= b \\ c"), r"\begin{aligned} a &= b \\ c\end{aligned}");
        assert_eq!(done(r"a \begin{pma"), "a");
        assert!(complete(r"\fra", true).is_none());
    }

    #[test]
    fn formulas_grow_steadily_as_they_stream() {
        for src in STREAMED {
            assert!(measure(src, true).is_some(), "{src}");
            let (mut started, mut last) = (false, 0);
            for (i, _) in src.char_indices().skip(1) {
                let Some(shown) = complete(&src[..i], true) else {
                    assert!(!started, "vanished at {:?}", &src[..i]);
                    continue;
                };
                started = true;
                // Never falls far behind what has arrived.
                assert!(i < 30 || shown.len() + 40 > i, "stuck at {:?}: {shown:?}", &src[..i]);
                assert!(shown.len() + 40 > last, "shrank at {:?}: {shown:?}", &src[..i]);
                last = shown.len();
            }
        }
    }

    const STREAMED: [&str; 6] = [
        r"\boxed{\left\langle\prod_{k=1}^{n}\phi(x_k)\right\rangle=\left.\frac{1}{\mathcal{Z}[0]}\frac{\delta^n\mathcal{Z}[J]}{\delta J(x_1)\,\delta J(x_2)\cdots\delta J(x_n)}\right|_{J=0}}",
        r"\begin{aligned} \nabla\cdot\mathbf{E} &= \frac{\rho}{\varepsilon_0} \\[4pt] \nabla\times\mathbf{B} &= \mu_0\mathbf{J}+\mu_0\varepsilon_0\frac{\partial\mathbf{E}}{\partial t} \end{aligned}",
        r"f(x)=\begin{cases} 1 & \text{if } x = 0 \\ \displaystyle\sum_{k=1}^{\infty} \frac{1}{k^2} & \text{otherwise} \end{cases}",
        r"\left[\begin{array}{cc|c} 1 & 0 & a \\ \hline 0 & 1 & \sqrt[3]{b} \end{array}\right]^{-1}",
        r"\underbrace{a+\cdots+z}_{26}\xrightarrow{\;f\;}\color{red}{\widehat{xyz}}\in\mathbb{R}^{n\times m}",
        r"\operatorname*{arg\,min}_{\theta\in\Theta}\;\mathbb{E}_{x\sim p}\bigl[\lVert f_\theta(x)-y\rVert_2^2\bigr]",
    ];

    #[test]
    fn tall_inline_formulas_use_a_compact_form() {
        let src = r"\displaystyle\sum_{k=1}^{\infty}\frac{1}{k^2}=\frac{\pi^2}{6}";
        assert!(place(src, false, 80).is_none());
        assert!(place_inline(src, 80).is_some());
    }

    #[test]
    fn malformed_formulas_are_not_guessed_at() {
        // Either could mean more than one thing, so the source is shown.
        assert!(place(r"\sqrt{a}+b}", true, 80).is_none());
        assert!(place(r"\sqrt{a+b", true, 80).is_none());
    }

    #[test]
    #[ignore = "timing"]
    fn streaming_cost() {
        let (mut n, mut worst) = (0, std::time::Duration::ZERO);
        let all = std::time::Instant::now();
        for src in STREAMED {
            for (i, _) in src.char_indices() {
                let t = std::time::Instant::now();
                complete(&src[..i], true);
                worst = worst.max(t.elapsed());
                n += 1;
            }
        }
        println!("{n} updates, mean {:?}, worst {worst:?}", all.elapsed() / n);
    }

    #[test]
    fn every_streamed_prefix_is_safe() {
        let text = "é \\[ \\text{ü}\\\\[1pt] x \\] `\\[` $$\n$$y$$ $é$ $\\ü$ \\(ö\\) \\";
        for (i, _) in text.char_indices() {
            close_open(&text[..i]);
            Extracted::take(&text[..i]);
        }
    }

    #[test]
    fn tiles_are_single_cells_that_decode() {
        let rows = place(r"\frac{a}{b}+\text{tiles}", true, 80).unwrap();
        assert!(rows.len() >= 2);
        for (r, row) in rows.iter().enumerate() {
            let cells: Vec<_> = row.graphemes(true).collect();
            assert_eq!(row.width(), cells.len());
            for (c, cell) in cells.iter().enumerate() {
                let (_, row, col) = decode(cell).unwrap();
                assert_eq!((row, col), (r as u32, c as u32));
            }
        }
        assert!(place(r"\frac{", true, 80).is_none());
        assert!(place(r"a+b+c+d+e+f+g+h", true, 6).is_none(), "too small to read");
        assert!(tiles("x", 80).is_none(), "off until the terminal says so");
    }

    #[test]
    fn registers_once_and_copies_back() {
        let src = r"\sum_{i=0}^n i";
        let rows = place(src, true, 80).unwrap();
        let width = rows[0].width() as u16 + 2;
        let mut buf = Buffer::empty(Rect::new(0, 0, width, rows.len() as u16));
        for (y, row) in rows.iter().enumerate() {
            buf.set_string(1, y as u16, row, ratatui::style::Style::new());
        }
        let mut reg = Registered::default();
        let seq = reg.sync(&buf);
        assert_eq!(seq.matches("\x1b_2211;r;").count(), 1);
        assert!(seq.contains(&base64::engine::general_purpose::STANDARD.encode(src)));
        assert_eq!(reg.sync(&buf), "");
        reg.clear();
        assert_eq!(reg.sync(&buf), seq);

        let end = (width - 1, rows.len() as u16 - 1);
        let copied = crate::term::extract_selection_from_buffer(&buf, (0, 0), end);
        assert_eq!(copied, format!(" $${src}$$"));
        // Starting in the middle still copies the formula.
        let copied = crate::term::extract_selection_from_buffer(&buf, (3, 1), end);
        assert_eq!(copied, format!("$${src}$$"));
    }

    #[test]
    fn probe_waits_for_the_fence() {
        assert_eq!(parse_probe(b""), None);
        assert_eq!(parse_probe(b"\x1b_2211;s;v=1\x1b\\"), None);
        assert_eq!(parse_probe(b"\x1b_2211;s;v=1\x1b\\\x1b[?62;22c"), Some(true));
        assert_eq!(parse_probe(b"\x1b[?997;1n\x1b[?62;22c"), Some(false));
    }
}
