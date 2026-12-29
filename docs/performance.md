# Chicken performance audit

Run `uv run scripts/perf.py -n 150` from the workspace root (macOS or Linux).
This builds release binaries, uses disposable homes and projects, runs real local
commands, and requires neither model calls nor microphone permissions. Use
`--suite rust` for just the in-process work, `--suite pty` for launch and demo,
`--suite stream` for model text to terminal frame,
`--skip-demo` to omit the longer interactive phases, or `--suite pty --binary PATH`
to test another release binary. The callback workload requires local mic support
(default on macOS). The script reports nearest-rank p50/p95/p99/max; run more
samples for tail comparisons. At 150 samples, p99 is the second slowest observation.

For the **live** network path, separately run
`cargo run --release -p chicken-core --example warm_probe` when signed in.
This uses normal account credentials and contacts the service but sends no
inference request. It reports three cold attempts, readiness and a second warm
check (which can reconnect). Don't compute p99 from those three attempts or
interpret a failed attempt as connect latency.

## Local comparison

Apple M4 Pro, 48 GiB, macOS 27.2.1, rustc 1.101.0. Before: `a29c604` with
benchmark drivers only. After: `9dc8996` (including the new loop tool) plus this pass.
These are local samples, not a comparison with other harnesses. Tool runs
inherited an outer Chicken sandbox; they don't include the cost of launching
a new Seatbelt sandbox. The local network tests include both peers in the same
process. CPU and RSS figures for Rust workloads cover the whole isolated test
process, including fixtures; latency samples exclude setup unless noted.

### Terminal

120×40 PTY, `--demo --no-mcp`, warm OS caches. Startup is fork to first complete
synchronized frame, not just `--version`. Shutdown is Ctrl+D immediately after
that frame to process exit on an empty thread, not teardown of child jobs.
Fixed means `CHICKEN_THEME=dark`; reply means the terminal immediately answers
both theme probes; silent means no reply. No real auth, model catalog fetch,
MCP startup, remote terminal rendering or network time is included.

| Latency, ms | Before p50 | After p50 | Before p99 | After p99 |
|---|---:|---:|---:|---:|
| First frame, fixed | 7.33 | 7.07 | 8.55 | 8.23 |
| First frame, reply | 18.59 | 9.07 | 22.25 | 10.53 |
| First frame, silent | 111.14 | 103.94 | 127.97 | 149.52 |
| Exit, fixed | 1.47 | 1.44 | 1.65 | 1.71 |
| Exit, reply | 1.62 | 1.52 | 1.83 | 6.42 |
| Exit, silent | 11.22 | 4.11 | 18.67 | 8.42 |
| Key to frame, 100 `x`/backspace pairs | 0.221 | 0.137 | 1.492 | 0.488 |

Reply startup roughly halved. Not all tails improved: silent first frame and
reply exit p99 were worse in this run. The latter had at least two >6 ms samples with
p95 of 1.63 ms. Key measurements end at the next synchronized frame in an idle
UI, not when pixels hit the display.

CPU is user + system as a percentage of one core, only for the CLI process.
RSS is sampled at each phase end, not a peak. Phases run consecutively with
fixed theme; the prose window starts at the first visible word of the final
scripted answer (~30 words/s), after earlier tools have run. The fake mic animates
the real UI meter but synthesizes its audio only at stop. These short windows are
useful for scale, not small differences.

| Phase | CPU before → after | RSS MiB before → after | After frames / window |
|---|---:|---:|---:|
| Intro | 0.25% → 0.19% | 16.45 → 15.73 | 4 / 2 s |
| Idle | 0.00% → 0.00% | 16.45 → 15.73 | 0 / 3 s |
| Fake mic meter | 0.74% → 0.55% | 16.92 → 15.94 | 40 / 4 s |
| Scripted prose | 2.21% → 2.08% | 24.02 → 23.67 | 47 / 1.4 s |

### Follow-up: model text to terminal frame

Run `uv run scripts/perf.py --suite stream`. A test-only model timestamps
each `WireEvent::TextDelta` immediately before enqueueing it. The real engine,
view model and interactive renderer run in a release test binary. A 120×40
PTY reader timestamps the first completed synchronized frame containing each
unique word. This includes local scheduling, layout and terminal I/O. It does
**not** measure model inference, networking, wire decoding, physical display
refresh or the time until a word reaches full brightness.

Separate from the initial audit above: same machine, fixed dark theme,
before/after/after/before order, pooling two runs per build. Before includes
the initial optimizations but retains the old 220 ms phrase cadence. Whole-word
deltas end in a space. The first word of each message is measured separately.

| Delta to frame, ms | n per build | p50 before → after | p95 before → after | p99 before → after | Max after |
|---|---:|---:|---:|---:|---:|
| Whole word, 50 ms sleeps | 210 | 117.81 → 0.73 | 222.37 → 1.18 | 222.63 → 1.35 | 5.09 |
| Burst, 10 ms sleeps | 240 | 106.64 → 0.55 | 211.39 → 0.82 | 222.14 → 3.58 | 7.09 |

- First complete word (16 messages): **222.41 → 0.76 ms mean**, 2.40 ms
  worst after. These are message starts within a scripted turn, not 16 cold starts.
- Tokens with a leading space, e.g. `one`, ` two` (32 samples): **165.36 →
  52.82 ms mean** from arrival of `one`. The model's next delta supplies the
  space confirming that `one` is complete. From that boundary, latency was
  **113.84 → 1.21 ms mean** (10.88 ms worst after).
- A word immediately before `**unfinished` used to wait for the closing
  delimiter 400 ms later. In two examples it took 402.73 → 0.46 ms on average.
  A complete fenced code line stayed around 1.3 ms.
- Over the entire ~8.9 s stream, CPU was 2.40–2.49% → 2.03–2.41% of one
  core, RSS at end was ~16 MiB in both builds, and frame counts were
  385–388 → 370–387. These small ranges are not evidence of a CPU speedup.

The [chunker](../crates/chicken-view/src/chunker.rs) now releases a safe
prefix immediately, even before an unfinished bold span, inline code or link.
Word-only updates within 8 ms of a commit share a frame. Sentences and complete
lines can still commit earlier. Partial words and incomplete code rows wait for
more text or a flush, without polling. Held fragments don't request a redraw
on every token. The optional ink fade is now 120 ms instead of 420 ms;
`CHICKEN_REDUCED_MOTION=1` disables it.

### In-process work

| Latency, ms | Before p50 | After p50 | Before p99 | After p99 |
|---|---:|---:|---:|---:|
| Growing Rust fence layout | 12.046 | 0.162 | 24.394 | 0.244 |
| 10 ms audio callback | 0.0013 | 0.0011 | 0.0025 | 0.0022 |
| Local WS upgrade | 0.130 | 0.063 | 0.218 | 0.223 |
| Local WS ping | 0.057 | 0.024 | 0.092 | 0.095 |
| Local WS continuation with 1 MiB prefix | 0.384 | 0.040 | 0.607 | 0.110 |
| Read turn | 1.091 | 0.994 | 1.495 | 1.463 |
| QuickJS turn | 0.927 | 0.742 | 1.563 | 1.289 |
| Shell turn | 2.436 | 2.049 | 3.172 | 2.323 |
| Edit turn | 6.807 | 8.305 | 7.805 | 16.014 |

| Isolated workload | Peak RSS MiB, before → after | CPU ms, before → after |
|---|---:|---:|
| Rust fence | 65.36 → 19.80 | 3667 → 65 |
| Capture + stop | 133.08 → 67.06 | 131 → 94 |
| All WS phases | 12.72 → 10.66 | 142 → 39 |
| Read turns | 12.67 → 12.75 | 259 → 243 |
| QuickJS turns | 13.75 → 13.56 | 233 → 187 |
| Shell turns | 13.05 → 12.94 | 515 → 433 |
| Edit turns | 12.77 → 12.89 | 460 → 874 |

The 600 s audio stop took 42.96 → 14.75 ms. The slowest post-change Rust
layout was still 9.50 ms. The upgrade and ping paths didn't change; the
important network result here is avoiding redundant work on the warm request.

**Repeat check:** the first edit run looked much slower, so each tool was
rerun in alternating before/after/after/before order twice (800 more samples
per tool per build, pooled). The large edit slowdown didn't repeat, but edits
are not a win. A subsequent 200-edit run took 485 ms of CPU versus the
874 ms outlier above. Use the larger sample for tool latency, not the best batch.

| Turn, ms | p50 before → after | p99 before → after |
|---|---:|---:|
| Read | 1.115 → 0.980 | 1.546 → 1.414 |
| QuickJS | 0.855 → 0.718 | 2.303 → 2.165 |
| Shell | 2.173 → 2.027 | 2.600 → 2.358 |
| Edit | 6.975 → 7.061 | 8.060 → 8.194 |

### Workload definitions

- **Tool turns:** 200 per tool, from `run_turn` through the scripted final answer,
  including two scripted model passes, dispatch, local history and SQLite writes.
  Ten turns per engine. Tiny text file reads, one-line replacements, `21 * 2` in
  QuickJS, and `printf ok` in the configured shell. Outputs are checked. The edit
  path still uses durable file synchronization. Don't trade that away for a smaller number.
- **Wire:** 300 loopback TCP + WebSocket upgrades, idle ping/pong checks and
  warm request/response exchanges. A seeded continuation has 1,024 previous
  1 KiB items and one new item. The peer asserts only the new item was sent.
  This is client processing plus a local reply, **not** DNS, TLS, internet RTT,
  first-token latency or the entire engine turn.
- **Code:** one Rust fence growing to 300 lines, one full Markdown layout per
  appended line at width 116. Samples are different sizes, not repeated renders
  of a constant block. Includes first grammar use; excludes terminal I/O.
- **Audio:** 60,000 synthetic 10 ms buffers of stereo 48 kHz f32 through the real
  callback code, as fast as possible, then one queue drain + 24 kHz WAV write.
  No device startup, OS capture thread, network bridge or upload. The single
  600 s stop measurement is **not** a percentile.

## Changes and remaining costs

- Resume Syntect after complete lines and replace the old prefix. Limit the cache
  to 32 blocks and 256 KiB of source per rendering thread, not 256 KiB of RSS.
  Move fitting ASCII spans instead of copying graphemes. The entire Markdown
  message still gets laid out when it changes; first grammar use and very large
  single blocks remain worth measuring.
- Keep only the selected text while a selection is active, rather than cloning every terminal cell
  on every frame. Read macOS appearance in-process, stop theme polling on thread
  switch, and skip unnecessary drain waits after both terminal replies. A silent
  terminal still gets the 80 ms reply budget. Use `CHICKEN_THEME=dark` or `light`
  to skip probing. New live threads skip scanning all local session headers for
  prior usage; resumes still restore it. Demo timings don't measure this saving.
- Select the continuation **before** building JSON values. SSE fallback and
  fresh sockets still send full history. The engine also keeps a separate fork
  snapshot; the wire benchmark doesn't count that clone.
- Reuse the session's SQLite connection and prepared insert. Serialize each
  JSONL record into one buffer before writing it; don't defer writes across
  events. No changes to SQLite durability or file replacement rules.
- Reuse resampler scratch space, drain directly into WAV bytes and encode base64
  only on send. A ten-minute recording still queues ~27.5 MiB of raw PCM; the
  stop benchmark doesn't include later copies in sent history.
