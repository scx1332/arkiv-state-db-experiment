# Proposal: state objects in write order, collected by dead lists

Status: step 1 of [the order of work](#what-to-build-and-in-which-order)
is built (store format 3, 2026-12-08), as specified below with the
[corrections](#corrections-from-the-implementation) the implementation
made; the measurement prototype (`ARKIV_STATE_WRITE_ORDER`) is gone, and
its figures in [Results](#results) are kept as measured. The real format's
measurements are in [state write
volume](../state-write-volume.md#store-format-3-measured). Steps 2 to 4 are
not built. Steps 2 and 3 of the write-amplification plan (step 1 was the
[append-only history](2026-12-08-append-only-history.md)). Every chain
starts again from genesis (decided 2026-12-08), so a new store format is
allowed. This proposal keeps the state root, the tree shape and the proofs.

## Summary

**Recommendation.** Store each state object under a number taken in the
order the commit writes it (a *locator*) instead of under its hash; parents
carry their children's locators next to the hashes; every reference gets
its own copy (no deduplication); and the collector keeps, per commit, a
list of the locators that left the head, deleted once the horizon passes,
instead of reference counts and rows keyed by hash. The canonical node
bytes, the state root and the proofs do not change. Build it inside redb,
measure it at the main chain's size, then defer the deletion of old
objects if they dominate there
([order of work](#what-to-build-and-in-which-order)); a store of segment
files is not needed first.

**Measured on the load benchmark** (10,000 commits, every commit durable,
collection on, per commit; [method](#method)):

| | Today | Dead lists, objects by hash | Write order and dead lists |
| --- | ---: | ---: | ---: |
| Fill: page writes | 1,796 | 1,289 | 256 |
| Fill: bytes written | 7.50 MiB | 5.57 MiB | 1.25 MiB |
| Fill: bytes to the device per payload byte | 57 | 38 | 9.7 |
| Fill: operations per second | 301 | 375 | 596 |
| Fill: block p50 | 57.4 ms | 45.0 ms | 26.7 ms |
| Mixed: page writes | 3,967 | 2,806 | 627 |
| Mixed: bytes written | 16.4 MiB | 11.9 MiB | 2.84 MiB |
| Mixed: bytes to the device per payload byte | 117 | 77 | 20 |
| Mixed: operations per second | 239 | 303 | 538 |
| Mixed: block p50 | 110.0 ms | 86.3 ms | 47.9 ms |

- **Write order cuts page writes 6 to 7 times** at the benchmark's size and
  doubles throughput (2.0 times in the fill, 2.3 in the mixed phase): 0.9
  to 1.05 page writes per object stored, against 6.3 to 6.7 today. On the
  machine's own file system, as the earlier benchmark pages ran: 394 to 776
  operations per second, and 134 to 11.7 bytes written per payload byte.
- **Dead lists alone** (objects still keyed by hash) remove 28% of the page
  writes: the collector's rows. The rest is the random leaves the objects
  themselves land on.
- **Several tree levels per object** ((a) below) is not worth building:
  measured, 30% fewer objects for 2.4 to 2.9 times the bytes. It would help
  today's store somewhat and makes write order worse; the documents
  expected it to remove most objects as a change to the store alone, and
  it does neither.
- **A store of segment files** ((c) below), simulated on the measured object
  lifetimes, would write about 4 times less again than write order in redb
  at this size. It is a new store with its own crash model, and deferring
  the deletion of old objects inside redb is estimated to get most of what
  it would at the main chain's size.
- **At 0.5, 1 and 2 million records** (measured, [scale](#scale)) write
  order keeps its cost per object (1.0 to 1.3 page writes) while today's
  grows (7.3 to 8.1): 6 to 8 times fewer page writes at every size, and
  7 to 13 times fewer in prefill-like fills of 2,000 creates per block.
- **What remains in write order** is deleting old objects: each lands on a
  leaf of its own, like a write today. At the main chain's sparse traffic
  most deaths are of old objects, so there the gain is estimated at three to
  four times, not six to seven ([estimate](#at-the-main-chains-size-estimated)).
  Deferring those deletes, or a segment store, would gain about as much
  again.

## Method

Machine: the same Ryzen 5 3600, 62 GiB, RAID 0 of NVMe, ext4, as the
earlier benchmark pages. Two node containers, a ClickHouse and an indexer
stack ran throughout, and another session ran a workspace test build during
part of one calibration run (discarded), so times are compared only between
runs made back to back here, never with older pages.

- **Benchmark.** golem-db's load benchmark at the kit's `BENCH_REV`
  (`a6534f7`), scenario `arkiv-10k` (8,000 blocks of 17 creates, then 2,000
  blocks of 26 operations: 35% creates, 30% patches, 35% deletes; window
  1,000 commits; collection on), our engine at main `6baed9e` (`64faaf3`
  for the engine: the later commit changes lock files only) plus the
  prototype. Today's store and write order ran on one binary; the
  dead-lists mode on a second that adds it, the repeat counters and the
  length field of the stored form (4 bytes per object, write-order mode
  only). Every commit durable, the adapter's defaults otherwise, object
  cache 256 MiB, in an 8 GiB memory scope without swap (what
  `BENCH_MEMORY_MAX=8G conformance/golem-db/ci.sh bench` does). The same
  seed, so every variant commits the same operations and the same state
  roots.
- **The database on a device of its own.** Each run's database directory is
  an ext4 file system on a loop device over an image file; sectors written
  are read from `/sys/block/loopN/stat` every second and assigned to the
  phases by the benchmark's commit times. That counts what reaches the
  device, the file system's journal included.
- **The store's own counters** (`ARKIV_STATS_LOG`): backend write calls
  ("page writes": redb writes one dirty page per call) and their bytes, reads,
  objects stored and their bytes per space; and, added for this work, the
  objects the staging walk met more than once and their bytes, and the
  collector's totals (born, died, deleted, resurrected).
- **Deterministic counts.** The page writes of a variant are identical from
  run to run to the last digit (three runs of today's store, two binaries:
  1,796.219 page writes per fill commit each time); the device bytes agree
  within 0.1%. Times are not: they vary by 5% to 25% between runs of one
  build (earlier pages), so the times compared here come from runs made
  one after the other.
- **Phases**: fill = commits 1 to 8,000, mixed = 8,001 to 10,000 (means per
  commit). In the fill, collection starts at commit 1,001; steady-state
  figures for commits 1,101 to 8,000 are given where they differ.

What the prototype measures faithfully, and what not:

- Faithful: the file's layout and every write to it. In write-order mode an
  object is stored under a sequence number with 8 zero bytes per reference
  it makes (the room its children's locators take) and a 4-byte length; the
  collector's per-height list of what died is written in the same commit,
  and deleted with the objects. (The prototype leaves no room in a catalog
  value object for its four map roots: 32 bytes per namespace changed in a
  commit, not visible in these figures.)
- Not faithful: which object id is under which number lives in a map in
  memory (a real format has the locator in the parent), and the reference
  counts that decide what died live in memory (a real format gets the same
  answer from the [release walk](#collection-without-counts)). Neither reaches
  the file. Both cost CPU in the commit, so commit times of the prototype
  are, if anything, pessimistic. The prototype keeps deduplication; what no
  sharing adds is measured separately ([below](#b-objects-in-write-order)).

## Results

### Load benchmark, 10,000 commits

Per commit (means over the phase), every commit durable, collection on.
"Dead lists" keeps objects keyed by hash and changes only the collector's
rows; "write order" changes both. Times are from the second round (all
three on one binary, one after the other, 18:04 to 18:30, nothing else of
this work running); the first round (today's store and write order on the
first binary, dead lists on the second while a small prefill smoke and a
build ran beside it) gave the same counts to within one page write per
commit and times within 8% (dead lists: 10% slower).

| Fill, 8,000 blocks of 17 creates | Today | Dead lists | Write order |
| --- | ---: | ---: | ---: |
| Operations per second | 301 | 375 | 596 |
| Block p50 / p99, ms | 57.4 / 79.8 | 45.0 / 62.5 | 26.7 / 43.6 |
| Commit p50 / mean / p99, ms | 50.7 / 50.2 / 73.1 | 38.3 / 39.0 / 55.6 | 20.5 / 22.4 / 37.1 |
| Objects stored | 284 | 284 | 284 |
| Their bytes | 256 KiB | 256 KiB | 256 KiB |
| Objects deleted | 227 | 227 | 227 |
| Page writes | 1,796 | 1,289 | 256 |
| Page writes per object stored | 6.33 | 4.54 | 0.90 |
| Bytes written (store) | 7.50 MiB | 5.57 MiB | 1.25 MiB |
| Bytes to the device | 7.22 MiB | 4.81 MiB | 1.23 MiB |
| Device bytes per payload byte | 57.0 | 38.0 | 9.7 |
| Backend reads | 791 | 711 | 150 |
| Steady state (commits 1,101–8,000): page writes | 1,955 | 1,411 | 283 |

| Mixed, 2,000 blocks of 26 operations | Today | Dead lists | Write order |
| --- | ---: | ---: | ---: |
| Operations per second | 239 | 303 | 538 |
| Block p50 / p99, ms | 110.0 / 132.2 | 86.3 / 108.8 | 47.9 / 61.8 |
| Commit p50 / mean / p99, ms | 97.0 / 95.6 / 117.7 | 73.2 / 72.8 / 94.9 | 35.0 / 35.7 / 48.6 |
| Objects stored | 596 | 596 | 596 |
| Their bytes | 480 KiB | 480 KiB | 480 KiB |
| Objects deleted | 434 | 434 | 434 |
| Page writes | 3,967 | 2,806 | 627 |
| Page writes per object stored | 6.66 | 4.71 | 1.05 |
| Bytes written (store) | 16.4 MiB | 11.9 MiB | 2.84 MiB |
| Bytes to the device | 14.7 MiB | 9.6 MiB | 2.50 MiB |
| Device bytes per payload byte | 116.5 | 76.6 | 19.9 |
| Backend reads | 2,661 | 2,184 | 656 |

| At commit 10,000 | Today | Dead lists | Write order |
| --- | ---: | ---: | ---: |
| Objects stored (live and not yet deleted) | 778,506 | 778,506 | 778,506 |
| Object table: stored bytes / page bytes | 1.62 / 2.61 GB | 1.62 / 2.61 GB | 1.64 / 2.39 GB |
| Collector's tables, page bytes | 96 MB | 33 MB (dead lists) | 8 MB (dead lists) |
| File: allocated (`du`) | 2.73 GB | 2.67 GB | 2.97 GB |
| File: length | 4.00 GiB | 4.00 GiB | 2.77 GiB |

- **Where today's 6.3 page writes per object go.** About 1.8 of them are
  the collector's rows (the dead-lists column); the rest is the object's
  own insert and delete, each on a random leaf with the branch pages above
  it.
- **Write order** stores a commit's objects in a few consecutive leaves.
  Its 283 steady-state page writes per fill commit split, by a model of
  the table's leaves replayed on the run's object lifetimes
  (`leafsim.py`, [tools](#tools)), into 93 leaf pages that receive the new
  objects, 112 leaf pages that only lose objects, and about 78 other pages
  (branch pages, `meta`, manifests, the dead lists, the counter, and redb's
  saved allocator state). The deletes are now the larger half.
- **Reads fall** with the writes (791 to 150 backend reads per fill commit):
  the collector no longer probes rows by hash, and a commit's inserts touch
  the pages the last commit left in the cache.
- **Space.** The objects take 0.9% more bytes (the locators' room) and the
  table's pages are fuller (69% against 62% used), so the object table
  takes 8% fewer pages (11% fewer with the collector's tables); the file
  holds more free pages, and its allocated size is 9% larger (`du` 2.97
  against 2.73 GB). Not investigated further.
- **Commit time halves or better** in both phases, and the block p99 falls
  with it.
- **Queries do not change**: after commit 10,000 every query matched the
  same records in all three variants, and the p50 times of the 15 queries
  are within 7% of each other (for example `project random + status
  random` 4.95, 4.99 and 4.94 ms; `$expiresAt > (50%)` 59.4, 62.7 and
  63.4 ms), which is inside the run-to-run spread.

**Repeated with the nodes stopped** (a second pair of runs of today's
store and write order from the committed tree, back to back, the two node
containers stopped): the same page writes to the last digit (1,796.219 and
255.962 per fill commit, 3,967 and 627 per mixed commit) and the same
bytes; 306 and 643 operations per second in the fill (block p50 56.4 and
24.2 ms), 242 and 564 in the mixed phase (108.0 and 45.1 ms).

**Without the loop device**, on the machine's own file system as in the
earlier benchmark pages, one run each (bytes from `/proc/self/io`
`write_bytes`, as the benchmark reports them):

| | Today | Write order |
| --- | ---: | ---: |
| Operations per second, all 10,000 commits | 394 | 776 |
| Fill: operations per second, block p50 / p99 | 431, 41.0 / 56.0 ms | 827, 20.3 / 35.2 ms |
| Mixed: operations per second, block p50 / p99 | 322, 79.8 / 106.1 ms | 667, 38.1 / 52.1 ms |
| Bytes written per payload byte (`write_bytes`) | 134 | 11.7 |

Today's run reproduces the figures this work started from (408 operations
per second, block p50 43.9 and 85.9 ms, 134 bytes per payload byte). The
loop device costs today's store about 15 ms per block (its syncs go through
the loop driver to the image file); write order loses less to it, having
less to sync.

### Scale

The benchmark's state is small (136,000 records, a 4 GiB file that the
page cache holds whole), and the cost per record grows with the maps.
Measured on the durable engine through the same benchmark binary, with a
scenario of the same record shape (`scripts/write-order/scale-2m.toml`):
payloads of 1 to 4 KiB, a window of 256 commits, the state filled in blocks
of 2,000 creates to 0.5, 1 and 2 million records, and after each fill 600
blocks of 17 creates, of which the last 300 are measured (the first 300 let
the fill's garbage pass the window); at 2 million records, 400 mixed blocks
(the last 350 measured). Same loop device and memory scope as above. The two
runs ran side by side, so their times can be compared with each other (each
slowed the other) but not with the 10,000-commit runs; their page counts
are deterministic.

Per commit of 17 creates (26 operations in the mixed window):

| | 0.5 M records | 1 M | 2 M | 2 M, mixed |
| --- | ---: | ---: | ---: | ---: |
| Objects stored | 335 | 330 | 426 | 885 |
| Objects deleted | 311 | 319 | 404 | 602 |
| **Today: page writes** | 2,453 | 2,598 | 3,468 | 6,231 |
| Today: page writes per object | 7.3 | 7.9 | 8.1 | 7.0 |
| **Write order: page writes** | 395 | 435 | 451 | 896 |
| Write order: page writes per object | 1.18 | 1.32 | 1.06 | 1.01 |
| Today / write order | 6.2 | 6.0 | 7.7 | 7.0 |
| Today: bytes written (store), MiB | 10.4 | 11.2 | 15.3 | 26.2 |
| Write order: bytes written (store), MiB | 2.04 | 2.44 | 3.25 | 4.99 |
| Today: bytes to the device, MiB | 9.6 | 10.0 | 13.9 | 22.3 |
| Write order: bytes to the device, MiB | 1.94 | 2.30 | 3.19 | 4.49 |
| Today: block p50 / p99, ms | 85 / 144 | 91 / 139 | 105 / 123 | 178 / 231 |
| Write order: block p50 / p99, ms | 40 / 57 | 41 / 52 | 44 / 79 | 81 / 132 |
| File at the end of the window (length): today / write order | 6.0 / 4.0 GiB | 8.0 / 6.0 GiB | 14.0 / 12.0 GiB | 14.0 / 12.0 GiB |

The fills themselves, per block of 2,000 creates (a prefill-like load):

| | 0 → 0.5 M | 0.5 → 1 M | 1 → 2 M |
| --- | ---: | ---: | ---: |
| Objects stored | 9,285 | 12,976 | 13,303 |
| Today: page writes (per object) | 27,945 (3.0) | 55,611 (4.3) | 97,131 (7.3) |
| Write order: page writes (per object) | 3,861 (0.42) | 4,124 (0.32) | 10,275 (0.77) |
| Today: bytes written, MiB | 114 | 224 | 388 |
| Write order: bytes written, MiB | 16 | 18 | 43 |
| Today: block p50 | 1.48 s | 2.27 s | 3.36 s |
| Write order: block p50 | 1.19 s | 1.35 s | 1.77 s |

At the end: 14.2 GB allocated today, 11.8 GB in write order; at commit 2,000
the object table used 11.6 GB of pages for 6.8 GB of objects today (plus
0.42 GB of the collector's tables) and 9.8 GB for 6.9 GB in write order
(plus 34 MB of dead lists).

- **Today's cost per object keeps growing with the table** (6.7 page writes
  per object at 136,000 records, 8.1 at 2 million); **write order's does
  not** (1.0 to 1.3 throughout). The ratio stays at 6 to 8 for the page
  writes.
- **The bytes ratio is smaller (4.6 to 5.2)** because both stores also
  write redb's saved allocator state with every durable commit, which grows
  with the file (about 0.13 MiB per GiB): at 12 GiB it is about 1.6 MiB of
  write order's 3.25 MiB per commit. With the node's default of one durable
  commit in 64 it is a sixty-fourth of that.
- **Deletes are the larger part of write order's leaf pages at every
  size.** The leaf model on the run's object log: leaves receiving new
  objects / leaves only losing objects, per commit, 81 / 163 at 0.5 M, 98 /
  157 at 1 M, 87 / 171 at 2 M, 192 / 309 in the mixed window. The share of
  deaths in old leaves did not grow from 0.5 to 2 M records in this
  workload: about 0.4 to 0.5 delete-only leaves per deleted object.
- **Deferred deletion** (a leaf's dead objects deleted once half the leaf
  is dead) cuts write order's leaf pages by 40% at every size (258 to 152
  at 2 M; 501 to 294 mixed), holding 0.7% of the table dead (41 MiB of 6.1
  GiB).
- **A segment store** (64 MiB segments, space target 1.25, cost-benefit
  cleaning) would write 443, 486, 472 and 840 KiB per commit in the four
  windows: 1.4 to 1.7 times the new objects' bytes, against about 1.8 MiB
  of tree pages per commit in write order at 2 M (451 page writes).
- **Lifetimes at 2 M records**: 43% of the deleted objects lived one commit,
  23% up to 10, 19% up to 100, 15% up to 1,000 (the mixed window: 33%,
  24%, 17%, 18% and 7% over 1,000).
- **Times** (the two runs ran side by side, so on the same machine at the
  same time): write order's blocks take 40 to 45% of today's in the 17-create
  windows and half in the fills.

#### At the main chain's size (estimated)

The main chain's state (16.8 million records, 82 GiB, 24.6 million objects)
was not built with the prototype. What was measured there on 2026-11-30
([state write volume](../state-write-volume.md#what-a-block-writes-to-the-state-file)):
126 tree objects (49 KiB) written per record and as many collected, 2.5 MiB
of tree pages per record (20 to 26 KiB per object), at Kenobi's rate of
about one record every 17 blocks, with a durable state commit every 64
blocks. Its traffic differs from the benchmark's in the way that matters
here: a record comes alone, so of the nodes it replaces only the top levels
of each path were written recently (by the record before it); the lower
levels date from the prefill and die alone in old leaves.

Estimate per record, under stated assumptions (none of this is measured):

| Store | Inserts | Deletes | Tree pages per record |
| --- | --- | --- | ---: |
| Today (measured) | | | 2.5 MiB |
| Write order in redb | 49 KiB + 10% locators: about 15 pages | 60 to 75% of the 126 dead objects in old leaves, each its leaf and about one branch page: 150 to 190 pages | 0.65 to 0.8 MiB |
| Write order, deferred deletion, the same dead space as a segment store (25%) | about 15 pages | old leaves rewritten once per 3 to 4 deaths: 45 to 65 pages | 0.25 to 0.3 MiB |
| Segment store, space target 1.25 | 54 KiB appended | the old segments' dead space (30 to 37 KiB per record) cleaned at about 80% live, copying 4 bytes per byte freed: 120 to 150 KiB | 0.17 to 0.2 MiB |

So write order alone should be about three to four times better than today
there (where at the benchmark's size it is six to seven), because old
objects' deletes do not shrink; deferring them, or a store that does not
delete in place, gains another three to four times at the cost of about a
quarter more space. The first step's measurement on the prefill decides
which.


## The options

Expected cost per record of each, at the benchmark's size (fill, 17 creates
per commit) and at the main chain's:

| Option | Benchmark: page writes per record | Main chain: tree pages per record |
| --- | ---: | ---: |
| Today | 106 (measured) | 2.5 MiB (measured 2026-11-30) |
| (a) two tree levels per object | about 75 (estimated) | 1.3 to 1.5 MiB (estimated) |
| (d) dead lists alone (not buildable as such) | 76 (measured) | about 1.8 MiB (estimated) |
| (b) and (d): write order | 15 (measured) | 0.65 to 0.8 MiB (estimated) |
| (b) and (d), deferred deletion | about 12 (simulated) | 0.25 to 0.3 MiB (estimated) |
| (c) and (d): segments | about 5 (simulated) | 0.17 to 0.2 MiB (estimated) |

### (a) Several tree levels per stored object

**What it changes.** The store's unit becomes a group: a node and the nodes
it references by hash, stored as one object under the upper node's hash.
Groups start at the root of every map (and of every nested map: a
namespace's four maps, a posting directory) and at every second level
below. The tree, the state root and the proofs do not change. The trie
crate does: a group must be decoded whole with its lower members as
in-memory children, and staging must emit whole groups, so it has to know
each node's depth below its map's root.

**Addressing and collection.** A lower member cannot be looked up by its own
hash, only reached through its group; nothing in the code looks a node up
by hash without coming from its parent, so that holds. A group version dies
when its upper node dies; its edges are the references of its lower members.

**Measured** on the memory engine (`rehash::two_levels_per_stored_object`,
blocks of 17 creates of the benchmark's record shape, 20 blocks per size).
A changed member rewrites the whole group, unchanged members included:

| Records | Objects today | KiB today | Objects in groups | KiB in groups | Of it, unchanged members copied |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 10,000 | 252 | 173 | 191 | 425 | 252 KiB |
| 136,000 | 309 | 183 | 218 | 444 | 261 KiB |
| 340,000 | 323 | 265 | 224 | 761 | 496 KiB |

At 136,000 records a block's new nodes are 103 branches (410 bytes each),
118 buckets (567 bytes), 39 extensions (40 bytes) and 49 value objects
(1,555 bytes).

**Expected page writes per record.** Today's store spends 5 to 6.5 pages per
object whatever its size up to a few KiB, so 30% fewer objects is at most
30% fewer page writes at the benchmark's size (about 75 instead of 105 per
record in the fill, estimated), with two to three times the bytes kept for
the window. At the main chain's size paths are longer and mostly branches,
so two levels per object could halve a path's objects; each group of up to
17 branches (about 7 KiB) still costs one leaf (of 8 KiB) and the branch
pages above it, so the estimate is about 1.3 to 1.5 MiB per record instead
of 2.5. In write order, where the cost is bytes, groups are 2.4 to 2.9
times worse than none.

**Verdict: not worth building.** It helps only the store this proposal
replaces. The expectation in
[layout 3, "What is left"](2026-11-29-state-layout-3.md#what-is-left) and in
[state write volume, "Not solved"](../state-write-volume.md#not-solved) was
that grouping "removes most of these" objects as "a change to the store
alone". It removes 30% of the objects, needs the trie crate to change, and
multiplies the bytes, because a 16-way branch is 400 to 530 bytes: two
levels are 17 of them. Grouping pays when nodes are small (binary tries,
where a page of 126 nodes of 32 bytes is the usual unit); a hexary tree's
branches are already wide.

### (b) Objects in write order

**What it changes.** An object is stored under a locator: a number from one
counter, taken in the order the commit writes its objects, children before
parents. A parent's stored form is its canonical encoding followed by its
children's locators; the hash stays inside the canonical encoding, so the
tree, the state root and the proofs are unchanged
([format](#on-disk-format)). A commit's new objects go to the end of the
table, one after another, and fill whole leaves.

**What it keeps.** redb, its transactions, its crash model and every test of
them; one table per space; the decoded-node cache (keyed by locator); every
proof, the proof format and the light client; snapshots as copies of the
file.

**Deduplication.** Today an object is stored once whatever references it:
identical subtrees in one state, and bytes created again later, share one
row (put-if-absent by hash). Keyed by locator, finding an existing copy
needs an index from hash to locator, which is the random write this
removes. So every reference gets its own copy. Measured (staging walk's
repeats, the collector's resurrections):

| Per commit | Fill | Mixed |
| --- | ---: | ---: |
| Objects the staging walk met again in the same commit | 18.0 (6.3%) | 56.0 (9.4%) |
| Their bytes | 14.9 KiB (5.8%) | 92.2 KiB (19%) |
| Objects stored that existed already, or had died and came back | 0 | 0.83 |

The repeats are mostly the posting directories and containers of the
existence terms, which every record of the benchmark has for all eight
attributes, so all eight change identically in every commit. Without
sharing they are written once per term: 6% more bytes in the fill, 19% in
the mixed phase (where deletes also change them), estimated at 4 and 23 more
page writes per commit in write order. That is the price of exact,
count-free collection.

**Snapshots and proofs that look nodes up by hash.** Nothing looks a node up
by hash without coming from its parent: loaders follow links, proofs walk
from a root, the explorer endpoint takes a path from a root and refuses
arbitrary ids, snapshots are file copies, and collection, reachability,
adoption and the snapshot check walk from roots. All of them follow
locators instead. Each load still checks `keccak256` of the canonical bytes
against the hash the parent names, so a wrong locator is detected as damage,
as a wrong hash is today. The roots are named by hash in the manifest; their
locators need a store-local record per retained height.

**Reference tracking and collection.** With one parent per node, the nodes a
commit makes unreachable are exactly the stored nodes on the paths it
replaced; see (d) and [collection without counts](#collection-without-counts).

**Do nodes that die together sit together?** Mostly, at this size. Lifetimes
of the deleted objects in the write-order run (`lifetime.py` on the run's
object log; lifetime = deletion height − window − birth height):

| Lifetime, commits | Fill: objects (bytes) | Mixed: objects (bytes) |
| --- | ---: | ---: |
| 1 | 47% (46%) | 37% (29%) |
| 2 to 10 | 25% (26%) | 28% (26%) |
| 11 to 100 | 18% (20%) | 20% (16%) |
| 101 to 1,000 | 9% (8%) | 11% (11%) |
| over 1,000 | 0% | 4% (19%) |

Half of the objects are the upper nodes of a path, rewritten by the next
block; they die in the leaves their commit filled, next to each other. The
long-lived ones (buckets near the bottom, rows) die alone in old leaves:
that is the 112 delete-only leaf pages per commit above, more than the 93
that receive new objects. From 0.5 to 2 million records the delete-only
leaves stayed at 0.4 to 0.5 per deleted object ([scale](#scale)); at the
main chain's sparse traffic more of the deaths are of old objects
(estimated).

**Expected page writes per record.** Benchmark: 15 (fill: 256 page writes
per commit of 17 records), 27 at 2 million records (measured). Main chain:
0.65 to 0.8 MiB of tree pages, against 2.5 MiB today (estimated,
[scale](#at-the-main-chains-size-estimated)).

### (c) A node store that is not a B-tree

**What it would be.** Objects appended to segment files (64 MiB, framed and
checksummed as in `appendlog`), referred to by the locator of (b); a map from
locator to (segment, offset); per segment a count of live bytes, lowered by
the dead lists; a cleaner that copies the live objects of a segment whose
live fraction has fallen below a threshold and deletes the file.

**How references survive a move.** Parents cannot hold a place in a file:
moving an object would change its parent's bytes, then its parent's place,
up to the root, which is the cascade a copy-on-write tree has. So parents
hold the stable locator and the store keeps the map:

- new objects have consecutive locators, so their entries are appended
  (16 bytes per object);
- a move rewrites one entry, and a cleaning pass moves the survivors of one
  segment, which were written together, so their entries are clustered;
- a dead object's entry is not deleted when it dies but when its segment is
  cleaned or dropped, so the map never takes scattered single deletes,
  which is what makes (b) expensive for old objects;
- the map can be a dense array indexed by locator, in memory (16 bytes per
  stored object: 0.4 GiB for the main chain's 24.6 million objects) and
  checkpointed with a replay of the records after the checkpoint, as the
  history log's index is.

**What reclaiming costs.** Simulated on the write-order run's object log
(`segsim.py`): objects appended in write order, a commit's appends synced
together (page-rounded per segment), survivors copied to a stream of their
own. Two cleaning rules: a segment is cleaned once its live fraction falls
below a threshold; or, keeping the segments under a space target (1.25 or
1.5 times the live bytes), the segments the cost-benefit rule of
log-structured file systems picks are cleaned whenever the target is
passed. Per commit (fill: steady state, commits 1,101 to 8,000):

| Segments, cleaning | Fill: device KiB | Fill: copied KiB | Mixed: device KiB | Mixed: copied KiB | Space amplification at the end (fill / mixed) |
| --- | ---: | ---: | ---: | ---: | ---: |
| 64 MiB, below 25% live | 277 | 0 | 515 | 0 | 1.75 / 2.00 |
| 64 MiB, below 50% live | 334 | 57 | 957 | 442 | 1.43 / 1.19 |
| 64 MiB, below 75% live | 582 | 305 | 1,469 | 954 | 1.17 / 1.14 |
| 16 MiB, below 50% live | 341 | 64 | 930 | 415 | 1.39 / 1.19 |
| 64 MiB, space 1.25, cost-benefit | 373 | 97 | 721 | 206 | 1.23 / 1.23 |
| 64 MiB, space 1.5, cost-benefit | 325 | 48 | 730 | 215 | 1.49 / 1.49 |

Write order in redb, measured on the same commits: 1,408 KiB per steady fill
commit and 2,905 KiB per mixed commit. Not counted in the simulation: the
map's checkpoints and the records still kept in redb (manifests, head).
At this size a segment store writes about 4 times less than write order in
redb, at 1.25 times the space: most objects die young, and their segments
empty by themselves.

**Expected page writes per record.** Benchmark: about 5 (fill, space target
1.25: 373 KiB per commit of 17 records); 7 at 2 million records
(simulated). Main chain: 0.17 to 0.2 MiB (estimated,
[scale](#at-the-main-chains-size-estimated)).

**Cost of building it.** A new store with its own crash model (torn tails,
checkpoints, the map's recovery, cleaning interrupted at any point),
reads through the map, and the whole of the redb store's recovery and
fault-injection suite done again. The append-only history log has the
framing and the checkpointing; the cleaner and the map are new.

### (d) Collection without rows per object

**What it changes.** Today a death writes a `gc_dead` row (keyed by the
object's space and hash) and a `gc_queue` row (keyed by epoch and hash),
and a deletion removes both; counts of two or more are `gc_shared` rows. A
dead list is instead one record per commit, keyed by epoch, holding what
died; it is deleted with its objects.

**Measured** as the dead-lists mode: objects keyed by hash as today, the
counts in memory, the dead lists in the file. Page writes fall from 1,796
to 1,289 per fill commit (−28%) and from 3,967 to 2,806 per mixed commit
(−29%); throughput rises 25% and 27%. Per record: 76 page writes instead of
106 in the fill; at the main chain's size, if the rows' share is the same,
about 1.8 MiB instead of 2.5 (estimated).

**Alone it is not buildable as measured.** Keyed by hash, objects are
shared, so deciding that an object died still needs its count, and an
object created again after it died must be found in its dead list and
taken out, which needs a lookup by hash: the rows this removes. The
measurement is the upper bound of what the collector's rows cost. With (b)
and no sharing the problem disappears: nothing is shared, nothing comes
back, and a dead list is exact.

### (e) Other write volume in a state commit

In order of size at the benchmark's state:

1. **The collector's rows**: 28% of the page writes ((d)).
2. **Posting containers rewritten whole.** A chunked posting keeps the ids
   of 16,384 consecutive records in one container; a term that many records
   share has a 2 KiB bitmap for the current chunk, rewritten whenever a
   record joins or leaves it. At 136,000 records a block stores 49 value
   objects of 1,555 bytes on average; 17 are the records' rows (1 to 3 KiB
   of payload each in that test), so about 32 are containers, about a fifth
   of a block's 183 KiB (estimated from those averages). Once the cost is
   bytes rather than objects this shows. A smaller last chunk or a container
   that grows by appending would cut it; that changes the tree and the root,
   so it is not part of this proposal.
3. **Extension nodes as objects of their own**: 37 to 39 per block (12% of
   the objects, 40 bytes each). At a cost per object they are 12% of the
   page writes; in write order they cost their bytes.
4. **redb's saved allocator state** with every durable commit (quick
   repair), about 0.13 MiB per GiB of file: 4% of the bytes at this file
   size with every commit durable, a sixty-fourth of that at the node's
   default of one durable commit in 64. Unchanged here.
5. **Records that grow forever.** Every commit writes its manifest (about
   500 bytes) and, under a window, an `engine/state-floor/<sequence>` row
   in `meta`; neither is deleted unless record pruning is on (the node turns
   it on with a window; the golem-db adapter does not: 9,008 `meta` rows at
   commit 10,000). One sequential append each: small.
6. **Rows rewritten whole**: a patch rewrites the record's row, payload
   included, as one value object. The benchmark's patch sets every cell, so
   nothing is wasted there; a patch of one attribute of a large record
   rewrites its payload. A tree change; not pursued.

## Collection without counts

With objects in write order and no sharing, every stored node has exactly
one parent in any one state, and what a commit makes unreachable from the
head is:

- the stored nodes on the paths the commit rebuilt (each replaced by a new
  node), and the value objects they held that the new nodes do not;
- whole stored subtrees the commit dropped: a posting directory whose term
  returns to direct ids or disappears, a namespace's maps.

A **release walk** at commit time finds them. Start at the old head's roots.
A stored node that a new node of the commit references, or that is a new
root, is live and the walk stops there; any other node is dead, goes on the
commit's dead list, and the walk continues into its children (node children,
value objects, nested roots in values). With one parent per node this is
exact. It visits the replaced paths, which the update has just loaded (in
the node cache), and the dropped subtrees. A dropped subtree goes on a
`release` list instead and is walked over later commits within a budget, as
the current collector's cascade is; its descendants go on the dead list of
the commit that reaches them, which only delays their deletion. The walk
compares two states, not the operations between them, so rollbacks and
checkpoints inside a branch do not matter.

Deletion is as today: once the horizon (the lower of the durable floor and
the lowest pinned snapshot) passes a dead list's height (built: lists are
keyed by height, see [corrections](#corrections-from-the-implementation)),
its objects and the list are deleted, within the same budgets. There are no rows per object and
nothing to resurrect: bytes created again are a new object with a new
locator. Seeding counts for an existing file (`state gc-enable`) goes away;
an archive file that gets a window is collected by walking its retained
states once, as the copy-migration does today.

The release walk is the part that can lose data if it is wrong: a node
listed dead while something still references it is deleted after the
window. It holds only if no stored node is ever referenced from two places.
The engine never places one stored link in two positions today as far as
the code was read for this proposal (updates copy paths; equal postings in
two terms are separate maps that happen to hash alike), but that has to be
an invariant with a check, not a reading: see [tests](#tests-the-implementation-needs).

## What to build and in which order

1. **Locators, no sharing, dead lists, in redb** (store format 3). The
   whole measured gain: 6 to 8 times fewer page writes from 136,000 to 2
   million records, throughput doubled at the benchmark's size; estimated
   three to four times at the main chain's. Most of the work is in the trie
   crate (stored links with locators, staging in post-order) and the engine
   (release walk, prefill, adoption); the redb store changes less than the
   collector it loses.
2. **Measure the main chain's size** with it: the prefill rebuilt, the
   producer under the imitated traffic of 2026-11-30
   (`scripts/soak/mirror.ts`), tree pages per record and per block as in
   [state write volume](../state-write-volume.md#state-layout-3-at-kenobis-size).
   The prototype can already do this ([how](#the-main-chains-prefill)), so
   this measurement can also come first, before step 1 is built.
3. **Deferred deletion**, if old objects' deletes dominate there as
   estimated: a dead object is deleted only once enough of its leaf is dead,
   within a budget of dead space. Leaves are redb's business, so the store
   would count dead bytes per range of locators that fills about one leaf;
   the dead lists stay the durable record until every object they name is
   deleted, and the counts are derived from them at open. Simulated: 40%
   fewer leaf pages from 0.5 to 2 million records with 0.7% of the table
   held dead; estimated at the main chain's size, three to four times fewer
   delete pages with about a quarter more space. A change inside step 1's
   store.
4. **A segment store** ((c)) only if step 3 is not enough. At the
   benchmark's size it would write about 4 times less than step 1 and at the
   main chain's about as little as step 3 (estimated), for a new store with
   its own crash model, and redb's saved allocator state, which grows with
   the file, would shrink with it.
5. Not to build: (a). (d) comes with step 1, not before it.

Kept from today, so no work: the canonical node format, the state root, the
proof format and version, light clients, the explorer API, the block and
transaction formats, `history/`, snapshots as file copies.

## On-disk format

`node.redb` keeps its record tables (`meta`, `blocks`, `manifests`,
`inclusions`, `block_index`). Object and collector tables become:

| Table | Key → value | Written | Deleted |
| --- | --- | --- | --- |
| `objects_catalog`, `objects_host`, `objects_ns_<16 hex>` | `u64` locator → stored object | appended in locator order by every commit | by the collector, at the locators the dead lists name |
| `meta`: `store/next_locator` | the next locator | every commit | never |
| `root_locators` | height → catalog and host root locators | with each manifest | with the manifest |
| `dead` | epoch → `(space, locator)` pairs that left the head in that commit | every commit that replaces anything | when the horizon passes the epoch |
| `release` | sequence → `(space, locator)` of a dropped subtree not yet walked | when a commit drops a nested map | when a later commit has walked it |
| `gc_epochs` | height → epoch, as today | every commit | below the horizon |

- **Stored object**: the canonical encoding (layout 3, unchanged: the bytes
  the state root and the proofs are made of), then the locators of
  everything it references by hash, 8 bytes each, in the order the canonical
  encoding names them: a branch's hashed slots, an extension's child, a
  bucket's values held by hash in entry order, then nested map roots inside
  its inline values in entry order (a chunked posting's directory root,
  which is a 40-byte value and so always inline). A value object carries
  the locators of the nested map roots its value names: a catalog value
  (a namespace's descriptor and four map handles, 168 bytes or more, so
  always a value object) carries one per non-empty map; every other value
  object has none. The canonical part is one RLP item and gives its own
  length, so the number of locators a stored object holds follows from its
  length; the typed decoder checks it against the number the value names.
  Which values name nested roots is decided by the map's value type, not by
  the bytes: today's collector guesses a posting from any 40-byte value in
  a namespace (a speculative edge), and that guess goes away.
- **Locator**: from one counter, in the order the commit writes its objects
  (post-order, so a parent's locators are known when it is encoded), never
  reused, local to the file. Two nodes with the same state have the same
  canonical objects under different locators. A `CommitBatch` carries the
  first locator it used; the store refuses a batch whose first locator is not
  its counter, as it refuses one built on another head.
- **Gone**: the hash as a key, and `gc_shared`, `gc_dead`, `gc_phantom`,
  `gc_queue`, `gc_release`, `gc_epoch_counts`.
- `STORE_FORMAT_VERSION` becomes 3; files of formats 1 and 2 are refused by
  name. The state layout version stays 3 (the state root, proofs and genesis
  profiles do not change); a genesis hash changes only if the genesis itself
  is changed, which the format does not require.

## Effects

- **State root and proofs**: unchanged; proofs carry canonical bytes, which
  the stored form starts with.
- **Snapshots**: a copy of the file, as today; `snapshot install` and the
  snapshot check walk by locator. A snapshot of format 2 does not install.
- **Collection**: as above. The deletion horizon, pins, budgets and the
  window semantics are those of today.
- **Crash recovery**: one redb transaction per commit as today: the objects,
  the counter, the dead list and the head commit together.
  `--state-durable-every` and the replay from `history/` are unchanged.
- **Prefill and adoption**: the streaming builder already emits children
  before parents, so it assigns locators as it goes; its objects are then
  written to the end of the table in order, where today each is a random
  insert. Whether that makes the 2.5-hour build faster was not measured.
- **Rewind** (not implemented today, sketched in the
  [pruning proposal](2026-11-20-index-pruning.md#rollback-within-the-window)):
  simpler: the objects made after height `t` are the locators above `t`'s
  counter, and the dead lists after `t`'s epoch are dropped.

## Corrections from the implementation

What the built format (store format 3) does differently from the text
above, and why:

- **Dead lists are keyed by height, not epoch, and there is no
  `gc_epochs` table.** The horizon is a height (`min(durable floor, lowest
  pin)`), and a list written by the commit of height `h` holds objects that
  every snapshot below `h` and none at or above it reaches, so the height
  is the epoch. Deletion takes whole lists in height order, at least
  `gc_delete_budget` objects plus twice the commit's own dead.
- **Root locators are metadata records**, `engine/state-roots/<height>`
  (catalog and host root locators, 25 bytes), written with the manifest
  and kept like it, not a `root_locators` table: the engine already keeps
  per-height records in `meta`, and the store needs no new table for them.
- **The release list holds only namespace maps that the new state leaves
  empty** (a 50-byte entry: space, map kind, locator, id). A posting
  directory a term drops is walked at once: the commit removed every id of
  it, so the walk is no larger than the work the commit did. A map that is
  emptied cannot be partly kept, so deferring its walk is safe by position.
- **The store does not hash.** `ObjectReader::verifies_object_hashes` is
  gone; every load checks `keccak256(canonical part)` against the id the
  parent names, and the decoded-node cache is keyed by `(space, map kind,
  locator, id)` and cleared on every recovery, since a store that lost
  undurable commits hands their locators out again.
- **The staging walk refuses a stored object kept twice** in one commit,
  and `Options::verify_collection` checks the whole store after every
  commit in every collecting engine test (no retained state reaches an
  object twice; the store holds exactly the retained states' objects and
  the listed and released ones; counters agree).
- **Archives write no dead lists.** Nothing would consume them: an archive
  that is given a window collects from that commit on
  (`engine/collects-from` records the height), and what died before stays
  until `state copy-retained`, which walks the retained states once. A
  file that collected is refused as an archive.
- **The copy of a staged genesis state into a node's file relocates**:
  the target's objects get new locators in post-order (two reads per
  object), since the source's locators continue another counter.
  Adoption of a prebuilt state keeps its locators (it relabels the file).
- **`state copy-retained` replaces `state migrate`**, and `snapshot
  install --verify-state` checks the collector's counters against the
  tables (`RedbStore::census`) instead of rebuilding counts.
- **A `CommitBatch` carries its first locator**; a batch whose objects do
  not continue the store's counter is refused (`Conflict`), as one built
  on another head is.

## What the full implementation changes, file by file

| Crate, files | Change |
| --- | --- |
| `arkiv-db-trie`: `node.rs`, `loader.rs`, `lib.rs` | A stored link is `(hash, locator)` (`Link::Stored`, `Held::Stored`); `NodeBox::decode_stored` reads the canonical node and then exactly as many locators as it has hash references; `NodeLoader` reads by locator and still checks `keccak256(canonical) == hash` |
| `stage.rs`, `map.rs` | Staging in post-order, one record per reference (no deduplication by the sink), the sink returning each object's locator; parents encoded after their children; the stored links new nodes keep and the new roots returned for the release walk |
| `sorted.rs` | The streaming builder emits stored forms with locators |
| `proof.rs`, `interval.rs`, `range.rs`, `reach.rs`, `explore.rs` | Follow locators; output unchanged |
| `arkiv-db`: `durable/prepare.rs` | Staging into a batch with its first locator; the release walk; the dead and release lists |
| `durable/gc.rs`, `durable/reachability.rs` | Counts, `EngineGraph` and seeding go; the release walk and a test verifier come in |
| `durable/cache.rs`, `nodes.rs` | The decoded-node cache keyed by `(space, map kind, locator, id)` |
| `durable/bulk.rs`, `streaming.rs`, `adopt.rs` | Prefill and adoption write and verify stored forms; adoption's walk follows locators |
| `durable/mod.rs`, `format.rs` | Root locators per height beside the manifest |
| `posting.rs`, `layout.rs` | Directory roots in term values get locators in the bucket's stored form |
| `arkiv-db-storage`: `versioned.rs`, `gc.rs`, `testing/*` | Objects keyed by `(space, locator)`; `CommitBatch` with its first locator, dead and release lists; `commit_gc`, `GcCommit`, `ObjectGraph` and the count tables replaced by the horizon and budgets; the contract suite for locators |
| `arkiv-db-redb`: `store.rs`, `gc.rs`, `migrate.rs` | Object tables keyed by `u64`; the counter; dead and release tables; `ReadOnlyStore` and `copy_reachable` by locator; format 3 |
| `arkiv-db-memory` | The same contract in memory |
| `arkiv-node`: `retention.rs`, `signed/snapshot.rs`, `signed/metrics.rs`, `bin/arkiv-proposer.rs` | No seeding at start or `state gc-enable`; snapshot checks by locator; collector metrics from the dead lists |
| `golem-api` | Statistics log |
| Docs | `state-trie.md` (stored form), `engine-storage-v1.md`, `pruning-design.md`, the redb crate's layout table |

What could go wrong:

- **Two references to one stored node** (an engine path that places a stored
  link in a second position): the release walk would list it dead while the
  other parent still holds it, and it would be deleted after the window.
  This is the one new way to lose data. The verifier below must run in every
  engine test with collection, and the staging walk should refuse a stored
  link it meets twice in one commit.
- **Space**: no sharing costs 6% to 19% more bytes per commit at this size;
  at the main chain's size the existence terms of attributes every record
  has are the same posting several times over (estimated, not measured).
- **Old objects' deletes** stay random leaf writes (step 3).
- **A large trie-crate change**: most of its files, as layout 3 was.

## Tests the implementation needs

- **Trie crate**: stored-form round trips and one refusal per malformed
  locator table (too few, too many, trailing bytes); a load with a locator
  that names another object fails on the hash; staging emits children before
  parents and every new object exactly once per reference; proofs, intervals
  and roots from locator-backed maps equal those of today's maps and the
  independent reference construction; the sorted builder's stored forms equal
  the persistent map's.
- **Engine**: roots and receipts unchanged against the memory engine for
  every existing workload (`roots.rs`, `blocks.rs`, the random histories);
  the release walk lists exactly the objects reachable from the old head and
  not from the new one, checked against two full walks, for random
  histories with splits, merges, collapses, postings going from direct ids to
  directories and back, namespaces dropped, rollbacks inside a branch; a
  verifier, after every commit of every collecting test, that no locator is
  referenced twice in any retained state and that the store holds exactly
  the retained states' objects plus the listed, not yet deleted dead ones;
  `check_snapshot` of every retained height.
- **Store**: the contract suite with locators; the counter's compare-and-set;
  dead lists deleted at the horizon and not before; the crash suite
  (`CrashDisk`, every write of a commit cut, power-loss images) on commits
  that write, list and delete; `durable_every` with deletes between durable
  commits.
- **Node**: prefill build and adoption, snapshot create and install, replay
  after a kill with `--state-durable-every 64`, metrics; the smokes
  (`streaming-prefill-smoke.py`, `state-durable-every-smoke.py`,
  `snapshot-smoke.py`).
- **Measurements**: the load benchmark and the scale run of this page; the
  main chain's prefill with imitated traffic.

## The prototype and how to run it

The measurement prototype (`ARKIV_STATE_WRITE_ORDER`, its trace
`ARKIV_STATE_WRITE_ORDER_TRACE`, `RedbStore::open_write_order`) was removed
when store format 3 was built; its files are refused by name. What it
measured is in [Results](#results). The built format needs no switch: the
commands below measure it as it is.

### Load benchmark

```sh
export PATH=$HOME/.cargo/bin:$PATH
conformance/golem-db/ci.sh setup-bench
ARKIV_STATS_LOG=/data/out/stats.log BENCH_MEMORY_MAX=8G \
  conformance/golem-db/ci.sh bench arkiv-10k arkiv /data/out /data/db
```

or `scripts/write-order/run.sh TAG arkiv-10k` on a loop device (`TRACE=1`
adds the object-lifetime trace, `ARKIV_STATE_OBJECT_TRACE`).

### The main chain's prefill

`scripts/write-order/main-chain-prefill.sh` (ready to run, not run) builds
the main chain's prefill with this format and runs a producer on it under
the imitated traffic of 2026-11-30, as in the rehearsal of that day
(`~/scx1332/l3-rehearsal`), with throwaway keys, and reports tree pages per
record and per block from the node's metrics and `/proc/PID/io`. Compare
with the [state layout 3 figures](../state-write-volume.md#state-layout-3-at-kenobis-size).

## Tools

In this repository under `scripts/write-order/` (the results of the runs
are on the measuring machine, `~/scx1332/store-work/runs`):

- `run.sh TAG SCENARIO [VAR=VALUE…]`: one benchmark run on its own loop
  device, with the statistics log and a sampler of the device's counters;
- `analyze.py RUN [name=a-b…]`: per-phase figures of a run;
- `leafsim.py TRACE PHASES [DEFER]`: a model of the write-order table's
  leaves replayed on a run's object log (`run.sh` with `TRACE=1`), with
  deferred deletion;
- `segsim.py TRACE PHASES SEGMENT_MIB THRESHOLD [STREAMS]`: the segment
  store simulation (a threshold above 1 is a space target with cost-benefit
  cleaning);
- `scale-2m.toml`: the scale scenario;
- `main-chain-prefill.sh`: the main chain's prefill rebuilt and a producer
  under imitated traffic (above);
- `lifetime.py TRACE WINDOW PHASES`: lifetimes of deleted objects.

## Not known

- The main chain's size: [scale](#scale) has what was measured and the
  estimate; the prefill with the prototype was not run.
- Why the write-order file holds 9% more allocated bytes than today's for
  9% fewer table pages at the benchmark's size (at 2 million records it was
  17% smaller).
- What no sharing costs at the main chain's size. The repeats measured here
  are mostly the existence terms of attributes every record has. In the
  Sourcify data the attributes a kind always has have identical existence
  postings; a contract record adds its id to each of them, so without
  sharing it rewrites the current container (2 KiB) and directory path of
  each instead of once: perhaps 20 to 40 KiB more per contract record,
  written in order (estimated from the posting format, not measured).
- Whether the prefill build gets faster.
- The segment store's numbers are a simulation of the measured lifetimes:
  the map's checkpoints and the cleaner's reads are not in them.
