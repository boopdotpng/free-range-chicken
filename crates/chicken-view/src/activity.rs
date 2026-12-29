//! What kind of step a tool call is, and the short targets shown for it. Targets are file or
//! script names, never commands, patches or output.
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

/// Programs that search files/text.
const SEARCHERS: [&str; 6] = ["rg", "grep", "ag", "fd", "find", "git grep"];
/// Programs that read files or list directories.
const READERS: [&str; 8] = ["cat", "head", "tail", "sed", "wc", "nl", "ls", "tree"];
/// Shell preamble / control commands skipped when looking for the substantive command.
const BOILERPLATE: [&str; 19] = [
    "cd", "pwd", "export", "set", "unset", "local", "echo", "printf", "sleep", "mktemp", "mkdir",
    "true", "false", "date", "which", "break", "continue", "[", "[[",
];
/// Runners whose first file argument names what runs: `python x.py` shows `x.py`.
const RUNNERS: [&str; 12] = [
    "python", "python3", "node", "bash", "sh", "zsh", "uv", "ruby", "deno", "bun", "tsx", "perl",
];
/// Tools whose subcommand says what ran: `cargo test`, `git status`.
const SUBCOMMANDS: [&str; 11] = [
    "cargo", "git", "npm", "pnpm", "yarn", "go", "make", "docker", "uv", "gh", "tmux",
];

/// Split a shell command into top-level segments separated by `;`, `&&`, `||`, or newlines,
/// respecting quotes and `$(...)` nesting.
fn split_segments(command: &str) -> Vec<&str> {
    let bytes = command.as_bytes();
    let mut out = Vec::new();
    let mut start = 0;
    let mut quote: Option<u8> = None;
    let mut depth = 0usize;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' && q == b'"' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        match b {
            b'\'' | b'"' => quote = Some(b),
            b'\\' if i + 1 < bytes.len() => {
                i += 2;
                continue;
            }
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            b';' | b'\n' if depth == 0 => {
                let seg = command[start..i].trim();
                if !seg.is_empty() {
                    out.push(seg);
                }
                start = i + 1;
            }
            b'&' | b'|' if depth == 0 && i + 1 < bytes.len() && bytes[i + 1] == b => {
                let seg = command[start..i].trim();
                if !seg.is_empty() {
                    out.push(seg);
                }
                i += 2;
                start = i;
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    let tail = command[start..].trim();
    if !tail.is_empty() {
        out.push(tail);
    }
    out
}

/// Tokenize a shell segment into words, keeping quoted strings and `$(...)` intact so
/// `d=$(mktemp -d ...)` stays a single assignment token rather than splitting into `-d`.
fn shell_words(seg: &str) -> Vec<&str> {
    let bytes = seg.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let start = i;
        let mut quote: Option<u8> = None;
        let mut depth = 0usize;
        while i < bytes.len() {
            let b = bytes[i];
            if let Some(q) = quote {
                if b == b'\\' && q == b'"' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if b == q {
                    quote = None;
                }
                i += 1;
                continue;
            }
            match b {
                b'\'' | b'"' => quote = Some(b),
                b'\\' if i + 1 < bytes.len() => {
                    i += 2;
                    continue;
                }
                b'(' => depth += 1,
                b')' => depth = depth.saturating_sub(1),
                b if b.is_ascii_whitespace() && depth == 0 => break,
                _ => {}
            }
            i += 1;
        }
        out.push(&seg[start..i]);
    }
    out
}

fn is_env_assign(word: &str) -> bool {
    let Some((name, _)) = word.split_once('=') else {
        return false;
    };
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Strip shell loop/conditional keyword prefixes (`do`, `then`, `else`, `done`, `fi`,
/// `for x in ...` preamble) from a segment's word list.
fn strip_shell_keywords(mut words: Vec<&str>) -> Vec<&str> {
    loop {
        while words.first().is_some_and(|w| is_env_assign(w)) {
            words.remove(0);
        }
        match words.first().copied() {
            Some("do" | "then" | "else" | "!" | "time" | "env") => {
                words.remove(0);
            }
            Some("for" | "while" | "until" | "if" | "elif") => {
                // Skip header up to `do`/`then` if it sits in the same segment; otherwise empty.
                if let Some(pos) = words.iter().position(|w| matches!(*w, "do" | "then")) {
                    words.drain(..=pos);
                } else {
                    words.clear();
                }
            }
            _ => break,
        }
    }
    words
}

/// Extract a file target written by shell redirection (`> file`, `>> file`, `>$d/file`,
/// or `tee file`), ignoring `/dev/null` and fd duplications like `2>&1`.
fn redirect_write_target(words: &[&str], program: &str) -> Option<String> {
    let clean_target = |raw: &str| -> Option<String> {
        let t = raw.trim_matches(['\'', '"']);
        if t.is_empty()
            || t.starts_with('&')
            || t == "/dev/null"
            || t.starts_with('-')
            || t.contains(char::is_whitespace)
        {
            return None;
        }
        let name = file_name(t);
        (!name.is_empty() && !name.chars().all(|c| c == '.')).then_some(name)
    };
    if program == "tee" {
        return words[1..].iter().find_map(|w| clean_target(w));
    }
    let mut i = 1;
    while i < words.len() {
        let w = words[i];
        if matches!(w, ">" | ">>" | "1>" | "1>>") {
            if let Some(next) = words.get(i + 1)
                && let Some(name) = clean_target(next)
            {
                return Some(name);
            }
            i += 2;
            continue;
        }
        if let Some(rest) = w
            .strip_prefix(">>")
            .or_else(|| w.strip_prefix("1>>"))
            .or_else(|| w.strip_prefix('>'))
            .or_else(|| w.strip_prefix("1>"))
            && let Some(name) = clean_target(rest)
        {
            return Some(name);
        }
        i += 1;
    }
    None
}

/// Return the first command before a single unquoted pipe `|` (ignoring `||` and pipes inside
/// quotes or `$(...)`), so both `cat a.rs | head` and `cat a.rs|head` keep `a.rs` clean.
fn first_pipe_segment(seg: &str) -> &str {
    let bytes = seg.as_bytes();
    let mut quote: Option<u8> = None;
    let mut depth = 0usize;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' && q == b'"' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        match b {
            b'\'' | b'"' => quote = Some(b),
            b'\\' if i + 1 < bytes.len() => {
                i += 2;
                continue;
            }
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            b'|' if depth == 0 => {
                if bytes.get(i + 1) == Some(&b'|') {
                    i += 2;
                    continue;
                }
                return seg[..i].trim();
            }
            _ => {}
        }
        i += 1;
    }
    seg
}

/// Classify a single shell segment. Returns `(kind, target, is_boilerplate)`.
fn classify_segment(seg: &str) -> Option<(StepKind, String, bool)> {
    // Only consider the first command before a single pipe `|` (e.g. `rg foo | head -20`
    // or `cat activity.rs|head`).
    let primary = first_pipe_segment(seg);
    let words = strip_shell_keywords(shell_words(primary));
    let &raw_prog = words.first()?;
    if matches!(
        raw_prog,
        "done" | "fi" | "esac" | "{" | "}" | ")" | "[[" | "[" | "test" | "break" | "continue"
    ) || raw_prog.starts_with('#')
    {
        return None;
    }
    // Skip shell function definitions like `t(){ ...`.
    if raw_prog.contains("()") {
        return None;
    }
    let program = file_name(raw_prog.trim_matches(['\'', '"']));
    let two = words
        .get(1)
        .map(|w| format!("{program} {}", w.trim_matches(['\'', '"'])))
        .unwrap_or_default();
    // Heredoc / redirect file creation (`cat > pair.py <<'PY'`, `tee foo.py`) is an edit, not a read.
    if matches!(program.as_str(), "cat" | "tee" | "printf" | "echo")
        && let Some(target) = redirect_write_target(&words, &program)
    {
        return Some((StepKind::Edit, target, false));
    }
    let file_arg = || {
        let mut iter = words[1..].iter();
        while let Some(w) = iter.next() {
            let t = w.trim_matches(['\'', '"']);
            if matches!(t, "-c" | "-e" | "-m" | "--eval" | "-C") {
                let _ = iter.next();
                continue;
            }
            if !t.is_empty()
                && !t.starts_with('-')
                && !t.starts_with('>')
                && !t.starts_with('<')
                && !t.contains(char::is_whitespace)
                && !t.chars().all(|c| c == '.')
                && (t.contains('.') || t.contains('/'))
            {
                return Some(file_name(t));
            }
        }
        None
    };
    let is_boiler = BOILERPLATE.contains(&program.as_str());
    if SEARCHERS.contains(&program.as_str()) || SEARCHERS.contains(&two.as_str()) {
        return Some((StepKind::Search, String::new(), false));
    }
    if READERS.contains(&program.as_str()) {
        let target = if matches!(program.as_str(), "ls" | "tree") {
            file_arg().unwrap_or_else(|| ".".into())
        } else {
            file_arg().unwrap_or_default()
        };
        return Some((StepKind::Read, target, false));
    }
    if RUNNERS.contains(&program.as_str())
        && let Some(f) = file_arg()
    {
        return Some((StepKind::Run, f, false));
    }
    if SUBCOMMANDS.contains(&program.as_str()) {
        let mut iter = words.iter().skip(1);
        while let Some(w) = iter.next() {
            let sub = w.trim_matches(['\'', '"']);
            if matches!(
                sub,
                "-C" | "-c" | "--git-dir" | "--work-tree" | "--manifest-path" | "-p" | "--package"
            ) {
                let _ = iter.next();
                continue;
            }
            if !sub.starts_with('-') && !sub.is_empty() && !sub.contains('/') {
                return Some((StepKind::Run, format!("{program} {sub}"), false));
            }
        }
    }
    Some((StepKind::Run, program, is_boiler))
}

/// A shell command's kind and its display name, without echoing the command itself.
/// For compound Astra commands (`cd repo; export FOO=1; cargo test`), skips preamble
/// boilerplate (`cd`, `export`, `VAR=...`, `sleep`, `mktemp`, `echo`) to surface the
/// substantive command.
pub fn classify_command(command: &str) -> (StepKind, String) {
    // Unwrap a single outer subshell `(cd foo && cargo test)` so inner segments are visible.
    let trimmed = command.trim();
    let inner = trimmed
        .strip_prefix('(')
        .and_then(|s| s.strip_suffix(')'))
        .filter(|s| !s.is_empty())
        .unwrap_or(trimmed);
    let mut best: Option<(StepKind, String)> = None;
    let mut fallback: Option<(StepKind, String)> = None;
    for seg in split_segments(inner) {
        let Some((kind, target, boiler)) = classify_segment(seg) else {
            continue;
        };
        if boiler {
            // Never prefer `cd` / `export` boilerplate as a label when a command is really a
            // compound shell script whose substantive command was wrapped; keep only non-cd
            // fallbacks unless nothing else exists.
            if target != "cd" {
                fallback.get_or_insert((kind, target));
            }
            continue;
        }
        // Prefer Edit or Run over Read/Search if a compound command does both
        // (e.g. `ls; cat > pair.py <<'PY'` or `ls; cargo test`).
        match &best {
            None => best = Some((kind, target)),
            Some((StepKind::Read | StepKind::Search, _))
                if matches!(kind, StepKind::Run | StepKind::Edit) =>
            {
                best = Some((kind, target));
            }
            Some((StepKind::Run, _)) if kind == StepKind::Edit => {
                best = Some((kind, target));
            }
            _ => {}
        }
    }
    best.or(fallback).unwrap_or((StepKind::Run, String::new()))
}

/// Display form of an activity target for a step of this kind.
pub fn short_target(kind: StepKind, target: &str) -> String {
    match kind {
        StepKind::Read | StepKind::Edit => file_name(target),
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

/// First line of a streaming command, and whether the line (or JSON value) is complete.
fn json_str_first_line(partial: &str, key: &str) -> Option<(String, bool)> {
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
                    b'n' => return Some((out, true)),
                    b't' => out.push('\t'),
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    other => out.push(other as char),
                }
                i += 2;
            }
            b'"' => return Some((out, true)),
            _ => {
                let ch = rest[i..].chars().next()?;
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    Some((out, false))
}

/// For a long single-line command we may spend seconds receiving flags and arguments.
/// Show a known, complete program name, never an unfinished word or its arguments.
fn draft_program(command: &str) -> Option<String> {
    for segment in split_segments(command) {
        let words = strip_shell_keywords(shell_words(segment));
        let Some(&program) = words.first() else { continue };
        if words.len() == 1 && command.ends_with(program) {
            continue;
        }
        let name = file_name(program);
        if SUBCOMMANDS.contains(&name.as_str())
            || RUNNERS.contains(&name.as_str())
            || SEARCHERS.contains(&name.as_str())
            || READERS.contains(&name.as_str())
        {
            return Some(name);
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
        "bash" | "shell" | "exec" => {
            let (cmd, complete) = json_str_first_line(partial, "command")?;
            if !complete {
                // Don't reclassify a partial command: `cat` may yet become a heredoc edit.
                return draft_program(&cmd).map(|name| (None, name));
            }
            let (kind, target) = classify_command(&cmd);
            (!target.is_empty()).then_some((Some(kind), target))
        }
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
        "code" | "js" => {
            let hint = code_preview(partial);
            (!hint.is_empty()).then_some((None, hint))
        }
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

/// Sum `(+A -R)` diffstats from edit detail lines (`updated src/a.rs (+12 -4)`).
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
    any.then_some((add, del))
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

/// Files named in an edit's detail lines (`update src/a.rs (+3 -1)`).
pub fn edited_files(detail: &str) -> Vec<String> {
    detail
        .lines()
        .filter_map(|l| {
            let (_, rest) = l.split_once(' ')?;
            let path = rest.rsplit_once(" (+").map_or(rest, |(p, _)| p);
            Some(file_name(path))
        })
        .collect()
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

/// Kind and targets recovered from a recorded call, so resumed stretches read like live ones.
pub fn from_call(name: &str, arguments: &str) -> (StepKind, Vec<String>) {
    let kind = StepKind::from_tool(name);
    let args: Value = serde_json::from_str(arguments).unwrap_or(Value::Null);
    let field = |k: &str| args.get(k).and_then(Value::as_str).map(str::to_owned);
    match (kind, name) {
        (StepKind::Run, "bash" | "shell" | "exec") => {
            let (kind, target) = classify_command(&field("command").unwrap_or_default());
            (kind, Some(target).filter(|t| !t.is_empty()).into_iter().collect())
        }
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
    fn commands_classify_without_echoing() {
        let c = |s| classify_command(s);
        assert_eq!(c("rg -n foo src/"), (StepKind::Search, String::new()));
        assert_eq!(c("git grep x"), (StepKind::Search, String::new()));
        assert_eq!(c("sed -n 1,80p src/engine.rs"), (StepKind::Read, "engine.rs".into()));
        assert_eq!(c("FOO=1 python3 bench/bench.py --n 3"), (StepKind::Run, "bench.py".into()));
        assert_eq!(c("cargo test -p chicken-view"), (StepKind::Run, "cargo test".into()));
        assert_eq!(c("./scripts/run.sh"), (StepKind::Run, "run.sh".into()));
        assert_eq!(c("pytest -x"), (StepKind::Run, "pytest".into()));
        // Compound Astra commands skip boilerplate preamble.
        assert_eq!(
            c("d=$(mktemp -d /tmp/c.XXX); echo $d; cargo test --workspace"),
            (StepKind::Run, "cargo test".into())
        );
        assert_eq!(
            c("cd /tmp/codex-rs; rg -n 'instructions'"),
            (StepKind::Search, String::new())
        );
        assert_eq!(
            c("sleep 3 && cargo --version"),
            (StepKind::Run, "cargo".into())
        );
        assert_eq!(
            c("export CHICKEN_HOME=/tmp/h; target/debug/chicken --demo"),
            (StepKind::Run, "chicken".into())
        );
        assert_eq!(
            c("for ref in a b; do curl -sSL https://x; done"),
            (StepKind::Run, "curl".into())
        );
        assert_eq!(c("ls"), (StepKind::Read, ".".into()));
        // Unspaced pipes never leak into filenames, and outer subshells unwrap cleanly.
        assert_eq!(
            c("cat crates/chicken-view/src/activity.rs|head -n 20"),
            (StepKind::Read, "activity.rs".into())
        );
        assert_eq!(
            c("(cd /tmp/work && cargo test)"),
            (StepKind::Run, "cargo test".into())
        );
        // Pure `cd` preamble without a recognized command shouldn't show `ran cd`.
        assert_eq!(c("cd /tmp/work && [[ -f ok ]]"), (StepKind::Run, String::new()));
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
        assert_eq!(
            peek_input("bash", r#"{"command":"cd repo && carg"#),
            None
        );
        assert_eq!(
            peek_input("bash", r#"{"command":"cd repo && cargo test -p"#),
            Some((None, "cargo".into()))
        );
        assert_eq!(
            peek_input_target("bash", r#"{"command":"cd repo && cargo test -p x"}"#),
            Some("cargo test".into())
        );
        // Multiline bash heredoc peeks the first line immediately before the closing quote arrives.
        assert_eq!(
            peek_input(
                "bash",
                r#"{"command":"mkdir -p harness-bench; cd harness-bench; cat > pair.py <<'PY'\n#!/usr/bin/env python3"#,
            ),
            Some((Some(StepKind::Edit), "pair.py".into()))
        );
        assert_eq!(
            classify_command("cd /tmp/x; cat >> try.py <<'PY'\nhello\nPY"),
            (StepKind::Edit, "try.py".into())
        );
        assert_eq!(
            classify_command("d=/tmp/x; cat >$d/cap.py <<'PY'\nimport sys\nPY"),
            (StepKind::Edit, "cap.py".into())
        );
        // Polling loops with `[[` skip shell test builtins and value-taking git flags.
        assert_eq!(
            classify_command(
                "cd run; for i in {1..15}; do [[ -f B/change.patch ]] && break; sleep 4; done; date; git -C B/work diff --stat"
            ),
            (StepKind::Run, "git diff".into())
        );
    }

    #[test]
    fn parses_edit_diffstats() {
        assert_eq!(
            edit_diffstat("updated src/a.rs (+12 -4)\nadded src/b.rs (+3 -0)"),
            Some((15, 4))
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
        assert_eq!(from_call("bash", r#"{"command":"rg x"}"#), (StepKind::Search, vec![]));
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
