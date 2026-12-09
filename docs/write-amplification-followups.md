# Write amplification: follow-ups

Open items after 0.3.0-alpha.1 (2026-12-08), which stores state objects in
write order ([design](proposals/2026-12-08-state-store-write-order.md)) and
keeps block bodies and headers in append-only logs
([design](proposals/2026-12-08-append-only-history.md)). Nothing here is
started. The measurements behind each item are in
[state write volume](state-write-volume.md).

## 1. redb's saved allocator state

The largest remaining cost at Kenobi's size, and step 4 of the original
plan.

- **What it is.** With quick repair on, every durable commit rewrites
  redb's allocator state: one 512 KiB page per 4 GiB region of the file,
  whatever changed. At 71.4 GiB that is 18 pages, 8.75 MiB per durable
  commit (measured on the follower of Kenobi, 2026-12-09), 86% of what the
  state file wrote in that commit; the tree pages were 1.37 MiB. With a
  durable commit every 64 blocks it is 0.14 MiB per block. It grows with
  the file, not with the traffic.
- **What changed with store format 3.** A commit's objects are appended at
  the end of the tables, so the tree pages a durable commit writes fall in
  2 or 3 of the 18 regions, with deletes running too
  ([traces](state-write-volume.md#at-kenobis-size-first-trace)). In the old
  format nearly every region changed within 64 blocks, so saving only the
  changed regions gained nothing beside `--state-durable-every 64`. Now it
  may cut the 8.75 MiB to a few regions.
- **What is not known: where pages are freed.** A delete of an old object
  rewrites its leaf at a new place and frees the old page, which changes
  the allocator state of the region the old page was in. Old leaves are
  spread over the file, so a durable commit may change more regions than
  it writes pages in. A system-call trace does not show frees. The first
  step is to count the regions whose state changes per durable commit on
  the follower, with redb's own counter (the 60-line measurement patch of
  2026-11-27, see [reproducing](state-write-volume.md#reproducing)). If it
  is most regions, option 1 below gains little and option 2 is the one to
  build.
- **Options**, cheapest first:
  1. Save only the regions that changed. A prototype exists as a patch to
     redb 4.3.0
     ([`redb-changed-regions.patch`](proposals/redb-changed-regions.patch),
     [results](state-write-volume.md#3-redb-saves-only-the-regions-that-changed-prototype-not-adopted)).
     It is not usable as it is: after a crash, system pages freed from a
     region that was left alone stay allocated for good (a leak whose size
     was not measured). A finished version keeps their free records alive
     or repairs them at open, passes redb's tests and our store's crash
     suite, and is measured on the load benchmark and at Kenobi's size,
     with deletes. The workspace still locks redb 4.3.0, the version the
     patch is against.
  2. Save only the 4 KiB pieces that changed. A new layout of redb's
     allocator table; estimated at about a fifth of option 1; not built.
  3. A larger `--state-durable-every`. No code; the price is a longer
     replay after a kill.
  4. A store of segment files for the objects
     ([proposal, (c)](proposals/2026-12-08-state-store-write-order.md#c-a-node-store-that-is-not-a-b-tree)):
     the redb file shrinks to the records, and its allocator state with it.
- **The decision it needs**: options 1 and 2 mean carrying a patched redb
  or proposing the change upstream. Nothing has been sent upstream.

## 2. Deletes of old objects at Kenobi's size

- In write order an insert costs its bytes, but a delete of an old object
  rewrites the leaf it sits in. The proposal estimated that at Kenobi's
  traffic most deaths are of old objects, so deletes would be the larger
  part of the tree pages there (0.65 to 0.8 MiB per record, against 2.5 in
  the old format).
- **Measured** on the follower of Kenobi, 2026-12-09
  ([traces](state-write-volume.md#at-kenobis-size-first-trace)): 2.1 KiB of
  tree pages per object written before deletes ran, 5.0 KiB with deletes
  (150 blocks, 1,137 objects written, 1,617 deleted). So deletes are the
  larger part, as estimated, and the whole is about a quarter of the old
  format's 20 to 22 KiB per object.
- **What it means**: the tree pages are 0.037 MiB per block, a fifth of
  the saved allocator state (item 1). Deferred deletion (a dead object is
  deleted only once enough of its leaf is dead; simulated at 40% fewer
  leaf pages for 0.7% of the table held dead) or the segment store
  ([proposal](proposals/2026-12-08-state-store-write-order.md#what-to-build-and-in-which-order))
  would lower them further, but at Kenobi's traffic they are no longer
  the first thing to fix.
- Not measured: a window longer than five minutes, and a producer (the
  figures are a full node's; both execute the same blocks).

## 3. The main chain's prefill under imitated traffic

`scripts/write-order/main-chain-prefill.sh` builds the 16.8-million-record
prefill with format 3 and runs a producer under the imitated traffic of
2026-11-30, for a figure per record that compares with the 2.5 MiB of that
day. Ready, not run: several hours and about 160 GB of disk. The follower's
traces (items 1 and 2) answer most of what it would, on Kenobi's real
traffic; it remains the only way to get the build time and a like-for-like
figure per record.

## 4. Smaller items found on the way

- **An interrupted copy of a staged genesis leaves garbage.** Restarting
  it appends a whole new copy; the first attempt's objects stay in the
  file, referenced by nothing. Before format 3 the copy was idempotent.
  Remedy today: delete the state directory and start again. A fix would
  detect a file without a head that already holds objects and start it
  over.
- **Refusing an older `node.redb` touches it.** The new binary opens the
  file with redb to read its format, and redb rewrites the file header on
  close. The data is intact; the upgrade smoke allows for it.
- **`state gc-verify` walks every retained state**, so it is for small
  stores. `snapshot install --verify-state` checks the collector's counters
  against the tables, not the dead lists against the retained states.
- **Not run for format 3**: the `#[ignore]`d heavy crash tests of the redb
  store, and the examples `redb_experiment` and
  `engine_storage_experiment` (they compile).
- **A node polls its peer every 50 ms and logs every failed poll.** While
  Kenobi was down for three minutes on 2026-12-09 the follower and the
  light node each logged about 2,200 lines of `StorageUnavailable`, the
  peer's answer. The same polling costs a light node about 2.5 GB of
  traffic a day at the head. To do: poll at the block period, back off
  while the peer is down, and log the first failure and the recovery.
- **What no sharing costs at Kenobi's size** was estimated at 20 to 40 KiB
  more per contract record and not measured. The state file as a whole did
  not grow: 76.7 GB on the follower, against 89.6 GB in the old format.
