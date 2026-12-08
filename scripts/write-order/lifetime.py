#!/usr/bin/env python3
"""lifetime.py TRACE WINDOW PHASES: how long the objects deleted in each phase
lived. An object deleted at height d after a window W died at about d - W; its
lifetime is (d - W) - birth. PHASES: name=a-b,... (heights of deletion)."""
import sys
from collections import defaultdict
trace, W, phases_arg = sys.argv[1], int(sys.argv[2]), sys.argv[3]
phases = []
for p in phases_arg.split(","):
    n, r = p.split("="); a, b = r.split("-"); phases.append((n, int(a), int(b)))
edges = [0, 2, 11, 101, 1001, 10**9]
labels = ["1 commit", "2-10", "11-100", "101-1000", "over 1000"]
birth = {}
hist = {n: [[0, 0] for _ in labels] for n, _, _ in phases}
for line in open(trace):
    f = line.split()
    if f[0] == "I":
        birth[int(f[1])] = (int(f[3]), int(f[2]))
        continue
    seq, d = int(f[1]), int(f[2])
    if seq not in birth: continue
    h, n = birth.pop(seq)
    life = (d - W - 1) - h
    for name, a, b in phases:
        if a <= d <= b:
            for i in range(len(labels)):
                if life < edges[i + 1]:
                    hist[name][i][0] += 1; hist[name][i][1] += n; break
for name, _, _ in phases:
    tot = sum(c for c, _ in hist[name]) or 1; totb = sum(b for _, b in hist[name]) or 1
    print(name + ": " + ", ".join(f"{l}: {c/tot:.0%} of objects ({b/totb:.0%} of bytes)" for l, (c, b) in zip(labels, hist[name])))
