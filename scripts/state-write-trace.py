#!/usr/bin/env python3
"""What a node's state file receives per durable commit, from a system-call trace.

    sudo strace -f -y -qq -e trace=pwrite64,fsync,fdatasync -o TRACE -p PID
    scripts/state-write-trace.py TRACE [FIRST_BLOCK [HISTORY_SYNCS_PER_BLOCK]]

One line per durable commit of `node.redb`: the block it ends at, the bytes in
small pages (tree data) and the bytes in pages of 256 KiB and more (redb's
saved allocator state, one page per region). A page is counted once between
two syncs of its file, however often it was written: redb writes a saved
allocator page up to three times within one commit, and reuses pages across
the non-durable commits in between. That is what reaches the disk when the
commits are seconds apart, as in a sync; at the head, where they are two
minutes apart, the kernel may write a page more than once, and
`/proc/PID/io` reads higher.

The trace has no block numbers. Blocks are counted from the syncs of
`history.redb`: a full node syncs it four times per block (two commits), a
producer twice. FIRST_BLOCK is the head when the trace began.
"""
import re
import sys

PATTERN = re.compile(
    r"^\d+\s+(pwrite64|fsync|fdatasync)\(\d+<([^>]*)>(?:.*,\s*(\d+),\s*(\d+))?\)\s*=\s*(-?\d+)"
)
LARGE = 262144
PAGE = 4096


def main():
    trace = sys.argv[1]
    first = int(sys.argv[2]) if len(sys.argv) > 2 else 0
    per_block = float(sys.argv[3]) if len(sys.argv) > 3 else 4.0
    history_syncs = 0
    small, large, history_pages = set(), set(), set()
    history_bytes = 0
    commits = []
    header_sync_next = False
    for line in open(trace, errors="replace"):
        m = PATTERN.match(line)
        if not m:
            continue
        call, path, _length, offset, result = m.groups()
        name = path.rsplit("/", 1)[-1]
        if call != "pwrite64":
            if name == "history.redb":
                history_syncs += 1
                history_bytes += len(history_pages) * PAGE
                history_pages.clear()
            elif name == "node.redb":
                if header_sync_next:  # the second sync of a commit follows the header write
                    header_sync_next = False
                    continue
                commits.append((first + history_syncs / per_block, len(small) * PAGE, len(large) * PAGE))
                small.clear()
                large.clear()
                header_sync_next = True
            continue
        written = int(result)
        if written <= 0:
            continue
        span = range(int(offset) // PAGE, (int(offset) + written + PAGE - 1) // PAGE)
        if name == "history.redb":
            history_pages.update(span)
        elif name == "node.redb":
            if written > 512:
                header_sync_next = False
            (large if written >= LARGE else small).update(span)
    if small or large:
        commits.append((first + history_syncs / per_block, len(small) * PAGE, len(large) * PAGE))

    mib = 2**20
    for block, data, allocator in commits:
        print(f"{block:9.0f}  data {data / mib:8.2f} MiB  allocator {allocator / mib:6.2f} MiB")
    blocks = history_syncs / per_block
    data = sum(c[1] for c in commits)
    allocator = sum(c[2] for c in commits)
    print(
        f"{len(commits)} durable commits over {blocks:.0f} blocks: data {data / mib:.1f} MiB "
        f"({data / mib / max(blocks, 1):.3f} per block), allocator {allocator / mib:.1f} MiB "
        f"({allocator / mib / max(blocks, 1):.3f} per block), history {history_bytes / mib:.1f} MiB "
        f"({history_bytes / mib / max(blocks, 1):.3f} per block)"
    )


if __name__ == "__main__":
    main()
