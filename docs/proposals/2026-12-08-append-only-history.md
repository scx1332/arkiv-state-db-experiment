# Proposal: append-only history and header stores

Status: proposed and built 2026-12-08 (step 1 of the write-amplification
plan). `node.redb` is not part of it: the state layout, the state root, the
block, transaction and snapshot formats, proofs and the node protocol are
unchanged. Run directories of 0.2.0-alpha.2 and earlier are not converted:
a node of this version refuses them, and an earlier version refuses a run
directory of this one ([Run directories](#run-directories-of-other-versions)).
[Measurements](#measurements) are at the end.

## Problem

`history.redb` (producer, full node) and `headers.redb` (light node) are logs:
records are appended once per block or poll, never changed, and deleted only
from the old end. They are redb databases, and every append is a durable redb
commit: two `fsync`s, the B-tree pages from the changed leaves to the root, and
redb's saved allocator state, which is proportional to the size of the file.

- A Kenobi follower wrote about 0.25 MiB per block to `history.redb` while
  the file was 0.84 GiB, in two commits per block (an observation of the
  block's certificate and the body), and the cost grows with the file
  ([write volume](../state-write-volume.md#not-solved)).
- The standing light node wrote 103 kB and made two `fsync`s per block to
  store about 765 bytes, and its file holds 863 bytes per header after a sync
  from genesis (a signed header certificate is 257 bytes).

## What the stores must do

From `history.rs`, `light.rs` and every caller (host, runtime, snapshot, RPC,
WebSocket, retention, read trace, the binary):

| Operation | Store | Today (redb) |
| --- | --- | --- |
| Append the body of block `h` with its certificate; a later candidate at `h` replaces the first (it never published) | history | object + manifest entry + `Blocks[h]` row, one commit |
| Read the body, certificate and body reference of height `h`; read a body by the reference `node.redb` holds for `h` | history | `Blocks[h]`, then the object |
| Retain the first authenticated certificate seen at `h`, also ahead of the head; return a different prior one | history | `Inclusions[h]` + manifest entry, one commit |
| Durable equivocation evidence that refuses every later open | both | `Meta` conflict key |
| Bodies below a floor deleted (`--body-retention window`), height 0 kept, the floor reported (`bodyFloor`) | history | deletes per height, a pruned marker |
| Accept up to 64 headers, record new observations, the head and the highest observed height, atomically per poll | headers | one commit with `Blocks`, `BlockIndex`, `Inclusions`, `Manifests` |
| Header of height `h`; header 0, the head and its parent checked at open | headers | `Blocks[h]` (+ index and observation consistency checks) |
| Retry a failed body append with exactly the same candidate; never treat an observed but unacknowledged append as durable | history | `retry_pending`, `retry_exact_block` |
| Write a snapshot's bodies; install them from a snapshot | history | file copy of `history.redb` |
| Replay bodies above the state head after a crash (`--state-durable-every`) | history | `read_height` from `head + 1` on |

No caller looks anything up by block hash or transaction id in these stores
(the light node's hash index was only used to check itself; block hashes and
inclusions are in `node.redb`).

## Layout

Each store is a directory in the run directory: `history/` and `headers/`.

- `00000001.seg`, `00000002.seg`, …: segments of at most 64 MiB. A segment
  starts with a 64-byte header: magic `ARKLOG1\0`, the profile
  (`signed-history` or `signed-headers`), the genesis hash, the segment number
  and a CRC32C of the header. A store of another chain or role is refused by
  the header, before any record is read.
- `NNNN.idx`: the height index, one file per 2^20 heights, a 16-byte row per
  height (segment, offset and length of the bytes that hold the height, and
  whether they are the block or only an observation). A file is sparse until
  its heights are written.
- `checkpoint`: where the index is known complete (below).
- `lock`: held with an exclusive `flock` while a node has the store open,
  as redb locks its file.

### Records

A record is a 24-byte header (payload length, CRC32C, sequence number, kind)
and the payload, padded with zeros to a multiple of 8 bytes. The CRC covers
the length, sequence, kind and payload. Sequence numbers increase by one
across segments; they replace the history's entry numbers and the light
catalog's sequence.

| Store | Kind | Payload | Index rows |
| --- | --- | --- | --- |
| history | body | height, body reference (36), body (its certificate is bytes 4 to 261 of it) | `h`: block |
| history | observation | height, certificate | `h`: observation, if `h` has no row |
| history | conflict | the two authenticated certificates | none |
| history | prune | the floor | none |
| headers | catalog | observed height, accepted certificates, new observations; the head header only when none is accepted (else the head is the last accepted header) | each accepted header: block; each observation: observation if absent |
| headers | catalog with conflict | the same, and the two conflicting certificates | as above |

The body reference is the same `keccak256` of the same frame as before, so
the references `node.redb` holds stay valid. A block's encoding starts with
its format version and its certificate, so the certificate is stored once,
inside the body (redb's history held it three times: in the body, in the
height row and as the observation). An observation at a height that has a
block row is implied by it: the certificate of the block is the first one
seen there, or the node would have frozen on the conflict. A follower
observes the certificate of every block it imports before it executes it;
the observation is kept in memory and is not written when the block of its
height follows ([Durability](#durability)), so an imported block is one
record.

### Atomicity

Every change that redb made in one commit is one record here: a body with
its height, certificate and reference; a light poll's accepted headers,
observations, head and observed height; equivocation evidence with the
catalog it ends. The index is derived from the records and never written
before the record it names is durable, so a header and its index row cannot
disagree after a crash: the row is rebuilt from the record or the record and
its row are both absent.

## Durability

- **A body is durable before the block counts as committed.** A body append
  writes the record and calls `fdatasync` on the segment before it returns;
  only then does the host commit `node.redb`. This keeps the contract of
  `--state-durable-every N`: `node.redb` is a checkpoint of executing the
  history, and every block above it is in the history
  ([signed proposer](../signed-proposer-v1.md)). One `fdatasync` per body
  append, none per redb commit page.
- **A light poll is durable before it is acknowledged**: one record and one
  `fdatasync` per poll that changes the catalog.
- **Observations are kept in memory until their block is written** (which
  makes them redundant), until the next record is written (they go first,
  without a sync of their own, and become durable with it), or until the
  end of the follower poll that made them (written and synced). On a full
  follower the block of the same poll follows its observation, so an
  imported block costs one record and one `fdatasync`. A process that dies
  before loses the observations it held, and a power cut the unsynced ones;
  either is the same as the node having stopped before it saw them:
  observations are evidence the node gathers, never something it
  acknowledged. The prune floor is written without a sync too. At most
  64 KiB of records are ever unsynced.
- **Conflict evidence** is synced before the node reports the conflict.
- **Files.** A new segment is created with its header, synced, and the
  directory synced before the first record goes into it; the previous segment
  is synced before the switch. Appends overwrite zeros: a segment is extended
  in steps of 1 MiB of written zeros ahead of the tail, so an `fdatasync`
  after an append changes no file size and needs no file-system journal
  commit, except once per MiB.

### Torn tails

Only records after the last sync can be incomplete. At open the records after
the checkpoint are read in order; the first one that is not complete (a zero
header, a length past the end, a wrong CRC, sequence or padding) ends the
log, and the segment is cut there. Records after a cut that a power cut left
whole are discarded with it: they were not synced either, since a sync
covers everything before it.

A record that fails in the middle of synced data is not a torn tail, and
cutting there would drop synced blocks. The unsynced part of a log is at most
the unsynced records (64 KiB) and one append (a body is at most 1 MiB), so a
valid record with a higher sequence number more than 2 MiB after the failed
one means synced data was damaged: the open is refused (`StorageCorrupt`)
and nothing is cut. A failure in a segment that is not the last one, or
before the checkpoint, is refused the same way.

### In-process failures

A write or sync error fences the store, as a failed redb commit did. The
body candidate stays pending; `retry` reads back what is at the tail: a
complete record of the candidate is "observed but not acknowledged" and
stays `CommitUncertain` until a restart, as before; anything else is cut and
the candidate written again. A failed observation fences the store until a
restart.

## Index and open time

The index rows of a record are written to the `.idx` files after the record
is durable, without a sync of their own. The checkpoint names the last
record whose rows are in the index files and synced; it is written (to
`checkpoint.tmp`, synced, renamed, directory synced) after the index files
are synced:

- every 4,096 records or 16 MiB of records,
- when a segment is full and the next one starts, and after a segment is
  deleted,
- when the store is closed (SIGTERM, snapshot commands).

An open reads the checkpoint and the records after it, at most 4,096 records
or 16 MiB plus the last append, re-derives their rows, syncs, and writes a
new checkpoint. It does not depend on the number of records. A lookup is one
16-byte read of the index and one read of the record; a header read is one
16-byte and one 257-byte read. The checkpoint also holds, per segment, the
highest block height in it, and the place of the latest prune and conflict
records.

The alternative, an index rebuilt at open from all segments, would read
every record header at every start: at 140,000 blocks that is fast, at tens
of millions it is a scan of the whole history, which is what this replaces.

## Pruning

`--body-retention window` keeps its meaning and its numbers: the prune floor
moves per block exactly as before (at least 64 heights and a sixteenth of the
backlog per block), a body below it is no longer served (`HistoryPruned`),
and `bodyFloor` reports it. The floor is a prune record. Space is returned per
segment: a segment whose blocks are all below the floor is deleted, after
the genesis body and any observation at or above the floor that it holds have
been appended again, and an index file whose heights are all below the floor
(other than the first one, which holds height 0) is deleted with it. Finding
what to append again reads the segment's record headers and heights only,
not its bodies. A history therefore keeps up to one segment (64 MiB) more
than the window.

## Run directories of other versions

Run directories of 0.2.0-alpha.2 and earlier are not converted (decided
2026-12-08: a chain can be started again). The contract instead:

- **This version refuses an earlier version's run directory.** If
  `history.redb` (producer, full) or `headers.redb` (light) is a database,
  the node does not start and names the file: the directory is of
  0.2.0-alpha.2 or earlier, the node must be started on an empty run
  directory or, for a full node, installed from a snapshot. It never starts
  an empty `history/` beside an old file.
- **An earlier version refuses this version's run directory.** Before the
  store is created, the node writes a short text file under the old name
  (`history.redb`, `headers.redb`; it begins with `arkiv: ` and says where
  the store is). 0.2.0-alpha.2 opens that file as a redb database, which
  fails, and exits. Without the file it would create a new, empty
  `history.redb` or `headers.redb`: checked with the released binary on a
  run directory without them, a light node then starts again from genesis
  and runs, a producer stops with `IdentityMismatch` and a full node with
  `HistoryUnavailable`, both after creating the empty file. With the file
  all three stop with `IdentityMismatch` and leave it unchanged.
- **Over the network nothing changed**: nodes of both versions follow each
  other (`scripts/upgrade-smoke.py`).

## Snapshots

The snapshot format does not change: a snapshot still holds `node.redb` and
a `history.redb` in the 0.2.0-alpha.2 schema, and `snapshot.json` lists the
same files. `snapshot create` writes that `history.redb` from the store (the
genesis body, the bodies from the body floor up in height order, the
observations above the last block, the floor) instead of copying the file.
`snapshot install` reads it, through redb's read-only open so that the
snapshot's file keeps its SHA-256, into `history.converting/` of the new run
directory, opens the result and reads every body, certificate and
observation back through its own index, compares counts and a `keccak256`
digest over all of it with what it read from the source, and only then
renames the directory to `history/`. A snapshot made by either version
installs on both. The installed run directory is one of this version.

## Metrics

`rogue_one_db_*{database="history"|"headers"}` remain, with these meanings
for a log: `db_file_apparent_bytes` and `db_file_allocated_bytes` are summed
over the store's directory; `db_operation_duration_seconds` has
`layer="store"` operations `append` (including its sync), `read` and
`checkpoint`, and `layer="backend"` operations `write`, `sync_data` and
`read`; `db_backend_write_bytes_total` counts every byte written (records,
the zeros ahead of the tail, index rows, checkpoints); `db_commits_total`
counts appended records and `db_commit_*` their failures;
`db_records_written_total` counts records, `db_objects_written_total` and
`db_objects_written_bytes_total{space="host"}` the bodies of the history;
`db_entries_removed_total` the records in deleted segments. The redb-only
families (table walk, garbage collection) are not exported for a log.

## Not changed

`node.redb`, its formats and everything in it; the block, transaction,
header and snapshot formats; the body reference; proofs; the protocol
between nodes. A follower or light client of either version accepts the
other's blocks over the network.

## Measurements

See the [write volume page](../state-write-volume.md#history-and-headers-as-logs).
