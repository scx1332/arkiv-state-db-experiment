#!/usr/bin/env python3
"""Aggregates read traces of the overnight study.

    python3 -I analyze.py --orchestrator run/orchestrator.log --out run/analysis.json \
        trace/reads-A.jsonl[.zst] ...

Each trace line (one detached read) is assigned to a phase by its time, using
the orchestrator's "phase X: ..." / "phase X done" lines, and to a query shape
derived from its request. Per (config, phase, shape) it sums what was read and
keeps the latencies; per (config, phase) it also replays the listed file reads
and object reads through LRU caches of several sizes, to estimate what larger
caches would have saved (lists are capped per request, so these are estimates).
"""
import argparse
import collections
import datetime
import json
import re
import subprocess
import sys

PAGE = 4096
GIB = 1 << 30
PAGE_CACHES = [8 << 20, 64 << 20, 256 << 20, 1 << 30, 4 << 30, 16 << 30]
NODE_CACHES = [8 << 20, 64 << 20, 256 << 20, 1 << 30, 4 << 30]
MAP_FIELDS = ["nodeHits", "nodeMisses", "nodeMissBytes", "nodeMissUs", "valueHits", "valueMisses",
              "valueMissBytes", "valueMissUs", "rawReads", "rawBytes", "branchHits", "branchMisses",
              "extensionHits", "extensionMisses", "bucketHits", "bucketMisses"]


def lines(path):
    if path.endswith(".zst"):
        proc = subprocess.Popen(["zstd", "-dc", path], stdout=subprocess.PIPE)
        yield from proc.stdout
        proc.wait()
    else:
        with open(path, "rb") as file:
            yield from file


def windows(path):
    """[(start ms, end ms, config, phase)] from the orchestrator log."""
    stamp = lambda text: int(datetime.datetime.strptime(text, "%Y-%m-%dT%H:%M:%SZ").replace(
        tzinfo=datetime.timezone.utc).timestamp() * 1000)
    open_, found = {}, []
    for line in open(path):
        m = re.match(r"(\S+) phase (\w+)\.(\S+?)(:| done)", line)
        if not m:
            continue
        when, config, phase, kind = stamp(m.group(1)), m.group(2), m.group(3), m.group(4)
        if kind == ":":
            open_[(config, phase)] = when
        elif (config, phase) in open_:
            found.append((open_.pop((config, phase)), when + 1000, config, phase))
    now = int(datetime.datetime.now(datetime.timezone.utc).timestamp() * 1000)
    found += [(start, now, config, phase) for (config, phase), start in open_.items()]
    return sorted(found)


def width(low, high):
    span = high - low
    for limit, name in [(100, "<=100"), (10_000, "<=10k"), (1_000_000, "<=1M"), (100_000_000, "<=100M")]:
        if span <= limit:
            return name
    return ">100M"


def shape(row):
    """A short name for the kind of request."""
    label, request = row["label"], row.get("request") or {}
    if label == "arkiv_getEntity":
        return "getEntity"
    if label not in ("arkiv_query", "arkiv_getEntityCount"):
        return label
    q = request.get("query")
    kind = "count" if label == "arkiv_getEntityCount" else "page"
    if not isinstance(q, str):
        return f"{kind}: (all)"
    text = q
    numbers = [int(n) for n in re.findall(r"u64\((\d+)\)", q)]
    text = re.sub(r"addr\(0x[0-9a-fA-F]+\)", "addr", text)
    text = re.sub(r"bytes32\(0x[0-9a-fA-F]+\)", "hash", text)
    text = re.sub(r"str\('sourcify\.v4\.(\w+)'\)", r"\1", text)
    text = re.sub(r"str\('[^']*'\)", "str", text)
    text = re.sub(r"u64\(\d+\)", "N", text)
    text = re.sub(r"i32\(-?\d+\)", "N", text)
    if ">=" in text and "<" in text and len(numbers) >= 2:
        text += f" [width {width(numbers[-2], numbers[-1])}]"
    if kind == "page":
        select = request.get("select") or {}
        text += " | " + ("attrs" if isinstance(select, dict) and select.get("attributes") else "keys")
        text += f" limit {request.get('limit')}"
        if request.get("cursor"):
            text += " cursor"
    return f"{kind}: {text}"


class Lru:
    """Byte-bounded LRU over keys with sizes; counts hits and misses."""

    def __init__(self, capacity):
        self.capacity, self.used = capacity, 0
        self.items = collections.OrderedDict()
        self.hits = self.misses = self.hit_bytes = self.miss_bytes = 0

    def touch(self, key, size):
        if key in self.items:
            self.items.move_to_end(key)
            self.hits += 1
            self.hit_bytes += size
            return
        self.misses += 1
        self.miss_bytes += size
        self.items[key] = size
        self.used += size
        while self.used > self.capacity and self.items:
            _, old = self.items.popitem(last=False)
            self.used -= old

    def report(self):
        return {"capacity": self.capacity, "hits": self.hits, "misses": self.misses,
                "hitBytes": self.hit_bytes, "missBytes": self.miss_bytes}


def new_shape():
    return {"n": 0, "ok": 0, "outcomes": collections.Counter(), "ms": [], "cpuMs": 0.0, "lockMs": 0.0,
            "queueMs": 0.0, "units": 0, "resultBytes": 0, "entities": 0,
            "maps": collections.defaultdict(lambda: collections.Counter()),
            "store": collections.Counter(), "backend": collections.Counter(),
            "eventsDropped": 0, "ioDropped": 0, "example": None, "sort": collections.Counter()}


def new_phase():
    return {"shapes": collections.defaultdict(new_shape),
            "pageLru": [Lru(c) for c in PAGE_CACHES], "nodeLru": [Lru(c) for c in NODE_CACHES],
            "offsetGiB": collections.Counter(), "readLen": collections.Counter(),
            "eventBytes": collections.defaultdict(lambda: collections.Counter()),
            "eventReads": collections.defaultdict(lambda: collections.Counter()),
            "eventUs": collections.defaultdict(lambda: collections.Counter()),
            "pages": 0, "adjacent": 0, "first": None, "last": None, "lines": 0}


def quantile(values, q):
    if not values:
        return None
    return values[min(len(values) - 1, int(q * len(values)))]


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--orchestrator", required=True)
    parser.add_argument("--out", required=True)
    parser.add_argument("--no-lru", action="store_true")
    parser.add_argument("traces", nargs="+")
    args = parser.parse_args()
    spans = windows(args.orchestrator)
    phases = collections.defaultdict(new_phase)
    for path in args.traces:
        config = re.search(r"reads-(\w+)\.jsonl", path).group(1)
        mine = [s for s in spans if s[2] == config]
        at = 0
        for raw in lines(path):
            try:
                row = json.loads(raw)
            except ValueError:
                continue
            t = row["t"]
            name = "outside"
            # Lines are written at the end of a read: look around the cursor.
            while at < len(mine) - 1 and t > mine[at][1]:
                at += 1
            for start, end, _, phase in mine[max(0, at - 1): at + 2]:
                if start <= t <= end:
                    name = phase
                    break
            ph = phases[(config, name)]
            ph["lines"] += 1
            ph["first"] = t if ph["first"] is None else min(ph["first"], t)
            ph["last"] = t if ph["last"] is None else max(ph["last"], t)
            s = ph["shapes"][shape(row)]
            s["n"] += 1
            ok = row["ok"] is True
            s["ok"] += ok
            if not ok:
                s["outcomes"][str(row["ok"])] += 1
            s["ms"].append(row["ms"])
            s["cpuMs"] += row.get("cpuMs") or 0
            s["lockMs"] += row.get("lockMs") or 0
            s["queueMs"] += row.get("queueMs") or 0
            s["units"] += row.get("units") or 0
            result = row.get("result") or {}
            s["resultBytes"] += result.get("bytes") or 0
            s["entities"] += result.get("entities") or 0
            for name_, counts in row["maps"].items():
                target = s["maps"][name_]
                for field in MAP_FIELDS:
                    target[field] += counts.get(field, 0)
            for field, value in row["store"].items():
                s["store"][field] += value
            for field, value in row["backend"].items():
                s["backend"][field] += value
            if row.get("sort"):
                s["sort"][row["sort"]] += 1
            s["eventsDropped"] += row.get("eventsDropped", 0)
            s["ioDropped"] += row.get("ioDropped", 0)
            if s["example"] is None:
                s["example"] = row["request"]
            for map_, kind, ident, size, reads, us in row.get("events", ()):
                key = f"{map_}.{kind}"
                ph["eventBytes"][key][0] += size
                ph["eventReads"][key][0] += reads
                ph["eventReads"][key][1] += 1
                ph["eventUs"][key][0] += us
                if not args.no_lru:
                    for lru in ph["nodeLru"]:
                        lru.touch(ident, size + 96)
            previous = None
            for offset, length, _file in row.get("io", ()):
                ph["offsetGiB"][offset // GIB] += 1
                ph["readLen"][length] += 1
                ph["pages"] += 1
                if previous is not None and offset == previous:
                    ph["adjacent"] += 1
                previous = offset + length
                if not args.no_lru:
                    for page in range(offset // PAGE, (offset + length + PAGE - 1) // PAGE):
                        for lru in ph["pageLru"]:
                            lru.touch(page, PAGE)

    out = {}
    for (config, name), ph in sorted(phases.items()):
        shapes = {}
        for text, s in ph["shapes"].items():
            ms = sorted(s["ms"])
            shapes[text] = {
                "n": s["n"], "ok": s["ok"], "outcomes": dict(s["outcomes"]),
                "ms": {"p50": quantile(ms, 0.5), "p90": quantile(ms, 0.9), "p99": quantile(ms, 0.99),
                       "max": ms[-1], "mean": sum(ms) / len(ms), "sum": sum(ms)},
                "cpuMs": s["cpuMs"], "lockMs": s["lockMs"], "queueMs": s["queueMs"], "units": s["units"],
                "resultBytes": s["resultBytes"], "entities": s["entities"],
                "maps": {k: dict(v) for k, v in s["maps"].items()},
                "store": dict(s["store"]), "backend": dict(s["backend"]),
                "eventsDropped": s["eventsDropped"], "ioDropped": s["ioDropped"], "example": s["example"],
                "sort": dict(s["sort"]),
            }
        out[f"{config}.{name}"] = {
            "lines": ph["lines"], "first": ph["first"], "last": ph["last"], "shapes": shapes,
            "pageLru": [lru.report() for lru in ph["pageLru"]],
            "nodeLru": [lru.report() for lru in ph["nodeLru"]],
            "offsetGiB": dict(sorted(ph["offsetGiB"].items())),
            "readLen": dict(sorted(ph["readLen"].items())),
            "listedFileReads": ph["pages"], "adjacentFileReads": ph["adjacent"],
            "events": {key: {"objects": ph["eventReads"][key][1], "bytes": ph["eventBytes"][key][0],
                             "fileReads": ph["eventReads"][key][0], "us": ph["eventUs"][key][0]}
                       for key in sorted(ph["eventBytes"])},
        }
    with open(args.out, "w") as file:
        json.dump(out, file)
    for name, ph in out.items():
        print(f"{name}: {ph['lines']} lines, {len(ph['shapes'])} shapes", file=sys.stderr)


if __name__ == "__main__":
    main()
