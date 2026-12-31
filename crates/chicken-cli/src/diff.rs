//! Lightweight async Git workspace diff tracker baselined to the session's launch tree.
//!
//! Structured `edit` tool diffstats miss changes made through `bash`, python scripts, `sed`,
//! formatters, and subagent shell commands. This tracker snapshots only already-dirty files
//! once at session launch (read-only `--no-optional-locks`) and refreshes asynchronously on
//! potentially mutating completions (coalesced with a short debounce). Outside a git repo,
//! callers fall back to structured session diffstats.
use chicken_core::types::{ActivityCategory, AgentEvent};
use similar::{DiffTag, TextDiff};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::sync::mpsc;

/// Skip snapshotting or line-diffing individual files larger than this.
const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
/// Cap total in-memory baseline storage for dirty working trees.
const MAX_BASELINE_BYTES: usize = 16 * 1024 * 1024;
/// Coalesce bursts of parallel subagent completions into one git invocation.
const DEBOUNCE: Duration = Duration::from_millis(80);

/// Handle owned by the UI loop to request refreshes and receive updated session deltas.
pub struct DiffTracker {
    trigger: mpsc::UnboundedSender<()>,
    /// `None` until the first git snapshot finishes (or forever outside a git repo).
    pub stat: Option<(usize, usize)>,
}

impl DiffTracker {
    /// Start the background worker for `cwd`. Returns the tracker handle and the receiver
    /// delivering updated `(added, removed)` line counts since session launch.
    pub fn spawn(cwd: PathBuf) -> (Self, mpsc::UnboundedReceiver<(usize, usize)>) {
        let (trigger, mut trigger_rx) = mpsc::unbounded_channel();
        let (result_tx, result_rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let Ok(Some(baseline)) =
                tokio::task::spawn_blocking(move || Baseline::capture(&cwd)).await
            else {
                return;
            };
            let baseline = std::sync::Arc::new(baseline);
            // Send an initial (0, 0) once the git baseline is active so the footer knows
            // this is a tracked git session.
            if result_tx.send((0, 0)).is_err() {
                return;
            }
            while trigger_rx.recv().await.is_some() {
                while trigger_rx.try_recv().is_ok() {}
                tokio::time::sleep(DEBOUNCE).await;
                while trigger_rx.try_recv().is_ok() {}
                let b = baseline.clone();
                if let Ok(Some(stat)) =
                    tokio::task::spawn_blocking(move || b.compute_delta()).await
                    && result_tx.send(stat).is_err()
                {
                    break;
                }
            }
        });
        (Self { trigger, stat: None }, result_rx)
    }

    pub fn maybe_refresh(&self, ev: &AgentEvent) {
        if should_refresh(ev) {
            let _ = self.trigger.send(());
        }
    }

    /// Force an immediate workspace diff refresh (e.g., after a user `!` shell command).
    pub fn refresh(&self) {
        let _ = self.trigger.send(());
    }

    /// Resolve the diffstat to display in the footer, falling back to structured edits
    /// outside a git repo or before the baseline completes.
    pub fn resolve(&self, fallback: Option<(usize, usize)>) -> Option<(usize, usize)> {
        match self.stat {
            Some((a, r)) => (a > 0 || r > 0).then_some((a, r)),
            None => fallback,
        }
    }
}

/// Only refresh after events that can mutate files on disk (including inside subagents).
pub fn should_refresh(ev: &AgentEvent) -> bool {
    let mut cur = ev;
    while let AgentEvent::Subagent { event, .. } = cur {
        cur = event;
    }
    match cur {
        AgentEvent::ToolActivityFinished { category, .. } => matches!(
            category,
            ActivityCategory::Edit
                | ActivityCategory::Write
                | ActivityCategory::Bash
                | ActivityCategory::Agent
                | ActivityCategory::Mcp
        ),
        AgentEvent::CodeBlockExecuted { .. }
        | AgentEvent::BackgroundJobCompleted { .. }
        | AgentEvent::TurnFinished { .. } => true,
        _ => false,
    }
}

enum DirtyBaseline {
    /// Text snapshot captured at launch (empty vec if file did not exist / was deleted).
    Snapshot(Vec<u8>),
    /// Binary or skipped due to size/budget cap at launch: ignore in delta calculations.
    Skipped,
}

struct Baseline {
    root: PathBuf,
    head: Option<String>,
    /// Files already modified, staged, deleted, renamed, or untracked at launch.
    dirty: HashMap<PathBuf, DirtyBaseline>,
}

impl Baseline {
    fn capture(cwd: &Path) -> Option<Self> {
        let root_out = git(cwd, &["rev-parse", "--show-toplevel"])?;
        let root = PathBuf::from(String::from_utf8_lossy(&root_out).trim());
        if !root.is_dir() {
            return None;
        }
        let head = git(&root, &["rev-parse", "--verify", "HEAD"])
            .map(|b| String::from_utf8_lossy(&b).trim().to_owned())
            .filter(|s| !s.is_empty());
        let status_bytes =
            git(&root, &["status", "--porcelain=v1", "-z", "--untracked-files=all"])?;
        let entries = parse_porcelain_z(&status_bytes);
        let mut dirty = HashMap::with_capacity(entries.len());
        let mut budget = MAX_BASELINE_BYTES;
        for (path, _, orig_path) in entries {
            let full = root.join(&path);
            let entry = if !full.exists() {
                DirtyBaseline::Snapshot(Vec::new())
            } else {
                match read_text_file(&full, Some(&mut budget)) {
                    Some(bytes) => DirtyBaseline::Snapshot(bytes),
                    None => DirtyBaseline::Skipped,
                }
            };
            dirty.insert(path, entry);
            if let Some(orig) = orig_path {
                // Pre-launch rename/copy source path was already moved before session start.
                dirty.entry(orig).or_insert(DirtyBaseline::Skipped);
            }
        }
        Some(Self { root, head, dirty })
    }

    fn compute_delta(&self) -> Option<(usize, usize)> {
        let mut added = 0usize;
        let mut removed = 0usize;

        // 1. Tracked files that were clean at launch: let git compute exact numstat in C.
        if let Some(head) = &self.head
            && let Some(out) = git(&self.root, &["diff", "--numstat", "--no-renames", "-z", head])
        {
            for (path, a, r) in parse_numstat_z(&out) {
                if !self.dirty.contains_key(&path) {
                    added += a;
                    removed += r;
                }
            }
        }

        // 2. Files that were already dirty/untracked at launch: diff against launch snapshot.
        for (path, baseline) in &self.dirty {
            let DirtyBaseline::Snapshot(old) = baseline else {
                continue;
            };
            let full = self.root.join(path);
            let new_buf = if !full.exists() {
                Vec::new()
            } else {
                let Some(bytes) = read_text_file(&full, None) else {
                    continue;
                };
                bytes
            };
            if old.as_slice() == new_buf.as_slice() {
                continue;
            }
            let (a, r) = diff_line_counts(old, &new_buf);
            added += a;
            removed += r;
        }

        // 3. Brand-new untracked (or unborn-HEAD staged) files not present in baseline.dirty.
        if let Some(status_bytes) = git(
            &self.root,
            &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
        ) {
            let mut seen_new = HashSet::new();
            for (path, code, _) in parse_porcelain_z(&status_bytes) {
                let is_untracked = code == *b"??";
                let is_unborn_new = self.head.is_none();
                if (is_untracked || is_unborn_new)
                    && !self.dirty.contains_key(&path)
                    && seen_new.insert(path.clone())
                    && let Some(bytes) = read_text_file(&self.root.join(&path), None)
                {
                    added += count_lines(&bytes);
                }
            }
        }

        Some((added, removed))
    }
}

fn git(dir: &Path, args: &[&str]) -> Option<Vec<u8>> {
    // Always run diffstat `git` inside Chicken's standard credential fence so in-repo
    // `.gitattributes` filters or repo config can never read protected credentials.
    let home = chicken_core::auth::chicken_home();
    let mut full_args = vec![
        "--no-optional-locks",
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "diff.external=",
        "-c",
        "core.sshCommand=false",
        "-c",
        "core.pager=cat",
    ];
    full_args.extend_from_slice(args);
    let out = chicken_core::security::fenced_command(
        "git",
        &full_args,
        chicken_core::security::FenceMode::Standard,
        &home,
    )
    .current_dir(dir)
    .stdin(std::process::Stdio::null())
    .output()
    .ok()?;
    out.status.success().then_some(out.stdout)
}

/// Parse `git status --porcelain=v1 -z` into `(relative_path, [X, Y], optional_rename_source)`.
fn parse_porcelain_z(bytes: &[u8]) -> Vec<(PathBuf, [u8; 2], Option<PathBuf>)> {
    let mut out = Vec::new();
    let mut parts = bytes.split(|&b| b == 0);
    while let Some(entry) = parts.next() {
        if entry.len() < 4 || entry[2] != b' ' {
            continue;
        }
        let code = [entry[0], entry[1]];
        let path = PathBuf::from(String::from_utf8_lossy(&entry[3..]).into_owned());
        // Renames/copies emit an extra NUL-terminated source path immediately after.
        let orig = if matches!(code[0], b'R' | b'C') || matches!(code[1], b'R' | b'C') {
            parts
                .next()
                .filter(|b| !b.is_empty())
                .map(|b| PathBuf::from(String::from_utf8_lossy(b).into_owned()))
        } else {
            None
        };
        out.push((path, code, orig));
    }
    out
}

/// Parse `git diff --numstat --no-renames -z` into `(path, added, removed)`.
fn parse_numstat_z(bytes: &[u8]) -> Vec<(PathBuf, usize, usize)> {
    let mut out = Vec::new();
    for entry in bytes.split(|&b| b == 0) {
        if entry.is_empty() {
            continue;
        }
        let mut fields = entry.splitn(3, |&b| b == b'\t');
        let (Some(a), Some(r), Some(path)) = (fields.next(), fields.next(), fields.next()) else {
            continue;
        };
        if a == b"-" || r == b"-" || path.is_empty() {
            continue;
        }
        let Ok(a) = std::str::from_utf8(a).unwrap_or("").parse::<usize>() else {
            continue;
        };
        let Ok(r) = std::str::from_utf8(r).unwrap_or("").parse::<usize>() else {
            continue;
        };
        out.push((PathBuf::from(String::from_utf8_lossy(path).into_owned()), a, r));
    }
    out
}

fn read_text_file(path: &Path, budget: Option<&mut usize>) -> Option<Vec<u8>> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_FILE_BYTES {
        return None;
    }
    if let Some(ref b) = budget
        && meta.len() as usize > **b
    {
        return None;
    }
    let bytes = fs::read(path).ok()?;
    if bytes.iter().take(8192).any(|&b| b == 0) {
        return None;
    }
    if let Some(b) = budget {
        *b = b.saturating_sub(bytes.len());
    }
    Some(bytes)
}

fn count_lines(bytes: &[u8]) -> usize {
    if bytes.is_empty() {
        return 0;
    }
    let nl = bytes.iter().filter(|&&b| b == b'\n').count();
    nl + usize::from(!bytes.ends_with(b"\n"))
}

fn diff_line_counts(old: &[u8], new: &[u8]) -> (usize, usize) {
    let old_s = String::from_utf8_lossy(old);
    let new_s = String::from_utf8_lossy(new);
    let diff = TextDiff::from_lines(old_s.as_ref(), new_s.as_ref());
    let mut added = 0;
    let mut removed = 0;
    for op in diff.ops() {
        match op.tag() {
            DiffTag::Equal => {}
            DiffTag::Insert => added += op.new_range().len(),
            DiffTag::Delete => removed += op.old_range().len(),
            DiffTag::Replace => {
                removed += op.old_range().len();
                added += op.new_range().len();
            }
        }
    }
    (added, removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn run_git(dir: &Path, args: &[&str]) {
        let ok = Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?} failed");
    }

    #[test]
    fn non_git_directory_returns_none_for_fallback() {
        let dir = tempfile::tempdir().unwrap();
        assert!(Baseline::capture(dir.path()).is_none());
    }

    #[test]
    fn dirty_baseline_counts_only_new_session_edits_and_untracked_files() {
        let dir = tempfile::tempdir().unwrap();
        run_git(dir.path(), &["init", "-q"]);
        fs::write(dir.path().join("clean.rs"), "a\nb\nc\n").unwrap();
        fs::write(dir.path().join("dirty.rs"), "1\n2\n3\n").unwrap();
        run_git(dir.path(), &["add", "."]);
        run_git(dir.path(), &["commit", "-q", "-m", "init"]);

        // Preexisting uncommitted edits before the session starts.
        fs::write(dir.path().join("dirty.rs"), "1\n2\npreexisting\n3\n").unwrap();
        fs::write(dir.path().join("pre_untracked.rs"), "u1\nu2\n").unwrap();

        let baseline = Baseline::capture(dir.path()).expect("git baseline");
        assert_eq!(baseline.compute_delta(), Some((0, 0)));

        // Session edits: clean file (+2 -1), already-dirty file (+1 -1), and new untracked (+3).
        fs::write(dir.path().join("clean.rs"), "a\nb2\nb3\nc\n").unwrap();
        fs::write(dir.path().join("dirty.rs"), "1\n2\nupdated\n3\n").unwrap();
        fs::write(dir.path().join("new_file.rs"), "x\ny\nz\n").unwrap();
        assert_eq!(baseline.compute_delta(), Some((6, 2)));
    }
}
