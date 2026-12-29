# Why we’re building `chicken`

Across 329 Codex editing turns, roughly half the elapsed time went to reading, checking, waiting and other work between edits. Meanwhile, GPT-6.3 Astra sometimes finished a rewrite without doing the cleanup requested in the same sentence. We want fewer wasted steps **and** better coverage, without writing a longer system prompt.

**Make a coherent change cheap, make failure obvious, and let the user interrupt at any point.** That applies as much to the terminal as to the tools. If a command is still running, neither the model nor the human should have to ask.

This is the design rationale and regression list, not a claim that the features ship today. [SPEC.md](SPEC.md) describes the proposed implementation. Where the original blueprint and the later conversation disagree, this document follows the later decisions.

- [GPT-6.3 Astra: behaviors to curb](#gpt-63-astra-behaviors-to-curb)
- [Why the edit loop matters](#why-the-edit-loop-matters)
- [Harness failures to avoid](#harness-failures-to-avoid)
- [Astra’s working rhythm](#astras-working-rhythm)
- [Claude Code’s renderer: what to yoink](#claude-codes-renderer-what-to-yoink)
- [How we’ll know it worked](#how-well-know-it-worked)
- [Source notes](#source-notes)

## GPT-6.3 Astra: behaviors to curb

Astra was particularly good at focused investigations: find the NaN, explain the kernel hang, isolate the precision loss. The recurring failure was **owning a broad task all the way to the requested outcome**. Several omissions happened on turn one, before any compaction. A bigger context window alone won’t fix that.

| Behavior | What it looked like in the audits | What we want instead |
|---|---|---|
| Drop a deliverable | Rewrote the renderer but skipped the core cleanup. Optimized compilation but never answered whether identical kernels hit the cache. | Keep the original request and later corrections accessible verbatim. Evaluate completion against **each** requested outcome, including deletions and questions. |
| Substitute an easier task | Built a toy packer outside the repo instead of auditing hardware coverage. Explained generic code paths instead of inspecting real lowered graphs. | Inspect the requested artifacts. A representative example can establish a method; it doesn’t establish coverage. State what remains unexamined. |
| Invent a compatibility requirement | Preserved legacy hooks in a clean rewrite, kept `LINK` after the spec removed it, proposed a forbidden 1D fallback. | Respect the current spec and explicit negative constraints. Surface changed files and actual execution paths so a hidden fallback is easy to spot. |
| Equate a green check with the goal | Celebrated 105.5 TFLOPS despite the performance target. Reported both boards open based on a tool response rather than visible state. | Compare to the requested baseline on the real workload. Distinguish *command accepted*, *process exited*, *check passed*, and *outcome observed*. Say what wasn’t verified. |
| Stop at the first plausible handoff | Return a plan, a baseline, a routine decision for the user, or “I can do that next” while useful in-scope work remains. | Make the next action easy to take. A failed approach is not necessarily a blocker. If genuinely blocked, name the dependency, evidence and remaining work. |
| Treat an assumption as a rule | Carry a precaution or earlier refusal into an unrelated request, ask for confirmation already given, or switch workflows without asking. | Distinguish real constraints and provider errors from model guesses. Reassess on new evidence. Don’t reverse a technical conclusion merely because the user questions it. |
| Check every tiny edit | Reopen the file, run `git diff`, rerun the same passing suite, then edit the next file. | Return trustworthy edit receipts. Batch coupled changes. Run a check when the result could change the next decision. |
| Go silent or run forever | A 15-minute profile, repeated variants of the same experiment, helper layers nobody asked for, turns interrupted after more than an hour. | Show live work, elapsed time, changed results and failures. Make steering and cancellation reliable. Stop when the requested outcome is met, not when every adjacent idea has been explored. |

### What the numbers actually say

- On `tens`, follow-up corrections after prompts over 1,000 characters were **15/65 (23.1%)**, versus **5/56 (8.9%)** for 400–1,000 characters. These were keyword-based signals, **not** a measurement that Astra forgot 50% of requirements. The narrower omission detector didn’t show the same spike.
- In December’s `tens` editor sessions, 6.3 averaged **3.26 human messages/session** versus **2.10** for 6.2. Overall follow-up pushback was similar (28.1% vs 30.2%). More supervision is a useful signal; not every steer is a correction.
- Median reasoning tokens per turn fell from **715 to 379** at `medium` and **1,302 to 836** at `high` from 6.2 to 6.3. The sampled 6.3 defaults varied between `low` and `medium`. More reasoning isn’t itself success: the `persistent` sample had a **40% session abort rate**.
- The 6.3 Codex template dropped 6.2’s explicit pre-completion deliverable audit while retaining roughly 4.5 KB of general advice about scope, persistence, blockers, confirmation and handoffs. The prompt diff suggests behaviors to test. It doesn’t isolate what the weights, prompt or harness caused.

**Our experiment:** start with zero to a few lines of harness prose. Pin user-selected effort on the first request (`high` by default); never silently escalate based on prompt length. Put useful facts in tool results and make summaries visible. Test coverage with real multi-part tasks before adding even a short instruction. No mandatory checklist, automatic supervisor, injected memory ledger or timed narration.

## Why the edit loop matters

```text
Avoid:  read A → edit A → diff → test → read B → edit B → diff → test → …
Prefer: inspect related files → change them together → verify the actual outcome
                                         ↑                 │
                                         └── fix a failure ┘
```

Across **329 Codex editing turns**, non-edit steps between the first and last edit accounted for **39.1 of 78.6 hours** and **2.08B of 3.28B cumulative input tokens**. Reads and inspection took more of those tokens than tests. This includes legitimate investigation, not just waste. **81.4%** of edit streaks lasted one call. On `tens`, **91.1%** of 6.3 editing turns went from edit to test/Git and back at least once. Across hosts, **50.9%** of 6.3 edits included or immediately prompted a reread or Git check.

The underconfidence audit compared two groups from 557 T3 runs touching at least three files on `tens`. The other 262 runs were mixed or had a single intervening check.

| Observed sequence | Runs | Median calls | Median time | First check passed | Final check passed | Compacted mid-run |
|---|---:|---:|---:|---:|---:|---:|
| ≥3 files before checking, no checks between edits | 176 | 28 | 7.1 min | 61/81 | 65/81 | 1/176 |
| ≤2 files before checking, ≥2 intervening checks | 119 | 86 | 19.8 min | 66/114 | 89/114 | 22/119 |

Even restricting edits to 3–6 files, median time was **410 vs 1,008 seconds**. A separate small Codex sample showed **1.60M vs 3.96M** median total tokens. The strongest signal is fewer round trips, not better correctness. Tasks weren’t randomized, failures themselves cause more edits, and not every run had an observable check.

### What the other harnesses taught us

| `tens` T3 edit runs | Median time / tools | Mean mid-run checks | What to take away |
|---|---:|---:|---|
| Claude Code | 346 s / 25 | 5.45 | Often serial on the outside, but compound shell calls packed about 2.7 edit operations together. Preserve ordinary shell composition and a scratch directory. |
| Antigravity | 443 s / 36 | 9.53 | Parallel reads and edits worked. Repeated single-hunk changes and serial verification still dominated tool time. Parallelism alone isn’t batching a logical change. |
| Codex | 818 s / 73.5 | 21.70 | Every one of 25,530 tool-bearing steps in the separate rollout audit had one outer call. JS *could* parallelize work inside it, but rarely did. Don’t make wrapping a command the model’s first job. |

Codex instructions encouraged sequential edits and timed commentary in some versions; Antigravity explicitly encouraged batching. The tool designs reinforced those habits. **Make the efficient path easy rather than banning the others:**

- Support concurrent independent reads and one atomic multi-file, multi-hunk edit. Check for stale input, report conflicts precisely, and roll back the batch on mismatch. Return paths, deltas and cheap syntax warnings. Don’t make `git diff` the only way to learn whether a patch landed.
- Keep targeted repros, risky migration probes, user-requested tests and meaningful final verification. Don’t generate a test suite by reflex: **270/800** runs without an explicit test request still changed tests. Some were necessary. Measure whether checks caught anything or informed the next step.
- Don’t reward raw call count. One script can hide 100 mutations or swallow the first failure. Record the operations inside it.

## Harness failures to avoid

### 1. Spending the first turn explaining the harness

- **Keep the cold start small.** The same-backend comparison found median first inputs of **15,412 tokens in Codex vs 2,147 in Pi**. Autolith spent **51,224** on “hello.” Don’t ship browser, plugin, consumer-app, prose-style, planning, collaboration or interpreter manuals to every coding task. No built-in web search, MCP catalog, mandatory LSP/formatter or todo ritual.
- **Prefer an existing CLI and a discoverable skill.** Load applicable project instructions once. Index skills by name, path and purpose; read bodies on demand. Keep Pi’s small footer, explicit `/fast`, configurable prompt and straightforward background monitoring.
- **Defer integrations without losing their rules.** Backplane’s three MCP servers exposed 39 tools (~97.6 KB of schemas). Advertise names, then load compact signatures **and** server instructions, including KiCad’s co-editing rules. Scope discovery to the project. No unrelated servers, no repeated schema dumps, no prefix rewrite when a tool becomes useful.
- **Make real MCP workloads work.** Keep stdio processes and sockets warm, separate stderr from JSON-RPC, handle Streamable HTTP with JSON or SSE and session IDs, allow long cancellable calls (up to 900 s for routing). Pass images to vision and the terminal, never as a wall of base64.

### 2. Making the model fight the machine

- Codex’s sandbox hid `/dev/tenstorrent`; Antigravity blocked `/usr/local/bin/python3` 185 times on Linux and interfered with GPU access on macOS. Claude’s classifier rejected ordinary reads and tests. **Run in the actual user environment.** No local sandbox, approval system or Guardian sidecar. That means real host access and real consequences, not isolation. Preserve the cwd, environment and user’s existing work.
- Guardian consumed **405.6M input tokens**, of which **32.1M** were uncached (29.5% of all uncached Codex input in that audit). One sample recorded 1,015 allows and no denials; another found truncated user instructions in 56.5% of inspected reviews. Don’t spend a model call reconstructing intent from less information than the original request.
- Don’t confuse a provider rejection, rate limit, expired login, timeout, process crash or device error with a model decision. Report the cause and recovery state. Keep partial work. Never retry a hung hardware operation indefinitely or silently rerun a mutation after reconnect.

### 3. Forcing everything through Code Mode

**Use direct tools for observation, judgment for exceptions, and code for repetition.** [The hybrid profile](SPEC.md#4-hybrid-tools-and-shared-broker) exposes `read`, `bash`, `edit`, `todo` and `code`. The checklist is optional. Code-only remains an explicit comparison profile. Both paths use one Rust broker for execution, cancellation, logging and activity events.

| Prefer direct shell / raw patch | Prefer persistent JavaScript |
|---|---|
| A quick command, a literal diff containing backticks or `${…}`, an unfamiliar failure where the next move depends on what you see | Filter large logs, paginate MCP results, inventory 186 routes, transform the 179 regular cases and return the seven exceptions |
| Start each complete call while later calls stream | Keep intermediate data local, run independent I/O concurrently, return only relevant results |

- In the December Codex audit, **76.8%** of `exec` calls used `eval(load(…))` because stored functions didn’t survive normally. In the work-pattern audit **946/984** sampled helpers discarded exit status. Keep top-level bindings alive within a session, and say explicitly when resume or handoff starts a fresh JS scope.
- Avoid nested escaping, JS-only overhead on one-liners, and waiting for a long program to finish generating before anything runs. A partial program is **not** executable. Show generation progress, then show each nested action. Keep long loops interruptible.
- Preserve nonzero exits and partial failures even when a wrapper only prints stdout. Direct `bash` reports the exit; JS `bash()` throws on nonzero exits unless given `nothrow: true`. Validate a representative transformation before multiplying a bad assumption. Keep raw output available: a clever filter can remove the very line that explains a NaN.

### 4. Burning turns waiting, rereading or decoding truncated output

- **Push completion.** 2,822 of 2,832 Codex `write_stdin` calls sent no input. Polling was associated with ~384M cumulative input tokens. Give commands a short foreground window (~10 s), then return a job ID, not a fake failure. Notify once on completion, reap finished jobs, support real stdin, status, cancellation and explicit timeouts. Don’t replay a growing list of zombie processes each turn.
- **Return evidence.** Include exit status or running state, duration, stdout, stderr, preview bounds and a path to the full log. Keep a compact head and tail with room for errors. Let JS filter full results locally. Support byte ranges or structured paging so a one-line JSON spill doesn’t truncate again on read. Report an empty search as no matches, not a broken shell.
- **Avoid redundant reads without hiding changes.** On `tens`, 57.5% of Codex reads revisited a file; 37.7% had no intervening edit. One file was read 84 times. Distinguish genuinely overlapping, unchanged ranges from different slices, external edits and fresh contexts. If suggesting reuse, point to the prior result and allow a real reread.

### 5. Losing the task at a context boundary

Codex typically compacted around 244k tokens. The T3 audit measured a **92.5 s median pause**. The rollout summaries had no readable message; **127/128** non-review compactions on `tens` were followed by a reread within 15 calls. Within five calls, 72% checked Git and 66% inspected JS helpers. Claude’s readable summaries still took a median 72 s. Antigravity’s native checkpoints reset the cache even when T3 showed no compaction. OpenCode sometimes retried failed summaries in a loop.

What went missing: negative constraints, exact paths and commands, acceptance criteria, abandoned hypotheses, uncommitted changes, architectural decisions, errors and running jobs. In one case the task drifted from static analysis to a lengthy dynamic simulator.

- **No automatic compaction**, including the blueprint’s idle-time variant. Use the project’s **272k Astra ceiling** rather than assuming the larger advertised window has the same quota cost. Show usage, add a factual hint near 75%, leave room for handoff near 94%, and stop cleanly at the limit.
- **Explicit `/handoff` or `handoff(note)`** starts fresh with a freeform note, the prior readable transcript path, a Git status snapshot if available and any existing optional checklist. Keep append-only events, logs and attachments accessible. Recover exact words instead of guessing. Identify what changed since the note and which jobs or bindings actually survived. Project files are the durable memory.

### 6. Breaking cache, replay and login behind the scenes

The Codex mechanics audit separated backend compatibility from CLI conventions. Treat these as **versioned integration tests**, not permanent API guarantees.

- Support ChatGPT sign-in via browser PKCE and headless device flow over SSH. Lock refresh across terminals. Surface quota windows and authentication failures; keep priority tier separate from reasoning effort.
- Keep a stable session cache key, tool definitions and leading developer input if needed. The audited GPT-6.2+ path reported cache problems with top-level `instructions`. Put changing data after stable history. Autolith saw **95.77% cache reads and no detected busts in 33 requests**. Borrow that discipline, log offloading, revision-aware edits and append-only events; leave behind the eager Lisp/Datalog toolset and language policing.
- Test `store: false`, streaming, parallel calls, verbatim encrypted reasoning replay, exact completed call IDs/status, tool outputs and assistant phases. Preserve deferred-tool results if used. Distinguish commentary from a final answer. Pin effort on the request rather than upgrading it midstream.
- Treat WebSocket continuation IDs as connection-local. Rotate before expiry; fall back to full SSE replay without repeating completed side effects. Track unexpected drops in cached input separately from expiry or deliberate context changes. A high hit rate doesn’t make hundreds of needless turns free.

### 7. Multiplying work or losing user control

- **No automatic exploration agent for two files.** Of 180 linked children with reads, 161 read at least one parent file; 33.7% of child file entries overlapped. Offer a shared-prefix fork for related work or a fresh context for a focused independent review. Measure actual cache reuse. Don’t clone history, screenshots or a whole parent directory per child.
- **Keep the engine independent of the terminal.** Give children native lifecycle events and explicit ownership. Distinguish user input from agent messages. Make readable transcripts easy to reference across threads; this was how people actually switched reviewers. Keep ACP/T3 integration separate from the terminal.
- **Avoid invisible housekeeping.** T3 captured 5,310 checkpoints with no recorded rollback. Don’t make per-turn Git snapshots, lingering writer locks, bogus running states or a second orchestration service prerequisites for a shell command. Save recoverable history and release resources on disconnect.

## Astra’s working rhythm

Measured on 2026-12-29 from Codex rollouts (Oct–Dec): 2,863 Astra model calls with token usage on the Mac, and 20,457 Astra tool calls across 415 turns on `tens`. The scripts are `scripts/analysis/reasoning.py` and `silent_runs.py`; rerun them before trusting these numbers on a new model build.

**It barely reasons.** The median is about one second of thought at 10–20 tokens/s. Medium and high are nearly the same.

| Effort | Calls | No reasoning | Under 50 tokens | Median | p90 | p99 | Max |
|---|---:|---:|---:|---:|---:|---:|---:|
| high | 2,330 | 34.5% | 85.9% | 10 | 73 | 265 | 1,089 |
| medium | 533 | 43.3% | 85.7% | 8 | 70 | 235 | 483 |

Chicken’s first 15 calls at `high` had 61 reasoning tokens in total; 12 had none. Summaries are almost always empty.

**It works in long silent stretches, and the model, not the tools, is the wait.**

| Measure | Value |
|---|---|
| Tool calls between assistant messages | median 8, p90 17, p99 31, max 172 |
| Calls inside runs of ≥10 | 67% |
| Wall time of runs ≥20 calls | median 3.3 min |
| Model time per step (result → next call) | median 5.2 s, p90 16 s |
| Tool time per step | median 0.3 s, p90 4 s |
| Call mix | search 33%, git 18%, read 17%, other 13%, test/build 6%, job waits 5%, edits 4% |

Codex’s prompt forces a ~270-character update about every 9 calls. Chicken asks for nothing, so 30+ silent calls is normal.

**Design consequence.** Display a *stretch* (everything between two messages) as one live block: a strip with one glyph per step, the files touched, outcomes, and what the model is doing right now (`waiting`, `thinking`, `writing a command · 6s`, `running`). Don’t show one row per call, and don’t treat thinking as a phase worth a block. Repeated failures are surfaced to the user, not to the model.

### `ultra` and `persistent` are Codex modes, not reasoning levels (verified 2026-12-29)

- **In the catalog:** the model catalog lists `ultra` (described as "automatic task delegation") and `persistent` (described as "keep working on long-running tasks") as reasoning levels.
- **On the wire:** the API rejects both as `reasoning.effort` with `invalid_enum_value`. The accepted values are `none`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`.
- **In Codex logs on `tens`:**
  - `ultra` turns enable multi-agent delegation (`spawn_agent`, `wait_agent`).
  - `persistent` turns inject a long `<persistent_mode>` developer prompt ("be extremely persistent and ambitious…"), deadlines refreshed every 12 hours, and goal tools.
- **For chicken:** both are prompt and harness steering, so chicken filters them out.

### How Codex compacts (measured 2026-12-29)

From 175 compactions in the `tens` rollouts (91 on Astra) and the Codex 0.180 binary:

- **It is a server-side compaction request.** The `compacted` event records a `compaction_response_id`. The model writes an encrypted, opaque `compaction` item (~70–85 KB base64).
- **Timing and size.** Triggered at a median of 244.8k input tokens (p10 201k), with the input ~99% cached. Output is a median of 4,069 tokens. Wall time for Astra: median **94 s** (p10 69 s, p90 150 s), at about 45 tokens/s. All of that time is spent generating the summary.
- **What survives.** The replacement history is: the tool list, Codex's developer prompts re-sent, **the user's messages verbatim** (`retained_context.user_messages`: median 3 messages and 1.1k chars, max 49 and 25.6k), then the compaction item.
- **Feature flags.** The binary has `remote_compaction_v2`, `async_compaction` and `async_compaction_root_only`. There is also a fallback prompt: when compaction fails, the model is told to write `notes` and call `new_context`.
- **The public API** ([guide](https://developers.openai.com/api/docs/guides/compaction)) has three entry points:
  - automatic in-stream compaction via `context_management: [{"type":"compaction","compact_threshold":N}]`
  - an explicit `{"type":"compaction_trigger"}` input item
  - a stateless `POST /v1/responses/compact` that returns a new window to replay as-is, and rejects `configuration_update` items

**Verified live on our backend (2026-12-29, `examples/compact_probe.rs`, synthetic ~4k-token conversation):**
- `POST …/codex/responses/compact` returns **404**. Codex does not use the standalone endpoint.
- A normal streaming `POST …/codex/responses` with `{"type":"compaction_trigger"}` appended to `input` works. It streams `response.compaction.compacting`, then one output item `{"type":"compaction","id":"cmp_…","encrypted_content":"…"}`. Here that was 4,062 input tokens → 111 output tokens, in 4.9 s.
- Replaying `[developer, compaction item, new user message]` with **no** original messages works. The model answered three facts that existed only in the compacted part (a code word, the user's constraint, a bug found in a tool output) correctly, from 169 input tokens.
- Implication: new items after a compaction item are accepted, so "speculative compaction + verbatim tail" is viable on this backend.

## Claude Code’s renderer: what to yoink

**The trick is what stays still.** Three reads become one evolving line. The prompt stays under your fingers. A slow command gets more informative as it runs. A completed operation recedes; a failure stays visible. This is why a faster paint loop alone won’t reproduce the experience.

### What the probe actually measured

The linked Pi investigation ran **Claude Code v2.1.358** in a local pseudo-terminal (PTY) against scripted model streams. It injected 36 keystrokes during tool activity and captured terminal bytes. These are key-to-output measurements, not screen latency or `chicken` benchmarks.

| Probe | Classic / inline | Fullscreen |
|---|---:|---:|
| Median key → output | 1.90 ms | 2.31 ms |
| p95 key → output | 6.41 ms | 3.86 ms |
| Median output per key | 62 bytes | 56 bytes |
| Total output during the turn | 15.7 KB | 7.6 KB |

- **Submission:** in fullscreen, the message and spinner appeared at 29 ms, before the request reached the test server at 50 ms. First model text arrived around 1,050 ms.
- **Real execution overlap:** the server changed each file about 380 ms after finishing its read call, before sending the next call. Claude returned all three original versions. It had already read the files, not merely animated a spinner.
- **Stable streaming:** feeding one word every ~40 ms produced complete wrapped lines rather than a repaint per word. A table appeared formatted and grew by rows. That traded some first-text latency for readability.
- **Motion:** the captured glyph expanded and contracted, lingering near the extremes. A narrow highlight travelled right to left across the label, then rested. Counters, motion and incoming text changed independently. The changelog describes isolating a 50 ms animation loop, not redrawing the application every 50 ms.

The release used Bun, TypeScript, React and an Ink-derived UI with substantial custom rendering work. The executable’s ~340 MB includes the whole application. We can observe terminal behavior and read release notes; we don’t have their private renderer source. **Borrow the behavior, not the stack.**

### What the engine must expose before we build the frontend

```text
model stream  →  call announced  →  argument deltas  →  complete call
                      │                   │                   │
                      └──── live label ───┘              tool broker
                                                              │
direct calls and nested JS actions ────────────────────────────┤
                                                              ▼
                                               ordered lifecycle events
                                                 ├─ durable transcript
                                                 └─ grouped activity → terminal
```

- Announce on `response.output_item.added`. Extract useful targets and byte counts from deltas. Execute only complete, validated calls on `response.output_item.done`, without waiting for `response.completed`. Overlap independent reads. Respect dependencies and order conflicting mutations. A child agent or arbitrary JS program isn’t inherently read-only.
- Keep IDs, parent/group relationships, order, timing, progress, result, errors and cancellation for **each** operation. One program reading 20 files should be as inspectable as 20 direct reads. A complete event history and a quiet default view are compatible.
- **Render activity, not the event log.** Keep group identity across adjacent operations. No blank frame between active and settled. Expansion is a view of the same data, not another model call.

```text
Active                         Settled                 Expanded · Ctrl+O
Reading 3 files…               Read 3 files            src/lib.rs       4 ms
  └─ src/parser.rs                                     src/config.rs    2 ms
                                                       src/parser.rs    8 ms
```

Use the right summary: search query and matches, edits and diffstat, shell command and elapsed time, tests passed/failed/pending, agent task, MCP service and action. If one read failed, say **2 read, 1 failed** and keep the error actionable. Show pasted images immediately and model-viewed images inline, with a useful fallback on unsupported terminals.

### Rust renderer checklist

1. **Input wins.** A dedicated reader feeds one UI state owner and one terminal writer. Echo keys and move the cursor immediately. Coalesce stream bursts; schedule animation separately. Don’t gate keys on a 16 ms frame, Markdown parsing or a spinner tick. Sleep when idle.
2. **Preserve visual anchors.** Default to native inline scrollback like Pi and Claude classic. Commit settled blocks once. Diff only the active bottom region; reserve stable height through tool transitions. Growing the composer, expanding details or receiving text while scrolled up must not lose the reader’s place. Virtualize history if fullscreen comes later.
3. **Do less work, then emit fewer bytes.** Cache settled layout by width and settings. Invalidate only dirty regions. Batch changed cells inside synchronized updates (`ESC[?2026h` … `ESC[?2026l`) where supported. Ratatui’s buffer diff and Crossterm are candidates, not a commitment: a tiny ANSI diff can still hide an expensive full layout pass.
4. **Stream stable Markdown.** Buffer ambiguous syntax; commit wrapped lines, rows and finished blocks. Flush the tail on completion or interruption. Don’t repeatedly parse old code fences, flash raw table delimiters, or shift every column with each token. Test resize, wide characters, combining marks, emoji and cursor placement.
5. **Design the wait.** Acknowledge Enter locally. Start a quiet heartbeat, then add a target, elapsed time and token count; for long operations show actual progress and background controls. Keep progress alive between calls. Try suppressing sub-80 ms transient labels, never delaying execution or errors. Respect reduced motion. End with an explicit receipt such as `Done in 14s · 3 reads · 2 edits (+84/−12)` or a clear interrupted/failed state.
6. **Make intervention reliable.** Stream available reasoning summaries separately from commentary and final text. Show model, effort, tier, context and cache in a small footer. No raw JSON by default. No forced prose update every minute just to prove the process is alive.

| Mid-turn input | Contract |
|---|---|
| `Enter` | Show an editable queued steer. Coalesce in order at the next tool boundary, before the next model request. Preserve the original task unless explicitly changed. If a final answer races the steer, deliver it once, not zero or twice. |
| `Alt+Enter` | Keep a distinct follow-up queue for after the current turn. Don’t inject it mid-task. |
| `Esc` | Cancel the stream and foreground work, keep partial history and undelivered text recoverable, leave detached jobs and agents alone. A new turn must not inherit cancellation. Kill background work explicitly. |

Claude recorded 24 unconfirmed steer deliveries. T3’s `run.absorb-queued` failed in all 230 sampled attempts. A responsive input box isn’t enough if the correction never arrives.

## How we’ll know it worked

**Backend first.** Capture replayable events now. When frontend work resumes, drive a small Rust prototype with a scripted provider and compare PTY recordings at the same terminal width, font and simulated model speed. No live inference needed for renderer tests.

- **Replay:** delayed first token; 20 fast reads; a long paragraph; tables and code; a slow command; continuous typing under load; scrolling a huge transcript; interrupt followed immediately by a new submission. Include a failed nested call and a steer racing the final answer. Repeat over SSH and tmux as well as local terminals.
- **Initial local PTY targets, not results:** acknowledge submission in <30 ms, median key-to-output <3 ms, p95 <8 ms. No dropped keys, unnecessary viewport jumps, full-screen redraws on ordinary input, reparsing settled Markdown or periodic idle paints. Compare bytes per key and watch the replay slowed down. The spec’s sub-ms goal is a stretch target.
- **Astra regressions:** replay a rewrite with an explicit deletion, a changed spec forbidding a fallback, a multi-question request plus a steer, a green test below a performance target, and a failed job followed by handoff. Score each requested outcome against evidence, not the confidence of the final paragraph.
- **Local diagnostics only:** compare like tasks at fixed model and effort. Track first-input size, cache reads and misses, reasoning/output, time to first useful action, tool errors, repeated reads/checks, job polls, steer delivery, interruptions, corrections and completed outcomes. Bucket by context (0–50k, 50–100k, 100–150k, 150–200k, 200–272k) to find degradation rather than assume it. Keep diagnostics on the machine, out of the model prompt.

## Source notes

T3 / Meeseeks, **OpenAI agent harness redesign**, `8c638801-ccdd-4a98-a688-2c2c2668aa20` in `../floof`, and its `free-range-harness-blueprint.md`. The 13 linked `findings_*.md` reports are indexed here by filename suffix so the evidence can be traced without checking in private chat logs:

| Reports | Used for |
|---|---|
| `tens_codex_dec`, `codex_octnov_local`, `compaction_amnesia` | Astra cases, steering, workarounds, context loss |
| `tens_claude`, `local_t3`, `antigravity`, `opencode_pi` | Cross-harness behavior, delegation, reliability, interaction preferences |
| `token_waste_quant`, `codex_mechanics`, `autolith` | Token accounting, OAuth and replay, cache and runtime design |
| `workpattern_codex`, `workpattern_claude_agy`, `workpattern_rootcause` | Edit sequences, verification, batching cohorts |

Renderer evidence and Rust follow-up: Pi session `01a2c0a5-63ea-730c-8749-afa3c4973ba6` in `../floof`. See also the [Claude Code changelog](https://github.com/anthropics/claude-code/blob/main/CHANGELOG.md), [fullscreen docs](https://code.claude.com/docs/en/fullscreen), [interactive mode](https://code.claude.com/docs/en/interactive-mode) and [agent loop](https://code.claude.com/docs/en/agent-sdk/agent-loop).

The audits cover overlapping Mac and `ssh tens` workloads, mainly October–December 2026, including 5,394 T3 runs and roughly 32.3B cumulative input tokens across provider logs. These are historical observations, not independent experiments or a bill. T3 sometimes omitted exit codes, so some checks were inferred from output. Provider mixes, tasks and sample windows differ. Don’t add the waste estimates together or interpret a correlation as a model trait.
