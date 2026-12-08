#!/usr/bin/env python3
"""segsim.py TRACE PHASES SEGMENT_MIB THRESHOLD [streams]

Replays a run's object lifetimes (ARKIV_STATE_OBJECT_TRACE, run.sh TRACE=1:
`I locator bytes height`, `D locator height`) on a simulated append-only segment store:
objects are appended in write order to the open segment; a deleted object's bytes
become dead in its segment; a segment with no live bytes is dropped whole; a sealed
segment whose live fraction falls below THRESHOLD is cleaned at the end of a commit
by copying its live objects to the open segment of the copy stream (streams=2: a
separate stream for survivors, as in generational cleaning; streams=1: the same
stream as new objects). A THRESHOLD above 1 is a space target instead: whenever the
segments hold more than THRESHOLD times the live bytes, sealed segments are cleaned
in the order of the cost-benefit rule of log-structured file systems
((1 - u) * age / (1 + u), u the live fraction, age in commits since the segment was
opened) until they no longer do. Each commit's appends are synced once: the device gets the
appended bytes, rounded up to whole 4 KiB pages per segment touched (a partial tail
page is written again by the next commit).

Prints per phase: appended (new) bytes, copied bytes, page-rounded device bytes, and
seq-map updates (one per new object, one per copied object), per commit; and the
space amplification (segment bytes / live bytes) at the end of each phase.
PHASES: name=a-b,... (heights, inclusive)."""
import sys
from collections import defaultdict
trace, phases_arg, seg_mib, thr = sys.argv[1], sys.argv[2], float(sys.argv[3]), float(sys.argv[4])
streams = int(sys.argv[5]) if len(sys.argv) > 5 else 2
SEG = int(seg_mib * 2**20)
phases = []
for p in phases_arg.split(","):
    n, r = p.split("="); a, b = r.split("-"); phases.append((n, int(a), int(b)))
def phase_of(h):
    for n, a, b in phases:
        if a <= h <= b: return n
    return None
loc = {}          # seq -> (segment, bytes)
seg_live = defaultdict(int)
seg_size = defaultdict(int)
seg_objs = defaultdict(set)
open_seg = {0: None, 1: None}
next_seg = [0]
sealed = set()
stats = defaultdict(lambda: defaultdict(float))
seg_born = {}
cur_height = [0]
def new_seg(stream):
    s = next_seg[0]; next_seg[0] += 1; open_seg[stream] = s; seg_born[s] = cur_height[0]; return s
def append(stream, seq, n, touched):
    s = open_seg[stream]
    if s is None or seg_size[s] + n > SEG:
        if s is not None: sealed.add(s)
        s = new_seg(stream)
    start = seg_size[s]
    seg_size[s] += n; seg_live[s] += n; seg_objs[s].add(seq); loc[seq] = (s, n)
    a, b = touched.get(s, (start, start + n))
    touched[s] = (min(a, start), max(b, start + n))
def device(touched):
    total = 0
    for s, (a, b) in touched.items():
        total += ((b + 4095) // 4096 - a // 4096) * 4096
    return total
cur_h = None
touched = {}
counters = defaultdict(float)
def end_commit(h):
    global touched
    # cleaning at the end of the commit
    copied = 0; moves = 0
    def clean(s):
        nonlocal_copied = 0; nonlocal_moves = 0
        for seq in sorted(seg_objs[s]):
            n = loc[seq][1]
            append(1 if streams == 2 else 0, seq, n, touched)
            nonlocal_copied += n; nonlocal_moves += 1
        sealed.discard(s); seg_size[s] = 0; seg_live[s] = 0; seg_objs[s] = set()
        return nonlocal_copied, nonlocal_moves
    if thr <= 1:
        victims = [s for s in sealed if seg_size[s] and seg_live[s] / seg_size[s] < thr]
        for s in victims:
            c, m = clean(s); copied += c; moves += m
    else:
        live = sum(seg_live.values()); total = sum(seg_size.values())
        while live and total > thr * live:
            best = None
            for s in sealed:
                if not seg_size[s]: continue
                u = seg_live[s] / seg_size[s]
                score = (1 - u) * (h - seg_born[s] + 1) / (1 + u)
                if best is None or score > best[0]: best = (score, s)
            if best is None: break
            s = best[1]; freed = seg_size[s] - seg_live[s]
            c, m = clean(s); copied += c; moves += m
            total = sum(seg_size.values()); live = sum(seg_live.values())
    ph = phase_of(h)
    if ph:
        st = stats[ph]
        st["commits"] += 1
        st["new"] += counters["new"]; st["new_objects"] += counters["new_objects"]
        st["copied"] += copied; st["moves"] += moves; st["device"] += device(touched)
        st["deleted"] += counters["deleted"]
        live = sum(seg_live.values()); size = sum(seg_size.values())
        st["space_amp"] = size / live if live else 0; st["live_gib"] = live / 2**30
    touched = {}
    counters.clear()
for line in open(trace):
    f = line.split()
    h = int(f[-1]); cur_height[0] = h
    if cur_h is not None and h != cur_h:
        end_commit(cur_h)
    cur_h = h
    if f[0] == "I":
        seq, n = int(f[1]), int(f[2])
        append(0, seq, n, touched); counters["new"] += n; counters["new_objects"] += 1
    else:
        seq = int(f[1])
        if seq in loc:
            s, n = loc.pop(seq)
            seg_live[s] -= n; seg_objs[s].discard(seq); counters["deleted"] += n
            if seg_live[s] == 0 and s in sealed:
                sealed.discard(s); seg_size[s] = 0
if cur_h is not None: end_commit(cur_h)
print(f"segments {seg_mib} MiB, " + (f"clean below {thr:.0%} live" if thr <= 1 else f"space target {thr:.2f}, cost-benefit") + f", {streams} stream(s)")
for n, a, b in phases:
    st = stats[n]; c = st["commits"] or 1
    print(f"  {n}: per commit new {st['new']/c/1024:.1f} KiB ({st['new_objects']/c:.0f} objects), "
          f"copied {st['copied']/c/1024:.1f} KiB ({st['moves']/c:.0f} moves), device {st['device']/c/1024:.1f} KiB, "
          f"write amp {(st['new']+st['copied'])/max(st['new'],1):.2f}, space amp at end {st['space_amp']:.2f} "
          f"(live {st['live_gib']:.2f} GiB)")
