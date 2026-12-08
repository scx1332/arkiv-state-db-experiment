#!/usr/bin/env python3
"""leafsim.py TRACE PHASES [DEFER]

A model of a B-tree keyed by sequence number in write order (the write-order
prototype's object tables), replayed on its object lifetimes
(ARKIV_STATE_WRITE_ORDER_TRACE). Leaves are filled in write order up to 4 KiB
(an entry costs its stored bytes plus 24 bytes of key and offsets; an entry over a
page gets a leaf of its own of the next power of two). Per commit it counts the
leaf pages written: the leaves new objects went to, and every leaf that lost an
object. With DEFER = d (0 < d <= 1), dead objects are not deleted until at least a
fraction d of their leaf's bytes is dead (or the leaf is entirely dead, which frees
it without a leaf write); the space held by such dead objects is reported. Branch
pages are not modelled. PHASES: name=a-b,... (heights)."""
import sys
from collections import defaultdict
trace, phases_arg = sys.argv[1], sys.argv[2]
defer = float(sys.argv[3]) if len(sys.argv) > 3 else 0.0
phases = []
for p in phases_arg.split(","):
    n, r = p.split("="); a, b = r.split("-"); phases.append((n, int(a), int(b)))
def phase_of(h):
    for n, a, b in phases:
        if a <= h <= b: return n
PAGE = 4096
leaf_of = {}                    # seq -> (leaf, cost)
leaf_bytes = defaultdict(int)   # live + not yet deleted bytes
leaf_dead = defaultdict(int)    # dead, not deleted (deferred)
leaf_pages = {}
leaf_dead_seqs = defaultdict(list)
cur_leaf = [None, 0]
next_leaf = [0]
stats = defaultdict(lambda: defaultdict(float))
dirty = set(); freed = set(); dirty_ins = set()
deferred_bytes = [0]
def pages_of(n):
    p = 1
    while p * PAGE < n: p *= 2
    return p
def insert(seq, n):
    cost = n + 24
    if cost > PAGE:
        l = next_leaf[0]; next_leaf[0] += 1
        leaf_pages[l] = pages_of(cost)
    else:
        l, used = cur_leaf
        if l is None or used + cost > PAGE:
            l = next_leaf[0]; next_leaf[0] += 1; cur_leaf[0] = l; cur_leaf[1] = 0
            leaf_pages[l] = 1
        cur_leaf[1] += cost
    leaf_of[seq] = (l, cost); leaf_bytes[l] += cost; dirty.add(l); dirty_ins.add(l)
def delete(seq):
    l, cost = leaf_of.pop(seq)
    if defer <= 0:
        leaf_bytes[l] -= cost
        if leaf_bytes[l] == 0 and l != cur_leaf[0]: freed.add(l); dirty.discard(l)
        else: dirty.add(l)
        return
    leaf_dead[l] += cost; deferred_bytes[0] += cost; leaf_dead_seqs[l].append(cost)
    if leaf_dead[l] == leaf_bytes[l] and l != cur_leaf[0]:
        deferred_bytes[0] -= leaf_dead[l]; leaf_bytes[l] = 0; leaf_dead[l] = 0; freed.add(l); dirty.discard(l)
    elif leaf_dead[l] >= defer * leaf_bytes[l]:
        deferred_bytes[0] -= leaf_dead[l]; leaf_bytes[l] -= leaf_dead[l]; leaf_dead[l] = 0; dirty.add(l)
cur_h = None; inserted = [0]; deleted = [0]
def end(h):
    ph = phase_of(h)
    if ph:
        st = stats[ph]; st["commits"] += 1
        st["pages"] += sum(leaf_pages[l] for l in dirty)
        st["ins_pages"] += sum(leaf_pages[l] for l in dirty_ins if l in dirty)
        st["leaves"] += len(dirty); st["freed"] += len(freed)
        st["inserted"] += inserted[0]; st["deleted"] += deleted[0]
        st["deferred_mib"] = deferred_bytes[0] / 2**20
        st["live_mib"] = sum(leaf_bytes.values()) / 2**20
    dirty.clear(); freed.clear(); dirty_ins.clear(); inserted[0] = 0; deleted[0] = 0
for line in open(trace):
    f = line.split(); h = int(f[-1])
    if cur_h is not None and h != cur_h: end(cur_h)
    cur_h = h
    if f[0] == "I": insert(int(f[1]), int(f[2])); inserted[0] += 1
    else:
        s = int(f[1])
        if s in leaf_of: delete(s); deleted[0] += 1
if cur_h is not None: end(cur_h)
print(f"leaf model, deletion {'deferred to ' + format(defer, '.0%') + ' dead per leaf' if defer > 0 else 'immediate'}")
for n, a, b in phases:
    st = stats[n]; c = st["commits"] or 1
    print(f"  {n}: per commit {st['inserted']/c:.0f} inserted, {st['deleted']/c:.0f} deleted objects; "
          f"leaf pages written {st['pages']/c:.0f} ({st['leaves']/c:.0f} leaves; {st['ins_pages']/c:.0f} pages hold new objects), freed {st['freed']/c:.1f}; "
          f"dead kept {st['deferred_mib']:.0f} MiB of {st['live_mib']:.0f} MiB in leaves at the end")
