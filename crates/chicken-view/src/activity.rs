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
            C::Bash | C::Code => Self::Run,
            C::Agent if label == "Message" => Self::Message,
            C::Agent => Self::Agent,
            C::Mcp => Self::Mcp,
            C::Jobs => Self::Wait,
            C::Handoff => Self::Other,
        }
    }
}

/// Display form of an activity target for a step of this kind.
pub fn short_target(kind: StepKind, target: &str) -> String {
    match kind {
        StepKind::Read if matches!(target.trim_end_matches('/'), "" | "." | "..") => "./".into(),
        StepKind::Read | StepKind::Edit => file_name(target),
        StepKind::Search => one_line(target, 40),
        StepKind::Agent => one_line(target, 72),
        StepKind::Mcp | StepKind::Message => one_line(target, 40),
        _ => String::new(),
    }
}

/// Extract a complete JSON string value for `key` from partially streamed JSON arguments.
/// Returns `None` while the closing quote hasn't arrived yet, avoiding half-typed flicker.
fn json_str_field(partial: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let idx = partial.find(&needle)?;
    let rest = &partial[idx + needle.len()..];
    let colon = rest.find(':')?;
    let rest = rest[colon + 1..].trim_start();
    if !rest.starts_with('"') {
        return None;
    }
    let bytes = rest.as_bytes();
    let mut out = String::new();
    let mut i = 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if i + 1 < bytes.len() => {
                match bytes[i + 1] {
                    b'n' => out.push('\n'),
                    b't' => out.push('\t'),
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    other => out.push(other as char),
                }
                i += 2;
            }
            b'"' => return Some(out),
            _ => {
                let ch = rest[i..].chars().next()?;
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    None
}

/// Peek at a human-readable `(optional refined StepKind, target)` while a tool call's arguments
/// are still streaming in. Returns `None` until enough of the argument is complete to avoid
/// noisy partial strings.
pub fn peek_input(tool: &str, partial: &str) -> Option<(Option<StepKind>, String)> {
    match tool {
        "read" | "view" | "view_image" => {
            let p = json_str_field(partial, "path")?;
            let name = file_name(&p);
            (!name.is_empty()).then_some((None, name))
        }
        "edit" | "apply_patch" | "patch" | "write" => {
            // Freeform patch: look for a complete `*** Update/Add/Delete File: <path>\n` line.
            for line in partial.lines() {
                if let Some(rest) = line.strip_prefix("*** ")
                    && let Some((_, path)) = rest.split_once(" File: ")
                {
                    // Require a newline after this line so the filename is complete.
                    if partial.contains(&format!("{line}\n")) {
                        let name = file_name(path);
                        if !name.is_empty() {
                            return Some((None, name));
                        }
                    }
                }
            }
            json_str_field(partial, "path")
                .map(|p| file_name(&p))
                .filter(|s| !s.is_empty())
                .map(|s| (None, s))
        }
        // The model's own label for the command, once it has arrived whole.
        "bash" | "shell" | "exec" => json_str_field(partial, "description")
            .map(|d| one_line(&d, LABEL_CHARS))
            .filter(|d| !d.is_empty())
            .map(|d| (None, d)),
        "message" => json_str_field(partial, "to")
            .filter(|s| !s.is_empty())
            .map(|s| (None, s)),
        "mcp" => {
            let s = json_str_field(partial, "server")?;
            let target = match json_str_field(partial, "tool") {
                Some(t) => format!("{s} {t}"),
                None => s,
            };
            Some((None, target))
        }
        // Don't stream half-typed JS lines (`const files = await glob('sr`) as a target.
        "code" | "js" => None,
        _ => None,
    }
}

/// Peek at just the target string while arguments stream in.
pub fn peek_input_target(tool: &str, partial: &str) -> Option<String> {
    peek_input(tool, partial).map(|(_, target)| target)
}

/// Short readable hint for a QuickJS `code` block when it has no nested file targets.
pub fn code_preview(code: &str) -> String {
    // Prefer a clean first meaningful line (skipping blank lines and pure comments).
    for line in code.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with("//") {
            continue;
        }
        // Strip leading `await ` or `log(` wrapper clutter gently while staying honest.
        return one_line(t, 36);
    }
    String::new()
}

/// Sum `(+A -R)` diffstats from edit detail lines (`updated src/a.rs (+12 -4)`), or
/// `{"lines": N, "path": ...}` JSON from `write_file`.
pub fn edit_diffstat(detail: &str) -> Option<(usize, usize)> {
    let mut add = 0usize;
    let mut del = 0usize;
    let mut any = false;
    for line in detail.lines() {
        let Some((_, rest)) = line.rsplit_once(" (+") else {
            continue;
        };
        let Some(inner) = rest.strip_suffix(')') else {
            continue;
        };
        let Some((a, d)) = inner.split_once(" -") else {
            continue;
        };
        if let (Ok(a), Ok(d)) = (a.parse::<usize>(), d.parse::<usize>()) {
            add += a;
            del += d;
            any = true;
        }
    }
    if any {
        return Some((add, del));
    }
    if detail.trim_start().starts_with('{')
        && let Ok(v) = serde_json::from_str::<serde_json::Value>(detail)
        && let Some(lines) = v.get("lines").and_then(|n| n.as_u64())
        && v.get("path").is_some()
    {
        return Some((lines as usize, 0));
    }
    None
}

/// First substantive error line from a failed step's detail: prefers lines after `[stderr]`
/// so stdout file contents (e.g. a failed `sed`/`cat` pipe) are never shown as an error hint.
pub fn error_hint_line(detail: &str) -> Option<String> {
    if let Some((_, stderr)) = detail.split_once("[stderr]") {
        for line in stderr.lines() {
            let t = line.trim();
            if !t.is_empty() {
                return Some(one_line(t, 80));
            }
        }
    }
    // Without a [stderr] marker (e.g. cargo test / pytest failure on stdout), look for an actual
    // diagnostic line rather than printing arbitrary source code output.
    for line in detail.lines() {
        let t = line.trim();
        let low = t.to_ascii_lowercase();
        if !t.is_empty()
            && (low.contains("error")
                || low.contains("panic")
                || low.contains("failed")
                || low.contains("fatal:")
                || low.contains("no such file")
                || low.contains("cannot ")
                || low.contains("permission denied"))
        {
            return Some(one_line(t, 80));
        }
    }
    None
}

/// Raw paths named in an edit's detail lines (`updated src/a.rs (+3 -1)`).
pub fn edited_paths(detail: &str) -> Vec<String> {
    detail
        .lines()
        .filter_map(|l| {
            let (_, rest) = l.split_once(' ')?;
            let path = rest.rsplit_once(" (+").map_or(rest, |(p, _)| p).trim();
            (!path.is_empty()).then(|| normalize_rel_path(path))
        })
        .collect()
}

/// Files named in an edit's detail lines (`update src/a.rs (+3 -1)`).
pub fn edited_files(detail: &str) -> Vec<String> {
    edited_paths(detail).into_iter().map(|p| file_name(&p)).collect()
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
    let mut unique: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for p in paths {
        let norm = normalize_rel_path(p);
        if !norm.is_empty() && seen.insert(norm.clone()) {
            unique.push(norm);
        }
    }
    let parts: Vec<Vec<&str>> = unique
        .iter()
        .map(|p| p.split('/').filter(|s| !s.is_empty()).collect())
        .collect();
    let mut depths: Vec<usize> = vec![1; unique.len()];
    let label_at = |segs: &[&str], depth: usize| -> String {
        if segs.is_empty() {
            return String::new();
        }
        let take = depth.min(segs.len());
        segs[segs.len() - take..].join("/")
    };
    for _ in 0..8 {
        let mut counts: HashMap<String, Vec<usize>> = HashMap::new();
        for (i, segs) in parts.iter().enumerate() {
            counts.entry(label_at(segs, depths[i])).or_default().push(i);
        }
        let mut grew = false;
        for idxs in counts.values() {
            if idxs.len() > 1 {
                for &i in idxs {
                    if depths[i] < parts[i].len() {
                        depths[i] += 1;
                        grew = true;
                    }
                }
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

/// The shell command inside a recorded call, for display.
pub fn command_from_call(name: &str, arguments: &str) -> Option<String> {
    if !matches!(name, "bash" | "shell" | "exec") {
        return None;
    }
    let args: Value = serde_json::from_str(arguments).ok()?;
    Some(command_line(args.get("command")?.as_str()?))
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

/// The model's label on a recorded bash call.
pub fn label_from_call(arguments: &str) -> Option<String> {
    let args: Value = serde_json::from_str(arguments).ok()?;
    let label = one_line(args.get("description")?.as_str()?, LABEL_CHARS);
    (!label.is_empty()).then_some(label)
}

/// Longest label shown for a command.
pub const LABEL_CHARS: usize = 72;
/// Longest command quoted where a short name is wanted (receipts, job rows).
pub const COMMAND_NAME_CHARS: usize = 40;

/// Raw paths recovered from a recorded call, for disambiguating colliding basenames on resume.
pub fn paths_from_call(name: &str, arguments: &str) -> Vec<String> {
    let kind = StepKind::from_tool(name);
    let args: Value = serde_json::from_str(arguments).unwrap_or(Value::Null);
    match kind {
        StepKind::Read => args
            .get("path")
            .and_then(Value::as_str)
            .map(normalize_rel_path)
            .filter(|s| !s.is_empty())
            .into_iter()
            .collect(),
        StepKind::Edit => arguments
            .lines()
            .filter_map(|l| {
                let rest = l.strip_prefix("*** ")?;
                let (_, path) = rest.split_once(" File: ")?;
                let norm = normalize_rel_path(path);
                (!norm.is_empty()).then_some(norm)
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// Kind and targets recovered from a recorded call, so resumed stretches read like live ones.
pub fn from_call(name: &str, arguments: &str) -> (StepKind, Vec<String>) {
    let kind = StepKind::from_tool(name);
    let args: Value = serde_json::from_str(arguments).unwrap_or(Value::Null);
    let field = |k: &str| args.get(k).and_then(Value::as_str).map(str::to_owned);
    match (kind, name) {
        (StepKind::Run, "bash" | "shell" | "exec") => (
            kind,
            field("command")
                .map(|c| one_line(&command_line(&c), COMMAND_NAME_CHARS))
                .filter(|c| !c.is_empty())
                .into_iter()
                .collect(),
        ),
        (StepKind::Read, _) => (kind, field("path").map(|p| file_name(&p)).into_iter().collect()),
        (StepKind::Agent, _) => (
            kind,
            field("prompt").map(|p| one_line(&p, 72)).into_iter().collect(),
        ),
        (StepKind::Message, _) => (kind, field("to").into_iter().collect()),
        (StepKind::Mcp, _) => (
            kind,
            match (field("server"), field("tool")) {
                (Some(s), Some(t)) => vec![format!("{s} {t}")],
                (Some(s), None) => vec![s],
                _ => vec![],
            },
        ),
        // Freeform patches name their files on `*** Update File:`-style lines.
        (StepKind::Edit, _) => (
            kind,
            arguments
                .lines()
                .filter_map(|l| {
                    let rest = l.strip_prefix("*** ")?;
                    let (_, path) = rest.split_once(" File: ")?;
                    Some(file_name(path))
                })
                .collect(),
        ),
        _ => (kind, vec![]),
    }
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
    fn peeks_streaming_targets_only_when_complete() {
        assert_eq!(peek_input_target("read", r#"{"path":"src/pat"#), None);
        assert_eq!(
            peek_input_target("read", r#"{"path":"src/patch.rs"}"#),
            Some("patch.rs".into())
        );
        assert_eq!(
            peek_input_target("edit", "*** Begin Patch\n*** Update File: crates/a/patch.rs\n@@"),
            Some("patch.rs".into())
        );
        assert_eq!(
            peek_input_target("edit", "*** Begin Patch\n*** Update File: crates/a/pat"),
            None
        );
        // Bash shows the model's label once it is complete, never the command.
        assert_eq!(peek_input("bash", r#"{"description":"Run carton te"#), None);
        assert_eq!(
            peek_input_target("bash", r#"{"description":"Run carton tests","command":"sh t"#),
            Some("Run carton tests".into())
        );
        assert_eq!(peek_input("bash", r#"{"command":"cargo test -p x"}"#), None);
    }

    #[test]
    fn commands_show_as_typed() {
        assert_eq!(command_line("  cd a && cargo test 2>&1 | tail -5 "), "cd a && cargo test 2>&1 | tail -5");
        assert_eq!(command_line("python3 - <<'PY'\nprint(1)\nPY"), "python3 - <<'PY' …");
        assert_eq!(label_from_call(r#"{"command":"ls","description":"List files"}"#), Some("List files".into()));
        assert_eq!(label_from_call(r#"{"command":"ls"}"#), None);
    }

    #[test]
    fn parses_edit_diffstats() {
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
        assert_eq!(from_call("read", r#"{"path":"src/main.rs"}"#), (StepKind::Read, vec!["main.rs".into()]));
        assert_eq!(
            from_call("edit", "*** Begin Patch\n*** Update File: a/b.rs\n@@\n*** Add File: c.rs\n"),
            (StepKind::Edit, vec!["b.rs".into(), "c.rs".into()])
        );
        assert_eq!(from_call("bash", r#"{"command":"rg x"}"#), (StepKind::Run, vec!["rg x".into()]));
        assert_eq!(from_call("mcp", r#"{"server":"gh","tool":"search"}"#).1, ["gh search"]);
        assert_eq!(from_call("read", "not json"), (StepKind::Read, vec![]));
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
