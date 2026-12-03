#!/usr/bin/env python3
"""Samples real attribute values from the Sourcify v4 bundle for the query load.

    python3 -I build_params.py BUNDLE OUT.json [PART_STEP]

Reads every PART_STEP'th part (default 4), keeps a random sample of the lines
of each kind and only their small indexed attributes, and writes value pools
plus value frequencies (as seen in the sample) so the load can pick terms of a
known selectivity. The part files are dropped from the page cache after
reading, so the run does not push the node's state file out of memory.
"""
import collections, json, os, random, re, sys

bundle, out = sys.argv[1], sys.argv[2]
step = int(sys.argv[3]) if len(sys.argv) > 3 else 4
rng = random.Random(20261202)
seed = json.load(open(os.path.join(bundle, "seed.json")))
KEEP = {"contract": 500, "code": 120, "source": 60, "compilation": 60}
SMALL = re.compile(rb'\{"name":"([a-z.]+)","type":"([a-z0-9]+)","indexed":true,"value":("(?:[^"\\]|\\.)*"|[^,}]+)\}')
pools = collections.defaultdict(list)
freq = collections.defaultdict(collections.Counter)
seen = collections.Counter()
parts = seed["entities"][::step]
for n, part in enumerate(parts):
    path = os.path.join(bundle, part["path"])
    by_kind = collections.defaultdict(list)
    fd = os.open(path, os.O_RDONLY)
    with os.fdopen(fd, "rb", closefd=False) as f:
        for line in f:
            m = re.search(rb'"arkiv\.schema","type":"str","indexed":true,"value":"sourcify\.v4\.([a-z]+)"', line)
            if not m:
                continue
            kind = m.group(1).decode()
            seen[kind] += 1
            attrs = {a.decode(): (t.decode(), json.loads(v)) for a, t, v in SMALL.findall(line)}
            if kind == "contract":
                for name in ("chainid", "language", "evmversion", "compilerversion", "match", "optimizer", "viair", "optimizerruns", "name", "deployer"):
                    if name in attrs:
                        freq[name][json.dumps(attrs[name][1])] += 1
            by_kind[kind].append(attrs)
    os.posix_fadvise(fd, 0, 0, os.POSIX_FADV_DONTNEED)
    os.close(fd)
    for kind, rows in by_kind.items():
        for attrs in rng.sample(rows, min(KEEP.get(kind, 20), len(rows))):
            if kind == "contract":
                pools[kind].append({k: attrs[k][1] for k in ("chainid", "address", "deployer", "name", "compilerversion", "language", "evmversion", "match", "matchid", "blocknumber", "verifiedat", "runtimecodehash", "creationcodehash", "compilationhash", "abihash") if k in attrs})
            else:
                if "hash" in attrs:
                    pools[kind].append(attrs["hash"][1])
    if n % 40 == 0:
        print(f"{n + 1} of {len(parts)} parts, {dict(seen)}", flush=True)
scale = step
result = {
    "bundle": bundle, "partStep": step, "seenPerKind": dict(seen),
    "pools": pools,
    "frequency": {name: [[json.loads(v), c * scale] for v, c in counter.most_common(400)] for name, counter in freq.items()},
    "distinctInSample": {name: len(counter) for name, counter in freq.items()},
}
json.dump(result, open(out, "w"))
print({k: len(v) for k, v in pools.items()}, result["distinctInSample"])
