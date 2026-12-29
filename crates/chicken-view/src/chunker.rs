//! Commit complete words as soon as they arrive. Only coalesce faster-than-frame
//! bursts; never hold a sentence, line or complete code row for the frame timer.
use std::time::{Duration, Instant};

/// Minimum spacing for word-only updates (roughly one 120 Hz frame).
const PHRASE: Duration = Duration::from_millis(8);

const ABBREVIATIONS: [&str; 16] = [
    "e.g", "i.e", "etc", "vs", "mr", "mrs", "ms", "dr", "st", "cf", "approx", "fig", "no", "jr",
    "sr", "eg",
];

#[derive(Clone, Debug)]
pub struct Chunker {
    pending: String,
    /// Inside a fenced code block, as of the committed text.
    fence: bool,
    /// The pending text starts at the beginning of a line.
    line_start: bool,
    /// Byte length of the complete, safe prefix awaiting the next frame.
    ready: usize,
    last_commit: Option<Instant>,
}

impl Default for Chunker {
    fn default() -> Self {
        Self {
            pending: String::new(),
            fence: false,
            line_start: true,
            ready: 0,
            last_commit: None,
        }
    }
}

impl Chunker {
    pub fn push(&mut self, delta: &str, now: Instant) -> Option<String> {
        self.pending.push_str(delta);
        let (urgent, ready) = self.boundaries();
        self.ready = ready;
        // Check on arrival as well as on the timer: a busy stream may never go idle.
        if self.deadline().is_some_and(|t| now < t) {
            self.take(urgent, now)
        } else {
            self.take(ready, now)
        }
    }

    pub fn tick(&mut self, now: Instant) -> Option<String> {
        if now < self.deadline()? {
            return None;
        }
        self.take(self.ready, now)
    }

    /// An incomplete word or open span can't progress without new data; don't poll it.
    pub fn deadline(&self) -> Option<Instant> {
        if self.ready == 0 {
            return None;
        }
        Some(self.last_commit? + PHRASE)
    }

    /// Everything held, e.g. at TextDone or cancellation. The next message starts fresh.
    pub fn flush(&mut self) -> String {
        std::mem::take(self).pending
    }

    fn take(&mut self, end: usize, now: Instant) -> Option<String> {
        if end == 0 {
            return None;
        }
        let chunk: String = self.pending.drain(..end).collect();
        for line in chunk.split_inclusive('\n') {
            if self.line_start && line.ends_with('\n') && is_fence(line) {
                self.fence = !self.fence;
            }
            self.line_start = line.ends_with('\n');
        }
        self.ready -= end;
        self.last_commit = Some(now);
        Some(chunk)
    }

    /// Last sentence/line and last complete word, in bytes. Track spans forward
    /// so a long unfinished span doesn't require rechecking each possible prefix.
    fn boundaries(&self) -> (usize, usize) {
        let (mut urgent, mut ready) = (0, 0);
        let mut fence = self.fence;
        let mut spans = Spans::default();
        let mut start = 0;
        for line in self.pending.split_inclusive('\n') {
            let end = start + line.len();
            let at_start = start > 0 || self.line_start;
            let marker = at_start && is_fence(line);
            let table = at_start && line.trim_start().starts_with('|');
            if fence || marker || table {
                // These rows can contain spaces and sentence punctuation too.
                if !line.ends_with('\n') {
                    break;
                }
                fence ^= marker;
                spans = Spans::default();
                urgent = end;
                ready = end;
            } else {
                let (sentence, word) = spans.scan(line, at_start);
                if sentence > 0 {
                    urgent = start + sentence;
                }
                if word > 0 {
                    ready = start + word;
                }
            }
            start = end;
        }
        (urgent, ready)
    }
}

#[derive(Default)]
struct Spans {
    code: bool,
    bold: bool,
    label: usize,
    url: usize,
}

impl Spans {
    /// Scan the remaining prose, carrying unclosed spans across soft line breaks.
    fn scan(&mut self, line: &str, at_start: bool) -> (usize, usize) {
        let mut chars = line.char_indices().peekable();
        let mut content = false;
        let (mut sentence, mut word) = (0, 0);
        while let Some((i, c)) = chars.next() {
            if c.is_whitespace() {
                // A paragraph break always ends a span, even if markup was malformed.
                if c == '\n' && (!content || self.closed()) {
                    *self = Self::default();
                    return (line.len(), line.len());
                }
                if !content || !self.closed() {
                    continue;
                }
                let before = &line[..i];
                if at_start && word == 0 && bare_marker(before) {
                    continue;
                }
                word = i + c.len_utf8();
                if c == ' ' && sentence_end(before) {
                    sentence = word;
                }
                continue;
            }
            content = true;
            match c {
                '`' => self.code = !self.code,
                _ if self.code => (),
                '\\' => {
                    chars.next_if(|&(_, next)| next.is_ascii_punctuation());
                }
                '*' if chars.next_if(|&(_, next)| next == '*').is_some() => {
                    self.bold = !self.bold;
                }
                '[' => self.label += 1,
                ']' if self.label > 0 => {
                    self.label -= 1;
                    if chars.next_if(|&(_, next)| next == '(').is_some() {
                        self.url += 1;
                    }
                }
                '(' if self.url > 0 => self.url += 1,
                ')' if self.url > 0 => self.url -= 1,
                _ => (),
            }
        }
        (sentence, word)
    }

    fn closed(&self) -> bool {
        !self.code && !self.bold && self.label == 0 && self.url == 0
    }
}

fn is_fence(line: &str) -> bool {
    let t = line.trim_start();
    t.starts_with("```") || t.starts_with("~~~")
}

fn bare_marker(before: &str) -> bool {
    let s = before.trim();
    matches!(
        s,
        "*" | "-" | "+" | ">" | "#" | "##" | "###" | "####" | "#####" | "######"
    ) || s
        .strip_suffix(['.', ')'])
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit()))
}

fn sentence_end(before: &str) -> bool {
    let s = before.trim_end_matches([')', ']', '"', '\'', '*', '_', '`']);
    let stem = s.trim_end_matches(['.', '!', '?']);
    match s.as_bytes().get(stem.len()) {
        Some(b'.') => !abbreviation(stem),
        Some(_) => true,
        None => false,
    }
}

/// The word before a period makes it a non-boundary: `e.g.`, `Dr.`, `J.`, or a list number.
fn abbreviation(before: &str) -> bool {
    let word = before
        .rsplit(|c: char| c.is_whitespace() || "([\"'*_`".contains(c))
        .next()
        .unwrap_or("");
    if word.is_empty() {
        return false;
    }
    let lower = word.to_ascii_lowercase();
    ABBREVIATIONS.contains(&lower.as_str())
        || (word.chars().count() == 1 && word.chars().all(char::is_alphabetic))
        || word.chars().all(|c| c.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(chunker: &mut Chunker, parts: &[&str]) -> Vec<String> {
        let now = Instant::now();
        parts.iter().filter_map(|p| chunker.push(p, now)).collect()
    }

    #[test]
    fn commits_whole_sentences() {
        let mut c = Chunker::default();
        let out = feed(&mut c, &["Hel", "lo there", ". How", " are", " you? I'm"]);
        assert_eq!(out, ["Hello ", "there. ", "How are you? "]);
        assert_eq!(c.flush(), "I'm");
    }

    #[test]
    fn abbreviations_and_numbers_are_not_boundaries() {
        let mut c = Chunker::default();
        assert_eq!(
            feed(&mut c, &["Use e.g. this or Dr. Who. "]),
            ["Use e.g. this or Dr. Who. "]
        );
        let mut c = Chunker::default();
        assert_eq!(
            feed(&mut c, &["Version 1.5 is out", " and 2. "]),
            ["Version 1.5 is "]
        );
        let mut c = Chunker::default();
        assert_eq!(feed(&mut c, &["See ", "J. "]), ["See "]);
    }

    #[test]
    fn lines_commit_but_open_spans_wait() {
        let mut c = Chunker::default();
        assert_eq!(feed(&mut c, &["- one\n- t"]), ["- one\n"]);
        let mut c = Chunker::default();
        assert_eq!(
            feed(&mut c, &["Run `cargo. test` now"]),
            ["Run `cargo. test` "]
        );
        assert_eq!(feed(&mut c, &[". Next"]), ["now. "]);
        let mut c = Chunker::default();
        assert!(feed(&mut c, &["**Bold. still\n"]).is_empty());
        assert_eq!(
            feed(&mut c, &["bold** end\n"]),
            ["**Bold. still\nbold** end\n"]
        );
    }

    #[test]
    fn code_fences_stream_line_by_line() {
        let mut c = Chunker::default();
        let out = feed(
            &mut c,
            &[
                "Look:\n```rust\nfn main() {}\n",
                "let x = 1. ;\n",
                "```\nDone. ",
            ],
        );
        assert_eq!(
            out,
            [
                "Look:\n```rust\nfn main() {}\n",
                "let x = 1. ;\n",
                "```\nDone. "
            ]
        );
    }

    #[test]
    fn table_rows_commit_individually() {
        let mut c = Chunker::default();
        let out = feed(&mut c, &["| a | b |\n|---|", "---|\n| 1 | 2"]);
        assert_eq!(out, ["| a | b |\n", "|---|---|\n"]);
    }

    #[test]
    fn first_word_and_spaced_tokens_do_not_wait_for_a_timer() {
        let t = Instant::now();
        let mut c = Chunker::default();
        assert!(c.push("Hel", t).is_none());
        assert_eq!(c.deadline(), None);
        assert_eq!(c.push("lo wor", t).as_deref(), Some("Hello "));
        assert_eq!(c.deadline(), None);
        let later = t + Duration::from_secs(2);
        assert_eq!(c.push("ld ", later).as_deref(), Some("world "));
        assert_eq!(c.flush(), "");
        assert_eq!(c.push("First ", later).as_deref(), Some("First "));
    }

    #[test]
    fn bursts_share_a_frame_without_sliding_the_deadline() {
        let mut c = Chunker::default();
        let t = Instant::now();
        assert_eq!(c.push("First ", t).as_deref(), Some("First "));
        assert!(c.push("second ", t).is_none());
        assert!(c.push("third part", t + PHRASE / 2).is_none());
        assert_eq!(c.deadline(), Some(t + PHRASE));
        assert!(c.tick(t + PHRASE / 2).is_none());
        assert_eq!(c.tick(t + PHRASE).as_deref(), Some("second third "));
        assert_eq!(c.deadline(), None);
        assert_eq!(
            c.push("ial. Next word", t + PHRASE).as_deref(),
            Some("partial. ")
        );
        assert_eq!(c.tick(t + 2 * PHRASE).as_deref(), Some("Next "));
        assert_eq!(c.flush(), "word");
    }

    #[test]
    fn only_the_open_construct_waits() {
        let t = Instant::now();
        let mut c = Chunker::default();
        for span in [
            "**hello there",
            "`some code",
            "[the docs. here",
            "[a link](a url",
        ] {
            assert_eq!(c.push(&format!("Look {span}"), t).as_deref(), Some("Look "));
            assert_eq!(c.deadline(), None);
            assert!(c.tick(t + Duration::from_secs(2)).is_none());
            assert_eq!(c.flush(), span);
        }
        for input in [
            "| Name. | Time",
            "```rs ",
            "~~~rs ",
            "1. ",
            "- ",
            "### ",
            "  ",
        ] {
            assert!(c.push(input, t).is_none());
            assert_eq!(c.deadline(), None);
            assert_eq!(c.flush(), input);
        }
        assert_eq!(
            c.push("[a link](url) then ", t).as_deref(),
            Some("[a link](url) then ")
        );
    }

    #[test]
    fn arbitrary_splits_preserve_utf8_and_order() {
        let text = "café ☕\u{2003}**two words** [the docs](url)\n```rs\nlet x = 1;\n```\nDone.";
        for delay in [Duration::ZERO, PHRASE / 3, PHRASE * 2] {
            let mut c = Chunker::default();
            let mut now = Instant::now();
            let mut out = String::new();
            for ch in text.chars() {
                if let Some(chunk) = c.push(&ch.to_string(), now) {
                    out.push_str(&chunk);
                }
                now += delay;
            }
            out.push_str(&c.flush());
            assert_eq!(out, text);
        }
    }

    #[test]
    fn incomplete_fence_lines_wait() {
        let t0 = Instant::now();
        // Inside a fence, complete lines stream immediately while partial lines wait.
        let mut c = Chunker::default();
        assert_eq!(
            c.push("```\nline one\nline t", t0).as_deref(),
            Some("```\nline one\n")
        );
        assert!(c.push("wo\n", t0).as_deref() == Some("line two\n"));
        assert_eq!(c.push("```\n", t0).as_deref(), Some("```\n"));
    }
}
