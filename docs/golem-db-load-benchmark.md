# golem-db's load benchmark on our engine

Measured 2026-11-27. golem-db's load benchmark (`crates/bench`, golem-db pull
request 182, a draft, head `514ccc9`) drives a database through the public
`Api`: one writer commits blocks of creates, updates and deletes with pruning
on, and queries run between blocks. This page records how it runs on our
engine through [`golem-api`](../golem-api/README.md), what it measured, and
what was decided from it.

The latest numbers are under [Read-path changes and a 2 GiB object
cache](#read-path-changes-and-a-2-gib-object-cache) (2026-12-03): the
queries that combine two terms went from 6 to 11 times golem-db's time to
between 0.5 and 2.7 times, and blocks are where they were. Before that,
[State layout 3](#state-layout-3) (2026-11-30): blocks take about 40% less
time than in the sections before it, and wide range queries went from 7 to
24 times golem-db's time to between 0.3 and 1.2 times.

## Running it

The benchmark is not written against the API alone. It reaches into MDBX in
three places, so it needs a patch, [`load-bench.patch`](../conformance/golem-db/load-bench.patch)
(65 changed lines, no scenario or query touched):

| What the benchmark does | With an engine that is not golem-db's |
| --- | --- |
| Opens the MDBX store itself and calls `Database::from_store` | `Database::open_with_options` |
| Reads MDBX's page counters for bytes written and syncs per commit | Bytes from `/proc/self/io` (`write_bytes`); syncs are reported as 0 |
| Reads MDBX's table sizes in a child process | One line per file of the database directory |

The two "bytes written" columns therefore come from different sources and
compare only roughly.

```sh
conformance/golem-db/ci.sh setup-bench                      # golem-db at the kit's BENCH_REV
conformance/golem-db/ci.sh bench-smoke                      # both engines; match counts must agree
BENCH_MEMORY_MAX=8G conformance/golem-db/ci.sh bench arkiv golemdb /data/out-golemdb /data/db
BENCH_MEMORY_MAX=8G conformance/golem-db/ci.sh bench arkiv arkiv   /data/out-arkiv   /data/db
```

`GOLEMDB_BACKEND` selects the engine, as everywhere in the kit. The
benchmark is not in CI: it is a draft upstream.

Under `BENCH_MEMORY_MAX`, `ci.sh bench` sizes our engine's object cache
from the cap unless `ARKIV_OBJECT_CACHE_MIB` is set: 1/32 of it, at least
8 MiB and at most 2 GiB (256 MiB in an 8 GiB cgroup), the rule for
[memory-restricted setups](signed-proposer-v1.md#nonces-bounds-and-persistence),
and it prints the size. The runs recorded below predate that: they set
`ARKIV_OBJECT_CACHE_MIB` explicitly or ran with the default of their day
(8 MiB before 2026-12-03, 2 GiB since). To repeat one, set the size it names
(`ARKIV_OBJECT_CACHE_MIB=2048` for the 2 GiB runs).

## Setup

- Machine: Ryzen 5 3600 (6 cores, 12 threads), 62 GiB of memory, RAID 0 of
  three NVMe drives, ext4. The Kenobi follower was running throughout (one
  small commit every 2 s).
- Each run in its own 8 GiB memory cgroup, page cache dropped first, one
  run at a time.
- golem-db `f6dae1d` on MDBX; our engine at `5f4a542` on redb with the
  adapter's defaults: state window from the scenario (1,000 commits) with
  state garbage collection on, as the node runs; redb page cache 256 MiB;
  object cache 8 MiB and 16,384 entries; quick repair on.
- The first runs of our engine were made before the adapter turned garbage
  collection on: it set the retention window but never deleted anything,
  which the node does not do. Those runs are marked "collection off" below.
  Collection does not change query times; it doubles the write cost.
- Scenario: `arkiv.toml` of the pull request (records with eight indexed
  attributes and a payload of 1 KiB to 100 KiB), cut to 10,000 commits:
  8,000 blocks of 17 creates, then 2,000 blocks of 26 operations (35%
  creates, 30% updates, 35% deletes). The 15 queries run after each phase,
  at 136,000 records. Same seed, so both engines get the same operations.

## Result: 10,000 commits

Every query matched and returned the same number of records on both engines
in both rounds.

| | golem-db | Ours | Ours / theirs |
| --- | ---: | ---: | ---: |
| **Fill, 8,000 blocks** | | | |
| Time in blocks | 158 s | 474 s | 3.0 |
| Seal p50 | 5.0 ms | 1.2 ms | 0.24 |
| Commit p50 | 10.9 ms | 56.2 ms | 5.2 |
| Block p50 | 17.1 ms | 62.2 ms | 3.6 |
| Block p99 | 93.6 ms | 82.6 ms | 0.9 |
| **Mixed, 2,000 blocks** | | | |
| Time in blocks | 68 s | 268 s | 4.0 |
| Seal p50 | 9.9 ms | 2.6 ms | 0.26 |
| Commit p50 | 17.5 ms | 118.5 ms | 6.8 |
| Block p50 | 29.2 ms | 133.7 ms | 4.6 |
| Block p99 | 121.7 ms | 164.8 ms | 1.4 |
| **Storage** | | | |
| Written per commit, fill | 1.2 MiB | 16.8 MiB at a 4 GiB file | 14 |
| Written per commit, mixed | 2.2 MiB | 36.0 MiB | 16 |
| File at the end | 2.3 GiB | 4.0 GiB, 2.7 GiB of it in tables | 1.7 |

golem-db's bytes are MDBX's page counters (p50). Ours are the store's own
count of what it handed to the file (mean over 1,000 commits, from the run
with the statistics log); the kernel's per-process count for the same
commits is higher (30.9 MiB and 52.6 MiB, p50), and the two were not
reconciled.

With collection off, as first measured: commit p50 23.6 ms and 44.6 ms,
block p50 29.7 ms and 61.4 ms, 8.0 MiB and 14.8 MiB written per commit, and
a 6.0 GiB file.

Queries, p50 after commit 10,000 (100 rows and the total, unless noted):

| Query | Matches | golem-db | Ours | Ours / theirs |
| --- | ---: | ---: | ---: | ---: |
| `status` (25%) | 34,245 | 0.89 ms | 0.41 ms | 0.45 |
| `status`, 10 rows | 34,245 | 0.50 ms | 0.05 ms | 0.09 |
| top `project` | 30,218 | 0.84 ms | 0.39 ms | 0.47 |
| top `$owner` | 13,904 | 0.64 ms | 0.42 ms | 0.65 |
| random `$owner` | 171 | 0.56 ms | 3.4 ms | 6.0 |
| random `ref` | 453 | 0.55 ms | 2.7 ms | 4.9 |
| one record by `id` | 1 | 0.009 ms | 0.11 ms | 12 |
| top `project` and `status` | 7,423 | 1.3 ms | 54.9 ms | 42 |
| `project` 40 and `status` | 187 | 0.92 ms | 12.8 ms | 14 |
| random `project` and `status` | 2,522 | 1.1 ms | 41.7 ms | 37 |
| random `project` and `entityType` | 735 | 0.88 ms | 29.5 ms | 34 |
| `$expiresAt` range, 1% | 1,354 | 1.7 ms | 1.9 ms | 1.1 |
| `$expiresAt` range, 10% | 13,486 | 27.8 ms | 192 ms | 6.9 |
| `$expiresAt` range, 50% | 67,857 | 64.9 ms | 1,571 ms | 24 |
| random `project` and range 10% | 340 | 27.7 ms | 284 ms | 10 |

What the numbers say:

- **Seal** is four times faster on our engine.
- **Commit** is 5 to 7 times slower and writes about 15 times as many
  bytes. [What a commit writes](#what-a-commit-writes) has the cause.
- **Tail**: our block time is steadier (p99 is 1.2 to 1.3 times our p50;
  theirs is 4 to 5.5 times its p50), but with our slower median the p99s are
  about level.
- **Single hot term**: we are 1.5 to 11 times faster. The size of a term's
  posting list is stored with the term, so the total costs nothing.
- **Two terms with AND**: 14 to 42 times slower. golem-db keeps each term's
  postings as roaring bitmap containers in a flat table that is overwritten
  in place and readable at the head only, so an AND is a bitmap
  intersection. Our postings are one entry per record in the versioned
  state tree, which is what lets a query run at any retained block; an AND
  merges those entries. In a small in-memory run the count was nearly all
  of the time and the page itself was cheap (count 0.46 ms, one row plus
  total 0.47 ms, 100 rows plus total 0.89 ms; golem-db 0.04, 0.04 and
  0.33 ms). The benchmark asks for the total on every page.
- **Wide ranges**: 7 to 24 times slower, growing with the share matched.
- **Small lookups** (one record, a rare owner or ref): 5 to 12 times
  slower. Not investigated.

## What a commit writes

From the store's counters (`ARKIV_STATS_LOG`), per commit of 17 creates:

| File | Collection | Objects written | Object bytes | Page writes | Bytes written |
| ---: | --- | ---: | ---: | ---: | ---: |
| 0.5 GiB | off | 525 | 203 KiB | 885 | 3.7 MiB |
| 2 GiB | off | 580 | 240 KiB | 1,475 | 6.3 MiB |
| 4 GiB | off | 635 | 245 KiB | 1,849 | 8.0 MiB |
| 0.5 GiB | on | 525 | 203 KiB | 1,402 | 5.7 MiB |
| 2 GiB | on | 580 | 240 KiB | 3,359 | 13.7 MiB |
| 4 GiB | on | 636 | 245 KiB | 4,110 | 16.8 MiB |

Mixed blocks of 26 operations at the end: 1,164 objects (413 KiB); 3,516
page writes (14.8 MiB) with collection off, 8,934 (36.0 MiB) with it on.

- **The engine's output is modest.** A created record with eight indexed
  attributes becomes 31 to 37 tree nodes of about 400 bytes: 1.6 to 1.9
  times the payload.
- **The store multiplies it.** Every tree node is a row of one redb table
  keyed by its 32-byte hash (`objects_ns_…`), so each goes to a random
  place in a copy-on-write B-tree and rewrites its leaf page and the branch
  pages above it: 1.7 pages per object at 0.5 GiB, 2.9 at 4 GiB.
- **Collection doubles it.** A node that leaves the retention window is
  deleted from another random leaf, and its bookkeeping rows (`gc_dead`,
  `gc_queue`, both keyed by the same hash) are written and deleted too.
  With collection on a 400-byte object costs 6.5 page writes at 4 GiB.
  (Store format 2. Since format 3 objects are keyed by write-order
  locators, appended at the right edge of the table, and collected by one
  dead list per commit: [write order
  proposal](proposals/2026-12-08-state-store-write-order.md) and
  [measurements](state-write-volume.md#store-format-3-measured).)
- **It grows with the table**, because fewer branch pages are shared
  between the inserts of one commit. This is why our commit time rises with
  the file while golem-db's stays flat: golem-db keeps record cells and
  postings in flat tables that are overwritten in place.
- The table at commit 10,000: 2.1 million objects with collection on
  (1.56 GiB stored, 2.53 GiB of pages), 7.1 million without.

### Which maps the objects belong to

Measured 2026-11-29 on the memory engine with records of the same shape
(eight indexed attributes, a payload field), 20 blocks of 17 creates at
each size (`the_maps_a_load_benchmark_block_writes_to` in
`crates/arkiv-db/tests/it/rehash.rs`, ignored by default). Objects a block
stages, per map:

| Records | All | Terms | Postings | Key bindings | Rows |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 1,000 | 477 | 278 (58%) | 120 (25%) | 56 (12%) | 22 (5%) |
| 10,000 | 567 | 296 (52%) | 177 (31%) | 69 (12%) | 23 (4%) |
| 50,000 | 593 | 308 (52%) | 182 (31%) | 80 (13%) | 23 (4%) |
| 136,000 | 652 | 310 (48%) | 229 (35%) | 87 (13%) | 24 (4%) |
| 170,000 | 657 | 309 (47%) | 237 (36%) | 86 (13%) | 24 (4%) |

- The total at 136,000 records agrees with the store's counter in the
  benchmark (636 at 4 GiB).
- **The index is 83% of the objects**: a record's 16 term entries (a value
  term and an existence term per attribute) and their postings.
- **Key order decides the cost per entry.** Rows are keyed by the record
  id, which grows by one, so 17 new rows share one path: 1.4 objects per
  record. Key bindings are keyed by the record key, which is random: 5
  objects per record.
- In bytes the rows are the largest part (50 KiB of 149 KiB with the 1 to
  4 KiB payloads used here), in one object per record.

## Two settings of our engine

Measured with collection off. The same scenario on our engine with one
thing changed
(`ARKIV_REDB_QUICK_REPAIR=0`; `ARKIV_REDB_CACHE_MIB=4096` with
`ARKIV_OBJECT_CACHE_MIB=1024` and `ARKIV_OBJECT_CACHE_ENTRIES=2000000`):

| | Defaults | Quick repair off | Large caches |
| --- | ---: | ---: | ---: |
| Commit p50, fill | 23.6 ms | 22.3 ms | 25.1 ms |
| Commit p50, mixed | 44.6 ms | 43.8 ms | 45.3 ms |
| Written per commit, fill | 10.8 MiB | 10.4 MiB | 10.8 MiB |
| top `project` and `status` | 57.6 ms | 59.7 ms | 31.5 ms |
| `project` 40 and `status` | 13.2 ms | 13.9 ms | 2.3 ms |
| range 10% | 207 ms | 208 ms | 38.4 ms |
| range 50% | 1,963 ms | 1,873 ms | 193 ms |
| `status` (25%) | 0.40 ms | 0.43 ms | 0.70 ms |

- Quick repair explains about 4% of the bytes written at this file size
  (4 GiB to 6 GiB) and none of the commit time. At Kenobi's size it
  dominates ([below](#write-volume-of-the-node-at-kenobi-size)).
- The caches do nothing for writes. They make the wide queries 2 to 10
  times faster; with them a 10% range is 1.4 times golem-db's time and a
  50% range 3 times. The two caches were raised together, so which one
  matters is not determined. The cheap single-term queries got slower
  (0.40 ms to 0.70 ms); not investigated.

## A durable commit every 64 commits

Measured 2026-11-28, after the node got this as its default
(`--state-durable-every`, 0.1.0-alpha.11). The node's default does not
reach this benchmark: the adapter opens the store with every commit
durable. `ARKIV_REDB_DURABLE_EVERY=64` is a measurement switch of the
adapter for it. All three runs were made again on the same day, same
scenario and setup as above, collection on; our engine at `ab373cf` plus
the switch.

| | golem-db | Ours, every commit durable | Ours, durable every 64 |
| --- | ---: | ---: | ---: |
| **Fill, 8,000 blocks** | | | |
| Time in blocks | 128 s | 499 s | 303 s |
| Operations per second | 1,062 | 273 | 449 |
| Commit p50 | 8.1 ms | 59.3 ms | 28.5 ms |
| Commit mean | 10.3 ms | 56.4 ms | 32.0 ms |
| Commit p99 | 84.4 ms | 78.9 ms | 344.5 ms |
| Block p50 | 14.1 ms | 65.3 ms | 34.5 ms |
| Written per commit, mean | 1.6 MiB | 28.3 MiB | 4.6 MiB |
| **Mixed, 2,000 blocks** | | | |
| Time in blocks | 61 s | 275 s | 194 s |
| Operations per second | 846 | 189 | 268 |
| Commit p50 | 14.7 ms | 121.0 ms | 70.8 ms |
| Commit mean | 19.3 ms | 121.4 ms | 80.6 ms |
| Commit p99 | 106.3 ms | 150.1 ms | 613.2 ms |
| Block p50 | 26.1 ms | 137.3 ms | 88.1 ms |
| Written per commit, mean | 3.5 MiB | 54.8 MiB | 9.8 MiB |
| File at the end | 2.3 GiB | 4.0 GiB | 4.0 GiB |

golem-db's bytes are MDBX's page counters, ours the kernel's count for the
process (`write_bytes`), as in the first table's note.

- **Bytes written fall to a sixth** (28.3 to 4.6 MiB per commit in the
  fill, 54.8 to 9.8 MiB in the mixed phase): 2.8 times golem-db's instead
  of 16 to 17 times. Pages that several commits dirty are written once, and
  the allocator state is saved once in 64 commits.
- **Blocks take 40% less time in the fill and 30% less in the mixed
  phase.** The gap to golem-db goes from 3.9 and 4.5 times to 2.4 and 3.2
  times.
- **A commit that is not durable still takes 28 ms** (golem-db: 8 ms,
  durable). What is left is the work of the commit itself, the page writes
  per tree node described [above](#what-a-commit-writes), not the flush.
- **The tail gets worse.** The durable commit carries the flush of the 64
  before it: about one commit in 64 takes 450 ms at the end of the fill and
  650 ms in the mixed phase, against a p99 of 79 and 150 ms with every
  commit durable.
- **Queries do not change**: every query within 10% of the run with every
  commit durable, except top and random `$owner` at 8,000 commits (13% and
  12% slower, 0.05 and 0.2 ms); all matched golem-db's counts.
- Run to run, the same build differs by 5% to 25%: golem-db's fill took
  158 s on 2026-11-27 and 128 s here, ours 474 s and 499 s.

This is the state side of what the node does since 0.1.0-alpha.11. The
node also commits each block to `history.redb` durably (4 ms in the
[write-volume runs](state-write-volume.md)), which is what it replays from
after a crash. The adapter has no such record: with the switch, a crash
loses up to 63 acknowledged commits and nothing redoes them, so it stays a
measurement switch. A host that can feed the commits again from its own
chain could use it.

## 10,000 fill blocks, durable every 64, large caches

Run on 2026-11-28 with the same builds and setup as the section above. The
scenario is the 10,000-commit one with the mixed phase replaced by more
fill: 10,000 blocks of 17 creates, the 15 queries once at the end (170,000
records). Our engine ran twice with `ARKIV_REDB_DURABLE_EVERY=64`: with the
adapter's default caches (redb 256 MiB, objects 8 MiB), and with
`ARKIV_REDB_CACHE_MIB=4096`, `ARKIV_OBJECT_CACHE_MIB=1024` and
`ARKIV_OBJECT_CACHE_ENTRIES=2000000`.

| | golem-db | Ours, durable every 64 | The same with large caches |
| --- | ---: | ---: | ---: |
| Time in blocks | 168 s | 398 s | 392 s |
| Operations per second | 1,013 | 427 | 434 |
| Commit p50 / mean / p99 | 8.3 / 10.9 / 90.9 ms | 30.3 / 33.8 / 367.7 ms | 26.9 / 32.7 / 496.9 ms |
| Commit p50, first and last 1,000 blocks | 5.5 / 9.0 ms | 11.1 / 35.0 ms | 11.1 / 30.1 ms |
| Block p50 | 14.4 ms | 36.4 ms | 33.8 ms |
| Written per commit, mean | 1.7 MiB | 4.8 MiB | 4.8 MiB |
| Commits over 200 ms | 0 | 147, mean 396 ms | 146, mean 536 ms |
| File at end (length) | 2.4 GiB | 4.0 GiB | 4.0 GiB |

| Query at 10,000 commits (p50) | golem-db | Ours, default caches | Ours, large caches |
| --- | ---: | ---: | ---: |
| `status` (25%) | 1.00 ms | 0.41 ms | 0.67 ms |
| `status`, limit 10 | 0.61 ms | 0.05 ms | 0.07 ms |
| top `project` | 0.94 ms | 0.40 ms | 0.72 ms |
| top `project` and `status` | 1.5 ms | 67.6 ms | 36.0 ms |
| `project` 40 and `status` | 1.0 ms | 19.6 ms | 2.4 ms |
| random `project` and random `status` | 1.3 ms | 52.5 ms | 26.9 ms |
| random `project` and random `entityType` | 0.96 ms | 36.4 ms | 23.9 ms |
| top `$owner` | 0.70 ms | 0.43 ms | 0.64 ms |
| random `$owner` | 0.57 ms | 4.6 ms | 3.1 ms |
| random `ref` | 0.53 ms | 1.9 ms | 1.4 ms |
| random `id` (one record) | 0.009 ms | 0.113 ms | 0.104 ms |
| `$expiresAt` > (1%) | 2.2 ms | 2.5 ms | 3.1 ms |
| `$expiresAt` > (10%) | 33.1 ms | 262 ms | 46.6 ms |
| `$expiresAt` > (50%) | 77.2 ms | 1,122 ms | 139 ms |
| random `project` and `$expiresAt` > (10%) | 33.1 ms | 349 ms | 78.3 ms |

- **The caches do not help the fill**: 392 s against 398 s, which is
  inside the run-to-run variation. Commit p50 is 3 ms lower and the
  durable commit (one in 64) is slower, 536 ms against 396 ms on average.
- **golem-db fills 2.3 times faster** (block p50 2.3 to 2.5 times lower).
  Its commit time grows from 5.5 to 9.0 ms over the run, ours from 11 to
  30–35 ms.
- **The caches help the wide queries**: ranges 5 to 8 times faster, to 1.4
  to 1.8 times golem-db's time; the AND queries about twice as fast, still
  21 to 25 times golem-db's (2.4 times for `project` 40).
- Single-term queries are faster on our engine than on golem-db with the
  default caches (0.4 against 1.0 ms) and lose part of that with the large
  ones, as in [the earlier run](#two-settings-of-our-engine).
- All 15 queries return golem-db's counts in both runs.

## State layout 3

Measured 2026-11-30 on the engine at `34e2203`
([state layout 3](proposals/2026-11-29-state-layout-3.md): leaf buckets and
chunked postings), with the same machine, scenarios, seed and adapter
settings as the two sections above. golem-db ran again on the same day and
repeated its 2026-11-28 times within 1%. The layout-2 columns are the
2026-11-28 runs. The Kenobi follower was not running this time.

Every query matched and returned the same number of records as golem-db in
all four layout-3 runs.

The 10,000-commit scenario (8,000 fill blocks, 2,000 mixed):

| | golem-db | Layout 2, every commit durable | Layout 3, every commit durable | Layout 2, durable every 64 | Layout 3, durable every 64 |
| --- | ---: | ---: | ---: | ---: | ---: |
| **Fill, 8,000 blocks** | | | | | |
| Time in blocks | 128 s | 499 s | 298 s | 303 s | 189 s |
| Operations per second | 1,060 | 273 | 457 | 449 | 719 |
| Commit p50 | 8.1 ms | 59.3 ms | 32.7 ms | 28.5 ms | 14.7 ms |
| Commit mean | 10.3 ms | 56.4 ms | 30.9 ms | 32.0 ms | 17.5 ms |
| Commit p99 | 84.5 ms | 78.9 ms | 40.0 ms | 344.5 ms | 261.7 ms |
| Block p50 | 14.1 ms | 65.3 ms | 38.9 ms | 34.5 ms | 20.8 ms |
| Written per commit, mean | 1.6 MiB | 28.3 MiB | 14.7 MiB | 4.6 MiB | 2.8 MiB |
| **Mixed, 2,000 blocks** | | | | | |
| Time in blocks | 61 s | 275 s | 153 s | 194 s | 108 s |
| Operations per second | 846 | 189 | 339 | 268 | 480 |
| Commit p50 | 14.9 ms | 121.0 ms | 62.9 ms | 70.8 ms | 33.2 ms |
| Commit mean | 19.3 ms | 121.4 ms | 62.9 ms | 80.6 ms | 40.5 ms |
| Commit p99 | 107.3 ms | 150.1 ms | 78.2 ms | 613.2 ms | 443.9 ms |
| Block p50 | 26.3 ms | 137.3 ms | 76.8 ms | 88.1 ms | 47.3 ms |
| Written per commit, mean | 3.4 MiB | 54.8 MiB | 26.2 MiB | 9.7 MiB | 5.8 MiB |

Queries after commit 10,000 (136,000 records), p50, every commit durable,
default caches:

| Query | Matches | golem-db | Layout 2 | Layout 3 | Layout 3 / golem-db |
| --- | ---: | ---: | ---: | ---: | ---: |
| `status` (25%) | 34,245 | 0.89 ms | 0.43 ms | 0.46 ms | 0.51 |
| `status`, limit 10 | 34,245 | 0.50 ms | 0.050 ms | 0.053 ms | 0.11 |
| top `project` | 30,218 | 0.83 ms | 0.42 ms | 0.44 ms | 0.53 |
| top `project` and `status` | 7,423 | 1.30 ms | 59.2 ms | 8.52 ms | 6.5 |
| `project` 40 and `status` | 187 | 0.91 ms | 13.7 ms | 1.09 ms | 1.2 |
| random `project` and random `status` | 2,522 | 1.11 ms | 42.2 ms | 9.10 ms | 8.2 |
| random `project` and random `entityType` | 735 | 0.87 ms | 29.8 ms | 9.46 ms | 11 |
| top `$owner` | 13,904 | 0.64 ms | 0.40 ms | 0.40 ms | 0.62 |
| random `$owner` | 171 | 0.55 ms | 3.31 ms | 3.25 ms | 5.9 |
| random `ref` | 453 | 0.54 ms | 2.75 ms | 2.30 ms | 4.3 |
| random `id` (one record) | 1 | 0.009 ms | 0.11 ms | 0.092 ms | 10 |
| `$expiresAt` > (1%) | 1,354 | 1.72 ms | 2.06 ms | 1.11 ms | 0.65 |
| `$expiresAt` > (10%) | 13,486 | 27.4 ms | 203 ms | 7.05 ms | 0.26 |
| `$expiresAt` > (50%) | 67,857 | 68.0 ms | 1,610 ms | 57.6 ms | 0.85 |
| random `project` and `$expiresAt` > (10%) | 340 | 27.6 ms | 289 ms | 129 ms | 4.7 |

The 10,000 fill blocks (170,000 records), durable every 64:

| | golem-db | Layout 2 | Layout 3 | Layout 2, large caches | Layout 3, large caches |
| --- | ---: | ---: | ---: | ---: | ---: |
| Time in blocks | 167 s | 398 s | 246 s | 392 s | 241 s |
| Operations per second | 1,017 | 427 | 690 | 434 | 707 |
| Commit p50 | 8.3 ms | 30.3 ms | 15.3 ms | 26.9 ms | 13.9 ms |
| Commit mean | 10.9 ms | 33.8 ms | 18.3 ms | 32.7 ms | 17.7 ms |
| Commit p99 | 90.7 ms | 367.7 ms | 268.2 ms | 496.9 ms | 314.0 ms |
| Commit p50, first and last 1,000 blocks | 5.5 / 9.0 ms | 11.1 / 35.0 ms | 6.0 / 17.3 ms | 11.1 / 30.1 ms | 5.6 / 15.9 ms |
| Block p50 | 14.3 ms | 36.4 ms | 21.5 ms | 33.8 ms | 20.3 ms |
| Written per commit, mean | 1.7 MiB | 4.8 MiB | 3.0 MiB | 4.8 MiB | 2.9 MiB |
| Commits over 200 ms | 0 | 147, mean 396 ms | 140, mean 285 ms | 146, mean 536 ms | 140, mean 338 ms |

| Query at 10,000 fill blocks (p50) | golem-db | Layout 2 | Layout 3 | Layout 2, large caches | Layout 3, large caches |
| --- | ---: | ---: | ---: | ---: | ---: |
| `status` (25%) | 0.99 ms | 0.41 ms | 0.47 ms | 0.67 ms | 0.60 ms |
| `status`, limit 10 | 0.60 ms | 0.047 ms | 0.055 ms | 0.068 ms | 0.064 ms |
| top `project` | 0.93 ms | 0.40 ms | 0.46 ms | 0.72 ms | 0.58 ms |
| top `project` and `status` | 1.50 ms | 67.6 ms | 10.6 ms | 36.0 ms | 10.3 ms |
| `project` 40 and `status` | 1.01 ms | 19.6 ms | 1.18 ms | 2.42 ms | 1.26 ms |
| random `project` and random `status` | 1.26 ms | 52.5 ms | 10.8 ms | 26.9 ms | 11.6 ms |
| random `project` and random `entityType` | 0.95 ms | 36.4 ms | 10.9 ms | 23.9 ms | 11.4 ms |
| top `$owner` | 0.67 ms | 0.43 ms | 0.43 ms | 0.64 ms | 0.89 ms |
| random `$owner` | 0.55 ms | 4.62 ms | 4.22 ms | 3.07 ms | 3.11 ms |
| random `ref` | 0.52 ms | 1.88 ms | 1.62 ms | 1.41 ms | 1.37 ms |
| random `id` (one record) | 0.009 ms | 0.11 ms | 0.099 ms | 0.10 ms | 0.099 ms |
| `$expiresAt` > (1%) | 2.04 ms | 2.48 ms | 1.30 ms | 3.13 ms | 1.84 ms |
| `$expiresAt` > (10%) | 32.8 ms | 262 ms | 9.73 ms | 46.6 ms | 11.3 ms |
| `$expiresAt` > (50%) | 74.8 ms | 1,122 ms | 92.8 ms | 139 ms | 58.5 ms |
| random `project` and `$expiresAt` > (10%) | 33.0 ms | 349 ms | 141 ms | 78.3 ms | 48.5 ms |

- **Blocks take 38% to 44% less time than under layout 2**, in every
  setting. With a durable commit every 64, the fill is 1.5 times golem-db's
  time (was 2.4) and the mixed phase 1.8 times (was 3.2).
- **Commit p50 halves** (28.5 to 14.7 ms in the fill with a durable commit
  every 64; golem-db 8.1 ms, durable every commit). It still grows with
  the database: 6 ms over the first 1,000 fill blocks and 17 ms over the
  last, where golem-db goes from 5.5 to 9.0 ms.
- **Bytes written fall by 38% to 52%**: 2.8 MiB per commit in the fill with
  a durable commit every 64, 1.8 times golem-db's (was 2.9 times).
- **Wide ranges are at golem-db's level with default caches**: at 136,000
  records, 7 ms against 27 ms for 10% of the records and 58 ms against
  68 ms for half of them (layout 2: 203 ms and 1,610 ms). At 170,000
  records the 10% range is 10 ms against 33 ms and the 50% range 93 ms
  against 75 ms (59 ms with the large caches). A range reads whole term
  buckets and each term's ids from its entry.
- **AND of two large terms: 8.5 to 10.9 ms instead of 30 to 68 ms**, still
  6.5 to 11 times golem-db's. The time no longer follows the number of
  matches: the join still steps through the ids one at a time and seeks
  the other posting for each, where golem-db intersects bitmaps. The
  containers now allow the same; the planner does not use them that way
  yet.
- **A term and a range together** is 129 to 141 ms (was 289 to 349 ms),
  4.3 to 4.7 times golem-db's. Not investigated.
- **Rare terms and single records did not change** (random `$owner`, random
  `ref`, one record by `id`): 3 to 11 times golem-db's, as before.
- **The large caches matter much less**: with layout 2 they made ranges 5
  to 8 times faster, with layout 3 only the 50% range and the term-and-range
  query gain (1.6 and 2.9 times).

### Repeated on 0.2.0-alpha.1

The same six runs were made again on 2026-11-30 on the released engine
(main at `8f8fae3`, which is 0.2.0-alpha.1 without the code for files of
older releases), golem-db first. Every query matched golem-db's counts in
all four of our runs. Nothing moved: block times are within 1% of the runs
above, golem-db's too, and query p50 times within 10%.

| | golem-db | Every commit durable | Durable every 64 |
| --- | ---: | ---: | ---: |
| **Fill, 8,000 blocks** | | | |
| Time in blocks | 127 s | 300 s | 188 s |
| Operations per second | 1,071 | 453 | 724 |
| Commit p50 | 8.0 ms | 32.8 ms | 14.6 ms |
| Commit p99 | 83.0 ms | 49.3 ms | 262.6 ms |
| Written per commit, mean | 1.6 MiB | 14.7 MiB | 2.8 MiB |
| **Mixed, 2,000 blocks** | | | |
| Time in blocks | 61 s | 153 s | 108 s |
| Operations per second | 855 | 341 | 481 |
| Commit p50 | 14.4 ms | 62.8 ms | 33.1 ms |
| Commit p99 | 105.4 ms | 77.0 ms | 446.2 ms |
| Written per commit, mean | 3.4 MiB | 26.2 MiB | 5.7 MiB |

| 10,000 fill blocks, durable every 64 | golem-db | Default caches | Large caches |
| --- | ---: | ---: | ---: |
| Time in blocks | 166 s | 247 s | 238 s |
| Operations per second | 1,025 | 689 | 714 |
| Commit p50 | 8.2 ms | 15.2 ms | 13.8 ms |
| Commit p99 | 89.2 ms | 271.4 ms | 314.5 ms |
| Commit p50, first and last 1,000 blocks | 5.5 / 9.1 ms | 5.7 / 17.3 ms | 5.4 / 16.0 ms |
| Written per commit, mean | 1.7 MiB | 3.0 MiB | 2.9 MiB |

| Query after commit 10,000 of the mixed scenario (p50) | golem-db | 0.2.0-alpha.1 | Ours / golem-db |
| --- | ---: | ---: | ---: |
| `status` (25%) | 0.90 ms | 0.42 ms | 0.46 |
| top `project` and `status` | 1.32 ms | 7.89 ms | 6.0 |
| random `project` and random `entityType` | 0.88 ms | 9.30 ms | 11 |
| random `$owner` | 0.56 ms | 3.54 ms | 6.3 |
| random `id` (one record) | 0.009 ms | 0.093 ms | 10 |
| `$expiresAt` > (10%) | 25.7 ms | 7.78 ms | 0.30 |
| `$expiresAt` > (50%) | 68.7 ms | 58.4 ms | 0.85 |
| random `project` and `$expiresAt` > (10%) | 25.8 ms | 130 ms | 5.0 |

The write volume of a node at Kenobi's size was measured on layout 3 the
same day ([state write volume](state-write-volume.md#state-layout-3-at-kenobis-size)):
it does not change. At 16.8 million records both layouts write about six
tree objects per index entry, and the store spends five or six pages on
each ([what a commit writes](#what-a-commit-writes)). The halved object
count above belongs to this benchmark's size, where paths are short.

## Read-path changes and a 2 GiB object cache

Measured 2026-12-03 on main after `ed0efaf` with the decoded-node cache
defaulting to 2 GiB (8 MiB before; the adapter's `ARKIV_OBJECT_CACHE_MIB`
follows the engine's default), same machine, scenarios, seed and 8 GiB
cgroup as above. No node ran meanwhile. The engine since 0.2.0-alpha.1
differs in the read path only ([read study](read-study.md)): objects hashed
once with the assembly keccak, one store transaction per read, posting set
operations by chunk.

Every query matched and returned the same number of records as golem-db in
all of our runs.

The 10,000-commit scenario, durable every 64. "8 MiB" is today's build with
`ARKIV_OBJECT_CACHE_MIB=8` and `ARKIV_OBJECT_CACHE_ENTRIES=16384`:

| | golem-db | 0.2.0-alpha.1 | Today, 8 MiB | Today, 2 GiB |
| --- | ---: | ---: | ---: | ---: |
| **Fill, 8,000 blocks** | | | | |
| Time in blocks | 130 s | 188 s | 185 s | 178 s |
| Operations per second | 1,047 | 724 | 737 | 764 |
| Commit p50 | 8.2 ms | 14.6 ms | 14.7 ms | 14.4 ms |
| Commit p99 | 84.6 ms | 262.6 ms | 263.9 ms | 262.7 ms |
| **Mixed, 2,000 blocks** | | | | |
| Time in blocks | 62 s | 108 s | 105 s | 116 s |
| Operations per second | 844 | 481 | 494 | 450 |
| Commit p50 | 14.9 ms | 33.1 ms | 32.8 ms | 36.4 ms |
| Commit p99 | 106.8 ms | 446.2 ms | 442.0 ms | 469.5 ms |

With every commit durable and the 2 GiB cache: fill 291 s (300 s on
0.2.0-alpha.1), mixed 161 s (153 s). 10,000 fill blocks, durable every 64:
235 s (247 s).

Queries after commit 10,000 (p50; ours durable every 64):

| | golem-db | 0.2.0-alpha.1 | Today, 8 MiB | Today, 2 GiB | 2 GiB / golem-db |
| --- | ---: | ---: | ---: | ---: | ---: |
| `status` (25%) | 0.90 ms | 0.42 ms | 0.43 ms | 0.58 ms | 0.65 |
| `status`, limit 10 | 0.50 ms | 0.050 ms | 0.050 ms | 0.062 ms | 0.12 |
| top `project` | 0.84 ms | 0.41 ms | 0.41 ms | 0.56 ms | 0.67 |
| top `project` and `status` | 1.32 ms | 7.94 ms | 0.55 ms | 0.72 ms | 0.54 |
| `project` 40 and `status` | 0.92 ms | 1.01 ms | 0.67 ms | 0.83 ms | 0.90 |
| random `project` and random `status` | 1.11 ms | 8.97 ms | 4.10 ms | 2.29 ms | 2.1 |
| random `project` and random `entityType` | 0.88 ms | 9.93 ms | 4.83 ms | 2.35 ms | 2.7 |
| top `$owner` | 0.65 ms | 0.41 ms | 0.41 ms | 0.59 ms | 0.91 |
| random `$owner` | 0.56 ms | 3.60 ms | 2.34 ms | 1.79 ms | 3.2 |
| random `ref` | 0.56 ms | 2.28 ms | 1.46 ms | 1.03 ms | 1.8 |
| random `id` (one record) | 0.009 ms | 0.094 ms | 0.082 ms | 0.095 ms | 11 |
| `$expiresAt` > (1%) | 1.78 ms | 1.14 ms | 1.08 ms | 1.30 ms | 0.73 |
| `$expiresAt` > (10%) | 27.8 ms | 7.32 ms | 6.71 ms | 6.97 ms | 0.25 |
| `$expiresAt` > (50%) | 70.4 ms | 58.7 ms | 45.5 ms | 43.8 ms | 0.62 |
| random `project` and `$expiresAt` > (10%) | 25.9 ms | 130 ms | 77.6 ms | 28.7 ms | 1.1 |

- **The read-path changes** (the "8 MiB" column against 0.2.0-alpha.1)
  made every query that combines postings faster, up to 14 times (top
  `project` and `status`), and left blocks as they were.
- **The 2 GiB cache is a trade at this size.** It helps the queries that
  read many index nodes (random `project` and `$expiresAt`: 78 ms to
  29 ms; the two random AND queries: 4 to 5 ms down to 2.3 ms). It costs
  0.15 ms on a page of 100 from a large posting after the mixed phase
  (0.43 to 0.58 ms) and about 10% of the mixed phase's block time (commit
  p50 32.8 to 36.4 ms). A run in a 24 GiB cgroup gave the same times, so
  it is not the memory cap. At the end of the fill the two random AND
  queries were slower with it (3.9 to 5.8 ms) and faster after the mixed
  phase; not explained.
- **This state is small** (136,000 records, a 4 GiB file that the store's
  256 MiB page cache and the kernel hold whole), so a cache hit saves
  decoding, not a file read. On the 16.8-million-entity node, where a miss
  is three file reads, the same cache cut the CPU per read to less than
  half ([read study](read-study.md#sizes-on-the-new-build)).
- **Against golem-db**: 9 of the 15 queries are faster on our engine;
  reading one record by a unique value is 11 times slower (0.095 ms) and
  the random two-term queries 2 to 3 times; blocks take 1.4 times as long
  in the fill and 1.9 times in the mixed phase.

With the size the kit now takes under this cap (256 MiB, 1/32 of 8 GiB:
[Running it](#running-it)) the same scenario gave 193 s for the fill and
110 s for the mixed phase, every count matching golem-db's again. Its
query times lie between the two columns above or within a few tenths of a
millisecond of them: a page of 100 by `status` 0.50 ms, the two random AND
queries 5.2 and 5.5 ms, random `project` and `$expiresAt` 37.7 ms. Block
times of the three cache sizes differ by less than 10%, about what two runs
of one setting differ by in the fill.

golem-db ran four times that day. Its first run and its 10,000-fill run had
blocks 16 to 21% slower than on 2026-11-30 (154 s for the fill instead of
127 s; commit p50 10.7 ms instead of 8.0), with query times unchanged. Two
later runs, one with the benchmark binary of 2026-11-30 and one with the
day's, gave the earlier times (128 s and 130 s). The cause was not found;
the table has the last run. Our runs between them show no such shift
against 2026-11-30.

## Under the benchmark runner

golem-db's benchmarks are run by a
[benchmark runner](https://github.com/scx1332/golem-db-bench-runner): it
reads `crates/bench/suites.toml` from the commit it measures, builds with
`just <build>`, runs each scenario with `just <run> <scenario> <out>
<db_dir>` in a systemd unit under the suite's memory cap, and copies the
result files into ClickHouse. This repository has the same two files, so the
same runner measures our engine:

- `crates/bench/suites.toml`: golem-db's load suites under their names
  (`load-smoke`, `load-standard`, `load-large`) and `load-10k`, the standard
  scenario cut to 10,000 commits (`conformance/golem-db/scenarios-scaled`).
  The Criterion suites are not mirrored.
- `Justfile`: `load_bench_build` checks out golem-db's benchmark at the
  kit's `BENCH_REV` and builds it on `golem-api`; `load_bench` runs one
  scenario on the arkiv engine. The kit's files go under `target/`, which
  the runner keeps between jobs.
- The build recipe fetches golem-db, so the runner's unit for this
  repository needs the network (`unit_properties = []` in its config;
  golem-db's own jobs run with `PrivateNetwork=yes`).
- The object cache follows the rule for memory-restricted setups from the
  unit's memory limit (8G: 256 MiB). No other switch is set: every commit
  is durable, as in the adapter's defaults.
- Different from golem-db's results: bytes written come from
  `/proc/self/io` and syncs are 0, `tables.csv` has one line per file, and
  the compiler the runner records is the checkout's default, not the one
  golem-db's `rust-toolchain` builds the benchmark with.

First run, 2026-12-08, on the build machine with a local ClickHouse: both
engines' jobs ran and loaded (`load-smoke`, then `load-10k` on golem-db
`a6534f7` and on this repository). In `load-10k` all 30 query rows matched
and returned the same counts on both engines; our throughput was 408
operations per second against golem-db's 642, and our file 4.1 GiB against
5.2 GiB. It is one run per engine, so not a measurement to decide from.

## The longer run, as far as it went

The full `arkiv.toml` (75,000 commits, the file ends at twice the memory
cap) was started on both engines and stopped; the two partial runs overlap
on the first 46,000 commits.

| At commit | golem-db commit p50 | Ours | golem-db file | Ours |
| ---: | ---: | ---: | ---: | ---: |
| 10,000 | 11.4 ms | 25.7 ms | 2.4 GiB | 4.0 GiB |
| 20,000 | 11.3 ms | 30.7 ms | 4.6 GiB | 9.0 GiB |
| 40,000 | 12.0 ms | 50.9 ms | 9.2 GiB | 18.0 GiB |
| 46,000 | 13.7 ms | 79.6 ms | 10.6 GiB | 20.0 GiB |

Our run was made with collection off. Our commit time grows with the file;
theirs stays flat while the file fits in memory. Our run used a 128 KiB readahead and theirs 3 MiB (next
paragraph), which does not matter before the file outgrows the cap.

golem-db did not get through its run in reasonable time on this machine.
Once its file passed the 8 GiB cap, its block time rose from about 20 ms
to about 780 ms (seal 570 ms) with the array reading 1.15 GB/s, and it was
at commit 67,044 after 194 minutes. The array's readahead is 3 MiB
(`/sys/block/md2/queue/read_ahead_kb` = 3072; a single drive has 128), and
MDBX reads through a memory mapping, so every page fault pulled in 3 MiB
and pushed useful pages out of the cgroup. A rerun with 128 KiB was started
with our engine first and stopped before golem-db's turn, so how golem-db
does past memory with a small readahead is not measured.

## Write volume of the node at Kenobi size

Looking for the cause of the bytes written led to the Kenobi follower
(`node.redb` 106 GiB, 2 s blocks, a handful of records per block):

| Measured on the follower | Value |
| --- | ---: |
| State objects written per block (engine counter) | 4.4 KiB |
| Bytes reaching the device per block (`/sys/block/md2/stat`, 30 blocks) | 14 MiB |
| The same from `/proc/PID/io` `write_bytes` (50 blocks) | 14.9 MiB |
| State commit time, mean | 38 ms |

A system-call trace of three blocks shows where it goes: each state commit
writes about 78 chunks of 512 KiB at 52 fixed places spread evenly over the
file, 2 GiB apart, and about 35 pages of 4 KiB. The 4 KiB pages are the
data. The 512 KiB chunks are redb's saved allocator state, one per 2 GiB
region of the file, written in full on every commit whether the region
changed or not. That is what quick repair does (redb 4.3.0,
`commit_inner`: the allocator-state table is deleted and rebuilt with every
region's state), and its cost is proportional to the file size, not to the
block: about 0.13 MiB per GiB of file per commit. The earlier measurement of quick repair
([redb experiment](redb-experiment.md)) saw the growth but stopped at
1 GiB.

At 2 s blocks this is 7 MiB/s, about 600 GiB a day, on a 106 GiB database
that changes by a few KiB per block. The producer was not measured; it
runs the same store on a file of the same size.

## Options

There are two costs with different remedies. The first one was measured
and decided afterwards: see [write volume of the state database](state-write-volume.md)
(durable state commit every N blocks, `--state-durable-every`). The second
is open.

Quick repair (14 MiB per block at Kenobi's size, whatever the traffic):

| Option | Effect | Price |
| --- | --- | --- |
| Turn quick repair off | The cost goes away | An unclean stop is followed by redb's full repair, which reads the whole file at least once (measured up to 1 GiB, not at 106 GiB) |
| Make the state commit durable every N blocks | The cost divided by N, and N times fewer syncs | A crash loses up to N blocks of state, which the node must rebuild from its block history; whether it can today was not checked |
| Change redb to save only the regions that changed | The cost follows the traffic | A patch to carry or to get upstream |

Random pages per tree node (grows with traffic and with the file):

| Option | Effect | Price |
| --- | --- | --- |
| Durable commit every N blocks (as above) | Pages dirtied by several blocks are written once; estimated 45% fewer pages at N = 10, not measured | As above |
| Fewer, larger tree nodes | The store's cost is per object, not per byte | An engine format change. Built as [state layout 3](proposals/2026-11-29-state-layout-3.md): 309 objects per block instead of 650, [commits twice as fast](#state-layout-3) |
| A log-structured store for the objects, behind the store interface | A commit becomes a sequential append of about 250 KiB, plus compaction in the background | A new store crate; the crash and recovery validation done for redb has to be repeated |
| Key tree nodes by position instead of by hash | Nodes written together are stored together; writes approach the logical size | Engine, store, garbage collection and on-disk format all change, and it interacts with the 256-block history |

Both cheap ones were then measured on copies of the Kenobi database
([results](state-write-volume.md)): quick repair off costs a 58-minute
restart after a kill, and a durable commit every 64 blocks (the node's
default since 0.1.0-alpha.11) brings the node from 13.8 to 0.67 MiB per
block. The page estimate in the second table (45%
fewer pages at N = 10) did not hold for the node: the data pages stay at
about 0.44 MiB per block whatever N is.

## Decisions

- **No bitmap postings for now** (2026-11-27). Postings stay one entry per
  record in the versioned state tree. The known cost is the AND and
  wide-range gap above. It may make sense later.
- **Reversed on 2026-11-29**: chunked postings and leaf buckets are to be
  made together as [state layout 3](proposals/2026-11-29-state-layout-3.md),
  with the mirror chain rebuilt on a new version. Built and measured on
  2026-11-30 ([results](#state-layout-3)); released as 0.2.0-alpha.1.
- Carried over: no metering, no Blake3
  ([comparison](golem-db-api-comparison.md)).

## Not determined

- Why the kernel counts up to twice the bytes the store hands to the file.
- How the page writes per object continue to grow past 4 GiB with
  collection on (the 46,000-commit run was made with collection off).
- Why one-record and rare-term lookups are 4 to 14 times slower (layout 3
  did not change them).
- What an AND costs when the planner intersects containers instead of
  stepping through ids, and why a term with a range is still 4 to 5 times
  slower than golem-db's.
- The page writes per object under layout 3.
- The same queries without the total.
- Which of the two caches helps the wide queries, and what larger caches
  cost the node in memory at Kenobi size.
- The full 75,000-commit scenario on either engine with a 128 KiB
  readahead.
- The places in the adapter that a single-writer benchmark cannot show:
  readers waiting for a commit, sorted queries, offset paging, immutable
  data.

The result files are on the measuring machine only
(`~/scx1332/api-compare/bench-out`).
