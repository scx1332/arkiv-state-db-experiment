//! `MerkleMap` against independent models: contents from a `BTreeMap`,
//! roots from the reference construction in `support`, and hand-derived
//! shapes at the bucket threshold. Visit bounds (with `L` the key length
//! and `ℓ` the largest entry weight less one, divided by the smallest): a
//! lookup visits at most `2L + 2` nodes (the path and a value held by hash),
//! an update at most `2L + 17 + ℓ` (the path, the replaced or removed value
//! and the siblings a merge loads). Everything here runs in memory; stored
//! links are covered by `store.rs`.

use std::collections::BTreeMap;

use crate::support::{Rng, byte_model, deep_keys, reference};
use alloy_primitives::B256;
use arkiv_db_trie::{
    BUCKET_WEIGHT, EMPTY_ROOT_HASH, INLINE_VALUE_MAX, Link, MemoryOnly, MerkleMap, NodeKind, Probe,
    TrieError,
};

/// `ℓ` for keys of `n` bytes and values of 1 to `max_value` bytes.
fn spread(n: usize, max_value: usize) -> u64 {
    let stored = max_value.min(INLINE_VALUE_MAX) as u64;
    let lightest = n as u64 + 3;
    let heaviest = n as u64 + stored + 2;
    (heaviest - 1) / lightest
}

/// Checks every observable of `map` against `model`.
fn assert_matches<const N: usize>(
    map: &MerkleMap<[u8; N], Vec<u8>>,
    model: &BTreeMap<[u8; N], Vec<u8>>,
    rng: &mut Rng,
    alphabet: u8,
) {
    assert_eq!(map.len(), model.len() as u64);
    assert_eq!(map.root_hash(), reference::root(&byte_model(model)), "root");
    let entries: Vec<_> = map
        .iter(&MemoryOnly)
        .collect::<Result<_, TrieError>>()
        .unwrap();
    let expected: Vec<_> = model
        .iter()
        .map(|(key, value)| (*key, value.clone()))
        .collect();
    assert_eq!(entries, expected, "full iteration");
    let bound = 2 * N as u64 + 2;
    for (key, value) in model {
        let mut probe = Probe::new();
        assert_eq!(
            map.get(key, &MemoryOnly, &mut probe).unwrap().as_ref(),
            Some(value)
        );
        assert!(probe.nodes <= bound, "path of {} nodes", probe.nodes);
        assert_eq!(probe.loads, 0);
    }
    for _ in 0..8 {
        let lower = rng.key::<N>(alphabet);
        let mut probe = Probe::new();
        assert_eq!(
            map.get(&lower, &MemoryOnly, &mut probe).unwrap(),
            model.get(&lower).cloned()
        );
        assert!(probe.nodes <= bound);
        let from: Vec<_> = map
            .range_from(&lower, &MemoryOnly)
            .map(|entry| entry.unwrap().0)
            .collect();
        let expected: Vec<_> = model.range(lower..).map(|(key, _)| *key).collect();
        assert_eq!(from, expected, "range from {lower:?}");
    }
}

/// A random history of inserts, replacements and removals of present and
/// absent keys, with values of 1 to `max_value` bytes (held by hash above
/// 64), compared with the model after every step (results and length),
/// every ten steps (root) and every fifty steps (everything); the fully
/// checked versions are retained and rechecked at the end.
fn random_history<const N: usize>(seed: u64, steps: usize, alphabet: u8, max_value: usize) {
    let mut rng = Rng(seed);
    let mut map: MerkleMap<[u8; N], Vec<u8>> = MerkleMap::new();
    let mut model = BTreeMap::new();
    let mut retained = Vec::new();
    let update = 2 * N as u64 + 17 + spread(N, max_value);
    for step in 0..steps {
        let mut probe = Probe::new();
        let key = match model.keys().nth(rng.below(model.len().max(1))) {
            Some(existing) if rng.below(3) > 0 => *existing,
            _ => rng.key::<N>(alphabet),
        };
        if rng.below(3) == 0 {
            let (next, removed) = map.remove(&key, &MemoryOnly, &mut probe).unwrap();
            assert_eq!(removed, model.remove(&key));
            if removed.is_none() {
                assert!(next.same_root(&map));
            }
            assert!(probe.nodes <= update, "removal visited {}", probe.nodes);
            map = next;
        } else {
            let value = rng.value(max_value);
            let (next, replaced) = map
                .insert(&key, value.clone(), &MemoryOnly, &mut probe)
                .unwrap();
            let fresh = replaced.is_none();
            assert_eq!(replaced, model.insert(key, value));
            let bound = if fresh { 2 * N as u64 + 2 } else { update };
            assert!(probe.nodes <= bound, "insert visited {}", probe.nodes);
            map = next;
        }
        assert_eq!(map.len(), model.len() as u64);
        if step % 10 == 0 {
            assert_eq!(
                map.root_hash(),
                reference::root(&byte_model(&model)),
                "step {step}"
            );
        }
        if step % 50 == 0 || step + 1 == steps {
            assert_matches(&map, &model, &mut rng, alphabet);
            retained.push((map.clone(), model.clone()));
        }
    }
    for (version, model) in &retained {
        assert_matches(version, model, &mut rng, alphabet);
    }
    // Remove everything: back to the empty root.
    for key in model.keys() {
        map = map.remove(key, &MemoryOnly, &mut Probe::new()).unwrap().0;
    }
    assert!(map.is_empty());
    assert_eq!(map.root_hash(), EMPTY_ROOT_HASH);
    assert!(map.root_link().is_empty());
}

#[test]
fn handles_are_shareable_across_threads() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<MerkleMap<[u8; 8], Vec<u8>>>();
    assert_send_sync::<arkiv_db_trie::NodeBox<Vec<u8>>>();
    let map: MerkleMap<u64, Vec<u8>> = MerkleMap::new()
        .insert(&1, vec![1; 100], &MemoryOnly, &mut Probe::new())
        .unwrap()
        .0;
    let value = std::thread::spawn(move || map.get(&1, &MemoryOnly, &mut Probe::new()))
        .join()
        .unwrap()
        .unwrap();
    assert_eq!(value, Some(vec![1; 100]));
}

#[test]
fn empty_map() {
    let map: MerkleMap<[u8; 8], Vec<u8>> = MerkleMap::new();
    assert_eq!(map.root_hash(), EMPTY_ROOT_HASH);
    assert_eq!(map.len(), 0);
    let mut probe = Probe::new();
    assert_eq!(map.get(&[1; 8], &MemoryOnly, &mut probe).unwrap(), None);
    assert_eq!(probe, Probe::new(), "an empty map visits nothing");
    assert!(map.iter(&MemoryOnly).next().is_none());
    let (same, removed) = map.remove(&[1; 8], &MemoryOnly, &mut probe).unwrap();
    assert_eq!(removed, None);
    assert_eq!(same.root_hash(), EMPTY_ROOT_HASH);
    assert_eq!(reference::root(&BTreeMap::new()), EMPTY_ROOT_HASH);
}

/// The reference construction is checked against encodings derived by hand
/// from the proposal before it is trusted as the oracle.
#[test]
fn reference_construction_agrees_with_hand_derived_encodings() {
    use alloy_primitives::keccak256;
    // One entry: a bucket whose shared path is the whole key.
    // [hp(abcd, 2), [hp((), 2), 01]] = c7 83 20 ab cd c2 20 01.
    let one = BTreeMap::from([(vec![0xab, 0xcd], vec![0x01])]);
    let bytes = [0xc7, 0x83, 0x20, 0xab, 0xcd, 0xc2, 0x20, 0x01];
    assert_eq!(reference::root(&one), keccak256(bytes));
    assert_eq!(reference::proof(&one, &[0xab, 0xcd]), vec![bytes.to_vec()]);

    // Two light entries share the nibble 1: one bucket.
    // [hp(1, 2) = 31, [hp(2, 2) = 32, 05, hp(3, 2) = 33, 06]].
    let two = BTreeMap::from([(vec![0x12], vec![0x05]), (vec![0x13], vec![0x06])]);
    let bytes = [0xc6, 0x31, 0xc4, 0x32, 0x05, 0x33, 0x06];
    assert_eq!(reference::root(&two), keccak256(bytes));

    // A value of 65 bytes: the value object `b8 41 ‖ value` and its hash
    // under flag 0 in the bucket.
    let value = vec![0x07; 65];
    let hashed = BTreeMap::from([(vec![0x12], value.clone())]);
    let mut object = vec![0xb8, 0x41];
    object.extend_from_slice(&value);
    let mut bucket = vec![0xe6, 0x82, 0x20, 0x12, 0xe2, 0x00, 0xa0];
    bucket.extend_from_slice(keccak256(&object).as_slice());
    assert_eq!(reference::root(&hashed), keccak256(&bucket));
    assert_eq!(
        reference::proof(&hashed, &[0x12]),
        vec![bucket.clone(), object.clone()]
    );
    assert_eq!(reference::proof(&hashed, &[0x13]), vec![bucket.clone()]);
    assert_eq!(
        reference::objects(&hashed),
        [keccak256(&bucket), keccak256(&object)].into()
    );

    // Two entries of 2,050 bytes each (2,048-byte keys, 1-byte values,
    // weight 2,051) weigh 4,102 > 4,096: a branch at the first nibble where
    // the keys differ (the first), carrying the weight 4,102 = 82 10 06,
    // with a one-entry bucket in slots 0 and 1.
    let mut low = vec![0u8; 2048];
    let mut high = vec![0u8; 2048];
    high[0] = 0x10;
    low[2047] = 1;
    high[2047] = 2;
    let split = BTreeMap::from([(low.clone(), vec![1]), (high.clone(), vec![2])]);
    let child = |key: &[u8], value: u8| {
        let shared = reference::compact(&reference::unpack(key)[1..], true);
        reference::list(&[
            reference::string(&shared),
            reference::list(&[reference::string(&[0x20]), reference::string(&[value])]),
        ])
    };
    let mut items = vec![
        reference::string(keccak256(child(&low, 1)).as_slice()),
        reference::string(keccak256(child(&high, 2)).as_slice()),
    ];
    items.extend(std::iter::repeat_n(vec![0x80], 14));
    items.push(vec![0x82, 0x10, 0x06]);
    assert_eq!(reference::root(&split), keccak256(reference::list(&items)));
}

#[test]
fn random_histories_match_the_reference() {
    random_history::<1>(1, 600, 255, 40);
    random_history::<2>(2, 600, 4, 90);
    random_history::<8>(3, 1500, 3, 40);
    random_history::<8>(4, 1500, 255, 100);
    random_history::<21>(5, 1000, 2, 70);
    random_history::<32>(6, 1000, 255, 40);
    random_history::<32>(7, 1000, 2, 100);
}

#[test]
fn random_histories_with_long_keys_match_the_reference() {
    random_history::<33>(8, 500, 2, 40);
    random_history::<33>(9, 500, 255, 100);
    random_history::<88>(10, 300, 2, 70);
    random_history::<88>(11, 300, 255, 40);
    random_history::<600>(12, 200, 2, 100);
}

#[test]
fn root_depends_only_on_the_key_value_set() {
    let mut rng = Rng(21);
    for round in 0..12 {
        let alphabet = [2u8, 16, 255][round % 3];
        let entries: BTreeMap<[u8; 8], Vec<u8>> = (0..(1 + rng.below(400)))
            .map(|_| (rng.key::<8>(alphabet), rng.value(90)))
            .collect();
        let expected = reference::root(&byte_model(&entries));
        let mut order: Vec<_> = entries.iter().collect();
        let mut roots = Vec::new();
        for _ in 0..4 {
            rng.shuffle(&mut order);
            let mut map: MerkleMap<[u8; 8], Vec<u8>> = MerkleMap::new();
            // Interleave decoys inserted and removed again, and a stale
            // value (of the other storage class) later replaced, so the
            // histories differ in more than order and cross split and merge
            // points in both directions.
            for (key, value) in &order {
                let decoy = rng.key::<8>(alphabet);
                let mut probe = Probe::new();
                if !entries.contains_key(&decoy) {
                    map = map
                        .insert(
                            &decoy,
                            vec![0xdd; 1 + rng.below(80)],
                            &MemoryOnly,
                            &mut probe,
                        )
                        .unwrap()
                        .0;
                }
                let stale = if value.len() > 64 {
                    vec![0xee]
                } else {
                    vec![0xee; 70]
                };
                map = map.insert(key, stale, &MemoryOnly, &mut probe).unwrap().0;
                map = map
                    .insert(key, (*value).clone(), &MemoryOnly, &mut probe)
                    .unwrap()
                    .0;
                if !entries.contains_key(&decoy) {
                    map = map.remove(&decoy, &MemoryOnly, &mut probe).unwrap().0;
                }
            }
            assert_eq!(map.len(), entries.len() as u64);
            roots.push(map.root_hash());
            let keys: Vec<_> = map
                .iter(&MemoryOnly)
                .map(|entry| entry.unwrap().0)
                .collect();
            assert_eq!(keys, entries.keys().copied().collect::<Vec<_>>());
        }
        assert!(roots.iter().all(|root| *root == expected));
    }
}

/// The kind of the root node.
fn root_kind<K: arkiv_db_trie::TrieKey>(map: &MerkleMap<K, Vec<u8>>) -> Option<NodeKind> {
    match map.root_link() {
        Link::Mem(node) => Some(node.kind()),
        _ => None,
    }
}

fn build<const N: usize>(entries: &BTreeMap<[u8; N], Vec<u8>>) -> MerkleMap<[u8; N], Vec<u8>> {
    entries.iter().fold(MerkleMap::new(), |map, (key, value)| {
        map.insert(key, value.clone(), &MemoryOnly, &mut Probe::new())
            .unwrap()
            .0
    })
}

/// Weight `W` exactly is one bucket, `W + 1` splits, and a branch whose
/// weight drops back to `W` (by a removal or by a replacement with a shorter
/// value) merges into one bucket again. Every state matches the reference.
#[test]
fn split_and_merge_exactly_at_the_threshold() {
    // 64 keys of 4 bytes, four under each first nibble, with 58-byte values
    // weigh 64 · (4 + 58 + 2) = 4,096 = W.
    let keys: Vec<[u8; 4]> = (0..64u8).map(|i| [i * 4, 0, 0, 0]).collect();
    let at_bound: BTreeMap<[u8; 4], Vec<u8>> = keys.iter().map(|k| (*k, vec![1; 58])).collect();
    assert_eq!(
        at_bound
            .iter()
            .map(|(k, v)| reference::weight(k, v))
            .sum::<u64>(),
        BUCKET_WEIGHT
    );
    let map = build(&at_bound);
    assert_eq!(root_kind(&map), Some(NodeKind::Bucket), "W stays a bucket");
    assert_eq!(map.root_hash(), reference::root(&byte_model(&at_bound)));

    // One more byte in one value: W + 1, a branch at the first nibble.
    let mut over = at_bound.clone();
    over.insert(keys[0], vec![1; 59]);
    let (grown, _) = map
        .insert(&keys[0], vec![1; 59], &MemoryOnly, &mut Probe::new())
        .unwrap();
    assert_eq!(root_kind(&grown), Some(NodeKind::Branch), "W + 1 splits");
    assert_eq!(grown.root_hash(), reference::root(&byte_model(&over)));
    assert_eq!(reference::path_shape(&byte_model(&over), &keys[0]).0, "bk");

    // Back to W by replacing the value: the branch merges, and the bucket is
    // the one built directly.
    let (shrunk, _) = grown
        .insert(&keys[0], vec![1; 58], &MemoryOnly, &mut Probe::new())
        .unwrap();
    assert_eq!(root_kind(&shrunk), Some(NodeKind::Bucket));
    assert_eq!(shrunk.root_hash(), map.root_hash());

    // W + 1 with one more entry, then back to W by removing another entry
    // of the same weight.
    let extra = [0x05, 0, 0, 0];
    let (grown, _) = map
        .insert(&extra, vec![1; 58], &MemoryOnly, &mut Probe::new())
        .unwrap();
    assert_eq!(root_kind(&grown), Some(NodeKind::Branch));
    let mut probe = Probe::new();
    let (merged, removed) = grown.remove(&keys[5], &MemoryOnly, &mut probe).unwrap();
    assert_eq!(removed, Some(vec![1; 58]));
    let mut model = at_bound.clone();
    model.insert(extra, vec![1; 58]);
    model.remove(&keys[5]);
    assert_eq!(root_kind(&merged), Some(NodeKind::Bucket));
    assert_eq!(merged.root_hash(), reference::root(&byte_model(&model)));
    // The removal examined the branch, the bucket of `keys[5]` and the 15
    // other children of the branch to merge them: 1 + 16.
    let children = model
        .keys()
        .map(|key| key[0] >> 4)
        .collect::<std::collections::BTreeSet<_>>()
        .len();
    assert_eq!(children, 16);
    assert_eq!(probe.nodes, 1 + children as u64);

    // A value crossing V changes its stored length from 64 to 32: weight
    // goes down although the value grew, and the branch merges.
    let mut model: BTreeMap<[u8; 4], Vec<u8>> = keys.iter().map(|k| (*k, vec![1; 58])).collect();
    model.insert(keys[1], vec![1; 64]);
    let map = build(&model);
    assert_eq!(root_kind(&map), Some(NodeKind::Branch), "W + 6");
    model.insert(keys[1], vec![2; 65]);
    let (merged, _) = map
        .insert(&keys[1], vec![2; 65], &MemoryOnly, &mut Probe::new())
        .unwrap();
    assert_eq!(root_kind(&merged), Some(NodeKind::Bucket), "W - 26");
    assert_eq!(merged.root_hash(), reference::root(&byte_model(&model)));
}

/// Keys sharing a long prefix: the split of a bucket recurses as long as a
/// child still weighs more than `W`, and removals merge back level by level.
#[test]
fn recursive_splits_and_merges_through_a_long_shared_prefix() {
    // Three keys of 1,400 bytes sharing 1,399 bytes, plus one key apart:
    // 4 · 1,403 = 5,612 > W, the three heavy keys alone 4,209 > W.
    let mut model = BTreeMap::new();
    let heavy = |last: u8| {
        let mut key = [0x5a; 1400];
        key[1399] = last;
        key
    };
    for last in [1, 2, 3] {
        model.insert(heavy(last), vec![last]);
    }
    let mut apart = [0x5a; 1400];
    apart[0] = 0x6a;
    model.insert(apart, vec![9]);
    let mut map = MerkleMap::<[u8; 1400], Vec<u8>>::new();
    for (key, value) in &model {
        map = map
            .insert(key, value.clone(), &MemoryOnly, &mut Probe::new())
            .unwrap()
            .0;
    }
    let bytes = byte_model(&model);
    assert_eq!(map.root_hash(), reference::root(&bytes));
    // Root branch at nibble 0 (5 vs 6), then an extension over the 2,798
    // nibbles the heavy keys share below it, a branch at their last nibble
    // and one-entry buckets.
    assert_eq!(reference::path_shape(&bytes, &heavy(1)).0, "bebk");
    let mut probe = Probe::new();
    map.get(&heavy(1), &MemoryOnly, &mut probe).unwrap();
    assert_eq!(probe.nodes, 4);
    // Removing heavy keys merges level by level back to one bucket.
    for last in [3, 2] {
        map = map
            .remove(&heavy(last), &MemoryOnly, &mut Probe::new())
            .unwrap()
            .0;
        model.remove(&heavy(last));
        assert_eq!(map.root_hash(), reference::root(&byte_model(&model)));
    }
    assert_eq!(root_kind(&map), Some(NodeKind::Bucket));
    assert_eq!(map.root_hash(), build(&model).root_hash());
}

/// Along a key set that parts from the zero key at every nibble, the path
/// has the reference's shape, a lookup visits exactly its nodes, and a
/// removal visits its path and the siblings its collapse or merge needs.
fn deep_path<const N: usize>(value_len: usize) {
    let keys = deep_keys::<N>();
    let value = vec![1; value_len];
    let mut map: MerkleMap<[u8; N], Vec<u8>> = MerkleMap::new();
    let mut model = BTreeMap::new();
    for key in &keys {
        map = map
            .insert(key, value.clone(), &MemoryOnly, &mut Probe::new())
            .unwrap()
            .0;
        model.insert(*key, value.clone());
    }
    let bytes = byte_model(&model);
    assert_eq!(map.root_hash(), reference::root(&bytes));
    let hashed = u64::from(value_len > INLINE_VALUE_MAX);
    for key in &keys {
        let (shape, _) = reference::path_shape(&bytes, key);
        let mut probe = Probe::new();
        map.get(key, &MemoryOnly, &mut probe).unwrap();
        assert_eq!(probe.nodes, shape.len() as u64 + hashed, "{shape}");
    }
}

/// Runs `test` on a thread with a large stack: hashing, staging, dropping
/// a tree and the reference construction recurse once per node on a path,
/// and the crafted paths here are hundreds to thousands of nodes deep.
pub(crate) fn deep(test: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(512 << 20)
        .spawn(test)
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn lookups_visit_exactly_the_reference_path() {
    deep(|| {
        deep_path::<1>(1);
        deep_path::<8>(40);
        deep_path::<33>(70);
        deep_path::<88>(1);
        deep_path::<300>(64);
    });
}

/// The path bound `2L + 1` is reached: with keys of 2,048 bytes two entries
/// weigh more than `W`, so the deep key set has a branch at every nibble of
/// the zero key, whose lookup visits 2L branches and its bucket.
#[test]
fn the_path_bound_is_reached_by_keys_longer_than_half_the_weight() {
    deep(|| {
        const N: usize = 2048;
        let keys = deep_keys::<N>();
        let mut map: MerkleMap<[u8; N], Vec<u8>> = MerkleMap::new();
        for key in keys.iter().rev() {
            map = map
                .insert(key, vec![1], &MemoryOnly, &mut Probe::new())
                .unwrap()
                .0;
        }
        let mut probe = Probe::new();
        assert_eq!(
            map.get(&keys[0], &MemoryOnly, &mut probe).unwrap(),
            Some(vec![1])
        );
        assert_eq!(probe.nodes, 2 * N as u64 + 1);
        // Removing the key that parts at the last nibble collapses the
        // deepest branch into the zero key's bucket: 2L + 1 + 1 visits.
        let mut probe = Probe::new();
        let (smaller, _) = map.remove(&keys[2 * N], &MemoryOnly, &mut probe).unwrap();
        assert_eq!(probe.nodes, 2 * N as u64 + 2);
        let mut probe = Probe::new();
        smaller.get(&keys[0], &MemoryOnly, &mut probe).unwrap();
        assert_eq!(probe.nodes, 2 * N as u64);
        let model: BTreeMap<Vec<u8>, Vec<u8>> =
            keys.iter().map(|key| (key.to_vec(), vec![1])).collect();
        assert_eq!(map.root_hash(), reference::root(&model));
    });
}

#[test]
fn an_empty_value_is_rejected_by_insert() {
    let mut probe = Probe::new();
    let empty: MerkleMap<[u8; 4], Vec<u8>> = MerkleMap::new();
    assert_eq!(
        empty
            .insert(b"abcd", Vec::new(), &MemoryOnly, &mut probe)
            .unwrap_err(),
        TrieError::EmptyValue
    );
    let (map, _) = empty
        .insert(b"abcd", vec![1], &MemoryOnly, &mut Probe::new())
        .unwrap();
    let root = map.root_hash();
    // Neither a new key nor an existing one takes an empty value, and the
    // map is unchanged and still hashes.
    for key in [b"abcd", b"efgh"] {
        assert_eq!(
            map.insert(key, Vec::new(), &MemoryOnly, &mut probe)
                .unwrap_err(),
            TrieError::EmptyValue
        );
    }
    assert_eq!(probe, Probe::new(), "rejected before any visit");
    assert_eq!(map.root_hash(), root);
    assert_eq!(
        map.get(b"abcd", &MemoryOnly, &mut Probe::new()).unwrap(),
        Some(vec![1])
    );
    // Rejected before anything is read: an unreadable root is not reached.
    let unreadable = MerkleMap::<[u8; 4], Vec<u8>>::from_root(B256::repeat_byte(1), 1).unwrap();
    assert_eq!(
        unreadable
            .insert(b"abcd", Vec::new(), &MemoryOnly, &mut Probe::new())
            .unwrap_err(),
        TrieError::EmptyValue
    );
}

#[test]
fn single_entries_and_the_whole_map_in_one_bucket() {
    let mut probe = Probe::new();
    // One short entry: the root is a bucket shorter than 32 bytes, hashed
    // anyway because a root is always referenced by hash.
    let map: MerkleMap<[u8; 2], Vec<u8>> = MerkleMap::new()
        .insert(&[0xab, 0xcd], vec![1], &MemoryOnly, &mut probe)
        .unwrap()
        .0;
    let model = BTreeMap::from([(vec![0xab, 0xcd], vec![1])]);
    assert_eq!(map.root_hash(), reference::root(&model));
    let mut encoding = Vec::new();
    match map.root_link() {
        Link::Mem(node) => node.encode(&mut encoding),
        other => panic!("unexpected root {other:?}"),
    }
    assert_eq!(encoding, [0xc7, 0x83, 0x20, 0xab, 0xcd, 0xc2, 0x20, 0x01]);
    assert_eq!(map.root_hash(), alloy_primitives::keccak256(&encoding));

    // Small maps are one bucket: every lookup visits the root alone.
    let mut map: MerkleMap<[u8; 1], Vec<u8>> = MerkleMap::new();
    let mut model = BTreeMap::new();
    for key in [0x01u8, 0x02, 0x13, 0xf0] {
        map = map
            .insert(&[key], vec![key], &MemoryOnly, &mut probe)
            .unwrap()
            .0;
        model.insert(vec![key], vec![key]);
    }
    assert_eq!(map.root_hash(), reference::root(&model));
    assert_eq!(root_kind(&map), Some(NodeKind::Bucket));
    for key in [0x01u8, 0x02, 0x13, 0xf0, 0x55] {
        let mut probe = Probe::new();
        map.get(&[key], &MemoryOnly, &mut probe).unwrap();
        assert_eq!(probe.nodes, 1);
    }
}

#[test]
fn from_root_validates_the_handle() {
    let empty = MerkleMap::<[u8; 4], Vec<u8>>::from_root(EMPTY_ROOT_HASH, 0).unwrap();
    assert!(empty.root_link().is_empty());
    assert_eq!(
        MerkleMap::<[u8; 4], Vec<u8>>::from_root(EMPTY_ROOT_HASH, 3).unwrap_err(),
        TrieError::InvalidHandle {
            root: EMPTY_ROOT_HASH,
            len: 3
        }
    );
    let other = B256::repeat_byte(7);
    assert!(MerkleMap::<[u8; 4], Vec<u8>>::from_root(other, 0).is_err());
    let stored = MerkleMap::<[u8; 4], Vec<u8>>::from_root(other, 2).unwrap();
    assert_eq!(stored.root_hash(), other);
    assert_eq!(stored.len(), 2);
}

#[test]
fn same_root_follows_the_contents() {
    let mut probe = Probe::new();
    let first: MerkleMap<u64, Vec<u8>> = MerkleMap::new()
        .insert(&7, vec![1], &MemoryOnly, &mut probe)
        .unwrap()
        .0;
    let (second, _) = first.insert(&7, vec![2], &MemoryOnly, &mut probe).unwrap();
    assert!(!first.same_root(&second));
    let (third, _) = second.insert(&7, vec![1], &MemoryOnly, &mut probe).unwrap();
    assert!(third.same_root(&first), "same contents, same root");
}

#[test]
fn u64_keys_iterate_in_numeric_order() {
    let mut probe = Probe::new();
    let mut map: MerkleMap<u64, Vec<u8>> = MerkleMap::new();
    for key in [300u64, 2, 1 << 40, 70_000, 1] {
        map = map
            .insert(&key, vec![1], &MemoryOnly, &mut probe)
            .unwrap()
            .0;
    }
    let keys: Vec<u64> = map
        .iter(&MemoryOnly)
        .map(|entry| entry.unwrap().0)
        .collect();
    assert_eq!(keys, [1, 2, 300, 70_000, 1 << 40]);
}
