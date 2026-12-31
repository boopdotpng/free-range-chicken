//! The first message of a fresh context after a handoff.
//!
//! Everything here is fact, not summary: the chain's original request and the user's recent
//! words verbatim (long ones clipped, with the full text saved to a file), the note the
//! previous context wrote, what is still running, and where the earlier conversation lives.
//! The original request rides along on every handoff, so the user's own words never pass
//! through a paraphrase however many handoffs a task takes.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

/// Longest original request carried verbatim; the rest is saved to a file.
pub const ORIGIN_CAP: usize = 4_000;
/// Longest single recent message carried verbatim.
pub const MESSAGE_CAP: usize = 2_000;
/// Total characters of recent messages. Older messages past this are pointed to, not copied.
pub const RECENT_BUDGET: usize = 12_000;

pub const HANDOFF_HEADER: &str = "[This conversation continues from an earlier context.]";
pub const COMPACTION_HEADER: &str = "[The conversation was compacted. The item before this message summarizes the earlier work; the items after it continue verbatim.]";
const TRANSCRIPT_LABEL: &str = "\nEvery tool call and output: ";

/// Recover the previous thread link from a handoff or compaction, including older sessions.
pub fn previous_transcript(text: &str) -> Option<&str> {
    if !matches!(text.lines().next()?, HANDOFF_HEADER | COMPACTION_HEADER) {
        return None;
    }
    let (_, path) = text.rsplit_once(TRANSCRIPT_LABEL)?;
    (!path.is_empty() && !path.contains('\n')).then_some(path)
}

/// Something the user said, with the local time it was sent.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct UserWords {
    pub time: String,
    pub text: String,
}

pub struct HandoffFacts<'a> {
    /// First line of the message.
    pub header: &'a str,
    pub origin: Option<&'a UserWords>,
    /// The user's messages and steers in the context being left, oldest first. May start
    /// with the origin itself, which is then not repeated.
    pub recent: &'a [UserWords],
    /// One line each: background jobs and subagents that are still alive.
    pub live: &'a [String],
    pub git_status: Option<&'a str>,
    /// Highest recorded shell run ID in the shared thread-chain run store, if any.
    pub latest_run_id: Option<u64>,
    /// True when automatic/manual compaction kept the QuickJS REPL bindings alive.
    pub repl_preserved: bool,
    /// True when `/yolo` disabled the credential fence mid-session.
    pub yolo: bool,
    pub prev_conversation: &'a Path,
    pub prev_transcript: &'a Path,
    /// Where clipped messages are saved in full.
    pub overflow_dir: &'a Path,
}

pub fn handoff_message(f: &HandoffFacts) -> String {
    let mut out = format!("{}\n", f.header);
    let clip = |text: &str, cap: usize, name: &str| -> String {
        if text.chars().count() <= cap {
            return text.to_string();
        }
        let path = save(f.overflow_dir, name, text);
        let head: String = text.chars().take(cap).collect();
        let rest = text.chars().count() - cap;
        match path {
            Some(p) => format!("{head}\n[… {rest} more characters: {}]", p.display()),
            None => format!("{head}\n[… {rest} more characters, in {}]", f.prev_transcript.display()),
        }
    };

    if let Some(o) = f.origin {
        let _ = write!(
            out,
            "\nOriginal request ({}):\n{}\n",
            o.time,
            clip(&o.text, ORIGIN_CAP, "original-request.md")
        );
    }

    let recent: Vec<&UserWords> = f
        .recent
        .iter()
        .filter(|w| f.origin.is_none_or(|o| o.text != w.text))
        .collect();
    if !recent.is_empty() {
        // Newest first until the budget runs out, then print oldest first.
        let mut kept = Vec::new();
        let mut used = 0usize;
        for (i, w) in recent.iter().enumerate().rev() {
            let len = w.text.chars().count().min(MESSAGE_CAP);
            if used + len > RECENT_BUDGET && !kept.is_empty() {
                break;
            }
            used += len;
            kept.push(i);
        }
        kept.reverse();
        let skipped = kept.first().copied().unwrap_or(0);
        out.push_str("\nThe user's messages in that context:\n");
        if skipped > 0 {
            let _ = writeln!(
                out,
                "[{skipped} earlier message(s) are in {}]",
                f.prev_conversation.display()
            );
        }
        for i in kept {
            let w = recent[i];
            let body = clip(&w.text, MESSAGE_CAP, &format!("message-{}.md", i + 1));
            let _ = writeln!(out, "[{}] {body}", w.time);
        }
    }

    if !f.live.is_empty() {
        out.push_str("\nStill running:\n");
        for l in f.live {
            let _ = writeln!(out, "- {l}");
        }
    }
    if let Some(g) = f.git_status.filter(|g| !g.trim().is_empty()) {
        let _ = write!(out, "\ngit status:\n{}\n", g.trim_end());
    }
    if f.repl_preserved || f.latest_run_id.is_some() || f.yolo {
        out.push('\n');
        if f.repl_preserved {
            out.push_str("JavaScript REPL state from before compaction is still live.\n");
        }
        if let Some(n) = f.latest_run_id {
            let _ = writeln!(out, "Recorded shell runs: #1–#{n}.");
        }
        if f.yolo {
            out.push_str("Credential fence: off (/yolo is active).\n");
        }
    }
    let _ = write!(
        out,
        "\nEarlier conversation, messages only: {}{TRANSCRIPT_LABEL}{}",
        f.prev_conversation.display(),
        f.prev_transcript.display()
    );
    out
}

fn save(dir: &Path, name: &str, text: &str) -> Option<PathBuf> {
    std::fs::create_dir_all(dir).ok()?;
    let path = dir.join(name);
    std::fs::write(&path, text).ok()?;
    Some(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(time: &str, text: &str) -> UserWords {
        UserWords { time: time.into(), text: text.into() }
    }

    fn facts<'a>(
        origin: Option<&'a UserWords>,
        recent: &'a [UserWords],
        dir: &'a Path,
    ) -> HandoffFacts<'a> {
        HandoffFacts {
            header: HANDOFF_HEADER,
            origin,
            recent,
            live: &[],
            git_status: Some(" M src/a.rs"),
            latest_run_id: None,
            repl_preserved: false,
            yolo: false,
            prev_conversation: Path::new("/s/1/conversation.md"),
            prev_transcript: Path::new("/s/1/transcript.md"),
            overflow_dir: dir,
        }
    }

    #[test]
    fn origin_is_verbatim_and_not_repeated() {
        let d = tempfile::tempdir().unwrap();
        let o = w("09:00", "port the copy, keep the API stable");
        let recent = [o.clone(), w("09:40", "also skip the wide case")];
        let msg = handoff_message(&facts(Some(&o), &recent, d.path()));
        assert_eq!(msg.matches("keep the API stable").count(), 1, "{msg}");
        assert!(msg.contains("[09:40] also skip the wide case"));
        assert!(msg.contains("git status:\n M src/a.rs"));
    }

    #[test]
    fn huge_paste_is_clipped_and_saved_in_full() {
        let d = tempfile::tempdir().unwrap();
        let paste = "x".repeat(50_000);
        let recent = [w("10:00", &paste)];
        let msg = handoff_message(&facts(None, &recent, d.path()));
        assert!(msg.len() < MESSAGE_CAP + 2_000, "{}", msg.len());
        assert!(msg.contains("48000 more characters"));
        let saved = std::fs::read_to_string(d.path().join("message-1.md")).unwrap();
        assert_eq!(saved.len(), 50_000);
    }

    #[test]
    fn old_messages_past_the_budget_are_pointed_to() {
        let d = tempfile::tempdir().unwrap();
        let recent: Vec<UserWords> =
            (0..20).map(|i| w("11:00", &format!("{i}:{}", "y".repeat(1_500)))).collect();
        let msg = handoff_message(&facts(None, &recent, d.path()));
        assert!(msg.contains("earlier message(s) are in /s/1/conversation.md"), "{msg}");
        assert!(msg.contains("19:yyy"), "newest kept");
        assert!(!msg.contains("] 0:yyy"), "oldest dropped");
    }
}
