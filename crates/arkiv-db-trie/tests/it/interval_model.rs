//! Independent interval results against a sorted-map model, including gaps,
//! with values held in buckets and as value objects.

use std::collections::BTreeMap;

use crate::support::{inspect_closed, walk_closed};
use arkiv_db_trie::{KeyRange, MemoryOnly, MerkleMap, Probe, ProofError};

fn check<const N: usize>(model: BTreeMap<[u8; N], Vec<u8>>, bounds: Vec<[u8; N]>) {
    let mut map = MerkleMap::<[u8; N], Vec<u8>>::new();
    for (key, value) in &model {
        map = map
            .insert(key, value.clone(), &MemoryOnly, &mut Probe::new())
            .unwrap()
            .0;
    }
    for lower in &bounds {
        for upper in &bounds {
            let expected: Vec<_> = model
                .iter()
                .filter(|(key, _)| *key >= lower && *key <= upper)
                .map(|(key, value)| (key.to_vec(), value.clone()))
                .collect();
            let proof: Vec<_> = map
                .interval_proof(&KeyRange::closed(lower, upper), &MemoryOnly)
                .collect::<Result<_, _>>()
                .unwrap();
            assert_eq!(
                walk_closed(map.root_hash(), lower, upper, &proof, model.len()).unwrap(),
                expected
            );
            let (inspected, trace) =
                inspect_closed(map.root_hash(), lower, upper, &proof, model.len()).unwrap();
            assert_eq!(inspected, expected);
            let included_entries: Vec<_> = trace
                .nodes
                .into_iter()
                .flat_map(|node| node.entries)
                .filter(|entry| entry.included)
                .map(|entry| (entry.key, entry.value.unwrap()))
                .collect();
            assert_eq!(included_entries, expected);
            if !expected.is_empty() {
                assert_eq!(
                    walk_closed(map.root_hash(), lower, upper, &proof, expected.len() - 1),
                    Err(ProofError::EntryLimitExceeded)
                );
            }
            // Removing an interior or boundary witness must never forge absence
            // or a partial successful answer, even for an honestly empty range.
            for omitted in 0..proof.len() {
                let mut incomplete = proof.clone();
                incomplete.remove(omitted);
                assert!(
                    walk_closed(map.root_hash(), lower, upper, &incomplete, model.len()).is_err()
                );
            }
            let mut extra = proof.clone();
            extra.push(vec![0xc0]);
            assert!(walk_closed(map.root_hash(), lower, upper, &extra, model.len()).is_err());
        }
    }
}

#[test]
fn intervals_match_sorted_model_for_inline_and_hashed_leaves() {
    let keys = [0, 1, 15, 16, 17, 31, 64, 127, 128, 254, 255];
    let bounds = [
        0, 1, 2, 14, 15, 16, 17, 18, 30, 31, 32, 63, 64, 65, 126, 127, 128, 129, 253, 254, 255,
    ];
    for value_size in [1, 40, 80] {
        check(
            keys.into_iter()
                .map(|key| ([key], vec![key; value_size]))
                .collect(),
            bounds.map(|n| [n]).to_vec(),
        );
    }
    check::<1>(BTreeMap::new(), bounds.map(|n| [n]).to_vec());
    check::<1>(
        BTreeMap::from([([17], vec![1])]),
        bounds.map(|n| [n]).to_vec(),
    );
}

#[test]
fn intervals_preserve_deep_prefix_boundaries() {
    let key = |prefix, tail| {
        let mut bytes = [prefix; 132];
        bytes[131] = tail;
        bytes
    };
    let model = [0, 7, 15, 16, 31, 127, 128, 255]
        .into_iter()
        .map(|tail| (key(42, tail), vec![tail; 40]))
        .chain([(key(41, 255), vec![41; 40]), (key(43, 0), vec![43; 40])])
        .collect();
    let mut bounds: Vec<_> = [0, 1, 7, 8, 15, 16, 17, 127, 128, 129, 255]
        .into_iter()
        .map(|tail| key(42, tail))
        .collect();
    bounds.extend([key(41, 255), key(43, 0), [0; 132], [255; 132]]);
    check(model, bounds);
}

#[test]
fn intervals_over_branches_and_buckets_match_the_model() {
    // Every one-byte key with values of 40 and 80 bytes weighs 256 · 43 or
    // 256 · 35 bytes: a root branch over sixteen buckets, with value
    // objects for the longer values.
    let bounds = [
        0, 1, 2, 14, 15, 16, 17, 18, 30, 31, 32, 63, 64, 65, 126, 127, 128, 129, 253, 254, 255,
    ];
    for value_size in [40, 80] {
        check(
            (0..=255u8)
                .filter(|key| key % 3 != 1)
                .map(|key| ([key], vec![key; value_size]))
                .collect(),
            bounds.map(|n| [n]).to_vec(),
        );
    }
}

#[test]
fn intervals_preserve_deep_prefix_boundaries_below_branches() {
    // Keys of 600 bytes: ten of them weigh more than `W`, so the shared
    // prefix is an extension above branches.
    let key = |prefix, tail| {
        let mut bytes = [prefix; 600];
        bytes[599] = tail;
        bytes
    };
    let model = [0, 7, 15, 16, 31, 127, 128, 255]
        .into_iter()
        .map(|tail| (key(42, tail), vec![tail; 40]))
        .chain([(key(41, 255), vec![41; 70]), (key(43, 0), vec![43; 40])])
        .collect();
    let mut bounds: Vec<_> = [0, 1, 7, 8, 15, 16, 17, 127, 128, 129, 255]
        .into_iter()
        .map(|tail| key(42, tail))
        .collect();
    bounds.extend([key(41, 255), key(43, 0), [0; 600], [255; 600]]);
    check(model, bounds);
}

/// The reference's complete witness (every key) is exactly what the
/// producer supplies for the unbounded interval, for small and large maps,
/// inline values and value objects, and buckets under extensions.
#[test]
fn the_reference_witness_of_every_key_is_the_complete_interval_proof() {
    use crate::support::{Rng, reference};
    use std::ops::Bound;
    let mut rng = Rng(0x5eed_1717);
    for (count, alphabet, max_value) in [
        (1, 255, 10),
        (5, 255, 100),
        (300, 255, 10),
        // Of 65,536 and 256 possible keys: long shared prefixes.
        (700, 4, 120),
        (2_000, 255, 40),
        (200, 2, 70),
    ] {
        let mut model = BTreeMap::new();
        let mut map = MerkleMap::<[u8; 8], Vec<u8>>::new();
        while model.len() < count {
            let key: [u8; 8] = rng.key(alphabet);
            let value = rng.value(max_value);
            model.insert(key.to_vec(), value.clone());
            map = map
                .insert(&key, value, &MemoryOnly, &mut Probe::new())
                .unwrap()
                .0;
        }
        let every = KeyRange::new(Bound::Unbounded, Bound::Unbounded);
        let proof: Vec<Vec<u8>> = map
            .interval_proof(&every, &MemoryOnly)
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(map.root_hash(), reference::root(&model));
        assert_eq!(proof, reference::witness(&model), "{count} entries");
    }
}
