# Write volume of the state database

Measured in the night of 2026-11-27 on rogue-one, on copies of the Kenobi state database
(chain 61122026, `node.redb` 114 GiB in 27 redb regions, 256-block state
window, 2 s blocks). A node at this size writes about 14 MiB to disk per
block, about 590 GiB a day, while its state changes by a few KiB per block
and the file does not grow. This page records what was tried against it,
what each option costs, and what was chosen. The measurement was repeated
on [state layout 3](#state-layout-3-at-kenobis-size) on 2026-11-30, and
store format 3 (objects in write order, collected by dead lists) on the
load benchmark on 2026-12-08 ([below](#store-format-3-measured)).

## Result

| | Every state commit durable (to 0.1.0-alpha.10) | Durable state every 64 blocks | Quick repair off | Patched redb (prototype) |
| --- | ---: | ---: | ---: | ---: |
| Written per block while syncing | 13.8 MiB | 0.67 MiB | 0.74 MiB | 2.08 MiB |
| Written per block at the head | 14.0 MiB | 0.89 MiB | not measured | 2.28 MiB |
| Written per day at 2 s blocks | 590 GiB | 37 GiB | not measured | 96 GiB |
| Sync speed from a peer | 20 blocks/s | 43 to 63 blocks/s | 32 blocks/s | 27 blocks/s |
| State commit, mean | 32 to 36 ms | 5 ms | 12 ms | 21 ms |
| Restart after `kill -9` | 1 s | 1 s, replays up to 63 blocks | 58 min | 0.4 s |
| Every state commit durable | yes | one in 64 | yes | yes |
| A served block survives a crash | yes | yes | yes | yes |
| Needs | | nothing (the default since 0.1.0-alpha.11) | a setting | a patched redb |

**Chosen: `--state-durable-every N`** (producer and full nodes). It makes
only every N-th state commit durable and rebuilds the rest from
`history.redb` after a crash. 0.1.0-alpha.10 introduced the flag with a
default of 1 (every state commit durable, as before). Since 0.1.0-alpha.11
the default is 64, or the state window when that is smaller;
`--state-durable-every 1` gives the earlier behaviour back. The node logs
the value it runs with at start (`state_durability`).

Quick repair off is rejected: after any unclean stop the node is away for
about an hour at this size, and for a single producer that is an hour
without blocks.

A change inside redb removes most of the cost while keeping every state
commit durable: a prototype patch wrote 2.08 MiB per block (see
[What redb saves](#what-redb-saves)). It is not adopted: it needs a patched
redb and has an open problem.

## The release binaries

The same run with the binaries of the published images, both with their
default flags, on 2026-11-28: a fresh install of the snapshot at block
167,734, 2,000 blocks synced from the local follower, `kill -9`, restart,
300 more blocks, clean stop, restart. The page cache was dropped before
each start.

| | 0.1.0-alpha.9 | 0.1.0-alpha.11 |
| --- | ---: | ---: |
| Durable state commit | every block | every 64 blocks |
| Written per block | 13.84 MiB | 0.67 MiB |
| Sync speed from a peer | 22.7 blocks/s | 62.1 blocks/s |
| State commit, mean | 31.9 ms | 4.6 ms |
| History commit, mean | 4.2 ms | 4.0 ms |
| Read from disk over the 2,000 blocks | 293 MiB | 293 MiB |
| Resident memory at the end | 93 MiB | 80 MiB |
| Restart after `kill -9`, until it answers | 0.4 s | 1.4 s |
| Blocks lost by the kill | 0 | 0 |
| After the kill: written per block, sync speed | 13.75 MiB, 23.4 blocks/s | 0.70 MiB, 53.4 blocks/s |
| Restart after a clean stop | 0.4 s | 1.2 s |

The kill of the 0.1.0-alpha.11 run fell on a durable commit (2,240 blocks
after the snapshot, 35 times 64: a full node syncs 64 blocks per poll and
the script reads the height between polls), so that restart had nothing to
replay. The follower on rogue-one, killed once on the same build, replayed
12 blocks and answered after 0.6 s. At the head, where blocks come every
2 s, that follower wrote 0.8 to 1.25 MiB per block on 0.1.0-alpha.11 over
two and a half hours (14.0 MiB on 0.1.0-alpha.9).

## Where the bytes go

redb's quick repair saves its allocator state (which pages of the file are
free) with every commit, so that a crashed database opens without walking
the file. It saves all of it, every time:

| Per state commit, 1,200 commits, counter build of redb | |
| --- | ---: |
| Allocator state saved | 6.75 MiB (27 regions of 256 KiB and a few bytes) |
| Regions whose state differs from the previous commit | 2.75 |
| 4 KiB pages of it that differ | 39 (154 KiB) |
| Bytes that differ | 221 |
| Bytes reaching the device per block, all files | 13.85 MiB |

The device sees twice the saved bytes because of page rounding: redb's
pages come in powers of two, a region's state is just over 256 KiB, so each
one is stored in a 512 KiB page that is written whole (27 of them are
13.5 MiB; a system-call trace shows the 512 KiB writes). The cost is
proportional to the size of the file, not to the traffic: about 0.12 MiB
per GiB of file per commit.

`history.redb` (one region so far) pays the same way on a small scale:
61 KiB saved per commit while the file was 0.84 GiB, two commits per block
on a follower. It grows (see [Not solved](#not-solved)).

## The options

### 1. Durable state every N blocks (chosen)

Each block still commits to `node.redb`, and readers see it at once, but
only every N-th commit is synced (redb's `Durability::None` between). A
non-durable redb commit does not save the allocator state and never writes
to a page a durable commit uses, so the durable state on disk is always a
complete earlier block.

Nothing a node has acknowledged depends on those commits. The body of every
block is committed durably to `history.redb` before its state commit, as
before. `node.redb` becomes a checkpoint of executing the history:

- After a crash the state is up to N-1 blocks behind the history. The node
  executes those blocks again from `history.redb` before it serves,
  produces or syncs. A replayed block is authenticated and must reproduce
  its signed header, exactly as in an import.
- A clean stop (SIGTERM) closes both databases, which makes every commit
  durable. Nothing is replayed after it.

Measured on a fresh install of the snapshot of block 167,734, syncing the
same 2,000 blocks from the local follower, page cache dropped before each
start, then `kill -9` in mid-sync:

| N | Written per block | Sync, blocks/s | State commit, mean | Replayed after the kill | Restart |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 13.84 MiB | 20.3 | 32.4 ms | 0 | 1.5 s |
| 4 | 3.86 MiB | 32.6 | 13.2 ms | 4 | 1.1 s |
| 8 | 2.18 MiB | 40.9 | 7.9 ms | 2 | 0.4 s |
| 16 | 1.32 MiB | 54.8 | 6.1 ms | 0 | 0.8 s |
| 32 | 0.90 MiB | 60.7 | 5.2 ms | 25 | 1.1 s |
| 64 | 0.67 MiB | 42.6 | 5.1 ms | 3 | 1.3 s |
| 128 | 0.56 MiB | 63.0 | 4.3 ms | 7 | 0.8 s |
| 256 | 0.50 MiB | 61.9 | 4.4 ms | 206 | 1.9 s |

No run lost a block. The written volume follows 0.44 + 13.4 / N MiB per
block: the saved allocator state is divided by N, and 0.44 MiB of data
pages and history writes remain. The sync speed above N = 8 is set by the
two history commits per block, whose time varied between runs (4.0 to
7.1 ms each, the 64 row is a slow one), not by N.

64 is the recommended value: a replay of at most 63 blocks (well under a
second), and little left to gain beyond it.

The whole way with N = 64, on another fresh install: synced 33,938 blocks
to the head of the chain while being killed with `kill -9` at twelve random
moments, then ten minutes at the head, then a clean stop.

| | |
| --- | ---: |
| Kills, blocks lost | 12, 0 |
| Blocks replayed from history per restart | 13 to 57 (318 in all) |
| Slowest restart | 1.3 s |
| Sync including the restarts | 43.3 blocks/s, 0.72 MiB per block |
| Block 201,727 against the follower and against Kenobi | identical |
| At the head, 300 blocks | 0.89 MiB per block, state commit 2.9 ms |
| The stock follower at the head, same evening | 14.0 MiB per block, state commit 38 ms |
| Restart after the clean stop | 0.3 s, nothing replayed |

The at-head figure is higher than the sync figure because `history.redb`
doubled its file from 0.84 to 1.68 GiB during this run, and with it its own
saved allocator state.

The Kenobi follower on rogue-one runs this way since 2026-11-27 22:41 UTC
(image `sha-618592e`, `--state-durable-every 64`), on the same state file
it wrote 14.0 MiB per block to before. Over 600 blocks with nothing else
running on the machine it wrote 0.77 MiB per block (0.82 MiB per block
reached the device, all processes included), with a mean state commit of
3.6 ms, level with Kenobi throughout. Over the first night (11,700 blocks,
to 2026-11-28 05:32 UTC) it wrote 0.87 MiB per block, the start included,
and 0.77 to 0.84 MiB per block in each of the last six ten-minute
intervals, with a mean state commit of 1.7 to 3.2 ms, and at each of 40
readings it was at Kenobi's height or one block below. Ten read calls at one block (block
by number, logs, balance, entity count, entity queries with a limit and an
offset) answered identically on it and on Kenobi.

What it costs:

- **The producer depends on the replay.** All the blocks above the last
  durable state commit, except possibly the last, were served. A producer
  that came back at the checkpoint and simply continued would sign other
  blocks at those heights. It therefore replays first, and refuses to start
  if a block cannot be executed again. The test
  `without_the_replay_a_killed_producer_signs_a_served_height_again` shows
  the failure that the replay prevents.
- **`history.redb` is the only durable record of the newest blocks.** The
  replay goes as far as the history goes. A producer whose history file is
  older than what it served (restored from a backup while `node.redb` was
  kept, for example) replays to the end of that file and produces from
  there, over heights it had served. With every commit durable the same
  mismatch stops the node, because the body of the state head is missing.
  Restoring both files from an older backup has this effect already today.
- **A body above the state head is adopted, not an orphan.** With every
  commit durable, such a body belongs to a block that was never published
  and the producer builds another one at its height
  ([proposer spec](signed-proposer-v1.md)). That rule cannot hold here, and
  does not: this is the one place where the node behaves differently.
- **The state file remembers.** Before its first non-durable commit the
  store durably marks the file (`store/shared_durability`). A node replays
  whenever the mark is there, whatever its flags. A node started with N = 1
  again replays once more and removes the mark.
- **Older binaries.** A binary without the replay (0.1.0-alpha.9 and
  earlier) must not open such a file as a producer after an unclean stop:
  it would sign over served heights. After a clean stop any binary may open
  it. A follower on an old binary is safe either way: it fetches the blocks
  from its peer.
- **N is at most the state window.** The bodies to replay must still be in
  `history.redb`, and `--body-retention window` deletes them below the
  window. The flag is refused above the window, and above 1,024; the
  default is the window when that is below 64 (a node with
  `--state-retention 8` commits durably every 8 blocks).
- **In-process recovery.** After an I/O error the store reopens at its last
  durable commit, which is older than what the engine holds. The engine
  refuses that ("unexpected head"), the node stays fenced, and a restart
  replays. Nothing continues on a state it cannot account for.
- **The checkpoint still costs 13 MiB**, and grows with the file. Per block
  it is divided by N.

### 2. Quick repair off (rejected)

`ARKIV_STATE_QUICK_REPAIR=0` (a measurement switch, not a flag). Commits
stop saving the allocator state. Two-phase commit stays on
(`ARKIV_STATE_TWO_PHASE`, default 1), so a committed root never depends on
page checksums.

| | |
| --- | ---: |
| Written per block | 0.74 MiB |
| Sync | 32.0 blocks/s |
| State commit, mean | 12.2 ms |
| Restart after `kill -9`, page cache dropped | 3,464 s (58 min) |
| Read during that restart | about 285 GiB, 2.5 times the file |
| Restart after SIGTERM | 0.4 s |

The price is redb's full repair after every unclean stop: it verifies and
walks the whole file before the node answers anything, and the time grows
with the file. It also needs the clean close that this work added: before
it, the node exited on SIGTERM without closing its databases, which with
quick repair off would have meant a full repair on every restart.

One-phase commit was not measured. redb documents it as open to a crafted
partial commit by whoever controls the data written, and a node stores data
that its users choose.

### 3. redb saves only the regions that changed (prototype, not adopted)

<a id="what-redb-saves"></a>
The counter above says what a smarter save could do, with every state
commit still durable and the restart still instant:

| redb change | Allocator state written per commit | Total per block |
| --- | ---: | ---: |
| None (redb 4.3.0 to 4.6.0) | 6.75 MiB, in 512 KiB pages 13.5 MiB | 13.8 MiB (measured) |
| Rewrite only the regions that changed | 0.72 MiB, in 512 KiB pages 1.4 MiB | 2.08 MiB (measured, prototype) |
| Rewrite only the 4 KiB pages that changed | 0.15 MiB | about 0.6 MiB (estimate, not built) |

The first change was built as a patch to redb 4.3.0,
[`proposals/redb-changed-regions.patch`](proposals/redb-changed-regions.patch)
(304 added lines in `transactions.rs`, `page_manager.rs` and
`table_tree.rs`). A durable commit keeps the `allocator_state` table
instead of deleting and rebuilding it, and rewrites only the entries of
regions whose state is not what it expects. The node code is unchanged and
runs with its default settings (N = 1, quick repair on):

| With the patched redb | Unpatched | Patched |
| --- | ---: | ---: |
| Written per block | 13.84 MiB | 2.08 MiB |
| Sync | 20.3 blocks/s | 26.7 blocks/s |
| State commit, mean | 32.4 ms | 20.6 ms |
| Regions rewritten per commit | 27 of 27 | 2.85 of 27 |
| Restart after `kill -9` | 1.5 s | 0.4 s, nothing lost |
| redb's own tests (lib and integration) | | 424 pass |
| Our store and node tests against it | | 633 pass |

The whole way with the patched redb, as for option 1: synced 36,103 blocks
to the head while being killed with `kill -9` at eight random moments
(restart in at most 0.7 s, so none needed redb's full repair; no block
lost), 2.28 MiB per block; block 203,844 identical to the
follower's and Kenobi's; five minutes at the head at 2.28 MiB per block;
clean stop and restart in 0.3 s.

What made it work is not obvious from the counter. redb frees a replaced
system page one commit later, so rewriting a region's entry changes, one
commit later, the region its old 512 KiB page was in. Compared naively
against the last saved bytes, every region then looks changed at every
commit (a first version of the patch rewrote 27 of 27). The patch compares
against the saved state with the frees it recorded already applied.

Why it is not adopted:

- **A leak after a crash.** A region that is left alone keeps, in the
  table, the system pages that were freed from it since its entry was last
  written: the table shows a superset of its real allocations. That is safe
  to load, since nothing in use is ever seen as free, but after a crash
  those pages stay allocated and the prototype never finds them again. How
  much that is was not measured. A finished version has to keep their free
  records alive or repair them at open.
- **It is a change to the commit path of the storage engine**, one night
  old. Carrying a patched redb means owning that; the alternative is to
  propose it upstream. redb 4.6.0 (2026-11-13) still saves every region.
- It writes three times what option 1 writes, and does not speed sync up as
  much, because every commit still syncs twice.

What it has that option 1 lacks: the node's durability rule does not
change at all, and it is the only option that also bounds the same cost in
`history.redb` once that file is larger than one region. For the state
file the two do not add up: with both, N = 64 wrote 0.68 MiB per block,
the same as option 1 alone, because after 64 blocks nearly every region
has changed.

The third row of the first table (4 KiB pieces instead of whole regions)
needs a new layout of the table and was not tried.

## State layout 3 at Kenobi's size

Measured on 2026-11-30 on rogue-one, with main at `30796ab`.

- **Layout 3:** a rehearsal of Kenobi's genesis, built from the same
  Sourcify stream (16,767,511 records) with its own run ID and a throwaway
  proposer, so it is not a chain. A producer ran on it on loopback, and a
  full node installed from a snapshot of it synced its blocks.
- **Layout 2, measured again the same day:** the snapshot of Kenobi at
  block 167,734, installed with 0.1.0-alpha.11 and synced over 20,000 real
  Kenobi blocks from the mirror's public endpoint.
- **Traffic.** Kenobi's blocks could not be replayed on the rehearsal (it is
  another chain), so its traffic was imitated: transactions that create
  contract records with the attributes of real ones, read from the dataset,
  each usually followed by a record with one indexed hash and 4.5 KiB of
  content (`scripts/soak/mirror.ts`). Kenobi's own traffic is sparse: in
  the measured windows one block in 17 to 47 is not empty and holds 2.2 to
  3.5 records of about 9 KiB each; over the chain's life it is 0.17 records
  per block.

### Building and starting

| | Layout 2 | Layout 3 |
| --- | ---: | ---: |
| `genesis stream-build` | 5 h 47 min | 2 h 38 min |
| Of it, building the indexes | 4 h 14 min | 1 h 12 min |
| Peak memory of the build | 395 MiB | 389 MiB |
| State file | 106 GiB | 82.3 GiB |
| Stored objects | 138.6 million | 24.6 million |
| redb regions | 27 | 21 |
| First start of the producer, until it serves | about 1.5 h | 50 min |
| `snapshot create`, `snapshot install` | 135 s, 131 s | 124 s, 112 s |

The layout-2 file is the snapshot's, after 167,734 blocks; the layout-3
file is the one the build left. The first start adopts the built state:
its verification walk took 5.9 minutes and the collector's first count
17.6 minutes (24,595,126 objects, 48.6 GiB); the rest is four passes over
the 42 GiB stream. The full node on layout 3 reached the producer's head
with the same block hash and state root.

### What a block writes to the state file

From a system-call trace of a full node while it syncs
(`scripts/state-write-trace.py`). A page is counted once between two syncs
of the file: redb writes a saved allocator page up to three times within one
commit and reuses pages across the 63 non-durable commits between two
durable ones, so the bytes in write calls are 2.3 to 2.7 times these.

| | Layout 2 | Layout 3 |
| --- | ---: | ---: |
| Saved allocator state per durable commit | 13.25 MiB | 10.25 MiB |
| The same per block, at one durable commit in 64 | 0.21 MiB | 0.16 MiB |
| Tree pages per record, at Kenobi's rate | 2.5 MiB (1.8 to 3.4 in seven windows) | 2.7 MiB |
| Tree pages per block that is not empty | 7.1 MiB (2.8 records) | 8.6 MiB (3.2 records) |
| Tree pages per record, 1.8 records in every block | not measured | 2.4 MiB |
| Tree objects written per record | 101 to 124 (25 to 29 KiB) | 126 (49 KiB) |
| Pages per tree object written | 21 to 26 KiB | 20 to 22 KiB |

- **A record costs the same to write in both layouts**, about 2.5 MiB of
  pages, half when it is written and half when its predecessors are
  collected 256 blocks later (layout 3 at Kenobi's rate: 4.3 MiB per
  transaction when written, 4.4 MiB when collected; a window with
  collection only wrote as much as the inserts had).
- **Why layout 3 does not help here.** At this size it writes as many tree
  objects per record as layout 2: about six per index entry in both, by the
  counts above. The maps are deep (582 million posting entries in the
  dataset), an update rewrites one node per level, and most levels are
  branch nodes, which layout 3 kept. Buckets replaced the leaves: 82% fewer
  objects are stored, but a path lost only its last node or two. In the
  load benchmark, at 136,000 records, paths are short and the same change
  halves the objects per block.
- **What sets the cost** is the store, not the layout: each object written
  costs 20 to 26 KiB of pages, five or six pages, whatever its size.
  Objects are keyed by their hash, so each lands on a page of its own and
  dirties the branch page above it, when written and again when deleted
  ([load benchmark](golem-db-load-benchmark.md#what-a-commit-writes)).
- **The records differ.** The imitated ones are 56% to 59% contracts,
  Kenobi's 41%, so they carry about a fifth more index entries each (18
  against 15, estimated from the attribute lists). Per index entry layout 3
  may write a tenth less; that is within the spread of the layout-2 windows.
  The imitated records also belong to a new owner and expire, where the
  mirror's belong to the dataset's owner and are permanent.

### The node as a whole

Bytes from `/proc/PID/io`, as in the rest of this page.

| Full node syncing | Layout 2 | Layout 3 |
| --- | ---: | ---: |
| Records per block in the window | 0.047 to 0.21 | 0.046 |
| Written per block | 0.64 to 0.87 MiB | 0.50 MiB |
| At 0.047 records per block: allocator state, tree pages, history (trace) | 0.21, 0.16, 0.28 MiB | 0.17, 0.13, 0.14 MiB |
| State commit, mean, under the trace | 7.2 ms | 5.1 ms |
| Blocks per second, under the trace | 44 | 58 |

The history figures are not comparable: Kenobi's `history.redb` was
0.84 GiB, the rehearsal's 36 MiB. With the same history the two layouts
differ by the allocator state, 0.05 MiB per block.

| Producer on layout 3, at 2 s blocks | Written per block | State commit, mean |
| --- | ---: | ---: |
| Empty blocks (300) | 0.25 MiB | 1.8 ms |
| Kenobi's rate: 3.4 records every 59 blocks (1,600 blocks) | 0.43 MiB | 2.6 ms |
| 1.8 records in every block (900 blocks) | 5.5 MiB | 134 ms |

At the head a durable commit comes every 128 s and the kernel writes dirty
pages in between, so a page can reach the disk more than once: the producer
wrote about 3 MiB per record by this count. The 134 ms were measured with a
page cache that the layout-2 install had partly emptied, so they are an
upper figure. There is no layout-2 producer to compare with: Kenobi's
proposer key signs only on Kenobi.

For Kenobi this means about the same write volume after the rebuild as
before: at 0.17 records per block, 0.6 to 0.7 MiB of state per block in
either layout (26 to 30 GiB a day), plus the history.

### Reads at this size

The same reads on the layout-2 copy (Kenobi's data at block 188,214) and on
the layout-3 node (the same dataset and 1,750 imitated records), p50 of 20
after a first pass, through the SDK (`scripts/soak/sourcify-reads.ts`). The
SDK adds the record kind to every query, so each count is an AND.

| Read | Rows | Layout 2 | Layout 3 |
| --- | ---: | ---: | ---: |
| One contract by key | 1 | 0.67 ms | 0.73 ms |
| Count: `language = Vyper` | 5,800 | 122 ms | 5.1 ms |
| Count: `language = Vyper AND evmversion = paris` | 315 | 79 ms | 3.2 ms |
| Count: `compilerversion = 0.8.17… AND match = exact_match` | 72,000 | 1,731 ms | 144 ms |
| Count: `evmversion = paris AND optimizer = true` | 165,000 | 3,316 ms | 263 ms |
| Count: `matchid` in a window of 50,000 | 5,500 | 63 ms | 8.0 ms |
| Count: `language = Vyper AND matchid` in a window of 5,000,000 | 276 | 541 ms | 525 ms |
| Page of 100: `language = Vyper` | 100 | 4.9 ms | 4.8 ms |
| Page of 100: `evmversion = paris AND optimizer = true` | 100 | 4.8 ms | 4.7 ms |

Counts over terms are 8 to 25 times faster. The count that combines a term
with a wide range, the pages of 100 and the single record did not change.
Two reads fail the same way on both:
`language = Solidity AND match = match` exhausts the read budget, and a
count over a `matchid` window of 5,000,000 does not answer within the
client's 10 s.

### Not covered

- A transaction of ten contracts and their companions (about 75 KiB) was
  refused by the rehearsal producer with `Execution error`, so there is no
  phase heavier than 1.8 records per block. Why was not looked into.
- A kill and replay on layout 3 at this size. The replay does not depend on
  the layout and has its tests; it was run at this size on layout 2 only.
- The databases were deleted after the measurements. The scripts, logs and
  per-commit tables are on the measuring machine (`~/scx1332/l3-rehearsal`).

## History and headers as logs

Measured on 2026-12-08 on rogue-one (ext4 on `/dev/md2`), on a local
chain, with the 0.2.0-alpha.2 release binary against this build (release
profile). The history (`history/`) and the light node's headers
(`headers/`) are append-only logs since then
([design](proposals/2026-12-08-append-only-history.md)).

Method: one chain of a producer of this build at a 500 ms block period;
followers of both versions side by side (a light node and a full node
syncing from the public `GET blocks`, `--state-retention 256`), each under
its own `strace -f -ttt -y -e trace=pwrite64,write,pwritev,fsync,fdatasync`.
5,000 empty blocks were produced first (paused, one block per `control
step`) and synced from genesis; then 120 blocks at the head (the "small"
window); then about 2,600 transactions of 120 KiB from eight senders until
the producer's history held 300 MiB, which the followers synced; then 120
more blocks at the head (the "large" window). Per block, for the files of
the store only: bytes in write calls; bytes of distinct 4 KiB pages written
between two syncs of a file (each page counted once between syncs, the
method of `scripts/state-write-trace.py`); `fsync` and `fdatasync` calls;
and, for the light nodes, whose only files are the store, `write_bytes` of
`/proc/PID/io`. A call another thread interrupted is joined again before it
is counted. The producer of 0.2.0-alpha.2 was measured the same way on a
chain of its own (5,000 blocks, 120 at the head). Scripts:
`~/scx1332/wal-work/tools/measure.py`, `trace.py` and `producer.py` on the
measuring machine.

| Per block at the head | 0.2.0-alpha.2 | this build |
| --- | ---: | ---: |
| Light node: syncs | 2 | 1 |
| Light node: bytes in write calls | 74,402 | 312 |
| Light node: pages written | 81,954 | 4,471 |
| Light node: `/proc/PID/io` `write_bytes` | 81,954 | 4,506 |
| Full node, history of 8 MiB / 4 MiB: syncs | 4 | 1 |
| Full node, same: bytes in write calls | 121,190 | 376 |
| Full node, same: pages written | 136,294 | 4,506 |
| Full node, history of 504 MiB / 303 MiB: syncs | 4 | 1 |
| Full node, same: bytes in write calls | 467,985 | 376 |
| Full node, same: pages written | 477,901 | 4,506 |
| Producer, small history: syncs | 2 | 1 |
| Producer, same: bytes in write calls | 66,620 | 376 |
| Producer, same: pages written | 74,172 | 4,540 |
| Producer, history of 302 MiB: pages written | not measured | 4,540 |

- **The cost no longer grows with the store.** The 0.2.0-alpha.2 full node
  wrote 3.5 times as much per block with a 504 MiB `history.redb` as with an
  8 MiB one (the same 300 MiB of bodies took 504 MiB of redb file and
  303 MiB of log). This build wrote the same at both sizes.
- **What a block writes now.** A full node or a producer appends one record
  of 360 bytes for an empty block (a 24-byte frame, height, body reference
  and the 292-byte body, which holds the certificate) and one 16-byte index
  row, and syncs once. A light node at the head appends 296 bytes (the
  257-byte certificate, the observed height, counts and the frame) and a
  16-byte row. The pages a sync writes are the segment's tail page, sometimes
  two, about 4.5 KB: the floor for one synced append per block on a 4 KiB
  page file system.
- **A follower syncs once per block**, where 0.2.0-alpha.2 made two redb
  commits (the observed certificate and the body, two syncs each). The
  certificate it observes is no longer written when its block follows in
  the same poll.
- Not in these numbers: the file system's journal. A sync of a file whose
  length changed writes a journal commit; the log writes zeros 1 MiB ahead
  of its tail so that a sync after an append changes no length (once per
  MiB it does). redb rewrote pages in place and grew its file in steps.

Size of a light node's store per header after a sync from genesis (store
size divided by heights; "used" leaves out the zeros written ahead of the
tail):

| Headers | 0.2.0-alpha.2, apparent / allocated | this build, apparent / used |
| ---: | ---: | ---: |
| 5,000 | 1,685 / 915 B | 435 / 274 B |
| 50,000 | 1,347 / 868 B | 289 / 274 B |

A signed header certificate is 257 bytes; the rest is the 16-byte index row
and the record frames, one per 64 headers. (The 863 bytes per header of
the standing light node, measured on 2026-12-03 after a sync from genesis,
are the redb figure on Kenobi's longer chain.)

On the Kenobi chain itself, with the journal counted (the same day): a
light node of each version synced the chain from genesis (347,000 headers,
read-only) with its run directory on an ext4 file system of its own, a
2 GiB image on a loop device, and the sectors written to that device were
read from `/sys/block/loopN/stat` over 180 s (90 blocks) at the head. That
counts what reaches the device, the file system's journal included.

| Light node at the head of Kenobi | 0.2.0-alpha.2 | this build |
| --- | ---: | ---: |
| Bytes to the device per block | 168,073 | 8,738 |
| Write requests per block | 27.7 | 2.7 |
| Store after the sync from genesis | 539 MB, 1,553 B per header | 95.7 MB, 276 B per header |

- With the journal a block costs about two 4 KiB writes instead of one:
  the tail page and, for most syncs, a journal block.
- **`write_bytes` of `/proc/PID/io` is not usable for this on a long
  log on this kernel (7.0).** For the same 90 blocks it reported 131,391
  bytes per block for this build, 128 KiB more than the device saw. The
  1 MiB of zeros written ahead of the tail leaves large folios in the page
  cache, and the kernel accounts a whole folio when a small write dirties
  it again, while only the changed blocks are written. On the short local
  chain above the two agree (4,506 against 4,471).
- The sync from genesis took as long as before (the peer's 64 headers per
  request set it), and the store's own counter of bytes written was twice
  the store's size (records and the zeros ahead of them).

Open time does not depend on the length of the store: a log of 5,000,000
header-sized records (1,488 MiB, written in 90 s on the same disk) opened in
0.6 ms after a clean close and in 29.6 ms after a simulated kill that left
4,000 records after the last checkpoint to read again (`cargo test
--release -p arkiv-node --lib -- --ignored open_time`).

Crash tests:

- `appendlog::tests`: a segment cut at every byte offset of its last three
  records (unsynced when the process died), and zeroed from every offset
  (a power cut that kept the file's length), reopens with every record
  before the cut and none from it on, and takes new records; damage before
  synced records refuses the open and cuts nothing; failed writes and syncs
  (lost or kept) fence the log until it settles its tail.
- `tests/signed_history.rs`: a body whose sync failed, cut at every byte,
  reopens with every earlier block and takes the block again; a light
  catalog survives a power cut after every acknowledged poll; the redb
  history's fault cases (write lost, written but unacknowledged, failed
  recovery, read failure before the write) against injected faults.
- `scripts/state-durable-every-smoke.py` (`ROUNDS=15`): a producer at 50 ms
  blocks, a full follower and a light client, killed with SIGKILL in 16
  rounds (one at block 5) and restarted: the producer replayed 241 blocks
  and the follower 313 from the history, the 9 producer restarts kept the
  blocks served at their heights, all 45 transactions the producer answered
  as included before a kill were included at the same heights after it, and
  the light client came back at least at its head after each of its 6 kills.

## Store format 3 (measured)

Measured on 2026-12-08 on rogue-one, the same machine and method as the
[write order proposal](proposals/2026-12-08-state-store-write-order.md#method):
golem-db's load benchmark at the kit's `BENCH_REV`, scenario `arkiv-10k`
(8,000 fill blocks of 17 creates, then 2,000 mixed blocks of 26
operations; window 1,000 commits, collection on), every commit durable
(the adapter's default), object cache 256 MiB, in an 8 GiB memory scope
without swap, the database on a loop device of its own
(`scripts/write-order/run.sh`, `analyze.py`). Three runs back to back, so
their times compare with each other (not with older pages): store format 3
as built (this tree), and on the binary the proposal measured (engine
`64faaf3` with the prototype) the prototype (`ARKIV_STATE_WRITE_ORDER=1`)
and store format 2 (reference counts, objects by hash). Page writes are
deterministic: this run of the prototype binary repeats the proposal's
runs to the last digit (its table's 256 and 627 come from a second binary
that also stored a 4-byte length per object: 255.96 and 626.77). Every
query of the three runs matched and returned the same records (30 of 30).

Per commit (means):

| | Format 2 | Prototype | **Format 3** | Proposal's estimate for format 3 |
| --- | ---: | ---: | ---: | ---: |
| Fill: page writes | 1,796.2 | 255.4 | **262.9** | about 260 (+4) |
| Fill: bytes written by the store | 7.50 MiB | 1.25 MiB | **1.32 MiB** | |
| Fill: bytes to the device | 7.22 MiB | 1.23 MiB | **1.29 MiB** | |
| Fill: device bytes per payload byte | 56.9 | 9.7 | **10.2** | |
| Fill: objects stored / deleted | 283.9 / 227.0 | 283.9 / 227.0 | **301.9 / 242.7** | |
| Fill: operations per second | 303 | 633 | **697** | |
| Fill: block p50 / p99 | 57.1 / 75.9 ms | 24.6 / 44.8 ms | **22.1 / 43.2 ms** | |
| Fill: commit p50 / p99 | 50.5 / 69.1 ms | 18.2 / 38.5 ms | **16.1 / 37.4 ms** | |
| Mixed: page writes | 3,967.5 | 626.3 | **656.9** | about 650 (+23) |
| Mixed: bytes written by the store | 16.36 MiB | 2.84 MiB | **3.15 MiB** | |
| Mixed: bytes to the device | 14.66 MiB | 2.50 MiB | **2.90 MiB** | |
| Mixed: device bytes per payload byte | 116.5 | 19.9 | **23.0** | |
| Mixed: objects stored / deleted | 595.5 / 433.9 | 595.5 / 433.9 | **652.3 / 470.7** | |
| Mixed: operations per second | 240 | 558 | **669** | |
| Mixed: block p50 / p99 | 109.6 / 133.0 ms | 45.6 / 64.6 ms | **38.1 / 51.1 ms** | |
| Mixed: commit p50 / p99 | 96.6 / 119.0 ms | 32.4 / 51.7 ms | **25.2 / 39.3 ms** | |
| File length after the fill / at the end | 2.0 / 4.0 GiB | 2.8 / 2.8 GiB | **2.0 / 4.0 GiB** | |
| Database directory at the end (`du`) | 2.73 GB | 2.97 GB | **2.61 GB** | |

- **Format 3 writes 6.8 times fewer pages than format 2 in the fill and 6.0
  times fewer in the mixed phase**, and runs 2.3 and 2.8 times as many
  operations per second. Against the prototype it writes 2.9% and 4.9%
  more pages, close to the proposal's estimate of what no sharing and the
  locators would add: it stores every reference (18 objects a commit more
  in the fill, 56 in the mixed phase, the repeats the prototype shared)
  and 8 bytes per reference in each stored form (object bytes 290 KB
  against 262 KB a fill commit, 619 KB against 492 KB a mixed one).
- **It is faster than the prototype** (10% more operations per second in
  the fill, 20% in the mixed phase): the prototype kept a map of every
  object id in memory and counted references; format 3 finds what died by
  the release walk over paths the commit has just loaded (279 objects a
  fill commit and 650 a mixed one, all listed, none from the release list
  in this workload) and keeps nothing per object.
- **Collection keeps up** with a window of 1,000: at the end 1,001 dead
  lists hold 293,398 objects after the fill and 652,934 after the mixed
  phase, which is the window's worth of deaths, and every list older than
  the window was deleted.
- The file length is format 2's (2.0 GiB after the fill, 4.0 at the end);
  the prototype's was 2.8 GiB throughout. The directory holds 2.61 GB at the
  end against 2.73 GB for format 2.

Times vary by 5% to 25% between runs of one build (earlier pages); these
three ran one after the other on a machine with two node containers, a
ClickHouse and an indexer stack running.

At scale (`scripts/write-order/scale-2m.toml`, the proposal's
[scale run](proposals/2026-12-08-state-store-write-order.md#scale): records
of 1 to 4 KiB, a window of 256, filled in blocks of 2,000 creates to 0.5, 1
and 2 million records with 600 blocks of 17 creates after each, of which the
last 300 are measured, and 400 mixed blocks at 2 million, the last 350
measured). Format 3 ran alone on the same loop device; the format 2 and
prototype columns are the proposal's runs, which ran side by side, so only
their page counts compare with format 3's, not their times. Every query
matched and returned the same records in the three runs (15 of 15).

Per commit of 17 creates (26 operations in the mixed window):

| | 0.5 M records | 1 M | 2 M | 2 M, mixed |
| --- | ---: | ---: | ---: | ---: |
| Format 2 and prototype: objects stored / deleted | 335 / 311 | 330 / 319 | 426 / 404 | 885 / 602 |
| Format 3: objects stored / deleted | 353 / 329 | 348 / 337 | 458 / 436 | 1,013 / 673 |
| Format 2: page writes | 2,453 | 2,598 | 3,468 | 6,231 |
| Prototype: page writes | 395 | 435 | 451 | 896 |
| **Format 3: page writes** | **401** | **460** | **457** | **994** |
| Format 3: page writes per object | 1.14 | 1.32 | 1.00 | 0.98 |
| Format 2 / format 3 | 6.1 | 5.6 | 7.6 | 6.3 |
| Format 3: bytes written (store) | 2.06 MiB | 2.54 MiB | 3.28 MiB | 5.38 MiB |
| Format 3: bytes to the device | 1.88 MiB | 2.36 MiB | 3.24 MiB | 4.74 MiB |
| Format 3: block p50 / p99 | 28 / 51 ms | 36 / 52 ms | 30 / 54 ms | 52 / 75 ms |
| File length: format 2 / format 3 | 6.0 / 4.0 GiB | 8.0 / 6.0 GiB | 14.0 / 12.0 GiB | 14.0 / 12.0 GiB |

The fills, per block of 2,000 creates:

| | 0 → 0.5 M | 0.5 → 1 M | 1 → 2 M |
| --- | ---: | ---: | ---: |
| Format 2: page writes | 27,945 | 55,611 | 97,131 |
| Prototype: page writes | 3,861 | 4,124 | 10,275 |
| **Format 3: page writes** | **3,847** | **4,101** | **9,966** |
| Format 3: bytes written | 16.4 MiB | 17.7 MiB | 41.3 MiB |
| Format 3: block p50 | 0.83 s | 0.90 s | 1.08 s |

At the end the database directory held 11.8 GB (the prototype's 11.8, format
2's 14.2). Format 3 stays within 1% to 6% of the prototype's page writes in
the 17-create windows and 11% above it in the mixed window, where the
existence postings every record shares are stored once per term (14% more
objects); its fills write 0.4% to 3% fewer pages than the prototype's
(whose binary also stored a 4-byte length per object). The cost per object
does not grow with the table (1.0 to 1.3 page writes), as the prototype
showed.

The main chain's size (16.8 million records, 82 GiB) was not measured
under imitated traffic with format 3:
`scripts/write-order/main-chain-prefill.sh` builds its prefill and runs a
producer under the imitated traffic of 2026-11-30 (ready to run; several
hours and about 160 GB of disk).

### At Kenobi's size, first trace

Kenobi was rebuilt on 0.3.0-alpha.1 on 2026-12-08 and the follower on the
measuring machine runs a copy of its files since 2026-12-09 (a full node,
`--state-retention 1800`, a durable state commit every 64 blocks; state
file 76.7 GB, 71.4 GiB, 24.8 million objects, against 89.6 GB in the old
format on the same follower). A system-call trace of the follower at the
head for 211 s (`scripts/state-write-trace.py`, pages counted once between
two syncs) holds one whole durable commit of 64 blocks, in which the chain
wrote about 680 tree objects (10.6 per block, 5.9 KiB of objects per
block):

| Per durable commit of 64 blocks | Layout 3, store format 2 (2026-11-30) | Store format 3 |
| --- | ---: | ---: |
| Tree pages | not comparable (other traffic) | 1.37 MiB (333 pages of 4 KiB and a few larger) |
| Tree pages per object written | 10 to 11 KiB when written, as much again when collected | 2.1 KiB, deletes not included |
| Regions of 4 GiB the tree pages fell in | nearly all | 3 of 18 |
| redb's saved allocator state | 10.25 MiB | 8.75 MiB (18 regions) |
| History per block | 0.14 MiB | 0.010 MiB |

- **Deletes are not in this figure.** The follower keeps 1,800 blocks and
  had started from the copy minutes before, so its collector deleted
  nothing during the trace. The second trace below has them.
- **The saved allocator state is now 86% of what the state file writes**
  (8.75 of 10.1 MiB per durable commit). It is one 512 KiB page per 4 GiB
  region of the file, rewritten whole by every durable commit whatever
  changed.
- **The tree pages of the commit fell in 3 of the 18 regions**: 317 of 333
  in the region at the end of the file, where a commit's objects are
  appended. In the old format nearly every region changed within 64 blocks,
  which is why saving only the changed regions did not help beside
  `--state-durable-every 64`
  ([option 3](#3-redb-saves-only-the-regions-that-changed-prototype-not-adopted)).
  It should help now.
- The start of both nodes logged `StorageUnavailable` every 50 ms for the
  three minutes the peer was down (2,200 lines on the follower): the peer's
  answer, not a local failure.

**With deletes** (the same follower an hour later, its collector deleting
again; 300 s, 150 blocks, in which 1,137 objects were written, 1,130 died
and 1,617 were deleted). Three durable commits ended in the trace:

| Durable commit ending at block | Tree pages | In regions (of 18) | Saved allocator state |
| ---: | ---: | ---: | ---: |
| 18,868 | 1.54 MiB (394 pages) | 3 | 8.75 MiB |
| 18,932 | 1.43 MiB (366 pages) | 2 | 8.75 MiB |
| 18,996 | 2.55 MiB (648 pages) | 3 | 8.75 MiB |

- **5.0 KiB of tree pages per object written, deletes included** (5.5 MiB
  for 1,137 objects written and 1,617 deleted; 2.0 KiB per object written
  or deleted). The old format wrote 20 to 22 KiB per object, half when it
  was written and half when it was collected: about four times more. The
  proposal had estimated three to four times at this size.
- Per block: 0.037 MiB of tree pages, 0.175 MiB of saved allocator state
  (83% of the state file's writes), 0.008 MiB of history.
- **The pages written stay in two or three regions with deletes too**: a
  leaf that loses an object is written again at a new place, near the end
  of the file or in the first region. What the trace cannot show is where
  the replaced pages were freed: a freed page changes the allocator state
  of the region it was in, and the leaves of old objects are spread over
  the file. How many regions' state a durable commit changes therefore
  needs redb's own count, not this trace.

## What was added

- `RedbConfig::durable_every`, `RedbConfig::two_phase_commit`,
  `RedbStore::checkpoint`, `close`, `shared_durability`,
  `clear_shared_durability` (`arkiv-db-redb`).
- `Host::replay_history` (`arkiv-node`), called at start for a marked state
  file, by the producer and by full nodes.
- `--state-durable-every N` on `arkiv-proposer producer` and `full`
  (default 64 since 0.1.0-alpha.11).
- The node closes its databases on SIGTERM and SIGINT. A start that takes a
  second or more to open a database logs `store_open` with the time and
  whether redb repaired.

Tests:

- `crates/arkiv-db-redb/tests/it/checkpoint.rs`: after every commit, the
  image a power cut would leave (synced data only, all unsynced writes, and
  torn subsets of them) reopens at the last durable commit, complete, with
  every later commit absent; `checkpoint` and `close`; the mark.
- `crates/arkiv-node/tests/signed_checkpoint.rs`: a killed producer and a
  killed follower replay to the head they had, with the same blocks; the
  producer's next block extends the chain for a follower that never
  stopped; without the replay the follower reports a chain conflict.
- `scripts/state-durable-every-smoke.py`: real processes, a producer at
  50 ms blocks and a follower on the default setting, a `kill -9` a few
  blocks after genesis and eight more rounds, then a clean stop, then a
  restart with `--state-durable-every 1`.

## Not solved

- **`history.redb`** (solved since 0.2.0-alpha.2). A follower wrote about
  0.25 MiB per block to it while the file was 0.84 GiB (a system-call trace
  of 20 blocks), most of it the same saved allocator state, in two commits
  per block, and the cost grew with the file. The history and the light
  node's headers are append-only logs now: one record and one sync per
  block, a cost that does not depend on the size of the store
  ([below](#history-and-headers-as-logs)).
- **The pages written per record** (solved in part since 0.3.0-alpha.1).
  They were about 2.5 MiB at Kenobi's size in layouts 2 and 3, some five
  pages for each tree object written
  ([above](#what-a-block-writes-to-the-state-file)). Store format 3 keeps
  objects in the order they are written
  ([measured](#store-format-3-measured)): about one page per object in the
  load benchmark and half a page per object written on the follower of
  Kenobi, before deletes
  ([first trace](#at-kenobis-size-first-trace)). Storing several branch
  levels as one object was measured and dropped
  ([proposal](proposals/2026-12-08-state-store-write-order.md#a-several-tree-levels-per-stored-object)).
- **redb's saved allocator state**, 8.75 MiB per durable commit at
  Kenobi's size, is now the largest part of what the state file writes.
  This and the other open items are in the
  [follow-ups](write-amplification-followups.md).
- A producer was tested as local processes and in unit tests, not on a
  chain of Kenobi's size. Kenobi itself was not touched; it is a test
  chain, and its run on 0.1.0-alpha.11 is that test.

## Reproducing

`scripts/state-write-volume.sh` (its header lists what it needs) runs a
second full node on a fresh `snapshot install` of a snapshot, syncing from a
local full node, with `/proc/PID/io` for bytes and the node's own metrics
for commit times. `run` gave the rows of the tables above, `torture` the
whole-way runs. The counter build of redb is a 60-line measurement patch
to `try_save_allocator_state` and is not in the repository; the prototype
of option 3 is (`docs/proposals/redb-changed-regions.patch`; build the
node with `--config 'patch.crates-io.redb.path="<patched redb 4.3.0>"'`).
The raw results are on the measuring machine (`~/scx1332/wv-test/out`).

The layout-3 section used, besides that script's method:
`scripts/state-write-trace.py` on an `strace` of the node for the bytes per
durable commit, `scripts/soak/mirror.ts` for the imitated traffic (it sends
transactions: a test node only) and `scripts/soak/sourcify-reads.ts` for
the reads.
