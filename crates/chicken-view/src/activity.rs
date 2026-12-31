//! What kind of step a tool call is, from the tool's name, and the short targets shown for it.
//! Shell commands are not parsed: a `bash` step is named by the model's own label.
pub use crate::format::{file_name, one_line};
use chicken_core::types::ActivityCategory;
use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum StepKind {
    Read,
    Search,
    Run,
    Edit,
    Agent,
    /// `message` between a model and its subagents.
    Message,
    Mcp,
    /// Waiting on or checking background jobs.
    Wait,
    Other,
}

impl StepKind {
    /// From the model's tool name, before any activity says more.
    pub fn from_tool(name: &str) -> Self {
        match name {
            "read" | "view" | "view_image" => Self::Read,
            "grep" | "glob" | "search" => Self::Search,
            "bash" | "shell" | "exec" | "code" | "js" => Self::Run,
            "edit" | "apply_patch" | "patch" | "write" => Self::Edit,
            "agent" | "subagent" => Self::Agent,
            "message" => Self::Message,
            "mcp" => Self::Mcp,
            "jobs" => Self::Wait,
            _ => Self::Other,
        }
    }

    pub fn from_activity(category: ActivityCategory, label: &str) -> Self {
        use ActivityCategory as C;
        match category {
            C::Read => Self::Read,
            C::Search => Self::Search,
            C::Edit | C::Write => Self::Edit,
            C::Bash => Self::Run,
            C::Agent if label == "Message" => Self::Message,
            C::Agent => Self::Agent,
            C::Mcp => Self::Mcp,
            C::Jobs => Self::Wait,
        }
    }
}

/// Display form of an activity target for a step of this kind.
pub fn short_target(kind: StepKind, target: &str) -> String {
    match kind {
        StepKind::Read if matches!(target.trim_end_matches('/'), "" | "." | "..") => "./".into(),
        StepKind::Read | StepKind::Edit => file_name(target),
        StepKind::Agent => one_line(target, 72),
        StepKind::Search | StepKind::Mcp | StepKind::Message => one_line(target, 40),
        _ => String::new(),
    }
}

/// Parse a JSON string literal starting just after its opening `"`, returning `(decoded, rest)`
/// once the closing quote is found, or `None` if still streaming.
fn scan_json_str(s: &str) -> Option<(String, &str)> {
    let mut chars = s.char_indices();
    let mut out = String::new();
    while let Some((i, c)) = chars.next() {
        match c {
            '"' => return Some((out, &s[i + 1..])),
            '\\' => {
                let (_, esc) = chars.next()?;
                out.push(match esc {
                    'n' => '\n',
                    't' => '\t',
                    'r' => '\r',
                    other => other,
                });
            }
            _ => out.push(c),
        }
    }
    None
}

/// Decode a JSON string literal starting just after its opening `"`, even if the closing quote
/// hasn't arrived yet. Trailing incomplete escape sequences (`\` or `\uXX`) are ignored cleanly.
/// Returns `(decoded, closed)`.
fn scan_json_str_partial(s: &str) -> (String, bool) {
    let mut chars = s.chars();
    let mut out = String::new();
    while let Some(c) = chars.next() {
        match c {
            '"' => return (out, true),
            '\\' => {
                let Some(esc) = chars.next() else {
                    break;
                };
                match esc {
                    'n' => out.push('\n'),
                    't' => out.push('\t'),
                    'r' => out.push('\r'),
                    'u' => {
                        let mut hex = String::with_capacity(4);
                        for _ in 0..4 {
                            match chars.next() {
                                Some(h) => hex.push(h),
                                None => return (out, false),
                            }
                        }
                        if let Ok(code) = u32::from_str_radix(&hex, 16)
                            && let Some(ch) = char::from_u32(code)
                        {
                            out.push(ch);
                        }
                    }
                    other => out.push(other),
                }
            }
            _ => out.push(c),
        }
    }
    (out, false)
}

/// Extract a string value for `key` from partially streamed JSON arguments, even before the
/// closing quote arrives. Returns `(decoded, closed)`.
pub fn partial_json_str_field(partial: &str, key: &str) -> Option<(String, bool)> {
    let mut s = partial;
    while let Some(pos) = s.find('"') {
        let (tok, rest) = scan_json_str(&s[pos + 1..])?;
        let trimmed = rest.trim_start();
        if let Some(after_colon) = trimmed.strip_prefix(':') {
            let val_start = after_colon.trim_start();
            if tok == key {
                let inner = val_start.strip_prefix('"')?;
                return Some(scan_json_str_partial(inner));
            }
            if let Some(vrest) = val_start.strip_prefix('"') {
                let (_, after_val) = scan_json_str(vrest)?;
                s = after_val;
                continue;
            }
            s = val_start;
        } else {
            s = rest;
        }
    }
    None
}

/// Extract a complete JSON string value for `key` from partially streamed JSON arguments.
/// Returns `None` while the closing quote hasn't arrived yet, avoiding half-typed flicker.
fn json_str_field(partial: &str, key: &str) -> Option<String> {
    let (val, closed) = partial_json_str_field(partial, key)?;
    closed.then_some(val)
}

pub(crate) fn patch_path(line: &str) -> Option<&str> {
    let (_, path) = line.strip_prefix("*** ")?.split_once(" File: ")?;
    Some(path)
}

fn mcp_target(mut server: String, tool: Option<&str>) -> String {
    if let Some(t) = tool {
        server.push(' ');
        server.push_str(t);
    }
    server
}

/// Whether `peek_input` / `peek_streaming_input` inspects streamed arguments for `tool`.
pub(crate) fn peeks_input(tool: &str) -> bool {
    matches!(
        tool,
        "read" | "view" | "view_image" | "write" | "message" | "mcp"
            | "bash" | "shell" | "exec" | "code" | "js" | "grep" | "glob" | "search"
    )
}

/// Peek at a human-readable target while a tool call's arguments are still streaming in.
/// For `bash` and freeform `code`, returns the live first line immediately (even before the
/// closing quote arrives) so long commands and heredocs are visible while being written.
/// Freeform patch headers are tracked incrementally by `PatchHeader`.
pub fn peek_input(tool: &str, partial: &str) -> Option<String> {
    let field = |key| json_str_field(partial, key);
    let target = match tool {
        "bash" | "shell" | "exec" => {
            let (cmd, _) = partial_json_str_field(partial, "command")?;
            let first = cmd.lines().map(str::trim).find(|l| !l.is_empty())?;
            first.to_owned()
        }
        "code" | "js" => {
            let src = if partial.trim_start().starts_with('{') {
                partial_json_str_field(partial, "code")?.0
            } else {
                partial.to_owned()
            };
            let first = src
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty() && !l.starts_with("//"))?;
            first.to_owned()
        }
        "grep" | "search" => {
            let pat = field("pattern")?;
            (!pat.is_empty()).then(|| format!("\"{pat}\""))?
        }
        "glob" => field("pattern")?,
        "read" | "view" | "view_image" | "write" => file_name(&field("path")?),
        "message" => field("to")?,
        "mcp" => return Some(mcp_target(field("server")?, field("tool").as_deref())),
        _ => return None,
    };
    (!target.is_empty()).then_some(target)
}

/// Short readable hint for a QuickJS `code` block when it has no nested file targets.
pub fn code_preview(code: &str) -> String {
    code.lines().map(str::trim)
        .find(|s| !s.is_empty() && !s.starts_with("//"))
        .map(|s| one_line(s, 36))
        .unwrap_or_default()
}

/// Live edit notifications are just headers. Saved receipts also contain numbered previews
/// and syntax warnings that can themselves contain text resembling a diffstat.
fn edit_headers(detail: &str) -> impl Iterator<Item = &str> {
    detail.lines().filter_map(|line| {
        let (action, rest) = line.split_once(' ')?;
        matches!(action, "update" | "updated" | "add" | "added" | "delete" | "deleted" | "move" | "moved")
            .then_some(rest)
    })
}

/// Sum `(+A -R)` diffstats from edit detail lines (`updated src/a.rs (+12 -4)`), or
/// `{"lines": N, "path": ...}` JSON from `write_file`.
pub fn edit_diffstat(detail: &str) -> Option<(usize, usize)> {
    let edits = edit_headers(detail).filter_map(|line| {
        let (_, rest) = line.rsplit_once(" (+")?;
        let (a, d) = rest.split_once(')')?.0.split_once(" -")?;
        Some((a.parse::<usize>().ok()?, d.parse::<usize>().ok()?))
    });
    let diff = edits.reduce(|(a, d), (x, y)| (a + x, d + y));
    if diff.is_some() || !detail.trim_start().starts_with('{') {
        return diff;
    }
    let v: Value = serde_json::from_str(detail).ok()?;
    v.get("path")?;
    Some((v.get("lines")?.as_u64()? as usize, 0))
}

/// First substantive error line from a failed step's detail: prefers lines after `[stderr]`
/// so stdout file contents (e.g. a failed `sed`/`cat` pipe) are never shown as an error hint.
pub fn error_hint_line(detail: &str) -> Option<String> {
    if let Some((_, stderr)) = detail.split_once("[stderr]")
        && let Some(line) = stderr.lines().map(str::trim).find(|s| !s.is_empty())
    {
        return Some(one_line(line, 80));
    }
    // Without a [stderr] marker (e.g. cargo test / pytest failure on stdout), look for an actual
    // diagnostic line rather than printing arbitrary source code output.
    let markers = ["error", "panic", "failed", "fatal:", "no such file", "cannot ", "permission denied"];
    detail.lines().map(str::trim).find(|line| {
        let low = line.to_ascii_lowercase();
        markers.iter().any(|m| low.contains(m))
    }).map(|line| one_line(line, 80))
}

/// Raw paths named in an edit's detail lines (`updated src/a.rs (+3 -1)`).
pub fn edited_paths(detail: &str) -> Vec<String> {
    if detail.trim_start().starts_with('{')
        && let Ok(v) = serde_json::from_str::<Value>(detail)
        && let Some(path) = v.get("path").and_then(Value::as_str)
    {
        return vec![normalize_rel_path(path)];
    }
    edit_headers(detail)
        .filter_map(|rest| {
            let path = rest.rsplit_once(" (+").map_or(rest, |(p, _)| p).trim();
            let path = path.rsplit_once(" → ").map_or(path, |(_, dst)| dst);
            (!path.is_empty()).then(|| normalize_rel_path(path))
        })
        .collect()
}

/// Normalize a path for disambiguation (strip leading `./` and trailing `/`).
pub fn normalize_rel_path(path: &str) -> String {
    let trimmed = path.trim();
    let trimmed = trimmed.strip_prefix("./").unwrap_or(trimmed);
    trimmed.trim_end_matches('/').to_owned()
}

/// Map a set of paths to the shortest distinct display labels: just the filename when unique,
/// adding parent directory segments only for colliding basenames (`Cargo.toml` vs
/// `chicken-view/Cargo.toml`).
pub fn disambiguate_paths(paths: &[String]) -> std::collections::HashMap<String, String> {
    use std::collections::{HashMap, HashSet};
    let unique: HashSet<_> = paths.iter().map(|p| normalize_rel_path(p))
        .filter(|p| !p.is_empty()).collect();
    let unique: Vec<_> = unique.into_iter().collect();
    let parts: Vec<Vec<&str>> = unique
        .iter()
        .map(|p| p.split('/').filter(|s| !s.is_empty()).collect())
        .collect();
    let mut depths: Vec<usize> = vec![1; unique.len()];
    let label_at = |segs: &[&str], depth: usize| -> String {
        segs[segs.len().saturating_sub(depth)..].join("/")
    };
    for _ in 0..8 {
        let mut counts: HashMap<String, Vec<usize>> = HashMap::new();
        for (i, segs) in parts.iter().enumerate() {
            counts.entry(label_at(segs, depths[i])).or_default().push(i);
        }
        let mut grew = false;
        for &i in counts.values().filter(|ids| ids.len() > 1).flatten() {
            if depths[i] < parts[i].len() {
                depths[i] += 1;
                grew = true;
            }
        }
        if !grew {
            break;
        }
    }
    let labels: Vec<String> = parts
        .iter()
        .enumerate()
        .map(|(i, segs)| label_at(segs, depths[i]))
        .collect();
    unique.into_iter().zip(labels).collect()
}

/// A short failure reason from a settled label and detail, without echoing commands.
pub fn failure_reason(_kind: StepKind, settled: &str, detail: &str) -> String {
    if let Some((_, code)) = settled.rsplit_once(" exited ") {
        return format!("exit {}", code.trim());
    }
    if settled.starts_with("Interrupted") {
        return "interrupted".into();
    }
    let line = one_line(detail, 60);
    if line.is_empty() {
        "failed".into()
    } else {
        line
    }
}

pub(crate) fn is_shell(name: &str) -> bool {
    matches!(name, "bash" | "shell" | "exec")
}

/// A command as typed, on one line: a multi-line command (a heredoc, a script) shows its first
/// line and `…`. Commands are never parsed; the model's label says what one is for.
pub fn command_line(command: &str) -> String {
    let mut lines = command.trim().lines().filter(|l| !l.trim().is_empty());
    let first = lines.next().unwrap_or_default().trim();
    if lines.next().is_some() {
        format!("{first} …")
    } else {
        first.to_owned()
    }
}

/// Longest command quoted where a short name is wanted (receipts, job rows).
pub const COMMAND_NAME_CHARS: usize = 40;

/// Build a restored [`crate::stretch::Step`] from a persisted tool call in a single parse pass.
pub(crate) fn step_from_call(
    name: &str,
    arguments: &str,
    now: std::time::Instant,
) -> crate::stretch::Step {
    let mut step = crate::stretch::Step::new(None, name, now);
    if step.base == StepKind::Edit {
        for raw in arguments.lines().filter_map(patch_path) {
            let norm = normalize_rel_path(raw);
            let short = file_name(raw);
            if !short.is_empty() {
                step.targets.push(short);
            }
            if !norm.is_empty() {
                step.paths.push(norm);
            }
        }
    } else {
        let args: Value = serde_json::from_str(arguments).unwrap_or(Value::Null);
        let field = |k: &str| args.get(k).and_then(Value::as_str);
        match step.base {
            StepKind::Run if is_shell(name) => {
                if let Some(cmd) = field("command") {
                    let line = command_line(cmd);
                    let short = one_line(&line, COMMAND_NAME_CHARS);
                    if !short.is_empty() {
                        step.targets.push(short);
                    }
                    step.command = Some(line);
                }
            }
            StepKind::Run if name == "code" => {
                let code_src = field("code").unwrap_or(arguments);
                let hint = code_preview(code_src);
                if !hint.is_empty() {
                    step.code_hint = Some(hint);
                }
            }
            StepKind::Read => {
                if let Some(path) = field("path") {
                    step.targets.push(file_name(path));
                    let norm = normalize_rel_path(path);
                    if !norm.is_empty() {
                        step.paths.push(norm);
                    }
                }
            }
            StepKind::Agent => {
                if let Some(prompt) = field("prompt") {
                    step.targets.push(one_line(prompt, 72));
                }
            }
            StepKind::Message => {
                if let Some(to) = field("to") {
                    step.targets.push(to.to_owned());
                }
            }
            StepKind::Mcp => {
                if let Some(server) = field("server") {
                    step.targets.push(mcp_target(server.to_owned(), field("tool")));
                }
            }
            _ => {}
        }
    }
    step.ended = Some(now);
    step.outcome = if step.command.is_some() {
        crate::stretch::Outcome::Unknown
    } else {
        crate::stretch::Outcome::Ok
    };
    step
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disambiguates_only_colliding_paths() {
        let map = disambiguate_paths(&[
            "Cargo.toml".into(),
            "crates/chicken-view/Cargo.toml".into(),
            "crates/chicken-core/Cargo.toml".into(),
            "src/eggs.sh".into(),
        ]);
        assert_eq!(map["Cargo.toml"], "Cargo.toml");
        assert_eq!(map["crates/chicken-view/Cargo.toml"], "chicken-view/Cargo.toml");
        assert_eq!(map["crates/chicken-core/Cargo.toml"], "chicken-core/Cargo.toml");
        assert_eq!(map["src/eggs.sh"], "eggs.sh");
    }

    #[test]
    fn peeks_streaming_targets_including_partial_bash_and_code() {
        assert_eq!(peek_input("read", r#"{"path":"src/pat"#), None);
        assert_eq!(
            peek_input("read", r#"{"path":"src/patch.rs"}"#),
            Some("patch.rs".into())
        );
        assert_eq!(
            peek_input("write", r#"{"path":"crates/a/patch.rs","content":"x"}"#),
            Some("patch.rs".into())
        );
        assert_eq!(
            peek_input("bash", r#"{"command":"cargo test -p x"#),
            Some("cargo test -p x".into())
        );
        assert_eq!(
            peek_input("bash", r#"{"command":"python3 - <<'PY'\nprint(\"hi\")\nPY\"#),
            Some("python3 - <<'PY'".into())
        );
        assert_eq!(
            peek_input("code", "// comment\nconst xs = await runs();"),
            Some("const xs = await runs();".into())
        );
        // Key name appearing inside a string value must not hijack field extraction.
        assert_eq!(
            peek_input("mcp", r#"{"tool":"server","args":"foo","server":"github"}"#),
            Some("github server".into())
        );
    }

    #[test]
    fn commands_show_as_typed() {
        assert_eq!(command_line("  cd a && cargo test 2>&1 | tail -5 "), "cd a && cargo test 2>&1 | tail -5");
        assert_eq!(command_line("python3 - <<'PY'\nprint(1)\nPY"), "python3 - <<'PY' …");
    }

    #[test]
    fn parses_edit_diffstats() {
        let receipt = "updated src/a.rs (+2 -1) · 1 hunk\n  1 | updated b (+3 -0)\nmoved c → d";
        assert_eq!(edit_diffstat(receipt), Some((2, 1)));
        assert_eq!(edited_paths(receipt), ["src/a.rs", "d"]);
        assert_eq!(
            edit_diffstat("updated src/a.rs (+12 -4)\nadded src/b.rs (+3 -0)"),
            Some((15, 4))
        );
        assert_eq!(
            edit_diffstat(r#"{"bytes":120,"lines":10,"path":"src/c.rs"}"#),
            Some((10, 0))
        );
        assert_eq!(edit_diffstat("no stats here"), None);
    }

    #[test]
    fn resumed_calls_keep_their_targets() {
        let now = std::time::Instant::now();
        let read = step_from_call("read", r#"{"path":"src/main.rs"}"#, now);
        assert_eq!((read.base, read.targets), (StepKind::Read, vec!["main.rs".into()]));
        let edit = step_from_call("edit", "*** Begin Patch\n*** Update File: a/b.rs\n@@\n*** Add File: c.rs\n", now);
        assert_eq!((edit.base, edit.targets), (StepKind::Edit, vec!["b.rs".into(), "c.rs".into()]));
        let bash = step_from_call("bash", r#"{"command":"rg x"}"#, now);
        assert_eq!((bash.base, bash.targets), (StepKind::Run, vec!["rg x".into()]));
        assert_eq!(step_from_call("mcp", r#"{"server":"gh","tool":"search"}"#, now).targets, ["gh search"]);
        let bad = step_from_call("read", "not json", now);
        assert_eq!((bad.base, bad.targets), (StepKind::Read, Vec::<String>::new()));
    }

    #[test]
    fn failure_reasons_hide_commands() {
        assert_eq!(failure_reason(StepKind::Run, "`cargo test` exited 101", "boom"), "exit 101");
        assert_eq!(
            failure_reason(StepKind::Read, "`sed -n 1,40p theme.rs` exited 1", "//! palette"),
            "exit 1"
        );
        assert_eq!(failure_reason(StepKind::Read, "Read failed: x", "No such file\nmore"), "No such file");
        assert_eq!(failure_reason(StepKind::Edit, "Patch failed", ""), "failed");
        assert_eq!(
            error_hint_line("//! Warm palette\n[stderr]\nsed: illegal option"),
            Some("sed: illegal option".into())
        );
        assert_eq!(error_hint_line("//! Warm palette\npub const X = 1;"), None);
    }
}
