# Changelog

## Unreleased

- Docs: the first write figures of store format 3 at Kenobi's size
  ([state write volume](docs/state-write-volume.md#at-kenobis-size-first-trace):
  2.1 KiB of tree pages per object written, redb's saved allocator state
  now 86% of what the state file writes) and the open items
  ([follow-ups](docs/write-amplification-followups.md)).

## 0.3.0-alpha.1 — 2026-12-08

Write amplification. The state database stores its objects in the order
they are written and collects them by per-commit dead lists, and the block
bodies and light-node headers are append-only logs. On golem-db's load
benchmark the state file takes 263 page writes per fill commit instead of
1,796 and the engine runs 2.3 to 2.9 times as many operations per second;
a node at the head writes about 4.5 kB per empty block for its history
instead of 74 kB (producer) to 478 kB (full node with a 504 MiB history).

**Upgrade note: not a drop-in upgrade. Every node starts again from
genesis.** Two stores changed format, and nothing converts the old ones:

- The state database (`node.redb`, and the golem-api adapter's file) is
  store format 3: state objects under write-order locators, collected by
  dead lists ([design](docs/proposals/2026-12-08-state-store-write-order.md)).
  A state file of an earlier version (store format 1, or 2 with reference
  counts) or of the write-order prototype is refused at open with a message
  that names its format and says to start from genesis.
- The block bodies of a producer or full node and the headers of a light
  node are kept in append-only stores, `history/` and `headers/`, instead
  of the redb files `history.redb` and `headers.redb`
  ([design](docs/proposals/2026-12-08-append-only-history.md)). A run
  directory of 0.2.0-alpha.2 or earlier is refused at start, naming
  `history.redb` or `headers.redb`.

So a node of this version starts on an empty run directory: a producer
from its bundle (prebuilt genesis states are built again with this
version), a full node or light client by syncing from a peer. Snapshots do
not move between versions either: one made by 0.2.0-alpha.2 does not
install with this version, and the reverse (both refuse, naming the store
format). The state root, genesis hashes, the block, transaction and header
formats, proofs and the protocol between nodes are unchanged: nodes of
either version follow the other's chain from genesis. Going back:
0.2.0-alpha.2 refuses a run directory and a snapshot of this version.

- **State objects in write order, collected by dead lists** (store format
  3; [design](docs/proposals/2026-12-08-state-store-write-order.md),
  [pruning design](docs/pruning-design.md#physical-deletion-phase-2-dead-lists)).
  Every state object is stored under a locator from one counter, handed out
  in the order a commit writes its objects (children before parents), so a
  commit's objects are appended at the right edge of each table instead of
  inserted at random hash positions. A parent's stored form is its
  canonical bytes followed by its children's locators; the canonical bytes,
  the state root, tree shape and proofs are unchanged, and every load checks
  the canonical part against the hash its parent names. Nothing is shared:
  equal subtrees in several places are stored apart. Collection keeps no
  reference counts: each commit's release walk lists the objects that left
  the head (a dead list, keyed by height), and a later commit deletes the
  list and its objects once the horizon passes it. On golem-db's load
  benchmark (`arkiv-10k`, every commit durable) it writes 263 pages per
  fill commit instead of 1,796 and 657 per mixed commit instead of 3,967,
  and runs 2.3 and 2.8 times as many operations per second
  ([write volume](docs/state-write-volume.md#store-format-3-measured)).
  - Collection follows the retention window: a state created with a window
    collects from genesis, there is nothing to enable or seed, and a node
    no longer scans its objects at its first start. An archive given a
    window collects from then on and keeps its older history until `state
    copy-retained`; a file that collected never opens as an archive again.
    An archive writes no dead lists.
  - `arkiv-proposer state copy-retained --run-dir DIR --state-retention N`
    (node stopped) replaces `state migrate`: it copies the records and the
    objects of the retained states into a new file (also to shrink a window
    file) and keeps the old one as `node.redb.previous`. `state gc-status`
    reports the collector's counters and whether they agree with the tables;
    `state gc-verify` checks the store against its retained states (small
    stores). `snapshot install --verify-state` checks the counters against
    the tables instead of rebuilding counts (the JSON field `rebuiltGc` is
    now `collection`); a 106 GiB state no longer needs the 30-minute count.
  - Removed: `state gc-enable`, `state migrate`, the `gc-seed` spill
    directory, the GC tables (`gc_shared`, `gc_dead`, `gc_epochs`,
    `gc_phantom`, `gc_queue`, `gc_release`, `gc_epoch_counts`), suspension
    of collection, the write-order prototype (`ARKIV_STATE_WRITE_ORDER`,
    `ARKIV_STATE_WRITE_ORDER_TRACE`, its `dead-lists` mode,
    `RedbStore::open_write_order`), `copy_reachable` and `EngineGraph`
    (replaced by `RedbStore::copy_retained` and
    `durable::collect::walk_retained`), and
    `ObjectReader::verifies_object_hashes` (the store no longer hashes).
  - Status: `stateGc` is `on` (a window) or `off`; `suspended` is gone.
  - Metrics ([metrics](docs/metrics.md#state-pruning)): new
    `state_gc_dead_lists`, `state_gc_release_entries`,
    `state_gc_last_born`, `state_gc_last_died`,
    `state_gc_absent_deletes_total`, `state_gc_last_walk_replaced`,
    `state_gc_last_walk_released`, `state_gc_walk_seconds_total`;
    `state_gc_seconds_total` now times the store's dead-list work;
    `state_gc_*` counters are exported for every state file (an archive's
    lists stay zero); removed `state_gc_suspended`, `state_gc_epoch`,
    `state_gc_live_bytes`, `state_gc_pending_release`,
    `state_gc_queued_objects`, `state_gc_queued_bytes`,
    `state_gc_shared_entries`, `state_gc_phantom_entries`,
    `state_gc_last_released`, `state_gc_last_eligible`,
    `state_gc_released_total`, `state_gc_resurrected_total`.
    `db_entries_removed_total` now includes the objects collection deleted.
  - Memory: the decoded-node cache is keyed by space, map, locator and id;
    the engine records the root locators of every height beside its
    manifest (`engine/state-roots/…`, 25 bytes a height).
  - Snapshots stay file copies; `history.redb` in a snapshot keeps the
    0.2.0-alpha.2 schema, in store format 3 (bodies under locators equal to
    their entry sequence).
  - golem-api: a database with a window collects without being enabled;
    the statistics log's columns changed (objects staged, repeated, dead
    objects, dead lists, release walk counts; `src/arkiv.rs`);
    `ARKIV_STATE_OBJECT_TRACE=<file>` records object lifetimes for
    `scripts/write-order/`. Files of earlier versions are refused.
- **A state file's first commit (the genesis) is durable by itself**, also
  with `--state-durable-every N` above 1 (`RedbStore`: a batch without an
  expected head never shares a durable commit). Before, a window node's
  genesis became durable through the garbage-collection setup at its first
  start, and an archive's only with a later durable commit, so a kill
  before then left `node.redb` without a head beside a history that had
  blocks.

- **History and headers as logs.** One record per block, synced once before
  the block is committed (the `--state-durable-every` contract is
  unchanged), framed with a CRC32C, in 64 MiB segments, with a persisted
  height index and a checkpoint, so that an open reads at most the records
  of the last 4,096 appends whatever the length of the chain. A block's
  certificate is stored once, inside its body; a full follower writes the
  certificate it observes ahead of a block only when the block does not
  follow; a light node writes one record per poll. A torn tail after a
  crash is cut; a damaged record before synced ones refuses the open.
  Measured on a local chain against the 0.2.0-alpha.2 binary
  ([write volume](docs/state-write-volume.md#history-and-headers-as-logs)):
  per block at the head a light node syncs once instead of twice and writes
  about 4.5 KB of pages instead of 82 KB (312 bytes in write calls); a full
  follower syncs once instead of four times and writes about 4.5 KB instead
  of 136 KB with an 8 MiB history and 478 KB with a 504 MiB one, the same
  at every size of the store; a producer syncs once instead of twice. A
  light node's store holds 274 bytes per header after a sync from genesis
  (1,347 bytes of `headers.redb` at 50,000 headers). A log of 5,000,000
  records opens in 0.6 ms after a clean stop and 30 ms after a kill.
- `--body-retention window` keeps its floors and numbers; space comes back a
  64 MiB segment at a time.
- Metrics: `rogue_one_db_*{database="history"|"headers"}` describe the logs
  ([metrics](docs/metrics.md#history-and-headers)): directory sizes, store
  operations `append`, `read`, `checkpoint`, `open`, backend `write`,
  `sync_data`, `read`. The table walk and garbage-collection families are
  not exported for them.
- `scripts/upgrade-smoke.py` checks the new contract: run directories and
  snapshots refused both ways, run directories unchanged; a state file
  alone refused by its store format; followers and light clients of each
  version on the other's chain.
  `scripts/state-durable-every-smoke.py` also kills a light client and
  checks that transactions acknowledged as included keep their heights.
- Benchmark runner: `crates/bench/suites.toml` and a `Justfile` give
  golem-db's load benchmark on the arkiv engine to golem-db's benchmark
  runner, with the suites named as golem-db's and `load-10k`
  ([load benchmark](docs/golem-db-load-benchmark.md#under-the-benchmark-runner)).
  The conformance kit takes the benchmark from golem-db `main` (`a6534f7`,
  `BENCH_REV`; `setup-bench` needs no argument), has `bench-build`,
  `CONFORMANCE_WORK` for its work directory, and sizes the object cache
  from the memory limit of the cgroup it is started in.

## 0.2.0-alpha.2 — 2026-12-03

The read path. **A drop-in upgrade from 0.2.0-alpha.1**: state layout 3,
the block, transaction, snapshot and genesis formats and the node protocol
are unchanged. A node of this version opens a 0.2.0-alpha.1 run directory
as it is and continues it, nodes of the two versions follow each other,
and 0.2.0-alpha.1 opens the directory again (`scripts/upgrade-smoke.py`
against the 0.2.0-alpha.1 binary). Nothing is rebuilt and no chain gets a
new genesis hash. What an operator notices:

- Memory: the state's decoded-node cache defaults to 2 GiB (was 8 MiB), so
  a node under read load on a large state grows by about 5 to 6 GiB of
  resident memory. `--state-node-cache-mib` sets another size; the rule for
  memory-restricted setups is in the first entry below.
- Reads are no longer refused at 25 million read units; a read ends after
  15 s instead (`--read-deadline-secs`, was 30). `--read-budget-units
  25000000` restores the former budget.
- `ARKIV_STATE_NODE_CACHE_MIB` or `ARKIV_STATE_PAGE_CACHE_MIB` out of range
  or not a number refuses the start.

On the 16.8-million-entity Kenobi follower, under the same read load and
with 8 MiB caches, the CPU per read fell from 131 ms to 8.4 ms and the
reads left unanswered from 805 to none; one client gets 133 reads per
second instead of 17 ([read study](docs/read-study.md)).

- **The state's cache sizes are node options**: `--state-node-cache-mib N`
  (the decoded-node cache, default 2048, N*2048 entries) and
  `--state-page-cache-mib N` (redb's page cache of `node.redb`, default 8),
  producer and full, each 1 to 65536. 2048 is the smallest a node serving
  a large state should use. `ARKIV_STATE_NODE_CACHE_MIB` and
  `ARKIV_STATE_PAGE_CACHE_MIB` set them when the flags are not given (how
  a test harness, a CI job or a container lowers them for every node it
  starts). A behaviour change: a variable out of range or not a number now
  refuses the start instead of being ignored (an empty one is still
  unset). The `state_caches` line at start gives the sizes in use.
  - Memory-restricted setups (tests, CI, a benchmark in a memory cgroup, a
    small container) follow one rule
    ([signed proposer](docs/signed-proposer-v1.md#nonces-bounds-and-persistence)):
    a decoded-node cache of 1/32 of the memory limit, at least 8 MiB and
    at most the default; 64 MiB for CI and smoke tests with small states.
    The CI workflows set 64 (`ARKIV_STATE_NODE_CACHE_MIB` for the
    workspace's tests, `ARKIV_OBJECT_CACHE_MIB` for the golem-db kit).
    `conformance/golem-db/ci.sh` uses 64 for `kit`, `in-repo` and
    `bench-smoke` and sizes `bench` under `BENCH_MEMORY_MAX` by the rule
    (8G: 256 MiB), unless `ARKIV_OBJECT_CACHE_MIB` is set.
  - `golem-api`: `ARKIV_OBJECT_CACHE_MIB` without
    `ARKIV_OBJECT_CACHE_ENTRIES` now also sets the entries, one per 512
    bytes as in the default and in the node (it left 4,194,304 before).
- **The decoded-node cache of the state defaults to 2 GiB** (was 8 MiB;
  `durable::Options::default`: 2 GiB and 4,194,304 entries, and the same in
  the `golem-api` adapter). On the 16.8-million-entity follower 8 MiB
  missed 95% of the term map's loads; 2 GiB with a 2 GiB page cache cut the
  CPU per read from 8.4 to 2.5 ms ([read study](docs/read-study.md)). It is
  a cap that fills with use: a small state never reaches it, and a full one
  takes two to three times its size in resident memory, so a node under
  read load on a large state grows by about 5 to 6 GiB.
  `ARKIV_STATE_NODE_CACHE_MIB` (node) and `ARKIV_OBJECT_CACHE_MIB` (adapter)
  still set another size; redb's page cache is unchanged.
- **Reads have no unit limit by default; the deadline is 15 s.** A
  behaviour change for operators and clients. `arkiv_query`,
  `arkiv_getEntity` and `arkiv_getEntityCount` were refused once charged
  25 million read units (`-32004`, `the read budget is exhausted`), and an
  offset or `ORDER BY` walk posting sizes showed past that was refused
  before it started (`offset N passes M matches; the read budget walks at
  most ...`, `ORDER BY sorts all N matches; the read budget sorts at most
  ...`). Units take 0.2 s for in-memory posting checks and 7 to 15 s for
  term walks ([read study](docs/read-study.md), decision 3), so the budget
  was a poor proxy for time. Now:
  - Units are still charged as before and reported in the read trace, but
    refuse nothing unless the node runs with the new
    `--read-budget-units N` (1,000,000 to 10^12, beside the other read
    flags; `ReadLimits::budget`). `--read-budget-units 25000000` is the
    behaviour of earlier releases.
  - `--read-deadline-secs` defaults to 15 (was 30) and is the one bound of
    a read's work: a read the budget refused is now answered, or ends with
    `ReadDeadlineExceeded` (`-32000`, HTTP 503) after 15 s.
  - Plans are unchanged: without a budget the node sizes them as under
    25 million units (an index walk's allowance before fetch-and-sort, the
    quarter-budget walk of an uncounted sort, the matches a bound may stand
    for), so a read that budget served is answered with the same rows,
    order and cursors by the same path. A sort the budget refused up front
    is planned as one it sorts: the index walk when its estimate is lower,
    with its usual allowance, then fetch-and-sort. One plan differs: a page
    after a count or an offset walk keeps a fresh request's long-run
    allowance instead of what the walk left of the budget, so a wide range
    page is not tested row by row because its count was expensive.
  - The trade: such a read holds a `--read-concurrency` slot, a blocking
    thread and what it reads for up to the deadline instead of being
    refused within seconds; `--read-max-offset` (default 100,000) and the
    scan fallback's 4,096 rows still refuse at once.
  - Sorted reads from the index (`typed::sorted`, `arkiv-db`) keep at most
    twice `offset + limit` of the matches that hold the sort attribute
    unindexed, sorting and cutting them back as they come, instead of all
    of them sorted at the end: the same window and charges, with memory
    and the uncharged sort bounded by the window rather than by the
    matches, which only the budget bounded before.
- [Read study](docs/read-study.md): a night of read-only load on a
  16.8-million-entity follower with the read trace on, what the queries
  read from the state database, the effect of the read-path changes below
  and of the cache sizes, and what remains. Its tools are in
  `scripts/read-study/`. No change to the node.
- `ORDER BY` pages from the sort attribute's index stop walking where a
  range on that attribute ends, and a sort whose matches the node's count
  probe cannot count is bounded by its postings. On the 16.8-million-entity
  follower `compilerversion = str('0.4.9+commit.364da425') AND verifiedat
  >= u64(1700000000) ORDER BY verifiedat:u64 ASC` (limit 20; the `Eq`
  posting holds 1,076 records) was beyond the 20,000-unit count probe, so
  the index walk was tried with a quarter of the read budget, spent about
  6.25 million units and fell back to fetch-and-sort, which alone costs
  about 100,000. A range on the sort attribute did not bound the walk:
  `verifiedat < u64(X) ORDER BY verifiedat:u64 DESC` (the page after a
  value seen) passed every record above `X`, and `verifiedat >= u64(X)`
  with few matches walked on below `X` until its allowance ran out.
  - `MerkleMap::range_rev` (`arkiv-db-trie`): lazy iteration in descending
    key order over the keys that start with a prefix and are at most an
    upper bound. The first step descends along the bound, keeping the
    subtrees left of its path that are inside the prefix, so no key above
    the bound is visited.
  - Sorted reads (`typed::sorted`, `arkiv-db`): when every group of the
    query has a positive `Range` literal on the sort attribute of the
    sort's type, only the terms within the hull of those ranges are walked
    (per group the intersection of its ranges; over the groups the
    smallest interval holding each, a group whose intersection is empty
    left out, the inclusive bound kept where two meet at one value).
    Ascending, the walk is a run from the hull's lower bound; descending, a
    `range_rev` from its upper bound; the first term past the far end
    completes it, uncharged as the end of a run is. Every candidate is still
    tested against every group. A positive range holds only for an indexed
    attribute of its type, so a group with one has no match outside the
    index (the planner empties it beside `NOT Exists`): records holding the
    attribute unindexed or not at all are found and sorted as before, and
    no such record matches these queries. A hull that holds no value skips
    the walk. A negated range, a range of another type on the same name, or
    a group without a range on the attribute leaves the walk unbounded.
  - The node's sort choice (`plan_sort`): when the match count probe runs
    out, the matches are bounded by the smallest posting among each group's
    positive `Eq` and `Exists` literals, summed over the groups, each
    distinct term sized by one more uncharged single-term count (its
    posting size: a term lookup, 300 units; at most 64 terms). With a bound
    the budget sorts, the choice is made with the bound for the count:
    fetch-and-sort at once when the walk's estimate is not lower, otherwise
    the walk with its usual allowance (four times its estimate plus 20,000)
    instead of a quarter of the budget, then fetch-and-sort of at most the
    bound's matches. A bound never refuses a sort up front. A group with no
    positive `Eq` or `Exists`, or a bound above what the budget sorts,
    keeps the quarter-budget walk. The walk's estimate does not reflect the
    range bound (it is high for such walks). On the follower's numbers
    (1,076 at most, 9.27 of 16.83 million entities holding `verifiedat`)
    the bound takes fetch-and-sort.
  - Charges: the existing classes (`docs/metering.md`, "Sorted reads"); a
    bounded walk's seek is its `TermSeek` 1 as before.
  - On a synthetic state of 100,000 entities (memory store, 8 MiB node
    cache; `measure_bounded_sorts`, an ignored test, run on the previous
    commit and on this change; limit 20 unless noted; units charged to the
    read budget, node loads through the cache, debug-build milliseconds):

    | request | path before | path after | units before | units after | node loads before | node loads after | ms before | ms after |
    |---|---|---|---:|---:|---:|---:|---:|---:|
    | uncounted: `old` version (about 1,050), from a late time, ASC, limit 100 | index | fetch | 2,046,382 | 61,876 | 7,556 | 13,168 | 612 | 24 |
    | the same, limit 20 | index | fallback | 975,310 | 263,640 | 6,311 | 13,186 | 239 | 68 |
    | keyset, no filter, DESC | index | index | 1,014,889 | 14,889 | 1,090 | 465 | 247 | 7 |
    | keyset, no filter, ASC | index | index | 1,014,885 | 14,885 | 1,091 | 467 | 198 | 7 |
    | keyset, 20% filter, DESC | index | index | 1,018,010 | 18,010 | 1,320 | 707 | 250 | 8 |
    | 5 matches among the newest 5,000, DESC | index | index | 2,015,895 | 115,895 | 6,520 | 5,345 | 705 | 36 |

    Fetch-and-sort of the uncounted sort reads each of its 1,050 rows
    (about twelve node loads each against a hot, dense term map), so it
    loads more nodes than the walk it replaces while charging a thirtieth
    of the units. At limit 20 the bound's estimate (the matches spread
    evenly) keeps the walk, which passes far more records here (the `old`
    records lie low) and falls back after its allowance instead of a
    quarter of the budget.
  - Tests: `range_rev` against a byte-ordered model (every prefix with
    bounds at, beside, below and above present keys, in memory, from a
    store and through a cache that misses, early stops, a failed load) and
    a bound that skips the keys above it; sorted reads against the model
    with ranges on the sort attribute (lower, upper, both, inclusive and
    exclusive edges on held values, intersections, several groups, groups
    meeting at one value, a group without one, negated ranges, another
    type on the same name, empty hulls, values beyond every term, `str`,
    `bool` and mixed-type attributes held as fields), and the random
    sorted-read property test with ranges on the sort attribute added; a
    keyset page and few matches charge and load a tenth or less of the
    unbounded walk. Node tests: an uncounted sort bounded by an `Eq`
    posting takes fetch-and-sort directly with the forced walk's rows, a
    smaller window keeps the walk with its estimated allowance, and a group
    without a positive `Eq`/`Exists` or a bound beyond the budget keeps the
    quarter-budget walk; the bound's arithmetic; the follower's numbers;
    a walk ended by a range answers within an allowance the unbounded walk
    spends before falling back; range filters on the sort attribute from
    the index, forced and chosen, against fetch-and-sort. The test model
    evaluates `bool` and `str` ranges (it read only `i64` and `u64`).

- Counts of conjunctions and the matches outside a sorted read's index are
  computed by set operations on postings, container by container, instead
  of id by id, with the same answers. A planned count of two large
  postings stepped the smaller one id by id and sought each id in the other
  (`name = str AND compilerversion = str` loaded 159,599 nodes and charged
  10.3 million units on average on the 16.8-million-entity follower, 27%
  of the requests refused for the 25-million-unit read budget), and a
  sorted read looked every match up in the attribute's existence posting,
  so `arkiv.schema = str('sourcify.v4.contract') ORDER BY verifiedat:u64
  DESC` (9.27 million matches, the 20 newest wanted) was refused.
  - `typed::sets` (`arkiv-db`): the ids of a driving posting that some
    postings hold and others do not, chunk by chunk: the driver's directory
    is walked in chunk order and each chunk's container is combined with
    the same chunk of every other posting (a directory lookup; a direct
    posting's ids in that chunk as a list): two bitmaps word by word, a list
    and a bitmap by testing each list entry, two lists by searching the
    shorter's entries in the longer. A kept posting is sought at the chunk:
    none left ends the operation, a later chunk skips this one and, more
    than one chunk ahead, repositions the driver there; a chunk whose
    result empties skips the rest. `Container::to_lows`
    and `Lows` (`posting.rs`) hold a chunk's running result. Counts take
    each chunk's size; the sorted read yields its ids in order.
  - Planned counts use it for a group whose plan is a driving posting of
    more than seven ids, followers and absent postings and no row probe
    (every literal `Eq` or `Exists` of either polarity, or a positive
    `NotEq`), when sizes alone do not decide the count. A group with a
    direct driver, a range, a prefix or a negated `NotEq`, a group with no
    positive literal, and overlapping groups keep the stream.
  - Sorted reads enumerate such a group of the query with `NOT Exists(name,
    tag)` added the same way (`Evaluation::PlannedSets`), the existence
    posting one of its absent postings; each match's row is still read to
    tell a field from a missing value. Other groups, and the size shortcut
    when every live record holds the attribute, are unchanged.
  - Charges (`docs/metering.md`, "Set operations"): `PostingEntry` 1 per
    driver chunk, `RecordProbe` 1 per seek or lookup of another posting's
    chunk and per repositioning of the driver, and `PostingEntry` 1 per list entry or bitmap word a comparison
    examines (256 for two bitmaps), less one per looked-up container, so a
    chunk of one id costs what the stream charged for it. Two full postings
    over the follower's 1,027 chunks are 2.64 million units, three about
    5.3 million; two postings never exceed about 10.5 million (at most
    1,024 charged steps per chunk: a list holds at most 1,023 ids).
  - The node's sort choice (`walk_estimate`) estimates the matches outside
    the index from chunks when postings decide every group: per posting a
    lookup per chunk of ids (`live / 16,384`) and at most a bitmap's words
    per chunk, instead of a lookup per match. On the follower's shape (a
    schema of 55% of the records, every one holding the attribute)
    fetch-and-sort is refused up front and the walk, estimated at 47 million
    units instead of 227 million, is now within four budgets and tried; its
    matches outside the index cost about 2.6 million units.
  - The read trace has a `sort` member: `fetch`, `index` or `fallback` for
    an `ORDER BY` page, `null` otherwise (`docs/read-trace.md`).
  - On a synthetic state of 100,000 entities (memory store, 8 MiB node
    cache; `measure_set_operations` and `measure_sorted_pages`, ignored
    tests; units charged to the read budget and node loads per request,
    before and after):

    | request | units before | units after | node loads before | node loads after |
    |---|---:|---:|---:|---:|
    | count: two large postings (11% and 36% of the records) | 207,100 | 17,670 | 20,328 | 35 |
    | count: large and small (2 matches) | 580 | 540 | 40 | 32 |
    | count: three literals | 248,380 | 33,950 | 30,047 | 52 |
    | count: with a negation (`NOT match = str('partial')`) | 218,020 | 17,670 | 21,783 | 35 |
    | count: `name = str('Token') AND compilerversion = str('large')` | 116,810 | 56,460 | 6,985 | 38 |
    | sorted, 20% filter, attribute missing on 1%, DESC | 419,250 | 37,820 | 40,662 | 680 |
    | sorted, 20% filter, attribute missing on 1%, ASC | 420,668 | 39,238 | 40,763 | 781 |
    | sorted, schema-wide filter (55%), 45% of all records lack it, DESC | 1,117,051 | 37,051 | 110,996 | 518 |

    (The "two literals" sorted page keeps its units and loads 2,674 nodes
    instead of 3,790: the choice's uncharged count probe is a set
    operation now.) Counts with a list driver against a bitmap gain least,
    about half the units, since each list entry is still examined. With
    1,000,000 entities (`SETS_MEASURE_ENTITIES`, 62 chunks of ids): two
    large postings 2,105,390 units and 206,812 node loads before, 157,720
    and 200 after; three literals 2,515,930 and 304,040 before, 314,270 and
    327 after; `name` and version 911,050 and 96,941 before, 551,790 and
    203 after; the schema-wide sorted page 11,026,809 and 1,102,008 before,
    171,989 and 664 after.
  - Tests: set operations against a `BTreeSet` model (direct, list and
    bitmap containers in every combination, chunk edges, empty results, up
    to four other postings of either polarity, in memory and from a store,
    every smaller budget refused, an interrupt between chunks, a kept
    posting that skips chunks and ends early); counts and
    sorted pages by set operations against the stream with them switched
    off and against the written evaluation (random conjunctions and unions,
    groups that keep the stream, an older height after patches and
    deletes, sort cells held as fields, of another type or not at all,
    both directions, small budgets answering exactly or refusing); on that
    data no count or page charged more than the stream. A node test checks
    the follower's shape: the estimate within reach at 9.27 of 16.83
    million, and on 1,200 entities a budget that refuses fetch-and-sort
    answering by the index walk.

- `arkiv_query` pages with `ORDER BY name:type [ASC|DESC]` can be read from
  the sort attribute's index instead of by fetch-and-sort, with the same
  answers. Fetch-and-sort read the row of every match, so its cost grew with
  the match set: `compilerversion = str('0.3.10+commit.91361694') ORDER BY
  verifiedat:u64 DESC` (limit 20, about 9,200 matches) loaded 82,919 nodes
  and 0.82 s of CPU per request on the 16.8-million-entity follower, and a
  popular filter or none at all ("the 20 newest") was refused as
  unaffordable.
  - `Snapshot::try_sorted` (`arkiv-db`, new `SortKey`): the `[offset,
    offset + limit)` window of a query's matches in the order of one cell,
    attribute or field. The matches that do not hold the attribute indexed
    are enumerated first by a planned walk of the query with `NOT
    Exists(name, tag)` (from sizes alone when every live record holds it),
    and each one's row is read, so a value held unindexed is sorted among
    the rest and a record without one comes first ascending and last
    descending. Then the attribute's value terms are walked in the sort's
    direction, each posting's ids in id order (ties in id order both ways),
    each record tested against the query's groups: literals on the sort
    name by the term's value, `Eq`/`Exists`/positive `NotEq` by posting
    membership (a posting probed for an eighth of its size is read into
    memory once), other literals on the row. It stops when `offset + limit`
    matches are in order. Charged by the existing classes at their prices
    (`docs/metering.md`, "Sorted reads").
  - `MerkleMap::prefix_rev` (`arkiv-db-trie`): lazy iteration in descending
    key order over the keys with one prefix, which the descending walk uses;
    tested against a `BTreeMap` model in memory, from a store and through a
    cache that misses half its nodes, at every prefix length.
  - The node chooses per page (`plan_sort`) from the match count of the
    up-front check, the attribute's existence posting size and the live
    count: fetch-and-sort is estimated at a row read (16 index steps) and a
    posting entry per match, the index walk at the records it passes,
    `(offset + limit) × held / min(matches, held)`, plus a row read per
    match outside the index (and per match when some entity lacks the
    attribute and a group has no positive literal, since the row map then
    drives the search for them). The walk is taken when it is cheaper and
    allowed four times its estimated units plus 20,000; past that it is
    charged what it spent and fetch-and-sort answers with the rest. A sort
    that fetch-and-sort would refuse up front is tried by the index walk
    when its estimate is within reach, and refused with the same message
    otherwise. Small match sets, queries beyond the read bounds (the scan
    fallback) and cursors are unchanged; offsets, `select.count`, `atBlock`
    and the 8 MiB cap behave and answer as before.
  - On a synthetic state of 100,000 entities (memory store, 8 MiB node
    cache; `measure_sorted_pages`, an ignored test), a page of 20 keys
    sorted by a timestamp every entity holds, descending (ascending is
    within a few percent): a filter of 2% loads 720 nodes instead of
    13,830 (68,870 units instead of 150,500), of 20% 684 instead of
    140,287 (19,750 units instead of 1,415,330), two literals (2.5%) 3,790
    instead of 32,661, no filter 444 instead of 107,007 (16,457 units
    instead of 7,016,277); a filter of 0.05% keeps fetch-and-sort (615
    nodes, 628 with the choice's counts). Sorted by an attribute that 1% of
    the entities lack (a third of those hold it unindexed), the filter of
    20% loads 40,662 nodes instead of 140,287 (most of them checks against
    the existence posting); with no filter, finding the 1% walks every row,
    so fetch-and-sort is kept.
  - Tests compare both paths with each other and with fetch-and-sort on
    deterministic pseudo-random data and queries: both directions, ties,
    missing and unindexed values, values of another type, every sortable
    tag, system attributes, windows around the end of the values and of
    the matches, an older `atBlock` after patches and deletes, and small
    budgets (each path answers the page or refuses it as `limits`).

- State object reads cost less CPU. Measured on a synthetic 10.8 GB redb
  store and through the engine (`bench_object_reads`, results in
  [redb experiment](docs/redb-experiment.md#object-read-cost)), keccak256
  was about 70% of an object read and the engine hashed every object twice;
  the read transaction, table name and table open were about 1 µs of it.
  - An object a decoded-node cache miss reads from the redb store is hashed
    once, by the store, instead of again when it is decoded:
    `ObjectReader::verifies_object_hashes` (default `false`; `true` for
    `RedbStore`, forwarded by `Arc` and `Box`, kept `false` by
    `FaultyStore`, whose overrides bypass the inner store) tells the cache
    that the store checks `keccak256(bytes) == id` on every object it
    returns, and the cache then decodes with the new
    `NodeBox::decode_verified` and `decode_verified_value` (the same checks
    without the hash). Every other reader, and every store that does not
    say so (the memory store), still hashes at decode.
  - Read sessions (`arkiv_db_storage::session`): the node begins one on the
    blocking thread of every detached read (`Admitted::run`) and ends it
    with the job, and the redb store answers the object reads made in it
    from one read transaction and the tables opened in it, begun by the
    first of them, instead of one transaction per object. An object that
    transaction does not hold (committed after it began, or absent) is read
    in a new transaction, as without a session, which the session keeps if
    it holds the object. A commit that removed objects (garbage collection,
    history expiry) ends the session's transaction at its next read; a
    failure ends it; `recover`, `close` and dropping the store end every
    session's transaction before the database handle goes. Answers are
    unchanged: objects are content-addressed and never change, so a read
    in a session answers what a read in a transaction of its own would
    during the call (and garbage collection never deletes an object a
    pinned snapshot reaches anyway). A session holds a transaction at most
    as long as its job (the read deadline and the walk to its next charge),
    which keeps redb from reusing the pages commits free meanwhile. Reads
    outside a session (block import and production, every other request)
    still use a transaction each. The argument is in the
    [redb experiment](docs/redb-experiment.md#read-sessions).
  - Object table names are formatted on the stack instead of in a `String`
    per read.
  - Read trace: `store` has `objectTransactions`, the redb read transactions
    the object reads began (1 for a typical detached read). See
    [read trace](docs/read-trace.md).
  - On the synthetic store (two shared cores): a record read through the
    engine (16 node loads, 2.1 store reads, page cache 8 MiB) took 64 µs of
    CPU with one reader and 77 µs with eight, and takes 44-45 and 52-54 µs;
    a store object read takes 0.5-1 µs less CPU in a session (3-7% of its
    time with eight readers).
  - `bench_object_reads` (`crates/arkiv-db-redb/examples`) generates a
    synthetic store and measures object reads through the store, step by
    step through redb, and through the engine.
- `alloy-primitives` is built with its `asm-keccak` feature: keccak256 is the
  `keccak-asm` crate (CRYPTOGAMS assembly, built with the C compiler through
  `cc`) instead of the portable `sha3` crate, whose keccak permutation took
  1.1 µs here instead of 0.33 µs. Hashes are identical; every keccak256 of
  the node (state roots, staging, proofs, object checks) is 3.4-3.7 times
  faster. With it a record read through the engine takes 28 µs of CPU with
  one reader and 33 µs with eight (64 and 77 µs before both changes), and a
  store object read 8 µs instead of 18. `keccak-asm` and `sha3-asm` were
  already in `Cargo.lock` (BSD-3-Clause), which is unchanged; building now
  needs `perl` and a C compiler (the build image `rust:1.90-bookworm` and
  the `ubuntu-24.04` runners carry both). A CPU profile of the Kenobi
  follower under the read study's mixed load (2 GiB decoded-node cache,
  `perf record` of the whole process) had about 56% of its samples in the
  portable permutation, which calls a function pointer for every lane
  rotation. Independent of the change above: drop the feature in the
  workspace `Cargo.toml` to go back to the portable hash.

- `arkiv_getEntity` reads the entity by its key (the key map, then the
  row) instead of planning the one-row `$key` query, so it no longer walks
  the term map. Its answers, errors and refusals are those of the query
  (a test compares both over live, patched, transferred, deleted, expired
  and missing keys at every retained, pruned and unknown block); it is
  charged 110 read units less for a found entity and 100 less for a
  missing one on the GLM schedule. On a synthetic state of 60,000 records
  it loads 12 to 13 objects instead of 17 to 18.
- Detached reads pin their snapshot without reading the store when they
  can: `DurableEngine::snapshot` takes the head's manifest from memory and
  keeps the validated manifests of the 256 most recently used heights below
  it (`durable::MANIFEST_CACHE`, plain data, no pin), filled by reads and by
  each commit with the old head's. A read at the head or at a recent
  `atBlock` (every cursor page carries one) did three store record reads
  under the node lock, each its own redb transaction; now none. The floor
  check still comes first, so a pruned height is refused as before; a
  recovery empties the cache and a reopened engine starts empty. A
  manifest record damaged after its height was cached is found at the next
  read that is not cached (after a restart), not by the cached reads.
- A page group whose range or prefix run was stopped at its 65,536-term cap
  re-plans once after 2,048 probe misses (candidates whose loaded row
  failed a literal), from the id after the last one, walking runs further,
  so that the run can drive the rest of the page in id order instead of a
  scan of rows (alone) or of a posting's rows (beside `Eq`, as `chainid = N
  AND blocknumber in [..]`). The first plan is unchanged, so a page whose
  matches are close to the cursor costs what it did.
  `Budget::walk_long_runs(terms)` allows a planned page read's re-plans
  `terms` value terms in all, at most
  `LONG_RUN_TERMS` (2^20, about 10.5 million units on the GLM schedule),
  and never past 65,536 chunked postings per walk; without it nothing
  re-plans. The node allows it for the page an `arkiv_query` returns, up to
  what its 25-million-unit read budget has left beyond a full 8 MiB page;
  counts, offset walks and sort walks never re-plan. Pages, cursors and
  counts are unchanged (a test compares them page by page, to the end,
  never re-planning, re-planning at the first miss, mid-page, after the
  last match, with too small an allowance and in one group of two). A
  completed walk keeps its direct postings' ids in one sorted list instead
  of one posting handle per term. On 60,000 synthetic records, with the cap
  scaled to 1,000 terms, a page of 100 over a 5,000-value window at the end
  of creation order loads 2,884 objects instead of 58,801 (2,048 rows, the
  walk, the page), one over 1,100 values 2,833 instead of 62,959, and the
  same window at the start 134 either way. The most a re-plan adds is the
  walk of the read's allowance, spent for nothing when the run is longer.
  See [planned evaluation](docs/metering.md#planned-evaluation).
- Read trace: `--read-trace FILE` (producer and full, off by default) appends
  one JSON line per detached read (`arkiv_query`, `arkiv_getEntity`,
  `arkiv_getEntityCount`, `query/eq`, `query/range`, `state/explore`): what
  it asked, how it ended (answered, refused, past its deadline, abandoned by
  its client), its wall, queue, lock and CPU time, pinned height and metered
  units, and what it read: decoded-node cache hits and misses per map and
  node kind, store object and record reads, and file reads below redb's page
  cache with their offsets. `--read-trace-events N` (default 4096) caps the
  object reads and file reads listed per line; totals stay exact. Collectors
  are thread-local and armed only on the thread running a traced read; off,
  each hook is one flag check. See [read trace](docs/read-trace.md).
  Responses, metering, state and metric names are unchanged.
  `MapKind::name` is new; `IoProbe::named` names the file a probe's reads
  are attributed to.
- Measurement switches for the read study (environment, not flags):
  `ARKIV_STATE_NODE_CACHE_MIB` and `ARKIV_STATE_PAGE_CACHE_MIB` resize the
  state's decoded-node cache and redb page cache on a producer or full
  node, which now logs the sizes it runs with (`state_caches`). The
  entries above give the defaults of this release and the flags that set
  the same sizes.

- Conformance kit: the external harness (`golem-db-conformance-testing`) is
  retired. Upstream moved its conformance tests into golem-db and the
  repository stopped being reachable on 2026-11-30, which failed the gating
  workflow at "Fetch the suites". `ci.sh external` and `ci.sh smoke`,
  `external-harness.patch` and the two expected-failure lists are removed;
  both workflows run `golem-api`'s own checks and golem-db's
  `crates/conformance` (100 tests run, 94 pass on our engine, 6 expected
  failures), as before. The harness's 186 tests (178 passed on our engine)
  and its load-tool smoke run no longer run; its last results are in the
  kit's README.
- Fixed: `GET /signed/v1/status` answered `429 {"error":"ServerBusy"}` while
  a block import held the node lock for more than a second, and a follower
  that catches up imports block after block. Seen on the Kenobi follower
  (16.8 million records) catching up 240 blocks with transactions after a
  restart with a cold page cache, at about two blocks per second: about
  half of ten status requests came back without a head (their bodies were
  not kept; a test with write sections of 1.5 s reproduces the refusal).
  The status is now answered at once
  with what the writer found when it took the lock (the head before the
  block in progress). Other REST requests are still refused after a second
  in that situation, and JSON-RPC requests wait.
- Removed: the upgrade of files written before 0.1.0-alpha.9 (no inclusion
  lists, no height index in `history.redb`). `state migrate-records`, the
  same step at a node's start (`records_migrated`) and the refusal of such
  files by the snapshot commands are gone, with the store functions only
  they used. No such file can reach this version: it reads state layout 3
  only, and every layout-3 file has both indexes from its first block.
- `history.redb` no longer gets the marker record
  `signed-history/height-index`. Nothing else stored changed, and a node
  of 0.2.0-alpha.1 is opened as before. Going back: 0.2.0-alpha.1 given a
  run directory that this version created runs its record migration once
  at start (it finds nothing to write and sets the marker), and its
  snapshot commands refuse the directory until then.
- [golem-db's load benchmark](docs/golem-db-load-benchmark.md#repeated-on-020-alpha1)
  repeated on the released engine: block times within 1% of the layout-3
  runs of the same day, queries within 10%, every query count equal to
  golem-db's.
- Help and documents no longer describe releases before 0.2.0 as peers or
  as owners of a run directory. `state gc-enable` and `state migrate` stay:
  they turn an archive of this version into a window node.

## 0.2.0-alpha.1 — 2026-11-30

State layout 3. **Not a drop-in upgrade.** The same content has another
state root under layout 3, so a 0.2 node cannot open a 0.1.x run directory,
follow a 0.1.x chain, install a 0.1.x snapshot or read a 0.1.x genesis
bundle, and nothing converts one into the other. A chain moves by being
built again from its genesis, which gives it a new genesis hash. Block and
transaction formats, the JSON-RPC and REST interfaces and the node's flags
are as in 0.1.0-alpha.11; proofs have a new version.

- Moving a chain with a streaming prefill, as Kenobi has:
  1. Stop the 0.1.x node. Its run directory can stay until the new chain
     serves: 0.2 refuses it and leaves it usable for 0.1.x.
  2. `genesis lock CHAIN --refresh`, then `genesis build CHAIN --out BASE
     --locked`. The chain file needs no change; the lock then records
     `state_layout = 3`, a new state root and a new genesis hash.
  3. `genesis stream-build BASE/genesis.bin --prefill FILE --out BUNDLE
     --sponsor 0xADDRESS --state-out DIR`. The converted prefill stream
     (`prefill.bin`) does not depend on the layout and is used as it is.
  4. Start the producer on an empty run directory with `--bundle BUNDLE
     --prebuilt-state DIR --genesis-install adopt`.
  5. Full and light nodes start on empty run directories with the new
     `--genesis-hash`. Snapshots are taken again from a 0.2 node.
- At Kenobi's size, in the rehearsal on the build machine: step 3 took 2 h
  38 min (5 h 47 min on 0.1.x), step 4 took 50 minutes until the node
  served (about 1.5 hours), and the state file is 82 GiB (106 GiB).
- What a 0.2 node answers to files of 0.1.0-alpha.11, as run for this
  release. Each refusal exits with status 1 and leaves the files usable:

  | Given | Answer |
  | --- | --- |
  | `producer` on a 0.1.x run directory | `IdentityMismatch`, after a line that names the genesis hash `node.redb` records, the hash this build computes and "state layout 3" |
  | `full` on a 0.1.x run directory, `full` or `light` with a 0.1.x peer | `IdentityMismatch`, after the same line for the peer's genesis |
  | `snapshot install` of a 0.1.x snapshot of Kenobi | `UnsupportedVersion`, after `unsupported StateHeader version 2: this build reads version 3` |
  | `genesis verify` of a 0.1.x bundle | `InvalidGenesisBundle`, after the same line |
  | `genesis build --locked` with a 0.1.x `genesis.lock.toml` | `stale or incomplete genesis.lock.toml; explicitly run genesis lock --refresh` |

  The 0.1.0-alpha.11 producer and full node opened their run directories
  again after the refusal and went on with their chain.
- The line before `IdentityMismatch` is new in this release: until now a
  node given files of another state layout printed the code alone.
- `scripts/upgrade-smoke.py` does not apply between 0.1.x and 0.2.0: it
  tests a drop-in upgrade.

- [Write volume](docs/state-write-volume.md): the run with the release
  binaries of 0.1.0-alpha.9 and 0.1.0-alpha.11 on a copy of the Kenobi
  database (13.84 and 0.67 MiB written per block, 22.7 and 62.1 blocks/s).
- [golem-db's load benchmark](docs/golem-db-load-benchmark.md) with a
  durable commit every 64 commits, the node's setting since
  0.1.0-alpha.11: a sixth of the bytes written, blocks 30% to 40% faster,
  2.4 to 3.2 times golem-db's time in blocks instead of 3.9 to 4.5. One
  commit in 64 takes 450 to 650 ms.
- The same benchmark as 10,000 fill blocks, with a durable commit every
  64 and large caches (redb 4 GiB, objects 1 GiB): the caches do not
  change the fill (392 s against 398 s; golem-db 168 s) and make range
  queries 5 to 8 times faster, to 1.4 to 1.8 times golem-db's time.
- Which maps the tree nodes of a load-benchmark block belong to: 83% are
  index (terms 48%, postings 35%), key bindings 13%, rows 4%
  ([load benchmark](docs/golem-db-load-benchmark.md#which-maps-the-objects-belong-to)).
- [Proposal: state layout 3](docs/proposals/2026-11-29-state-layout-3.md),
  leaf buckets and chunked postings as one layout change. A model of the
  layouts (`scripts/index-layout-model.py`, within 2% of the engine on
  today's layout) gives about half the objects per load-benchmark block
  (666 to 310) for a quarter more bytes.
- **State layout 3** (`LAYOUT_VERSION = 3`), the proposal built. Breaking,
  as described above: a store, genesis, bundle, snapshot or proof of layout
  2 is refused, and there is no migration.
  - Maps keep their entries in buckets of at most 4,096 bytes of entry
    weight; values over 64 bytes are objects of their own
    ([state trie](docs/state-trie.md)).
  - A term holds up to 7 record ids in its entry; more go into containers
    of 16,384 ids (a sorted list, or a 2,048-byte bitmap from 1,024 ids)
    under a directory.
  - Equality and range proofs carry a posting's directory instead of its
    ids; a posting of up to 7 ids needs nothing beyond its term entry.
    Proof versions follow the layout.
  - A block of 17 creates at 136,000 records stores 309 objects (183 KiB)
    instead of 650.
  - [golem-db's load benchmark](docs/golem-db-load-benchmark.md#state-layout-3)
    on it: blocks take 38% to 44% less time (the fill with a durable commit
    every 64: 189 s instead of 303 s, golem-db 128 s), 38% to 52% fewer
    bytes are written, an AND of two large terms takes 9 ms instead of 59
    ms, and a range over 10% of the records 7 ms instead of 203 ms
    (golem-db: 27 ms).
  - At Kenobi's size (16.8 million records, a rehearsal build of its
    genesis, [state write volume](docs/state-write-volume.md#state-layout-3-at-kenobis-size)):
    the genesis build takes 2 h 38 min instead of 5 h 47 min, the state
    file is 82 GiB instead of 106 GiB, a producer's first start 50 minutes
    instead of about 1.5 hours, and counts over terms are 8 to 25 times
    faster. The write volume does not change: a record costs about 2.5 MiB
    of pages in either layout, because at that size both write about six
    tree objects per index entry.
  - `scripts/state-layout-3-vectors.py` is a second implementation of the
    encoding; tests pin its map roots and posting values.
  - The default `prepare_visits` is 1,700,000 (was 1,000,000).
- `ed25519-dalek` 3.0.0 (was 2.2.0), which brings `curve25519-dalek` 5.1.0,
  the fix for RUSTSEC-2026-0620. It signs and checks headers in the
  single-producer demo only. The exception for the advisory, added on
  2026-11-29, is removed.
- `golem-api`: `ArkivOptions::redb_durable_every`
  (`ARKIV_REDB_DURABLE_EVERY`), default 1. A measurement switch: the
  adapter has nothing to redo commits from after a crash.

## 0.1.0-alpha.11 — 2026-11-28

The engine, consensus, blocks and the `node.redb` and `history.redb` layouts
are as in 0.1.0-alpha.10. One default changed.

- **`--state-durable-every` is 64 by default** (producer and full), or the
  state window when that is smaller, instead of 1. A node started without
  the flag now makes only every 64th state commit durable and, after a
  crash, executes the blocks since then again from `history.redb` before it
  serves, produces or syncs. At Kenobi's size that is 0.7 to 0.9 MiB written
  per block instead of 14
  ([measurements](docs/state-write-volume.md)). `--state-durable-every 1`
  is the behaviour of 0.1.0-alpha.10 and earlier.
- What this changes for an operator:
  - Stop the node with SIGTERM (`docker stop` with enough time). A clean
    stop leaves nothing to replay; a kill costs a replay of up to 63 blocks
    at the next start (about a second in the measurements).
  - **Going back to 0.1.0-alpha.9 or earlier is only safe after a clean
    stop.** Those binaries have no replay: a producer opened on a killed
    node's run directory would sign other blocks at heights it already
    served. 0.1.0-alpha.10 has the replay and may open the directory in
    either case.
  - The start logs the value in use:
    `{"event":"state_durability","durableEvery":64}`.
- The producer under kills is tested as local processes and in unit tests,
  and the follower on copies of the Kenobi database; a producer at that
  size is not.
- `scripts/state-durable-every-smoke.py` runs on the default setting and
  also kills both nodes a few blocks after genesis.

## 0.1.0-alpha.10 — 2026-11-28

The engine, consensus, blocks and the `node.redb` and `history.redb` layouts
are as in 0.1.0-alpha.9. The node gained one flag and a clean stop; the
other entries are about golem-db's API
([comparison](docs/golem-db-api-comparison.md)).

### Write volume of the state database

At Kenobi's size (`node.redb` 114 GiB) a node writes about 14 MiB to disk
per block, 590 GiB a day at 2 s blocks, nearly all of it redb's allocator
state, which quick repair saves in full with every commit.
[Measurements and options](docs/state-write-volume.md).

- New flag `--state-durable-every N` (producer and full, default 1: as
  before). Only every N-th state commit is durable. The history commit of
  every block stays durable, and after a crash the node executes the blocks
  since the last durable state commit again from `history.redb` before it
  serves, produces or syncs. Measured at Kenobi's size with N = 64:
  0.67 MiB per block instead of 13.8, sync from a peer two to three times
  faster, restart after `kill -9` in about a second with nothing lost. N is
  at most the state window and at most 1,024.
- A state file that has run this way is marked durably and is replayed at
  every start, whatever the flags; a start with N = 1 replays once more and
  removes the mark. **A binary without the replay (0.1.0-alpha.9 and
  earlier) must not open such a file as a producer after an unclean stop**:
  it would sign other blocks at heights it already served. After a clean
  stop any binary may open it.
- The node now closes its databases on SIGTERM and SIGINT instead of
  exiting with them open. With the default settings nothing depended on it;
  shared durability and a database without quick repair do.
- A database open that takes a second or more is logged (`store_open`, with
  the time and whether redb ran its full repair).
- `arkiv-db-redb`: `RedbConfig::durable_every` and `two_phase_commit`,
  `RedbStore::checkpoint`, `close`, `shared_durability` and
  `clear_shared_durability`. Two measurement switches for the state
  database, `ARKIV_STATE_QUICK_REPAIR` and `ARKIV_STATE_TWO_PHASE` (0 or 1).
- Measured and rejected: quick repair off. It writes as little, but the
  restart after `kill -9` took 58 minutes at this size (redb's full
  repair).
- Prototype, not adopted: redb rewriting only the allocator state of the
  regions that changed (`docs/proposals/redb-changed-regions.patch`, against
  redb 4.3.0; the build does not use it). Of the 6.75 MiB redb saves per
  state commit, 221 bytes differ from the commit before. With the patch the
  unchanged node wrote 2.08 MiB per block with every state commit durable,
  and passed redb's tests, ours, and eight kills on a copy of the Kenobi
  database. Open: after a crash it leaks the system pages freed from
  regions it had left alone.

### golem-db's load benchmark on both engines

- golem-db's load benchmark (pull request 182, a draft) runs on our engine
  with `conformance/golem-db/load-bench.patch`; `ci.sh` gained
  `setup-bench`, `bench-smoke` and `bench`.
- `golem-api` reads `ARKIV_REDB_CACHE_MIB`, `ARKIV_OBJECT_CACHE_MIB`,
  `ARKIV_OBJECT_CACHE_ENTRIES` and `ARKIV_REDB_QUICK_REPAIR`
  (`ArkivOptions::from_env`). Defaults are unchanged.
- Fixed in `golem-api`: a database opened with a pruning window never
  deleted state that left the window, so its file only grew. Garbage
  collection is now turned on when such a database is created, as the node
  does.
- `golem-api`: `ARKIV_STATS_LOG` writes what the store wrote per commit and
  the size of every table.
- [Results](docs/golem-db-load-benchmark.md): where our engine is faster
  and slower than golem-db, and two findings about the store itself. At
  Kenobi size it writes about 14 MiB per block, nearly all of it redb's
  allocator state saved by quick repair. And every tree node costs several
  random page writes, because nodes are keyed by hash in a copy-on-write
  B-tree; the document lists the options.

### golem-api: golem-db's public API on the engine

- New crate [`golem-api/`](golem-api/README.md), library name `golemdb_api`.
  It re-exports golem-db's own types (`golemdb-api`, `main` at `f6dae1d`) and
  defines `Database` over the engine, so code written against golem-db
  switches engines by renaming one dependency. It replaces the adapter that
  the conformance kit patched into the external load harness
  (`conformance/golem-db/src/`, removed).
- It is not a member of the node's workspace and nothing depends on it. It
  has its own `Cargo.lock` and toolchain (Rust 1.97), because it depends on
  golem-db as a git dependency, with MDBX and a pinned `reth` commit.
- Queries run on the engine's query form: each filter (`Eq`, `In`, `Range`,
  `Prefix`, `Exists`, `And`, `Or`) becomes one engine query, and pages,
  counts and totals come from the engine. Three cases fall back to the
  crate, with the same results: ORDER BY (the engine orders by record id
  only), a filter whose expansion exceeds 1024 groups or 256 literals in a
  group, and a `str` range bound longer than `max_str_len`.
- Immutable data is served: `immutable_data_schema`, `_append`, `_truncate`,
  `_get`, `_rows_of`, the genesis declaration and
  `OpenConfig::immutable_data_directory`, with golem-db `main`'s behaviour.
  The rows are in a store of the crate's own (`immutable.redb`, or in
  memory), never under the state root. A commit writes that store first and
  the engine second; rows of a commit the engine did not publish are
  invisible and are dropped on open.
- Stand-ins, as before: receipts cost 0 with an empty ledger and budgets are
  not enforced; `index_root` is zeros. Not supported: Blake3 (`open` refuses
  it), `Database::from_store`, a configurable store size cap.

### golem-db conformance: golem-db's own suites gate CI

- The kit runs golem-db's in-repo conformance crate (the draft pull-request
  stack, tip `ef6269a`) and the external harness's conformance crate
  (`a1b6b6b`) on `golem-api`, unmodified except for their `golemdb-api`
  dependency line and 18 call sites the external harness needs to compile
  against golem-db `main`. Each suite runs on golem-db's own engine through
  the crate, as a control, and on ours.
- On our engine: 94 of 100 in-repo tests pass, 176 of 184 external spec
  tests pass, and the SQLite oracle passes. The 14 failures are listed one
  by one with their reason in `conformance/golem-db/expected-failures/`
  (4 metering, 3 Blake3, 1 index root, 1 store size cap, and 5 external
  tests that fail on golem-db `main` too). An unexpected failure, an
  unexpected pass and a changed test count each fail the job.
- **Fixed:** the weekly job that follows upstream had been failing at setup
  since the external harness moved, and the workflow showed green because
  the job was `continue-on-error`. It also followed a golem-db branch that
  was merged in October. It is now a workflow of its own,
  `golem-conformance-latest.yml`, which follows golem-db `main`, the
  conformance stack and the external harness's default branch, and is red
  when any step fails.
- The load tool's `table_log` no longer works on the arkiv backends: it
  reads MDBX's file directly, and the kit no longer patches the harness to
  redirect it. `ArkivDb::table_stats` still returns the numbers.

### Image

- The image build takes Debian's security updates once a day. The layer
  cache had kept the upgrade layer of an earlier day, and the image scan
  stopped the publish on a libzstd1 that Debian had fixed since
  (CVE-2026-124851).

## 0.1.0-alpha.9 — 2026-11-24

Consensus, blocks and the `node.redb` and `history.redb` layouts are
unchanged by both changes below: metrics
([docs/metrics.md](docs/metrics.md)) and snapshots
([docs/snapshots.md](docs/snapshots.md)).

### Database metrics: finer latency buckets, garbage collection time, store and cache counters

- `db_operation_duration_seconds` has 26 buckets instead of 12: 1-2.5-5
  steps from 1 us to 10 s, with 7.5, 15, 20, 30 and 75 ms added where
  durable commits fall. Every commit used to land in the 5-10 ms or the
  10-50 ms bucket, so a p95 answered about 45 ms whatever the latency was.
  The twelve old `le` values are all kept.
- **Changed meaning:** `state_gc_seconds_total` is now the time of the
  garbage collection work inside commits (reference counting, release,
  choosing and applying deletions, the GC tables). It was the wall time of
  the whole commit, `fsync` included. It excludes storing the block's own
  objects and records and redb's commit, where the pages the collection
  dirtied are written with the block's; it is a lower bound of the cost.
- New counters of what the store wrote and read, per `database`:
  `db_objects_written_total`, `db_objects_written_bytes_total`,
  `db_object_reads_total`, `db_object_read_bytes_total` (label `space`:
  `catalog`, `host`, `namespace`; namespaces are summed, their ids are never
  labels), `db_records_written_total`, `db_record_reads_total`,
  `db_record_read_bytes_total` and `db_entries_removed_total`. With
  `db_backend_write_bytes_total` they give the write amplification.
- New counters of the engine's decoded-node cache on producer and full
  nodes: `state_cache_hits_total` and `state_cache_misses_total` (label
  `map`), `state_cache_evictions_total` and
  `state_cache_miss_read_seconds_total`.
- `db_disk_overhead_bytes` is documented part by part (table metadata, slack
  in table pages, redb's own structures, free pages). Free and allocated
  page counts are not exported: redb 4.3.0 keeps them in memory but exposes
  them only through `WriteTransaction::stats()`, which walks every table
  inside a write transaction.
- Local check on 2026-11-25 (release build, 250 ms blocks, 299 blocks,
  1,540 creates, six clients querying): state commits took 10.5 ms on
  average; their p95 reads 18.4 ms from the new buckets and 46.1 ms from
  the old ones. Garbage collection work was 0.36 s of 3.16 s of commit time
  (11.5 %, 1.2 ms a commit); the previous build's counter read over 99 %.
  24,094 objects and 16.5 MB written, equal to the GC counters and, less
  the deletions, to the rows in the file; 340 MB of backend writes for them
  (20.6x, 152x for the small blocks alone). 277,486 cache misses, each one
  store read, 266,184 evictions. No measurable change of store read or
  commit time against the previous build under the same load.

### Snapshots: a full node starts from a copy of the database

Steps 1, 2, 3 and 6 of the
[snapshot sync proposal](docs/proposals/2026-11-24-snapshot-sync.md);
operator guide: [docs/snapshots.md](docs/snapshots.md). Nothing stored and
nothing in block validity changed: `node.redb` and `history.redb` keep
their layout, the pin is a side file, and `scripts/upgrade-smoke.py` passed
0.1.0-alpha.8 -> this code.

- `arkiv-proposer snapshot create --run-dir RUN --out DIR [--no-pin |
  --keep-pin]` copies `node.redb` and `history.redb` of a stopped full node,
  computing each SHA-256 in the same pass, with `genesis.bin`,
  `certificate.bin` and `snapshot.json` (format version, chain ID, run ID,
  source ID, genesis hash, proposer, height, header hash, state root,
  `bodyFloor`, node version, creation time, size and SHA-256 of each file),
  which is written last. A running node and a non-empty `--out` are
  refused. The copy is checked through a read-only open, which leaves its
  bytes as hashed.
- `arkiv-proposer snapshot install --from DIR --run-dir RUN` with the pins
  of `full` (`--genesis-hash`, `--proposer`, `--chain-id`, `--source-id`,
  `--run-id`) checks `snapshot.json` and the genesis against the pins before
  it reads a large file, copies the databases into the empty run directory
  while checking each SHA-256 (`--move`: checks, then renames), and opens
  the result as `full` does. `--peer URL` first asks that node whether it
  can continue the snapshot and refuses if not. `--verify-state` also reads
  every object of the head state, with the walk genesis adoption uses, and
  rebuilds the garbage-collection counts, for a snapshot from an untrusted
  source.
- The snapshot pin: `RUN/snapshot-pin` holds a height, and a producer or
  full node started with it keeps every block body from that height on,
  whatever `--body-retention` says, so that it can feed the nodes installed
  from its snapshot. `snapshot create` sets it; `snapshot pin --run-dir RUN
  --height H` and `snapshot unpin --run-dir RUN` change it; a change
  applies at the next start. Status reports `bodyPin` next to `bodyFloor`
  (`null` without a pin).
- A `full` node whose database already has a head and whose run directory
  has no `prefill.bin` neither downloads nor audits the prefill, and
  serves none (`PrefillBundleRequired`). With `prefill.bin` present nothing
  changes.
- A full node whose peer answers `HistoryPruned` for the block after its
  head logs one `sync_gap` line (its head, the peer, and that it must be
  reinstalled from a newer snapshot) and exits with status 3, instead of
  polling forever.
- `scripts/snapshot-smoke.py` runs the procedure with the real binary: a
  `window` producer, a pinned snapshot follower, more than 256 blocks, an
  installed node that catches up, and the refusals.

## 0.1.0-alpha.8 — 2026-11-24

Alpha pre-release. **A drop-in upgrade of 0.1.0-alpha.7** (and of
0.1.0-alpha.5 and 0.1.0-alpha.6): consensus, blocks, headers, transactions,
signatures, genesis, state roots and the `node.redb` and `history.redb`
layouts are unchanged, and it opens an older run directory in place with no
rebuild or migration. `scripts/upgrade-smoke.py` passed 0.1.0-alpha.7 ->
this code before the version was set, followers and light clients both ways
and rollback included.

### Full followers sync from a public block endpoint, without a token

Steps 4 and 5 of the
[snapshot sync proposal](docs/proposals/2026-11-24-snapshot-sync.md).

- Public `GET /signed/v1/blocks?afterHeight=H&afterHash=X&limit=K` on
  producer and full nodes answers consecutive canonical blocks after `H`,
  each with its certificate, and the sampled signed head. A page holds at
  most 64 blocks and about 3 MiB of block bytes (the first block is always
  returned). Without `afterHeight` it starts at genesis; a wrong or missing
  `afterHash` is `ChainConflict`; an expired body is `HistoryPruned` (410).
  The blocks are read through the height index of `history.redb` and
  returned as stored. They hold nothing JSON-RPC does not already serve.
- A `full` node without `--replication-peer` syncs from that endpoint, up
  to 64 blocks per 50 ms poll, and needs no `ARKIV_PROPOSER_TOKEN`. It
  authenticates every header against the pinned proposer and re-executes
  every block, as before. With `--replication-peer` and the token it syncs
  as alpha.7 does, one block per poll from the private listener.
- Peer URLs (`--peer`, `--replication-peer`) may carry a path prefix where
  a reverse proxy mounts the node: `https://host/rpc`. Credentials, a query
  and a fragment are refused, as before.
- `--allow-http-peers true|false` (default `false`) on `full` and `light`
  accepts `http://` peers beyond loopback, for a private network or TLS
  that ends elsewhere. What is synced is verified the same over either
  transport; a replication token sent over plain HTTP crosses the network
  in clear text.
- **Compatibility:** a peer must run 0.1.0-alpha.8 or later to serve
  `GET blocks`. A 0.1.0-alpha.8 follower started with `--replication-peer`
  and the token still syncs from older peers, and older followers sync
  from 0.1.0-alpha.8 unchanged.
- Local check on 2026-11-24 (250 ms blocks, debug build): a follower
  started on a copy of the producer's `node.redb` and `history.redb`, with
  no token, caught up 412 blocks in under 11 s and ended on the producer's
  head (height, hash, state root).

## 0.1.0-alpha.7 — 2026-11-23

Alpha pre-release. **A drop-in upgrade of 0.1.0-alpha.6** (and of
0.1.0-alpha.5): consensus, blocks, headers, transactions, signatures,
genesis, state roots and the `node.redb` and `history.redb` layouts are
unchanged, and an alpha.7 node opens an alpha.6 run directory in place
with no rebuild or migration. `scripts/upgrade-smoke.py` passed
0.1.0-alpha.6 -> 0.1.0-alpha.7, followers and light clients both ways and
rollback included. **One intended behaviour change:** an `arkiv_query`
`offset` above 100,000 is refused (below).

### A node-local offset limit: `--read-max-offset` (default 100,000)

- Live testing of 0.1.0-alpha.6 on the Sourcify mirror: an offset walk
  passes about 15,000 matches a second, so an offset of 300,000 took 19.8 s,
  400,000 reached the 30-second deadline, and every offset from about
  450,000 up to the budget's cut-off of 1,250,000 held a read slot for the
  whole 30 s and then failed with `ReadDeadlineExceeded`.
- `arkiv_query` with an `offset` above `--read-max-offset` (all node roles
  that serve reads; default 100,000, about 7 s of walk there) is refused at
  once with `-32004` (`limits`), when the read is planned and before any
  state is read: `offset N exceeds this node's limit of M
  (--read-max-offset): page with the cursor of the previous page and its
  blockNumber as atBlock, or narrow the query`. An offset at the limit runs;
  an offset beside a `cursor` is still ignored, as before.
- `--read-max-offset 0` turns the limit off; the alpha.6 budget check stays
  the backstop either way. `ReadLimits::max_offset` (`None` for no limit)
  carries it.
- **The one intended behaviour change:** offsets between 100,000 and the
  budget's cut-off that used to succeed slowly (about 6 to 30 s on the
  mirror) are now refused. Clients page deeper with the cursor, or the
  operator raises or disables the limit.

### Upgrading

- Replace the binary or image (`ghcr.io/scx1332/arkiv-node:0.1.0-alpha.7`)
  and restart. Without new flags the node refuses offsets above 100,000;
  add `--read-max-offset N` to choose another limit, or
  `--read-max-offset 0` to keep alpha.6's behaviour.

## 0.1.0-alpha.6 — 2026-11-23

Alpha pre-release. **A drop-in upgrade of 0.1.0-alpha.5:** consensus,
blocks, headers, transactions, signatures, genesis, state roots and the
`node.redb` and `history.redb` layouts are unchanged. An alpha.6 node opens
an alpha.5 run directory in place and continues its chain, with no rebuild
or migration; alpha.5 and alpha.6 producers, full followers and light
clients accept each other's blocks; alpha.5 reopens a directory alpha.6
wrote. `scripts/upgrade-smoke.py` checks all of this and passed against
0.1.0-alpha.5. Queries that answered before answer the same; the new
refusals replace reads that ended in the deadline or an exhausted budget,
and two reads that were refused below the record floor now answer.

### Expensive reads fail fast instead of running into the read deadline

- On the 16.8-million-entity Sourcify node, `arkiv_query` with `"*"` and
  `offset` 10,000,000, and `arkiv.schema = str('sourcify.v4.contract') ORDER
  BY matchid:u64 DESC` (9.26 million matches), each held a read slot for the
  whole 30 s deadline and answered `ReadDeadlineExceeded`. `matchid >
  u64(59505252) AND arkiv.schema = str('sourcify.v4.contract') ORDER BY
  matchid:u64 DESC` (8.4 thousand matches) took 26.8 s.
- Causes: the 25-million-unit read budget allows far more than 30 s of work
  on a store that size, so the deadline ended these reads, not the budget.
  And offset and sort walks read engine pages of the genesis `max_page`
  (64), planning every group again for each page: the range above was walked
  and its 8.4 thousand postings positioned 133 times.
- **New refusal, `-32004` (`limits`):** an offset or `ORDER BY` walk the read
  budget cannot finish is refused before it starts, when a 20,000-unit count
  probe sizes the match set (stored posting sizes usually do). An offset that
  passes more than 1,250,000 matches (at least 20 units each on the GLM
  schedule) or a sort of more than 480,769 matches (52 units each) is
  refused. The message gives the numbers and suggests a cursor or a narrower
  query. Only reads that exhausted the budget or hit the deadline before are
  refused; an offset past the end of a small match set is still an empty page.
- Offset and sort walks, and the pages of a request, read engine pages of up
  to 16,384 rows (`ReadLimits::WALK_PAGE`, through the new read-side page
  bound `arkiv_db::QueryLimits::max_page`), so a group is planned once per
  16,384 matches. Rows, order, cursors and counts are unchanged; fewer units
  are charged. The 8.4-thousand-match sort plans its run once instead of 133
  times.
- A planned page that projects ids only (an offset's skip) no longer loads
  each row; its charges are unchanged.
- The deadline now also stops a planned count while it positions a range's
  postings, which no charge covers: before, a count over a run of millions of
  terms could keep its read slot for a minute or more after the deadline.
  Every phase of a walk now stops within a few object reads of its interrupt
  (tested at every third read of four walks).
- Not changed: a read the budget can finish runs as before. A walk of the row
  map (a match-all or negated query) costs about 67 µs a row on the Sourcify
  store, more than the budget assumes, so `"*"` with an offset between about
  450,000 and 1,250,000 still ends at the deadline
  (`docs/sdk-1.0-compatibility-todo.md`).

### Transactions below the record floor are served from the kept bodies

- With `bodyRetention: all` (the default `--body-retention archive`) every
  block body stays in `history.redb`, but since 0.1.0-alpha.3
  `eth_getTransactionByBlockNumberAndIndex` and
  `eth_getBlockTransactionCountByNumber` answered `-32006 history pruned`
  below the record floor. The docs disagreed: the API reference and the
  pruning design promised transactions at every height, the OpenAPI text and
  the record-expiry proposal expired them with the records. They now read
  the kept body (authenticated against its indexed certificate), as
  replication and `/headers` already did. With `--body-retention window`
  they are refused as before.
- Still refused below their floors, now documented as such: block JSON
  (`eth_getBlockByNumber`/`ByHash`, with or without whole transactions),
  whose `logsBloom` needs the state before the block, receipts and logs; the
  REST feed (`/feed/blocks/{h}`, 410), whose entries carry each block's state
  changes; request status. Hash lookups (`eth_getTransactionByHash`,
  `eth_getBlockByHash`, `eth_getTransactionReceipt`) cover the record window
  and answer `null` below it; `eth_feeHistory` starts at the record floor.

### Upgrading

- Replace the binary or image (`ghcr.io/scx1332/arkiv-node:0.1.0-alpha.6`)
  and restart with the same flags; there are no new flags and no migration.
  Producers and followers may be upgraded in any order.
- Clients that page with an `offset` past 1,250,000 matches, or sort more
  than 480,769, get `-32004` at once instead of `ReadDeadlineExceeded` after
  30 s: page with the cursor or narrow the query.

## 0.1.0-alpha.5 — 2026-11-22

Alpha pre-release.

### Clean stop on SIGTERM and SIGINT

- The node stops on SIGTERM or SIGINT once no block is in flight: it waits
  for the node lock, under which every block commits durably, and exits 0
  (logged as `{"event":"shutdown",...}`). Before, it had no signal handlers:
  as PID 1 in a container it ignored SIGTERM, so `docker stop` and Kubernetes
  waited out the whole grace period and then killed it.
- New dependency: `signal-hook-registry` (tokio's `signal` feature).

## 0.1.0-alpha.4 — 2026-11-22

Alpha pre-release. Block timestamps follow the wall clock, and the node
ships as an attested, scanned container image. **Breaking:** older nodes and
light clients require the timestamp to equal the schedule
(`start + height × period`) and refuse blocks from a 0.1.0-alpha.4 producer
once its chain has stopped for longer than a block period; upgrade followers
first. Stores and chains from 0.1.0-alpha.3 open unchanged.

### Block timestamps follow the wall clock

- The producer stamps each block with the wall clock, at least one block
  period after its parent and never before `genesis start + height × block
  period`. Before, the timestamp was exactly that floor, so a chain that had
  stopped stayed behind real time by all its downtime (a node restarted
  after 9 hours of rebuilds reported blocks 9 hours old).
- Nodes and light clients accept a header whose timestamp is at or after the
  floor and, where the parent is known, at least one period after it. Chains
  stamped the old way still verify. Gas estimates simulate the next block
  with the same rule. Details: `docs/signed-proposer-v1.md`.
- `SignedGenesis::timestamp` is now `earliest_timestamp`; `next_timestamp`
  and `check_successor_timestamp` are new. `Host::set_clock` replaces the
  producer's clock in tests.

### Metrics

- The node sample (head height and timestamp, pool, retention) no longer
  freezes on a busy producer: the sampler retried the node lock once a
  second and, with 250 ms blocks, almost never got it. It now retries every
  20 ms.

### Security checks

- `security.yml` (on push to main, on PRs, weekly), ported from
  golemfactory/golem-p2p, runs pinned, checksum-verified tools:
  - `cargo deny` and `cargo audit` on the Rust dependencies;
  - `zizmor` and `actionlint` on the workflows;
  - `gitleaks` over the whole git history;
  - Trivy on the published image, weekly.
- The Image workflow scans each image with Trivy before publishing. A fixable
  HIGH or CRITICAL stops the publish, and the full report goes to code
  scanning. See `docs/security-checks.md`.
- Dependency updates for RustSec advisories:
  - rustls 0.23.46, rustls-webpki 0.103.17 and webpki-roots 1.0.12;
  - quinn-proto 0.11.19 and quinn-udp 0.5.16;
  - url 2.5.9, ruint 1.20.0, tokio 1.54.1, rustix 1.1.6 and yoke-derive 0.8.4.
- Remaining exceptions: crypto-bigint 0.5, via k256 through alloy, which has
  no fixed release, and paste, which is unmaintained.
- Every workflow action is pinned to a commit. Checkouts no longer keep the
  token, and write permissions are given only to the job that publishes.

### Container image

- `Dockerfile` builds the node (`arkiv-proposer`) into a `debian:bookworm-slim`
  image that runs as uid 10001 with its state under `/data`, for Docker and
  Kubernetes. Ports: 9500 (API and JSON-RPC), 9501 (private), 9600
  (metrics); the binary still binds 127.0.0.1 unless told otherwise.
- The `Image` workflow builds it beside CI, starts a producer in it as a
  smoke test and publishes `ghcr.io/scx1332/arkiv-node`: `main` and
  `sha-<short>` from main, `X.Y.Z[-pre]` and `latest` from release tags.
- Each published image carries a build provenance attestation (Sigstore,
  stored on GitHub and pushed to the registry): `gh attestation verify
  oci://ghcr.io/scx1332/arkiv-node:TAG --repo scx1332/arkiv-state-db-experiment`.

## 0.1.0-alpha.3 — 2026-11-22

Alpha pre-release. Disk use is bounded by a 256-block window: old state,
indices and per-height records are deleted, not only refused. **Breaking:**

- A store that collects garbage is store format 2; older binaries refuse it.
- A request identity is unique for 256 blocks, not forever (below). Nodes
  on older binaries would refuse a block that reuses an older identity.
- `--metrics-interval-secs` is replaced by `--metrics-table-stats-secs`.

### State is pruned to a 256-block window

- `--state-retention` defaults to 256 for producer and full roles on new or
  adopted state. A file that has always been an archive stays one unless it
  is migrated (`state migrate --run-dir DIR --state-retention N`).
- Trie objects (entity data and indices) are reference-counted from the
  head and deleted inside the block commit once no retained snapshot or
  open reader can reach them. Per-block budgets are floors, so the backlog
  cannot keep growing.
- Nothing that feeds roots, receipts or charges reads garbage-collection
  rows.
- Status shows `stateGc`; `state_gc_*` metrics need no walk. Offline:
  `state gc-enable | gc-status | gc-verify | table-stats`.
- On the 16.8-million-entity Sourcify state, `node.redb` grew 3 GiB over
  12,000 blocks, against 544 GiB in 76 minutes before
  (`docs/benchmarks/2026-11-20-sourcify-pruned-soak.md`).

### Metrics no longer walk the database

- The exporter's periodic table walk held one redb read transaction for
  tens of minutes on a large state, so no freed page could be reused; it
  pinned 536 GiB of a 650 GiB file. File sizes now come from `stat`; the
  walk is opt-in with `--metrics-table-stats-secs N`.

### Per-height records expire with the state window

- **Protocol: a request identity is unique for 256 blocks**
  (`REQUEST_IDENTITY_WINDOW`), not forever. A block may not include an
  identity one of the previous 256 blocks included; an older identity may be
  used again. Nonces still make every transaction single-use. Older binaries
  would refuse such a block.
- A window node expires block records, feeds, receipts, inclusions, the hash
  index and floor records below `recordFloor` (status, metrics), inside
  block commits. They answer `HistoryPruned`; hash lookups answer `null`.
  Restart reads only the kept blocks.
- `--body-retention archive|window` (default `archive`): bodies in
  `history.redb` are kept for followers and light clients that start from
  genesis, or deleted with the records.
- Files from before are indexed once at start (`state migrate-records`).
- `CommitBatch` carries record and object removals.

### Stricter requests and typed errors

- **A y-parity above 1 is `InvalidEthereumTransaction`**; it was reported as
  `GasPriceBelowMinimum`.
- **Quantities are minimal `0x` hex.** `"0x+1"` was accepted; a sign, an
  empty `"0x"` and leading zeros are refused. `"0x0"` is valid.
- **`arkiv-proposer` subcommands take only their own flags.** `keygen --out k
  --peer x` wrote a key; it is refused with `InvalidRequest` before any side
  effect.
- **A submitted transaction is validated once**, outside the node lock
  (`protocol::ValidTx`); it was validated again under the lock.
- The demo runtime answers 500 when a response cannot be serialized, not an
  empty 200. `Branch::checkpoint` and `Branch::seal` are banned in
  `arkiv-node`; the fallible forms are used.
- Error codes are a closed `ErrorCode` enum rendering the same strings;
  `HistoryPruned` details travel in the error. Durable-engine messages name
  the admission fault ("genesis row fails admission: ..") where they said
  "row exceeds admission limits".

### Structure

- Test support (`arkiv_db_storage::testing`, `arkiv_db_redb::testing`) is
  behind a `testing` feature and is not compiled into the node. The durable
  import entry points nothing called (`prepare_import`, `import_checkpoint`,
  `initialize_from_staged`) are removed.
- `arkiv-node`: `signed/rpc` and `signed/rpc_reads` are module trees with one
  function per JSON-RPC method; the due schedule, expiry resolution and
  account debit exist once; `exec` takes a `BlockEnv` and a `Mode`. A failing
  CLI prints the underlying cause on stderr before its final code line;
  response bodies are unchanged.
- `arkiv-db`: `engine.rs` is the `engine/` module tree; proofs, durable
  publication and the codec share helpers; integration tests are one binary
  (`tests/it`) over `tests/support`.
- `arkiv-node`: `signed` no longer imports from `demo` (`text`, `dev`,
  `http`, `entity_json`, `fsutil`, `error` modules); `Host::create` takes a
  `Launch` and a `Prefill`; the proposer has one function per subcommand.

### Cleanup

- **Licence: GPL-3.0-or-later** (root `LICENSE`, every crate manifest).
  `vendor/alloy-trie` keeps MIT OR Apache-2.0.
- Removed code that only its own tests used: the raw key-value facade
  (`Database`, `KvStore`, `MemoryStore`, `WriteBatch`), `KeyWriter` and
  `KeyReader`, `arkiv::execute_batch`, `SignedTx::from_bytes`,
  `SignedBlock::from_bytes`, and the unused `vendor/reth-trie`.
- Removed `arkiv_db_memory::persistent` (unused), about thirty unused public
  items, duplicate runs of the storage contract suite, tests that compared a
  method with its own wrapper, and charge vectors pinned in two files. The
  workspace runs 1,167 tests, was 1,319; no pinned vector changed.
- `FaultyStore` forwards `stage_objects` and `relabel`, as documented. A
  panicking adoption worker no longer leaves the others waiting.
- Documentation states the current formats and limits; finished plans, run
  logs and nine obsolete scripts are gone or under `docs/runs/`. Open items:
  [docs/code-quality-todo.md](docs/code-quality-todo.md).

### Receipt polling no longer starves block production

- **Stored blocks are authenticated once.** `eth_getTransactionReceipt`,
  `eth_getBlockByNumber`, `eth_getLogs` and the other block reads re-read and
  re-authenticated the whole stored block on every call (a signature recovery
  per transaction, every digest), under the node lock. A client polling for
  receipts kept the lock busy, so the producer and `eth_sendRawTransaction`
  waited: a wave of 8 transactions took two to three blocks. The host now
  keeps the 32 highest blocks it has read (`Host::shared_block`).
- **Logs hash each transaction once.** `block_logs` hashed the transaction
  body and the block header once per log, 128 times for a full block.
- Measured through the SDK (2,000 entities, 250 ms blocks, 8 transactions of
  16 creates in flight): **485 entities per second, was 162**; 118 entities
  per block of the 128 a block holds; p50 transaction latency 242 ms, was
  663 ms (issue #12). No protocol or response change.

### Expiry: 128 per block, and a full block spills to the next

- **A height holds up to 128 expiring entities** (was 16). A signed genesis
  accepts `expiry_per_block` from 1 to 128 (`MAX_EXPIRY_PER_BLOCK`, the most
  operations a block holds); a producer started without a bundle and the new
  preset `arkiv-entity-v3/glm-v2@5` use 128. Creates sharing one lifetime in
  one block (8 transactions of 16) therefore all commit; before, 7 of 8
  reverted with `ExpiryCapacityFull` (issue #9). Purge stays exact: block `E`
  deletes every entity recorded at `E`.
- **This is a genesis parameter.** An existing chain keeps the value in its
  genesis (16) and opens unchanged; to get 128 an operator creates a new
  chain from a new genesis (bundle profile `[chain_params] expiry_per_block`,
  or the `@5` preset). The value must fit the expiry reservation: 128
  deletions reserve 6,835,200 of the default 10,000,000 units at 39 cells per
  record and fit up to 61 cells; a 64-cell profile needs 123 or fewer.
- **Preset versions.** `arkiv-entity-v3/glm-v2@4` is still accepted and
  expands to the same bytes (now kept in
  `crates/arkiv-node/src/genesis_presets/`), so chains authored with it lock,
  build and verify the same genesis. Changed on purpose, with new hashes:
  `docs/examples/genesis-bundle/profiles/fixed-glm-v2.toml` (the `@5`
  expansion) and `docs/examples/far-future-prefill/far-future-glm-v2.toml`
  (both `expiry_per_block = 128`, so the `sha256`/`bytes` pins in the two
  `chain.toml` files), the examples and smoke scripts that named `@4` (now
  `@5`), and the golden hashes of tests built on the default native genesis.
  A bundle rebuilt from these examples is a different chain than one built
  from the old files.
- **Spill (consensus).** An operation that sets an expiry (create,
  `extendExpiry`, a generic record's create or patch) and resolves to a full
  height is recorded at the first of the next 64 heights with room
  (`EXPIRY_SPILL_WINDOW`), in execution order, and fails with
  `ExpiryCapacityFull` only when all 65 are full. Permanent entities never
  spill; generic records never spill past `max_lifetime`; genesis prefill
  rows stay strict. Rent is charged for the height asked for, so the extra
  blocks are free. Events (`EntityCreated`, `ExpiryExtended`) and reads report
  the recorded height. Upgrade every node of a chain together; a chain whose
  history contains an `ExpiryCapacityFull` rejection cannot be re-executed
  from genesis by this version (the rejected write would now succeed).
- When the whole window is full, `eth_call`/`eth_estimateGas` answer with an
  `Error(string)` revert reason naming the blocks and the capacity instead of
  empty revert data.
- Measured sweep of a full height on durable redb (commit included, empty
  block 5 to 8 ms): 128 typical entities 19 ms; 128 worst-case entities (31
  indexed strings and a 128 KiB value) 260 ms, 64 take 134 ms, 32 take 50 ms.
  128 suits block periods of 1 s and more; a 250 ms chain that must bound the
  worst case should set 32. See `docs/entity-expiration.md`, the new page on
  the whole expiry lifecycle.
- The simulator/demo genesis (`demo::workload::genesis`) keeps 16: simulator
  stores check their parameters against it.

### `str` values take any UTF-8

- A `str` value may hold control characters (C0 and DEL were refused): only
  valid UTF-8 and the 128-byte cap bound it, as on the Arkiv network. SDK
  1.0's health suite writes `"line one\n\tline two"`, which
  `eth_estimateGas` answered with `InvalidArkivAttribute`. The rule is shared
  by transactions, genesis prefill rows and query literals, so such values
  are stored, returned and queryable (`=`, ranges, `STARTSWITH`, `ORDER BY`)
  with the characters raw inside `str('...')`.
- **Consensus:** this widens which transactions and prefill rows are valid.
  A producer on this version can include a transaction that a full follower
  on an older binary refuses, so upgrade every node of a chain together.
  Existing state stays valid.
- `scripts/sourcify-v4-prefill.py` no longer refuses such strings either.

### `arkiv_query`: `ORDER BY`

- A query may end with `ORDER BY name:type [ASC|DESC]`, as SDK 1.0's
  `orderBy(asc(...))`/`desc(...)` sends it: one attribute read as one type,
  indexed or not (`$key`, `$owner`, `$creator`, `$expiresAt` and
  `$createdAt` carry their own). A match without a value of that type sorts
  below every value; ties come in record-id order in either direction.
- It is upstream's fetch-and-sort: every page reads the key and sort cell of
  every match at the pinned snapshot, keeps the first `offset + limit` in a
  bounded heap and reads that window's rows by key, all charged to the read
  budget (`-32004` when the match set is too large to sort). Sorted pages
  page by `offset` (with `atBlock` and `select.count`) and carry no cursor; a
  `cursor` beside `ORDER BY` answers `-32005`, and a sorted window past the
  8 MiB cap answers `-32004` instead of being shortened. `select.count` and
  `arkiv_getEntityCount` ignore the clause.
- The UDC SDK smoke sorts through the schema (`desc("views")`,
  `asc("$key")`, and `asc("title")` on an unindexed column), paged by offset.
- Open items are listed in `docs/sdk-1.0-compatibility-todo.md`.

### `arkiv_query`: SDK 1.0 paging, counts and ranges

- `offset` (hex or number) skips that many matches before the page, in
  record-id (creation) order. The node walks the skipped matches by id, one
  engine page at a time, then reads on after the last of them
  (`Snapshot::cursor_after`); the walk is charged to the request's read
  budget, so a deep offset answers `-32004` (`limits`) instead of scanning
  for free. An offset at or past the end is an empty page without a cursor. A
  cursor carries its own position: it continues past an offset page, and an
  `offset` beside it is ignored.
- `select.count` adds `count`, the hex size of the whole match set at the
  block, independent of `limit`, `offset` and the cursor and repeated on every
  page; selected with no entity field (SDK `client.count()` sends
  `{count: true}`), it is the whole answer, with `data: []` and no cursor. It
  is the planned count, charged to the same budget; a query beyond the group
  and literal bounds counts by the bounded scan, as its page reads.
- Both compose with `atBlock`: offset pages pinned to page one's
  `blockNumber` stay on that snapshot while the head moves. SDK 1.0 sends no
  `atBlock`, so its offset pages read the head and shift when entities are
  written between them (see `docs/sdk-compatibility.md`).
- Comparisons (`<`, `<=`, `>`, `>=`) take every indexable type, in index
  order, and `a BETWEEN lo AND hi` is an inclusive range whose bounds share a
  type (`lo > hi` matches nothing), as the reference grammar and SDK 1.0 have
  them. `n > str('x')` used to be a type error; `between` is now a reserved
  word in queries.
- `Snapshot::cursor_after` builds a cursor of a snapshot that resumes a query
  after any record id, as if a page had ended there; a page cut to fit the
  8 MiB response cap now continues from one instead of re-reading the
  snapshot with the shorter limit.
- `scripts/udc-sdk-smoke.{py,ts}` target SDK 1.0.x: `getEntity` over
  `arkiv_getEntity`, `limit`/`offset` windows with `withCount()`,
  `client.count()`, `between` and a `str` range through a schema, offset pages
  pinned with `atBlock`, and `ExpirationTime.max()` where it used the removed
  `permanent()`.

### `arkiv_getEntity` for SDK 1.x

- JSON-RPC `arkiv_getEntity` (`[key]` at the head or `[key, block]` at a
  retained block) returns one entity with every field except
  `attributeSchema`, or `null` when no live entity has the key, the shape
  `@arkiv-network/sdk` 1.0's `getEntity` reads. It is planned as the one-row
  `$key` query and is a detached read like `arkiv_query`.

### Node lock: reads wait out holders, writers go first

- A light node's verified reads no longer fail with `ServerBusy` because a
  node lock is held at that moment. `query/text` had answered such a refusal
  as a 200 with `"error":"ServerBusy"` and verification `failed`, whenever the
  forwarded `query/eq` found the producer's lock taken by a follower's header
  poll; `scripts/signed-proposer-smoke.py` failed about one run in four.
- Block production and follower sync are the lock's writers and the only
  callers that queue on it; everything else polls it, yields to a waiting
  writer and takes turns (reads one at a time, JSON-RPC requests one at a
  time, the two alternating when both wait). REST requests, transaction
  admission and control included, detached reads pinning their snapshot
  (`query/eq`, `query/range`, `state/explore`, `arkiv_query`,
  `arkiv_getEntityCount`) and a light node's verified reads wait out a holder
  for about a second, then answer `ServerBusy`; other JSON-RPC requests wait
  without a limit. JSON-RPC `arkiv_query` and `arkiv_getEntityCount` used to
  wait for the lock up to `--read-deadline-secs` and now answer `-32010`
  (`ServerBusy`) once it has been held for about a second. In a release-build
  stress run with clients hammering `query/eq`, light verified reads or
  `arkiv_getEntityCount`, the producer made 115 to 118 of 118 blocks in 6 s
  (before: 1 to 21 under `query/eq` or `arkiv_getEntityCount`) and the light
  stayed within one block (before: 103 behind under `query/text`).
- A light node verifies a proof outside its lock and then confirms, under
  it, that it still accepts the header (`light::verify_eq_at`,
  `light::verify_range_at`).
- A full node keeps the certificates it authenticated for up to 256 of the
  highest heights read, so header reads and snapshot pins no longer repeat
  signature recovery under the lock.

### Live permanent entities and rent outside gas

**Breaking:** block format version 5 (the genesis gains the rent clock,
`block_period_ms` and `max_rent_lifetime_seconds`, and the storage cap
`max_new_storage_units_per_block`, under digest domain `arkiv/genesis/v4`;
each transaction outcome gains `rent_wei`, under `arkiv/outcomes/v2`) and
protocol version 5. Earlier genesis files and stores are refused; formats and
protocols 3 and 4 were never released.

- Live creates and extensions accept `expiresAt = 2^64 − 1` (the SDK's
  `ExpirationTime.permanent()`). Such entities are never scheduled or swept;
  reads and `EntityCreated`/`ExpiryExtended` logs report `0xffffffffffffffff`.
  Status reports `permanentEntitiesSupported: true`, the `permanentEntities`
  rules, and no longer lists `permanent-entities` as unsupported.
- Rent rule `glm-rent-v3`: rent is GLM, not gas. It is 20 gwei per storage unit
  per day (the former rate at 2-second blocks), priced per second at the
  genesis block period, so a year costs the same at every period. It is a
  separate debit from the sender, burned like the fee, that counts against
  neither the transaction nor the block gas limit: a full 128 KiB entity made
  permanent executes in about 850,000 gas and pays about 0.97 GLM of rent in
  one transaction.
- Rent is never charged past `height + cap`. Create, growth and extension
  charge through `min(expiry, height + cap)`, recomputed from the current
  height, so every lifetime of at least the cap, permanent included, costs the
  same, and shorter ones are priced exactly. An extension pays only the growth
  of the capped horizon. Permanence never costs less than one cap per unit.
- The cap is a genesis consensus value in seconds (default 31,536,000, one year;
  at most 100 years), applied in blocks rounded up at the genesis block period
  (which a signed genesis requires to equal its timestamp period). Status
  advertises `rentRule`, `rentCharging`, `rentWeiPerStorageUnitDay`,
  `rentBlockPeriodMs`, `maxRentLifetimeSeconds` and `maxRentLifetimeBlocks`.
  Profiles set `max_rent_lifetime_seconds`. A producer without a bundle uses
  a year.
- Rent is bounded only by the sender's balance: a wallet's `gas × price +
  value` does not cover it. An operation risks about 1 GLM at most; a signed
  allowance is planned for when the SDK can set one.
- An operation whose rent the sender cannot pay after its gas reservation
  fails with `ArkivFault::InsufficientRentBalance` (tag 17); its transaction
  rolls back, gas charged, no rent. Admission checks nonce, sizes, capacity,
  fee and value first, then quotes the transaction's rent (its operations in
  order, each seeing the earlier ones, with a 64-block height margin) and
  refuses a sender who cannot cover it with `insufficient funds for gas *
  price + value + rent`. `eth_estimateGas` returns execution gas only.
- The producer builds each block in one execution: a transaction whose gas
  reservation an earlier rent consumed is left out with its sender's later
  ones, and after each commit pending transactions their senders can no
  longer cover are dropped. A dropped transaction answers
  `eth_getTransactionByHash`/`eth_getTransactionReceipt` with `transaction
  dropped: ...` and native status `dropped` with the reason.
- `max_new_storage_units_per_block` caps the storage units a block's
  committed transactions add (default 1,500,000, the most the default input
  cap admits, so nothing changes by default). The producer defers what would
  cross it; a transaction that alone exceeds it is refused at admission;
  followers refuse a block over it. Status advertises
  `maxNewStorageUnitsPerBlock`.
- Receipts add `rentFee` (wei); native request status adds `rentChargedWei`,
  and the block feed's transactions `rentWei`.
- Only the owner extends an entity beyond one rent cap ahead: a
  permissionless-extension entity takes anyone's extension up to `height +
  cap`, and another account asking further, permanence included, is refused
  with `ArkivFault::PermanenceOwnerOnly` (tag 18). Extending a permanent
  entity to permanent is a no-op success; a finite expiry is
  `ExpiryShortened`. `PermanentStorageUnsupported` (fault 14) is no longer
  produced.
- Entity expiries are no longer bounded by `max_lifetime` (no `TooFar`);
  `max_lifetime` now bounds generic records only. Finite prefill rows burn the
  capped rent in wei; sponsored permanent rows are waived before any quote.
- The signed transaction cap is 384 KiB (the native envelope stays at
  256 KiB), so an Ethereum transaction, which carries its original bytes
  beside the envelope, fits a full 128 KiB entity.

### User-defined columns

**Breaking:** user-defined columns (UDC), the entity model of the JS SDK's
`udc/docs` branch. Block format version 2 and protocol version 2. Genesis
files, prefill streams, stores and SDK clients from earlier builds are
refused; start a fresh chain.

#### Entity model
- An entity is its seven system cells plus named, typed user attributes. The
  payload and content type are gone: `$payload` and `$contentType` are no
  longer created, writable, removable, queryable or returned.
- Bit 7 (`0x80`) of an ABI attribute `typeId` marks the attribute indexed;
  the low seven bits keep the type IDs 1–10. Indexed attributes are stored
  as engine attributes (queryable), unindexed ones as fields (stored and
  returned only). `bytes` is a user type, never indexed (`0x87` is refused).
  Type 0 stays the patch-only tombstone and may not carry the flag.
- A patch stores each attribute with the flag of its new triple.
- Entity operations carry each attribute as an engine `Cell` (kind ‖ value),
  so the flag is signed, encoded in blocks and replayed. This layout change
  is block format version 2: transaction and block-input digests use the
  `arkiv/tx/v2` and `arkiv/inputs/v2` domains.
- Each `bytes` value is at most 128 KiB, and the `bytes` values of the
  resulting entity, after a create or patch, at most 128 KiB together
  (`ArkivFault::EntityTooLarge`, tag 16).
- At most 32 triples per create or patch. Signed genesis now requires
  `max_cells` between 39 and 64, so the system cells always leave room for 32
  user attributes; the default and preset profiles use 39.

#### JSON-RPC
- `arkiv_query` entities match the SDK's `RpcEntity`: `attributeSchema`
  entries are `{name, type, indexed}`, and `attributes` include unindexed
  attributes, `bytes` values too. `select` takes the SDK's `RpcSelect` keys;
  `payload` and `contentType` are refused as unknown keys.
- Query refusals use the SDK's code table: -32001 parse (with `data`
  `{position, expected, got}`), -32002 type, -32003 literal, -32004 limits,
  -32005 cursor, -32006 block. `HistoryPruned` moves from -32001 to -32006 on
  every method, `ServerBusy` from -32005 to -32010, and the WebSocket
  subscription limit from -32005 to -32011.
- Predicates never match unindexed attributes.
- Verified equality pages list every attribute of each proven entity with its
  `indexed` flag; the entity profile is `arkiv-entity-v3`.

#### Gas
- Storage units count every cell's name, value and two tag bytes, whatever its
  name; only indexed cells add the 128-unit posting reservation. The
  calibration in `docs/glm-gas-v1.md` is regenerated.

#### Genesis
- Prefill rows use row codec 3 in both framings (`ARKPFL01 ‖ u32(3)` and
  `ARKPFL02 ‖ u32(3)`): each attribute is `CellName ‖ Cell`, with kind `01`
  indexed and `02` unindexed; no payload or content type; at most 32
  attributes and 128 KiB of `bytes` per row. See `docs/genesis-bundle-v1.md`.
- Authored entities give each attribute exactly one typed value and an
  explicit `indexed`; `bytes`, `bytes_text` and `bytes_file` spell bytes
  values. Dataset formats are `arkiv-entities-toml-v2` and
  `arkiv-entities-jsonl-v2`.
- `arkiv-proposer create` takes `--data-file` (an unindexed `bytes`
  attribute `data`) instead of `--payload-file`.

## 0.1.0-alpha.2 — 2026-10-11

Alpha pre-release. **Breaking:** state layout 2. Stores, genesis files and
proofs from 0.1.0-alpha.1 are rejected at open, and there is no migration;
start from fresh stores.

### Engine
- Unpadded, prefix-free keys ([#2](https://github.com/Arkiv-Network/arkiv-state-db-experiment/pull/2), issue #1).
  - The trie accepts variable-length keys with a maximum length. No stored key
    may be a strict prefix of another, and such inserts are rejected.
  - Term keys are `name || type tag || presence || value`:
    - names and raw keys are escaped and end in `00`;
    - each string value byte is incremented by 1, with a `00` terminator;
    - scalars keep their fixed-width encodings.
  - Raw-record and record-key-binding keys are unpadded the same way.
  - Example sizes: `color = "red"` goes from 164 bytes to 12, and a `u64`
    value from 164 to 18.
- Complete range proofs take inclusive, exclusive and unbounded endpoints
  directly; the successor and predecessor arithmetic on padded keys is gone.
- The indexed-string limit is separate from the key encoding. The default
  and Arkiv limit stays at 128 bytes, and a generic instance can configure
  up to 512. Verifiers must use the instance's committed genesis limits.
- Metering is unchanged (model version 3).

### Performance (NVMe, against alpha.1)
- 1.04–1.26x higher throughput wherever the difference is significant, with
  the largest gains on index-heavy workloads (1.26x with 16 indexed
  attributes). Concurrent reads are 12–18% faster.
- Reachable state is 6.5–33% smaller and equality proofs are 2–5% smaller.
- Against golem-db 57c48ca, throughput is 1.2–3.4x higher; 12 of 13 results
  are significant.
- Details are in `docs/benchmarks/2026-10-11-prekucki-v1.md`.

### Tests
- Added BTreeMap differential tests with variable-length keys, adversarial
  range-bound and proof tests, and tests at the 512-byte ceiling.

### CI
- GitHub Actions run workspace checks (fmt, clippy, tests) and the golem-db
  conformance kit on pushes to `main` and `experimental-*` branches and on
  pull requests.

## 0.1.0-alpha.1 — 2026-10-10

First tagged pre-release. It's an experimental database and node for Arkiv,
with no stability guarantees. The on-disk formats, wire formats and state
roots may change in any later release without migration, and there is no
consensus or finality.

### Engine
- An ordered, metered block engine on Merkle Patricia state, with typed
  records and attribute indexes inside each namespace.
- Queries with keyset pagination, pinned to one snapshot. Range queries work
  on every value type (numeric, bool, string, bytes).
- One profile: 32-byte cell names, 128-byte indexed values, all golem-db value
  types, and limits set at genesis. The only gas profile is `glm-v2`.
- A durable engine on redb (fsync on every commit), with a decoded-node cache
  and concurrent readers alongside the single block producer.
- State retention: `--state-retention archive|N`, archive by default.
  - Reads more than N snapshots below the head are refused with
    `HistoryPruned`: JSON-RPC `-32001`, REST `410 Gone`.
  - The floor is saved to disk and never moves back.
  - Nothing is physically deleted yet; see `docs/pruning-design.md`.

### Node
- `arkiv-proposer`: a signed single-proposer chain (producer, full and light
  followers) for the Arkiv v2 SDK entity model, with genesis bundles and
  replication.
- `arkiv-simulator`: an unsigned simulator node with its own stores.
- `arkiv-demo`: a small demo of a producer with full and light followers.
- Every binary accepts `--version`.

### golem-db conformance
- An adapter and kit for golem-db-conformance-testing, in `conformance/golem-db`.
  On golem's ported test suite, 16 tests pass and 5 fail; all 5 failures
  concern golem's internal system records.
- Benchmarks against golem-db 57c48ca on NVMe: arkiv is 1.4–2.7x faster in
  all 13 scenarios. See `docs/benchmarks/` and `docs/benchmarking.md`.

### Assets
The release includes the Linux x86_64 (glibc) binaries `arkiv-proposer`,
`arkiv-simulator` and `arkiv-demo`, with SHA-256 checksums.
