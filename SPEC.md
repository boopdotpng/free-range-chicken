# Free-Range Chicken (`chicken`) — harness specification

`chicken` is a Rust coding harness for `gpt-6.3-astra` via ChatGPT sign-in, targeting macOS and Linux, including SSH. [FINDINGS.md](FINDINGS.md) explains the failure cases behind these requirements. This file defines the intended behavior and acceptance tests, not a list of completed features.

**Build order:** stabilize the engine first. The [CLI entry point](crates/chicken-cli/src/main.rs) runs a fullscreen prototype or a one-shot prompt. Refine the renderer against replays. ACP/T3 comes after the terminal.

## 1. Design constraints

1. **Facts, not instructions.** The harness tells the model only facts: environment, project instructions (`AGENTS.md`/`CLAUDE.md`), an MCP index, tool documentation, and outcomes (exit codes, job results, context usage). It never tells the model how to work. Before adding any model-facing sentence, schema field or limit, ask whether it is a fact or a nudge; nudges need the user’s explicit approval. Problems such as repeated failures are surfaced to the user in the UI, not to the model. Already rejected: a required per-call `description` field, a `todo` tool, skills discovery, framing around subagent prompts, policy lines about thread IDs, a "finish up and hand off" nudge near the context limit, batching advice in tool descriptions, blocking repeat reads, and a cap on the foreground wait. One line about manner is approved, and it is a fact: the user is there, reading along, and loves hearing from the model (`profile::COMPANY`). It never says when or how to speak, and subagents started fresh don’t get it (forks inherit the parent’s prefix unchanged, for the cache). The user’s optional `~/.chicken/system.md` is theirs, not harness policy. Measure the complete first input, including tool definitions.
2. **Hybrid by default.** Direct `read`, `bash`, `edit`, `agent`, `message` (and `mcp` when the project has servers) alongside persistent JavaScript `code`. Both paths share execution, cancellation, logging and activity semantics. Code-only is an explicit comparison profile, not a mandatory wrapper or an automatic mode switch.
3. **User controls effort.** `low | medium | high | xhigh | max`, default `high`. Apply the selection to the first request and every subsequent request until changed. No adaptive escalation, forced persistence or timed commentary. Priority tier and reasoning summaries are independent controls.
4. **Real host access.** No local sandbox, approval prompts or Guardian reviewer. Commands run with the user’s privileges, environment, devices, sockets and network access. Only use this design in trusted workspaces. It does not remove provider restrictions or guarantee isolation.
5. **Explicit context rollover.** Ceiling of 272,000 input tokens for Astra (past it, billing doubles). No automatic compaction, idle summaries, mandatory task ledger or cross-session memory. The size of each request is estimated *before* sending. **Automatic compaction (default)** keeps a session running unattended. From ~220k, a background request asks the server for a compaction of the history so far: the normal endpoint with a `compaction_trigger` item appended, on a forked client, while the model keeps working. At ~250k (or ~230k while idle) the context is replaced instantly. The new context is: developer prompt, the opaque `compaction` item, a harness facts message (below), then every item after the snapshot verbatim (reasoning items dropped). JS state is kept. The summary is refreshed if ~15k tokens accumulate after its snapshot. A summary that isn't ready at the swap is awaited (Codex's measured median is ~94 s); a failed one is retried in the foreground. A breaker stops after 3 compactions in one turn. No harness-written summary prompt exists. With compaction off, a request that would cross the ceiling is not sent and the turn stops cleanly (`ContextFull`). The user then chooses: have the model write a handoff (one request past the line), write the note themselves (`/handoff …`), or continue past the ceiling until the next handoff. A subagent that fills up with compaction off reports failure to its parent. The model can call `handoff(note)` directly at any time. A fresh context starts with facts only: the chain's original request verbatim (≤4k chars), the note, the user's messages and steers from the context being left verbatim (≤2k chars each, ≤12k total, newest first; anything clipped is saved to a file and pointed to), still-running jobs and subagents, `git status`, and the paths of the previous `conversation.md` (messages only, one line per stretch of tool calls) and `transcript.md` (everything). Each `conversation.md` links to the one before it, so the chain can be walked back cheaply. Diagnostics stay local.
6. **No bundled integrations.** No built-in web search, plugin catalog, global MCP servers, formatter or mandatory exploration agents. Prefer tools already on `PATH`. Load project integrations only where configured.

### 1.1 Astra behavior we design for

These are [evaluation criteria](FINDINGS.md#gpt-63-astra-behaviors-to-curb), **not** text to paste into the prompt. The harness should expose evidence of a problem before adding another instruction to suppress it.

| Failure | Required affordance | Regression scenario |
|---|---|---|
| Drops scope, especially after a steer | Preserve original input, subsequent constraints and delivery order. | Rewrite a renderer **and** remove an old path; add a question mid-turn. Score all three separately. |
| Invents compatibility rules or substitutes a toy demo | Make current project files, diffs, concrete artifacts and unfiltered logs accessible. | A changed spec forbids a fallback. Check the actual execution path, not just the new API. |
| Checks every hunk for reassurance | Atomic multi-file patches with precise receipts; independent reads overlap. | Compare a coupled refactor with and without repeated passing checks. Keep targeted probes and real final verification. |
| Declares victory on a proxy | Distinguish a successful invocation from an observed outcome. Preserve exit, signal, pending state and measurements. | Tests pass but the requested benchmark regresses, or a tool reports success without changing the UI. |
| Gives up, seeks routine confirmation or loops indefinitely | Distinguish recoverable errors from blockers. Show partial results, elapsed time and live progress. Keep steering and interruption available. | A failed approach leaves useful work possible; a hung job must not require repeated polls or poison the next turn. |

## 2. Workspace and ownership

```text
crates/
├── chicken-core/          UI-independent agent engine
│   └── src/
│       ├── profile.rs     Astra defaults, prompt, tool schemas and budgets
│       ├── auth.rs        Browser/device login and locked refresh
│       ├── wire.rs        Responses WebSocket, SSE replay, cache diagnostics
│       ├── engine.rs      Turn loop, ordering, steering, agents and handoff
│       ├── types.rs       History, wire and activity contracts
│       ├── broker.rs      Shared operations, jobs and activity events
│       ├── patch.rs       Multi-file patch grammar and application
│       ├── repl.rs        Persistent QuickJS and broker bindings
│       ├── workspace.rs   Project instructions and skills
│       └── session.rs     History, transcript, attachments and diagnostics
├── chicken-mcp/           Project-scoped stdio and Streamable HTTP client
├── chicken-cli/           Fullscreen terminal prototype and one-shot CLI
└── chicken-acp/           Future thin ACP adapter for T3
```

The engine owns the turn. The broker owns operations. A client consumes events and sends input; it must not parse terminal strings to reconstruct task state or implement a second agent loop. No daemon, frontend, per-turn Git checkpoint or live provider is required for deterministic engine tests.

## 3. ChatGPT sign-in and Responses transport

Treat the details below as versioned compatibility requirements for the audited Codex backend. Keep them covered by fixtures and a separate opt-in live probe. Do not assume a client-side prompt measurement rules out server-side instructions.

### 3.1 Authentication

- Use the public OAuth client, issuer and scopes in [auth.rs](crates/chicken-core/src/auth.rs). Browser PKCE uses `http://localhost:1455/auth/callback`, with manual callback entry as a fallback. Headless SSH supports device sign-in at `https://auth.openai.com/device` via the device code, polling and token exchange endpoints.
- Store credentials under `~/.chicken/auth.json` with mode `0600`. Lock and re-read state before refresh so concurrent terminals cannot race a rotating token. Never include credentials in transcripts, UI events, diagnostics or cache diffs.
- Send bearer authorization, the selected `chatgpt-account-id`, `originator: chicken`, session ID and a per-request ID. Distinguish expired auth, quota exhaustion, provider rejection and transport failure. Do not silently change models or effort on error.

### 3.2 Transport and prefix continuity

- Primary: `wss://chatgpt.com/backend-api/codex/responses`, `OpenAI-Beta: responses_websockets=2026-02-06`. Use `previous_response_id` only on the connection that issued it and only for an unchanged prefix. Rotate at 45 minutes, before the observed 60-minute close.
- Warm up on the first keystroke of a message: open the socket (~580 ms measured 2026-12-29, `examples/warm_probe.rs`), or ping an idle one (30–65 ms) and replace it if it doesn’t answer, so a dead socket never costs the 15 s first-event timeout.
- Fallback: `POST https://chatgpt.com/backend-api/codex/responses`, `OpenAI-Beta: responses=experimental`, `Accept: text/event-stream`, zstd request body (level 3). On a lost continuation, replay full committed history. After partial execution, reconcile recorded calls before retrying; never blindly repeat a side effect. Cancellation is not a fallback signal.
- Serialize routing fields first: `model`, `stream`, then optional `service_tier: "priority"`. Use `store: false`, `stream: true`, `parallel_tool_calls: true` when tools are present, `include: ["reasoning.encrypted_content"]` and a stable `prompt_cache_key` (≤64 characters). Pin `reasoning.effort` on the request, not via a later configuration update.
- Put the developer item first in `input`, not top-level `instructions`. Freeze session facts, tool schemas and order for a given prefix. Append changes after history, not ahead of it. Explicit profile changes invalidate transport continuation. Never rotate the prefix to update a clock, spinner or progress counter.
- Replay encrypted reasoning items verbatim, exact tool item and call IDs, completion status, outputs and assistant `phase` (`commentary` or `final_answer`). Preserve deferred-tool results if used. Keep opaque wire items distinct from user-visible summaries. Request `reasoning.summary: "auto"` or `"detailed"`; omit it when off.
- Compare returned cached tokens with the prior input on eligible requests. Flag unexpected drops over 256 tokens after a prefix larger than 1,024 tokens. Record safe metadata in `~/.chicken/cache-alerts.log`; distinguish known resets, expiry and deliberate profile changes from unexplained misses.

### 3.3 Stream execution without waiting for the whole response

```text
provider   [ read A ][ read B ][ edit P ][ read C ][ response completed ]
engine               ├─ run A ────┐
                              ├─ B ┴─► apply P ─► read C
UI         announce → show target → executing → settled / failed / cancelled
```

1. On `response.output_item.added`, announce the call. Forward argument or custom-input deltas so the UI can show an emerging target or generated byte count. Partial arguments, a patch fragment and an unfinished JS program are **never executable**.
2. On `response.output_item.done`, validate the complete call and dispatch it once by call ID. Do not wait for `response.completed`. Reconcile final-only calls without duplicating streamed calls.
3. Group adjacent direct `read` calls for concurrent execution. Other top-level calls are ordering barriers: wait for preceding reads, execute in emitted order, then allow later reads. Do not classify arbitrary shell, JS, MCP or child-agent work as read-only. Within JS, allow explicit concurrency for independent operations and respect dependencies.
4. Commit results in call order even when execution finishes out of order. An interruption prevents queued mutations from starting. Preserve completed results and represent incomplete calls honestly on replay.

## 4. Hybrid tools and shared broker

[profile.rs](crates/chicken-core/src/profile.rs) defines the model-facing schemas and limits. Keep this contract small. The direct and programmatic paths differ in presentation, not in what a successful operation means.

### 4.1 Direct tools

| Name | Input | Contract |
|---|---|---|
| `read` | `path`, optional `start_line`, `end_line` | Numbered UTF-8 text, 1-based inclusive ranges, 2,000 lines by default; directory listing or native image where appropriate. Report the next range. |
| `bash` | `command`, optional `cwd`, `timeout_ms` | Real shell. Report exit or signal, elapsed time, bounded output and full log when clipped, or an explicit running job. No JS wrapper required. |
| `edit` | Freeform `*** Begin Patch` … `*** End Patch` | Lark grammar. One or more add, update, move or delete operations. No JS template or JSON escaping. |
| `todo` | `items: [{content, status}]` | Optional user-visible checklist. Replace the list; statuses are `pending`, `in_progress`, `completed`. Never required to work or finish. |
| `code` | Freeform JavaScript | Run one complete program in the session REPL. Expose nested operations individually to the broker. |

An unchanged, identical direct read range already present in live context may return a pointer to the previous result. Don’t suppress changed data, uncovered ranges, previously clipped content or a read after handoff. The programmatic path must still be able to retrieve the actual text.

**Patch contract:** validate exact context against the current files, stage the whole batch, and apply all or none on mismatch. Preserve unrelated changes. On failure identify the file and hunk and whether anything changed. On success return per-file action, added/removed counts, relevant updated snippets and cheap syntax warnings. A syntax warning is not a test result. No automatic suite or forced diff after each hunk.

### 4.2 Programmatic tools

Use embedded async QuickJS (`rquickjs` on Tokio) with a 256 MiB runtime memory limit, top-level `await`, persistent declarations and interruptible execution. No external JS runtime. Return the last expression and `log()` output. A reset must be visible; never imply that a transcript restores live variables.

```js
// Representative calls, not a second prompt to inject.
const texts = await Promise.all(paths.map(path => read(path, { start: 1, end: 80 })))
const files = await glob('**/*.rs', '.')
const hits = await grep('TODO', { path: 'src', glob: '*.rs', limit: 20 })
await write(path, content)                 // { path, bytes, lines }
const changes = await edit(patch)          // array of per-file deltas
const run = await bash(cmd, { cwd, timeout_ms: 10000, nothrow: true })
await jobs('status', run.job_id)           // if backgrounded; also list/input/kill
await todo(items)                          // optional
const report = await agent(prompt, { fork: false })
await show(imagePath)
const servers = await mcp.servers()
const api = await mcp.describe('bp_kicad')
const result = await mcp.bp_kicad.kicad_edit(args)
log(result)
await handoff(note)                        // explicit context rollover
```

- `read` inside JS returns raw text by default. `write` creates parent directories. `glob` is gitignore-aware; `grep` returns `{file, line, text}` entries, including an empty list for no matches. Support timers without requiring the model to poll jobs.
- Prefer direct calls when each observation changes the next decision. Use JS for large scans, log filtering, MCP aggregation, validated migrations and test matrices. Keep full intermediate data local within resource limits; return relevant summaries and exceptions. Don’t hide a failed iteration behind the final successful one.
- A single program cannot start until its entire input arrives. Keep direct operations available for latency-sensitive work and patches containing backticks or `${…}`. Compare hybrid against `ToolMode::Code` on identical tasks before changing the default.

### 4.3 Shell, jobs and output

- `bash` in JS returns `{exit, stdout, stderr, duration_ms, log, job_id?}`. Nonzero exits throw with the result attached unless `nothrow: true`. Direct `bash` reports the exit explicitly. `exit: null` with a job ID means running; signal termination is not success.
- `timeout_ms` is the foreground wait window (default 10,000 ms, range 500–120,000 ms), **not** a kill deadline. Promote longer work to a background job with a stable ID, log and completion notification. Support listing, status, stdin and explicit kill. Keep execution deadlines distinct from promotion. Notify once, reap finished processes, and don’t append a zombie list to every request.
- Current model-facing preview budgets: 12 KiB for direct shell output and 24 KiB for general tool output. Preserve head and tail, reserve room for stderr, report clipping and point to the full log. Let scripts inspect full results without pushing them through the preview. Provide a usable path to inspect long single-line JSON and large logs.
- Distinguish a shell failure, no matches, background promotion, timeout, interrupt and missing executable. Render an honest partial result if a batch fails. Runtime facts belong in receipts, not in an ever-growing developer prompt.

### 4.4 Agents, sessions and handoff

- `agent(prompt, {fork: true})` defaults to a fork of committed parent history with a compatible cache key, not a guarantee of cache hits. `fork: false` starts an isolated task. Use focused children, not an automatic exploration step. Bound nesting to two levels. Avoid copying attachment bytes or whole worktrees per child. Report lifecycle and terminal state; stopping a foreground turn must not cascade into detached work.
- Under `~/.chicken/sessions/<id>/`, keep replayable `events.jsonl`, readable `transcript.md`, `logs/` and `attachments/`. Preserve the exact request, steers, outputs, errors and links to large artifacts. Do not confuse model-visible history with transient UI frames. Release session resources on disconnect. Resume committed history without replaying side effects.
- Astra context thresholds: below **75%** no model-facing reminder; from **204,000** tokens add a short usage and transcript-path hint; from **94%** (~256k) suggest finishing the current step and calling `handoff(note)`. At the **272,000** ceiling stop cleanly rather than silently compacting or continuing past it. Keep the UI context meter available throughout.
- User `/handoff` or model `await handoff(note)` starts a new session at a clean boundary with base project context, a freeform note, previous transcript path, `git status --short` if available and any existing optional checklist. Reset the cache key, transport continuation, usage, duplicate-read cache and JS scope. On resume or handoff, identify fresh scope and actual surviving jobs. No inferred “done” state. `/new` starts without a handoff note.

## 5. Workspace and MCP

- Discover applicable `AGENTS.md` / `CLAUDE.md` and `.agents/skills` / `.claude/skills` along the project ancestry. Load project instructions once and list skill names, descriptions and paths. Read skill bodies on demand. Keep unrelated projects out of the prefix.
- Discover Claude-compatible `.mcp.json` from the working directory to the repository or home boundary. Honor per-server `timeout_secs` and applicable `.codex/config.toml` timeout hints. Never expose Backplane’s tools in a sibling project.
- Keep only a compact server/tool index in the initial context. `await mcp.describe(server)` supplies concise signatures **and** `initialize.result.instructions` before use. Keep KiCad’s co-editing, `person` and `kicad_notes` rules intact. Discovering a server must not rewrite top-level tool schemas.
- **Stdio:** persistent child per server, newline-delimited JSON-RPC on stdout, stderr captured separately. **Streamable HTTP:** handle JSON and `text/event-stream` replies, including `event: message`, and preserve `Mcp-Session-Id` when provided.
- Default tool deadline 900 s, configurable per server. Report progress, cancel cleanly on interrupt or timeout and keep the next call usable. Return parsed JSON/text to JS. Attach image blocks natively to the model and emit image events for the terminal, never base64 text in ordinary output.
- Integration fixtures: `bp-kicad` stateful calls and `viewer_render`, `solidcraft` screenshot and stderr noise, `pcbparts` HTTP/SSE and pagination. Test discovery, cancellation, instructions and images without requiring the live project for ordinary tests.

## 6. Terminal behavior and renderer acceptance

[Claude Code’s renderer investigation](FINDINGS.md#claude-codes-renderer-what-to-yoink) is the reference for behavior, not a mandate to copy its framework. Default to a fullscreen transcript and anchored composer for interactive chat. Keep native scrollback for one-shot output. The following is the **target** client contract.

### 6.0 Built around Astra, not copied from Claude Code

Astra works in long silent stretches where the model, not the tools, is the wait ([measurements](FINDINGS.md#astras-working-rhythm)). The unit of activity display is therefore a **stretch**: everything between two assistant messages.

- **Live:** one heading (a pulsing sun and a clock kept for the whole turn), then a storyline of rail, verb and target. Related steps fold into one row, older rows roll up into `earlier`, and the last row names the current step with up to three lines of live output. Between steps the sun and clock keep going without a placeholder row or phase label. Searches show their pattern and commands show the part that matters, without `cd` preambles or `| tail`.
- **Settled:** a quiet one-line receipt, by name and in order of consequence: files edited with `+N −M`, how commands ended (still-failing ones first), then what was looked at. Only checks (tests, builds, lints) earn a `✓`. A search with no matches is not a failure.
- **Unfolded** (click, or Ctrl+O): every step in the same columns, with full commands.
- **The model's words come first.** `●` marks only prose: gray for commentary, yolk for the final answer.
- **The page holds still.** Rows freed when a stretch folds are held as blanks for the next prose to fill, and a scrolled reader keeps their place. The footer offers a jump back to the bottom; no scrollbar is drawn over the transcript.
- After repeated failures the sun turns red for the user; nothing is sent to the model.
- **Bottom bar:** show measured context use on the left (click for `/stats`) when no notice, scroll hint or background work takes priority. Keep model and effort on the right, e.g. `6.3 Astra high`.

**Never shown: diffs.** Not inline, not on Ctrl+O. Read them in an editor. Also not shown by default: thinking blocks, turn receipts with stats and cache figures. Kept from Claude Code: the anchored composer, the visible queue, image paste and preview, smooth scrolling, sentence-chunked streaming and Markdown. Labels and thresholds live in one module so they can be tuned after real use. Where this section conflicts with §6.1–6.3 below, this section wins.

### 6.1 Activity is a view of events

The engine emits tool announcements, input deltas, activity starts/finishes, code results, images, job completions, checklist updates, summary and text deltas, usage, steering acknowledgements, handoffs, errors and turn completion. Preserve IDs, parent relationships, sequence, category, target, timing, result and cancellation so a client can group activity without losing evidence. Capture replay fixtures independently of terminal rendering.

```text
Engine events ──┬──► durable history and operation details
                └──► activity groups ──┬──► live row → settled receipt
                                       └──► expanded details on demand
```

- **Active:** one evolving row for related work, e.g. `Reading 3 files…` with the latest path. Show generated bytes while large arguments are still streaming. Don’t claim execution before dispatch.
- **Settled:** replace the active row in place. Use past tense and meaningful units: match counts, file deltas, test results, shell duration, child task or MCP action. Keep errors prominent: `2 read, 1 failed` beats a green check on a failed group.
- **Expanded (`Ctrl+O`):** inspect individual operations, exact arguments or JS, timing, output previews and full-log paths. Direct and nested operations share a timeline. Expansion must not issue a provider request.

### 6.2 Frame scheduling and stable layout

- A dedicated input reader feeds one UI state owner and one terminal writer. Echo input and cursor movement immediately, even under a large stream. Coalesce stream bursts; schedule status updates separately. No fixed frame wait for a key, periodic idle paint or Markdown work on the input path.
- Cache settled blocks by width and settings. Diff visible cells, not the entire conversation. Bracket batched ANSI writes with `ESC[?2026h` / `ESC[?2026l` where supported. Prototype with Ratatui/Crossterm before considering a custom renderer. Measure layout work as well as emitted bytes.
- Keep composer, status and reader position stable through grouping, completion, expansion, scroll-up and multiline input. Reserve space through transitions: no blank frame between “Reading” and “Read.” Preserve selection, copy and links. Virtualize fullscreen history and retain a scroll anchor.
- Incrementally wrap paragraphs, hold ambiguous Markdown, grow tables by completed rows, and cache finished code blocks. Flush the tail on completion or interruption. Handle resize, wide characters, grapheme clusters, combining marks and emoji without cursor drift.

### 6.3 Feedback over time

These are prototype timings, not measurements of `chicken` or fixed delays in the engine.

| When | Presentation |
|---|---|
| On submit | Commit the user message locally and start feedback before network acknowledgement. |
| While active | Isolate a ~50 ms animation tick. Try a breathing glyph and a slower travelling highlight with pauses. Respect reduced motion. |
| Short operations | Group bursts. Experiment with skipping active labels for operations under 80 ms. Never delay execution, input, errors or durable events. |
| 1–3 s | Add elapsed time, generated tokens and the current target. Update elapsed seconds independently of motion. |
| Longer waits | Show meaningful progress, background controls and actual job state. Keep a heartbeat between calls. Consider a warmer accent after 10 s. |
| Completion | Stop motion, quiet successful rows, retain actionable errors and show a receipt such as `Done in 14s · 3 reads · 2 edits (+84/−12)`. Distinguish failed and interrupted turns. |

Stream provider reasoning **summaries** in dim text when available, commentary normally and final answers as stable Markdown. Do not fabricate commentary to fill silence. Render pasted or dropped images immediately and show model-viewed images next to their activity, using Kitty graphics or iTerm2 OSC 1337 where supported, otherwise a dimension/path badge. Save attachments in the session directory.

Open each transcript with a small pixel chicken, model, effort and working directory. Let the header scroll away. Keep the composer free of shortcut strips, IDs and token or cache metrics; diagnostics belong behind `/stats`. Print `chicken resume <id>` on exit. `chicken resume` alone searches recent threads in the current directory.

### 6.4 Steering, queueing and cancellation

- **Ctrl+G:** edit the draft in Vim without pausing the current turn. Return saved text to the composer, never submit it automatically. **Ctrl+D** or **Ctrl+C twice** exits.
- **Enter while running:** queue text, images and voice notes alike, with one readable `↳` line per message. Up restores editable drafts with the original attachment chips. Coalesce multiple steers in order at the next tool boundary before the next model call. A final answer racing a pending steer must continue with it exactly once. Acknowledge actual injection separately from queueing.
- **Alt+Enter while running:** keep a separate follow-up for the next turn. Never merge it into the current task. Preserve undelivered input if interrupted.
- **Esc:** cancel the active stream, foreground process, synchronous JS loop and pending foreground operations. Preserve partial text, available summaries and completed tool results. Prevent queued mutations from starting. A new turn must not inherit cancellation. Leave detached jobs and children alone; double Esc or `/kill` explicitly targets background work.
- Planned commands: `/login`, `/model`, `/effort`, `/fast`, `/thinking` (`auto`, `detailed`, `off`), `/handoff`, `/new`, `/resume`, `/mcp` (status/reload), `/stats`, `/kill`. Keep engine behavior independent of keybindings.

## 7. Verification and build order

1. **Transport and session integrity.** Exercise browser and SSH sign-in, concurrent refresh, stream parsing, replay, prefix stability, cache alerts and reconnect after a completed mutation. Keep a separate opt-in live Astra probe for first-input size, summary streaming and warm-cache reuse.
2. **Engine and hybrid tools.** Script independent reads followed by a mutation, duplicate/final-only call events, stale multi-file patches, clipped results, JS persistence, nonzero exits, long jobs and handoff. Test interruption during streaming, shell, JS and queued work, followed immediately by a successful turn. Bound test runtimes so a hang is a failure, not a stuck suite.
3. **MCP and project boundaries.** Verify both transports and the fixtures in §5. Test that discovery in another repo returns no project-specific tools. Confirm project instructions and the compact catalog survive replay without duplication.
4. **Terminal, after backend stabilization.** Replay delayed first text, 20 quick reads, long paragraphs, tables/code, slow shell, continuous typing, huge scrollback and interrupt/resubmit. Include a failed nested call and a steer racing completion. Capture PTY bytes and timing; compare at fixed terminal size and simulated provider speed. Repeat visually over SSH and tmux. Initial local targets: **<30 ms submit acknowledgement, <3 ms median and <8 ms p95 key-to-output**. Sub-ms median is a stretch goal, not a measured result. Require zero dropped keys, spurious viewport jumps, full redraws on normal input, unrelated Markdown reparses and periodic idle paints.
5. **ACP/T3.** Reuse the same engine, ordered events, queue rules and transcript; do not add a second orchestration loop.

### 7.1 Local evaluation

Use `~/.chicken/telemetry.sqlite` for local per-turn diagnostics. Capture context, cached/uncached input, reasoning/output tokens, wall time, calls, errors, duplicate reads and user interruption. For comparisons, also measure time to first useful action, repeated checks, empty polls, steer delivery, corrections and the actual outcomes in §1.1. Keep raw prompts and credentials out of metric labels.

Compare similar tasks at fixed model, effort and tool profile. Report context buckets `0–50k`, `50–100k`, `100–150k`, `150–200k`, `200–272k`. Separate measured regressions from hypotheses. A high cache hit rate, fewer calls or more reasoning tokens cannot substitute for completing the requested work.
