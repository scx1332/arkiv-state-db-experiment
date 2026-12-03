#!/usr/bin/env python3
"""Side-by-side tables over analyze.py's output.

    python3 -I compare.py run/analysis.json phases            # one line per config.phase
    python3 -I compare.py run/analysis.json shapes PHASE      # per shape, a column group per config
    python3 -I compare.py run/analysis.json maps CONFIG.PHASE [--without TEXT]
                                                              # per map and per shape: what was read

PHASE is the phase name without the config ("mixed-zipf", "only-get_entity").
"""
import json
import sys


def num(value, digits=1):
    if value is None:
        return "-"
    if isinstance(value, float):
        return f"{value:,.{digits}f}"
    return f"{value:,}"


def loads(shape):
    hits = sum(m.get("nodeHits", 0) + m.get("valueHits", 0) for m in shape["maps"].values())
    misses = sum(m.get("nodeMisses", 0) + m.get("valueMisses", 0) for m in shape["maps"].values())
    return hits, misses


def phases(data):
    print("| config.phase | reads | seconds | not ok | wall s | cpu s | object reads | object GB | file reads | file GB | "
          "file s | file reads/object | getEntity p50 ms | p90 |")
    print("|---|---|---|---|---|---|---|---|---|---|---|---|---|---|")
    for name, ph in data.items():
        if name.endswith(".outside"):
            continue
        t = {"n": 0, "bad": 0, "ms": 0.0, "cpu": 0.0, "obj": 0, "objB": 0, "io": 0, "ioB": 0, "ioUs": 0}
        for s in ph["shapes"].values():
            t["n"] += s["n"]; t["bad"] += s["n"] - s["ok"]; t["ms"] += s["ms"]["sum"]; t["cpu"] += s["cpuMs"]
            t["obj"] += s["store"].get("objectReads", 0); t["objB"] += s["store"].get("objectBytes", 0)
            t["io"] += s["backend"].get("reads", 0); t["ioB"] += s["backend"].get("bytes", 0)
            t["ioUs"] += s["backend"].get("us", 0)
        entity = ph["shapes"].get("getEntity")
        seconds = (ph["last"] - ph["first"]) / 1000 if ph["first"] else 0
        print(f"| {name} | {t['n']:,} | {seconds:,.0f} | {t['bad']:,} | {t['ms'] / 1000:,.0f} | {t['cpu'] / 1000:,.0f} | "
              f"{t['obj']:,} | {t['objB'] / 1e9:.2f} | {t['io']:,} | {t['ioB'] / 1e9:.2f} | {t['ioUs'] / 1e6:,.0f} | "
              f"{t['io'] / max(t['obj'], 1):.2f} | {num(entity['ms']['p50'], 2) if entity else '-'} | "
              f"{num(entity['ms']['p90'], 2) if entity else '-'} |")


def shapes(data, phase):
    configs = [name.split(".", 1)[0] for name in data if name.split(".", 1)[1] == phase]
    names = {}
    for config in configs:
        for text, s in data[f"{config}.{phase}"]["shapes"].items():
            names[text] = names.get(text, 0.0) + s["ms"]["sum"]
    head = "| shape |" + "".join(f" {c} n | {c} bad | {c} p50 | {c} p90 | {c} obj/req | {c} file reads/req |" for c in configs)
    print(head)
    print("|---|" + "---|" * (6 * len(configs)))
    for text in sorted(names, key=names.get, reverse=True):
        line = f"| `{text[:100]}` |"
        for config in configs:
            s = data[f"{config}.{phase}"]["shapes"].get(text)
            if not s:
                line += " - | - | - | - | - | - |"
                continue
            n = s["n"]
            line += (f" {n:,} | {n - s['ok']} | {num(s['ms']['p50'], 2)} | {num(s['ms']['p90'], 2)} | "
                     f"{num(s['store'].get('objectReads', 0) / n)} | {num(s['backend'].get('reads', 0) / n)} |")
        print(line)


def maps(data, name, without):
    ph = data[name]
    print(f"\n### {name}: per shape and map, per request (shapes containing {without!r} left out of the totals)"
          if without else f"\n### {name}: per shape and map, per request")
    order = ["catalog", "keys", "terms", "postings", "rows"]
    print("| shape | n | " + " | ".join(f"{m} loads / misses / miss KB" for m in order) + " |")
    print("|---|---|" + "---|" * len(order))
    total = {m: [0, 0, 0] for m in order}
    rows = sorted(ph["shapes"].items(), key=lambda kv: -kv[1]["ms"]["sum"])
    for text, s in rows:
        n = s["n"]
        line = f"| `{text[:90]}` | {n:,} |"
        for m in order:
            c = s["maps"].get(m, {})
            hit = c.get("nodeHits", 0) + c.get("valueHits", 0)
            miss = c.get("nodeMisses", 0) + c.get("valueMisses", 0)
            size = c.get("nodeMissBytes", 0) + c.get("valueMissBytes", 0)
            if not (without and without in text):
                total[m][0] += hit + miss; total[m][1] += miss; total[m][2] += size
            line += f" {num((hit + miss) / n)} / {num(miss / n)} / {num(size / 1024 / n)} |"
        print(line)
    all_miss = sum(v[1] for v in total.values()) or 1
    all_size = sum(v[2] for v in total.values()) or 1
    print("\n| map | loads | misses (object reads) | share of object reads | miss GB | share of object bytes |")
    print("|---|---|---|---|---|---|")
    for m in order:
        loads_, miss, size = total[m]
        print(f"| {m} | {loads_:,} | {miss:,} | {100 * miss / all_miss:.1f}% | {size / 1e9:.2f} | {100 * size / all_size:.1f}% |")


def main():
    data = json.load(open(sys.argv[1]))
    what = sys.argv[2]
    if what == "phases":
        phases(data)
    elif what == "shapes":
        shapes(data, sys.argv[3])
    elif what == "maps":
        without = sys.argv[sys.argv.index("--without") + 1] if "--without" in sys.argv else None
        maps(data, sys.argv[3], without)


if __name__ == "__main__":
    main()
