//! Nodes rehashed per block against the `RootUpdate` bound.
//!
//! Model 3 prepays root maintenance with one `RootUpdate` per logical map
//! entry write. The cost that prepayment covers is the trie nodes a block
//! builds and must hash: an entry write in a map with `L`-byte keys, whose
//! largest entry weight less one is `ℓ` times its smallest (rounded down),
//! creates at most `2L + 16 + ℓ` nodes, and one value object when its value
//! is held by hash (`docs/state-trie.md`, state layout 3): catalog 33, rows
//! 37, posting directories 39, raw records 114, host 83, key bindings 85,
//! terms 354.
//!
//! Measurement: every block runs on an engine reopened from the previous
//! block's committed objects (`Engine::from_state` over an in-memory object
//! store), so the new nodes of the sealed candidate are exactly the nodes
//! the block built that its state still reaches. Two counts per map:
//! - hashed nodes (`SealedCandidate::hashed_nodes`): the new nodes that
//!   carry a hash (every new map root and every new node of 32 bytes or
//!   more; smaller nodes are inline, encoded inside their parent), counted
//!   wherever the state reaches them. Computing the state root hashes each
//!   of them once; on top of them a block computes one state-header digest.
//! - staged objects (`SealedCandidate::staged_objects`): the same nodes,
//!   each `(space, map, id)` once, which is what a commit writes. Identical
//!   nodes built by different writes of a block (equal containers of two
//!   postings, say) are hashed once each but staged once, so
//!   staged objects never exceed hashed nodes.
//!
//! What this file establishes:
//! - For every block of a seeded mixed workload (raw writes, typed
//!   creates, patches and deletes, transfers, namespace creation, host
//!   writes), each map's staged objects are at most its hashed nodes, and
//!   those at most the number of that map's entry writes times its bound,
//!   where the entry writes are read off each operation's `RootUpdate`
//!   charge (checked against the ledger), plus the uncharged host writes.
//! - Adversarial deep paths, with counts derived by hand from the crafted
//!   key sets (derivations at each fixture). A branch exists only where the
//!   entries below weigh more than 4,096 bytes, so a deep path needs a
//!   heavy cluster at its bottom and one sibling at every nibble above:
//!   159 crafted record keys give the key map a 66-node path, the longest
//!   one of 33-byte keys can have (two nibbles short of `2L + 1`: no 16
//!   keys outweigh a bucket); creating one more key at its bottom rehashes
//!   exactly 65 key-map nodes, deleting it again 65 and restores the
//!   earlier root, and deleting a cluster key so that the deepest branch
//!   merges into a bucket 65. 254 terms give the term map a 174-node path;
//!   adding a record to its spine term rehashes exactly 175 term nodes and
//!   2 directory objects.
//!
//! The measured numbers are printed with `--nocapture` and reported in
//! `docs/state-trie.md`. What this file does not establish: time, memory or
//! storage I/O of hashing or committing.

use std::{collections::BTreeMap, sync::Arc};

use arkiv_db_storage::versioned::VersionedStore;

use crate::trie_support::Rng;
use arkiv_db::{
    Budget, Cell, CellName, Engine, Limits, MapKind, OperationClass, OwnerId, PriceSchedule,
    Receipt, SealedCandidate, Value, WriteOp,
};

use crate::support::{
    object_store::{ObjectStore, reopen, stage},
    vocab::{
        ALICE, BOB, attr, begin, charged, create_namespace, create_record, delete, delete_record,
        field, name, ns, patch_record, put, transfer,
    },
};

/// Objects one entry write can create in each map: `2L + 16 + ℓ` nodes,
/// and one value object where values can be held by hash (over 64 bytes).
/// An entry weighs its key, its value (32 bytes when held by hash) and 2;
/// `ℓ` is the largest weight less one divided by the smallest, rounded
/// down.
fn bound(map: MapKind) -> u64 {
    // (L, smallest weight, largest weight, values held by hash)
    let (key_len, lightest, heaviest, by_hash): (u64, u64, u64, bool) = match map {
        // Namespace leaves are over 200 bytes: always by hash, 8 + 32 + 2.
        MapKind::Catalog => (8, 42, 42, true),
        // Rows: at least a key length, a one-byte key and a cell count (6
        // bytes); at most 64 inline.
        MapKind::Rows => (8, 8 + 6 + 2, 8 + 64 + 2, true),
        // Directories: containers of 2 bytes to 2,048 (64 inline).
        MapKind::Postings => (8, 8 + 2 + 2, 8 + 64 + 2, true),
        // Escaped raw keys of 1 to 41 bytes (two bytes per key byte and a
        // terminator); blobs of a 4-byte length and up to 60 bytes inline.
        MapKind::Records => (41, 1 + 4 + 2, 41 + 64 + 2, true),
        MapKind::Host => (32, 32 + 4 + 2, 32 + 64 + 2, true),
        // `len ‖ bytes` of 2 to 33 bytes, and an 8-byte id.
        MapKind::Keys => (33, 2 + 8 + 2, 33 + 8 + 2, false),
        // A name and its terminator, tag, presence, a default-limit `Str`
        // and its terminator: 33 + 2 + 129 (the shortest key is 4 bytes);
        // postings of 16 to 64 bytes, always inline.
        MapKind::Terms => {
            let longest = (CellName::MAX_LEN + 3 + Limits::DEFAULT_INDEXED_LEN + 1) as u64;
            (longest, 4 + 16 + 2, longest + 64 + 2, false)
        }
    };
    let spread = (heaviest - 1) / lightest;
    2 * key_len + 16 + spread + u64::from(by_hash)
}

#[test]
fn the_bounds_are_those_of_the_layout_table() {
    // `docs/state-trie.md`, "Nodes an update creates", and the value object.
    for (map, nodes) in [
        (MapKind::Catalog, 33),
        (MapKind::Rows, 37),
        (MapKind::Postings, 39),
        (MapKind::Records, 114),
        (MapKind::Host, 83),
        (MapKind::Keys, 85),
        (MapKind::Terms, 354),
    ] {
        assert_eq!(bound(map), nodes, "{map:?}");
    }
}

/// One step of a block.
#[derive(Clone, Debug)]
enum BlockStep {
    Write(OwnerId, WriteOp),
    HostPut([u8; 32], Vec<u8>),
    HostRemove([u8; 32]),
}

/// What a block hashed and staged and what its entry writes allow, per
/// map.
#[derive(Debug, Default)]
struct Measurement {
    hashed: BTreeMap<MapKind, u64>,
    staged: BTreeMap<MapKind, u64>,
    writes: BTreeMap<MapKind, u64>,
}

impl Measurement {
    fn hashed(&self, map: MapKind) -> u64 {
        self.hashed.get(&map).copied().unwrap_or(0)
    }

    fn staged(&self, map: MapKind) -> u64 {
        self.staged.get(&map).copied().unwrap_or(0)
    }

    fn allowed(&self, map: MapKind) -> u64 {
        self.writes.get(&map).copied().unwrap_or(0) * bound(map)
    }

    fn total_hashed(&self) -> u64 {
        self.hashed.values().sum()
    }

    fn total_staged(&self) -> u64 {
        self.staged.values().sum()
    }

    fn total_allowed(&self) -> u64 {
        self.writes
            .iter()
            .map(|(map, count)| count * bound(*map))
            .sum()
    }
}

struct Chain {
    store: Arc<ObjectStore>,
    engine: Engine,
}

impl Chain {
    fn new() -> Self {
        let genesis = Engine::new(PriceSchedule::FIXTURE).head_snapshot();
        let (store, engine) = reopen(&genesis.state_header(), Default::default());
        Self { store, engine }
    }

    /// Runs `steps` as one block, measures it, commits its objects and
    /// reopens the engine on the new state.
    fn block(&mut self, steps: &[BlockStep]) -> Measurement {
        let mut branch = begin(&self.engine, None);
        let mut measurement = Measurement::default();
        for step in steps {
            match step {
                BlockStep::Write(actor, op) => {
                    let executed = branch
                        .execute(*actor, op.clone(), Budget::unlimited().traced())
                        .unwrap_or_else(|rejected| panic!("{op:?}: {rejected}"));
                    count_writes(op, &executed.receipt, &mut measurement);
                }
                BlockStep::HostPut(key, value) => {
                    branch.try_host_put(*key, value).unwrap().unwrap();
                    *measurement.writes.entry(MapKind::Host).or_default() += 1;
                }
                BlockStep::HostRemove(key) => {
                    branch.try_host_remove(key).unwrap();
                    *measurement.writes.entry(MapKind::Host).or_default() += 1;
                }
            }
        }
        let sealed = branch.seal();
        measurement.hashed = sealed.hashed_nodes();
        for object in sealed.staged_objects() {
            *measurement.staged.entry(object.map).or_default() += 1;
        }
        self.commit(&sealed);
        measurement
    }

    fn commit(&mut self, sealed: &SealedCandidate) {
        let staged = sealed.staged_state(self.store.next_locator().unwrap());
        stage(&self.store, &staged);
        let header = sealed.state_header();
        self.engine =
            Engine::from_state(&header, staged.roots, Limits::DEFAULT, self.store.clone()).unwrap();
        assert_eq!(
            self.engine.head_snapshot().state_root(),
            sealed.state_root()
        );
    }
}

/// The entry writes an applied operation made, per map, from the charge
/// table: every write rewrites its namespace's catalog leaf; a raw write one
/// raw entry; a record creation or deletion a key binding and a row; a
/// patch a row; every index insert or removal a posting entry and a term
/// leaf. Their number must be the operation's `RootUpdate` count.
fn count_writes(op: &WriteOp, receipt: &Receipt, measurement: &mut Measurement) {
    let ledger = receipt.ledger.as_ref().expect("traced");
    let index =
        charged(ledger, OperationClass::IndexInsert) + charged(ledger, OperationClass::IndexRemove);
    let writes: Vec<(MapKind, u64)> = match op {
        WriteOp::CreateNamespace { .. } | WriteOp::TransferNamespace { .. } => {
            vec![(MapKind::Catalog, 1)]
        }
        WriteOp::Put { .. } | WriteOp::Delete { .. } => {
            vec![(MapKind::Catalog, 1), (MapKind::Records, 1)]
        }
        WriteOp::CreateRecord { .. } | WriteOp::DeleteRecord { .. } => vec![
            (MapKind::Catalog, 1),
            (MapKind::Keys, 1),
            (MapKind::Rows, 1),
            (MapKind::Postings, index),
            (MapKind::Terms, index),
        ],
        WriteOp::PatchRecord { .. } => vec![
            (MapKind::Catalog, 1),
            (MapKind::Rows, 1),
            (MapKind::Postings, index),
            (MapKind::Terms, index),
        ],
    };
    let entry_writes: u64 = writes.iter().map(|(_, count)| count).sum();
    assert_eq!(
        entry_writes,
        charged(ledger, OperationClass::RootUpdate),
        "{op:?}: RootUpdate counts the entry writes"
    );
    for (map, count) in writes {
        *measurement.writes.entry(map).or_default() += count;
    }
}

fn assert_within_bounds(measurement: &Measurement, context: &str) {
    for map in [
        MapKind::Catalog,
        MapKind::Host,
        MapKind::Records,
        MapKind::Keys,
        MapKind::Rows,
        MapKind::Terms,
        MapKind::Postings,
    ] {
        assert!(
            measurement.staged(map) <= measurement.hashed(map),
            "{context}: {map:?} staged {} > hashed {}",
            measurement.staged(map),
            measurement.hashed(map)
        );
        assert!(
            measurement.hashed(map) <= measurement.allowed(map),
            "{context}: {map:?} hashed {} > {}",
            measurement.hashed(map),
            measurement.allowed(map)
        );
    }
    assert!(measurement.total_hashed() <= measurement.total_allowed());
}

fn report(context: &str, measurement: &Measurement) {
    let per_map: Vec<String> = measurement
        .writes
        .keys()
        .chain(measurement.hashed.keys())
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .map(|map| {
            format!(
                "{map:?} {}/{}/{}",
                measurement.staged(*map),
                measurement.hashed(*map),
                measurement.allowed(*map)
            )
        })
        .collect();
    println!(
        "{context}: staged {}, hashed {} of at most {} (+1 header digest); \
         per map staged/hashed/allowed: {}",
        measurement.total_staged(),
        measurement.total_hashed(),
        measurement.total_allowed(),
        per_map.join(", ")
    );
}

fn write(op: WriteOp) -> BlockStep {
    BlockStep::Write(ALICE, op)
}

fn create(namespace: u64, key: &[u8], cells: Vec<(&str, Cell)>) -> BlockStep {
    let cells = cells
        .into_iter()
        .map(|(text, cell)| (name(text), cell))
        .collect();
    write(create_record(ns(namespace), key, cells))
}

#[test]
fn every_block_of_a_mixed_workload_stays_within_the_root_update_bound() {
    let mut chain = Chain::new();
    let mut rng = Rng(0x5eed_4e11);
    let base: Vec<BlockStep> = ["alpha", "beta"]
        .into_iter()
        .map(|text| write(create_namespace(text)))
        .chain((0..200u64).map(|index| {
            create(
                1 + index % 2,
                format!("r{index:03}").as_bytes(),
                vec![
                    (
                        "kind",
                        attr(Value::str(["red", "rose"][(index % 2) as usize])),
                    ),
                    ("n", attr(Value::I64(index as i64 % 17))),
                    ("$exp", attr(Value::U64(index % 5))),
                    ("note", field(Value::bytes(b"n"))),
                ],
            )
        }))
        .collect();
    let measurement = chain.block(&base);
    assert_within_bounds(&measurement, "base block");
    report("base block (2 namespaces, 200 records)", &measurement);

    let mut live: Vec<(u64, Vec<u8>)> = (0..200u64)
        .map(|index| (1 + index % 2, format!("r{index:03}").into_bytes()))
        .collect();
    let mut next = 200u64;
    let mut revisions = [0u64; 3];
    let mut owners = [ALICE; 3];
    for height in 2..=21 {
        let mut steps = Vec::new();
        for _ in 0..1 + rng.below(30) {
            let namespace = 1 + rng.below(2) as u64;
            let owner = owners[namespace as usize];
            let step = match rng.below(9) {
                0 | 1 => {
                    next += 1;
                    let key = format!("r{next:03}").into_bytes();
                    live.push((namespace, key.clone()));
                    let cells = vec![(name("kind"), attr(Value::str("ruby")))];
                    BlockStep::Write(owner, create_record(ns(namespace), &key, cells))
                }
                2 | 3 if !live.is_empty() => {
                    let (namespace, key) = live[rng.below(live.len())].clone();
                    let set = vec![(name("n"), attr(Value::I64(rng.below(40) as i64)))];
                    BlockStep::Write(
                        owners[namespace as usize],
                        patch_record(ns(namespace), &key, set, vec![name("$exp")]),
                    )
                }
                4 if !live.is_empty() => {
                    let (namespace, key) = live.swap_remove(rng.below(live.len()));
                    BlockStep::Write(
                        owners[namespace as usize],
                        delete_record(ns(namespace), &key),
                    )
                }
                5 => {
                    let key = format!("raw{}", rng.below(50));
                    let value = vec![7; rng.below(8)];
                    BlockStep::Write(owner, put(ns(namespace), key.as_bytes(), &value))
                }
                6 => {
                    let key = format!("raw{}", rng.below(50));
                    BlockStep::Write(owner, delete(ns(namespace), key.as_bytes()))
                }
                7 => {
                    let to = if owner == ALICE { BOB } else { ALICE };
                    let revision = revisions[namespace as usize];
                    let step = BlockStep::Write(owner, transfer(ns(namespace), revision, to));
                    revisions[namespace as usize] += 1;
                    owners[namespace as usize] = to;
                    step
                }
                _ => {
                    let mut key = [0u8; 32];
                    key[0] = b'D';
                    key[8] = rng.below(8) as u8;
                    if rng.below(3) == 0 {
                        BlockStep::HostRemove(key)
                    } else {
                        BlockStep::HostPut(key, 1u64.to_be_bytes().to_vec())
                    }
                }
            };
            steps.push(step);
        }
        let measurement = chain.block(&steps);
        assert_within_bounds(&measurement, &format!("block {height}"));
        report(
            &format!("block {height} ({} steps)", steps.len()),
            &measurement,
        );
    }
    // An empty block hashes and stages nothing.
    let measurement = chain.block(&[]);
    assert_eq!(measurement.total_hashed(), 0);
    assert_eq!(measurement.total_staged(), 0);
}

/// 159 record keys whose key map has the longest path 33-byte encodings
/// (`len ‖ bytes`, 66 nibbles) allow. A branch exists only where the
/// entries below weigh more than 4,096 bytes; a key binding weighs
/// 33 + 8 + 2 = 43, so 96 of them (4,128 bytes) need a branch and 95
/// (4,085) fit a bucket.
///
/// - the spine: 32 zero bytes, encoded `20 00 … 00`;
/// - the cluster: 31 zero bytes and a last byte of 1 to 95 (with the spine,
///   96 keys sharing nibbles 0 to 63 and parting at nibble 64, the last
///   byte's high nibble, 0 to 5, sixteen keys each but six);
/// - for each nibble j of 2 to 63 (key bytes 0 to 30), the key that is
///   zero except that nibble, which is 1;
/// - `00` (one byte), encoded `01 00`: first nibble 0 against the spine's 2.
///
/// Nibble 1 (the length's low nibble, 0 for 32) cannot differ: a length of
/// 0x21 to 0x2f is above 32. The key map is therefore a branch on nibble 0
/// (the `00` bucket and the 32-byte keys), an extension over nibble 1, and
/// a branch on each of nibbles 2 to 63 with the crafted key's bucket beside
/// the spine's side, which holds the cluster and so weighs more than 4,096;
/// then a branch on nibble 64 over the cluster, whose six children (16
/// keys, 688 bytes, or fewer) are buckets. The spine's path is the root
/// branch, the extension, the 63 branches on nibbles 2 to 64 and its
/// bucket: 66 nodes. No path can be longer: a branch on nibble 65 needs 96
/// keys agreeing on 65 nibbles, and only 16 do.
fn crafted_keys() -> Vec<Vec<u8>> {
    let mut keys = vec![vec![0u8; 32], vec![0u8]];
    for last in 1..=95u8 {
        let mut key = vec![0u8; 32];
        key[31] = last;
        keys.push(key);
    }
    for nibble in 0..62 {
        let mut key = vec![0u8; 32];
        key[nibble / 2] = if nibble % 2 == 0 { 0x10 } else { 0x01 };
        keys.push(key);
    }
    keys
}

#[test]
fn a_deep_key_path_rehashes_its_whole_path() {
    let mut chain = Chain::new();
    let mut base = vec![write(create_namespace("keys"))];
    base.extend(crafted_keys().iter().map(|key| create(1, key, Vec::new())));
    assert_eq!(base.len(), 160);
    let measurement = chain.block(&base);
    assert_within_bounds(&measurement, "base");
    let keys_root = |chain: &Chain| {
        let snapshot = chain.engine.head_snapshot();
        snapshot.try_namespace_roots(ns(1)).unwrap().unwrap().keys
    };
    let base_keys = keys_root(&chain);

    // One more key at the bottom of the spine's path: 31 zero bytes and
    // 0x60. It follows the spine to the branch on nibble 64, whose slot 6
    // is empty, and adds a bucket of one entry there. Every branch above
    // records the new weight, so the block rebuilds the root branch, the
    // extension and the 63 branches on nibbles 2 to 64 (65 nodes) and
    // creates the bucket: its whole remaining key (one nibble) as its
    // shared path and one entry of an empty path and an 8-byte id, 14
    // bytes, inline. Every rebuilt node is at least 32 bytes (each holds a
    // 33-byte reference), so exactly 65 key-map nodes are hashed, all
    // distinct, and staged.
    let mut deeper = vec![0u8; 31];
    deeper.push(0x60);
    let measurement = chain.block(&[create(1, &deeper, Vec::new())]);
    assert_within_bounds(&measurement, "insert on the deep path");
    assert_eq!(measurement.hashed(MapKind::Keys), 65);
    assert_eq!(measurement.staged(MapKind::Keys), 65);
    assert_eq!(measurement.allowed(MapKind::Keys), 85);
    report("one key inserted on the 66-node key path", &measurement);

    // Removing it again empties slot 6: the same 65 nodes are rebuilt, and
    // they are the base block's (one set of keys, one key map).
    let measurement = chain.block(&[write(delete_record(ns(1), &deeper))]);
    assert_within_bounds(&measurement, "removal on the deep path");
    assert_eq!(measurement.hashed(MapKind::Keys), 65);
    assert_eq!(measurement.staged(MapKind::Keys), 65);
    assert_eq!(keys_root(&chain), base_keys, "history independence");

    // Removing the cluster key with last byte 95 leaves 95 keys below the
    // branch on nibble 64, 4,085 bytes: it merges into one bucket. The
    // branch on nibble 63 still holds the cluster and its crafted key (96
    // keys), so the rebuilt path is the root, the extension, the branches
    // on nibbles 2 to 63 and the merged bucket (95 entries, hashed): 65
    // nodes, within the removal bound 2·33.
    let mut cluster = vec![0u8; 31];
    cluster.push(95);
    let measurement = chain.block(&[write(delete_record(ns(1), &cluster))]);
    assert_within_bounds(&measurement, "merge on the deep path");
    assert_eq!(measurement.hashed(MapKind::Keys), 65);
    assert_eq!(measurement.staged(MapKind::Keys), 65);
    report("one key removed, merging the deepest branch", &measurement);
}

/// A 20-character name of `a`s with `replacement` at `position`.
fn name_with(position: usize, replacement: char) -> String {
    let mut text: Vec<char> = vec!['a'; 20];
    text[position] = replacement;
    text.into_iter().collect()
}

/// A 64-character value of `a`s with `replacement` at `position`.
fn value_with(position: usize, replacement: char) -> String {
    let mut text: Vec<char> = vec!['a'; 64];
    text[position] = replacement;
    text.into_iter().collect()
}

#[test]
fn a_deep_term_path_rehashes_its_whole_path() {
    // The spine term S = (name `a`×20, Str, value `a`×64). Its 88-byte key:
    // name bytes 0x61 (nibbles 0–39), the name terminator 00 (40, 41), tag
    // Str = 02 (42, 43), presence 01 (44, 45), the value shifted by one:
    // 0x62 ×64 (46–173), and the value terminator 00 (174, 175). Every
    // value term of that name and type below has a 64-character value, an
    // 88-byte key and a posting of one id (16 bytes): it weighs 106, so 38
    // of them fit a bucket (4,028 bytes) and 39 (4,134) need a branch.
    //
    // The cluster: S and the values `a`×63 ‖ Y for Y in `b`–`z` and `A`–`O`
    // (41 terms, 4,346 bytes) share nibbles 0–171 and part at nibble 172,
    // the high nibble of Y + 1: 4 (`A`–`N`, 14), 5 (`O`, 1), 6 (S and
    // `b`–`n`, 14) and 7 (`o`–`z`, 12), each a bucket.
    //
    // Terms that part from S at a nibble above force a branch there, with
    // the cluster on S's side:
    // - nibbles 0–39: 40 other names, `q` (0x71) for a high nibble or `b`
    //   (0x62) for a low one at each position of `a`×20 (each a bucket of
    //   its value and existence terms);
    // - nibble 40: the name `a`×21 (0x61 against the terminator 00);
    // - nibble 42: the same name with type I64 (0x11 against 0x02);
    // - nibble 43: the same name with type Bool (0x01 against 0x02);
    // - nibble 45: S's existence term (presence 00), alone in its bucket;
    // - nibbles 46–171: 126 other values, `q` or `b` at each of the
    //   positions 0–62 of `a`×64 (shifted 0x72 or 0x63 against 0x62).
    // Nibble 41 (the low nibble of the name terminator: names never contain
    // 0x01–0x0f) and nibble 44 (presence high nibble) cannot differ while
    // every byte before them agrees: an extension over each. S's path is
    // 171 branches (nibbles 0–40, 42, 43 and 45–172), the two extensions
    // and S's bucket (nibble 172 is 6): 174 nodes. None is deeper: a
    // branch on nibble 173 needs 39 terms agreeing on 173 nibbles, and only
    // sixteen do.
    let spine_name = "a".repeat(20);
    let spine_value = "a".repeat(64);
    let mut chain = Chain::new();
    let mut base = vec![write(create_namespace("terms"))];
    base.push(create(
        1,
        b"spine",
        vec![(spine_name.as_str(), attr(Value::str(&spine_value)))],
    ));
    let names: Vec<String> = (0..20)
        .flat_map(|position| [name_with(position, 'q'), name_with(position, 'b')])
        .collect();
    base.push(create(
        1,
        b"names",
        names
            .iter()
            .map(|text| (text.as_str(), attr(Value::str("v"))))
            .collect(),
    ));
    base.push(create(
        1,
        b"tag",
        vec![(spine_name.as_str(), attr(Value::I64(1)))],
    ));
    base.push(create(
        1,
        b"bool",
        vec![(spine_name.as_str(), attr(Value::Bool(true)))],
    ));
    let longer_name = "a".repeat(21);
    base.push(create(
        1,
        b"longer",
        vec![(longer_name.as_str(), attr(Value::str("v")))],
    ));
    let mut values: Vec<String> = (0..63)
        .flat_map(|position| [value_with(position, 'q'), value_with(position, 'b')])
        .collect();
    values.extend(('b'..='z').chain('A'..='O').map(|y| value_with(63, y)));
    assert_eq!(values.len(), 126 + 40);
    for (index, value) in values.iter().enumerate() {
        base.push(create(
            1,
            format!("v{index:03}").as_bytes(),
            vec![(spine_name.as_str(), attr(Value::str(value)))],
        ));
    }
    let measurement = chain.block(&base);
    assert_within_bounds(&measurement, "base");
    // S, 166 other values and their existence term, the I64 and Bool value
    // and existence terms, and the 41 other names' value and existence
    // terms.
    let terms = chain
        .engine
        .head_snapshot()
        .term_count(ns(1))
        .expect("the namespace exists");
    assert_eq!(terms, 1 + 166 + 1 + 2 + 2 + 2 * 41);

    // One more record holding S: S's posting (two ids, direct: 24 bytes)
    // and S's existence posting (168 ids, chunked) gain its id, so both
    // term entries are rewritten. Rewriting S rebuilds its whole 174-node
    // path (S's bucket weighs 1,492 now, still one bucket); the existence
    // term's bucket hangs off the presence branch (nibble 45) and adds one
    // node: 175. Every one of them is at least 32 bytes (each branch and
    // extension holds a 33-byte reference, S's bucket fourteen entries and
    // the existence bucket a 40-byte posting), and no two are equal, so all
    // 175 are hashed and staged. The existence posting's directory is one
    // bucket of one entry, chunk 0, whose container lists 168 ids in 336
    // bytes, a value object: two directory objects.
    let measurement = chain.block(&[create(
        1,
        b"another",
        vec![(spine_name.as_str(), attr(Value::str(&spine_value)))],
    )]);
    assert_within_bounds(&measurement, "insert on the deep term path");
    assert_eq!(measurement.writes[&MapKind::Terms], 2);
    assert_eq!(measurement.hashed(MapKind::Terms), 175);
    assert_eq!(measurement.staged(MapKind::Terms), 175);
    assert_eq!(measurement.allowed(MapKind::Terms), 2 * 354);
    assert_eq!(measurement.hashed(MapKind::Postings), 2);
    assert_eq!(measurement.staged(MapKind::Postings), 2);
    report("a record added to the 174-node term path", &measurement);
}

/// Zipf-distributed rank below `cardinality` (weight `1 / (rank + 1)`).
fn zipf(rng: &mut Rng, cumulative: &[f64]) -> usize {
    let pick = (rng.next() >> 11) as f64 / (1u64 << 53) as f64 * cumulative[cumulative.len() - 1];
    cumulative
        .partition_point(|sum| *sum < pick)
        .min(cumulative.len() - 1)
}

fn zipf_table(cardinality: usize) -> Vec<f64> {
    let mut sum = 0.0;
    (0..cardinality)
        .map(|rank| {
            sum += 1.0 / (rank as f64 + 1.0);
            sum
        })
        .collect()
}

/// Records shaped like golem-db's `arkiv.toml` load scenario: eight
/// indexed attributes and a payload of 1 to 3 KiB.
struct LoadRecords {
    project: Vec<f64>,
    wide: Vec<f64>,
    next: u64,
}

impl LoadRecords {
    fn new() -> Self {
        Self {
            project: zipf_table(50),
            wide: zipf_table(10_000),
            next: 0,
        }
    }

    fn next(&mut self, rng: &mut Rng) -> BlockStep {
        self.next += 1;
        let next = self.next;
        let text = |prefix: &str, rank: usize, len: usize| {
            Value::str(&format!(
                "{prefix}{rank:0width$}",
                width = len - prefix.len()
            ))
        };
        let payload = rng.some_bytes(1024, 3072);
        create(
            1,
            &rng.bytes(32),
            vec![
                ("project", attr(text("p", zipf(rng, &self.project), 16))),
                ("entityType", attr(text("t", rng.below(10), 12))),
                ("id", attr(text("i", next as usize, 36))),
                ("created", attr(Value::U64(1_700_000_000_000 + next))),
                ("status", attr(text("s", rng.below(4), 8))),
                ("ref", attr(text("r", zipf(rng, &self.wide), 64))),
                ("owner", attr(text("o", zipf(rng, &self.wide), 40))),
                ("expiresAt", attr(Value::U64(rng.below(1_000_000) as u64))),
                ("payload", field(Value::bytes(&payload))),
            ],
        )
    }
}

/// A diagnostic, not a requirement: which maps the nodes of a block of 17
/// creates belong to, for records shaped like golem-db's `arkiv.toml` load
/// scenario (eight indexed attributes and a payload), at growing state
/// sizes. Run with
/// `cargo test -p arkiv-db --release --test it rehash::the_maps -- --ignored --nocapture`.
#[test]
#[ignore = "diagnostic: prints the nodes per map of a load-benchmark block"]
fn the_maps_a_load_benchmark_block_writes_to() {
    let mut chain = Chain::new();
    chain.block(&[write(create_namespace("alpha"))]);
    let mut rng = Rng(6);
    let mut load = LoadRecords::new();
    let mut record = |rng: &mut Rng| load.next(rng);
    let mut records = 0u64;
    for target in [1_000u64, 10_000, 50_000, 136_000, 170_000] {
        while records < target {
            let batch = (target - records).min(2_000);
            let steps: Vec<BlockStep> = (0..batch).map(|_| record(&mut rng)).collect();
            chain.block(&steps);
            records += batch;
        }
        let mut objects: BTreeMap<MapKind, (u64, u64)> = BTreeMap::new();
        const BLOCKS: u64 = 20;
        for _ in 0..BLOCKS {
            let steps: Vec<BlockStep> = (0..17).map(|_| record(&mut rng)).collect();
            let mut branch = begin(&chain.engine, None);
            for step in &steps {
                let BlockStep::Write(actor, op) = step else {
                    unreachable!()
                };
                branch
                    .execute(*actor, op.clone(), Budget::unlimited())
                    .unwrap();
            }
            let sealed = branch.seal();
            for object in sealed.staged_objects() {
                let entry = objects.entry(object.map).or_default();
                entry.0 += 1;
                entry.1 += object.bytes.len() as u64;
            }
            chain.commit(&sealed);
            records += 17;
        }
        let total: u64 = objects.values().map(|(count, _)| count).sum();
        let bytes: u64 = objects.values().map(|(_, bytes)| bytes).sum();
        let per_map: Vec<String> = objects
            .iter()
            .map(|(map, (count, bytes))| {
                format!(
                    "{map:?} {:.1} objects ({:.0}%), {:.1} KiB",
                    *count as f64 / BLOCKS as f64,
                    100.0 * *count as f64 / total as f64,
                    *bytes as f64 / BLOCKS as f64 / 1024.0
                )
            })
            .collect();
        println!(
            "at {target} records, per block of 17 creates: {:.1} objects, {:.1} KiB; {}",
            total as f64 / BLOCKS as f64,
            bytes as f64 / BLOCKS as f64 / 1024.0,
            per_map.join("; ")
        );
    }
}

/// The RLP items of a list's payload: (is a list, the item's payload).
fn rlp_items(mut payload: &[u8]) -> Vec<(bool, &[u8])> {
    let mut out = Vec::new();
    while let Some(&first) = payload.first() {
        let (header, len) = match first {
            0x00..=0x7f => (0, 1),
            0x80..=0xb7 => (1, usize::from(first - 0x80)),
            0xc0..=0xf7 => (1, usize::from(first - 0xc0)),
            _ => {
                let width = usize::from(if first >= 0xf8 {
                    first - 0xf7
                } else {
                    first - 0xb7
                });
                let len = payload[1..1 + width]
                    .iter()
                    .fold(0usize, |len, byte| len * 256 + usize::from(*byte));
                (1 + width, len)
            }
        };
        out.push((first >= 0xc0, &payload[header..header + len]));
        payload = &payload[header + len..];
    }
    out
}

/// What kind of object `bytes` is, and the nodes it references by hash
/// (a branch's slots, an extension's child): not value objects or nested
/// maps, which are objects of their own whatever the store's unit is.
fn node_children(stored: &[u8]) -> (&'static str, Vec<[u8; 32]>) {
    let bytes = arkiv_db_trie::split_stored(stored).unwrap().0;
    if bytes[0] < 0xc0 {
        return ("value", Vec::new());
    }
    let (_, payload) = rlp_items(bytes)[0];
    let items = rlp_items(payload);
    let hashes = |items: &[(bool, &[u8])]| {
        items
            .iter()
            .filter(|(list, item)| !*list && item.len() == 32)
            .map(|(_, item)| <[u8; 32]>::try_from(*item).unwrap())
            .collect()
    };
    match items.len() {
        17 => ("branch", hashes(&items[..16])),
        2 if !items[1].0 => ("extension", hashes(&items[1..])),
        _ => ("bucket", Vec::new()),
    }
}

/// A diagnostic, not a requirement: what a store whose unit is two levels
/// of the tree (a node and the nodes it references by hash, stored as one
/// object under the upper node's id) would write for the blocks of
/// [`the_maps_a_load_benchmark_block_writes_to`]. The tree, the roots and
/// the proofs are the same; a changed node rewrites its whole group, so
/// the group's unchanged members are copied. Value objects stay objects of
/// their own. Run with
/// `cargo test -p arkiv-db --release --test it rehash::two_levels -- --ignored --nocapture`.
#[test]
#[ignore = "diagnostic: prints what storing two tree levels as one object writes"]
fn two_levels_per_stored_object() {
    use std::collections::{HashMap, HashSet};
    let mut chain = Chain::new();
    chain.block(&[write(create_namespace("alpha"))]);
    let mut rng = Rng(6);
    let mut load = LoadRecords::new();
    let mut sizes: HashMap<[u8; 32], usize> = HashMap::new();
    let remember = |sizes: &mut HashMap<[u8; 32], usize>, objects: &[arkiv_db::StagedObject]| {
        for object in objects {
            if object.bytes[0] >= 0xc0 {
                sizes.insert(object.id, object.bytes.len());
            }
        }
    };
    let mut records = 0u64;
    for target in [10_000u64, 136_000, 340_000] {
        while records < target {
            let batch = (target - records).min(2_000);
            let steps: Vec<BlockStep> = (0..batch).map(|_| load.next(&mut rng)).collect();
            let mut branch = begin(&chain.engine, None);
            for step in &steps {
                let BlockStep::Write(actor, op) = step else {
                    unreachable!()
                };
                branch
                    .execute(*actor, op.clone(), Budget::unlimited())
                    .unwrap();
            }
            let sealed = branch.seal();
            remember(&mut sizes, &sealed.staged_objects());
            chain.commit(&sealed);
            records += batch;
        }
        const BLOCKS: usize = 20;
        let mut kinds: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
        let (mut objects, mut bytes) = (0usize, 0usize);
        let (mut grouped, mut grouped_bytes, mut copied) = (0usize, 0usize, 0usize);
        let mut depths: BTreeMap<usize, usize> = BTreeMap::new();
        for _ in 0..BLOCKS {
            let mut branch = begin(&chain.engine, None);
            for _ in 0..17 {
                let BlockStep::Write(actor, op) = load.next(&mut rng) else {
                    unreachable!()
                };
                branch.execute(actor, op, Budget::unlimited()).unwrap();
            }
            let sealed = branch.seal();
            let staged = sealed.staged_objects();
            remember(&mut sizes, &staged);
            let new: HashSet<[u8; 32]> = staged.iter().map(|object| object.id).collect();
            let mut children: HashMap<[u8; 32], Vec<[u8; 32]>> = HashMap::new();
            let mut below_new: HashSet<[u8; 32]> = HashSet::new();
            for object in &staged {
                let (kind, refs) = node_children(&object.bytes);
                let entry = kinds.entry(kind).or_default();
                entry.0 += 1;
                entry.1 += object.bytes.len();
                objects += 1;
                bytes += object.bytes.len();
                below_new.extend(refs.iter().filter(|id| new.contains(*id)).copied());
                children.insert(object.id, refs);
            }
            // Depth below the highest new node of each map (path copying:
            // a new node's parent in its map is new, up to the map's root).
            let mut depth: HashMap<[u8; 32], usize> = HashMap::new();
            let mut stack: Vec<([u8; 32], usize)> = staged
                .iter()
                .filter(|object| object.bytes[0] >= 0xc0 && !below_new.contains(&object.id))
                .map(|object| (object.id, 0))
                .collect();
            while let Some((id, d)) = stack.pop() {
                if depth.insert(id, d).is_some() {
                    continue;
                }
                for child in &children[&id] {
                    if new.contains(child) {
                        stack.push((*child, d + 1));
                    }
                }
            }
            for object in &staged {
                let id = object.id;
                let Some(&d) = depth.get(&id) else {
                    // A value object: an object of its own either way.
                    grouped += 1;
                    grouped_bytes += object.bytes.len();
                    continue;
                };
                *depths.entry(d).or_default() += 1;
                if d % 2 == 1 {
                    continue; // stored inside its parent's group
                }
                grouped += 1;
                grouped_bytes += object.bytes.len();
                for child in &children[&id] {
                    let len = sizes[child];
                    grouped_bytes += len;
                    if !new.contains(child) {
                        copied += len;
                    }
                }
            }
            chain.commit(&sealed);
            records += 17;
        }
        let per = |n: usize| n as f64 / BLOCKS as f64;
        let kinds: Vec<String> = kinds
            .iter()
            .map(|(kind, (count, size))| {
                format!(
                    "{kind} {:.1} ({:.0} B each)",
                    per(*count),
                    *size as f64 / *count as f64
                )
            })
            .collect();
        println!(
            "at {target} records, per block of 17 creates: today {:.1} objects, {:.1} KiB \
             ({}); new nodes by depth {:?}; two levels per object: {:.1} objects, {:.1} KiB, \
             of it {:.1} KiB copied unchanged members",
            per(objects),
            per(bytes) / 1024.0,
            kinds.join(", "),
            depths
                .iter()
                .map(|(d, n)| (*d, per(*n)))
                .collect::<Vec<_>>(),
            per(grouped),
            per(grouped_bytes) / 1024.0,
            per(copied) / 1024.0,
        );
    }
}
