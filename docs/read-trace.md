# Read trace

The [metrics](metrics.md) say how much a node reads in total: cache hits and
misses per map, store reads, backend reads. The read trace says which request
read what. It writes one JSON line per detached read: what was asked, how it
ended, and every decoded-node cache load, store read and file read the request
made, per map. It exists to find out which parts of the state queries actually
touch, so that the store can be laid out and cached for them.

## Turning it on

```sh
arkiv-proposer full ... --read-trace /data/trace/reads.jsonl
arkiv-proposer full ... --read-trace /data/trace/reads.jsonl --read-trace-events 0
```

- `--read-trace FILE` (producer and full; a light node refuses it): append one
  line per detached read to `FILE`, creating it if missing. Off by default.
  The node opens the file before it opens its databases and does not start
  (`StorageUnavailable`) if it cannot. It logs
  `{"event":"read_trace","path":...}` at start.
- `--read-trace-events N` (0 to 262,144, default 4,096; only with
  `--read-trace`): how many object reads (`events`) and file reads (`io`) one
  line lists, in order. What does not fit is counted in `eventsDropped` and
  `ioDropped`; every total stays exact. 0 keeps the totals only.

Each line is formatted on the thread that ran the read and appended with one
`write` under a mutex, so lines never interleave and the file can be followed
with `tail -f`. A failed write never fails the read: the node logs the first
failure on stderr and counts the rest. The node keeps writing to the file it
opened, also after the file is moved or deleted; restart it to start a new
file.

## What is traced

Every detached read (see
[signed proposer](signed-proposer-v1.md#nonces-bounds-and-persistence)):
JSON-RPC `arkiv_query`, `arkiv_getEntity` and `arkiv_getEntityCount` (over
HTTP and WebSocket), and REST `POST query/eq`, `query/range` and
`state/explore`. A read is traced once it is admitted, and its line is written
when its job ends: answered, refused by the query rules or the node, past its
deadline, abandoned by its client, or panicked. A read refused at admission
(`ServerBusy`) reads nothing and writes no line.

Not traced: requests served under the node lock (`eth_*`, status, headers,
accounts, transaction admission), a light node's verified reads, block import
and block production.

## The line

A real line from a 200,000-entity node, the first `arkiv_getEntity` after a
restart (`maps` cut to one map, `events` and `io` to their first entries):

```json
{"t":1796246794470,"label":"arkiv_getEntity",
 "request":{"block":null,"key":"0x53613214352aaacda0923377d2f4652b3010683643b5a42f0310dbf7f3ccdd9f"},
 "ok":true,"error":null,"ms":0.254,"queueMs":0.010,"lockMs":0.000,"cpuMs":0.254,
 "height":0,"result":{"bytes":1648,"entities":1},"units":1101,
 "maps":{"terms":{"nodeHits":1,"nodeMisses":9,"nodeMissBytes":4409,"nodeMissUs":165,
   "valueHits":0,"valueMisses":0,"valueMissBytes":0,"valueMissUs":0,
   "rawReads":0,"rawBytes":0,"rawUs":0,"branchHits":1,"branchMisses":6,
   "extensionHits":0,"extensionMisses":2,"bucketHits":0,"bucketMisses":1}},
 "store":{"objectReads":9,"objectBytes":4409,"objectUs":88,"recordReads":2,"recordBytes":465,"recordUs":3},
 "backend":{"reads":12,"bytes":53248,"us":13,"writes":0,"writeBytes":0,"writeUs":0},
 "files":["node.redb"],
 "events":[["terms","extension","97ee015dfe4bd1ef",35,1,8],["terms","branch","e0407653b5d2e592",86,2,8]],
 "io":[[178376704,4096,0],[213479424,4096,0]],
 "eventsDropped":0,"ioDropped":0}
```

That line predates four changes: `arkiv_getEntity` now reads by key, so the
same read loads `keys` and `rows` objects and no `terms`; pinning the head
reads no record; `store` has `objectTransactions` (1 for this read); and
`sort` follows `units` (`null` for this read).

Every line has every member below; a value that does not apply is `null`.
Times are milliseconds with three decimals (`ms`, `queueMs`, `lockMs`,
`cpuMs`) or whole microseconds (members ending in `Us`, and the last element
of an event).

### The request

| Member | Meaning |
| --- | --- |
| `t` | Unix time in milliseconds when the line was written (the job's end). |
| `label` | The JSON-RPC method or REST path: `arkiv_query`, `arkiv_getEntity`, `arkiv_getEntityCount`, `query/eq`, `query/range`, `state/explore`. |
| `request` | What was asked; see below. Strings are cut to 512 characters. |
| `ok` | `true`, or how the read ended (see below). |
| `error` | The message of an SDK query refusal (`ok` = `query:…`), else `null`. |
| `ms` | Wall time of the job on its blocking thread: waiting for the node lock, planning under it, evaluating, building the response value. Parsing the request before admission and serializing the response after are not in it. |
| `queueMs` | From admission to the job's start on the blocking pool. |
| `lockMs` | Time waiting for the node lock to pin the snapshot; `null` if the job never asked for it. |
| `cpuMs` | CPU time of the job's thread over `ms` (`CLOCK_THREAD_CPUTIME_ID`). `ms` minus `cpuMs` is roughly time spent blocked: I/O, the lock, preemption. |
| `height` | The height of the snapshot the read pinned; `null` if it pinned none (refused before). |
| `result` | What the answer held, `null` if refused. `arkiv_query`: `entities` (rows on the page), `count` (when `select.count` asked for it), `cursor` (whether a next page exists), `bytes`. `arkiv_getEntity`: `entities` (0 or 1), `bytes`. `arkiv_getEntityCount`: `count`, `bytes`. REST: `bytes`. `bytes` is the JSON size of the response (for JSON-RPC, with its envelope). |
| `units` | Metered read units of the receipts the read was charged, summed: the evaluation, an affordability count probe, and the partial receipt of a read refused for its budget. `null` if no receipt was issued. |
| `sort` | How an `arkiv_query` page with `ORDER BY` was read, the last walk it started: `fetch` (fetch-and-sort), `index` (from the sort attribute's index) or `fallback` (fetch-and-sort after an index walk spent its allowance). `null` for every other read and for a sort refused before either walk. |

`request` by label:

| Label | Members |
| --- | --- |
| `arkiv_query` | `query` (text), `queryLength` (bytes of the full text), `atBlock`, `limit`, `offset`, `cursor` (`true` if one was given; the token itself is not written), `select`; options as the client sent them, `null` when absent |
| `arkiv_getEntity` | `key`, `block` |
| `arkiv_getEntityCount` | `query`, `queryLength`, `block` |
| `query/eq` | `height`, `namespace`, `attribute`, `value`, `limit`, `cursor` |
| `query/range` | `height`, `namespace`, `attribute`, `lower`, `upper` (each `{value, inclusive}` or `null`) |
| `state/explore` | `height`, `map`, `namespace`, `path`, `termPath` (nibble arrays) |

`ok` other than `true`:

| Value | Meaning |
| --- | --- |
| `query:parse`, `query:type`, `query:literal`, `query:limits`, `query:cursor`, `query:block` | An SDK query refusal (JSON-RPC codes -32001 to -32006); `error` has its message. `query:limits` covers an exhausted read budget and an `offset` above `--read-max-offset`. |
| `ReadDeadlineExceeded` | The read ran past `--read-deadline-secs`. The client was answered at the deadline; the line is written when the walk stopped at its next charge, so `queueMs` + `ms` shows what the read really cost. |
| `Abandoned` | The client went away before the deadline, and the walk was stopped. (The client never sees this code.) |
| `Panicked` | The job panicked; the client got `StorageUnavailable`. |
| Any other code | The node error the read returned, as clients see it: `HistoryPruned`, `ServerBusy` (the node lock stayed busy while pinning), `InvalidParams`, `StorageUnavailable`, and so on. |

### What it read

| Member | Meaning |
| --- | --- |
| `maps` | One object per map the read loaded from, by name: `catalog`, `host`, `records`, `keys`, `rows`, `terms`, `postings`. Maps the read never touched are absent. |
| `store` | Reads answered by the redb stores: `objectReads`, `objectBytes`, `objectUs` (trie nodes and value objects), `recordReads`, `recordBytes`, `recordUs` (manifests, block index, blocks, metadata), and `objectTransactions`, the redb read transactions the object reads began (see below). Each record read is its own redb read transaction. An absent object or record counts with 0 bytes; a failed read is not counted (its transaction is). |
| `backend` | Calls to the file below redb's page cache: `reads`, `bytes`, `us`, and `writes`, `writeBytes`, `writeUs` (a read can write: redb writes out pages a non-durable commit left in its buffer when a page-cache miss needs their room). |
| `files` | The files of `io`, by name (`node.redb`), in order of first read. The history (`history/`) is not a redb store and is not traced. |
| `events` | The first N object reads, in order: `[map, kind, id, bytes, backendReads, us]`. `kind` is `branch`, `extension` or `bucket` (a trie node), `value` (a value object: a value too large to sit in its node) or `raw` (bytes read past the cache, see below). `id` is the first 8 bytes of the object id in hex, `bytes` its encoded size, `backendReads` the file reads made while it was loaded, `us` the whole load. |
| `io` | The first N file reads, in order: `[offset, length, file]`, `file` an index into `files`. |
| `eventsDropped`, `ioDropped` | Object reads and file reads beyond N. |

Each map object:

| Member | Meaning |
| --- | --- |
| `nodeHits` | Node loads the decoded-node cache answered. |
| `nodeMisses`, `nodeMissBytes`, `nodeMissUs` | Node loads that read the store: count, encoded bytes, and wall time of the whole load (store read, hash check, decode, cache insert). |
| `valueHits`, `valueMisses`, `valueMissBytes`, `valueMissUs` | The same for value objects. |
| `rawReads`, `rawBytes`, `rawUs` | Object bytes read without the cache: proofs read the value objects they include this way. |
| `branchHits`, `branchMisses`, `extensionHits`, `extensionMisses`, `bucketHits`, `bucketMisses` | Node hits and misses by node kind. |

These add up: per line, the sum over maps of `nodeMisses`, `valueMisses` and
`rawReads` is the length of `events` plus `eventsDropped`; `backend.reads` is
the length of `io` plus `ioDropped`. `store.objectReads` counts the same
object reads (and would also count any made past the engine's loaders);
`store.recordReads` adds the records a snapshot pin reads: none for the
head or a height whose manifest the engine keeps (the 256 most recently
used), otherwise its manifest and the block index entries of it and its
parent (two at height 0). A store read with no file read was
answered by redb's page cache: an event with `backendReads` 0.

A detached read runs in a read session: its object reads share one redb
read transaction per file, begun by the first of them and ended with the
job. An object that transaction does not hold is read in a new one (which
the session keeps if it holds the object), and so is every absent object.
So `store.objectTransactions` is 0 for a read that read no object, 1 per
file it read objects from when all of them were in the snapshot it pinned,
and one more for each object read past the session's transaction: an object
committed after the transaction began (a read of a newer height, or one
whose first object read came before its pin), an absent one, or the first
read after a store failure or after a commit that removed objects (garbage
collection deletes some in most blocks of a node with a retention window, so
a read that spans blocks begins about one transaction per block). Outside a session (no detached read is outside
one) every object read is its own transaction.

## Cost

Off (no `--read-trace`): no collector is ever armed. Every hook (a cache hit
or miss, a store read or transaction, a backend read or write, the node lock wait, the
height and units notes) is one read of a thread-local flag: a `%fs`-relative
byte load and a branch, about a nanosecond. It takes no time measurement and
allocates nothing; the armed paths are out of line, and the store's read
bodies sit behind thin wrappers (the object read body itself has only the
transaction hook's flag check). Block import and production run
the same hooks with the flag off.

On: a hit adds a thread-local borrow and a few counter increments; a miss, a
store read and a file read add two clock reads and, until the cap, one list
entry (48 bytes for an event, 24 for a file read, held until the read ends);
each traced read adds two reads of the thread CPU clock, the response size
count, formatting the line and one `write`.

Measured on 2026-12-02 (12 cores, state on tmpfs), against a build of the
commit before the trace:

| Measurement | Baseline | Trace off | Trace on |
| --- | --- | --- | --- |
| `bench_readers`: block production alone, operations/s (median of 5 alternating runs) | 5,534 | 5,746 | |
| `bench_readers`: production beside 4 point readers, operations/s | 3,706 | 3,850 | |
| `bench_readers`: those 4 readers, reads/s | 138,895 | 137,052 | |
| Node of 200,000 entities: warm `arkiv_query` page of 50, client ms (median per process) | 0.52-0.53 | 0.53-0.58 | 0.55 (off in the same session: 0.52) |
| Same node: warm `arkiv_getEntity`, client ms | 0.35-0.36 | 0.35-0.38 | 0.36-0.37 (off: 0.35-0.36) |
| Same node: a count walking all 200,000 rows (213,000 object reads, 277,000 file reads), s | 3.97-4.25 | 4.01-4.13; some processes 4.33-4.55 | 4.28-4.37 (off: 4.32-4.35) |

`bench_readers` (`crates/arkiv-db-redb/examples`) drives the engine and the
redb store directly, so it measures the hooks on the import and production
path; the node rows ran the same request mix against a node started from a
streaming prefill, three to six processes per column. The two warm-request
rows and the trace-on column were measured on earlier builds of the same
hooks (before their armed paths moved out of line and the store hooks into
wrappers); the walk's trace-off column includes the final build.

The last row is not settled. In most processes the walk takes as long as on
the baseline, but in some (1 of 4 processes of the final build; up to 3 of 4
in earlier variants of the same hooks) every walk of that process is 6-10%
slower. The node's own timers put all of the extra time inside the store's
object lookup (redb's transaction, table and B-tree code); the file reads
take as long as on the baseline. With the hooks compiled out the slow mode did
not appear (4 processes), and the baseline never showed it (about 25). The
flag checks themselves add about 5 ns to each 20 us object read. The cause
was not found; code and data layout are suspected. Instruction counts were
not measured (`perf` is not available to the user on the test machine).

Size: a line without lists is 1.2 to 2 KB; each listed event adds about 45
bytes and each file read about 20. At the default cap a line is at most about
300 KB. The 46 requests of the smoke run wrote 395 KB.

## What it does not see

- **Other threads.** Only the thread that runs the read records, and the read
  does all its reading there (nothing in the query, proof or explore path
  hands work to another thread). What other threads do meanwhile is not
  attributed: block import and other reads fill and evict the same caches, so
  a hit can be another request's earlier miss and a miss can follow another
  request's eviction. The trace says what this request found, not why.
- **redb's page cache.** A store read whose pages are cached makes no backend
  read, and the trace cannot tell which pages were hits. It sees only the
  misses (`io`).
- **The kernel page cache.** A backend read is a `pread`. Whether the kernel
  served it from memory or the disk is not visible; only its time (`us`, and
  `ms` against `cpuMs`) hints at it.
- **Work outside the job.** Parsing the request before admission,
  serializing and sending the response after, and the HTTP stack.
- **Failures inside the store.** A store read that fails and a node that
  does not decode are not counted (the read then fails, and `ok` says so).

## Cache sizes

What a trace shows depends on the two caches in front of the file. Their
defaults:

- the decoded-node cache: 2 GiB of decoded nodes and at most 4,194,304
  entries (`arkiv_db::durable::Options::default`, `cache_bytes` and
  `cache_entries`), shared by all maps and all readers. It was 8 MiB and
  16,384 entries until the [read study](read-study.md); it is a cap that
  fills with use, and a full one takes two to three times its size in
  resident memory;
- redb's page cache: 8 MiB per database file
  (`arkiv_db_redb::DEFAULT_CACHE_SIZE`, `RedbConfig::cache_size`).

Two options of a `producer` or `full` node resize them for its state
database, each in MiB from 1 to 65536
([signed proposer](signed-proposer-v1.md#nonces-bounds-and-persistence)):

- `--state-node-cache-mib`: the decoded-node cache, with 512 bytes per
  entry as in the default (so 1024 allows 2,097,152 entries);
- `--state-page-cache-mib`: redb's page cache of `node.redb`.

Without a flag the environment variables `ARKIV_STATE_NODE_CACHE_MIB` and
`ARKIV_STATE_PAGE_CACHE_MIB` set them, as they did alone when they were the
read study's measurement switches. Any other value, from a flag or a
variable, refuses the start (before the options, a variable out of range
was ignored). The node logs the sizes it runs with at start
(`{"event":"state_caches",...}`).

A full node also keeps the certificates of the 256 highest heights it read in
memory (`signed::host`). Proofs and the explorer look their height's
certificate up there; a miss is a block record read (`store.recordReads`).

## Reading a trace

```sh
# Slowest reads, with what they asked.
jq -c 'select(.ms > 100) | {label, ms, cpuMs, ok, request}' reads.jsonl
# Object reads and file reads per map, over the whole file.
jq -s 'map(.maps | to_entries[]) | group_by(.key)
  | map({map: .[0].key, misses: (map(.value.nodeMisses + .value.valueMisses) | add),
         hits: (map(.value.nodeHits + .value.valueHits) | add)})' reads.jsonl
# Reads that ended other than with an answer.
jq -c 'select(.ok != true) | {label, ok, error, ms, queueMs}' reads.jsonl
```
