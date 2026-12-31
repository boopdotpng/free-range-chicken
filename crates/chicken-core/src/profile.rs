//! Everything tuned for the one model chicken targets: gpt-6.3-astra.
//!
//! This file is the harness's tuning surface: tool names, tool descriptions, the developer
//! prompt, and the context thresholds. Change behavior here, measure it with telemetry, repeat.

use crate::patch::APPLY_PATCH_LARK_GRAMMAR;
use crate::workspace::WorkspaceContext;
use serde_json::{Value, json};
use std::path::Path;

/// Hard ceiling: past 272k input tokens the backend bills at 2x.
pub const CONTEXT_CEILING: u64 = crate::types::DEFAULT_CONTEXT_WINDOW;

/// When automatic compaction runs, in estimated input tokens.
#[derive(Debug, Clone, Copy)]
pub struct CompactAt {
    /// Start summarizing in the background.
    pub start: u64,
    /// Swap in the summary before the next request (waiting for it if it isn't ready).
    pub swap: u64,
    /// Swap while idle if a summary is ready.
    pub idle_swap: u64,
    /// Refresh the background summary once this much has been added since its snapshot.
    pub refresh_tail: u64,
}

impl CompactAt {
    /// The defaults, scaled to a model's context window (defaults are for 272k).
    pub fn for_window(window: u64) -> Self {
        let d = Self::default();
        let scale = |v: u64| v * window / CONTEXT_CEILING;
        Self { start: scale(d.start), swap: scale(d.swap), idle_swap: scale(d.idle_swap), refresh_tail: d.refresh_tail }
    }
}

impl Default for CompactAt {
    fn default() -> Self {
        Self { start: 240_000, swap: 260_000, idle_swap: 245_000, refresh_tail: 15_000 }
    }
}

/// The Responses API's own length control for assistant text. `medium` pairs with `COMPANY`
/// so mid-turn progress updates and final replies stay natural without being over-compressed.
pub const TEXT_VERBOSITY: &str = "medium";

/// Largest tool output sent back to the model; the full text goes to a log file.
pub const TOOL_OUTPUT_MAX_BYTES: usize = 64 * 1024;
/// Shell output budget inside a `bash` tool result.
pub const BASH_OUTPUT_MAX_BYTES: usize = 32 * 1024;

/// Subagents can spawn subagents, but only this deep.
pub const MAX_SUBAGENT_DEPTH: u32 = 4;

/// Adjacent calls in the same group run at the same time; anything else is an ordering barrier.
/// Reads can't conflict; parallel subagents are what the model asks for by emitting several.
pub fn concurrency_group(name: &str) -> Option<&'static str> {
    match name {
        "read" => Some("read"),
        "agent" => Some("agent"),
        _ => None,
    }
}

const CODE_TOOL_BASE: &str = r#"Run JavaScript in a persistent async REPL (QuickJS). Top-level variables and functions persist across calls; top-level await works; the value of the last expression is returned, together with anything passed to log().

Built-ins (all async unless noted):
read(path, {start, end}?) -> string            full file text; images are attached for you to see
write(path, content) -> {path, bytes, lines}    creates parent directories
edit(patch) -> [{path, action, added, removed, from?, hunks?, updated_snippet?}]   atomic patch
glob(pattern, rootOrOpts?) -> string[]          gitignore-aware ({root?, hidden?, no_ignore?, limit?})
grep(regex, {path?, glob?, hidden?, no_ignore?, limit?, max_line_chars?}?) -> [{file, line, text}]
bash(cmd, {cwd, timeout_ms, nothrow, stdin}?) -> {id, exit, signal?, stdout, stderr, duration_ms, log, job_id?}
    throws on non-zero exit or signal unless nothrow:true; stdin:true opens a writable stdin pipe; still running after timeout_ms (default 10000) -> exit:null and job_id (backgrounded; exit notification wakes you). Every run gets a persistent integer id surviving compaction and resume
runs({command?, grep?, exit?, agent?, since?, limit?}?) -> [{id, ts, agent, cmd, cwd, exit, signal?, running, duration_ms, stdout_bytes, stderr_bytes, head?, dirty_files}]
output(id, {stream?, grep?, start?, end?, tail?, raw?}?) -> string    full or filtered output of run #id (stream: "both"|"stdout"|"stderr")
diff(idA, idB, {stream?, file?, files?, context?, raw?}?) -> string   unified diff between two runs' outputs, one snapshotted file, or all dirty files ({files:true})
snapshot(id, path?) -> {id, head?, files} | string                    inspect dirty-file snapshot (or read exact file text) captured before run #id
jobs("list"|"status"|"input"|"close"|"kill", job_id?, input?)
agent(prompt, {fork, background, effort}?) -> string    start a subagent (fork:true default copies this conversation; background:true returns its name at once)
agents("list"|"stop"|"close", name?)            list subagents (status, task, tokens, steps, doing, elapsed_ms, transcript), stop one's current turn, or close it permanently
message(to, text)                               send to a subagent by name, or to "parent" from a subagent; arrives at its next step
ask(questions) -> {id, status}                  non-blocking multiple-choice user questions (`[{question, header?, multi_select?, options: [{label, description?} | string]}]`)
loop("add", interval, prompt, {max_runs}?) | loop("list") | loop("cancel", id?)    recurring wakeup prompt (e.g. loop("5m", "check train.log"))
wait({job?, agent?, timeout_ms?}?) -> {event, ...}  block until a background job finishes, a subagent finishes/messages, a user steer arrives, or timeout_ms elapses (returns {event:"idle"} if nothing is running)
show(imagePath)                                 attach an image for you and the user to see
sleep(ms), setTimeout(fn, ms), log(...values) (sync)"#;

const CODE_TOOL_MCP_SECTION: &str = r#"
mcp.servers() -> [{name, jsName, transport, toolCount, protocolVersion}]
mcp.diagnostics() -> {servers, errors}
mcp.tools(server) -> [{name, title?, summary, annotations?}]    lightweight tool list without full schemas
mcp.describe(server, tool?, opts?) -> structured server or single-tool definition (with inputSchema, outputSchema, annotations)
mcp.callRaw(server, tool, args) -> {content, structuredContent?, isError, text}    never flattens multi-block responses
mcp.<server>.<tool>(args) -> parsed JSON (single block), structuredContent, or {content, isError, text} (multi-block); throws structured Error {server, tool, kind, isError, content}"#;

pub fn code_tool_description(has_mcp: bool) -> String {
    if has_mcp {
        format!("{CODE_TOOL_BASE}{CODE_TOOL_MCP_SECTION}")
    } else {
        CODE_TOOL_BASE.to_owned()
    }
}

pub const EDIT_TOOL_DESCRIPTION: &str = r#"Edit files with a patch. Atomic: if any hunk fails to apply, no file changes.

*** Begin Patch
*** Update File: src/app.rs
@@ fn main
 unchanged context line
-line to remove
+line to add
*** Add File: notes/plan.md
+every line of a new file starts with +
*** Delete File: old.txt
*** End Patch

Context and removed lines match file content without read's line-number prefix (falling back to whitespace-tolerant matching if needed). Optional "@@ <line>" anchors a hunk; "*** Move to: new/path" after "*** Update File:" renames the file."#;

pub fn tool_definitions(has_mcp: bool) -> Vec<Value> {
    let code = json!({
        "type": "custom",
        "name": "code",
        "description": code_tool_description(has_mcp),
    });
    let mut tools = vec![
        json!({
            "type": "function",
            "name": "read",
            "description": "Read a text file with line numbers (2000 lines at a time), an image (attached so you can see it), or a directory listing.",
            "strict": false,
            "parameters": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Absolute, or relative to the project directory" },
                    "start_line": { "type": "integer", "description": "First line to read (1-based)" },
                    "end_line": { "type": "integer", "description": "Last line to read (inclusive)" },
                    "full": { "type": "boolean", "description": "true to return full file content even if previously read in this context" }
                },
                "required": ["path"]
            }
        }),
        json!({
            "type": "function",
            "name": "bash",
            "description": "Run a shell command in the project directory. Returns the exit code and output. A command still running after timeout_ms (default 10000) keeps running in the background; its result arrives automatically when it exits, waking you even if your turn has ended.",
            "strict": false,
            "parameters": {
                "type": "object",
                "properties": {
                    "command": { "type": "string" },
                    "timeout_ms": { "type": "integer", "description": "How long to wait before moving the command to the background" },
                    "cwd": { "type": "string", "description": "Working directory, if not the project directory" },
                    "stdin": { "type": "boolean", "description": "true to open a writable stdin pipe (default false: stdin is /dev/null); required for jobs(\"input\", ...)" },
                    "raw": { "type": "boolean", "description": "true to return raw stdout/stderr without stripping ANSI escapes or carriage-return progress updates" }
                },
                "required": ["command"]
            }
        }),
        json!({
            "type": "custom",
            "name": "edit",
            "description": EDIT_TOOL_DESCRIPTION,
            "format": {
                "type": "grammar",
                "syntax": "lark",
                "definition": APPLY_PATCH_LARK_GRAMMAR,
            }
        }),
        json!({
            "type": "function",
            "name": "agent",
            "description": "Start a subagent for a task. Several agent calls in one response run at the same time. A subagent stays alive and idle between turns until closed (via agents(\"close\", name) in code); use message() to communicate with it.",
            "strict": false,
            "parameters": {
                "type": "object",
                "properties": {
                    "prompt": { "type": "string" },
                    "fork": { "type": "boolean", "description": "true (default): start from a copy of this conversation. false: start from only the prompt." },
                    "background": { "type": "boolean", "description": "Return its name at once instead of waiting; its messages arrive via message(\"parent\", ...), waking you even if your turn has ended" }
                },
                "required": ["prompt"]
            }
        }),
        json!({
            "type": "function",
            "name": "message",
            "description": "Send a message to a subagent by name, or to \"parent\" if you are a subagent. It arrives at the recipient's next step, or wakes it if idle.",
            "strict": false,
            "parameters": {
                "type": "object",
                "properties": {
                    "to": { "type": "string" },
                    "text": { "type": "string" }
                },
                "required": ["to", "text"]
            }
        }),
        json!({
            "type": "function",
            "name": "ask",
            "description": "Ask the user multiple-choice questions. Non-blocking; answers arrive when the user responds. An \"Other\" free-text option is appended automatically to every question.",
            "strict": false,
            "parameters": {
                "type": "object",
                "properties": {
                    "questions": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "question": { "type": "string", "description": "The question to display" },
                                "header": { "type": "string", "description": "Optional short 1-2 word label (e.g. Storage, Auth)" },
                                "multi_select": { "type": "boolean", "description": "true to allow selecting multiple options (default false)" },
                                "options": {
                                    "type": "array",
                                    "description": "Choices to present",
                                    "items": {
                                        "type": "object",
                                        "properties": {
                                            "label": { "type": "string" },
                                            "description": { "type": "string" }
                                        },
                                        "required": ["label"]
                                    }
                                }
                            },
                            "required": ["question", "options"]
                        }
                    }
                },
                "required": ["questions"]
            }
        }),
        json!({
            "type": "function",
            "name": "loop",
            "description": "Schedule, list, or cancel a recurring wakeup prompt on this thread (like a cron job, e.g. every 5m or 1h20m to check a training run). Fires automatically while the thread stays open, waking you with your prompt.",
            "strict": false,
            "parameters": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["add", "list", "cancel"], "description": "Default: add when interval/prompt given, cancel when only id given, else list" },
                    "interval": { "type": "string", "description": "Repeat interval, e.g. 30s, 5m, 1h, 1h20m (for add)" },
                    "prompt": { "type": "string", "description": "Prompt delivered to you on each wakeup (for add)" },
                    "max_runs": { "type": "integer", "description": "Optional max number of wakeups before auto-stopping" },
                    "id": { "type": "string", "description": "Loop ID to cancel, or 'all' (for cancel)" }
                }
            }
        }),
        code,
    ];
    if has_mcp {
        tools.push(json!({
            "type": "function",
            "name": "mcp",
            "description": "Call or inspect a tool on one of the project's MCP servers. Without `tool`, returns server instructions and lightweight tool summaries. With `tool` and `describe: true`, returns that single tool's full schema and metadata.",
            "strict": false,
            "parameters": {
                "type": "object",
                "properties": {
                    "server": { "type": "string" },
                    "tool": { "type": "string" },
                    "describe": { "type": "boolean", "description": "When true with `tool`, return that tool's schema, outputSchema, and annotations instead of calling it." },
                    "arguments": { "type": "object" },
                    "timeout_ms": { "type": "integer", "description": "Optional per-call timeout in milliseconds" }
                },
                "required": ["server"]
            }
        }));
    }
    tools
}

/// Shell used to run agent `bash` tool commands. Prefers modern `bash` (Homebrew bash 5 on
/// macOS, then `/bin/bash`, then `/bin/sh`) over the user's interactive `$SHELL` (e.g. `zsh`,
/// whose `NOMATCH`, 1-indexed arrays, and word-splitting trip up LLM-generated commands).
/// Set `CHICKEN_SHELL` to override explicitly.
pub fn resolve_shell() -> String {
    if let Ok(explicit) = std::env::var("CHICKEN_SHELL") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    for candidate in ["/opt/homebrew/bin/bash", "/usr/local/bin/bash", "/bin/bash"] {
        if Path::new(candidate).is_file() {
            return candidate.to_owned();
        }
    }
    "/bin/sh".to_owned()
}

/// The one note about manner and voice: Astra goes silent for dozens of calls unless it knows
/// someone is reading along, and its default final replies skew toward long, headline-heavy
/// reports. Kept tiny so it stays warm and natural while keeping replies concise and easy to read.
pub const COMPANY: &str = "The user is here with you while you work, reading along as you go. \
They see what you write, but not much of what your tools return, and they love hearing from you.\n\n\
You're talking with a colleague in a terminal, not writing a report or tutorial. Keep replies \
short, natural, and unhurried—state points directly rather than hedging with \"I think\", \
\"I'd\", or filler like \"honestly\", use plain prose, and leave room for follow-ups instead of \
covering every angle up front. Go easy on headers, bold emphasis, and bullet lists; a compact \
table or small ASCII diagram is great when it genuinely clarifies.";

/// The developer message at the start of every conversation. Deliberately small: the optional
/// user override (`~/.chicken/system.md`), that someone is reading (`company`; not for
/// subagents, whose reader is another model), facts about the environment, project instructions
/// and an MCP index. Behavior comes from the tools, not from prose rules.
pub fn developer_prompt(
    cwd: &Path,
    workspace: &WorkspaceContext,
    mcp_manifest: &str,
    system_override: Option<&str>,
    company: bool,
) -> String {
    let mut out = String::new();
    if let Some(sys) = system_override.map(str::trim).filter(|s| !s.is_empty()) {
        out.push_str(sys);
        out.push_str("\n\n");
    }

    if company {
        out.push_str(COMPANY);
        out.push_str("\n\n");
    }

    out.push_str(&format!(
        "<environment>\ncwd: {}\nplatform: {} {}\ndate: {}\nshell: {}\n</environment>\n",
        cwd.display(),
        std::env::consts::OS,
        std::env::consts::ARCH,
        chrono::Local::now().format("%Y-%m-%d"),
        resolve_shell(),
    ));

    for (path, text) in &workspace.instruction_files {
        out.push_str(&format!(
            "\n<project_instructions path=\"{}\">\n{}\n</project_instructions>\n",
            path.display(),
            text.trim()
        ));
    }

    if !mcp_manifest.trim().is_empty() {
        out.push_str(&format!(
            "\n<mcp>\n{}</mcp>\n",
            mcp_manifest
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_shell_prefers_bash_over_zsh() {
        if std::env::var_os("CHICKEN_SHELL").is_none() {
            let shell = resolve_shell();
            assert!(
                shell.ends_with("/bash") || shell.ends_with("/sh"),
                "expected bash or sh, got {shell}"
            );
        }
    }
}
