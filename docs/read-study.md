# Read study: what queries read from the state database

A follower of chain 61122026 was rebuilt with the read trace
(`docs/read-trace.md`) and put under a read-only query load for a night
(2026-12-02 to 2026-12-03), first as released, then with larger caches, then
with the changes the first results suggested. This note records what the
queries read, where the time went, what was changed, and what remains.

The tools are in `scripts/read-study/`.

## Summary

- **Every object read is three scattered 4 KiB file reads.** Objects are
  keyed by hash in redb tables, so a read descends a B-tree (two interior
  pages and a leaf) to a place unrelated to the object's neighbours in the
  trie. The offsets are spread evenly over the 89 GB file.
- **On the released build most of the CPU was hashing.** A profile under
  load had about 56% of the node's CPU in keccak256: each object was hashed
  twice per read (by the store and by the cache), with the portable
  implementation.
- **Three query shapes took nearly all the time**: pages over a wide lone
  range (86% of the wall time of the mixed load, most of them ending at the
  30 s deadline), `ORDER BY` pages (fetch-and-sort of every match) and AND
  counts of large postings (27% of one shape refused for the read budget).
- **Five commits changed that** (`2f8b8ee`, `39cbe9e`, `c635e22`,
  `9df05ce`, `3f64ac4`, after the trace itself, `df86765`). On the same
  load with the same 8 MiB caches the CPU per read fell from 131 ms to
  8.4 ms, the reads not answered from 805 of 158,763 to none, and the
  object reads per read from 1,190 to 305. As fast as the clients can
  send, the node answers 133 reads per second with one client and 617 with
  32, where the released build answered 17 and 148.
- **The new build answers as the released one does.** 273 pages, counts
  and entity reads at one block were identical on the follower and on a
  node running the released build; four more were answered only by the new
  build, which can afford them.
- **redb spends a third of the remaining CPU on nothing.** While commits
  are not durable (the follower syncs every 64th), every read that misses
  redb's page cache walks its empty write buffer. One added condition in
  redb removes it: 43% more reads per second at 32 clients. It is not in
  the repository; the decision is the owner's.
- **The 8 MiB decoded-node cache is too small for this state.** With
  256 MiB the CPU per read falls from 8.2 to 4.9 ms, with 1 GiB to 3.7 ms.
  A cache takes two to three times its configured size in resident memory
  (1.2 and 2.7 GiB for the node). redb's own page cache gave no latency at
  any size tried and costs 2.5 times its size.
- **What remains after that**: range counts walk the term map term by term,
  cold reads cost one drive read per object, and one sorted page in ten
  walks the index in vain before sorting.

## Setup

**Node.** A follower of chain 61122026 (the Sourcify v4 dataset) on state
layout 3, keeping 1,800 blocks of state, `--read-concurrency 64`, state
commits durable every 64 blocks. 16,833,783 live entities: 9,274,151
`sourcify.v4.contract`, 5,479,137 `code`, 1,172,428 `source`, 907,022
`compilation`. `node.redb` is about 89 GB. Only contracts hold `verifiedat`,
`compilerversion`, `name`, `matchid`, `blocknumber` and `address`.

**Machine.** AMD Ryzen 5 3600 (6 cores, 12 threads), 62 GB of memory, three
NVMe drives in RAID 0. The producer's follower was the only node on it; the
load generator ran on the same machine.

**Load** (`scripts/read-study/load.py`). User actions drawn by weight, with
values sampled from the dataset, chosen zipf-distributed or uniformly:

| class | weight | calls |
|---|---:|---|
| `contract_by_address` | 22 | page `chainid = N AND address = A`, attributes |
| `contract_flow` | 14 | page by address, then `getEntity` of what it found |
| `by_hash` | 14 | `arkiv.schema = S AND hash = H` for code, source, compilation |
| `get_entity` | 14 | `getEntity` by key |
| `by_deployer` | 6 | page `deployer = A`, attributes, limit 50 |
| `by_name` | 5 | count, then page of keys, limit 50 |
| `contracts_same_code` | 4 | page `runtimecodehash = H`, keys, limit 50 |
| `count_term` | 4 | count of one term |
| `range_matchid` | 4 | count and page of `matchid >= A AND matchid < B`, widths to 100, 10,000 and 1,000,000 |
| `count_and` | 3 | counts of two or three ANDed terms |
| `range_blocknumber` | 3 | page of a block number range, attributes |
| `range_verifiedat` | 2 | count of a `verifiedat` range |
| `page_walk` | 2 | pages of `compilerversion = V` with attributes, following the cursor |
| `order_by` | 1 | `compilerversion = V ORDER BY verifiedat:u64 DESC`, keys, limit 20 |
| `total_count` | 1 | count of everything |

A configuration ran the mixed load twice (zipf, then uniform values; 8
clients, 50 actions per second) and then every class alone (1 client, 20
actions per second). The state file was dropped from the kernel page cache
before each configuration.

**Configurations.**

| | build | decoded-node cache | redb page cache | phases |
|---|---|---|---|---|
| A | released + trace (`df86765`) | 8 MiB (default) | 8 MiB (default) | mixed 2 × 2,700 s, classes 240 s |
| S | the same | default | default | throughput at 1, 4, 16, 32 clients |
| B | the same | 2 GiB | default | mixed 2 × 1,800 s, classes 120 s |
| C | the same | default | 2 GiB | as B |
| D | the same | 2 GiB | 2 GiB | as B |
| G | `9df05ce` | default | default | as B, with CPU profiles |
| H | `9df05ce` | 2 GiB | 2 GiB | as B, with CPU profiles |
| T | `9df05ce` | default | default | as S |
| U | `9df05ce` with a guard in redb (see Throughput) | default | default | as S |
| M1 | `9df05ce`, `MALLOC_ARENA_MAX=2` | 2 GiB | 2 GiB | the first 900 s of H's mixed load |
| N1 | `9df05ce` | 1 GiB | default | as M1 |
| N2 | `9df05ce` | 256 MiB | default | as M1 |
| P1 | `9df05ce` | 1 GiB | 1 GiB | as M1 |
| V | `3f64ac4` | default | default | the differential check, `order_by` alone, 600 s of G's mixed load |
| W | `3f64ac4` | default | default | the differential check three times in a row |

A, G and V saw the same requests (the same seeds), as did D, H, M1, N1, N2
and P1, and S, T and U. The released build is `0.2.0-alpha.1`; A to D ran
its code with the trace added.

## What is read

### An object read

The state is seven maps of trie nodes and value objects, each object stored
under its keccak256 in a redb table. A read of one object is a B-tree
lookup: 3.00 file reads per object in every phase of A, 99.4% of them
exactly 4,096 bytes. Of 19.9 million listed file reads in A's mixed phase,
three were adjacent to the one before. The file offsets are spread evenly
over the file: nothing about the order of a query's reads matches the order
on disk.

Time per object read on the new build (G, mixed load, the read and its
decoding; the kernel page cache held 9 to 13 GB of the file, so part of
these waited for the drive):

| object | bytes | µs |
|---|---:|---:|
| rows branch | 534 | 22 |
| rows bucket | 551 | 35 |
| rows value (an entity's row) | 1,577 | 51 |
| postings branch | 386 | 24 |
| postings bucket | 404 | 37 |
| postings value (a chunk of ids) | 1,227 | 24 |
| terms branch | 459 | 62 |
| terms bucket | 385 | 42 |

On the released build the same reads took 42 to 95 µs, with every core
busy.

### By map

Object reads of the mixed load (zipf values), by the map they belong to:

| map | A: object reads | share | bytes share | G: object reads | share | bytes share |
|---|---:|---:|---:|---:|---:|---:|
| rows (entities by id) | 167,337,986 | 88.5% | 98.8% | 11,802,648 | 26.0% | 56.2% |
| terms (attribute values) | 19,193,660 | 10.2% | 0.9% | 30,563,525 | 67.4% | 33.5% |
| postings (ids per value) | 2,373,260 | 1.3% | 0.3% | 2,703,790 | 6.0% | 9.7% |
| keys (id by entity key) | 92,270 | 0.0% | 0.0% | 273,583 | 0.6% | 0.6% |
| all | 189,005,775 | | 646 GB | 45,343,673 | | 26.6 GB |

A ran 2,725 s (158,763 reads), G 1,800 s (148,679 reads). On the released
build the row map was nearly everything: pages and sorts that loaded rows
they did not return. On the new build two thirds of the object reads are
term-map nodes, read by range counts and range pages (a count of a range
visits every term in it).

With the default 8 MiB decoded-node cache the row map misses 68% of its
loads in A and the term map 93%; the posting map, whose upper levels are
shared by every query, misses under 1%.

### By query shape

Each class alone, one client, uniform values. Per request: median latency,
CPU time, node loads (through the cache), object reads (cache misses) and
thousands of read units charged. A is the released build, G the new one,
both with default caches.

| shape | A: p50 ms / CPU ms / loads / objects / k units | G: p50 ms / CPU ms / loads / objects / k units |
|---|---|---|
| `getEntity` | 0.18 / 0.22 / 23 / 0.3 / 1.6 | 0.10 / 0.12 / 18 / 0.4 / 1.5 |
| page `chainid = N AND address = A`, attributes, limit 2 | 0.81 / 0.58 / 33 / 6.8 / 1.7 | 0.62 / 0.38 / 33 / 7.0 / 1.7 |
| page `arkiv.schema = code AND hash = H`, limit 1 | 1.02 / 0.58 / 30 / 7.3 / 3.4 | 0.75 / 0.34 / 30 / 7.3 / 3.4 |
| page `deployer = A`, attributes, limit 50 | 2.66 / 2.99 / 235 / 38 / 32 | 2.53 / 2.25 / 226 / 37 / 31 |
| page `name = S`, keys, limit 50 | 0.54 / 1.64 / 389 / 31 / 54 | 0.52 / 1.15 / 392 / 32 / 54 |
| page `compilerversion = V`, attributes, limit 50 | 7.87 / 7.78 / 471 / 133 / 64 | 5.51 / 5.47 / 471 / 134 / 64 |
| page `blocknumber` range (to 10,000 wide), attributes, limit 50 | 20.6 / 20.2 / 891 / 569 / 91 | 14.9 / 14.7 / 880 / 560 / 91 |
| count of one term | 0.08 / 0.10 / 18 / 0.1 / 0.3 | 0.04 / 0.05 / 18 / 0.2 / 0.3 |
| count `verifiedat` range (to 1,000,000 wide) | 62 / 66 / 2,190 / 2,110 / 251 | 45 / 49 / 2,194 / 2,118 / 252 |
| count `matchid` range (to 1,000,000 wide) | 765 / 606 / 22,836 / 22,827 / 2,637 | 357 / 349 / 15,757 / 15,742 / 2,097 |
| count `name = S AND compilerversion = V` | 68 / 73 / 159,599 / 490 / 10,288; 320 of 1,199 refused | 9.2 / 11 / 2,538 / 510 / 811; none refused |
| count `compilerversion = V AND match = M AND optimizer = true` | 17 / 35 / 125,668 / 343 / 448 | 5.1 / 7.4 / 4,602 / 303 / 308 |
| page `matchid` range (to 1,000,000 wide), keys, limit 100 | 30,001 / 26,312 / 285,792 / 285,513 / 5,889; 8 of 9 at the deadline | 535 / 485 / 22,509 / 21,477 / 2,835; none |
| page `compilerversion = V ORDER BY verifiedat:u64 DESC`, keys, limit 20 | 542 / 818 / 82,919 / 21,926 / 673 | 101 / 183 / 29,346 / 8,754 / 943 |

What a request reads, in the released build:

- **`getEntity`**: the key map and the row, 23 node loads, nearly all from
  the cache when keys repeat.
- **A page by an exact term**: the term (about 15 node loads down the term
  map), its posting (3 to 5), then per returned entity its row: about 9 node
  loads (5.4 branches, an extension, a bucket) and the row's value object.
  The rows dominate: 471 loads and 133 object reads for 50 entities with
  attributes.
- **A range count** visits every term in the range in the term map: 22,800
  object reads for a `matchid` range a million wide.
- **A page over a wide lone range** tested the range on each candidate's
  row in id order when the range had more than 65,536 values: 285,000 row
  loads and the 30 s deadline.
- **An `ORDER BY` page** fetched the sort cell of every match and sorted:
  83,000 node loads and 21,900 object reads for a page of 20.
- **An AND count** walked the smaller posting id by id and looked each id
  up in the other: 160,000 node loads (all cached) and up to 25 million
  units for two large postings.

## Where the CPU went

A profile of the released build under the mixed load (config B) had about
56% of the node's CPU in the keccak-f permutation of the portable `keccak`
crate. Each object read hashed the object twice: the store checks
`keccak256(bytes) == id`, and the decoded-node cache checked it again.

The same profile of the new build (G, default caches, mixed load):

| share of CPU | where |
|---:|---|
| 19% + 6% | redb `PagedCachedFile::read` and `flush_lowest_priority`: on a page-cache miss with the cache full, redb tries to reclaim space from its write buffer and walks all 131 of its stripes, which are empty (below) |
| 16% | system calls, 12% of it `pread` (three per object read) |
| 5% | keccak256 (assembly) |
| 3.5% | `malloc` / `free` |
| the rest | decoding nodes and postings, the planner, iteration, JSON |

## What was changed

| commit | change | measured on the follower (A against G unless noted) |
|---|---|---|
| `2f8b8ee` | `getEntity` reads the row by key; a snapshot at the head is pinned from memory; a page whose range test fails on 2,048 candidates is planned again with the range's postings driving | wide `matchid` range page: 8 of 9 at the 30 s deadline, then 0.54 s and none; `getEntity` 23 node loads, then 18 |
| `39cbe9e` | an object is hashed once (the store's check is the cache's); one redb read transaction per request instead of one per object; assembly keccak (`asm-keccak`) | pages by an exact term: the same node loads and object reads at 60 to 75% of the CPU time; keccak 56% of the CPU, then 5% |
| `c635e22` | `ORDER BY` pages are read from the sort attribute's index when that is estimated cheaper; same rows, fetch-and-sort kept as the other path and as the fallback | `ORDER BY` page: 542 ms and 21,926 object reads, then 101 ms and 8,754 |
| `9df05ce` | AND counts, and the part of a sorted read that finds matches outside the index, combine postings chunk by chunk (16,384 ids at a time) instead of id by id | `name AND compilerversion` count: 68 ms, 159,599 node loads, 27% refused; then 9 ms, 2,538, none refused |
| `3f64ac4` | a range on the sort attribute starts and ends the index walk at its bounds; a sort whose matches cannot be counted quickly is bounded by its smallest posting | found by the differential check; see "Sorted reads on real data" |

The mixed load, the same requests, default caches:

| | A (released) | G (`9df05ce`) |
|---|---:|---:|
| reads | 158,763 in 2,725 s | 148,679 in 1,800 s |
| reads not answered (deadline, budget) | 805 | 0 of the load's (11 probes sent by hand during the phase aside) |
| CPU per read | 131 ms | 8.4 ms |
| object reads per read | 1,190 | 305 |
| bytes read from the store per read | 4.1 MB | 0.18 MB |
| `getEntity` p50 / p90 | 0.62 / 1.18 ms | 0.25 / 0.66 ms |
| page by address p50 | 1.07 ms | 0.62 ms |
| page `name = S`, limit 50, p50 | 8.9 ms | 3.6 ms |
| wide `matchid` range page p50 | 30,001 ms (613 of 787 failed) | 566 ms |
| `ORDER BY` page p50 | 859 ms | 130 ms |
| `name AND compilerversion` count p50 | 125 ms (190 of 760 refused) | 21 ms |

A's eight clients were held by the wide range pages (86% of the wall time),
so A did not reach the 50 actions per second it was asked for; G did, with
0.7 of a core busy on average.

### The differential check

`scripts/read-study/diffcheck.py` sends the same reads at one block to the
follower and to a node of the same chain running the released build, and
compares the answers: sorted pages (three sizes of filter, ascending and
descending, offsets, a missing attribute, AND, OR and range variants), plain
pages, range pages, counts (one term, AND, `!=`, OR) and entity reads.

On `9df05ce`: 195 of 195 pages and entity reads equal, 69 of 69 counts
equal. Answered only by the new build: `language = str('Solidity') ORDER BY
verifiedat:u64 DESC` (9.27 million matches, 0.1 s; refused by fetch-and-sort)
and three AND counts of large postings (7 to 74 ms; the released build runs
out of the read budget).

On `3f64ac4`: 273 of 273 equal (pages, entity reads and counts in one run),
and the same four answered only by the new build; the same again in each of
three further runs (W).

The check also times each read on both nodes. The other node is another
machine behind HTTPS, so only large differences mean anything. With the
follower warm (W's second and third run) it answered the 237 timed reads in
18.6 s against 47.5 s, and none took more than 1.5 times as long as on the
released build. In the first run after a restart, with nothing cached, two
sorted pages that end in fetch-and-sort of 17,000 and 24,000 rows took 7.4
and 11 s; warm they take 0.9 and 1.3 s, as on the released build.

### Sorted reads on real data

The check's traces showed two cases the first version of the index walk
handled badly; `3f64ac4` addresses both.

- **A match count the probe cannot take.** `compilerversion = V AND
  verifiedat >= u64(X) ORDER BY verifiedat:u64 ASC` cannot be counted within
  the 20,000-unit probe (the range has too many terms), so the walk was
  tried with a quarter of the budget: 6.4 million units and 0.5 to 5 s
  before fetch-and-sort answered, for a filter of 1,076 entities that
  fetch-and-sort alone answers for about 100,000 units. Now the smallest
  `Eq` posting bounds the matches and fetch-and-sort is taken at once, or
  the walk when the bound says it is cheaper: the eight reads of this kind
  in the check take 2 to 13 ms for small filters (6 to 13 ms on the
  released build) and 74 ms for a filter of 23,821 that the walk serves
  (1,369 ms on the released build).
- **A range on the sort attribute.** `verifiedat < u64(X) ORDER BY
  verifiedat:u64 DESC`, the page after a value already seen, walked from
  the newest value and passed everything above `X`. Now the walk starts at
  `X` and ends at the range's other end.

One case remains: **a filter correlated with the sort order.** The walk's
estimate assumes the matches are spread evenly over the sort attribute's
values. An old compiler version's contracts were all verified early, so
"newest first" passes millions of newer contracts before the first match;
the walk gives up after four times its estimate and fetch-and-sort answers.
In the load 10% of the sorted pages ended that way (97 of 953: 966 ms
median, against 80 ms for the 394 walks that succeeded and 159 ms for the
462 small filters sent to fetch-and-sort directly). Warm, the walk that
fails adds little time: two such pages of the check took as long as on the
released build and 8% longer. In units it adds a lot, about 4 million
instead of a few hundred thousand: a step of the walk is charged 10 to 20
units, as much as a row read, and takes a small fraction of its time.

## Caches

Two caches sit between a query and the file. The decoded-node cache holds
decoded trie nodes and values by hash (`ARKIV_STATE_NODE_CACHE_MIB`); redb's
page cache holds 4 KiB file pages (`ARKIV_STATE_PAGE_CACHE_MIB`). Both
default to 8 MiB. Under them the kernel's page cache held 9 to 20 GB of the
89 GB file by the end of a configuration.

### On the released build

The mixed load, zipf values; median latency and object reads per request:

| | A: 8 MiB + 8 MiB | B: node cache 2 GiB | C: page cache 2 GiB | D: both 2 GiB |
|---|---:|---:|---:|---:|
| `getEntity` | 0.62 ms, 6.8 | 0.36 ms, 2.0 | 0.66 ms, 6.6 | 0.33 ms, 2.0 |
| page by address | 1.07 ms, 14.9 | 0.87 ms, 5.4 | 1.20 ms, 15.2 | 0.71 ms, 5.3 |
| page `name = S`, limit 50 | 8.86 ms, 121 | 1.21 ms, 20 | 8.67 ms, 117 | 1.14 ms, 18 |
| file reads per object read | 2.88 | 1.82 | 1.81 | 0.81 |

- **The decoded-node cache is the one that lowers latency.** It removes the
  object reads of the upper trie levels, which every request repeats.
- **redb's page cache alone does not.** It removes a third of the file
  reads (the B-tree's interior pages) and no latency: those pages were in
  the kernel's page cache already, where a read costs a few microseconds.

### On the new build

The mixed load, zipf values (G's requests are A's, H's are D's: the same
mix, different draws):

| | G: 8 MiB + 8 MiB | H: 2 GiB + 2 GiB |
|---|---:|---:|
| CPU per read | 8.4 ms | 2.5 ms |
| wall time per read | 10.2 ms | 4.1 ms |
| object reads per read | 305 | 28 |
| file reads per read | 952 | 35 |
| `getEntity` p50 / p90 | 0.25 / 0.66 ms | 0.11 / 0.62 ms |
| page by address p50 | 0.62 ms | 0.33 ms |
| page `name = S`, limit 50, p50 | 3.55 ms | 0.54 ms |
| page `compilerversion = V`, attributes, limit 50, p50 | 6.1 ms | 4.2 ms |
| count `name AND compilerversion` p50 | 21 ms | 3.0 ms |
| count `verifiedat` range (to 1,000,000 wide) p50 | 54 ms | 13 ms |
| count `matchid` range (to 1,000,000 wide) p50 | 411 ms | 90 ms |
| wide `matchid` range page p50 | 566 ms | 101 ms |
| `ORDER BY` page p50 | 130 ms | 19 ms |
| miss rate of the term map / row map | 95% / 29% | 8.6% / 4.2% |

The large gains are the shapes that walk the term map: with 8 MiB the walk
of a range misses the cache on 95% of its nodes, with 2 GiB on 9%. H's CPU
profile is flat: no symbol above 4%.

### Cold values

With one client and uniformly chosen values (each request reads entities
nothing has read before) the caches change little, on either build:

| | G | H |
|---|---:|---:|
| page `deployer = A`, 50 entities: object reads / file reads | 37 / 110 | 13 / 17 |
| time in file reads | 1.96 ms | 1.75 ms |
| mean latency | 4.1 ms | 4.5 ms |
| `getEntity` mean latency | 0.40 ms | 0.52 ms |

The file reads that the caches remove are the cheap ones (93 of them for
0.2 ms: pages the kernel holds). What is left is one read from the drive
per cold object, 100 to 600 µs each, and the rows of a page are read one
after another. That is the price of the store's layout (an object's place in the
file is unrelated to its neighbours'), and a cache does not remove it.

### Memory

Resident anonymous memory of the node (`RssAnon`) at the end of the mixed
phases and of the configuration:

| | caches | after mixed (zipf) | after mixed (uniform) | at the end |
|---|---|---:|---:|---:|
| A (released) | 8 MiB + 8 MiB | 0.55 GiB | 0.60 GiB | 0.60 GiB |
| B (released) | node 2 GiB | 6.6 GiB | 7.5 GiB | 9.6 GiB |
| C (released) | page 2 GiB | 6.7 GiB | 6.9 GiB | 7.0 GiB |
| D (released) | both 2 GiB | 10.5 GiB | 12.4 GiB | 19.4 GiB |
| G (`9df05ce`) | 8 MiB + 8 MiB | 0.34 GiB | 0.35 GiB | 0.36 GiB |
| H (`9df05ce`) | both 2 GiB | 7.2 GiB | 7.9 GiB | 7.9 GiB |

- **The released build's figures kept growing** (D: 19.4 GiB). Its failing
  reads held hundreds of thousands of rows at a time on eight clients. The
  new build does not show it, and it was not looked into further.
- **The allocator's arenas are a small part.** M1 repeated the first 900 s
  of H with `MALLOC_ARENA_MAX=2`: 5.6 GiB against 6.5 GiB at the same
  moment, the same latencies.

### Sizes on the new build

The first 900 s of the mixed load (zipf values), the same requests except
G's; medians in milliseconds:

| | G: 8 MiB | N2: 256 MiB | N1: 1 GiB | P1: 1 GiB, page cache 1 GiB | H: 2 GiB, page cache 2 GiB |
|---|---:|---:|---:|---:|---:|
| resident memory at 900 s | 0.34 GiB | 1.2 GiB | 2.7 GiB | 5.2 GiB | 6.5 GiB |
| CPU per read | 8.2 ms | 4.9 ms | 3.7 ms | 3.6 ms | 2.5 ms |
| object reads per read | 299 | 124 | 70 | 70 | 32 |
| file reads per read | 928 | 369 | 208 | 110 | 41 |
| `getEntity` | 0.25 | 0.17 | 0.12 | 0.13 | 0.10 |
| page by address | 0.66 | 0.62 | 0.49 | 0.54 | 0.34 |
| page `name = S`, limit 50 | 3.5 | 0.72 | 0.56 | 0.57 | 0.52 |
| count `name AND compilerversion` | 21 | 8.7 | 3.3 | 3.3 | 3.0 |
| count `verifiedat` range | 57 | 48 | 25 | 24 | 14 |
| count `matchid` range | 424 | 281 | 150 | 154 | 93 |
| wide `matchid` range page | 544 | 101 | 102 | 105 | 89 |
| `ORDER BY` page | 138 | 79 | 35 | 34 | 22 |

- **The decoded-node cache takes two to three times its budget in resident
  memory**: 0.9 GiB more than G for 256 MiB, 2.4 GiB for 1 GiB. The budget
  counts the decoded nodes' payload (`retained_bytes`), not the
  allocator's overhead per allocation, the cache's own index or
  fragmentation.
- **256 MiB already takes 40% off the CPU per read**, and 1 GiB 55%. The
  shapes that walk the term map keep gaining up to 2 GiB.
- **redb's page cache is not worth its memory here.** P1 adds 1 GiB of it
  to N1: 2.5 GiB more resident memory, half the file reads, the same CPU
  and the same latencies. The kernel's page cache serves those pages.

## Throughput

The mixed load as fast as the clients can send it, default caches, three
minutes per step after a warm-up; reads answered per second:

| clients | S: released | T: `9df05ce` | U: `9df05ce`, redb guarded |
|---:|---:|---:|---:|
| 1 | 16.9 | 132.9 | 164.2 |
| 4 | 42.9 | 365.8 | 470.3 |
| 16 | 93.5 | 573.1 | 790.8 |
| 32 | 148.0 | 616.6 | 880.6 |
| not answered, all steps | 283 of 63,690 | 0 of 307,855 | 0 of 418,324 |
| `getEntity` p50 at 16 clients | 1.10 ms | 0.64 ms | 0.48 ms |
| CPU per read at 16 clients | 97 ms | 16.2 ms | 11.0 ms |

The new build answers four to eight times as many reads on the same
machine, and no read fails. Twelve hardware threads are busy from 16 clients
on (9.3 cores of CPU time in T), so the last step adds little.

### redb's read path with buffered commits

In T's profile at 16 clients 34% of the node's CPU is in two redb
functions: `PagedCachedFile::read` (29%) and `flush_lowest_priority` (5%).
The cause, in redb 4.3.0 (`src/tree_store/page_store/cached_file.rs`):

- After a commit that is not durable, redb keeps a flag that written pages
  may still be in its write buffer. The follower commits durably every 64
  blocks, so the flag is set nearly all the time.
- While it is set, a read that misses the page cache when the cache is full
  tries to make room by flushing the write buffer: it visits all 131 lock
  stripes of the buffer, tries each lock and looks for a page to write.
- Between blocks the write buffer is empty. The walk finds nothing, and
  every missed page pays for it; with an 8 MiB cache nearly every page
  misses.

U is the same tree with one condition added to that path (skip the walk
when the write buffer holds no bytes), built outside the repository.
`PagedCachedFile::read` falls to 1.4% of the CPU and the node answers 24%
more reads with one client and 43% more with 32. The latest redb (5.0.1)
has the same code. Nothing has been changed in the repository or reported
to redb; see the decisions below.

Fewer misses avoid most of the cost as well. A larger decoded-node cache
leaves fewer object reads (N1: 208 file reads per read where G has 928),
and with both caches at 2 GiB (H: 35) the profile shows none of this.

## What remains

In the order of what the measurements say each costs on the new build.

1. **redb's reclaim walk on a read miss.** 34% of the CPU at 16 clients
   with default caches; 24 to 43% more reads per second without it. Needs a
   patched redb or larger caches (decision 1).
2. **The cache defaults.** 8 MiB each is small for a state of 17 million
   entities: the term map misses 95% of its loads. A decoded-node cache
   of 256 MiB takes 40% off the CPU per read and 1 GiB 55%. The sizes are
   environment switches added for this study, not documented options
   (decision 2). Since 2026-12-03 they are also options of the node,
   `--state-node-cache-mib` and `--state-page-cache-mib`, and the switches
   remain their environment variables.
3. **The memory a cache really takes.** Two to three times its budget.
   Counting the size the allocator hands out for each allocation, and the
   cache's index, would make the budget mean what it says; another
   allocator may lower the rest. Not tried here.
4. **Range counts walk the term map term by term.** Two thirds of the
   object reads of the mixed load with default caches. A `matchid` range a
   million wide is 15,700 object reads, 2.1 million units and 357 ms (88 ms
   with large caches). A count kept per subtree of the term map would make
   it a walk down two paths, but it changes the nodes, so the state root
   and the layout version.
5. **Cold reads: one drive read per object, one after another.** With
   large caches a page by deployer (24 cold entities on average) still
   waits 1.8 ms for the drive in 17 reads; a drive read costs 0.1 to
   0.6 ms. Reading a page's rows concurrently needs no format change.
   Placing objects by their position in the trie instead of by hash would
   let one file page serve several of a request's reads; that changes the
   store's tables, not the state root.
6. **Sorted reads whose filter follows the sort order.** One in ten of the
   load's sorted pages walks the index for four times its estimate and then
   falls back. The estimate could use the sort attribute's values of a
   sample of the matches. Separately, a step of the walk is charged like a
   row read (10 to 20 units) for a small fraction of its time (decision 3).
7. **Smaller costs in the profile.** `pread` itself (12% with default
   caches, three per object read), keccak256 of every object read (5%),
   `malloc` and `free` (3.5%).

## Decisions for the owner

1. **redb.** The guard is one condition in one function. The options: keep
   a patched copy under `vendor/` (as `vendor/alloy-trie` is kept), report
   it to redb and wait for a release, or both. Until then a larger page
   cache hides most of it. Nothing is in the repository or sent upstream.
2. **Cache sizes.** Whether the two sizes become options of the node with
   larger defaults, and which. Decided on 2026-12-03 for the first: the
   decoded-node cache defaults to 2 GiB (`Options::default`, about 6 GiB
   resident when full); redb's page cache stays at 8 MiB; both are still
   set by the environment switches. The measurements suggest a decoded-node
   cache of 256 MiB to 1 GiB (1.2 and 2.7 GiB resident for the node) and
   redb's page cache left at 8 MiB: it gave no latency for 2.5 times its
   size in memory, and with the guard of decision 1 its misses are cheap.
   Then decided: 2 GiB is the smallest decoded-node cache for a node
   serving a large state, and tests in memory-restricted setups use less.
   Both sizes became options of the node (`--state-node-cache-mib`,
   `--state-page-cache-mib`; the switches remain as their environment
   variables), with one rule for restricted setups
   ([signed proposer](signed-proposer-v1.md#nonces-bounds-and-persistence)).
3. **Read units.** Two things changed or stand out. An AND count of two
   large postings now costs a tenth of the units it did (a request that
   was refused at 25 million units is answered for under one million),
   because postings are combined by chunk; that is in `docs/metering.md`.
   Steps of an index walk cost as much as row reads and take far less
   time. Whether units should follow the time more closely is a pricing
   question. Decided on 2026-12-03: no unit limit by default; units are
   still charged and traced, and the read deadline, lowered to 15 s, is the
   one bound of a read. `--read-budget-units N` sets a budget again
   (`25000000` restores the former one); plans are sized by 25 million units
   either way (`CHANGELOG.md`, 0.2.0-alpha.2).
4. **A release.** The read-path changes need no migration and no new state
   layout: `0.2.0-alpha.1` state is read as it is, and the answers are the
   same (the differential check). Released as 0.2.0-alpha.2 on 2026-12-03,
   a drop-in upgrade.
5. **Format changes** (items 4 and 5 above): subtree counts in the term
   map and object placement would each need a new layout version and a
   rebuilt state, as layout 3 did.
