//! Commit buffer for streamed prose. Astra emits 10–20 tokens/s, so per-token painting shows
//! half words and flickering Markdown. Prefer sentences, lines and fenced blocks, but let
//! plain prose through in short, whole-word phrases when a sentence takes a while.
use std::time::{Duration, Instant};

/// Smooth whole-word phrase cadence (~220 ms) when delimiters are balanced. Never delays
/// an earlier sentence or line boundary.
const PHRASE: Duration = Duration::from_millis(220);
/// Give open/unbalanced Markdown spans more time to close before falling back.
pub const STALL: Duration = Duration::from_millis(1200);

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
    /// When the oldest held text arrived, or the last commit.
    since: Option<Instant>,
}

impl Default for Chunker {
    fn default() -> Self {
        Self {
            pending: String::new(),
            fence: false,
            line_start: true,
            since: None,
        }
    }
}

impl Chunker {
    pub fn push(&mut self, delta: &str, now: Instant) -> Option<String> {
        if self.pending.is_empty() {
            self.since = Some(now);
        }
        self.pending.push_str(delta);
        let (end, _) = self.boundary();
        self.take(end, now)
    }

    /// Commit whole words (or whole code lines) once the stream has stalled.
    pub fn tick(&mut self, now: Instant) -> Option<String> {
        if now < self.deadline()? {
            return None;
        }
        let end = if self.boundary().1 {
            self.pending.rfind('\n').map_or(0, |i| i + 1)
        } else {
            self.pending
                .char_indices()
                .filter(|&(_, c)| c.is_whitespace())
                .map(|(i, c)| i + c.len_utf8())
                .rfind(|&i| balanced(&self.pending[..i]))
                .unwrap_or(0)
        };
        let out = self.take(end, now);
        if out.is_none() {
            // Nothing safe to show yet; check again after another stall rather than every tick.
            self.since = Some(now);
        }
        out
    }

    /// When `tick` could next commit held text, so an idle frontend can sleep until then.
    pub fn deadline(&self) -> Option<Instant> {
        let since = self.since?;
        if self.pending.is_empty() {
            return None;
        }
        // Only hold longer when an inline/table/link construct is genuinely unclosed; already-
        // balanced inline code (`foo`) or **bold** can stream smoothly at phrase cadence.
        let unclosed_link = self.pending.contains('[') && !self.pending.contains(')');
        let table_or_fence_start = self.pending.trim_start().starts_with('|')
            || self.pending.trim_start().starts_with("```")
            || self.pending.trim_start().starts_with("~~~");
        let waiting_markdown =
            self.fence || !balanced(&self.pending) || unclosed_link || table_or_fence_start;
        Some(since + if waiting_markdown { STALL } else { PHRASE })
    }

    /// Everything held, e.g. at TextDone or cancellation. The next message starts fresh.
    pub fn flush(&mut self) -> String {
        let out = std::mem::take(&mut self.pending);
        *self = Self::default();
        out
    }

    fn take(&mut self, end: usize, now: Instant) -> Option<String> {
        if end == 0 {
            return None;
        }
        let chunk: String = self.pending.drain(..end).collect();
        let mut line_start = self.line_start;
        for line in chunk.split_inclusive('\n') {
            if line_start && line.ends_with('\n') && is_fence(line) {
                self.fence = !self.fence;
            }
            line_start = line.ends_with('\n');
        }
        self.line_start = line_start;
        self.since = Some(now);
        Some(chunk)
    }

    /// The longest prefix of pending text that is safe to show, and whether the pending text
    /// ends inside a code block.
    fn boundary(&self) -> (usize, bool) {
        let text = &self.pending;
        let mut fence = self.fence;
        let mut best = 0;
        let mut start = 0;
        let mut at_line_start = self.line_start;
        while let Some(nl) = text[start..].find('\n') {
            let end = start + nl + 1;
            let line = &text[start..end - 1];
            let fence_line = at_line_start && is_fence(line);
            if fence {
                // Stream fenced code blocks line-by-line as each complete line arrives so long
                // code blocks don't freeze the screen waiting for the closing fence.
                if fence_line {
                    fence = false;
                }
                best = end;
            } else if fence_line {
                fence = true;
                best = end;
            } else {
                for s in sentence_ends(line) {
                    if balanced(&text[best..start + s]) {
                        best = start + s;
                    }
                }
                // Emphasis never spans a blank line, so a paragraph break always commits.
                if line.trim().is_empty() || balanced(&text[best..end]) {
                    best = end;
                }
            }
            start = end;
            at_line_start = true;
        }
        if !fence {
            for s in sentence_ends(&text[start..]) {
                if balanced(&text[best..start + s]) {
                    best = start + s;
                }
            }
        }
        (best, fence)
    }
}

fn is_fence(line: &str) -> bool {
    let t = line.trim_start();
    t.starts_with("```") || t.starts_with("~~~")
}

/// No unclosed inline code or bold span.
fn balanced(s: &str) -> bool {
    s.matches('`').count() % 2 == 0 && s.matches("**").count() % 2 == 0
}

/// Byte offsets just past `. `, `! ` or `? ` (and any closing quotes or brackets) that end a
/// sentence. The following space is included so the next chunk doesn't start with one.
fn sentence_ends(line: &str) -> Vec<usize> {
    let bytes = line.as_bytes();
    let mut ends = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        if !matches!(c, b'.' | b'!' | b'?') {
            i += 1;
            continue;
        }
        let mut j = i + 1;
        while j < bytes.len() && matches!(bytes[j], b'.' | b'!' | b'?') {
            j += 1;
        }
        while j < bytes.len() && matches!(bytes[j], b')' | b']' | b'"' | b'\'' | b'*' | b'_' | b'`')
        {
            j += 1;
        }
        if j < bytes.len() && bytes[j] == b' ' && (c != b'.' || !abbreviation(&line[..i])) {
            ends.push(j + 1);
        }
        i = j;
    }
    ends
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
        assert_eq!(out, ["Hello there. ", "How are you? "]);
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
        assert!(feed(&mut c, &["Version 1.5 is out", " and 2. "]).is_empty());
        let mut c = Chunker::default();
        assert!(feed(&mut c, &["See J. "]).is_empty());
    }

    #[test]
    fn lines_commit_but_open_spans_wait() {
        let mut c = Chunker::default();
        assert_eq!(feed(&mut c, &["- one\n- t"]), ["- one\n"]);
        let mut c = Chunker::default();
        assert!(feed(&mut c, &["Run `cargo. test` now"]).is_empty());
        assert_eq!(feed(&mut c, &[". Next"]), ["Run `cargo. test` now. "]);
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
    fn plain_phrases_arrive_early_but_markdown_waits() {
        let t = Instant::now();
        let mut c = Chunker::default();
        c.push("Here is the first pa", t);
        assert_eq!(c.deadline(), Some(t + PHRASE));
        assert_eq!(c.tick(t + PHRASE).as_deref(), Some("Here is the first "));
        assert_eq!(c.push("rt. Next", t + PHRASE).as_deref(), Some("part. "));
        assert_eq!(c.flush(), "Next");
        for input in ["See [the docs", "| Name | Time", "```rs", "**Hello there"] {
            c.push(input, t);
            assert!(c.tick(t + PHRASE).is_none());
            assert_eq!(c.flush(), input);
        }
        // Already-balanced inline code still streams at smooth phrase cadence.
        c.push("Check `foo` and bar", t);
        assert_eq!(c.tick(t + PHRASE).as_deref(), Some("Check `foo` and "));
        assert_eq!(c.flush(), "bar");
    }

    #[test]
    fn stalls_flush_whole_words() {
        let mut c = Chunker::default();
        let t0 = Instant::now();
        assert!(c.push("a long run on sentence with no end", t0).is_none());
        assert!(c.tick(t0 + PHRASE / 2).is_none());
        assert_eq!(
            c.tick(t0 + STALL).as_deref(),
            Some("a long run on sentence with no ")
        );
        assert_eq!(c.flush(), "end");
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
