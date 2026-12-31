# Harness design

Chicken aims to make a coherent change cheap, make failures obvious and let
the user interrupt at any point. This is the engineering contract and its
rationale. For current commands and shortcuts, see the [README](../README.md).

## Who owns what

| Component | Responsibility |
|---|---|
| [chicken-core](../crates/chicken-core/src/) | The engine owns the turn, history, steering and cancellation. The broker executes both direct tools and operations inside JavaScript. |
| [chicken-mcp](../crates/chicken-mcp/src/lib.rs) | Project-scoped discovery, persistent connections and tool results. |
| [chicken-view](../crates/chicken-view/src/lib.rs) | Turns ordered engine events into transcript blocks, activity, jobs, agents and editable drafts. No terminal drawing. |
| [chicken-cli](../crates/chicken-cli/src/main.rs) | Fullscreen chat and one-shot output on macOS and Linux, including SSH. |

Clients send input and consume events. A future ACP/T3 adapter should reuse
the engine rather than parse terminal output or run a second agent loop.

## What the model sees

**Facts, not workflow instructions.** Include the environment, applicable
`AGENTS.md` and `CLAUDE.md` files, the user's optional `~/.chicken/system.md`,
tool definitions and outcomes. The main conversation also includes a short
manner/voice note (`COMPANY`) so Astra knows the user is reading along and
keeps terminal replies concise. No forced checklist, timed commentary,
automatic delegation or advice after repeated failures. Show problems to the user.

Count the whole first input, including tools. On the same backend, median
first inputs were 15,412 tokens in Codex and 2,147 in Pi. One project alone
had 39 MCP tools with about 98 KB of schemas. Discover `.mcp.json` only up
to the repo or home boundary. Start with a compact index, then load signatures
and server instructions on demand. Keep stdio diagnostics off the JSON-RPC
channel; support HTTP JSON and SSE replies, session IDs, cancellation and
native image results.

Pin the user's effort from the first request. Astra defaults to `high`;
priority and reasoning summaries are independent. The audited backend
rejected `ultra` and `persistent` as effort values despite their catalog
entries. Codex implemented them through delegation and extra instructions.

**Trusted workspaces only.** Chicken asks for trust before loading project
instructions or starting project MCP servers. Shell commands retain device,
socket and network access. The default credential fence (macOS Seatbelt or
Linux `bwrap`) blocks sensitive paths but gives all shell commands read-only
access to `~/.ssh`, including private keys, for Git and SSH.

## Execution and verification

In 329 Codex editing turns, work between edits took **39.1 of 78.6 hours**
and 2.08B of 3.28B cumulative input tokens. That includes useful investigation.
In a separate sample of 557 multi-file T3 runs on `tens`, two groups stood out:

| Sequence | Runs | Median calls | Median duration | Compacted mid-run |
|---|---:|---:|---:|---:|
| Changed ≥3 files before checking, no checks between edits | 176 | 28 | 7.1 min | 1 |
| Changed ≤2 files before checking, ≥2 intervening checks | 119 | 86 | 19.8 min | 22 |

The remaining 262 runs were mixed. Harder tasks and failures can cause more
checks. This supports making batching easy, not suppressing verification.

- **Dispatch complete calls early.** Announce a call on `response.output_item.added`.
  Use deltas for display only. Validate and dispatch on `response.output_item.done`,
  without waiting for `response.completed`. Reconcile final-only calls by ID.
  Adjacent reads can overlap, as can adjacent agent calls. Other calls are
  barriers: `read A → read B → edit → read C` must let C see the edit.
  Commit results in call order.
- **Make edits auditable.** [Patches](../crates/chicken-core/src/patch.rs)
  validate the whole batch against current files. A stale hunk must identify
  the conflict and leave every file unchanged. Report per-file changes and
  whether whitespace-tolerant matching was used.
- **Keep direct tools and persistent [QuickJS](../crates/chicken-core/src/repl.rs).**
  A one-line command shouldn't require a wrapper. A bulk program shouldn't
  hide individual failures. Record each operation's ID, parent, target,
  timing and outcome. Agents can fork committed history or start fresh;
  neither a fork nor a shared prefix guarantees a cache hit.
- **Push job completion.** Of 2,832 sampled Codex `write_stdin` calls, 2,822
  sent no input. `timeout_ms` is a foreground wait (default 10 s), not a kill
  deadline. Return a job ID, keep the full log and notify once on exit.
  Distinguish running, nonzero exit, signal and cancellation. JS `bash()`
  throws on nonzero exit unless `nothrow: true`.

See [profile.rs](../crates/chicken-core/src/profile.rs) for the actual tool
schemas, concurrency groups and output budgets.

## Transport and replay

- [Sign-in](../crates/chicken-core/src/auth.rs): browser PKCE or device flow
  over SSH. Store `auth.json` with mode `0600`. Lock and re-read before
  refreshing rotating credentials. Keep secrets out of history and diagnostics.
- [Responses](../crates/chicken-core/src/wire.rs): prefer WebSocket, with
  streaming HTTP fallback. Use `previous_response_id` only on the issuing
  connection with an unchanged prefix. Keep the developer item first in
  `input`, tool order and cache key stable, and changing facts after history.
- On reconnect, replay committed items including encrypted reasoning,
  assistant phases, call IDs, status and outputs. Never repeat a completed
  mutation or treat cancellation as a reason to retry. Distinguish expected
  cache resets from unexpected drops.

## Context and handoff

Across 175 Codex compactions, the median trigger was 244.8k input tokens.
The 91 Astra cases took a median **94 seconds**. A [live probe](../crates/chicken-core/examples/compact_probe.rs)
on 2026-12-29 found that the ChatGPT backend accepted a `compaction_trigger`
on the normal Responses stream and replay of the opaque result followed by
new messages. The standalone `/compact` endpoint returned 404.

Chicken estimates the next input before sending. With automatic compaction
enabled (the default), [the engine](../crates/chicken-core/src/engine/compact.rs)
uses these Astra thresholds (defined in [profile.rs](../crates/chicken-core/src/profile.rs)):

| Estimated input | Action |
|---|---|
| 240k | Start a background summary on a separate client; swap immediately on the next request once a summary is ready. Refresh a ready summary after 15k more tokens. |
| 245k while idle | Swap if ready, without waiting. |
| 260k before a request | Force-swap, waiting if necessary. Retry a missing or failed summary in the foreground. Limit swaps to three per turn. |
| 272k ceiling | If the next request would exceed the limit, stop with `ContextFull` unless the user authorizes going past it (`/compact`, `c` continue at 2× cost, or `/new`). |

Thresholds scale with the model window. At the ceiling the user can compact,
continue past the limit at 2× cost (without injecting a synthetic user
message), or start `/new`. These choices also apply when automatic compaction
is off.

Compaction opens a new session with base project context and [continuation facts](../crates/chicken-core/src/handoff.rs):
the original request, recent user messages and steers, live jobs/agents/loops,
Git status, persistent `runs.sqlite` run range, `/yolo` state, and links to
`conversation.md` and `transcript.md`. Keep the user's words verbatim within
the budget and point to the full text when clipped.

- **Compaction:** insert the opaque item before the facts, then replay the
  post-snapshot history except reasoning items. Keep live JS state.
- **Resume:** restore committed history from `events.jsonl`, full scrollback
  across compaction segments, persistent `runs.sqlite` run history, and
  non-closed subagents as live idle actors; do not restore live shell jobs or
  JavaScript variables, and never rerun tools.

## Terminal and steering

Astra's median stretch between assistant messages was **8 tool calls**
(p90 17, max 172). The median gap from a result to the next call was 5.2 s,
versus 0.3 s executing a tool. The display needs to stay informative even
when no command is running.

In a scripted Claude Code 2.1.358 fullscreen PTY probe, submission appeared
at 29 ms, before the server saw the request at 50 ms. All three reads
returned original files even though the server changed each before sending
the next call. The reads really overlapped generation.

- Group related steps into one [stretch](../crates/chicken-view/src/stretch.rs).
  Keep the sun pulsing through the turn (showing wait seconds only when the
  model stalls, and `Worked for ...` when done). Fold activity into a receipt
  when prose arrives: edits, command outcomes, exploration, and failure counts.
  Keep failures visible. Expand from recorded events, without diffs or a model call.
- Echo input immediately. Coalesce stream updates independently of animation.
  Cache settled Markdown by width, diff visible cells and preserve the
  reader's position through folding, expansion and resize. Respect reduced motion.
- Deliver queued steers in order before the next request, exactly once even
  if a final answer races them. Keep follow-ups for the next turn. Esc stops
  foreground work and queued mutations, preserving partial results, undelivered
  input and detached work. The next turn must start uncancelled.

## Acceptance checks

Use [scripted engine tests](../crates/chicken-core/tests/engine.rs) and
[view replays](../crates/chicken-view/tests/session.rs) before live probes.

| Exercise | Check |
|---|---|
| Rewrite plus deletion, then a mid-turn question | Score all three outcomes separately. Check the actual path for forbidden fallbacks. |
| Green suite but slower benchmark, or accepted command with unchanged UI | Report the observed outcome against the requested baseline. |
| Duplicate call, disconnect after edit, stale batch, failed nested operation | No duplicate side effects, partial patch or hidden failure. |
| Slow shell, JS loop, cancellation and immediate resubmit | No polling loop, lost steer, stray mutation or inherited cancellation. |
| Compaction during tools, then handoff and resume | Recover exact constraints, paired calls/results and previous transcripts. |
| MCP stdio noise, HTTP/SSE, image and timeout | Preserve server instructions, keep the next call usable and isolate sibling projects. |

Replay delayed text, 20 quick reads, tables, code, Unicode, scrolling and
typing under load. Local PTY targets: **<30 ms submit acknowledgement,
<3 ms median and <8 ms p95 key-to-output**. The Claude probe measured
2.31/3.86 ms over 36 keys, not Chicken performance or screen latency.
Check for dropped keys, viewport jumps, full redraws and idle paints.
Repeat over SSH and tmux.

Compare similar tasks at fixed model, effort and tool profile. Track
outcomes, corrections, first useful action, repeated checks, interruptions
and cache use by context size. Keep diagnostics local.

## Evidence

The audits covered overlapping Mac and `tens` workloads, mostly Oct–Dec
2026. They are observational, not randomized comparisons or billing totals.
Source: T3/Meeseeks “OpenAI agent harness redesign” in `../floof`
(`8c638801-ccdd-4a98-a688-2c2c2668aa20`) and Pi renderer probe
(`01a2c0a5-63ea-730c-8749-afa3c4973ba6`). For the Astra samples see
[reasoning.py](../scripts/analysis/reasoning.py) and
[silent_runs.py](../scripts/analysis/silent_runs.py).
