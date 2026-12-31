# chicken

All harnesses (except claude code) put your models (chickens) in a room with cows, pandas, zebras, goats and 87 other distractions, where half the room is dark, half the room is yellow, and the only window is on the floor. When the chicken tries to move its right leg, it is abruptly stopped, held in the air for minutes, and forced to hop around on one leg for the rest of the day. 

> claude code is the best llm harness of all time, not even close. everything else pales in comparision
> *minus the telemetry and spyware, and how much the harness nags the model

This is my attempt at fixing it. We treat your models like free range chickens on a mountain, who have access to grass, fresh air, sunlight, and have zero restrictions on what they can do. The purest chicken-raising experience possible. 

`chicken` is aimed entirely to solve all the terrible things about GPT 6.3 Astra. OpenAI thankfully allows you to use their model outside of codex, and we can finetune this harness specifically for that model's behaviors. If you read codex's system prompts and instructions for 6.3 Astra, you'll see how OpenAI tried to work around the model's laziness, poor discipline, and uncommunicative behavior purely by adding thousands of lines of system prompts telling the model to not do so. 

**Backend first.** The fullscreen terminal client is an early prototype. [Harness design](docs/design.md) pairs the audit findings with the decisions they informed and the tests we use to check them.

[Performance audit](docs/performance.md) · `uv run scripts/perf.py` benchmarks startup, shutdown, terminal input, streaming, audio, tools and local WebSockets without inference.

## try it

From a trusted project, run `cargo run -p chicken-cli -- --no-mcp` in this workspace. Use `--demo` for an offline scripted turn, `status` to check ChatGPT credentials, or `login` to sign in. Pass a quoted prompt for one-shot output instead of fullscreen chat.

To preview the live UI, run `cargo run -p chicken-cli -- --demo` and submit any message: a scripted model fixes a small real project in `/tmp`, failing test and all. Progress messages stay in the conversation. The pulsing sun carries liveness while text carries concrete work: edited files with live `+`/`−` line counts (`✷ Editing demo.rs +6 −2` → `✦ Edited demo.rs +6 −2`) and the current or most recent command as it streams underneath (`⎿ cargo test`). The final answer gets a single summary above it (`Edited 2 files +3 −2, read 5 files, ran 1 search, ran 6 shell commands · 3 failed`). Press Ctrl+O to see individual steps (including live in-flight calls) instead. Set `CHICKEN_REDUCED_MOTION=1` for a steady indicator without fades.

Questions replace the composer while you answer. Descriptions wrap under their column or stack below the option on narrow screens. Use ↑↓ to move between options, or PgUp/PgDn or the mouse wheel to read a card taller than the screen.

The lower left shows context usage once it reaches 75%, unless a notice or background task takes its place. Click it or type `/stats` for token counts and cache details. The model and effort appear at the lower right (`6.3 Astra high`).

Press Enter during a turn to queue a note, or ↑ to pull unsent notes back for editing. Chicken finishes the current response and tools, then sends all pending notes together, including images and voice notes. Only Alt+Enter queues a separate turn (`next turn ·`). Type `!` as the first character when idle to enter shell mode (Backspace or Esc exits); commands run locally in your shell and their output is added to conversation history for the model. Esc stops foreground work. PgUp/PgDn scroll the transcript; Alt+↓ returns to the latest message. Ctrl+G opens your draft in Vim; `:wq` returns it to the composer without submitting and `:q!` discards unsaved changes. Ctrl+S stashes/cycles drafts, Ctrl+T focuses the subagent dock, Ctrl+V pastes clipboard images, and Shift+Tab / Shift+↑↓ cycles effort. Ctrl+R (or `/voice`) records a voice note: Ctrl+R or Enter attaches it as an `[Audio #N 0:12]` chip, Esc discards it, and Ctrl+O on the chip plays it back. Slash commands include `/model`, `/fast`, `/yolo`, `/compact`, `/new`, `/resume`, `/btw`, `/loop`, `/agents`, `/stats`, `/usage`, `/copy`, `/theme`, `/kill`, and `/quit`. Press Ctrl+D twice, Ctrl+C twice, or `/quit` to exit.

`chicken resume` searches this directory’s conversations by title or opening prompt. Use `chicken resume --last` for the most recently updated thread, or paste the `chicken resume <id>` command printed on exit. Resume restores full scrollback across compactions, re-attaches non-closed subagents as live idle actors, and preserves the persistent `runs.sqlite` shell history; live shell processes and JavaScript variables are not restored. The screen shows the conversation and tool receipts without raw job notifications. A divider marks a compaction; press Ctrl+O to see the previous transcript path.

Thread files live under `~/.chicken/sessions/<id>/` (or `$CHICKEN_HOME/sessions/<id>/`); `events.jsonl` is the structured history and `transcript.md` is a readable copy with long tool payloads clipped.

### Claude and Gemini

`/model` also lists Claude and Gemini models once their own CLIs are set up. These run as complete agents over [ACP](https://agentclientprotocol.com): they use their own tools and permissions, and Chicken draws what they do. `/stats`, `/usage`, `/loop`, `/btw` and `/compact` work the same everywhere.

- **Claude:** install [Claude Code](https://code.claude.com) and run `claude auth login`, then `chicken login --claude` to install the adapter (needs Node 22 or newer). Chicken starts your own `claude` and never handles its credentials. Claude's permission mode applies until you turn on `/yolo`.
- **Gemini:** install the Antigravity CLI, then `chicken login --antigravity`. Gemini always runs without permission prompts. Its cache doesn't cover `/btw`, so in a thread over 50k tokens `/btw` sends only the recent conversation.

Mermaid code blocks are drawn as text diagrams, also while they stream.

## what did we get rid of?

- Full network access by default. The local credential fence (macOS Seatbelt / Linux `bwrap`) makes `~/.ssh` read-only for shell commands so Git and SSH work with existing hosts and keys. **Any shell command can read private keys.** Verify new hosts outside Chicken first. Native file tools still block `~/.ssh`. The fence also blocks cloud credentials, keychains, browser profiles, and Chicken auth/trust. Use `--yolo` or `/yolo` to disable it.
- Facts, not instructions: the model is told its environment, project instructions (`AGENTS.md`/`CLAUDE.md`) and tool docs, never workflow checklists. For the main thread, one short voice note (`COMPANY`) tells it the user is reading along and keeps replies concise in a terminal. No built-in web search, plugins, skills or bundled MCP servers. Project-configured MCP tools load on demand.
- No mandatory Code Mode. The default tools are `read`, `bash`, `edit`, `agent`, `message`, `ask`, `loop` (plus `mcp` when configured) and persistent JavaScript `code` for bulk work and querying persistent shell run history (`runs`, `output`, `diff`, `snapshot`).
- No adaptive reasoning. You choose the effort; `high` is the default.
- [Automatic compaction](docs/design.md#context-and-handoff) prepares a summary in the background. Chicken carries the original request and recent messages forward, with links to the full text on disk. No built-in memory. Pick any model in the account's catalog with `/model`; context limits follow the model. Diagnostics stay local.

## claude code did a lot of things right

Three reads look like one line that changes from “Reading 3 files…” to “Read 3 files.” The reads actually start while the model is still generating. You can type through the whole thing without the prompt jumping around.

That’s [what we want to borrow](docs/design.md#terminal-and-steering): a scrollable fullscreen transcript, stable Markdown, grouped activity you can expand, and a composer that stays responsive. A steer should reach the current task, a follow-up should wait, and stopping the foreground shouldn’t kill detached work.
