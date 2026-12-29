use anyhow::{Context, Result, anyhow, bail};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex as StdMutex, Weak};

/// Lark grammar for OpenAI's freeform `apply_patch` tool (identical structure to Codex's native prior).
pub const APPLY_PATCH_LARK_GRAMMAR: &str = r#"
start: begin_patch hunk+ end_patch
begin_patch: "*** Begin Patch" LF
end_patch: "*** End Patch" LF?

hunk: add_hunk | delete_hunk | update_hunk
add_hunk: "*** Add File: " filename LF add_line+
delete_hunk: "*** Delete File: " filename LF
update_hunk: "*** Update File: " filename LF change_move? change?

filename: /(.+)/
add_line: "+" /(.*)/ LF -> line

change_move: "*** Move to: " filename LF
change: (change_context | change_line)+ eof_line?
change_context: ("@@" | "@@ " /(.+)/) LF
change_line: ("+" | "-" | " ") /(.*)/ LF
eof_line: "*** End of File" LF

%import common.LF
"#;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileDelta {
    pub path: String,
    pub action: String,
    pub added: usize,
    pub removed: usize,
    /// Source path of a move (`path` is the destination).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// Number of hunks applied to an updated/moved file.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub hunks: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub syntax_warning: Option<String>,
    /// Numbered lines of the file as read back from disk after the commit, around each hunk.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_snippet: Option<String>,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

/// Upper bounds for the preview lines in one edit receipt (all files together).
const RECEIPT_MAX_LINES: usize = 40;
const RECEIPT_MAX_BYTES: usize = 3000;

/// The tool output for a successful edit:
/// `updated path (+8 -3) · 2 hunks` per file, then numbered lines of the result around each hunk.
pub fn render_receipt(deltas: &[FileDelta]) -> String {
    let mut out = String::new();
    let (mut lines, mut bytes, mut omitted) = (0usize, 0usize, 0usize);
    for d in deltas {
        match (&d.from, d.action.as_str()) {
            (Some(from), "moved") => out.push_str(&format!("moved {from} → {}", d.path)),
            _ => out.push_str(&format!("{} {}", d.action, d.path)),
        }
        if !(d.action == "moved" && d.added == 0 && d.removed == 0 && d.hunks == 0) {
            out.push_str(&format!(" (+{} -{})", d.added, d.removed));
        }
        if d.hunks > 0 {
            let s = if d.hunks == 1 { "" } else { "s" };
            out.push_str(&format!(" · {} hunk{s}", d.hunks));
        }
        out.push('\n');
        if let Some(w) = &d.syntax_warning {
            out.push_str(&format!("  syntax warning: {w}\n"));
        }
        for l in d.updated_snippet.iter().flat_map(|s| s.lines()) {
            if lines < RECEIPT_MAX_LINES && bytes + l.len() < RECEIPT_MAX_BYTES {
                out.push_str(l);
                out.push('\n');
                lines += 1;
                bytes += l.len() + 1;
            } else {
                omitted += 1;
            }
        }
    }
    if omitted > 0 {
        let s = if omitted == 1 { "" } else { "s" };
        out.push_str(&format!("[{omitted} more preview line{s} omitted]\n"));
    }
    out.trim_end().to_string()
}

/// A validation failure the model can act on. Rendered as `{msg}\nNo files changed. {hint}`.
#[derive(Debug)]
struct PatchError {
    msg: String,
    hint: String,
}

impl fmt::Display for PatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.msg)
    }
}

impl std::error::Error for PatchError {}

fn perr(msg: impl Into<String>, hint: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(PatchError {
        msg: msg.into(),
        hint: hint.into(),
    })
}

#[derive(Debug, Clone)]
enum PatchOp {
    Add {
        path: String,
        lines: Vec<String>,
    },
    Delete {
        path: String,
    },
    Update {
        path: String,
        move_to: Option<String>,
        hunks: Vec<UpdateHunk>,
    },
}

#[derive(Debug, Clone)]
struct UpdateHunk {
    /// `@@ <text>` lines before the hunk, outermost first; each is searched after the previous.
    headers: Vec<String>,
    lines: Vec<(char, String)>, // ' ', '-', '+'
    is_eof: bool,
}

enum Undo {
    Remove(PathBuf),
    Restore(PathBuf, String, fs::Permissions),
}

// ---------------------------------------------------------------------------------------------
// Per-path write serialization (shared by every broker in the process: parent and subagents).

type PathLock = Arc<tokio::sync::Mutex<()>>;
static PATH_LOCKS: LazyLock<StdMutex<HashMap<PathBuf, Weak<tokio::sync::Mutex<()>>>>> =
    LazyLock::new(Default::default);

/// Identity of a path for locking: symlinks resolved where the file (or its parent) exists.
fn lock_key(path: &Path) -> PathBuf {
    if let Ok(p) = fs::canonicalize(path) {
        return p;
    }
    let mut lexical = PathBuf::new();
    for c in path.components() {
        match c {
            Component::ParentDir => {
                lexical.pop();
            }
            Component::CurDir => {}
            other => lexical.push(other),
        }
    }
    match (lexical.parent(), lexical.file_name()) {
        (Some(parent), Some(name)) => fs::canonicalize(parent)
            .map(|p| p.join(name))
            .unwrap_or(lexical),
        _ => lexical,
    }
}

/// Lock every path (in a stable order, so overlapping lock sets cannot deadlock). Writes to the
/// same file from concurrent tool calls then run one after another instead of interleaving.
pub async fn lock_paths(
    paths: impl IntoIterator<Item = PathBuf>,
) -> Vec<tokio::sync::OwnedMutexGuard<()>> {
    let mut keys: Vec<PathBuf> = paths.into_iter().map(|p| lock_key(&p)).collect();
    keys.sort();
    keys.dedup();
    let locks: Vec<PathLock> = {
        let mut table = PATH_LOCKS.lock().unwrap_or_else(|e| e.into_inner());
        table.retain(|_, w| w.strong_count() > 0);
        keys.into_iter()
            .map(|k| {
                if let Some(l) = table.get(&k).and_then(Weak::upgrade) {
                    return l;
                }
                let l = PathLock::default();
                table.insert(k, Arc::downgrade(&l));
                l
            })
            .collect()
    };
    let mut guards = Vec::with_capacity(locks.len());
    for l in locks {
        guards.push(l.lock_owned().await);
    }
    guards
}

/// Every path a patch reads or writes (empty if it does not parse; `apply` reports that).
pub fn patch_paths(cwd: &Path, patch_text: &str) -> Vec<PathBuf> {
    let Ok(ops) = parse_patch(patch_text) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for op in ops {
        match op {
            PatchOp::Add { path, .. } | PatchOp::Delete { path } => {
                out.push(resolve_path(cwd, &path))
            }
            PatchOp::Update { path, move_to, .. } => {
                out.push(resolve_path(cwd, &path));
                out.extend(move_to.map(|m| resolve_path(cwd, &m)));
            }
        }
    }
    out
}

/// `apply_patch_atomic` while holding the per-path locks of every file the patch touches.
pub async fn apply_patch_serialized(cwd: &Path, patch_text: &str) -> Result<Vec<FileDelta>> {
    let _guards = lock_paths(patch_paths(cwd, patch_text)).await;
    apply_patch_atomic(cwd, patch_text)
}

// ---------------------------------------------------------------------------------------------
// Commit helpers.

#[cfg(test)]
type CommitHook = Box<dyn FnMut(&Path)>;

#[cfg(test)]
thread_local! {
    /// Runs just before each file is committed (tests use it to simulate concurrent writers).
    static BEFORE_COMMIT: std::cell::RefCell<Option<CommitHook>> =
        std::cell::RefCell::new(None);
}

fn before_commit(_path: &Path) {
    #[cfg(test)]
    BEFORE_COMMIT.with(|h| {
        if let Some(f) = h.borrow_mut().as_mut() {
            f(_path)
        }
    });
}

fn remove_original(path: &Path, original: &str, undo: &mut Vec<Undo>) -> Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file() || fs::read_to_string(path)? != original {
        bail!(
            "cannot remove changed or non-regular file '{}'",
            path.display()
        );
    }
    fs::remove_file(path)?;
    undo.push(Undo::Restore(
        path.to_owned(),
        original.to_owned(),
        meta.permissions(),
    ));
    Ok(())
}

fn write_new(target: &Path, content: &str, undo: &mut Vec<Undo>) -> Result<fs::File> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut file = fs::File::create_new(target)?;
    undo.push(Undo::Remove(target.to_owned()));
    file.write_all(content.as_bytes())?;
    Ok(file)
}

fn changed_while_writing(rel: &str) -> anyhow::Error {
    perr(
        format!("{rel} changed on disk while the patch was being written."),
        "Something else modified it at the same moment; re-read the changed region and retry.",
    )
}

/// Replace `path` (following symlinks) with `content` via a temp file and rename, after
/// checking that it still holds `expected`. Falls back to an in-place write when the directory
/// does not allow creating the temp file.
fn replace_file(
    path: &Path,
    rel: &str,
    content: &str,
    expected: &str,
    undo: &mut Vec<Undo>,
) -> Result<()> {
    let real = fs::canonicalize(path)?;
    let meta = fs::metadata(&real)?;
    if !meta.is_file() {
        bail!("not a regular file");
    }
    let permissions = meta.permissions();
    let name = real
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = real.with_file_name(format!(
        ".{name}.{}.chicken-tmp",
        uuid::Uuid::now_v7().simple()
    ));
    match fs::File::create_new(&tmp) {
        Ok(mut file) => {
            let staged = (|| -> Result<()> {
                file.write_all(content.as_bytes())?;
                file.set_permissions(permissions.clone())?;
                file.sync_all()?;
                drop(file);
                if fs::read_to_string(&real)? != expected {
                    return Err(changed_while_writing(rel));
                }
                fs::rename(&tmp, &real)?;
                Ok(())
            })();
            if staged.is_err() {
                let _ = fs::remove_file(&tmp);
            }
            staged?;
        }
        Err(_) => {
            if fs::read_to_string(&real)? != expected {
                return Err(changed_while_writing(rel));
            }
            let mut file = fs::OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(&real)?;
            undo.push(Undo::Restore(real, expected.to_owned(), permissions));
            file.write_all(content.as_bytes())?;
            return Ok(());
        }
    }
    undo.push(Undo::Restore(real, expected.to_owned(), permissions));
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Apply.

/// Validate all hunks first. Roll back file changes on I/O errors; this is not crash-atomic.
pub fn apply_patch_atomic(cwd: &Path, patch_text: &str) -> Result<Vec<FileDelta>> {
    let mut undo = Vec::new();
    let err = match apply(cwd, patch_text, &mut undo) {
        Ok(deltas) => return Ok(deltas),
        Err(err) => err,
    };
    let mut failures = Vec::new();
    for change in undo.into_iter().rev() {
        let (path, result) = match change {
            Undo::Remove(path) => {
                let result = fs::remove_file(&path);
                (path, result)
            }
            Undo::Restore(path, content, permissions) => {
                let result = fs::write(&path, content)
                    .and_then(|()| fs::set_permissions(&path, permissions));
                (path, result)
            }
        };
        if let Err(e) = result {
            failures.push(format!("{}: {e}", path.display()));
        }
    }
    if !failures.is_empty() {
        bail!("{err:#}\nRollback incomplete: {}", failures.join("; "));
    }
    if let Some(pe) = err.downcast_ref::<PatchError>() {
        bail!("{}\nNo files changed. {}", pe.msg, pe.hint);
    }
    bail!("{err:#}\nNo files changed.")
}

fn apply(cwd: &Path, patch_text: &str, undo: &mut Vec<Undo>) -> Result<Vec<FileDelta>> {
    let ops = parse_patch(patch_text)?;
    if ops.is_empty() {
        bail!("empty patch (no file operations found)");
    }

    // Phase 1: match every hunk against the files in memory before touching disk.
    enum Staged {
        Add {
            abs: PathBuf,
            rel: String,
            content: String,
            added: usize,
        },
        Delete {
            abs: PathBuf,
            rel: String,
            original: String,
        },
        Update {
            abs: PathBuf,
            rel: String,
            dest: Option<(PathBuf, String)>,
            hunks: Vec<UpdateHunk>,
            original: String,
            applied: Applied,
        },
    }

    let exists = |p: &Path| fs::symlink_metadata(p).is_ok();
    let mut freed: HashSet<PathBuf> = HashSet::new(); // deleted or moved away earlier in this patch
    let mut staged: Vec<Staged> = Vec::new();
    for op in ops {
        match op {
            PatchOp::Add { path, lines } => {
                let abs = resolve_path(cwd, &path);
                if exists(&abs) && !freed.remove(&abs) {
                    return Err(perr(
                        format!("Cannot add {path}: it already exists."),
                        format!("Use *** Update File: {path} to change it."),
                    ));
                }
                let content = if lines.is_empty() {
                    String::new()
                } else {
                    lines.join("\n") + "\n"
                };
                staged.push(Staged::Add {
                    abs,
                    rel: path,
                    added: lines.len(),
                    content,
                });
            }
            PatchOp::Delete { path } => {
                let abs = resolve_path(cwd, &path);
                let original = fs::read_to_string(&abs)
                    .with_context(|| format!("cannot delete missing file '{path}'"))?;
                freed.insert(abs.clone());
                staged.push(Staged::Delete {
                    abs,
                    rel: path,
                    original,
                });
            }
            PatchOp::Update {
                path,
                move_to,
                hunks,
            } => {
                let abs = resolve_path(cwd, &path);
                let original = fs::read_to_string(&abs)
                    .with_context(|| format!("cannot read file to update: '{path}'"))?;
                if hunks.is_empty() && move_to.is_none() {
                    return Err(perr(
                        format!("*** Update File: {path} has no hunks."),
                        "Add the -/+ lines for the change.",
                    ));
                }
                let applied = compute_update(&original, &hunks, &path)?;
                let dest = match move_to {
                    Some(d) => {
                        let dabs = resolve_path(cwd, &d);
                        if dabs != abs {
                            if exists(&dabs) && !freed.remove(&dabs) {
                                return Err(perr(
                                    format!("Cannot move {path} to {d}: {d} already exists."),
                                    "Pick a new destination, or delete it first in the same patch.",
                                ));
                            }
                            freed.insert(abs.clone());
                            Some((dabs, d))
                        } else {
                            None
                        }
                    }
                    None => None,
                };
                staged.push(Staged::Update {
                    abs,
                    rel: path,
                    dest,
                    hunks,
                    original,
                    applied,
                });
            }
        }
    }

    // Phase 2: commit. Each update re-checks the file just before writing; if something else
    // changed it since phase 1, the hunks are matched once more against the new contents.
    let mut deltas = Vec::new();
    for item in staged {
        match item {
            Staged::Delete { abs, rel, original } => {
                before_commit(&abs);
                let removed = original.lines().count();
                remove_original(&abs, &original, undo)
                    .with_context(|| format!("cannot delete '{rel}'"))?;
                deltas.push(FileDelta {
                    path: rel,
                    action: "deleted".into(),
                    added: 0,
                    removed,
                    from: None,
                    hunks: 0,
                    syntax_warning: None,
                    updated_snippet: None,
                });
            }
            Staged::Add {
                abs,
                rel,
                content,
                added,
            } => {
                before_commit(&abs);
                write_new(&abs, &content, undo).with_context(|| format!("cannot write '{rel}'"))?;
                deltas.push(FileDelta {
                    syntax_warning: fast_syntax_check(&abs, &content),
                    path: rel,
                    action: "added".into(),
                    added,
                    removed: 0,
                    from: None,
                    hunks: 0,
                    updated_snippet: None,
                });
            }
            Staged::Update {
                abs,
                rel,
                dest,
                hunks,
                original,
                applied,
            } => {
                before_commit(&abs);
                let current = fs::read_to_string(&abs).with_context(|| {
                    format!("{rel} disappeared while the patch was being applied")
                })?;
                let (base, applied) = if current == original {
                    (original, applied)
                } else {
                    match compute_update(&current, &hunks, &rel) {
                        Ok(a) => (current, a),
                        Err(e) => {
                            let (msg, hint) = match e.downcast_ref::<PatchError>() {
                                Some(pe) => (pe.msg.clone(), pe.hint.clone()),
                                None => (format!("{e:#}"), String::new()),
                            };
                            return Err(perr(
                                format!(
                                    "{rel} changed on disk since the patch was read (another edit or command wrote to it), and the patch no longer applies:\n{msg}"
                                ),
                                if hint.is_empty() {
                                    "Re-read the changed region and retry.".to_string()
                                } else {
                                    hint
                                },
                            ));
                        }
                    }
                };
                let (target, target_rel, action, from) = match dest {
                    Some((dabs, drel)) => {
                        let file = write_new(&dabs, &applied.content, undo)
                            .with_context(|| format!("cannot write '{drel}'"))?;
                        file.set_permissions(fs::metadata(&abs)?.permissions())?;
                        remove_original(&abs, &base, undo)
                            .map_err(|_| changed_while_writing(&rel))?;
                        (dabs, drel, "moved", Some(rel))
                    }
                    None => {
                        replace_file(&abs, &rel, &applied.content, &base, undo).map_err(|e| {
                            if e.is::<PatchError>() {
                                e
                            } else {
                                e.context(format!("cannot write '{rel}'"))
                            }
                        })?;
                        (abs, rel, "updated", None)
                    }
                };
                // Read back what actually landed so the receipt reflects the disk, not memory.
                let landed =
                    fs::read_to_string(&target).unwrap_or_else(|_| applied.content.clone());
                deltas.push(FileDelta {
                    syntax_warning: fast_syntax_check(&target, &landed),
                    updated_snippet: build_preview(&landed, &applied.regions),
                    path: target_rel,
                    action: action.into(),
                    added: applied.added,
                    removed: applied.removed,
                    from,
                    hunks: hunks.len(),
                });
            }
        }
    }

    Ok(deltas)
}

fn resolve_path(cwd: &Path, p: &str) -> PathBuf {
    let pb = PathBuf::from(p);
    if pb.is_absolute() { pb } else { cwd.join(pb) }
}

// ---------------------------------------------------------------------------------------------
// Parsing.

static UNIFIED_RANGE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^-\d+(?:,\d+)?\s+\+\d+(?:,\d+)?\s*@@\s*(.*)$").unwrap());

/// The text of a `@@` line, or None for a bare separator. A unified-diff range such as
/// `@@ -12,7 +12,8 @@ fn foo()` keeps only its trailing context (`fn foo()`).
fn header_text(line: &str) -> Option<String> {
    let mut hdr = line.strip_prefix("@@").unwrap_or("").trim();
    if let Some(c) = UNIFIED_RANGE.captures(hdr) {
        hdr = c.get(1).map_or("", |m| m.as_str()).trim();
    }
    let hdr = hdr.strip_suffix("@@").unwrap_or(hdr).trim();
    (!hdr.is_empty()).then(|| hdr.to_string())
}

fn parse_patch(text: &str) -> Result<Vec<PatchOp>> {
    let raw_lines: Vec<&str> = text.lines().collect();
    let start = raw_lines
        .iter()
        .position(|l| l.trim() == "*** Begin Patch")
        .ok_or_else(|| anyhow!("missing '*** Begin Patch' header"))?;
    let mut i = start + 1;
    let mut ops = Vec::new();

    while i < raw_lines.len() {
        let line = raw_lines[i];
        if line.trim() == "*** End Patch" {
            break;
        }
        if let Some(path) = line.strip_prefix("*** Add File: ") {
            let path = path.trim().to_string();
            i += 1;
            let mut lines = Vec::new();
            while i < raw_lines.len() && !raw_lines[i].starts_with("*** ") {
                if let Some(rest) = raw_lines[i].strip_prefix('+') {
                    lines.push(rest.to_string());
                } else {
                    lines.push(raw_lines[i].to_string());
                }
                i += 1;
            }
            ops.push(PatchOp::Add { path, lines });
        } else if let Some(path) = line.strip_prefix("*** Delete File: ") {
            ops.push(PatchOp::Delete {
                path: path.trim().to_string(),
            });
            i += 1;
        } else if let Some(path) = line.strip_prefix("*** Update File: ") {
            let path = path.trim().to_string();
            i += 1;
            let mut move_to = None;
            if i < raw_lines.len() {
                if let Some(dest) = raw_lines[i].strip_prefix("*** Move to: ") {
                    move_to = Some(dest.trim().to_string());
                    i += 1;
                }
            }
            let mut hunks = Vec::new();
            let mut cur_headers: Vec<String> = Vec::new();
            let mut cur_lines: Vec<(char, String)> = Vec::new();

            while i < raw_lines.len() {
                let l = raw_lines[i];
                if l.starts_with("*** Begin Patch")
                    || l.starts_with("*** End Patch")
                    || l.starts_with("*** Add File: ")
                    || l.starts_with("*** Delete File: ")
                    || l.starts_with("*** Update File: ")
                {
                    break;
                }
                if l.trim_end() == "*** End of File" {
                    // Anchors the hunk it closes; anything after it starts a new hunk.
                    if !cur_lines.is_empty() || !cur_headers.is_empty() {
                        hunks.push(UpdateHunk {
                            headers: std::mem::take(&mut cur_headers),
                            lines: std::mem::take(&mut cur_lines),
                            is_eof: true,
                        });
                    }
                    i += 1;
                    continue;
                }
                if l == "@@" || l.starts_with("@@ ") {
                    if !cur_lines.is_empty() {
                        hunks.push(UpdateHunk {
                            headers: std::mem::take(&mut cur_headers),
                            lines: std::mem::take(&mut cur_lines),
                            is_eof: false,
                        });
                    }
                    // Consecutive `@@` lines nest (e.g. `@@ class A` then `@@ def f`).
                    cur_headers.extend(header_text(l));
                    i += 1;
                    continue;
                }
                if let Some(rest) = l.strip_prefix('+') {
                    cur_lines.push(('+', rest.to_string()));
                } else if let Some(rest) = l.strip_prefix('-') {
                    cur_lines.push(('-', rest.to_string()));
                } else if let Some(rest) = l.strip_prefix(' ') {
                    cur_lines.push((' ', rest.to_string()));
                } else if l.is_empty() {
                    cur_lines.push((' ', String::new()));
                } else {
                    cur_lines.push((' ', l.to_string()));
                }
                i += 1;
            }
            if !cur_lines.is_empty() {
                hunks.push(UpdateHunk {
                    headers: cur_headers,
                    lines: cur_lines,
                    is_eof: false,
                });
            }
            ops.push(PatchOp::Update {
                path,
                move_to,
                hunks,
            });
        } else {
            i += 1;
        }
    }

    if i == raw_lines.len() {
        bail!("missing '*** End Patch' footer");
    }
    Ok(ops)
}

// ---------------------------------------------------------------------------------------------
// Matching.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Level {
    Exact,
    TrimEnd,
    Trim,
}

const LEVELS: [Level; 3] = [Level::Exact, Level::TrimEnd, Level::Trim];

fn same(level: Level, a: &str, b: &str) -> bool {
    match level {
        Level::Exact => a == b,
        Level::TrimEnd => a.trim_end() == b.trim_end(),
        Level::Trim => a.trim() == b.trim(),
    }
}

fn matches_at(lines: &[String], pat: &[&str], idx: usize, level: Level) -> bool {
    idx + pat.len() <= lines.len()
        && lines[idx..idx + pat.len()]
            .iter()
            .zip(pat)
            .all(|(a, b)| same(level, a, b))
}

/// The file being patched, with each line's 1-based number in the file as it was on disk
/// (None for lines inserted by an earlier hunk), so errors cite numbers the model has seen.
struct Buf {
    lines: Vec<String>,
    origin: Vec<Option<usize>>,
}

impl Buf {
    fn line_no(&self, idx: usize) -> usize {
        self.origin.get(idx).copied().flatten().unwrap_or(idx + 1)
    }

    fn numbered(&self, range: std::ops::Range<usize>, max: usize) -> String {
        let range = range.start.min(self.lines.len())..range.end.min(self.lines.len());
        let width = range
            .clone()
            .map(|i| self.line_no(i))
            .max()
            .unwrap_or(1)
            .to_string()
            .len();
        let mut out = String::new();
        for i in range.clone().take(max) {
            out.push_str(&format!(
                "  {:>width$} | {}\n",
                self.line_no(i),
                clip(&self.lines[i], 160)
            ));
        }
        if range.len() > max {
            out.push_str(&format!(
                "  {:>width$} … ({} more)\n",
                "",
                range.len() - max
            ));
        }
        out
    }
}

fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max).collect();
    out.push('…');
    out
}

fn indent_of(s: &str) -> &str {
    &s[..s.len() - s.trim_start().len()]
}

static DEFINITION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"^\s*(?:(?:pub(?:\([^)]*\))?|export|default|async|static|unsafe|extern(?:\s+"[^"]*")?|const|private|public|protected|internal|abstract|final|override|open|inline|virtual)\s+)*(fn|def|class|impl|func|function|struct|enum|trait|mod|interface|module|object|record|namespace)\b(.*)$"#,
    )
    .unwrap()
});

/// "fn first" for the nearest enclosing definition line above `idx` (less indented than it).
fn enclosing_definition(lines: &[String], idx: usize) -> Option<String> {
    let indent = indent_of(lines.get(idx)?).len();
    lines[..idx].iter().rev().find_map(|l| {
        if l.trim().is_empty() || indent_of(l).len() >= indent {
            return None;
        }
        let c = DEFINITION.captures(l)?;
        let kw = &c[1];
        let rest = c[2].trim_start();
        let ident: String = rest
            .chars()
            .take_while(|ch| ch.is_alphanumeric() || matches!(ch, '_' | '$' | '!'))
            .collect();
        let name = if kw != "impl" && !ident.is_empty() {
            format!("{kw} {ident}")
        } else {
            let sig = rest.split(['{', ':']).next().unwrap_or("").trim();
            let sep = if sig.starts_with('<') || sig.is_empty() {
                ""
            } else {
                " "
            };
            format!("{kw}{sep}{sig}")
        };
        Some(clip(&name, 50))
    })
}

fn hunk_label(no: usize, path: &str) -> String {
    format!("hunk #{no} in {path}")
}

fn ambiguous_error(
    buf: &Buf,
    pat: &[&str],
    hunk: &UpdateHunk,
    hits: &[usize],
    no: usize,
    path: &str,
) -> anyhow::Error {
    // Point at the first removed line (what will change); else the first non-blank line.
    let mut old_i = 0usize;
    let mut focus = None;
    for (tag, text) in &hunk.lines {
        if *tag == '+' {
            continue;
        }
        if *tag == '-' {
            focus = Some(old_i);
            break;
        }
        if focus.is_none() && !text.trim().is_empty() {
            focus = Some(old_i);
        }
        old_i += 1;
    }
    let focus = focus.unwrap_or(0).min(pat.len().saturating_sub(1));
    let shown: Vec<usize> = hits.iter().take(6).map(|h| h + focus).collect();
    let width = shown
        .iter()
        .map(|&i| buf.line_no(i))
        .max()
        .unwrap_or(1)
        .to_string()
        .len();
    let mut msg = format!("Ambiguous hunk #{no} in {path}: {} matches.", hits.len());
    for &i in &shown {
        msg.push_str(&format!(
            "\n  {:>width$} | {}",
            buf.line_no(i),
            clip(&buf.lines[i], 120)
        ));
        if let Some(def) = enclosing_definition(&buf.lines, i) {
            msg.push_str(&format!("  (in {def})"));
        }
    }
    if hits.len() > shown.len() {
        msg.push_str(&format!("\n  … and {} more", hits.len() - shown.len()));
    }
    perr(msg, "Add a @@ context line to pick one.")
}

fn no_match_error(buf: &Buf, pat: &[&str], start: usize, no: usize, path: &str) -> anyhow::Error {
    let mut msg = format!("Hunk #{no} in {path} did not match the file.");
    msg.push_str("\nExpected these lines (the hunk's context and - lines):");
    for l in pat.iter().take(8) {
        msg.push_str(&format!("\n  | {}", clip(l, 160)));
    }
    if pat.len() > 8 {
        msg.push_str(&format!("\n  … ({} more)", pat.len() - 8));
    }
    // Closest window: most lines equal ignoring whitespace; ties go to the first at/after `start`.
    let n = buf.lines.len();
    let last = n.saturating_sub(pat.len().min(n));
    let mut best: Option<(usize, usize)> = None;
    for idx in 0..=last {
        let score = pat
            .iter()
            .enumerate()
            .filter(|(k, p)| {
                !p.trim().is_empty() && buf.lines.get(idx + k).is_some_and(|l| l.trim() == p.trim())
            })
            .count();
        let better = match best {
            None => score > 0,
            Some((b, bi)) => score > b || (score == b && bi < start && idx >= start),
        };
        if better {
            best = Some((score, idx));
        }
    }
    let wanted = pat.iter().filter(|p| !p.trim().is_empty()).count();
    match best {
        Some((score, idx)) => {
            let end = (idx + pat.len().max(1)).min(n);
            msg.push_str(&format!(
                "\nClosest lines in the file ({score} of {wanted} agree):\n{}",
                buf.numbered(idx..end, 8).trim_end()
            ));
        }
        None => msg.push_str("\nNo similar lines were found in the file."),
    }
    perr(
        msg,
        "Fix the hunk's context and - lines to match the file exactly, then retry.",
    )
}

/// Find where a hunk's old lines sit. Explicit anchors (`@@` headers, `*** End of File`) are
/// authoritative; a match is "disambiguated" by a header or by following an earlier hunk.
fn locate(
    buf: &Buf,
    pat: &[&str],
    hunk: &UpdateHunk,
    cursor: usize,
    has_prev: bool,
    no: usize,
    path: &str,
) -> Result<(usize, Level)> {
    let lines = &buf.lines;
    let n = lines.len();
    let mut start = cursor.min(n);
    let mut anchored = has_prev;
    for (k, hdr) in hunk.headers.iter().enumerate() {
        let from = start;
        let h = hdr.trim();
        let after = (from..n)
            .find(|&i| lines[i].trim() == h)
            .or_else(|| (from..n).find(|&i| lines[i].contains(h)));
        // The first header of a later hunk may name the block an earlier hunk already entered.
        let before = || {
            (k == 0 && has_prev)
                .then(|| {
                    (0..from)
                        .rev()
                        .find(|&i| lines[i].trim() == h)
                        .or_else(|| (0..from).rev().find(|&i| lines[i].contains(h)))
                })
                .flatten()
        };
        let Some(pos) = after.or_else(before) else {
            let where_ = if k > 0 || has_prev {
                format!(" after line {}", buf.line_no(from.saturating_sub(1)))
            } else {
                String::new()
            };
            return Err(perr(
                format!(
                    "Context line \"@@ {hdr}\" for {} was not found{where_}.",
                    hunk_label(no, path)
                ),
                "Use a line that exists in the file (e.g. the enclosing fn/class line), or drop the text after @@.",
            ));
        };
        start = pos + 1;
        anchored = true;
    }

    if pat.is_empty() {
        // Pure insertion: at the end for `*** End of File`, else right after the header or the
        // previous hunk, else at the end of the file.
        let at = if hunk.is_eof || (hunk.headers.is_empty() && !has_prev) {
            n
        } else {
            start
        };
        return Ok((at, Level::Exact));
    }

    if hunk.is_eof {
        let m = pat.len();
        let mut ends = Vec::new();
        if n >= m {
            ends.push(n - m);
            if n > m && lines[n - 1].trim().is_empty() {
                ends.push(n - m - 1);
            }
        }
        for level in LEVELS {
            if let Some(&idx) = ends
                .iter()
                .find(|&&i| i >= start && matches_at(lines, pat, i, level))
            {
                return Ok((idx, level));
            }
        }
        let elsewhere = LEVELS
            .iter()
            .find_map(|&lv| (0..n).find(|&i| matches_at(lines, pat, i, lv)));
        let mut msg = format!(
            "Hunk #{no} in {path} is marked *** End of File, but the file does not end with its lines"
        );
        match elsewhere {
            Some(i) => msg.push_str(&format!(" (they appear at line {}).", buf.line_no(i))),
            None => msg.push('.'),
        }
        msg.push_str(&format!(
            "\nThe file ends with:\n{}",
            buf.numbered(n.saturating_sub(m.clamp(2, 6))..n, 6)
                .trim_end()
        ));
        return Err(perr(
            msg,
            "Remove *** End of File if the change is not at the end, or match the file's last lines.",
        ));
    }

    let last = n.checked_sub(pat.len());
    for level in LEVELS {
        let hits: Vec<usize> = match last {
            Some(last) if start <= last => (start..=last)
                .filter(|&i| matches_at(lines, pat, i, level))
                .collect(),
            _ => Vec::new(),
        };
        match hits.len() {
            0 => continue,
            1 => return Ok((hits[0], level)),
            _ if anchored => return Ok((hits[0], level)),
            _ => return Err(ambiguous_error(buf, pat, hunk, &hits, no, path)),
        }
    }
    // A later hunk whose lines sit before the previous one (out of order): accept only a
    // unique match, since nothing else disambiguates it.
    if let Some(last) = last.filter(|_| has_prev && hunk.headers.is_empty()) {
        for level in LEVELS {
            let hits: Vec<usize> = (0..=last)
                .filter(|&i| matches_at(lines, pat, i, level))
                .collect();
            match hits.len() {
                0 => continue,
                1 => return Ok((hits[0], level)),
                _ => return Err(ambiguous_error(buf, pat, hunk, &hits, no, path)),
            }
        }
    }
    Err(no_match_error(buf, pat, start, no, path))
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Shift {
    Add(String),
    Remove(String),
}

/// The indentation change from the patch's old lines to the file's, if it is the same for
/// every non-blank line (so re-indenting the replacement keeps relative nesting intact).
fn indent_shift(file: &[String], pat: &[&str]) -> Option<Shift> {
    let mut shift: Option<Shift> = None;
    for (f, p) in file.iter().zip(pat) {
        if f.trim().is_empty() {
            continue;
        }
        let (fi, pi) = (indent_of(f), indent_of(p));
        let s = if let Some(extra) = fi.strip_suffix(pi) {
            Shift::Add(extra.to_string())
        } else {
            Shift::Remove(pi.strip_suffix(fi)?.to_string())
        };
        match &shift {
            None => shift = Some(s),
            Some(prev) if *prev == s => {}
            Some(_) => return None,
        }
    }
    shift
}

fn reindent(line: &str, shift: Option<&Shift>) -> String {
    match shift {
        _ if line.trim().is_empty() => line.to_string(),
        Some(Shift::Add(extra)) => format!("{extra}{line}"),
        Some(Shift::Remove(extra)) => line
            .strip_prefix(extra.as_str())
            .unwrap_or(line)
            .to_string(),
        None => line.to_string(),
    }
}

#[derive(Debug, Clone)]
struct Applied {
    content: String,
    added: usize,
    removed: usize,
    /// Changed line ranges (0-based, end-exclusive) in the new content, one per changing hunk.
    regions: Vec<(usize, usize)>,
}

/// Apply all hunks of one file to `original` in memory. Hunks apply in sequence: each one
/// searches the result of the previous ones, starting where the previous one ended.
fn compute_update(original: &str, hunks: &[UpdateHunk], path: &str) -> Result<Applied> {
    let had_trailing_nl = original.ends_with('\n');
    let newline = if original.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let lines: Vec<String> = original.lines().map(str::to_string).collect();
    let mut buf = Buf {
        origin: (1..=lines.len()).map(Some).collect(),
        lines,
    };
    let (mut added, mut removed) = (0, 0);
    let mut regions: Vec<(usize, usize)> = Vec::new();
    let mut cursor = 0usize;

    for (h, hunk) in hunks.iter().enumerate() {
        let pat: Vec<&str> = hunk
            .lines
            .iter()
            .filter(|(t, _)| *t != '+')
            .map(|(_, l)| l.as_str())
            .collect();
        let (idx, level) = locate(&buf, &pat, hunk, cursor, h > 0, h + 1, path)?;
        let shift = match level {
            Level::Trim => indent_shift(&buf.lines[idx..idx + pat.len()], &pat),
            _ => None,
        };

        let mut new_lines = Vec::new();
        let mut new_origin = Vec::new();
        let mut changed: Option<(usize, usize)> = None;
        let mut mark = |a: usize, b: usize| {
            changed = Some(match changed {
                None => (a, b),
                Some((s, e)) => (s.min(a), e.max(b)),
            })
        };
        let mut old_i = idx;
        for (tag, text) in &hunk.lines {
            match tag {
                '-' => {
                    removed += 1;
                    old_i += 1;
                    mark(new_lines.len(), new_lines.len());
                }
                '+' => {
                    added += 1;
                    mark(new_lines.len(), new_lines.len() + 1);
                    new_lines.push(reindent(text, shift.as_ref()));
                    new_origin.push(None);
                }
                _ => {
                    // Unchanged context keeps the file's own text (indentation, trailing spaces).
                    new_lines.push(buf.lines[old_i].clone());
                    new_origin.push(buf.origin[old_i]);
                    old_i += 1;
                }
            }
        }
        let old_len = pat.len();
        let new_len = new_lines.len();
        buf.lines.splice(idx..idx + old_len, new_lines);
        buf.origin.splice(idx..idx + old_len, new_origin);
        // Earlier regions after this splice (an out-of-order hunk) move with it.
        for r in &mut regions {
            if r.0 >= idx + old_len {
                *r = (r.0 + new_len - old_len, r.1 + new_len - old_len);
            }
        }
        if let Some((a, b)) = changed {
            regions.push((idx + a, idx + b));
        }
        cursor = idx + new_len;
    }

    let mut content = buf.lines.join(newline);
    if !buf.lines.is_empty() && (had_trailing_nl || original.is_empty()) {
        content.push_str(newline);
    }
    regions.sort();
    Ok(Applied {
        content,
        added,
        removed,
        regions,
    })
}

/// Numbered lines of `content` around each changed region (2 lines of context), merged where
/// they touch, long runs elided in the middle.
fn build_preview(content: &str, regions: &[(usize, usize)]) -> Option<String> {
    const CONTEXT: usize = 2;
    const MAX_WINDOW: usize = 14;
    let lines: Vec<&str> = content.lines().collect();
    let n = lines.len();
    let mut windows: Vec<(usize, usize)> = Vec::new();
    for &(a, b) in regions {
        let s = a.saturating_sub(CONTEXT).min(n);
        let e = (b.max(a) + CONTEXT).min(n);
        if s >= e {
            continue;
        }
        match windows.last_mut() {
            Some(last) if s <= last.1 => last.1 = last.1.max(e),
            _ => windows.push((s, e)),
        }
    }
    if windows.is_empty() {
        return None;
    }
    let width = windows.last().map_or(1, |w| w.1).to_string().len();
    let row = |i: usize| format!("  {:>width$} | {}", i + 1, clip(lines[i], 160));
    let mut out = Vec::new();
    for (k, &(s, e)) in windows.iter().enumerate() {
        if k > 0 {
            out.push(format!("  {:>width$} …", ""));
        }
        if e - s > MAX_WINDOW {
            out.extend((s..s + 8).map(row));
            out.push(format!("  {:>width$} … ({} lines)", "", e - s - 12));
            out.extend((e - 4..e).map(row));
        } else {
            out.extend((s..e).map(row));
        }
    }
    Some(out.join("\n"))
}

/// Fast (<50ms) local syntax check on edited files so the model doesn't run nervous post-edit checks.
fn fast_syntax_check(path: &Path, content: &str) -> Option<String> {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    match ext {
        "json" => serde_json::from_str::<serde_json::Value>(content)
            .err()
            .map(|e| format!("JSON syntax error: {e}")),
        "toml" => toml::from_str::<toml::Value>(content)
            .err()
            .map(|e| format!("TOML syntax error: {e}")),
        "py" => {
            // Run in isolated mode (`-I -B`) so a repo cannot hijack `sys.path` via a local
            // `ast.py` / `py_compile.py` or leave `__pycache__` artifacts behind.
            let out = std::process::Command::new("python3")
                .args([
                    "-I",
                    "-B",
                    "-c",
                    "import ast, sys; ast.parse(open(sys.argv[1], 'rb').read(), sys.argv[1])",
                ])
                .arg(path)
                .output()
                .ok()?;
            if !out.status.success() {
                Some(String::from_utf8_lossy(&out.stderr).trim().to_string())
            } else {
                None
            }
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn patch(body: &str) -> String {
        format!("*** Begin Patch\n{body}*** End Patch\n")
    }

    fn setup(files: &[(&str, &str)]) -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        for (name, body) in files {
            let p = root.path().join(name);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, body).unwrap();
        }
        root
    }

    fn read(dir: &Path, name: &str) -> String {
        fs::read_to_string(dir.join(name)).unwrap()
    }

    fn with_hook<T>(hook: impl FnMut(&Path) + 'static, f: impl FnOnce() -> T) -> T {
        BEFORE_COMMIT.with(|h| *h.borrow_mut() = Some(Box::new(hook)));
        let out = f();
        BEFORE_COMMIT.with(|h| *h.borrow_mut() = None);
        out
    }

    const TWO_FNS: &str =
        "fn first() {\n    return false;\n}\n\nfn second() {\n    return false;\n}\n";

    #[test]
    fn ambiguous_hunk_fails_with_locations() {
        let root = setup(&[("src/example.rs", TWO_FNS)]);
        let err = apply_patch_atomic(
            root.path(),
            &patch("*** Update File: src/example.rs\n@@\n-    return false;\n+    return true;\n"),
        )
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Ambiguous hunk #1 in src/example.rs: 2 matches.\n  2 |     return false;  (in fn first)\n  6 |     return false;  (in fn second)\nNo files changed. Add a @@ context line to pick one."
        );
        assert_eq!(read(root.path(), "src/example.rs"), TWO_FNS);
    }

    #[test]
    fn ambiguity_is_atomic_across_files() {
        let root = setup(&[("a.rs", "one\n"), ("b.rs", TWO_FNS)]);
        let err = apply_patch_atomic(
            root.path(),
            &patch("*** Update File: a.rs\n-one\n+ONE\n*** Update File: b.rs\n-    return false;\n+    x\n"),
        )
        .unwrap_err();
        assert!(
            err.to_string().starts_with("Ambiguous hunk #1 in b.rs"),
            "{err}"
        );
        assert_eq!(read(root.path(), "a.rs"), "one\n");
    }

    #[test]
    fn context_header_disambiguates_duplicates() {
        let root = setup(&[("x.rs", TWO_FNS)]);
        apply_patch_atomic(
            root.path(),
            &patch(
                "*** Update File: x.rs\n@@ fn second() {\n-    return false;\n+    return true;\n",
            ),
        )
        .unwrap();
        assert_eq!(
            read(root.path(), "x.rs"),
            TWO_FNS
                .replacen("false", "XX", 1)
                .replace("false", "true")
                .replace("XX", "false")
        );
    }

    #[test]
    fn earlier_hunk_disambiguates_later_duplicates() {
        let root = setup(&[("x.rs", TWO_FNS)]);
        apply_patch_atomic(
            root.path(),
            &patch("*** Update File: x.rs\n@@\n fn first() {\n-    return false;\n+    return 1;\n@@\n-    return false;\n+    return 2;\n"),
        )
        .unwrap();
        assert_eq!(
            read(root.path(), "x.rs"),
            "fn first() {\n    return 1;\n}\n\nfn second() {\n    return 2;\n}\n"
        );
    }

    #[test]
    fn end_of_file_hunk_edits_the_last_occurrence() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        for (name, body) in [
            ("nl", "same\nmiddle\nsame\n"),
            ("no_nl", "same\nmiddle\nsame"),
            ("blank_end", "same\nmiddle\nsame\n\n"),
        ] {
            fs::write(dir.join(name), body).unwrap();
            let patch = format!(
                "*** Begin Patch\n*** Update File: {name}\n@@\n-same\n+changed\n*** End of File\n*** End Patch\n"
            );
            apply_patch_atomic(dir, &patch).unwrap();
            let got = fs::read_to_string(dir.join(name)).unwrap();
            assert_eq!(
                got,
                body.replacen("same", "SAME", 1)
                    .replace("same", "changed")
                    .replace("SAME", "same"),
                "{name}"
            );
        }
        // Changed: without the EOF marker (or any other anchor) a duplicate is ambiguous rather
        // than silently editing the first occurrence.
        fs::write(dir.join("plain"), "same\nmiddle\nsame\n").unwrap();
        let err = apply_patch_atomic(
            dir,
            "*** Begin Patch\n*** Update File: plain\n@@\n-same\n+changed\n*** End Patch\n",
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .starts_with("Ambiguous hunk #1 in plain: 2 matches."),
            "{err}"
        );
        assert_eq!(
            fs::read_to_string(dir.join("plain")).unwrap(),
            "same\nmiddle\nsame\n"
        );
    }

    #[test]
    fn end_of_file_anchor_mismatch_is_an_error() {
        let root = setup(&[("f.txt", "alpha\nbeta\ngamma\n")]);
        let err = apply_patch_atomic(
            root.path(),
            &patch("*** Update File: f.txt\n@@\n-beta\n+BETA\n*** End of File\n"),
        )
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Hunk #1 in f.txt is marked *** End of File, but the file does not end with its lines (they appear at line 2).\nThe file ends with:\n  2 | beta\n  3 | gamma\nNo files changed. Remove *** End of File if the change is not at the end, or match the file's last lines."
        );
        assert_eq!(read(root.path(), "f.txt"), "alpha\nbeta\ngamma\n");
    }

    #[test]
    fn unknown_context_header_is_an_error() {
        let root = setup(&[("x.rs", TWO_FNS)]);
        let err = apply_patch_atomic(
            root.path(),
            &patch(
                "*** Update File: x.rs\n@@ fn third() {\n-    return false;\n+    return true;\n",
            ),
        )
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Context line \"@@ fn third() {\" for hunk #1 in x.rs was not found.\nNo files changed. Use a line that exists in the file (e.g. the enclosing fn/class line), or drop the text after @@."
        );
    }

    #[test]
    fn search_starts_after_the_context_header() {
        let body = "x = 1\nmarker\ny = 2\n";
        let root = setup(&[("a.py", body)]);
        // The only `x = 1` is above the header: not found, even though it exists in the file.
        let err = apply_patch_atomic(
            root.path(),
            &patch("*** Update File: a.py\n@@ marker\n-x = 1\n+x = 9\n"),
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .starts_with("Hunk #1 in a.py did not match the file."),
            "{err}"
        );
        // Header text may be a substring of the line; a unified-diff range keeps its context.
        let root = setup(&[("b.rs", TWO_FNS)]);
        apply_patch_atomic(root.path(), &patch("*** Update File: b.rs\n@@ -5,3 +5,3 @@ fn second\n-    return false;\n+    return true;\n")).unwrap();
        assert!(read(root.path(), "b.rs").ends_with("fn second() {\n    return true;\n}\n"));
    }

    #[test]
    fn nested_context_headers() {
        let body = "class A:\n    def f(self):\n        return 0\n\nclass B:\n    def f(self):\n        return 0\n";
        let root = setup(&[("m.py", body)]);
        apply_patch_atomic(root.path(), &patch("*** Update File: m.py\n@@ class B:\n@@     def f(self):\n-        return 0\n+        return 1\n")).unwrap();
        assert!(
            read(root.path(), "m.py").ends_with("class B:\n    def f(self):\n        return 1\n")
        );
        assert!(
            read(root.path(), "m.py").starts_with("class A:\n    def f(self):\n        return 0\n")
        );
    }

    #[test]
    fn insertion_after_header() {
        let root = setup(&[("c.py", "import os\n\ndef main():\n    pass\n")]);
        apply_patch_atomic(
            root.path(),
            &patch("*** Update File: c.py\n@@ def main():\n+    print('hi')\n"),
        )
        .unwrap();
        assert_eq!(
            read(root.path(), "c.py"),
            "import os\n\ndef main():\n    print('hi')\n    pass\n"
        );
    }

    #[test]
    fn crlf_and_missing_trailing_newline_are_preserved() {
        let root = setup(&[("w.txt", "a\r\nb\r\nc\r\n"), ("n.txt", "a\nb\nc")]);
        apply_patch_atomic(
            root.path(),
            &patch("*** Update File: w.txt\n a\n-b\n+B\n c\n*** Update File: n.txt\n b\n-c\n+C\n"),
        )
        .unwrap();
        assert_eq!(read(root.path(), "w.txt"), "a\r\nB\r\nc\r\n");
        assert_eq!(read(root.path(), "n.txt"), "a\nb\nC");
    }

    #[test]
    fn indentation_drift_reindents_python_safely() {
        let body =
            "class Svc:\n    def run(self):\n        if ready:\n            go()\n        done()\n";
        let root = setup(&[("svc.py", body)]);
        // The model wrote the block with its indentation stripped by 8 spaces.
        let deltas = apply_patch_atomic(
            root.path(),
            &patch("*** Update File: svc.py\n if ready:\n-    go()\n+    for i in range(3):\n+        go(i)\n done()\n"),
        )
        .unwrap();
        assert_eq!(
            read(root.path(), "svc.py"),
            "class Svc:\n    def run(self):\n        if ready:\n            for i in range(3):\n                go(i)\n        done()\n"
        );
        assert!(
            deltas[0].syntax_warning.is_none(),
            "{:?}",
            deltas[0].syntax_warning
        );
    }

    #[test]
    fn inconsistent_drift_keeps_replacement_verbatim_and_context_original() {
        // Trailing spaces in the file survive on context lines; replacement is taken as written.
        let root = setup(&[("t.txt", "keep   \nold\n")]);
        apply_patch_atomic(
            root.path(),
            &patch("*** Update File: t.txt\n keep\n-old\n+new\n"),
        )
        .unwrap();
        assert_eq!(read(root.path(), "t.txt"), "keep   \nnew\n");
        // Relative indentation differs between file and patch: no shift is applied.
        let root = setup(&[("u.py", "  a\n      b\n")]);
        apply_patch_atomic(root.path(), &patch("*** Update File: u.py\n a\n- b\n+ c\n")).unwrap();
        assert_eq!(read(root.path(), "u.py"), "  a\n c\n");
    }

    #[test]
    fn fuzzy_match_must_be_unique() {
        let root = setup(&[("d.py", "def a():\n    x = 1\n\ndef b():\n        x = 1\n")]);
        let err = apply_patch_atomic(
            root.path(),
            &patch("*** Update File: d.py\n-  x = 1\n+  x = 2\n"),
        )
        .unwrap_err();
        assert!(err.to_string().starts_with("Ambiguous hunk #1 in d.py: 2 matches.\n  2 |     x = 1  (in def a)\n  5 |         x = 1  (in def b)"), "{err}");
    }

    #[test]
    fn overlapping_hunks_apply_in_sequence_or_fail_cleanly() {
        let body = "1\n2\n3\n4\n5\n";
        let root = setup(&[("o.txt", body)]);
        // Second hunk reuses the first one's trailing context.
        apply_patch_atomic(
            root.path(),
            &patch("*** Update File: o.txt\n@@\n 1\n-2\n+two\n 3\n@@\n 3\n-4\n+four\n 5\n"),
        )
        .unwrap();
        assert_eq!(read(root.path(), "o.txt"), "1\ntwo\n3\nfour\n5\n");
        // Second hunk wants a line the first one removed: precise failure, nothing written.
        let root = setup(&[("o.txt", body)]);
        let err = apply_patch_atomic(
            root.path(),
            &patch("*** Update File: o.txt\n@@\n-2\n+two\n@@\n-2\n-3\n+x\n"),
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.starts_with("Hunk #2 in o.txt did not match the file.\nExpected these lines"),
            "{msg}"
        );
        assert!(
            msg.contains("Closest lines in the file (1 of 2 agree):\n  2 | two\n  3 | 3"),
            "{msg}"
        );
        assert_eq!(read(root.path(), "o.txt"), body);
    }

    #[test]
    fn out_of_order_hunk_needs_a_unique_match() {
        let root = setup(&[("q.txt", "a\nb\nc\nd\n")]);
        apply_patch_atomic(
            root.path(),
            &patch("*** Update File: q.txt\n@@\n-c\n+C\n@@\n-a\n+A\n"),
        )
        .unwrap();
        assert_eq!(read(root.path(), "q.txt"), "A\nb\nC\nd\n");
    }

    #[test]
    fn add_delete_move() {
        let root = setup(&[
            ("old.rs", "fn a() {}\n"),
            ("gone.txt", "bye\n"),
            ("taken.rs", "x\n"),
        ]);
        let dir = root.path();
        let deltas = apply_patch_atomic(
            dir,
            &patch("*** Add File: new/n.txt\n+hello\n*** Delete File: gone.txt\n*** Update File: old.rs\n*** Move to: moved/m.rs\n-fn a() {}\n+fn b() {}\n"),
        )
        .unwrap();
        assert_eq!(read(dir, "new/n.txt"), "hello\n");
        assert!(!dir.join("gone.txt").exists() && !dir.join("old.rs").exists());
        assert_eq!(read(dir, "moved/m.rs"), "fn b() {}\n");
        assert_eq!(
            render_receipt(&deltas),
            "added new/n.txt (+1 -0)\ndeleted gone.txt (+0 -1)\nmoved old.rs → moved/m.rs (+1 -1) · 1 hunk\n  1 | fn b() {}"
        );
        // Adding over an existing file or moving onto one is refused up front.
        let err = apply_patch_atomic(dir, &patch("*** Add File: taken.rs\n+y\n")).unwrap_err();
        assert_eq!(
            err.to_string(),
            "Cannot add taken.rs: it already exists.\nNo files changed. Use *** Update File: taken.rs to change it."
        );
        let err = apply_patch_atomic(
            dir,
            &patch("*** Update File: moved/m.rs\n*** Move to: taken.rs\n"),
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .starts_with("Cannot move moved/m.rs to taken.rs: taken.rs already exists."),
            "{err}"
        );
        // ...unless the same patch deletes it first.
        apply_patch_atomic(
            dir,
            &patch("*** Delete File: taken.rs\n*** Add File: taken.rs\n+z\n"),
        )
        .unwrap();
        assert_eq!(read(dir, "taken.rs"), "z\n");
        // A pure rename.
        let deltas = apply_patch_atomic(
            dir,
            &patch("*** Update File: taken.rs\n*** Move to: t2.rs\n"),
        )
        .unwrap();
        assert_eq!(render_receipt(&deltas), "moved taken.rs → t2.rs");
        assert_eq!(read(dir, "t2.rs"), "z\n");
    }

    #[test]
    fn stale_file_is_rematched_or_rejected() {
        let body = "a\nb\nc\nd\n";
        // Someone appends between our read and commit; the hunk still applies to the new text.
        let root = setup(&[("s.txt", body)]);
        let dir = root.path().to_owned();
        let target = dir.join("s.txt");
        with_hook(
            move |p| {
                if p == target {
                    fs::write(p, "a\nb\nc\nd\ne\n").unwrap()
                }
            },
            || apply_patch_atomic(&dir, &patch("*** Update File: s.txt\n a\n-b\n+B\n")).unwrap(),
        );
        assert_eq!(read(root.path(), "s.txt"), "a\nB\nc\nd\ne\n");

        // Someone rewrites the lines we target: fail, keep their version, roll back other files.
        let root = setup(&[("s.txt", body), ("other.txt", "1\n")]);
        let dir = root.path().to_owned();
        let target = dir.join("s.txt");
        let err = with_hook(
            move |p| {
                if p == target {
                    fs::write(p, "a\nXX\nc\nd\n").unwrap()
                }
            },
            || {
                apply_patch_atomic(
                    &dir,
                    &patch(
                        "*** Update File: other.txt\n-1\n+2\n*** Update File: s.txt\n a\n-b\n+B\n",
                    ),
                )
                .unwrap_err()
            },
        );
        let msg = err.to_string();
        assert!(
            msg.starts_with("s.txt changed on disk since the patch was read (another edit or command wrote to it), and the patch no longer applies:\nHunk #1 in s.txt did not match the file."),
            "{msg}"
        );
        assert!(msg.ends_with("No files changed. Fix the hunk's context and - lines to match the file exactly, then retry."), "{msg}");
        assert_eq!(read(root.path(), "s.txt"), "a\nXX\nc\nd\n");
        assert_eq!(read(root.path(), "other.txt"), "1\n");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_writers_do_not_lose_edits() {
        let n = 40;
        let body: String = (0..2 * n).map(|i| format!("line{i}\n")).collect();
        let root = setup(&[("shared.txt", &body)]);
        let dir = Arc::new(root.path().to_owned());
        let mut tasks = Vec::new();
        for w in 0..2 {
            let dir = dir.clone();
            tasks.push(tokio::spawn(async move {
                for i in (w..2 * n).step_by(2) {
                    let p = format!("*** Begin Patch\n*** Update File: shared.txt\n-line{i}\n+LINE{i}\n*** End Patch\n");
                    apply_patch_serialized(&dir, &p).await.unwrap();
                    tokio::task::yield_now().await;
                }
            }));
        }
        for t in tasks {
            t.await.unwrap();
        }
        let want: String = (0..2 * n).map(|i| format!("LINE{i}\n")).collect();
        assert_eq!(read(root.path(), "shared.txt"), want);
    }

    #[test]
    fn receipt_shows_landed_lines_per_hunk() {
        let body: String = (1..=30).map(|i| format!("l{i}\n")).collect();
        let root = setup(&[("r.txt", &body)]);
        let deltas = apply_patch_atomic(
            root.path(),
            &patch(
                "*** Update File: r.txt\n@@\n l3\n-l4\n+four\n+four-b\n l5\n@@\n l20\n-l21\n l22\n",
            ),
        )
        .unwrap();
        assert_eq!(
            render_receipt(&deltas),
            "updated r.txt (+2 -2) · 2 hunks\n   2 | l2\n   3 | l3\n   4 | four\n   5 | four-b\n   6 | l5\n   7 | l6\n     …\n  20 | l19\n  21 | l20\n  22 | l22\n  23 | l23"
        );
    }

    #[test]
    fn receipt_preview_is_capped() {
        let body: String = (1..=400).map(|i| format!("l{i}\n")).collect();
        let root = setup(&[("big.txt", &body)]);
        let hunks: String = (0..12)
            .map(|k| format!("@@\n-l{}\n+L{}\n", 10 + 30 * k, 10 + 30 * k))
            .collect();
        let deltas = apply_patch_atomic(
            root.path(),
            &patch(&format!("*** Update File: big.txt\n{hunks}")),
        )
        .unwrap();
        let receipt = render_receipt(&deltas);
        let lines: Vec<&str> = receipt.lines().collect();
        assert_eq!(lines[0], "updated big.txt (+12 -12) · 12 hunks");
        assert_eq!(lines.len(), 1 + RECEIPT_MAX_LINES + 1, "{receipt}");
        assert!(
            lines.last().unwrap().starts_with('[')
                && lines
                    .last()
                    .unwrap()
                    .ends_with("more preview lines omitted]"),
            "{receipt}"
        );
        // Long added runs are elided in the middle.
        let root = setup(&[("g.txt", "a\nz\n")]);
        let add: String = (0..30).map(|i| format!("+n{i}\n")).collect();
        let deltas = apply_patch_atomic(
            root.path(),
            &patch(&format!("*** Update File: g.txt\n a\n{add} z\n")),
        )
        .unwrap();
        let r = render_receipt(&deltas);
        assert!(r.contains("… (20 lines)"), "{r}");
        assert!(r.lines().count() <= 15, "{r}");
    }

    #[test]
    fn commit_failure_restores_updates_deletes_and_adds() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().to_owned();
        fs::write(dir.join("one"), "before\r\n").unwrap();
        fs::write(dir.join("two"), "keep").unwrap();
        // `late` appears only at commit time, so its Add fails after the other files were written.
        let late = dir.join("late");
        let patch = "*** Begin Patch\n*** Update File: one\n-before\n+after\n*** Delete File: two\n*** Add File: new\n+new\n*** Add File: late\n+oops\n*** End Patch\n";
        let error = with_hook(
            move |p| {
                if p == late {
                    fs::write(p, "untouched").unwrap()
                }
            },
            || apply_patch_atomic(&dir, patch).unwrap_err(),
        );
        let dir = root.path();
        assert!(
            error.to_string().contains("late") && error.to_string().ends_with("No files changed."),
            "{error}"
        );
        assert_eq!(fs::read_to_string(dir.join("one")).unwrap(), "before\r\n");
        assert_eq!(fs::read_to_string(dir.join("two")).unwrap(), "keep");
        assert_eq!(fs::read_to_string(dir.join("late")).unwrap(), "untouched");
        assert!(!dir.join("new").exists());
    }

    #[test]
    fn atomic_multi_file_patch_and_rollback() {
        let dir = std::env::temp_dir().join(format!("chicken_patch_{}", uuid::Uuid::now_v7()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("a.txt"), "one\ntwo\nthree\n").unwrap();

        let ok_patch = "*** Begin Patch\n*** Update File: a.txt\n@@\n one\n-two\n+TWO\n three\n*** Add File: b.json\n+{\"ok\": true}\n*** End Patch\n";
        let deltas = apply_patch_atomic(&dir, ok_patch).unwrap();
        assert_eq!(deltas.len(), 2);
        assert_eq!(
            fs::read_to_string(dir.join("a.txt")).unwrap(),
            "one\nTWO\nthree\n"
        );
        assert!(deltas[1].syntax_warning.is_none());

        // Broken second file must roll back first file cleanly!
        let bad_patch = "*** Begin Patch\n*** Update File: a.txt\n@@\n one\n-TWO\n+SHOULD_NOT_WRITE\n three\n*** Update File: b.json\n@@\n-MISSING_LINE\n+x\n*** End Patch\n";
        assert!(apply_patch_atomic(&dir, bad_patch).is_err());
        assert_eq!(
            fs::read_to_string(dir.join("a.txt")).unwrap(),
            "one\nTWO\nthree\n"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn update_keeps_permissions_and_symlinks() {
        use std::os::unix::fs::PermissionsExt;
        let root = setup(&[("run.sh", "echo a\n")]);
        let dir = root.path();
        fs::set_permissions(dir.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink("run.sh", dir.join("link.sh")).unwrap();
        apply_patch_atomic(dir, &patch("*** Update File: link.sh\n-echo a\n+echo b\n")).unwrap();
        assert!(
            fs::symlink_metadata(dir.join("link.sh"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(read(dir, "run.sh"), "echo b\n");
        assert_eq!(
            fs::metadata(dir.join("run.sh"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
        assert!(fs::read_dir(dir).unwrap().all(|e| {
            !e.unwrap()
                .file_name()
                .to_string_lossy()
                .contains("chicken-tmp")
        }));
    }
}
