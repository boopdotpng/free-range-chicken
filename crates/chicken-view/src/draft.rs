//! The draft being typed, including attachment chips. A chip is stored in the text as one
//! private-use character, so grapheme-based cursor movement, Backspace and Delete treat it as a
//! single unit for free; it is drawn as its label (`[Image #2]`) and expanded on submit.
use crate::format::clean;
use std::path::PathBuf;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// Supplementary Private Use Area-A. User input is scrubbed of it, so markers can't be forged.
const CHIP_BASE: u32 = 0xF0000;
const CHIP_LIMIT: u32 = 0xFFFFD;

/// Private-use marker character representing chip index `idx` inside a draft string.
pub fn chip_marker(idx: usize) -> Option<char> {
    let code = CHIP_BASE.checked_add(idx as u32)?;
    (code <= CHIP_LIMIT).then(|| char::from_u32(code)).flatten()
}

#[derive(Clone, Debug)]
pub struct ImageChip {
    /// Number shown to the user and the model, counting images in this conversation.
    pub n: usize,
    /// Where the bytes are read from on submit (always complete).
    pub src: PathBuf,
    /// The copy under the session's attachments directory.
    pub saved: PathBuf,
    pub mime: &'static str,
}

/// A recorded voice note, already saved as a WAV under the session's attachments directory.
#[derive(Clone, Debug)]
pub struct AudioChip {
    /// Number shown to the user and the model, counting voice notes in this conversation.
    pub n: usize,
    pub path: PathBuf,
    pub duration_ms: u64,
    /// File size, for the preview line.
    pub bytes: u64,
}

impl AudioChip {
    /// `0:12`, matching `AudioAttachment::duration_label`.
    pub fn clock(&self) -> String {
        clock(self.duration_ms)
    }
}

/// `m:ss` for recording timers and audio chips.
pub use chicken_core::types::format_clock as clock;

/// A large pasted text block folded into a single compact chip in the composer, expanded back
/// to its full contents when submitted to the model.
#[derive(Clone, Debug)]
pub struct PasteChip {
    pub n: usize,
    pub lines: usize,
    pub text: String,
}

/// An attachment in the draft.
#[derive(Clone, Debug)]
pub enum Chip {
    Image(ImageChip),
    Audio(AudioChip),
    Paste(PasteChip),
}

impl Chip {
    pub fn label(&self) -> String {
        match self {
            Chip::Image(img) => format!("[Image #{}]", img.n),
            Chip::Audio(a) => format!("[Audio #{} {}]", a.n, a.clock()),
            Chip::Paste(p) => {
                if p.lines > 1 {
                    format!("[Pasted text #{} · {} lines]", p.n, p.lines)
                } else {
                    format!("[Pasted text #{} · {} chars]", p.n, p.text.chars().count())
                }
            }
        }
    }
}

pub fn chip_index(grapheme: &str) -> Option<usize> {
    let c = grapheme.chars().next()? as u32;
    (CHIP_BASE..=CHIP_LIMIT)
        .contains(&c)
        .then(|| (c - CHIP_BASE) as usize)
}

fn marker(index: usize) -> char {
    char::from_u32(CHIP_BASE + index as u32).expect("chip index in range")
}

/// Normalize typed or pasted text: newlines, no control characters, no chip markers.
pub fn sanitize(text: &str) -> String {
    clean(&text.replace("\r\n", "\n").replace('\r', "\n"))
        .chars()
        .filter(|&c| !(CHIP_BASE..=CHIP_LIMIT).contains(&(c as u32)))
        .collect()
}

// Readline-style motion is symmetric: skip punctuation, then count one word or chip.
fn word_len<'a>(graphemes: impl Iterator<Item = &'a str>) -> usize {
    let mut bytes = 0;
    let mut in_word = false;
    for g in graphemes {
        if chip_index(g).is_some() {
            return if in_word { bytes } else { bytes + g.len() };
        }
        if g.chars().all(|c| c.is_alphanumeric() || c == '_') {
            in_word = true;
        } else if in_word {
            break;
        }
        bytes += g.len();
    }
    bytes
}

#[derive(Clone, Debug, Default)]
pub struct Draft {
    pub text: String,
    pub cursor: usize,
    width: usize,
    /// Cached start offsets of each wrapped row; truncated at the first edited row.
    rows: Vec<usize>,
}

impl Draft {
    pub fn insert(&mut self, s: &str) {
        self.invalidate(self.cursor);
        self.text.insert_str(self.cursor, s);
        self.cursor += s.len();
    }

    pub fn insert_chip(&mut self, index: usize) {
        self.insert(marker(index).encode_utf8(&mut [0; 4]));
    }

    /// A pending attachment failed. Leave edits made since pasting, and the cursor, intact.
    pub fn remove_chip(&mut self, index: usize) {
        let chip = marker(index);
        self.cursor -= self.text[..self.cursor].matches(chip).count() * chip.len_utf8();
        self.text.retain(|c| c != chip);
        self.invalidate(0);
    }

    pub fn left(&self) -> usize {
        self.text[..self.cursor]
            .grapheme_indices(true)
            .next_back()
            .map_or(0, |(i, _)| i)
    }

    pub fn right(&self) -> usize {
        self.cursor
            + self.text[self.cursor..]
                .graphemes(true)
                .next()
                .map_or(0, str::len)
    }

    fn delete_range(&mut self, start: usize, end: usize) {
        self.invalidate(start);
        self.text.drain(start..end);
        self.cursor = start;
    }

    pub fn backspace(&mut self) {
        self.delete_range(self.left(), self.cursor);
    }

    pub fn delete(&mut self) {
        self.delete_range(self.cursor, self.right());
    }

    /// Where the word before the cursor starts, skipping whitespace and punctuation.
    pub fn word_left(&self) -> usize {
        self.cursor - word_len(self.text[..self.cursor].graphemes(true).rev())
    }

    /// Where the word after the cursor ends (same rules, forward).
    pub fn word_right(&self) -> usize {
        self.cursor + word_len(self.text[self.cursor..].graphemes(true))
    }

    /// Alt+Backspace / Ctrl+W.
    pub fn delete_word_back(&mut self) {
        self.delete_range(self.word_left(), self.cursor);
    }

    /// Alt+Delete / Alt+D.
    pub fn delete_word_forward(&mut self) {
        self.delete_range(self.cursor, self.word_right());
    }

    /// Ctrl+U: delete from start of draft to cursor.
    pub fn kill_to_start(&mut self) {
        self.delete_range(0, self.cursor);
    }

    pub fn invalidate(&mut self, at: usize) {
        // Keep the previous row too: deleting a wide grapheme can let text move back onto it.
        let keep = self.rows.partition_point(|&i| i < at).saturating_sub(1);
        self.rows.truncate(keep.max(1));
        if at == 0 {
            self.rows.clear();
        }
    }

    /// The chip just before or under the cursor, for previews and Ctrl+O.
    pub fn chip_near_cursor(&self) -> Option<usize> {
        let before = self.text[..self.cursor].graphemes(true).next_back();
        let after = self.text[self.cursor..].graphemes(true).next();
        before
            .and_then(chip_index)
            .or_else(|| after.and_then(chip_index))
    }

    /// Wrapped row starts for a content width, reusing rows before the last edit. Rows break
    /// after the last space that fits; a word longer than the row breaks by grapheme, and a
    /// space at the edge hangs past it rather than starting the next row.
    pub fn rows(&mut self, width: usize, chips: &[Chip]) -> &[usize] {
        let width = width.max(1);
        if width != self.width {
            self.rows.clear();
            self.width = width;
        }
        // Re-wrap from the start of the last valid row: its contents may have changed.
        let base = self.rows.pop().unwrap_or(0);
        self.rows.push(base);
        let mut cols = 0;
        // Offset just past the last space on this row, and the columns used up to there.
        let mut brk: Option<(usize, usize)> = None;
        for (i, g) in self.text[base..].grapheme_indices(true) {
            let at = base + i;
            if g == "\n" {
                self.rows.push(at + 1);
                (cols, brk) = (0, None);
                continue;
            }
            let w = grapheme_width(g, chips);
            if cols + w > width && cols > 0 {
                if g == " " {
                    self.rows.push(at + 1);
                    (cols, brk) = (0, None);
                    continue;
                }
                match brk.take() {
                    Some((start, used)) => {
                        self.rows.push(start);
                        cols -= used;
                    }
                    None => {
                        self.rows.push(at);
                        cols = 0;
                    }
                }
            }
            cols += w;
            if g == " " {
                brk = Some((at + 1, cols));
            }
        }
        &self.rows
    }

    /// Row and column of the cursor; call after `rows`.
    pub fn cursor_pos(&self, chips: &[Chip]) -> (usize, usize) {
        let row = self.rows.partition_point(|&i| i <= self.cursor).max(1) - 1;
        let col = self.text[self.rows[row]..self.cursor]
            .graphemes(true)
            .filter(|g| *g != "\n")
            .map(|g| grapheme_width(g, chips))
            .sum();
        (row, col)
    }

    pub fn row_text(&self, row: usize) -> &str {
        let end = self.rows.get(row + 1).copied().unwrap_or(self.text.len());
        self.text[self.rows[row]..end].trim_end_matches('\n')
    }
}

fn grapheme_width(g: &str, chips: &[Chip]) -> usize {
    match chip_index(g) {
        Some(i) => chips.get(i).map_or(1, |c| c.label().width()),
        None => g.width(),
    }
}

/// Owns the chip registry so chips survive moves between the draft, follow-ups and Vim.
#[derive(Default)]
pub struct Composer {
    pub draft: Draft,
    pub chips: Vec<Chip>,
    images: usize,
    audio: usize,
    pastes: usize,
}

impl Composer {
    pub fn add_image(&mut self, src: PathBuf, saved: PathBuf, mime: &'static str) -> usize {
        self.images += 1;
        self.chips.push(Chip::Image(ImageChip {
            n: self.images,
            src,
            saved,
            mime,
        }));
        self.chips.len() - 1
    }

    /// Continue numbering after images restored from history.
    pub fn skip_images(&mut self, count: usize) {
        self.images += count;
    }

    pub fn next_image_number(&self) -> usize {
        self.images + 1
    }

    pub fn add_audio(&mut self, path: PathBuf, duration_ms: u64, bytes: u64) -> usize {
        self.audio += 1;
        self.chips.push(Chip::Audio(AudioChip {
            n: self.audio,
            path,
            duration_ms,
            bytes,
        }));
        self.chips.len() - 1
    }

    /// Continue numbering after voice notes restored from history.
    pub fn skip_audio(&mut self, count: usize) {
        self.audio += count;
    }

    /// The voice-note chips in a raw draft, in order.
    pub fn audio_in(&self, raw: &str) -> Vec<AudioChip> {
        raw.graphemes(true)
            .filter_map(chip_index)
            .filter_map(|i| match self.chips.get(i)? {
                Chip::Audio(a) => Some(a.clone()),
                _ => None,
            })
            .collect()
    }

    pub fn add_paste(&mut self, text: String) -> usize {
        self.pastes += 1;
        let lines = text.lines().count().max(1);
        self.chips.push(Chip::Paste(PasteChip {
            n: self.pastes,
            lines,
            text,
        }));
        self.chips.len() - 1
    }

    pub fn take(&mut self) -> String {
        std::mem::take(&mut self.draft).text
    }

    pub fn set(&mut self, raw: &str) {
        self.draft = Draft::default();
        self.draft.insert(raw);
    }

    /// What the model sees on submit: image/audio markers become their labels, and folded
    /// paste chips expand back into their full text.
    pub fn expand(&self, raw: &str) -> String {
        self.render(raw, true)
    }

    /// What Vim sees (Ctrl+G): every chip, including folded pastes, stays a compact label so
    /// `collapse()` can round-trip it back into a marker.
    pub fn expand_for_editor(&self, raw: &str) -> String {
        self.render(raw, false)
    }

    fn render(&self, raw: &str, expand_pastes: bool) -> String {
        let mut out = String::with_capacity(raw.len());
        for g in raw.graphemes(true) {
            match chip_index(g).and_then(|i| self.chips.get(i)) {
                Some(Chip::Paste(p)) if expand_pastes => out.push_str(&p.text),
                Some(chip) => out.push_str(&chip.label()),
                None => out.push_str(g),
            }
        }
        out
    }

    /// Labels of known chips turned back into markers, e.g. after editing in Vim.
    pub fn collapse(&self, text: &str) -> String {
        let mut out = sanitize(text);
        for (i, chip) in self.chips.iter().enumerate() {
            out = out.replace(&chip.label(), marker(i).encode_utf8(&mut [0; 4]));
        }
        out
    }

    pub fn images_in(&self, raw: &str) -> Vec<ImageChip> {
        raw.graphemes(true)
            .filter_map(chip_index)
            .filter_map(|i| match self.chips.get(i)? {
                Chip::Image(img) => Some(img.clone()),
                _ => None,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn composer_with_chip() -> (Composer, usize) {
        let mut c = Composer::default();
        let i = c.add_image("/a.png".into(), "/s/a.png".into(), "image/png");
        c.draft.insert("hi ");
        c.draft.insert_chip(i);
        c.draft.insert(" there");
        (c, i)
    }

    #[test]
    fn chips_are_atomic() {
        let (mut c, i) = composer_with_chip();
        assert_eq!(c.expand(&c.draft.text), "hi [Image #1] there");
        c.draft.cursor = "hi ".len();
        assert_eq!(c.draft.chip_near_cursor(), Some(i));
        c.draft.cursor = c.draft.right();
        assert_eq!(c.draft.chip_near_cursor(), Some(i));
        c.draft.backspace();
        assert_eq!(c.draft.text, "hi  there");
        assert_eq!(c.draft.chip_near_cursor(), None);
        let (mut c, _) = composer_with_chip();
        c.draft.cursor = 3;
        c.draft.delete();
        assert_eq!(c.draft.text, "hi  there");
    }

    #[test]
    fn markers_cannot_be_typed_and_round_trip_through_labels() {
        let (c, _) = composer_with_chip();
        assert_eq!(sanitize("a\u{F0000}b\r\nc"), "ab\nc");
        let expanded = c.expand(&c.draft.text);
        assert_eq!(c.collapse(&expanded), c.draft.text);
        assert_eq!(c.images_in(&c.draft.text).len(), 1);
        assert_eq!(c.collapse("[Image #9]"), "[Image #9]");
    }

    #[test]
    fn wraps_with_chip_widths_and_newlines() {
        let (mut c, _) = composer_with_chip();
        // "hi " + 10-col chip + " " = 14 cols, then "there".
        let rows = c.draft.rows(14, &c.chips).to_vec();
        assert_eq!(rows.len(), 2);
        assert_eq!(c.draft.row_text(1), "there");
        assert_eq!(c.draft.cursor_pos(&c.chips), (1, 5));
        c.draft.insert("\nnext");
        c.draft.rows(14, &c.chips);
        assert_eq!(c.draft.cursor_pos(&c.chips), (2, 4));
        // Editing earlier text re-wraps from there; the chip never splits.
        c.draft.cursor = 0;
        c.draft.insert("aaaaaaaaa");
        let rows = c.draft.rows(14, &c.chips).to_vec();
        assert_eq!(c.draft.row_text(0), "aaaaaaaaahi ");
        // The chip and its space wrap together, then "there" moves down whole.
        assert_eq!(c.draft.row_text(1).chars().count(), 2);
        assert_eq!(c.draft.row_text(2), "there");
        assert_eq!(rows.len(), 4);
    }

    #[test]
    fn wraps_at_word_boundaries() {
        let mut d = Draft::default();
        d.insert("hello there world");
        d.rows(12, &[]);
        assert_eq!(d.row_text(0), "hello there ");
        assert_eq!(d.row_text(1), "world");
        assert_eq!(d.cursor_pos(&[]), (1, 5));
        // A word longer than the row breaks by grapheme.
        let mut d = Draft::default();
        d.insert("abcdefghij klm");
        d.rows(4, &[]);
        let rows: Vec<_> = (0..4).map(|r| d.row_text(r).to_owned()).collect();
        assert_eq!(rows, ["abcd", "efgh", "ij ", "klm"]);
        // Deleting a letter lets the next word move back up.
        let mut d = Draft::default();
        d.insert("aaaa bbbbb");
        d.rows(9, &[]);
        assert_eq!(d.row_text(1), "bbbbb");
        d.backspace();
        d.rows(9, &[]);
        assert_eq!(d.row_text(0), "aaaa bbbb");
        assert_eq!(d.rows(9, &[]).len(), 1);
    }

    #[test]
    fn audio_chips_are_atomic_and_separate_from_images() {
        let (mut c, img) = composer_with_chip();
        let a = c.add_audio("/s/audio-1.wav".into(), 12_400, 595_244);
        c.draft.cursor = c.draft.text.len();
        c.draft.insert(" and ");
        c.draft.insert_chip(a);
        c.draft.insert("!");
        assert_eq!(
            c.expand(&c.draft.text),
            "hi [Image #1] there and [Audio #1 0:12]!"
        );
        assert_eq!(c.images_in(&c.draft.text).len(), 1);
        let audio = c.audio_in(&c.draft.text);
        assert_eq!(audio.len(), 1);
        assert_eq!((audio[0].n, audio[0].duration_ms), (1, 12_400));
        // Cursor after the chip (before "!"): it is the chip near the cursor, not the image.
        c.draft.cursor = c.draft.left();
        assert_eq!(c.draft.chip_near_cursor(), Some(a));
        assert_ne!(Some(img), Some(a));
        // Round trip through Vim labels, then one Backspace removes the whole chip.
        let expanded = c.expand(&c.draft.text);
        assert_eq!(c.collapse(&expanded), c.draft.text);
        c.draft.backspace();
        assert_eq!(c.expand(&c.draft.text), "hi [Image #1] there and !");
        assert!(c.audio_in(&c.draft.text).is_empty());
        // The chip's label width drives wrapping like an image chip's.
        assert_eq!(c.chips[a].label().width(), "[Audio #1 0:12]".len());
    }

    #[test]
    fn audio_numbering_continues_after_restore() {
        let mut c = Composer::default();
        c.skip_audio(2);
        let i = c.add_audio("/x.wav".into(), 65_000, 10);
        assert_eq!(c.chips[i].label(), "[Audio #3 1:05]");
        assert_eq!(clock(600_000), "10:00");
    }

    #[test]
    fn empty_draft_has_one_row() {
        let mut d = Draft::default();
        assert_eq!(d.rows(10, &[]), &[0]);
        assert_eq!(d.cursor_pos(&[]), (0, 0));
    }

    #[test]
    fn word_motion_and_deletion() {
        let mut d = Draft::default();
        d.insert("cargo test --all foo_bar");
        d.delete_word_back();
        assert_eq!(d.text, "cargo test --all ");
        d.delete_word_back();
        assert_eq!(d.text, "cargo test --");
        d.delete_word_back();
        assert_eq!(d.text, "cargo ");
        d.cursor = 0;
        assert_eq!(d.word_right(), 5);
        d.delete_word_forward();
        assert_eq!(d.text, " ");
        // A chip is one word.
        let mut d = Draft::default();
        d.insert("see ");
        d.insert_chip(0);
        d.insert(" now");
        d.cursor = d.text.len() - 4;
        d.delete_word_back();
        assert_eq!(d.text, "see  now");
        let mut d = Draft::default();
        d.insert("a ");
        d.insert_chip(1);
        d.cursor = 0;
        d.cursor = d.word_right();
        assert_eq!(d.cursor, 1);
        d.cursor = d.word_right();
        assert_eq!(d.cursor, d.text.len(), "the chip counts as one word");
        assert_eq!(d.word_left(), 2);
    }

    #[test]
    fn paste_chips_fold_in_editor_and_expand_for_model() {
        let mut c = Composer::default();
        let big = "line 1\nline 2\nline 3\nline 4\nline 5\nline 6\nline 7\nline 8";
        let i = c.add_paste(big.into());
        c.draft.insert("Review:\n");
        c.draft.insert_chip(i);
        assert_eq!(c.chips[i].label(), "[Pasted text #1 · 8 lines]");
        let for_vim = c.expand_for_editor(&c.draft.text);
        assert_eq!(for_vim, "Review:\n[Pasted text #1 · 8 lines]");
        assert_eq!(c.collapse(&for_vim), c.draft.text);
        assert_eq!(c.expand(&c.draft.text), format!("Review:\n{big}"));
    }
}
