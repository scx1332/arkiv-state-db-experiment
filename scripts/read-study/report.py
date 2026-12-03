#!/usr/bin/env python3
"""Prints tables from analyze.py's output.

    python3 -I report.py run/analysis.json [PHASE-PREFIX ...] [--top 40]
"""
import json
import sys


def fmt(value, digits=1):
    if value is None:
        return "-"
    if isinstance(value, float):
        return f"{value:,.{digits}f}"
    return f"{value:,}"


def per(total, n, digits=1):
    return fmt(total / n if n else 0.0, digits)


def main():
    args = [a for a in sys.argv[1:] if not a.startswith("--")]
    top = int(sys.argv[sys.argv.index("--top") + 1]) if "--top" in sys.argv else 40
    if "--top" in sys.argv:
        args = [a for a in args if a != sys.argv[sys.argv.index("--top") + 1]]
    data = json.load(open(args[0]))
    wanted = args[1:]
    for name, ph in data.items():
        if wanted and not any(name.startswith(w) for w in wanted):
            continue
        seconds = (ph["last"] - ph["first"]) / 1000 if ph["first"] else 0
        print(f"\n## {name}: {ph['lines']:,} reads in {seconds:,.0f} s")
        total = {"ms": 0.0, "obj": 0, "objBytes": 0, "io": 0, "ioBytes": 0, "ioUs": 0, "objUs": 0, "cpu": 0.0}
        rows = []
        for text, s in ph["shapes"].items():
            st, be, n = s["store"], s["backend"], s["n"]
            hits = sum(m.get("nodeHits", 0) + m.get("valueHits", 0) for m in s["maps"].values())
            misses = sum(m.get("nodeMisses", 0) + m.get("valueMisses", 0) for m in s["maps"].values())
            total["ms"] += s["ms"]["sum"]; total["cpu"] += s["cpuMs"]
            total["obj"] += st.get("objectReads", 0); total["objBytes"] += st.get("objectBytes", 0)
            total["io"] += be.get("reads", 0); total["ioBytes"] += be.get("bytes", 0)
            total["ioUs"] += be.get("us", 0); total["objUs"] += st.get("objectUs", 0)
            rows.append((s["ms"]["sum"], text, s, hits, misses))
        rows.sort(reverse=True)
        print("| shape | n | not ok | ms p50 | p90 | max | share of time | loads/req | miss % | objects/req | "
              "object KB/req | file reads/req | file KB/req | file ms/req | result KB/req |")
        print("|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|")
        for sum_ms, text, s, hits, misses in rows[:top]:
            st, be, n = s["store"], s["backend"], s["n"]
            print(f"| `{text[:110]}` | {n:,} | {n - s['ok']} | {fmt(s['ms']['p50'], 2)} | {fmt(s['ms']['p90'], 2)} | "
                  f"{fmt(s['ms']['max'], 0)} | {100 * sum_ms / max(total['ms'], 1e-9):.1f}% | "
                  f"{per(hits + misses, n)} | {100 * misses / max(hits + misses, 1):.0f} | "
                  f"{per(st.get('objectReads', 0), n)} | {per(st.get('objectBytes', 0) / 1024, n)} | "
                  f"{per(be.get('reads', 0), n)} | {per(be.get('bytes', 0) / 1024, n)} | "
                  f"{per(be.get('us', 0) / 1000, n, 2)} | {per(s['resultBytes'] / 1024, n)} |")
        print(f"\nTotals: wall {total['ms'] / 1000:,.0f} s, cpu {total['cpu'] / 1000:,.0f} s, "
              f"object reads {total['obj']:,} ({total['objBytes'] / 1e9:.2f} GB, {total['objUs'] / 1e6:,.0f} s), "
              f"file reads {total['io']:,} ({total['ioBytes'] / 1e9:.2f} GB, {total['ioUs'] / 1e6:,.0f} s); "
              f"{total['io'] / max(total['obj'], 1):.2f} file reads and "
              f"{total['ioBytes'] / max(total['objBytes'], 1):.1f}x the bytes per object.")
        # Per map, over all shapes.
        maps = {}
        for s in ph["shapes"].values():
            for map_, counts in s["maps"].items():
                target = maps.setdefault(map_, {})
                for field, value in counts.items():
                    target[field] = target.get(field, 0) + value
        print("\n| map | node hits | node misses | miss % | node miss MB | value hits | value misses | value miss MB | "
              "branch h/m | extension h/m | bucket h/m | miss ms |")
        print("|---|---|---|---|---|---|---|---|---|---|---|---|")
        for map_, c in sorted(maps.items()):
            g = lambda k: c.get(k, 0)
            print(f"| {map_} | {g('nodeHits'):,} | {g('nodeMisses'):,} | "
                  f"{100 * g('nodeMisses') / max(g('nodeHits') + g('nodeMisses'), 1):.0f} | "
                  f"{g('nodeMissBytes') / 1e6:,.1f} | {g('valueHits'):,} | {g('valueMisses'):,} | "
                  f"{g('valueMissBytes') / 1e6:,.1f} | {g('branchHits'):,}/{g('branchMisses'):,} | "
                  f"{g('extensionHits'):,}/{g('extensionMisses'):,} | {g('bucketHits'):,}/{g('bucketMisses'):,} | "
                  f"{(g('nodeMissUs') + g('valueMissUs')) / 1000:,.0f} |")
        print("\nListed object reads (capped per request): "
              + "; ".join(f"{k}: {v['objects']:,} objects, {v['bytes'] / max(v['objects'], 1):,.0f} B each, "
                          f"{v['fileReads'] / max(v['objects'], 1):.2f} file reads, "
                          f"{v['us'] / max(v['objects'], 1):,.0f} us" for k, v in ph["events"].items()))
        if ph["listedFileReads"]:
            print(f"\nListed file reads: {ph['listedFileReads']:,}; directly after the previous one: "
                  f"{100 * ph['adjacentFileReads'] / ph['listedFileReads']:.1f}%; lengths: "
                  + ", ".join(f"{int(k):,} B x {v:,}" for k, v in sorted(ph["readLen"].items(), key=lambda kv: -kv[1])[:6]))
            buckets = ph["offsetGiB"]
            total_reads = sum(buckets.values())
            ordered = sorted(buckets.values(), reverse=True)
            print(f"File offsets: {len(buckets)} of the file's GiB touched; the busiest 10% of them take "
                  f"{100 * sum(ordered[: max(1, len(ordered) // 10)]) / total_reads:.0f}% of the reads.")
            for label, key in (("page cache (4 KiB pages)", "pageLru"), ("decoded-node cache (object reads)", "nodeLru")):
                print(f"Replay through an LRU {label}: " + "; ".join(
                    f"{l['capacity'] >> 20} MiB: {100 * l['hits'] / max(l['hits'] + l['misses'], 1):.0f}% hits"
                    for l in ph[key]))


if __name__ == "__main__":
    main()
