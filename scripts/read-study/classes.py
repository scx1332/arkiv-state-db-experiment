#!/usr/bin/env python3
"""Every single-class phase, per shape, configurations side by side:
    python3 -I classes.py ANALYSIS.json CONFIG[,CONFIG...]
Cells: p50 ms / CPU ms / node loads / object reads / thousand units per request, [not ok], sort paths."""
import json, sys
data = json.load(open(sys.argv[1])); configs = sys.argv[2].split(",")
phases = sorted({k.split(".", 1)[1] for k in data if ".only-" in k})
print("| phase: shape | " + " | ".join(f"{c}: p50 ms / cpu ms / loads / objects / kunits" for c in configs) + " |")
print("|---|" + "---|" * len(configs))
for ph in phases:
    shapes = {}
    for c in configs:
        for t, s in data.get(f"{c}.{ph}", {}).get("shapes", {}).items():
            shapes[t] = shapes.get(t, 0) + s["ms"]["sum"]
    for t in sorted(shapes, key=shapes.get, reverse=True)[:3]:
        cells = []
        for c in configs:
            s = data.get(f"{c}.{ph}", {}).get("shapes", {}).get(t)
            if not s or s["n"] < 5: cells.append("-"); continue
            n = s["n"]; u = s.get("units", 0); u = u.get("sum", 0) if isinstance(u, dict) else u
            loads = sum(m.get("nodeHits", 0) + m.get("nodeMisses", 0) + m.get("valueHits", 0) + m.get("valueMisses", 0) for m in s["maps"].values())
            bad = s["n"] - s["ok"]
            cells.append(f"{s['ms']['p50']:.2f} / {s['cpuMs']/n:.2f} / {loads/n:,.0f} / {s['store'].get('objectReads',0)/n:,.1f} / {u/n/1000:,.1f}" + (f" [{bad} of {n} not ok]" if bad else "") + (f" {s['sort']}" if s.get("sort") else ""))
        print(f"| {ph[5:]}: `{t[:64]}` | " + " | ".join(cells) + " |")
