# Proposal: state layout 3, leaf buckets and chunked postings

Status: accepted 2026-11-29; built and measured 2026-11-30 (plan steps 1
to 5); released as 0.2.0-alpha.1 on 2026-11-30. Decided by the user on 2026-11-29: the
two changes are made together, as one new state layout; both chains (the
mirror and its follower) start again from scratch on a new version, and
compatibility with layout 2 is not needed. This reverses "no bitmap
postings for now" (2026-11-27,
[load benchmark](../golem-db-load-benchmark.md#decisions)).

- **Built:** leaf buckets in the trie crate with their proofs, postings as
  direct ids or chunked directories in the engine, the proof service and
  explorer on top of them, and `LAYOUT_VERSION = 3` with refusals of
  layout-2 stores, genesis files and proofs that name both versions.
  `docs/state-trie.md` describes the layout as it is.
- **Measured so far:** objects per block of the load benchmark's shape,
  [below](#engine-against-the-model).
- **Load benchmark** (2026-11-30): blocks take 38% to 44% less time than
  under layout 2, and wide range queries are at golem-db's level
  ([results](../golem-db-load-benchmark.md#state-layout-3)).
- **At Kenobi's size** (2026-11-30, a rehearsal build of its genesis): the
  build takes 2 h 38 min instead of 5 h 47 min, the state file is 82 GiB
  instead of 106 GiB, counts over terms are 8 to 25 times faster. **The
  write volume does not change:** a record costs about 2.5 MiB of pages in
  either layout, because at that size both write about six tree objects
  per index entry and the store spends five or six pages on each
  ([results](../state-write-volume.md#state-layout-3-at-kenobis-size)).
- **Released** as 0.2.0-alpha.1 (2026-11-30). Kenobi was rebuilt on it the
  same day from the unchanged prefill (16,767,511 rows; genesis hash
  `0x548a035e0b2dba1622a0b23fafbfe13af4ff7153d77eef14efc83abc2f5d8818`),
  and the follower was seeded from a copy of the stopped producer's files at
  block 995 and follows it. Not done yet: the daily snapshot of the
  follower.
- The text below is the proposal as accepted, corrected where building it
  showed it wrong; [Changes made while building](#changes-made-while-building)
  lists the corrections.

The numbers below come from a model of the layouts, not from engine code;
the [plan](#plan) says where they get checked. The remaining choices are
under [Open decisions](#open-decisions).

## Problem

The store's cost is per object, not per byte: 1.7 to 2.9 page writes for
each tree node a commit stores, and 6.5 with collection on at 4 GiB
([what a commit writes](../golem-db-load-benchmark.md#what-a-commit-writes)).
A block of 17 creates stores about 650 nodes of 230 bytes on average, and
83% of them are index
([measured 2026-11-29](../golem-db-load-benchmark.md#which-maps-the-objects-belong-to)):

| Map | Nodes per block | Share |
| --- | ---: | ---: |
| Terms | 310 | 48% |
| Postings | 229 | 35% |
| Key bindings | 87 | 13% |
| Rows | 24 | 4% |

Two properties of state layout 2 produce the count:

- **Every entry is a node of its own, under a 16-way tree.** An entry with
  a random key costs its leaf and three or four branches that no other
  entry of the block shares.
- **Every term has a tree of its own for its record ids.** A term that many
  records share costs five nodes per block for one appended id, and a query
  that reads the term loads a node for every 16 to 30 ids.

The second is also the reason for the AND and wide-range gap to golem-db
(`top project and status`: 67.6 ms against 1.5 ms at 170,000 records).

## Summary

State layout 3 keeps the maps, their keys and their order. It changes how a
map is cut into nodes and how a term holds its record ids.

| | Layout 2 | Layout 3 |
| --- | --- | --- |
| Bottom of every map | One leaf node per entry | One **bucket** node for a subtree whose entries weigh at most 4,096 bytes |
| Large values (rows) | Inside the leaf | An object of their own; the bucket holds the hash |
| A term's record ids | A map of its own, one entry per id | **Containers** of 16,384 ids (a sorted list or a bitmap) under a directory |
| Short postings | A map with its own root object | Inside the term's entry (up to 7 ids) |
| Range and equality proofs | Yes | Yes, with larger nodes at the end of each path |

Expected from the model, for the load-benchmark block of 17 creates:

| Records | Layout 2 objects | Layout 3 objects | Layout 2 bytes | Layout 3 bytes |
| ---: | ---: | ---: | ---: | ---: |
| 136,000 | 666 | 312 | 147 KiB | 182 KiB |
| 1,000,000 | 694 | 334 | 183 KiB | 243 KiB |

That is about half the objects for a quarter to a third more bytes. My
estimate before the model was a third of the objects; it was too
optimistic. [What is left](#what-is-left) says where the other half is.

## Leaf buckets

### Shape rule

The entries below a position of a map are all entries whose keys share the
position's nibble path. Layout 3 decides the node at a position from those
entries alone:

1. No entries: an empty slot.
2. One entry, or entries whose **weight** is at most `W` = 4,096: a bucket.
3. Otherwise: a branch at the first nibble where the keys differ, with an
   extension above it when they share more nibbles, as today.

The weight of an entry is `key length + stored value length + 2`, where the
stored value length is the value's length when it is at most `V` = 64
bytes, and 32 otherwise. It does not depend on where the entry sits, so the
weight of a set is a sum and the shape depends only on the entries. The map
root therefore still depends only on the key/value set.

I propose weight rather than a count of entries because term keys are up
to 164 bytes (548 at the ceiling): a count of 64 would give 1 KiB buckets
for `u64` terms and 10 KiB buckets for long strings.

### Nodes

| Node | Encoding | Change |
| --- | --- | --- |
| Bucket | RLP list `[hex_prefix(shared path, 2), [hex_prefix(rest_1, f_1), value_1, …, hex_prefix(rest_n, f_n), value_n]]` | New; replaces the leaf |
| Extension | `[hex_prefix(path, extension), child reference]` | None |
| Branch | 16 child references and the subtree's weight | The 17th item, always empty in layout 2, carries the weight |

- A bucket's entries are in ascending key order. The shared path is the
  longest nibble prefix its keys share below the position; `rest_i` is
  what remains of key `i`, hex-prefix encoded. A leaf is a bucket of one.
- A value of at most 64 bytes is stored in the bucket (`f_i` = 2). A larger
  one is an object of its own, the value as an RLP string, and the bucket
  stores that object's keccak256 (`f_i` = 0). Nodes are RLP lists, so the
  first byte of a stored object tells a node from a value. Rows, raw
  records and catalog leaves are larger than 64 bytes; key bindings and
  term leaves are not.
- Child references are unchanged: a node shorter than 32 bytes is inline in
  its parent, otherwise the parent holds its hash, and the object id is the
  hash.
- The weight in a branch is what lets a removal decide a merge without
  loading the siblings. It is determined by the content, like everything
  else in the node.

Decoding stays strict: a bucket over the weight with more than one entry, a
branch whose weight is at most `W`, entries out of order, a shared path
that is not the longest, and an inline value over 64 bytes are all
rejected.

### Updates

An update changes the weight of every node on its path, so the path is
rebuilt as today. Then, from the bottom:

- A bucket over `W` splits into a branch whose children are buckets (a
  child still over `W` splits again).
- A branch at or under `W` merges: its children are all buckets, they are
  loaded (at most 16) and their entries become one bucket. A merge can
  repeat one level up.

There is no hysteresis, because the shape may depend on the content only.
A subtree at the threshold therefore splits and merges as entries come and
go. A split creates up to 18 nodes (an extension, a branch and 16 buckets)
and a merge loads up to 15 siblings; with entries of unequal weight a split
can recurse and a merge can repeat one level up. `docs/state-trie.md` has
the bounds per update.

### Proofs

- A point proof is the nodes on the key's path, as today, and ends at a
  bucket: inclusion when the key is one of its entries, absence when it is
  not. For a value held by hash the value follows as one more item.
- A complete interval proof supplies every node that can hold a key of the
  interval. Buckets are supplied whole; the verifier keeps the entries in
  the interval. The pruning rule (`KeyRange::may_hold`) is unchanged.
- Proofs get larger at the end and shorter above: a bucket of up to about
  4 KiB replaces a leaf and one or two branches (about 0.5 KiB each).

## Chunked postings

### Structure

A record id is cut into a chunk number, `id >> 14`, and a low part of 14
bits. A term's record ids are stored as:

- one **container** per chunk that holds any id of the term, and
- a **directory**: an ordinary layout-3 map from the chunk number (8 bytes
  big-endian) to the container.

| Container | Used when | Bytes |
| --- | --- | --- |
| List | Fewer than 1,024 ids in the chunk | The low parts as `u16`, ascending: 2 per id |
| Bitmap | 1,024 ids or more | 2,048, one bit per low part |

The form follows from the number of ids, so a set of ids has one encoding.
The directory is a layout-3 map, so the bucket rule does the rest:

- Containers of at most 64 bytes (32 ids) sit in the directory's bucket.
- Larger containers are objects of their own.
- A sparse term is one bucket: a few bytes per id, whatever chunks the ids
  fall in.

A term entry's value starts with the entry count (`u64`), where the planner
reads it today:

- **Up to 7 ids:** `entry count ‖ id_1 ‖ … ‖ id_n`, 8 bytes per id,
  ascending. That is at most 64 bytes, so the posting is part of the term's
  bucket: no directory and no object of its own, and the term entry is the
  whole proof of the posting.
- **8 ids or more:** `entry count ‖ directory root hash` (40 bytes).

The count decides the form, so a set of ids still has one encoding.

Equal postings are still stored once, since objects are addressed by
content: the existence terms of attributes that every record has share
every container.

### Reads

- Membership: one directory lookup and a test inside the container.
- Iteration from an id: a directory seek, then the containers in order.
- The planner's cursors (`driving`, `following`, the gallop) keep their
  interface and their charges. A step inside a container is a memory
  operation where it is a node visit today.

What a term costs to read, from the node encodings (not measured):

| Term at 170,000 records | Layout 2 | Layout 3 |
| --- | ---: | ---: |
| In every record (an existence term) | About 11,000 nodes | 11 containers and the directory |
| In a quarter of the records (`status`) | About 1,500 nodes | 11 containers and the directory |

Intersecting two large terms a bitmap at a time, instead of id by id, then
becomes possible. It is a change to the planner alone and is not part of
the layout.

### Proofs

An equality proof today sends every id of the term and the verifier
rebuilds the posting root from them, which is why a term is limited to
4,096 ids. In layout 3 the proof sends the directory's nodes and the
containers, and the verifier walks them. The first version keeps the whole
posting and the limit. A proof of one page (the directory interval from
the cursor to the page's last id) then needs no limit on the term; I list
it as a follow-up.

Range proofs change the same way: the term interval as today, and for each
term in it the directory walk instead of the rebuilt map.

## What the model says

`scripts/index-layout-model.py` builds the key sets of one namespace for
records of the load benchmark's shape and counts the nodes a block of 17
creates would store, using the node encodings. It does not run the engine.

Calibration, layout 2 at 136,000 records, objects per block:

| | All | Terms | Postings | Key bindings | Rows |
| --- | ---: | ---: | ---: | ---: | ---: |
| Engine (measured) | 652 | 310 | 229 | 87 | 24 |
| Model | 666 | 330 | 234 | 79 | 24 |

The model is within 2% in total and 9% per map. Its numbers for the other
layouts have no engine to compare with yet.

Objects per block, with the bytes in brackets:

| Layout | 136,000 records | 1,000,000 records |
| --- | ---: | ---: |
| Layout 2 | 666 (147 KiB) | 694 (183 KiB) |
| Buckets alone, `W` 4,096 | 395 (190 KiB) | 458 (197 KiB) |
| Chunked postings alone, 16,384 ids | 530 (168 KiB) | 605 (171 KiB) |
| Both, `W` 2,048 | 320 (185 KiB) | 426 (179 KiB) |
| Both, `W` 4,096, short postings as an embedded directory node | 310 (188 KiB) | 335 (245 KiB) |
| **Both, `W` 4,096, short postings as up to 7 ids (adopted)** | **312 (182 KiB)** | **334 (243 KiB)** |
| Both, `W` 8,192 | 301 (197 KiB) | 324 (279 KiB) |

Layout 3 per map at 136,000 records (`W` 4,096, chunks of 16,384 ids):

| Map | Layout 2 | Layout 3 |
| --- | ---: | ---: |
| Terms | 330 (55 KiB) | 160 (55 KiB) |
| Postings | 234 (20 KiB) | 82 (41 KiB) |
| Key bindings | 79 (25 KiB) | 45 (38 KiB) |
| Rows | 24 (48 KiB) | 24 (49 KiB) |

The chunk size, with `W` 4,096, postings only:

| Ids per chunk | Bitmap | 50,000 | 110,000 | 136,000 | 170,000 | 1,000,000 |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 4,096 | 0.5 KiB | 66 (24 KiB) | 77 (50 KiB) | 71 (55 KiB) | 78 (72 KiB) | 158 (46 KiB) |
| 16,384 | 2 KiB | 65 (13 KiB) | 81 (53 KiB) | 80 (41 KiB) | 84 (48 KiB) | 76 (105 KiB) |
| 65,536 | 8 KiB | 71 (172 KiB) | 84 (172 KiB) | 79 (40 KiB) | 89 (171 KiB) | 93 (126 KiB) |

- **The two changes mostly add up.** At 136,000 records buckets remove
  about 270 objects, chunked postings about 135, both about 355.
- **`W` above 4,096 buys little.** The tree is 16-way, so the entries below
  a position grow 16 times from one level to the next, and a threshold
  between 4 KiB and about 30 KiB cuts at the same level at these sizes.
- **Chunks of 65,536 ids write the most bytes**, because a block rewrites
  one container of up to 8 KiB for every large term it touches. (At
  136,000 records the last chunk had just started, which is why that
  column looks cheap.) Chunks of 4,096 ids need a deeper directory at a
  million records. 16,384 is the middle; for a reader it means 62
  containers for a term that every one of a million records has.

What the model does not give:

- **Page writes and commit time.** If the store's cost per object stays as
  measured, half the objects is somewhat under half the page writes: from
  4.8 MiB per commit in the fill towards 2.3 to 2.7 MiB (golem-db: 1.7 MiB).
  That is arithmetic on two measurements, not a measurement.
- **Query times.** The node counts in [Reads](#reads) say the AND and
  wide-range queries should gain an order of magnitude; nothing is measured.
- **Deletes, patches and expiry.** The model has creates only.

### What is left

Of the 312 objects of a layout-3 block, about 100 are branches above the
buckets of the terms map, on the paths of values that fall at random places
(`ref`, `owner`, `expiresAt`). A 16-way branch holds 16 hashes, so a wide
tree needs several levels whatever the bottom looks like. Storing two or
three levels of branches as one object removes most of these. That is a
change to the store alone: the tree, the state root and the proofs stay as
they are, so it can follow later without another rebuild.

At Kenobi's size this matters more than at the benchmark's. With 16.8
million records a path is mostly branches, and layout 3 writes about six
objects per index entry, as layout 2 did
([measured 2026-11-30](../state-write-volume.md#what-a-block-writes-to-the-state-file)).

## Changes made while building

- **Short postings hold their ids, not a directory node.** The proposal
  put the directory's root node into the term entry when it was at most 55
  bytes (about 20 ids of one chunk, or 3 to 4 ids of different chunks).
  Up to 7 ids directly give the same object count in the model (312
  against 310 per block, 334 against 335 at a million records) and need no
  node embedded in a value, no collection edges out of term entries, and
  no proof beyond the term entry.
- **Value objects are RLP strings**, not the raw value, so a stored object
  is a node or a value by its first byte and a value a user chose can
  never be read as a node by collection.
- **A hashed value weighs 32**, and the shared path of a one-entry bucket
  is its whole remaining key (the model used 33 and an empty shared path;
  neither changes its counts by more than a few objects).
- **"At most 17 nodes" per split or merge was wrong**; see
  [Updates](#updates).
- **A second implementation checks the shape.**
  `scripts/state-layout-3-vectors.py` computes map roots and term-entry
  values from `docs/state-trie.md` in Python; the trie crate's tests pin
  the roots of 13 maps and the engine's tests the values of 17 postings,
  each for every way the code builds them.
- **`put` and `delete` in the trie crate.** A replaced or removed value
  held by hash is not read when the caller discards it (catalog entries,
  row patches and deletes, term entries, containers).
- **A chunked posting records its id count, not its chunk count.** The
  directory's map handle is opened with the id count; walkers that verify
  a whole state add up the containers' ids and compare with it.
- **Version errors name both versions** ("unsupported engine profile
  version 2: this build reads version 3"), in the state header, the store
  profile, genesis profiles, prefill bundles and proofs.
- **The default `prepare_visits` is 1,700,000** (17 per object the
  preparation may stage: a node and at most sixteen inline buckets).

### Engine against the model

`rehash::the_maps` on the built engine (2026-11-30, release build, blocks
of 17 creates of the load benchmark's record shape), objects per block:

| Records | Objects | KiB | Terms | Postings | Key bindings | Rows | Catalog |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1,000 | 172 | 131 | 81 | 54 | 14 | 22 | 2 |
| 10,000 | 252 | 173 | 120 | 79 | 29 | 23 | 2 |
| 50,000 | 291 | 135 | 152 | 69 | 46 | 23 | 2 |
| 136,000 | 309 | 183 | 156 | 80 | 47 | 24 | 2 |
| 170,000 | 308 | 197 | 154 | 83 | 46 | 24 | 2 |

The model gave 312 objects and 182 KiB at 136,000 records (terms 160,
postings 82, key bindings 45, rows 24); layout 2 measured 650.

## What changes in the code

| Area | Files | Change |
| --- | --- | --- |
| Node encoding | `arkiv-db-trie`: `node.rs`, `nibbles.rs` | Bucket node, weight in branches, values by hash, strict decoding |
| Map operations | `map.rs`, `range.rs` | Lookup, insert and remove with split and merge; iteration inside buckets |
| Staging | `stage.rs` | Value objects; nested directories |
| Proofs | `proof.rs`, `interval.rs` | Paths ending at buckets; whole buckets in intervals; both verifiers |
| Reachability | `reach.rs`, `object_references`; `durable/gc.rs`, `durable/reachability.rs` | A reference is a node or a value, and the walk must know which |
| Building from sorted input | `sorted.rs`; `durable/bulk.rs`, `streaming.rs`, `adopt.rs` | The prefill builder has to produce the same shape |
| Postings | `layout.rs` (`Posting`, `Member`), `record.rs`, `typed/planner.rs`, `host.rs` | Containers, directory, cursors |
| Proof service | `proof.rs`, `proof/range.rs` | Directory walks; proof version 3 |
| Explorer | `explore.rs` (both crates), the node's inspection endpoints | A new node kind |
| Bounds | `tests/it/rehash.rs`, `docs/state-trie.md` | The `2L + 2` nodes per update no longer holds: a split creates up to 17 |
| Version | `LAYOUT_VERSION = 3` | State format, proof version and genesis profile follow it |

Not changed: keys and their order, the query language, the block format,
transactions, the metering classes (`RootUpdate` counts entries, not
nodes), the store interface, `history.redb`, and the HTTP API apart from
proof bytes and explorer nodes.

## Compatibility

- **The state root changes** for the same content, so a layout-3 node
  cannot follow a layout-2 chain, and a layout-2 database cannot be
  converted in place: the roots in its block headers would no longer match.
- A chain moves by being rebuilt from its genesis. For Kenobi that is the
  Sourcify prefill again (about 6 hours of state building last time), a
  new genesis hash, a new snapshot, and the follower here started from it.
- Light followers, proofs and genesis bundles carry the layout version and
  refuse the other one. Whether every path refuses with a clear error is a
  plan item, not something I checked.
- The version becomes 0.2.0 (first release `0.2.0-alpha.1`), since 0.1 and
  0.2 nodes cannot share a chain.

## Plan

Each step ends with the listed check passing before the next one starts.

1. **Buckets in the trie crate.** Encoding, operations, staging, the
   sorted builder. Check: the independent reference construction in
   `tests/support` is rewritten for layout 3 and every root equals it;
   random histories, permuted orders and retained versions as today;
   split and merge at the threshold; the new per-update bounds reached by
   crafted keys.
2. **Proofs in the trie crate.** Point and interval proofs and both
   verifiers. Check: the existing mutation tests (truncated, reordered,
   extra, forged nodes) on the new shapes, plus forged buckets.
3. **Postings in the engine.** Containers, directory, cursors, index
   writes and removals, prefill import, collection. Check: the engine test
   suite, with roots against a hand-built model as in `roots.rs`; query
   results and charges unchanged; collection leaves exactly the reachable
   objects.
4. **Proof service and explorer.** Check: equality and range proof tests,
   the light follower demo, the range proof smoke test.
5. **Measure.** The diagnostic test against the model's table; the
   golem-db conformance suite; the load benchmark (fill of 10,000 blocks
   and the mixed scenario) against the 2026-11-28 results; the write-volume
   run on a layout-3 database of Kenobi's size, which needs the prefill
   built once. Check: objects per block within 10% of the model, and the
   numbers written into the benchmark documents whatever they are.
6. **Release 0.2.0-alpha.1** on your word, then the Kenobi rebuild on the
   mirror host and a new follower and snapshot here.

Steps 1 to 4 are the largest change to the engine since the trie itself;
the trie crate is about 5,000 lines and most of its files change.

## Risks

- **A shape bug is a consensus bug.** Two nodes that cut the same entries
  into different nodes compute different roots. The checks are the
  independent reference construction, history-independence tests and a
  producer with a full follower under a random workload.
- **Larger objects in the window.** Every changed bucket and container is a
  new copy for 256 blocks: a quarter to a third more bytes than today by
  the model.
- **Proof size.** A point proof ends in up to 4 KiB where it ends in a leaf
  today.
- **Threshold churn.** Entries added and removed around a bucket at the
  threshold cost a split or a merge each time. The cost is bounded (17
  nodes, 16 loads) and has to be covered by what `RootUpdate` charges.
- **The model is a model.** It is calibrated on layout 2 only, with one
  workload of creates.

## Open decisions

| Decision | My recommendation |
| --- | --- |
| Bucket weight `W` | 4,096; fixed in step 5 from the benchmark, before any chain is built |
| Ids per chunk | 16,384; same |
| Weight or entry count as the bucket rule | Weight |
| Paged equality proofs without the 4,096-id limit | After the release, since they need no layout change |
| Bitmap-at-a-time intersection in the planner | After the release, measured on its own |
| Kenobi's chain id after the rebuild | Keep 61122026, as in the rebuild of 2026-11-22 |

## Not in scope

- Storing several branch levels as one object ([what is left](#what-is-left)).
- Taking the index out of the state root.
- Dropping the key-binding map from the root.
- Settable cache sizes on the node.
