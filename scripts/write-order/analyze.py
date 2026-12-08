#!/usr/bin/env python3
"""analyze.py RUN_DIR [PHASE ...]: per-phase numbers of one benchmark run.
PHASE is name=a-b (commit range, inclusive). Default: fill=1-8000 mixed=8001-10000.
Sources: bench/commits.csv (times, payload bytes), stats.log (store counters,
cumulative per commit), device.log (/sys/block/loopN/stat every second)."""
import csv, json, sys, os
d = sys.argv[1]
phases = []
for p in sys.argv[2:] or ["fill=1-8000", "mixed=8001-10000"]:
    name, r = p.split("=")
    a, b = (int(x) for x in r.split("-"))
    phases.append((name, a, b))
rows = list(csv.DictReader(open(f"{d}/bench/commits.csv")))
C = {}
T = {}
for line in open(f"{d}/stats.log"):
    f = line.strip().split(",")
    if f[0] == "C":
        C[int(f[1])] = [int(x) for x in f[2:]]
    elif f[0] == "T":
        T.setdefault(int(f[1]), []).append((f[2], int(f[3]), int(f[4]), int(f[5])))
# C fields (after commit; golem-api's stats_log): 0 file,1 writes,2 wbytes,
# 3 syncs,4 records,5 removed,6 cat obj,7 cat bytes,8 host obj,9 host bytes,
# 10 ns obj,11 ns bytes,12 staged (this commit),13 repeated (this commit),
# 14 reads,15 read bytes,16 born,17 died,18 deleted,19 deleted bytes,
# 20 dead objects now,21 stored objects now,22 stored bytes now,23 dead lists
# now,24 repeated bytes (this commit),25 walked replaced (this commit),
# 26 walked released (this commit),27 release entries now.
dev = []
if os.path.exists(f"{d}/device.log"):
    for line in open(f"{d}/device.log"):
        f = line.split()
        dev.append((float(f[0]), int(f[1 + 6]) * 512, int(f[1 + 4])))  # time, bytes written, write ios
start = float(open(f"{d}/start").read()) if os.path.exists(f"{d}/start") else None
def pct(v, p):
    v = sorted(v); return v[min(len(v) - 1, int(p * len(v)))]
def dev_at(t):
    # linear interpolation of cumulative bytes written at time t
    for i in range(1, len(dev)):
        if dev[i][0] >= t:
            t0, b0, w0 = dev[i - 1]; t1, b1, w1 = dev[i]
            k = (t - t0) / (t1 - t0) if t1 > t0 else 1
            return b0 + k * (b1 - b0), w0 + k * (w1 - w0)
    return dev[-1][1], dev[-1][2]
# The bench's elapsed_ms starts at its own clock; align commit 1's end with the
# first device activity is fragile, so align the run's last commit to the end file
# minus nothing: use start + (process start delay) estimated from the run log.
offset = None
if start is not None and dev:
    # elapsed of last commit vs end time: bench writes queries after commit 10000
    pass
out = {}
for name, a, b in phases:
    w = rows[a - 1:b]
    n = len(w)
    block = [float(r["branch_ms"]) for r in w]
    commit = [float(r["commit_ms"]) for r in w]
    ops = sum(int(r["ops"]) for r in w)
    payload = sum(int(r["bytes"]) for r in w)
    secs = sum(block) / 1e3
    res = dict(commits=n, ops_per_s=ops / secs, time_s=secs, block_p50=pct(block, .5),
               block_p99=pct(block, .99), commit_p50=pct(commit, .5), commit_mean=sum(commit) / n,
               commit_p99=pct(commit, .99), payload_per_commit=payload / n,
               file_gib_end=float(w[-1]["db_mib"]) / 1024)
    if a - 1 in C and b in C or (a == 1 and b in C):
        c0 = C.get(a - 1, [0] * len(C[b])); c1 = C[b]
        dlt = [x - y for x, y in zip(c1, c0)]
        res.update(page_writes=dlt[1] / n, store_bytes=dlt[2] / n, syncs=dlt[3] / n,
                   objects=(dlt[6] + dlt[8] + dlt[10]) / n, object_bytes=(dlt[7] + dlt[9] + dlt[11]) / n,
                   store_bytes_per_payload=dlt[2] / payload)
        if len(c1) > 12:
            staged = sum(C[i][12] for i in range(a, b + 1) if i in C)
            rep = sum(C[i][13] for i in range(a, b + 1) if i in C)
            if len(c1) > 24:
                res["repeated_bytes"] = sum(C[i][24] for i in range(a, b + 1) if i in C) / n
            if len(c1) > 27:
                res["walked_replaced"] = sum(C[i][25] for i in range(a, b + 1) if i in C) / n
                res["walked_released"] = sum(C[i][26] for i in range(a, b + 1) if i in C) / n
                res["release_entries_end"] = c1[27]
            res.update(staged=staged / n, repeated=rep / n, reads=dlt[14] / n, read_bytes=dlt[15] / n,
                       born=dlt[16] / n, died=dlt[17] / n, deleted=dlt[18] / n, deleted_bytes=dlt[19] / n,
                       dead_objects_end=c1[20], stored_objects_end=c1[21], stored_bytes_end=c1[22],
                       dead_lists_end=c1[23])
        res["file_bytes_end"] = c1[0]
    out[name] = res
# device: map commit numbers to wall time using elapsed_ms and the end of the run
if dev and start is not None and os.path.exists(f"{d}/end"):
    end = float(open(f"{d}/end").read())
    # bench process starts ~ start + build check; find offset so that first commit
    # time matches: assume bench clock 0 = first device-log sample with growth? Use:
    # last commit elapsed + query time ~ end; queries at the end take q seconds, unknown.
    # Use the run log's per-phase markers instead: estimate offset by the cargo check
    # delay measured as (end - start) - (last commit elapsed + final queries).
    el = {int(r["commit"]): float(r["elapsed_ms"]) / 1e3 for r in rows}
    qfile = f"{d}/bench/queries.csv"
    offset = None
    try:
        sj = json.load(open(f"{d}/bench/summary.json"))
    except Exception:
        sj = None
    # crude: bench starts when device writes start (db creation)
    t0 = next((t for t, b, w_ in dev if b > dev[0][1] + 4096 * 64), dev[0][0])
    for name, a, b in phases:
        ta = t0 + (el[a - 1] if a > 1 else 0); tb = t0 + el[b]
        b0, w0 = dev_at(ta); b1, w1 = dev_at(tb)
        n = b - a + 1
        payload = out[name]["payload_per_commit"] * n
        out[name].update(device_bytes=(b1 - b0) / n, device_ios=(w1 - w0) / n,
                         device_bytes_per_payload=(b1 - b0) / payload)
json.dump(out, sys.stdout, indent=1)
print()
