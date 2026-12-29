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
const BOILERPLATE: [&str; 22] = [
    "cd", "pwd", "export", "set", "unset", "local", "echo", "printf", "sleep", "mktemp", "mkdir",
    "true", "false", "date", "which", "break", "continue", "[", "[[", ":", ".", "source",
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

/// Setup / cleanup commands that shouldn't overshadow a substantive follow-up like `cargo test`.
const SETUP_COMMANDS: [&str; 10] = [
    "rm", "mv", "cp", "touch", "chmod", "chown", "ln", "kill", "pkill", "wait",
];
/// Python `-m <module>` modules worth naming directly (e.g. `python3 -m pytest` → `pytest`).
const PYTHON_MODULES: [&str; 10] = [
    "pytest", "unittest", "mypy", "ruff", "flake8", "black", "pip", "venv", "http.server", "json.tool",
];
/// Flags of search tools that take a value, so the value isn't mistaken for the pattern.
const SEARCH_VALUE_FLAGS: [&str; 25] = [
    "-A", "-B", "-C", "-m", "-g", "-t", "-T", "-j", "-M", "-f", "--glob", "--iglob", "--type",
    "--type-not", "--max-count", "--context", "--file", "--color", "--exclude-dir", "--exclude",
    "--include", "--encoding", "-L", "--sort", "--sortr",
];
/// `fd` spells its flags differently (`-e rs` is an extension there, a pattern in grep).
const FD_VALUE_FLAGS: [&str; 6] = ["-e", "-t", "-d", "-E", "-x", "-X"];

/// What a search command looks for: `rg -n "fn layout" src` is `fn layout`. Empty when there is
/// no pattern (`rg --files`).
fn search_pattern(program: &str, args: &[&str]) -> String {
    let show = |w: &str| one_line(w.trim_matches(['\'', '"']), 40);
    if program == "find" {
        return args
            .iter()
            .position(|w| matches!(*w, "-name" | "-iname" | "-path" | "-ipath" | "-regex"))
            .and_then(|i| args.get(i + 1))
            .map(|w| show(w))
            .unwrap_or_default();
    }
    let mut it = args.iter();
    while let Some(&w) = it.next() {
        if w == "--files" {
            return String::new();
        }
        if w == "--" {
            return it.next().map(|w| show(w)).unwrap_or_default();
        }
        if !w.starts_with('-') {
            return show(w);
        }
        if program == "fd" {
            if FD_VALUE_FLAGS.contains(&w) {
                it.next();
            }
            continue;
        }
        // `-e PATTERN`, also at the end of a cluster (`-rne PATTERN`).
        if w == "--regexp" || (!w.starts_with("--") && w.ends_with('e')) {
            return it.next().map(|w| show(w)).unwrap_or_default();
        }
        if SEARCH_VALUE_FLAGS.contains(&w) {
            it.next();
        }
    }
    String::new()
}

/// Split a segment at top-level unquoted single pipes `|` (ignoring `||`, quotes, `$(...)`).
fn split_pipes(seg: &str) -> Vec<&str> {
    let bytes = seg.as_bytes();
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
            b'|' if depth == 0 => {
                if bytes.get(i + 1) == Some(&b'|') {
                    i += 2;
                    continue;
                }
                let part = seg[start..i].trim();
                if !part.is_empty() {
                    out.push(part);
                }
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    let tail = seg[start..].trim();
    if !tail.is_empty() {
        out.push(tail);
    }
    out
}

/// If any pipe stage writes a file via `tee <path>` (e.g. `echo x | tee out.txt`), return it.
fn pipe_tee_target(seg: &str) -> Option<String> {
    for stage in split_pipes(seg).into_iter().skip(1) {
        let words = strip_shell_keywords(shell_words(stage));
        let Some(&raw_prog) = words.first() else { continue };
        let prog = file_name(raw_prog.trim_matches(['\'', '"']));
        if prog == "tee"
            && let Some(target) = redirect_write_target(&words, "tee")
        {
            return Some(target);
        }
    }
    None
}

/// A segment as a person would type it: no env assignments or loop keywords, no `2>&1`, and no
/// trailing `| tail -20` that only trims what the model reads.
fn tidy_segment(seg: &str) -> String {
    let mut stages = split_pipes(seg);
    while stages.len() > 1 {
        let last_words = strip_shell_keywords(shell_words(stages.last().expect("non-empty")));
        if !matches!(last_words.first().copied(), Some("head" | "tail" | "cat")) {
            break;
        }
        stages.pop();
    }
    stages
        .into_iter()
        .map(|st| {
            let mut words = strip_shell_keywords(shell_words(st));
            words.retain(|w| !matches!(*w, "2>&1" | "2>/dev/null"));
            words.join(" ")
        })
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" | ")
}

/// Strip heredoc bodies while preserving any commands that follow the closing delimiter.
fn strip_heredoc_bodies(command: &str) -> String {
    if !command.contains("<<") {
        return command.to_owned();
    }
    let mut out = Vec::new();
    let mut end_delim: Option<(String, bool)> = None;
    for line in command.lines() {
        if let Some((delim, strip_tabs)) = &end_delim {
            let check = if *strip_tabs {
                line.trim_start_matches('\t')
            } else {
                line
            };
            if check.trim_end() == delim {
                end_delim = None;
            }
            continue;
        }
        out.push(line);
        // Find a top-level `<<` (not `<<<` here-string).
        let bytes = line.as_bytes();
        let mut i = 0;
        while i + 1 < bytes.len() {
            if bytes[i] == b'<' && bytes[i + 1] == b'<' {
                if bytes.get(i + 2) == Some(&b'<') {
                    i += 3;
                    continue;
                }
                let mut rest = &line[i + 2..];
                let strip_tabs = if let Some(r) = rest.strip_prefix('-') {
                    rest = r;
                    true
                } else {
                    false
                };
                let rest = rest.trim_start();
                let delim: String = if let Some(q) = rest.chars().next().filter(|c| *c == '\'' || *c == '"') {
                    rest[1..].split(q).next().unwrap_or("").to_owned()
                } else {
                    rest.split(|c: char| c.is_ascii_whitespace() || matches!(c, ';' | '&' | '|' | ')'))
                        .next()
                        .unwrap_or("")
                        .trim_start_matches('\\')
                        .to_owned()
                };
                if !delim.is_empty() {
                    end_delim = Some((delim, strip_tabs));
                }
                break;
            }
            i += 1;
        }
    }
    out.join("\n")
}

/// Classify a single shell segment. Returns `(kind, target, is_boilerplate)`.
fn classify_segment(seg: &str) -> Option<(StepKind, String, bool)> {
    // Check if a piped stage writes a file via `tee` (e.g. `echo hi | tee out.txt`).
    if let Some(target) = pipe_tee_target(seg) {
        return Some((StepKind::Edit, target, false));
    }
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
    // Heredoc / redirect file creation (`cat > pair.py <<'PY'`, `: > out.txt`, `tee foo.py`) is an edit.
    if matches!(program.as_str(), "cat" | "tee" | "printf" | "echo" | ":")
        && let Some(target) = redirect_write_target(&words, &program)
    {
        return Some((StepKind::Edit, target, false));
    }
    // Bare `:` (POSIX no-op) without a write redirect is never a real command.
    if program == ":" {
        return None;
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
    // `sed -i` / `sed --in-place` edits a file in place rather than reading it.
    // The file target is the last path-like argument (skipping the `s/a/b/g` script).
    if program == "sed"
        && words[1..].iter().any(|w| {
            let t = w.trim_matches(['\'', '"']);
            t == "-i" || t.starts_with("-i") || t == "--in-place" || t.starts_with("--in-place=")
        })
    {
        let target = words[1..]
            .iter()
            .rev()
            .map(|w| w.trim_matches(['\'', '"']))
            .find(|t| {
                !t.is_empty()
                    && !t.starts_with('-')
                    && !t.starts_with('>')
                    && !t.starts_with('<')
                    && !t.starts_with("s/")
                    && !t.starts_with("y/")
                    && !t.contains(char::is_whitespace)
                    && (t.contains('.') || t.contains('/'))
            })
            .map(file_name)
            .unwrap_or_default();
        return Some((StepKind::Edit, target, false));
    }
    let is_boiler = BOILERPLATE.contains(&program.as_str());
    // `git grep` is a search; `git ls-files` is a directory listing (like `ls`).
    if program == "git" {
        let mut i = 1;
        while i < words.len() {
            let w = words[i].trim_matches(['\'', '"']);
            if matches!(w, "-C" | "-c" | "--git-dir" | "--work-tree") {
                i += 2;
                continue;
            }
            if !w.starts_with('-') {
                if w == "grep" {
                    let pattern = search_pattern("grep", &words[(i + 1).min(words.len())..]);
                    return Some((StepKind::Search, pattern, false));
                }
                if w == "ls-files" {
                    return Some((StepKind::Read, "./".into(), false));
                }
                break;
            }
            i += 1;
        }
    }
    if SEARCHERS.contains(&program.as_str()) {
        let pattern = search_pattern(&program, &words[1.min(words.len())..]);
        return Some((StepKind::Search, pattern, false));
    }
    if READERS.contains(&program.as_str()) {
        let target = if matches!(program.as_str(), "ls" | "tree") {
            // Trailing slashes mark directories, so listings never count as files read.
            let mut dirs: Vec<String> = words[1..]
                .iter()
                .filter(|w| !w.starts_with(['-', '>', '<']) && **w != "2>&1")
                .map(|w| file_name(w.trim_matches(['\'', '"'])))
                .filter(|d| !d.is_empty())
                .map(|d| format!("{d}/"))
                .collect();
            dirs.dedup();
            if dirs.is_empty() {
                "./".into()
            } else {
                dirs.into_iter().take(3).collect::<Vec<_>>().join(", ")
            }
        } else {
            file_arg().unwrap_or_default()
        };
        return Some((StepKind::Read, target, false));
    }
    // `python3 -m pytest`, `python -m unittest`, etc.
    if matches!(program.as_str(), "python" | "python3") {
        let mut iter = words[1..].iter();
        while let Some(w) = iter.next() {
            if *w == "-m"
                && let Some(module) = iter.next()
            {
                let m = module.trim_matches(['\'', '"']);
                if PYTHON_MODULES.contains(&m) || is_check(m) {
                    return Some((StepKind::Run, m.to_owned(), false));
                }
            }
        }
    }
    // `uv run pytest` or `uv run script.py`
    if program == "uv" {
        let mut iter = words[1..].iter();
        if iter.next().is_some_and(|w| *w == "run") {
            for w in iter {
                let t = w.trim_matches(['\'', '"']);
                if t.starts_with('-') || t.is_empty() {
                    continue;
                }
                if t.contains('.') || t.contains('/') {
                    return Some((StepKind::Run, file_name(t), false));
                }
                return Some((StepKind::Run, t.to_owned(), false));
            }
        }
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
            // Skip cargo toolchain overrides like `+nightly`.
            if program == "cargo" && sub.starts_with('+') {
                continue;
            }
            if !sub.starts_with('-') && !sub.is_empty() && !sub.contains('/') {
                // `npm run test` / `pnpm run lint` → `npm test` / `pnpm lint`.
                if matches!(program.as_str(), "npm" | "pnpm" | "yarn" | "bun") && sub == "run" {
                    if let Some(script) = iter
                        .find(|s| !s.starts_with('-'))
                        .map(|s| s.trim_matches(['\'', '"']))
                        .filter(|s| !s.is_empty())
                    {
                        return Some((StepKind::Run, format!("{program} {script}"), false));
                    }
                }
                return Some((StepKind::Run, format!("{program} {sub}"), false));
            }
        }
    }
    Some((StepKind::Run, program, is_boiler))
}

/// Priority rank of a classified segment when picking the headline of a compound command:
/// Edit > test check > other check > substantive Run > setup Run > Read/Search.
fn segment_rank(kind: StepKind, target: &str) -> u8 {
    match kind {
        StepKind::Edit => 5,
        StepKind::Run if is_test_check(target) => 4,
        StepKind::Run if is_check(target) => 3,
        StepKind::Run
            if SETUP_COMMANDS.contains(&target)
                || matches!(target, "git add" | "git rm" | "git mv") =>
        {
            1
        }
        StepKind::Run => 2,
        StepKind::Read | StepKind::Search => 0,
        _ => 2,
    }
}

/// A shell command's kind and its short name (`cargo test`), used to group and count steps.
/// For compound Astra commands (`cd repo; export FOO=1; cargo test`), skips preamble
/// boilerplate (`cd`, `export`, `VAR=...`, `sleep`, `mktemp`, `echo`) to surface the
/// substantive command.
pub fn classify_command(command: &str) -> (StepKind, String) {
    let (kind, target, _) = describe_command(command);
    (kind, target)
}

/// [`classify_command`] plus the part of the command that matters, for display:
/// `cd repo && RUST_LOG=1 cargo test -p x 2>&1 | tail -5` reads `cargo test -p x`.
pub fn describe_command(command: &str) -> (StepKind, String, String) {
    // Strip heredoc bodies while preserving commands that follow the closing delimiter.
    let stripped = strip_heredoc_bodies(command);
    // Unwrap a single outer subshell `(cd foo && cargo test)` so inner segments are visible.
    let trimmed = stripped.trim();
    let inner = trimmed
        .strip_prefix('(')
        .and_then(|s| s.strip_suffix(')'))
        .filter(|s| !s.is_empty())
        .unwrap_or(trimmed);
    let mut best: Option<(u8, StepKind, String, &str)> = None;
    let mut fallback: Option<(StepKind, String, &str)> = None;
    for seg in split_segments(inner) {
        let Some((kind, target, boiler)) = classify_segment(seg) else {
            continue;
        };
        if boiler {
            // Never prefer `cd` / `export` / `:` / `.` / `source` boilerplate as a label when a
            // command is a compound shell script; keep only non-trivial fallbacks.
            if !matches!(target.as_str(), "cd" | ":" | "." | "source" | "export" | "set" | "unset") {
                fallback.get_or_insert((kind, target, seg));
            }
            continue;
        }
        let rank = segment_rank(kind, &target);
        match &best {
            None => best = Some((rank, kind, target, seg)),
            Some((best_rank, ..)) if rank > *best_rank => {
                best = Some((rank, kind, target, seg));
            }
            _ => {}
        }
    }
    match best.map(|(_, k, t, s)| (k, t, s)).or(fallback) {
        Some((kind, target, seg)) => {
            let shown = display_command(inner);
            (kind, target, if shown.is_empty() { tidy_segment(seg) } else { shown })
        }
        None => (StepKind::Run, String::new(), one_line(command, 200)),
    }
}

/// A compound command as a person would read it: every segment that does something, in
/// order and with its connector, minus leading `cd`/`export` setup, env assignments, `2>&1`
/// and trailing `| tail` / `| head`. Astra chains reads, searches and checks into one call,
/// so showing only the headline segment would hide most of what ran.
fn display_command(inner: &str) -> String {
    let base = inner.as_ptr() as usize;
    let mut out = String::new();
    let mut prev_end = 0;
    let mut leading = true;
    for seg in split_segments(inner) {
        let start = seg.as_ptr() as usize - base;
        let sep = inner[prev_end..start].trim();
        prev_end = start + seg.len();
        if leading && is_setup_segment(seg) {
            continue;
        }
        leading = false;
        let shown = display_segment(seg);
        if shown.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push_str(match sep {
                "&&" => " && ",
                "||" => " || ",
                _ => "; ",
            });
        }
        out.push_str(&shown);
    }
    out
}

/// `cd repo`, `export X=1`, `set -e`, `d=$(mktemp -d)`: setup before the real work.
fn is_setup_segment(seg: &str) -> bool {
    let words: Vec<&str> = shell_words(seg).into_iter().skip_while(|w| is_env_assign(w)).collect();
    match words.first() {
        None => true,
        Some(w) => matches!(*w, "cd" | "pushd" | "export" | "set" | "unset" | "source" | "." | ":"),
    }
}

/// One segment without what only shapes the model's view of the output.
fn display_segment(seg: &str) -> String {
    let mut stages = split_pipes(seg);
    while stages.len() > 1 {
        let last_words = strip_shell_keywords(shell_words(stages.last().expect("non-empty")));
        if !matches!(last_words.first().copied(), Some("head" | "tail" | "cat")) {
            break;
        }
        stages.pop();
    }
    stages
        .into_iter()
        .enumerate()
        .map(|(i, st)| {
            let mut words = shell_words(st);
            if i == 0 {
                let assigns = words.iter().take_while(|w| is_env_assign(w)).count();
                // A bare assignment is a command of its own; keep it.
                if assigns < words.len() {
                    words.drain(..assigns);
                }
            }
            words.retain(|w| !matches!(*w, "2>&1" | "2>/dev/null"));
            words.join(" ")
        })
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" | ")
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
/// Show a known, complete program name, never an unfinished word or a bare script runner
/// (`sh`, `python3`, `node`) that would flash before the actual script name arrives.
fn draft_program(command: &str) -> Option<String> {
    for segment in split_segments(command) {
        let words = strip_shell_keywords(shell_words(segment));
        let Some(&program) = words.first() else { continue };
        if words.len() == 1 && command.ends_with(program) {
            continue;
        }
        let name = file_name(program);
        if RUNNERS.contains(&name.as_str()) {
            continue;
        }
        if SUBCOMMANDS.contains(&name.as_str())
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

/// The shell command inside a recorded call, tidied for display.
pub fn command_from_call(name: &str, arguments: &str) -> Option<String> {
    if !matches!(name, "bash" | "shell" | "exec") {
        return None;
    }
    let args: Value = serde_json::from_str(arguments).ok()?;
    Some(describe_command(args.get("command")?.as_str()?).2)
}

/// Words that make a command a check: its pass or fail is news, unlike `git status`'s.
const CHECKS: [&str; 16] = [
    "test", "tests", "check", "clippy", "build", "lint", "pytest", "tsc", "typecheck", "nextest",
    "vitest", "jest", "unittest", "mypy", "ruff", "rspec",
];

/// Test runners specifically (displayed as `testing` / `tested` rather than `checking`).
const TEST_CHECKS: [&str; 9] = [
    "test", "tests", "pytest", "nextest", "vitest", "jest", "unittest", "rspec", "mocha",
];

pub fn is_check(target: &str) -> bool {
    target
        .split(|c: char| !c.is_alphanumeric())
        .any(|w| CHECKS.contains(&w))
}

pub fn is_test_check(target: &str) -> bool {
    target
        .split(|c: char| !c.is_alphanumeric())
        .any(|w| TEST_CHECKS.contains(&w))
}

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
        assert_eq!(c("rg -n foo src/"), (StepKind::Search, "foo".into()));
        assert_eq!(c("git grep x"), (StepKind::Search, "x".into()));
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
            (StepKind::Search, "instructions".into())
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
        assert_eq!(c("ls"), (StepKind::Read, "./".into()));
        assert_eq!(c("ls -la src"), (StepKind::Read, "src/".into()));
        assert_eq!(c("ls src tests"), (StepKind::Read, "src/, tests/".into()));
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
        // In-place sed and piped tee are edits, not reads or boilerplate.
        assert_eq!(c("sed -i '' 's/a/b/g' src/foo.rs"), (StepKind::Edit, "foo.rs".into()));
        assert_eq!(c("echo hi | tee out.txt"), (StepKind::Edit, "out.txt".into()));
        // Test/check runners via python -m, uv run, cargo +nightly, npm run.
        assert_eq!(c("python3 -m pytest -x"), (StepKind::Run, "pytest".into()));
        assert_eq!(c("uv run pytest"), (StepKind::Run, "pytest".into()));
        assert_eq!(c("cargo +nightly test -p x"), (StepKind::Run, "cargo test".into()));
        assert_eq!(c("npm run lint"), (StepKind::Run, "npm lint".into()));
        // Compound commands prefer checks/edits over setup/builds, and keep post-heredoc commands.
        assert_eq!(c("cargo build && cargo test"), (StepKind::Run, "cargo test".into()));
        assert_eq!(c("rm -rf target && cargo test"), (StepKind::Run, "cargo test".into()));
        assert_eq!(
            c("cat > foo.txt <<'EOF'\nhello\nEOF\ncargo test"),
            (StepKind::Edit, "foo.txt".into())
        );
        assert_eq!(
            c("python3 - <<'PY'\nprint(1)\nPY\ncargo test"),
            (StepKind::Run, "cargo test".into())
        );
        // git -C ... grep is a search, and rg --color never doesn't mistake `never` for pattern.
        assert_eq!(c("git -C repo grep 'needle'"), (StepKind::Search, "needle".into()));
        assert_eq!(c("rg --color never needle src"), (StepKind::Search, "needle".into()));
        // POSIX no-op `:` and `source`/`.` preamble never show up as `ran :`.
        assert_eq!(c(": > out.txt"), (StepKind::Edit, "out.txt".into()));
        assert_eq!(c(": && cargo test"), (StepKind::Run, "cargo test".into()));
        assert_eq!(c(": 'just a comment'"), (StepKind::Run, String::new()));
        assert_eq!(c(". venv/bin/activate && pytest"), (StepKind::Run, "pytest".into()));
    }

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
    fn searches_name_their_pattern() {
        let p = |s| classify_command(s).1;
        assert_eq!(p(r#"rg -n "fn layout" crates | head -5"#), "fn layout");
        assert_eq!(p("rg -g '*.rs' -A 3 TODO src"), "TODO");
        assert_eq!(p("grep -rne 'a b' ."), "a b");
        assert_eq!(p("grep -rnE 'a|b' src"), "a|b");
        assert_eq!(p("rg -- --flag"), "--flag");
        assert_eq!(p("fd -e rs stretch"), "stretch");
        assert_eq!(p("find . -type f -name '*.rs'"), "*.rs");
        assert_eq!(p("rg --files"), "");
    }

    #[test]
    fn commands_show_the_part_that_matters() {
        let d = |s| describe_command(s).2;
        assert_eq!(
            d("cd /a/very/long/path && RUST_LOG=1 cargo test -p x 2>&1 | tail -20"),
            "cargo test -p x"
        );
        assert_eq!(d("cat log.json | jq .errors | head -3"), "cat log.json | jq .errors");
        assert_eq!(d("python3 - <<'PY'\nimport os\nprint(1)\nPY"), "python3 - <<'PY'");
        // Every segment that does something stays, with its connector.
        assert_eq!(
            d("ls -la; git status --short; rg -n -i 'carton'"),
            "ls -la; git status --short; rg -n -i 'carton'"
        );
        assert_eq!(
            d("cd crates/x; export FOO=1; cargo test --lib && git diff --check 2>&1 | tail -3"),
            "cargo test --lib && git diff --check"
        );
        assert_eq!(
            d("for f in src/*; do echo \"--- $f\"; cat \"$f\"; done; bash tests/run.sh"),
            "for f in src/*; do echo \"--- $f\"; cat \"$f\"; done; bash tests/run.sh"
        );
        assert!(is_check("cargo test") && is_check("pytest") && is_check("run-tests.sh"));
        assert!(!is_check("latest.json") && !is_check("git status"));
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
        assert_eq!(from_call("bash", r#"{"command":"rg x"}"#), (StepKind::Search, vec!["x".into()]));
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
