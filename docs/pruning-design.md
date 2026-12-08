# State history pruning

This document describes how the durable engine and the nodes bound the state
history they serve and store. Phases 0 (reachability report), 1 (retention
floor and API semantics) and 2 (physical deletion of trie objects) are
implemented. Phase 2 was first built with reference counts
([the 256-block pruning proposal](proposals/2026-11-20-index-pruning.md));
since store format 3 it collects by dead lists
([write order proposal](proposals/2026-12-08-state-store-write-order.md)),
described [below](#physical-deletion-phase-2-dead-lists).

## Goals

- Defaults (changed 2026-11-20): `arkiv-proposer producer|full` keeps a
  window of 256 for new state and for state that already prunes; a state
  file that has always been an archive stays one unless the operator passes
  `--state-retention` or copies it (`state copy-retained`). The engine and the simulator default to
  archive.
- Make retention a runtime choice of one node, so it can be tried without a
  new genesis. The policy type is shaped so it can move into genesis later
  (a minimum window shared by every node, golem-db's `#minRetention`).
- Strict, deterministic answers: with a window `W`, every read of state below
  `head - W` is refused with one explicit error, decided before any storage
  access, whether or not the data is still on disk. A read is never answered
  from the head, never empty, never `StorageCorrupt`.
- Bound disk use by retained state rather than by total history (phase 2).
- Keep everything that is small or needed to serve and replicate the chain:
  headers, certificates, block bodies, manifests, the block index and
  inclusion records. Only trie state is pruned.

## Comparison with golem-db

| | golem-db (`feature/golem-db-api` 57c48ca) | golem-db GC branch (`fix/trie-garbage-collection`) | golem-db spec | Arkiv (this design) |
| --- | --- | --- | --- | --- |
| History served | head only: `Commit(n)` succeeds iff `n` is the head, else `CommitUnavailable` | head only | every commit in `[head - #minRetention, head]`, identical on every node; beyond it `Pruned` on every node | `[floor, head]`, `floor = max(previous floor, head - W)`; archive serves all |
| Retention setting | none | none | `#minRetention`, genesis parameter (value open) | runtime `Retention { Archive, Window(W) }`; genesis later |
| Superseded trie nodes | never deleted (garbage: leaves are virtual, so old roots cannot be read) | persistent refcounts in the commit transaction (`NodeRefs`); a zero count deletes the node at once | GC of orphans at the window boundary | phase 2: objects stored once per reference under write-order locators; each commit lists what left the head (a dead list), deleted once the horizon passes its height |
| Readers of old state | MDBX read transactions only | same | — | pinned `Snapshot` handles |

With `Window(0)` Arkiv serves only the head, which is golem-db's behaviour; the
golem-db conformance kit runs in that mode with `ARKIV_STATE_RETENTION=0`.

## Retention floor (phase 1)

### Engine

`durable::Options::retention` is `Retention::Archive` (default) or
`Retention::Window(w)`. The engine keeps a **state floor**:

- At every commit the new floor is `max(old floor, sequence - w)` (saturating
  at zero; always zero under archive). With `Window(0)` the floor is the head.
- `DurableEngine::snapshot(id)` registers a pin on `id`, then checks the floor,
  then takes the manifest: the head's from memory, a lower height's from a
  cache of the 256 most recently used (validated when read; emptied by a
  recovery, dropped below the floor) or from the store. `id < floor` is refused with
  `EngineError::HistoryPruned { requested, floor }` (displayed as
  `history pruned: requested N, floor F`) before any manifest, trie object or
  decoded-cache access; the pin is released with the error. `id > head` stays
  `UnknownSnapshot`. `check_retained(id)` is the same check without opening.
- `state_floor()`, `retention_status()` and `DurableStats::retention` expose
  the policy, the live floor, the durable floor, the lowest pinned sequence
  and the number of open handles.

**Durability.** A commit whose floor is above zero writes the insert-only
metadata record `engine/state-floor/<sequence as 16 hex digits>` (8-byte
big-endian floor) in the same atomic batch as its manifest. Opening reads the
record of the durable head. Archive commits write nothing, so an archive file
is unchanged by this feature.

**Monotonicity across restarts.**

- Opening with a smaller window raises the floor at once for reads. The raised
  floor becomes durable with the next commit.
- Opening with a larger window keeps the durable floor: history once declared
  pruned stays pruned (since phase 2 its objects are deleted). The history
  then grows block by block until it is as deep as the new window.
  Restarting before the next commit returns to the durable floor (never
  lower).
- Opening a file whose durable floor is above zero with `Archive` is refused
  (`Incompatible`: "state history below snapshot F is declared pruned; archive
  retention cannot be restored, configure a window"), and so is a file that
  ever collected (`engine/collects-from`, below), even with its floor still
  zero: what left the head of its commits is deleted or listed to be.

**Pins.** Every `Snapshot` handle issued by the durable engine (the head, a
historical snapshot, a prepared publication) registers its sequence until its
last clone, including branches built on it, is dropped. Pins do not hold the
logical floor back, so answers depend only on head and window. A handle opened
before the floor passed it keeps reading until dropped (deletion is bounded
by the lowest pin). Cursors, filters and
subscriptions are not leases: they re-open their snapshot for every page or
step and are refused once it is below the floor.

**Golem-db adapter.** `ArkivOptions::retention` (harness and ported tests:
`ARKIV_STATE_RETENTION=archive|<N>`). `ReadTarget::Commit(n)` below the floor
returns `CommitUnavailable { requested, head }`, checked before any read; the
in-memory backend applies the same floor to its reads. `table_log` reports
`snapshots` as the retained count, head to floor.

### What is retained

| Data | Retained | Why |
| --- | --- | --- |
| Trie objects of snapshots `>= floor` | yes | served state |
| Trie objects only reachable below the floor | yes in phase 1; deleted in phase 2 | |
| Manifests, block index | all | about 500 B per height; `read_open` reads manifest 0, `read_manifest` checks the parent's index entry, inclusion lookups read the manifest at the inclusion height (producer hot path) |
| Headers, certificates, feed records (`Blocks`) | all | light bootstrap from genesis, `genesis` endpoint, replication |
| Transaction bodies (`history/`, simulator `Blocks`) | all | replication and re-execution of followers, transaction lookup, hash index rebuild |
| Inclusion records | all | duplicate and replay detection |

### Node consumers and errors

**Configuration.** `--state-retention archive|<N>` on
`arkiv-proposer producer|full` (default 256, or archive for a state file that
has always been one) and `arkiv-simulator producer|full|inspect` (default
`archive`).
Light roles have no state and reject the flag, as does a malformed value.

**Two floors.**

- `stateFloor = F`: state at height `h` is served iff `F <= h <= head`.
- `receiptFloor`: logs, receipts and `logsBloom` of block `h > 0` are derived
  from body `h` plus state `h - 1` (entity nonces and previous owners), so
  they are served iff `h >= F + 1`. `receiptFloor` is `F + 1` when `F > 0`,
  else `0`. Block 0 has no logs and is always served. A receipt refusal
  reports the requested block height and the receipt floor.

Every consumer checks the floor before opening a snapshot (host helpers
`require_state`, `require_receipts`, `state`); an engine refusal is also
recorded as a backstop.

| Consumer | Rule |
| --- | --- |
| `eth_getBalance`, `eth_getTransactionCount`, `eth_call` `entityNonce(address)` at a height, `arkiv_getEntityCount` | state floor |
| `arkiv_query` with `atBlock` | state floor, checked on every page before the cursor lookup (a cursor is not a lease) |
| `eth_getLogs` | receipt floor, the whole range up front |
| `eth_getTransactionReceipt`, `eth_getBlockByNumber`, `eth_getBlockByHash`, `eth_getFilterLogs`, `eth_getFilterChanges` | receipt floor |
| WebSocket `logs`/`newHeads` replay | if the next height is refused, one `eth_subscription` notification carries `params.error` (code -32006) and the subscription is dropped |
| Signed REST `accounts/{a}[?height]`, `accounts/{a}/proof`, `query/eq`, `query/range`, `state/explore` | state floor |
| Simulator REST `query/eq` | state floor |
| Light verified, inspect and account endpoints | relay the full peer's refusal as `HistoryPruned` |
| Record floor (a node with a window, see [record expiry](proposals/2026-11-20-index-pruning.md)) | feed, request status, block filters; `eth_getTransactionByHash`, `eth_getBlockByHash` and `eth_getTransactionReceipt` answer `null` below it (the hash index holds the window); `eth_feeHistory` starts at it |
| Every height while bodies are kept (`bodyRetention: all`) | `eth_getTransactionByBlockNumberAndIndex` and `eth_getBlockTransactionCountByNumber` (from the kept body below the record floor), headers, genesis, replication |
| Every height | `eth_getCode` |

**Errors.**

- JSON-RPC: code `-32006` (the SDK query table's `block` kind), message `history pruned: requested N, floor F`
  (decimal), `data: {"requested": "0x..", "floor": "0x.."}`.
- REST (signed and simulator): HTTP `410 Gone`,
  `{"error":"HistoryPruned","requestedHeight":"N","stateFloor":"F"}`. A light
  node relaying a peer's refusal answers `410 {"error":"HistoryPruned"}`.
- Engine: `EngineError::HistoryPruned`; golem-db adapter: `CommitUnavailable`.

**Status.** `GET /signed/v1/status` and the simulator status keep
`bodyRetention` (`all` on full nodes, `headers-only` on light nodes) and add
`stateRetention` (`archive` or `window`), `stateRetentionWindow` (`"N"` or
`null`), `stateFloor` and `receiptFloor` (decimal strings), and `stateGc`
(`on` for a window, `off` for an archive). All five are `null` on light
nodes, whose reads inherit the peer's retention.

## Reachability report (phase 0)

`durable::reachability::reachability(store, &[n...])` walks the head and then
older snapshots through their typed maps (catalog, then per namespace records,
keys, rows, terms and each chunked posting's directory; host), visiting subtrees shared
between snapshots once (the visited set is keyed by space and locator: a
locator names one immutable subtree). For each requested `n` it reports per
space the distinct objects and bytes reachable from the union of the `n`
newest snapshots. Levels are clamped
to the state floor recorded with the head. `DurableEngine::reachability`
does the same on an open engine, clamped to the live floor, and pins the
oldest walked snapshot for the duration of the walk. The underlying trie walk
is `MerkleMap::walk_stored`. Store totals come from the backend; the CLI
uses `RedbStore::layout`.

```sh
# On a copy of an engine, simulator or signed-node file:
cargo run --release --offline -p arkiv-db-redb --example reachability_report -- \
    node.redb --recent 1,16,128,1024
# On a generated churn workload:
cargo run --release --offline -p arkiv-db-redb --example reachability_report -- \
    --demo 2000 --recent 1,16,128,1024,100000
```

Measured on the demo workload (2,000 publications after a base block; each
rewrites 1 of 64 raw keys, creates one typed row, deletes the row from 32
blocks earlier, rewrites one host key; head 2001, archive; walk 0.7 s):

| space | stored objects | stored bytes | head only | last 16 | last 128 | last 1024 | all |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| catalog | 8,004 | 1,382,691 | 4 | 64 | 512 | 4,096 | 8,004 |
| host | 4,002 | 388,165 | 3 | 33 | 257 | 2,049 | 4,002 |
| namespace 1 (raw keys) | 8,059 | 1,727,967 | 85 | 145 | 593 | 4,177 | 8,059 |
| namespace 2 (typed rows) | 37,509 | 6,228,554 | 107 | 422 | 2,648 | 19,626 | 37,509 |
| **all objects** | **57,574** | **9,727,377** | **199 (0.3 %)** | **664 (1.2 %)** | **4,010 (7.0 %)** | **29,948 (52.0 %)** | **57,574 (100 %)** |
| reachable bytes (value + 32-byte key) | | | 27,240 | 103,681 | 665,809 | 5,050,313 | 9,727,377 |

(Measured with store format 2, objects keyed by hash and shared. In format
3 the key is the 8-byte locator and equal objects in several places are
stored apart, so the counts are somewhat higher.) The archive union equals
the stored totals exactly (objects and key+value bytes), which
cross-checks the walker. A 128-snapshot window would keep 7 % of the
objects; about 28 objects per block are history.

## Physical deletion (phase 2: dead lists)

Store format 3 (2026-12-08; before it, format 2 counted references, see
[the pruning proposal](proposals/2026-11-20-index-pruning.md#implementation-2026-11-20)).

**Objects.** Every stored trie object (node or value object) is stored under
a *locator*: a `u64` from one counter per store, handed out in the order a
commit writes its objects (children before parents). A parent's stored form
is its canonical encoding followed by the locators of everything it
references by hash ([state trie](state-trie.md#stored-form)). Nothing is
shared: every reference in a state has its own stored copy, so **every
stored object has exactly one parent in any one state**, and a locator
names one immutable subtree. Equal bytes created again later are a new
object under a new locator; there is no resurrection.

**What a commit kills.** With one parent per object, the objects that leave
the head in a commit are exactly the stored objects of the old head that no
object or root of the new head references. The engine finds them in its
*release walk* while it prepares the commit (`durable/release.rs`): it
starts at the old head's roots; an object the new state keeps (the staging
walk reports every stored reference a new object or root makes) is live
and the walk stops there; any other object is dead and goes on the
commit's **dead list**, and the walk continues into what it references
(child nodes, value objects, and the nested roots its values name: a
catalog value's four namespace maps, a chunked posting's directory). Which
values name nested roots is decided by the map's value type, never guessed
from bytes. The walk visits the paths the commit replaced, which the
commit's own updates loaded moments before (cache hits), and the subtrees
it dropped. A namespace map that the new state leaves empty was dropped
whole and cannot be kept: its root goes on the store's **release list**
instead, and later commits walk such subtrees within
`Options::gc_release_budget` objects, listing what they reach on their own
dead lists (which only delays deletion). The walk compares two states, not
the operations between them, so rollbacks and checkpoints inside a branch
do not matter.

**Deletion.** The dead list is written in the commit's own transaction,
keyed by the new head's height `h`: its objects are part of every snapshot
below `h` and of none at or above it. A commit deletes, objects and lists,
the dead lists of heights at or below the **horizon** `D = min(durable
floor, lowest pinned sequence)`, whole lists in height order, at least
`Options::gc_delete_budget` objects plus twice its own dead when that many
are deletable (so deletion keeps up with any steady load). `D` uses the
floor that is already durable, not the one the same batch records, and the
lowest pin, so no retained or pinned reader can reach a deleted object;
that is why `snapshot()` pins before it checks the floor.
`Options::gc_count_only` writes the dead lists and deletes nothing (its
horizon is zero), for measurements.

**The invariant and its checks.** The release walk can lose data only if a
stored object is referenced from two places: it would be listed dead when
one parent leaves while the other still holds it. So:

- the staging walk refuses a commit that keeps one stored object twice
  (`DurableError` naming the map and locator), so no state with a doubly
  referenced object is ever committed;
- `Options::verify_collection` runs `durable::collect::verify` after every
  commit (every collecting engine test sets it): no retained state reaches
  an object twice, every object a retained state reaches is stored and
  sound, every listed object is stored, listed once and reached by no
  retained state at or above its list's height, and the store holds exactly
  the retained states' objects plus the listed and released ones, with
  counters that agree.

**Storage in `node.redb`.** Object tables keyed by `u64` locator; the
counter (`store/next_locator`) and the collector's counters
(`store/collector`: stored objects and bytes, dead objects and lists,
release entries, born, died, deleted, absent deletes, over-budget commits)
in `meta`; the `dead` table (height → `(space, locator)` pairs grouped by
space) and the `release` table (sequence → 50-byte entry: space, map kind,
locator, id). The engine records the root locators of every height
(`engine/state-roots/<height as 16 hex digits>`) with its manifest, and
the height from which it collects (`engine/collects-from`). All of it is
written in the commit's one redb transaction; a commit lost in a crash
takes its objects, counter, lists and deletions with it.

**Which files collect.** An engine with a window collects; an archive
lists and deletes nothing (it writes no dead lists: no one would consume
them, and the copy below does not need them). A state created with a
window collects from genesis (`engine/collects-from` = 0). An archive file
opened with a window collects from its first such commit on (the marker is
that height): what died before it is never listed and stays until `state
copy-retained` drops it. A file that collected never opens as an archive
again. There is nothing to seed: the old `state gc-enable` scan is gone.

**Shrinking.** Deletion lets redb reuse freed pages but does not shrink the
file. `arkiv-proposer state copy-retained --run-dir DIR --state-retention N`
(node stopped) copies every record and only the objects the states from
the new floor to the head reach into a new file (each once, under its own
locator, so references stay valid) and swaps it in, keeping the old one as
`node.redb.previous`. The copy lists what the head does not reach dead at
the head's height and collects from then on. It also turns an archive into
a window file. Its walk reads each retained state through its typed maps
and skips a subtree whose locator it has copied.

**Tooling** (node stopped): `state gc-status` (counters, agreement with the
tables), `state gc-verify` (`collect::verify`: reads the whole store and
walks every retained state, small stores only), `state table-stats`.

**Costs.** Per commit, the release walk visits the replaced paths (mostly
cache hits) and the dropped subtrees; the store writes one dead-list record
and deletes at most the floor's worth of objects. No count is read or
written per object. Equal subtrees in several places of one state are
stored apart: 6% to 19% more object bytes per commit on the load benchmark
([proposal](proposals/2026-12-08-state-store-write-order.md#results)).

## Node roles

- **Archive** (`--state-retention archive`; the default of the engine and
  the simulator): every snapshot, body and header; serves any height and
  replication from genesis.
- **Pruned full or producer** (the default of `arkiv-proposer`, with a
  window of 256): `--state-retention <W>`. Serves state reads at
  `[floor, head]`, receipts and logs at `[floor + 1, head]`, and, while
  bodies are kept, headers and transactions by block at every height. Producers and full followers need only the head to
  execute, so a window does not affect block production or replay. The window
  should cover the longest expected query pagination, light-proof horizon,
  `eth_getLogs`/subscription replay and follower lag.
- **Light**: headers only, unaffected. Its verified reads need a full node
  whose floor is at or below the requested height.

## Phases

0. Reachability report (done).
1. Retention floor, pins, explicit errors and status advertisement (done; no
   data deleted).
2. Physical deletion of trie objects block by block (done, see above: by
   reference counts until store format 3, by dead lists since).
3. Later: file shrink (done: `state copy-retained`); separate body and
   receipt retention with their own floors (advance the floor durably in
   `node.redb` first, then sweep `history.redb`; rebuild the hash index from
   the body floor); snapshot export and bootstrap so new nodes need no
   archive peer (done for a stopped node's files: [snapshots](snapshots.md);
   the online export is proposed in
   [snapshot sync](proposals/2026-11-24-snapshot-sync.md)); moving the
   minimum window into genesis.
