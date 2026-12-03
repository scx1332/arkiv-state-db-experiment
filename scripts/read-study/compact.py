#!/usr/bin/env python3
"""Compact per-shape table: python3 -I shapes2.py ANALYSIS.json PHASE CONFIG[,CONFIG...] [TOP]

Per shape (ordered by total wall time in the first config): requests, share of
wall time, and per config p50 ms / CPU ms per request / objects per request /
units per request / not ok."""
import json, sys
data = json.load(open(sys.argv[1])); phase = sys.argv[2]; configs = sys.argv[3].split(","); top = int(sys.argv[4]) if len(sys.argv) > 4 else 14
first = data[f"{configs[0]}.{phase}"]["shapes"]
total = sum(s["ms"]["sum"] for s in first.values()) or 1
print("| shape | " + " | ".join(f"{c} n, wall %" for c in configs[:1]) + " | " + " | ".join(f"{c} p50 ms / cpu ms / obj / kunits / bad" for c in configs) + " |")
print("|---|---|" + "---|" * len(configs))
for text in sorted(first, key=lambda t: -first[t]["ms"]["sum"])[:top]:
    cells = []
    for c in configs:
        s = data.get(f"{c}.{phase}", {}).get("shapes", {}).get(text)
        if not s: cells.append("-"); continue
        n = max(s["n"], 1)
        units = s.get("units", 0)
        if isinstance(units, dict): units = units.get("sum", 0)
        cells.append(f"{s['ms']['p50']:.2f} / {s['cpuMs']/n:.2f} / {s['store'].get('objectReads',0)/n:,.1f} / {units/n/1000:,.1f} / {s['n']-s['ok']}" + (f" {s['sort']}" if s.get("sort") else ""))
    s = first[text]
    print(f"| `{text[:70]}` | {s['n']:,}, {100*s['ms']['sum']/total:.1f}% | " + " | ".join(cells) + " |")
