import json, glob, os, statistics, sys
from collections import defaultdict
root = os.path.expanduser("~/.codex/sessions/2026")
rows = []  # (model, effort, out, reas, followed_by_tool)
for f in glob.glob(root + "/1[0-2]/*/*.jsonl") + glob.glob(os.path.expanduser("~/.codex/archived_sessions") + "/**/*.jsonl", recursive=True):
    model = effort = None
    last = None
    try:
        lines = open(f).read().splitlines()
    except Exception:
        continue
    for line in lines:
        try:
            e = json.loads(line)
        except Exception:
            continue
        t, p = e.get("type"), e.get("payload") or {}
        if t == "turn_context":
            model, effort = p.get("model"), p.get("effort")
        elif t == "event_msg" and p.get("type") == "token_count":
            u = (p.get("info") or {}).get("last_token_usage")
            if u and u.get("output_tokens") is not None:
                rows.append((model, effort, u["output_tokens"], u.get("reasoning_output_tokens") or 0))
by = defaultdict(list)
for m, ef, out, reas in rows:
    by[(m, ef)].append((out, reas))
print(f"{'model':22} {'effort':7} {'calls':>6} {'zero%':>6} {'<50%':>6} {'med':>5} {'p90':>6} {'reas/out':>8}")
for (m, ef), v in sorted(by.items(), key=lambda kv: -len(kv[1])):
    if len(v) < 50: continue
    reas = sorted(r for _, r in v)
    out = sum(o for o, _ in v)
    z = sum(1 for r in reas if r == 0) / len(reas)
    lt = sum(1 for r in reas if r < 50) / len(reas)
    print(f"{str(m):22} {str(ef):7} {len(v):6} {100*z:5.1f}% {100*lt:5.1f}% {statistics.median(reas):5.0f} {reas[int(.9*len(reas))]:6} p99={reas[int(.99*len(reas))]} max={reas[-1]} big500={sum(1 for r in reas if r>=500)} {100*sum(reas)/max(out,1):7.1f}%")
