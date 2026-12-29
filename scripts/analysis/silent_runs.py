import json, glob, os, re, statistics, sys
from datetime import datetime
from collections import Counter

def ts(e):
    t = e.get("timestamp")
    return datetime.fromisoformat(t.replace("Z", "+00:00")).timestamp() if t else None

def text_of(content):
    if isinstance(content, list):
        return " ".join(c.get("text", "") for c in content if isinstance(c, dict))
    return str(content or "")

KINDS = [
    ("edit", r"apply_patch|\*\*\* Begin Patch|write_file|\.write\("),
    ("test/build", r"\b(cargo (test|build|check|run|clippy)|pytest|make\b|ninja|cmake|npm (test|run)|go test|tt-smi|ctest)"),
    ("git", r"\bgit (diff|status|log|show|add|commit|checkout|stash|rev-parse)"),
    ("search", r"\b(rg|grep|find|fd|glob)\b"),
    ("read", r"\b(sed -n|cat|head|tail|nl|less|wc|ls|read_file)\b"),
    ("python", r"\bpython3?\b"),
    ("wait/poll", r"write_stdin|sleep|wait_for|poll"),
]
def kind(inp):
    for k, pat in KINDS:
        if re.search(pat, inp):
            return k
    return "other"

def snippet(inp):
    m = re.search(r'cmd:\s*"((?:[^"\\]|\\.)*)"', inp) or re.search(r"cmd:\s*'((?:[^'\\]|\\.)*)'", inp)
    s = m.group(1) if m else inp
    s = s.replace("\\n", " ").replace("\n", " ")
    return re.sub(r"\s+", " ", s)[:70]

files = [f for d in ("~/.codex/sessions/2026", "~/.codex/archived_sessions") for f in glob.glob(os.path.expanduser(d) + "/**/*.jsonl", recursive=True)]
runs, run_secs, turns = [], [], []
kinds_in_long, kinds_all = Counter(), Counter()
model_gap, tool_time = [], []
comment_lens = []
examples = []
for f in files:
    if os.path.getmtime(f) < datetime(2026, 10, 1).timestamp():
        continue
    model = None
    cur = None  # current turn stats
    run = []    # current silent run: list of (ts, kind, snippet)
    last_out_ts = None
    pending = {}
    def close_run(final=False):
        global run
        if run:
            runs.append(len(run))
            run_secs.append(run[-1][0] - run[0][0])
            if len(run) >= 10:
                for r in run: kinds_in_long[r[1]] += 1
            if 25 <= len(run) <= 40 and len(examples) < 40:
                examples.append((f, list(run)))
        run = []
    try:
        lines = open(f, errors="replace").read().splitlines()
    except Exception:
        continue
    for line in lines:
        try:
            e = json.loads(line)
        except Exception:
            continue
        t, p = e.get("type"), e.get("payload") or {}
        if t == "turn_context":
            close_run()
            if cur and cur["model"] == "gpt-6.3-astra":
                turns.append(cur)
            model = p.get("model")
            cur = {"model": model, "tools": 0, "commentary": 0, "final": 0}
            continue
        if t != "response_item" or model != "gpt-6.3-astra" or cur is None:
            continue
        pt = p.get("type")
        if pt in ("custom_tool_call", "function_call"):
            inp = str(p.get("input") or p.get("arguments") or "")
            k = kind(inp)
            kinds_all[k] += 1
            cur["tools"] += 1
            now = ts(e)
            if last_out_ts and now: model_gap.append(now - last_out_ts)
            pending[p.get("call_id")] = now
            run.append((now or 0, k, snippet(inp)))
        elif pt in ("custom_tool_call_output", "function_call_output"):
            now = ts(e); start = pending.pop(p.get("call_id"), None)
            if start and now: tool_time.append(now - start)
            last_out_ts = now
        elif pt == "message" and p.get("role") == "assistant":
            close_run()
            ph = p.get("phase")
            txt = text_of(p.get("content"))
            if ph == "final_answer": cur["final"] += 1
            else:
                cur["commentary"] += 1; comment_lens.append(len(txt))
            run_secs and None
            last_out_ts = ts(e)
        elif pt == "message" and p.get("role") == "user":
            close_run()
    close_run()
    if cur and cur["model"] == "gpt-6.3-astra":
        turns.append(cur)

def pct(v, q): v = sorted(v); return v[min(len(v)-1, int(q*len(v)))] if v else 0
calls = sum(runs)
print(f"files={len(files)} astra_turns={len(turns)} tool_calls={calls} silent_runs={len(runs)}")
print(f"run length: median={pct(runs,.5)} p75={pct(runs,.75)} p90={pct(runs,.9)} p99={pct(runs,.99)} max={max(runs)}")
for n in (10, 20, 30, 50):
    share = sum(r for r in runs if r >= n) / calls
    print(f"  calls inside runs >= {n}: {100*share:.1f}%   runs >= {n}: {sum(1 for r in runs if r>=n)}")
long_secs = [s for r, s in zip(runs, run_secs) if r >= 20]
print(f"wall time of runs >=20 calls: median={pct(long_secs,.5)/60:.1f} min p90={pct(long_secs,.9)/60:.1f} min")
busy = [t for t in turns if t["tools"] >= 10]
print(f"turns with >=10 tool calls: {len(busy)}; zero commentary in those: {100*sum(1 for t in busy if t['commentary']==0)/max(len(busy),1):.1f}%")
print(f"tool calls per commentary message (busy turns): median={pct([t['tools']/max(t['commentary'],1) for t in busy],.5):.1f}")
print(f"commentary length chars: median={pct(comment_lens,.5)} p90={pct(comment_lens,.9)}")
print(f"time per step: model gap (output -> next call) median={pct(model_gap,.5):.1f}s p90={pct(model_gap,.9):.1f}s | tool time median={pct(tool_time,.5):.1f}s p90={pct(tool_time,.9):.1f}s")
print("call kinds (all):", ", ".join(f"{k} {100*v/sum(kinds_all.values()):.0f}%" for k, v in kinds_all.most_common()))
print("call kinds (runs>=10):", ", ".join(f"{k} {100*v/sum(kinds_in_long.values()):.0f}%" for k, v in kinds_in_long.most_common()))
# one example run
if examples:
    f, run = examples[len(examples)//2]
    print("\nEXAMPLE", os.path.basename(f))
    t0 = run[0][0]
    for t_, k, s in run:
        print(f"  +{t_-t0:6.0f}s {k:10} {s}")
