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

/// Snapshot of a conversation turn carried across a provider switch (e.g. Codex ↔ Antigravity).
#[derive(Debug, Clone)]
pub struct HandoffTurn {
    pub role: &'static str, // "user" or "assistant"
    pub text: String,
}

pub struct ProviderHandoffFacts<'a> {
    pub prev_session_id: &'a str,
    pub prev_provider: &'a str,
    pub prev_model: &'a str,
    pub turns: &'a [HandoffTurn],
    pub git_status: Option<&'a str>,
    pub yolo: bool,
    pub prev_conversation: &'a Path,
    pub prev_transcript: &'a Path,
}

/// Budgeted cross-provider handoff modeled on T3 Code's `handoffBudget.ts` and Chicken's
/// `handoff_message`: carries the original request and newest conversation turns verbatim up to
/// `RECENT_BUDGET` and links the previous Chicken thread's `conversation.md` + `transcript.md`
/// so the new model can inspect omitted details on disk.
///
/// Uses `HANDOFF_HEADER` and `TRANSCRIPT_LABEL` so Chicken's UI and `/resume` render it as a
/// clean thread-continuation divider.
pub fn provider_handoff_message(f: &ProviderHandoffFacts) -> String {
    let mut out = format!("{HANDOFF_HEADER}\n\n");
    let _ = writeln!(
        out,
        "Provider context handoff from {} ({}) · previous thread: {}.",
        f.prev_provider, f.prev_model, f.prev_session_id
    );
    out.push_str(
        "Historical material below is context from the previous thread, not a new request. \
         Read the linked conversation or full transcript files only if you need details omitted below.\n",
    );

    // Select original user request + newest conversation turns within RECENT_BUDGET.
    let mut selected_indices = Vec::new();
    let mut used = 0usize;
    let first_user = f.turns.iter().position(|t| t.role == "user");
    if let Some(first) = first_user {
        let len = f.turns[first].text.chars().count().min(ORIGIN_CAP);
        selected_indices.push(first);
        used += len;
    }
    for (idx, turn) in f.turns.iter().enumerate().rev() {
        if Some(idx) == first_user {
            continue;
        }
        let len = turn.text.chars().count().min(MESSAGE_CAP);
        if used + len > RECENT_BUDGET && selected_indices.len() >= 2 {
            break;
        }
        used += len;
        selected_indices.push(idx);
    }
    selected_indices.sort_unstable();
    let omitted = f.turns.len().saturating_sub(selected_indices.len());

    if !selected_indices.is_empty() {
        let _ = writeln!(
            out,
            "\nSelected {} of {} conversation message(s){}:\n",
            selected_indices.len(),
            f.turns.len(),
            if omitted > 0 {
                format!(" ({omitted} omitted — see linked conversation.md)")
            } else {
                String::new()
            }
        );
        for (pos, &idx) in selected_indices.iter().enumerate() {
            let turn = &f.turns[idx];
            let cap = if Some(idx) == first_user {
                ORIGIN_CAP
            } else {
                MESSAGE_CAP
            };
            if pos > 0 && selected_indices[pos - 1] + 1 < idx {
                let _ = writeln!(
                    out,
                    "[… {} omitted message(s) in {} …]\n",
                    idx - selected_indices[pos - 1] - 1,
                    f.prev_conversation.display()
                );
            }
            let body = if turn.text.chars().count() <= cap {
                turn.text.clone()
            } else {
                let head: String = turn.text.chars().take(cap).collect();
                let rest = turn.text.chars().count() - cap;
                format!("{head}\n[… {rest} more characters in {}]", f.prev_conversation.display())
            };
            let _ = writeln!(out, "[Historical {}]\n{body}\n", turn.role);
        }
    }

    if let Some(g) = f.git_status.filter(|g| !g.trim().is_empty()) {
        let _ = write!(out, "git status:\n{}\n", g.trim_end());
    }
    if f.yolo {
        out.push_str("\nNote: /yolo mode is active.\n");
    }
    let _ = write!(
        out,
        "\nEarlier conversation, messages only: {}{TRANSCRIPT_LABEL}{}",
        f.prev_conversation.display(),
        f.prev_transcript.display()
    );
    out
}

/// Extract clean user/assistant prose turns from a Chicken `HistoryItem` list for handoff.
pub fn extract_handoff_turns(history: &[crate::types::HistoryItem]) -> Vec<HandoffTurn> {
    use crate::types::{HistoryItem, UserSource};
    let mut turns = Vec::new();
    for item in history {
        match item {
            HistoryItem::User {
                source: UserSource::Human | UserSource::Legacy,
                text,
                ..
            } if !text.trim().is_empty() && previous_transcript(text).is_none() => {
                turns.push(HandoffTurn {
                    role: "user",
                    text: text.trim().to_owned(),
                });
            }
            HistoryItem::AssistantMessage { text, .. } if !text.trim().is_empty() => {
                turns.push(HandoffTurn {
                    role: "assistant",
                    text: text.trim().to_owned(),
                });
            }
            _ => {}
        }
    }
    turns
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

    #[test]
    fn provider_handoff_links_previous_thread_and_roundtrips_transcript_link() {
        let turns = vec![
            HandoffTurn { role: "user", text: "Fix the race condition".into() },
            HandoffTurn { role: "assistant", text: "Found the lock ordering issue.".into() },
        ];
        let msg = provider_handoff_message(&ProviderHandoffFacts {
            prev_session_id: "019c0000-0000-7000-8000-000000000001",
            prev_provider: "Codex",
            prev_model: "gpt-6.3-astra",
            turns: &turns,
            git_status: Some(" M src/lib.rs"),
            yolo: false,
            prev_conversation: Path::new("/home/u/.chicken/sessions/prev/conversation.md"),
            prev_transcript: Path::new("/home/u/.chicken/sessions/prev/transcript.md"),
        });
        assert_eq!(
            previous_transcript(&msg),
            Some("/home/u/.chicken/sessions/prev/transcript.md")
        );
        assert!(msg.contains("Fix the race condition"));
        assert!(msg.contains("Found the lock ordering issue."));
        assert!(msg.contains("Provider context handoff from Codex (gpt-6.3-astra)"));
    }
}
