//! Point proofs and the strict verifier `walk`.
//!
//! Generated proofs are compared with the reference construction in
//! `support`, for every key length. `walk` must return the model's answer
//! for every honest proof, and under mutation, forged buckets,
//! self-consistent adversarial tries and garbage it must neither panic nor
//! return another value. (`alloy_trie::proof::verify_proof` verifies
//! Ethereum tries and reads no bucket; the forgeries it accepted in state
//! layout 2 are kept here as cases `walk` must reject.) A key of the wrong
//! length is a caller error `walk` cannot detect; it is never proven
//! included.

use std::collections::BTreeMap;

use crate::support::{Rng, byte_model, reference};
use alloy_primitives::{B256, keccak256};
use arkiv_db_trie::{
    EMPTY_ROOT_HASH, IntervalLimits, KeyRange, MemoryOnly, MerkleMap, Probe, ProofError, walk,
    walk_interval,
};

type Map<const N: usize> = MerkleMap<[u8; N], Vec<u8>>;

fn build<const N: usize>(entries: &BTreeMap<[u8; N], Vec<u8>>) -> Map<N> {
    let mut map = Map::<N>::new();
    for (key, value) in entries {
        map = map
            .insert(key, value.clone(), &MemoryOnly, &mut Probe::new())
            .unwrap()
            .0;
    }
    map
}

fn random_entries<const N: usize>(
    rng: &mut Rng,
    count: usize,
    alphabet: u8,
    max_value: usize,
) -> BTreeMap<[u8; N], Vec<u8>> {
    (0..count)
        .map(|_| (rng.key::<N>(alphabet), rng.value(max_value)))
        .collect()
}

fn prove<const N: usize>(map: &Map<N>, key: &[u8; N]) -> Vec<Vec<u8>> {
    map.prove(key, &MemoryOnly, &mut Probe::new()).unwrap()
}

/// Keys to prove: some present, some absent.
fn probe_keys<const N: usize>(
    rng: &mut Rng,
    entries: &BTreeMap<[u8; N], Vec<u8>>,
    alphabet: u8,
) -> Vec<[u8; N]> {
    let mut keys: Vec<_> = entries.keys().take(12).copied().collect();
    let step = (entries.len() / 12).max(1);
    keys.extend(entries.keys().step_by(step).take(12).copied());
    keys.extend((0..12).map(|_| rng.key::<N>(alphabet)));
    keys
}

/// Checks generated proofs against the reference and verifies them.
fn honest_proofs<const N: usize>(seed: u64, rounds: usize) {
    let mut rng = Rng(seed);
    for round in 0..rounds {
        let alphabet = [2u8, 3, 16, 255][round % 4];
        let count = [0, 1, 2, 5, 40, 200, 1500][round % 7];
        let entries = random_entries::<N>(&mut rng, count, alphabet, 100);
        let map = build(&entries);
        let root = map.root_hash();
        let model = byte_model(&entries);
        for key in probe_keys(&mut rng, &entries, alphabet) {
            let proof = prove(&map, &key);
            assert_eq!(proof, reference::proof(&model, &key), "proof of {key:?}");
            assert_eq!(walk(root, &key, &proof), Ok(entries.get(&key).cloned()));
        }
    }
}

#[test]
fn proofs_match_the_reference() {
    honest_proofs::<1>(1, 21);
    honest_proofs::<2>(2, 21);
    honest_proofs::<8>(3, 21);
    honest_proofs::<21>(4, 21);
    honest_proofs::<32>(5, 21);
    honest_proofs::<33>(6, 14);
    honest_proofs::<88>(7, 14);
}

#[test]
fn empty_and_single_entry_maps() {
    let key = [9u8; 8];
    let empty = Map::<8>::new();
    assert!(prove(&empty, &key).is_empty());
    assert_eq!(walk(EMPTY_ROOT_HASH, &key, &[] as &[Vec<u8>]), Ok(None));
    // keccak256(0x80) is the empty root, but the empty map has no nodes.
    assert_eq!(keccak256([0x80]), EMPTY_ROOT_HASH);
    assert_eq!(
        walk(EMPTY_ROOT_HASH, &key, &[vec![0x80]]),
        Err(ProofError::NodesForEmptyRoot)
    );
    assert_eq!(
        walk(B256::repeat_byte(1), &key, &[] as &[Vec<u8>]),
        Err(ProofError::Incomplete { index: 0 })
    );

    // One short entry: the root is a bucket of 15 bytes, still referenced
    // by its hash. Its proof is that bucket, for the key and for any other.
    let entries = BTreeMap::from([([1u8; 8], vec![0x2a])]);
    let map = build(&entries);
    let root = map.root_hash();
    let proof = prove(&map, &[1; 8]);
    assert_eq!(proof.len(), 1);
    assert!(proof[0].len() < 32);
    assert_eq!(keccak256(&proof[0]), root);
    assert_eq!(walk(root, &[1; 8], &proof), Ok(Some(vec![0x2a])));
    assert_eq!(prove(&map, &[2; 8]), proof);
    assert_eq!(walk(root, &[2; 8], &proof), Ok(None));

    // One entry whose value is held by hash: the bucket, then the value
    // object; an absent key's proof is the bucket alone.
    let entries = BTreeMap::from([([1u8; 8], vec![0x2b; 100])]);
    let map = build(&entries);
    let root = map.root_hash();
    let proof = prove(&map, &[1; 8]);
    assert_eq!(proof.len(), 2);
    assert_eq!(proof[1], reference::value_object(&[0x2b; 100]));
    assert_eq!(walk(root, &[1; 8], &proof), Ok(Some(vec![0x2b; 100])));
    assert_eq!(prove(&map, &[2; 8]), proof[..1]);
    assert_eq!(walk(root, &[2; 8], &proof[..1]), Ok(None));
    // The value object of a present key is required; for an absent key it
    // is an extra item.
    assert_eq!(
        walk(root, &[1; 8], &proof[..1]),
        Err(ProofError::Incomplete { index: 1 })
    );
    assert_eq!(
        walk(root, &[2; 8], &proof),
        Err(ProofError::TrailingNodes { index: 1 })
    );
}

/// Keys have variable length and branches hold no values, so `walk`
/// accepts any byte string: a key that ends inside the trie's paths, or that
/// extends a stored key, is proven absent. Pinned here: such a key is never
/// proven included, and a proof for another key never verifies for it
/// unless that proof also proves its absence.
#[test]
fn prefix_related_keys_are_proven_absent_never_included() {
    // Hand-derived shape: 600 keys of 8 bytes, under first nibbles 1 to 3
    // only, with 40-byte values weigh 30,000 bytes: a root branch over
    // three slots, each a branch again (200 entries) over buckets.
    let key = |first: u8, rest: u16| {
        let mut key = [0u8; 8];
        key[0] = first;
        key[6..].copy_from_slice(&rest.to_be_bytes());
        key
    };
    let entries: BTreeMap<[u8; 8], Vec<u8>> = (0..600u16)
        .map(|i| (key(0x10 * (1 + (i % 3) as u8), i), vec![i as u8; 40]))
        .collect();
    let map = build(&entries);
    let root = map.root_hash();
    let present = prove(&map, &key(0x10, 0));
    let absent = prove(&map, &key(0xf0, 0));
    assert_eq!(absent.len(), 1);
    assert_eq!(walk(root, &key(0x10, 0), &present), Ok(Some(vec![0; 40])));
    assert_eq!(walk(root, &key(0xf0, 0), &absent), Ok(None));
    // Slot 15 of the root branch is empty: absence at any length.
    assert_eq!(walk(root, &[0xf0], &absent), Ok(None));
    assert_eq!(walk(root, &[0xf0; 9], &absent), Ok(None));
    // The empty key ends at the root branch.
    assert_eq!(walk(root, &[], &absent), Ok(None));
    let (_, trace) = arkiv_db_trie::inspect_path(root, &[], &absent).unwrap();
    assert_eq!(trace.terminal, arkiv_db_trie::PathTerminal::KeyEndsAtBranch);

    // Random maps: a present key cut short or extended with zeros follows
    // the key's own path until it runs out (absence, or trailing items
    // when the key's proof continues) or reaches the key's bucket, which
    // does not hold it (absence). Never a value.
    let mut rng = Rng(21);
    for round in 0..40 {
        let count = [1, 2, 5, 40, 200, 1000][round % 6];
        let alphabet = [2u8, 16, 255][round % 3];
        let entries = random_entries::<8>(&mut rng, count, alphabet, 100);
        let map = build(&entries);
        let root = map.root_hash();
        for key in probe_keys(&mut rng, &entries, alphabet) {
            let proof = prove(&map, &key);
            for len in (0..=12).filter(|&len| len != 8) {
                let mut other = key.to_vec();
                other.resize(len, 0);
                let result = walk(root, &other, &proof);
                assert!(
                    matches!(
                        result,
                        Ok(None)
                            | Err(ProofError::TrailingNodes { .. } | ProofError::Incomplete { .. })
                    ),
                    "{result:?}"
                );
            }
        }
    }
}

/// A map whose proofs have several hash-referenced nodes and end, for
/// present keys, with a value object.
fn deep_map() -> (BTreeMap<[u8; 32], Vec<u8>>, Map<32>) {
    let mut rng = Rng(40);
    let entries = random_entries::<32>(&mut rng, 3000, 255, 1);
    let entries = entries
        .into_keys()
        .enumerate()
        .map(|(i, key)| (key, vec![i as u8; if i % 2 == 0 { 30 } else { 90 }]))
        .collect();
    let map = build(&entries);
    (entries, map)
}

/// Layout 2's first forgery against a lenient verifier: a prefix of an
/// inclusion proof read as absence. Every cut is `Incomplete`, including
/// the cut that drops only the value object.
#[test]
fn truncated_proofs_are_incomplete_never_absence() {
    let (entries, map) = deep_map();
    let root = map.root_hash();
    let mut checked = 0;
    for (key, value) in entries.iter().take(40) {
        let proof = prove(&map, key);
        assert!(proof.len() >= 2, "3,000 keys give hashed inner nodes");
        assert_eq!(walk(root, key, &proof), Ok(Some(value.clone())));
        for cut in 1..proof.len() {
            assert_eq!(
                walk(root, key, &proof[..cut]),
                Err(ProofError::Incomplete { index: cut })
            );
            checked += 1;
        }
    }
    assert!(checked >= 80);
}

/// Layout 2's second forgery: a node appended after the terminal, which a
/// lenient verifier follows when the stored value is its reference. Here a
/// value that is the hash reference of a bucket holding a forged value, and
/// an appended value object for an inline value, are both trailing items.
#[test]
fn items_after_the_terminal_are_rejected() {
    let (mut entries, _) = deep_map();
    let key = [0x77u8; 32];
    let forged_value = vec![0xf0; 40];
    let forged_node = reference::list(&[
        reference::string(&reference::compact(&[], true)),
        reference::list(&[
            reference::string(&reference::compact(&[], true)),
            reference::string(&forged_value),
        ]),
    ]);
    let mut stored = vec![0xa0];
    stored.extend_from_slice(keccak256(&forged_node).as_slice());
    entries.insert(key, stored.clone());
    let map = build(&entries);
    let root = map.root_hash();
    let honest = prove(&map, &key);
    assert_eq!(walk(root, &key, &honest), Ok(Some(stored)));
    let mut forged = honest.clone();
    forged.push(forged_node);
    assert_eq!(
        walk(root, &key, &forged),
        Err(ProofError::TrailingNodes {
            index: honest.len()
        })
    );
    let mut forged = honest.clone();
    forged.push(reference::value_object(&[1; 70]));
    assert_eq!(
        walk(root, &key, &forged),
        Err(ProofError::TrailingNodes {
            index: honest.len()
        })
    );
}

/// Layout 2's third forgery: the proof cut before the last item, claiming
/// the reference as the value. In layout 3 the last item of an inclusion
/// with a value held by hash is the value object; without it, the walk is
/// `Incomplete`, and the hash in the bucket is never returned as the value.
#[test]
fn a_value_reference_is_never_the_value() {
    let (entries, map) = deep_map();
    let root = map.root_hash();
    let (key, value) = entries.iter().find(|(_, value)| value.len() > 64).unwrap();
    let honest = prove(&map, key);
    assert_eq!(honest.last().unwrap(), &reference::value_object(value));
    let cut = &honest[..honest.len() - 1];
    assert_eq!(
        walk(root, key, cut),
        Err(ProofError::Incomplete {
            index: honest.len() - 1
        })
    );
    // Another value object in its place does not match the bucket's hash.
    let mut swapped = honest.clone();
    *swapped.last_mut().unwrap() = reference::value_object(&[0x55; 90]);
    assert_eq!(
        walk(root, key, &swapped),
        Err(ProofError::HashMismatch {
            index: honest.len() - 1
        })
    );
}

/// The inline children (items that are RLP lists) of an encoded node,
/// including those inside a bucket's entry list.
fn inline_children(node: &[u8]) -> Vec<Vec<u8>> {
    let mut rest = node;
    let Ok(header) = alloy_rlp::Header::decode(&mut rest) else {
        return Vec::new();
    };
    if !header.list {
        return Vec::new();
    }
    let mut children = Vec::new();
    while !rest.is_empty() {
        let start = rest;
        let Ok(item) = alloy_rlp::Header::decode(&mut rest) else {
            break;
        };
        rest = &rest[item.payload_length..];
        let bytes = &start[..start.len() - rest.len()];
        if item.list && bytes.len() < 32 {
            children.push(bytes.to_vec());
        }
    }
    children
}

/// Every mutation of an honest proof must be rejected or, for the classes
/// where that is possible, give the honest answer; none may panic.
fn mutations<const N: usize>(seed: u64, maps: usize, alphabet: u8, max_value: usize) {
    let mut rng = Rng(seed);
    let mut rejected = 0u64;
    for _ in 0..maps {
        let count = 1 + rng.below(1500);
        let entries = random_entries::<N>(&mut rng, count, alphabet, max_value);
        let map = build(&entries);
        let root = map.root_hash();
        let other_version = {
            let (key, value) = (rng.key::<N>(alphabet), rng.value(max_value));
            map.insert(&key, value, &MemoryOnly, &mut Probe::new())
                .unwrap()
                .0
        };
        let keys = probe_keys(&mut rng, &entries, alphabet);
        for key in &keys {
            let honest = prove(&map, key);
            let expected = entries.get(key).cloned();
            assert_eq!(walk(root, key, &honest), Ok(expected.clone()));
            let mut reject = |proof: &[Vec<u8>], what: &str| {
                let outcome = walk(root, key, proof);
                assert!(outcome.is_err(), "{what} accepted: {outcome:?}");
                rejected += 1;
            };

            // Bit flips anywhere in any item.
            for _ in 0..8 {
                let mut proof = honest.clone();
                let node = rng.below(proof.len());
                let byte = rng.below(proof[node].len());
                proof[node][byte] ^= 1 << rng.below(8);
                reject(&proof, "bit flip");
            }
            // Truncation of the item list at every depth, and of item bytes.
            for cut in 0..honest.len() {
                assert_eq!(
                    walk(root, key, &honest[..cut]),
                    Err(ProofError::Incomplete { index: cut })
                );
                let mut proof = honest.clone();
                let keep = rng.below(proof[cut].len());
                proof[cut].truncate(keep);
                reject(&proof, "truncated item");
            }
            // Reordering, duplication, extra items.
            if honest.len() >= 2 {
                let mut proof = honest.clone();
                let (left, right) = (rng.below(proof.len()), rng.below(proof.len()));
                if left != right {
                    proof.swap(left, right);
                    reject(&proof, "reordered");
                }
                proof = honest.clone();
                proof.reverse();
                reject(&proof, "reversed");
            }
            for position in 0..=honest.len() {
                let mut proof = honest.clone();
                let copy = proof[rng.below(proof.len())].clone();
                proof.insert(position, copy);
                reject(&proof, "duplicated");
            }
            let other = keys[rng.below(keys.len())];
            let mut proof = honest.clone();
            proof.extend(prove(&map, &other).into_iter().skip(1));
            if proof.len() > honest.len() {
                reject(&proof, "extra honest items");
            }
            let mut proof = honest.clone();
            proof.push(rng.some_bytes(1, 80));
            reject(&proof, "extra garbage");
            // Inline nodes supplied separately.
            for (index, node) in honest.iter().enumerate() {
                for child in inline_children(node) {
                    let mut proof = honest.clone();
                    proof.insert(index + 1, child.clone());
                    reject(&proof, "separate inline node");
                    let mut proof = honest.clone();
                    proof.push(child);
                    reject(&proof, "trailing inline node");
                }
            }
            // A wrong root, and the proof from another version of the map.
            assert_eq!(
                walk(B256::from_slice(&rng.bytes(32)), key, &honest),
                Err(ProofError::RootMismatch)
            );
            let stale = other_version
                .prove(key, &MemoryOnly, &mut Probe::new())
                .unwrap();
            if stale != honest {
                reject(&stale, "proof for another root");
            }
            // A proof of another key: rejected, or the true answer for
            // that other key (proofs of neighbors can coincide).
            let other = keys[rng.below(keys.len())];
            match walk(root, &other, &honest) {
                Ok(value) => assert_eq!(value, entries.get(&other).cloned()),
                Err(_) => rejected += 1,
            }
        }
    }
    assert!(rejected > 1000, "only {rejected} rejections");
}

#[test]
fn mutated_proofs_are_rejected() {
    mutations::<8>(50, 6, 3, 100);
    mutations::<8>(51, 6, 255, 8);
    mutations::<2>(52, 6, 255, 3);
    mutations::<33>(53, 4, 2, 100);
    mutations::<88>(54, 3, 255, 60);
}

/// Replaces `old` by `new` everywhere in `node` (a hash reference).
fn replace_reference(node: &mut [u8], old: &[u8; 32], new: &[u8; 32]) -> bool {
    let mut replaced = false;
    for start in 0..node.len().saturating_sub(31) {
        if &node[start..start + 32] == old {
            node[start..start + 32].copy_from_slice(new);
            replaced = true;
        }
    }
    replaced
}

/// Replaces the node at `target` of a proof and repairs every hash
/// reference above it, returning the root of the forged trie: the adversary
/// controls the whole trie and publishes its root.
fn rehash(proof: &mut [Vec<u8>], target: usize, node: Vec<u8>) -> B256 {
    let mut old: [u8; 32] = keccak256(&proof[target]).0;
    proof[target] = node;
    for index in (0..target).rev() {
        let child: [u8; 32] = keccak256(&proof[index + 1]).0;
        let original: [u8; 32] = keccak256(&proof[index]).0;
        if !replace_reference(&mut proof[index], &old, &child) {
            break;
        }
        old = original;
    }
    keccak256(&proof[0])
}

/// The parts of an encoded bucket: its shared path and its entries as
/// `(hex-prefix rest, value item payload)`.
type Parts = (Vec<u8>, Vec<(Vec<u8>, Vec<u8>)>);

fn parts(bucket: &[u8]) -> Parts {
    let items = |bytes: &[u8]| {
        let mut rest = alloy_rlp::Header::decode_bytes(&mut &bytes[..], true).unwrap();
        let mut out = Vec::new();
        while !rest.is_empty() {
            let start = rest;
            let header = alloy_rlp::Header::decode(&mut rest).unwrap();
            rest = &rest[header.payload_length..];
            out.push(start[..start.len() - rest.len()].to_vec());
        }
        out
    };
    let payload = |item: &[u8]| {
        alloy_rlp::Header::decode_bytes(&mut &item[..], false)
            .unwrap()
            .to_vec()
    };
    let outer = items(bucket);
    let shared = payload(&outer[0]);
    let entries = items(&outer[1])
        .chunks(2)
        .map(|pair| (payload(&pair[0]), payload(&pair[1])))
        .collect();
    (shared, entries)
}

fn assemble((shared, entries): &Parts) -> Vec<u8> {
    use reference::{list, string};
    let mut items = Vec::new();
    for (path, value) in entries {
        items.push(string(path));
        items.push(string(value));
    }
    list(&[string(shared), list(&items)])
}

/// Forged buckets on the path of a present key whose value is held by hash,
/// under the trusted root (every change is a hash mismatch) and under a root
/// the adversary recomputes (non-canonical buckets are invalid; a
/// canonical forgery proves only what its own bytes say).
#[test]
fn forged_buckets_are_rejected() {
    let (entries, map) = deep_map();
    let root = map.root_hash();
    let (key, value) = entries
        .iter()
        .find(|(key, value)| {
            value.len() > 64 && {
                let proof = prove(&map, key);
                proof.len() >= 3 && parts(&proof[proof.len() - 2]).1.len() >= 3
            }
        })
        .unwrap();
    let honest = prove(&map, key);
    let at = honest.len() - 2;
    let bucket = parts(&honest[at]);
    let entry = bucket
        .1
        .iter()
        .position(|(_, held)| held == keccak256(&honest[at + 1]).as_slice())
        .unwrap();
    let forge = |edit: &dyn Fn(&mut Parts)| {
        let mut forged = bucket.clone();
        edit(&mut forged);
        let mut proof = honest.clone();
        let forged_root = rehash(&mut proof, at, assemble(&forged));
        (proof, forged_root)
    };
    // The forged bucket changes the hashes up to the root: under the
    // trusted root the walk stops at once; under the forged root, at the
    // bucket, for the stated reason.
    let invalid = |proof: &[Vec<u8>], forged_root: B256, expected: &str| {
        assert_eq!(walk(root, key, proof), Err(ProofError::RootMismatch));
        match walk(forged_root, key, proof) {
            Err(ProofError::InvalidNode { index, reason }) => {
                assert_eq!((index, reason), (at, expected));
            }
            other => panic!("{expected}: {other:?}"),
        }
    };
    let other = (entry + 1) % bucket.1.len();

    // Entries reordered, an entry repeated.
    let (proof, forged_root) = forge(&|parts| parts.1.swap(entry, other));
    invalid(&proof, forged_root, "bucket entries out of order");
    let (proof, forged_root) = forge(&|parts| {
        let copy = parts.1[entry].clone();
        parts.1.insert(entry, copy);
    });
    invalid(&proof, forged_root, "bucket repeats a key");
    // A wrong shared path: shortened by one nibble pushed into every rest
    // (the keys stay the same), or, when it is empty, one nibble longer (the
    // keys gain a nibble and end inside a byte).
    let (proof, forged_root) = forge(&|parts| {
        let shared = unhex(&parts.0);
        match shared.split_first() {
            Some((first, rest)) => {
                parts.0 = hex(rest, true);
                for (path, _) in &mut parts.1 {
                    let mut longer = vec![*first];
                    longer.extend(unhex(path));
                    *path = hex(&longer, path[0] >> 4 >= 2);
                }
            }
            None => parts.0 = hex(&[0], true),
        }
    });
    if unhex(&bucket.0).is_empty() {
        invalid(&proof, forged_root, "bucket key ends inside a byte");
    } else {
        invalid(&proof, forged_root, "bucket shared path is not the longest");
    }
    // The key's entry alone, keeping its rest below the old shared path:
    // one entry's shared path must be its whole key.
    let (proof, forged_root) = forge(&|parts| {
        let kept = parts.1[entry].clone();
        parts.1 = vec![kept];
    });
    invalid(&proof, forged_root, "bucket shared path is not the longest");
    // An inline value over 64 bytes.
    let (proof, forged_root) = forge(&|parts| {
        let (path, value) = &mut parts.1[other];
        *path = hex(&unhex(path), true);
        *value = vec![1; 65];
    });
    invalid(&proof, forged_root, "inline value over 64 bytes");

    // Canonical forgeries: another entry removed, or one added, or the
    // value object of another key named. Under the trusted root, a hash
    // mismatch; under the forged root, the walk follows the forged bytes
    // and reports exactly what they hold.
    let (proof, forged_root) = forge(&|parts| {
        parts.1.remove(other);
    });
    assert_eq!(walk(root, key, &proof), Err(ProofError::RootMismatch));
    assert_eq!(walk(forged_root, key, &proof), Ok(Some(value.clone())));
    let (proof, forged_root) = forge(&|parts| {
        parts.1.remove(entry);
    });
    assert_eq!(walk(root, key, &proof), Err(ProofError::RootMismatch));
    assert_eq!(
        walk(forged_root, key, &proof),
        Err(ProofError::TrailingNodes { index: at + 1 })
    );
    assert_eq!(walk(forged_root, key, &proof[..=at]), Ok(None));
    // The value object no longer matching the bucket's hash.
    let mut proof = honest.clone();
    proof[at + 1] = reference::value_object(&[0x44; 90]);
    assert_eq!(
        walk(root, key, &proof),
        Err(ProofError::HashMismatch { index: at + 1 })
    );
    // A value object of 64 bytes or less, under a hash that matches it.
    let short = reference::value_object(&[0x44; 64]);
    let (mut proof, forged_root) = forge(&|parts| {
        parts.1[entry].1 = keccak256(&short).to_vec();
    });
    proof[at + 1] = short;
    assert_eq!(
        walk(forged_root, key, &proof),
        Err(ProofError::InvalidNode {
            index: at + 1,
            reason: "value object of 64 bytes or less"
        })
    );
}

/// Hex-prefix nibbles of an entry's path bytes.
fn unhex(path: &[u8]) -> Vec<u8> {
    let nibbles = reference::unpack(path);
    if nibbles[0] & 1 == 1 {
        nibbles[1..].to_vec()
    } else {
        nibbles[2..].to_vec()
    }
}

fn hex(nibbles: &[u8], inline: bool) -> Vec<u8> {
    reference::compact(nibbles, inline)
}

/// The same forgeries inside a complete interval witness: every change
/// under the trusted root, and every non-canonical bucket under a forged
/// root, is rejected.
#[test]
fn forged_buckets_in_intervals_are_rejected() {
    let (entries, map) = deep_map();
    let root = map.root_hash();
    let keys: Vec<_> = entries.keys().copied().collect();
    let range = KeyRange::closed(&keys[100], &keys[400]);
    let honest: Vec<Vec<u8>> = map
        .interval_proof(&range, &MemoryOnly)
        .collect::<Result<_, _>>()
        .unwrap();
    let limits = IntervalLimits {
        max_entries: 1000,
        max_key_len: 32,
    };
    let expected: Vec<_> = entries
        .iter()
        .filter(|(key, _)| range.contains(key.as_slice()))
        .map(|(key, value)| (key.to_vec(), value.clone()))
        .collect();
    assert_eq!(walk_interval(root, &range, &honest, limits), Ok(expected));
    // Value objects follow their buckets; buckets are the nodes whose
    // second item is a list.
    let buckets: Vec<usize> = (0..honest.len())
        .filter(|index| parts_try(&honest[*index]).is_some())
        .collect();
    assert!(buckets.len() >= 2);
    let mut checked = 0;
    for &at in &buckets {
        let bucket = parts_try(&honest[at]).unwrap();
        if bucket.1.len() < 2 {
            continue;
        }
        for edit in 0..3 {
            let mut forged = bucket.clone();
            match edit {
                0 => forged.1.swap(0, 1),
                1 => {
                    let copy = forged.1[0].clone();
                    forged.1.insert(0, copy);
                }
                _ => {
                    forged.1.remove(0);
                }
            }
            let mut proof = honest.clone();
            proof[at] = assemble(&forged);
            assert!(walk_interval(root, &range, &proof, limits).is_err());
            checked += 1;
        }
        // A value object swapped for another.
        if let Some(object) = honest.get(at + 1).filter(|item| item[0] < 0xc0) {
            let mut proof = honest.clone();
            proof[at + 1] = reference::value_object(&vec![0x44; object.len()]);
            assert!(walk_interval(root, &range, &proof, limits).is_err());
            // Missing or duplicated.
            let mut proof = honest.clone();
            proof.remove(at + 1);
            assert!(walk_interval(root, &range, &proof, limits).is_err());
            let mut proof = honest.clone();
            proof.insert(at + 1, object.clone());
            assert!(walk_interval(root, &range, &proof, limits).is_err());
            checked += 1;
        }
    }
    assert!(checked >= 4);
}

/// The parts of `node` if it is a bucket: a list of two items whose first
/// is a path under flag 2 or 3.
fn parts_try(node: &[u8]) -> Option<Parts> {
    let mut rest = alloy_rlp::Header::decode_bytes(&mut &node[..], true).ok()?;
    let first = alloy_rlp::Header::decode_bytes(&mut rest, false).ok()?;
    let second = alloy_rlp::Header::decode(&mut &rest[..]).ok()?;
    let bucket = first.first().is_some_and(|flag| flag >> 4 >= 2)
        && second.list
        && rest.len() == second.length_with_payload();
    bucket.then(|| parts(node))
}

#[test]
fn adversarial_tries_and_garbage_never_panic() {
    let mut rng = Rng(60);
    let mut outcomes = [0u64; 3];
    for round in 0..1000 {
        let count = 1 + rng.below(600);
        let entries = random_entries::<8>(&mut rng, count, [2, 16, 255][round % 3], 100);
        let map = build(&entries);
        let key = match round % 2 {
            0 => *entries.keys().nth(rng.below(entries.len())).unwrap(),
            _ => rng.key::<8>(255),
        };
        let mut proof = prove(&map, &key);
        // Mutate one item's contents, then repair every hash reference
        // above it, so the walk decodes the mutated bytes: the adversary
        // controls the whole trie and publishes its root.
        let target = rng.below(proof.len());
        let mut node = proof[target].clone();
        match rng.below(4) {
            0 => {
                let at = rng.below(node.len());
                node[at] ^= 1 << rng.below(8);
            }
            1 => {
                let at = rng.below(node.len());
                node[at] = rng.next() as u8;
            }
            2 => node.truncate(rng.below(node.len())),
            _ => {
                let extra = rng.some_bytes(1, 4);
                let at = rng.below(node.len() + 1);
                node.splice(at..at, extra);
            }
        }
        let root = rehash(&mut proof, target, node);
        match walk(root, &key, &proof) {
            Ok(Some(_)) => outcomes[0] += 1,
            Ok(None) => outcomes[1] += 1,
            Err(_) => outcomes[2] += 1,
        }
        // Pure garbage under its own hash.
        let garbage: Vec<Vec<u8>> = (0..1 + rng.below(4))
            .map(|_| rng.some_bytes(0, 120))
            .collect();
        let _ = walk(keccak256(&garbage[0]), &key, &garbage);
        let _ = walk(keccak256(&garbage[0]), &[], &garbage);
    }
    // Many mutations break the encoding; the rest decode to other tries the
    // walk follows to a terminal. All three outcomes occur, so the walk did
    // run over adversarial node contents rather than stopping at a hash.
    assert!(outcomes.iter().all(|count| *count > 0), "{outcomes:?}");
}

#[test]
fn old_proofs_still_verify_after_later_updates() {
    let mut rng = Rng(70);
    let entries = random_entries::<21>(&mut rng, 800, 16, 100);
    let old = build(&entries);
    let old_root = old.root_hash();
    let key = *entries.keys().nth(10).unwrap();
    let old_proof = prove(&old, &key);
    let mut map = old.clone();
    for _ in 0..50 {
        let (other, value) = (rng.key::<21>(16), rng.value(100));
        map = map
            .insert(&other, value, &MemoryOnly, &mut Probe::new())
            .unwrap()
            .0;
    }
    map = map.remove(&key, &MemoryOnly, &mut Probe::new()).unwrap().0;
    assert_eq!(
        walk(old_root, &key, &old_proof),
        Ok(entries.get(&key).cloned())
    );
    assert_eq!(prove(&old, &key), old_proof, "the old handle still proves");
    assert_eq!(walk(map.root_hash(), &key, &prove(&map, &key)), Ok(None));
    assert_eq!(
        walk(map.root_hash(), &key, &old_proof),
        Err(ProofError::RootMismatch)
    );
}

#[test]
fn proof_generation_is_lazy_and_counted() {
    let (entries, map) = deep_map();
    for key in entries.keys().take(2) {
        let mut proof = map.proof(key, &MemoryOnly);
        assert_eq!(
            proof.probe().nodes,
            0,
            "nothing visited before the first item"
        );
        proof.next().unwrap().unwrap();
        assert_eq!(proof.probe().nodes, 1, "the root alone");
        let rest = proof.by_ref().count();
        let mut lookup = Probe::new();
        map.get(key, &MemoryOnly, &mut lookup).unwrap();
        // The generator visits exactly the lookup path (and its value).
        assert_eq!(proof.probe(), lookup);
        let mut probe = Probe::new();
        let nodes = map.prove(key, &MemoryOnly, &mut probe).unwrap();
        assert_eq!(nodes.len(), rest + 1);
        assert_eq!(probe, lookup);
    }
}

#[test]
fn inspected_paths_report_actual_inline_and_hash_nodes_and_all_absence_terminals() {
    use arkiv_db_trie::{EntryValue, NodeKind, PathChild, PathSource, PathTerminal, inspect_path};
    // Hand-derived shape: 224 keys `[h·16 + l, 0]` (h in 1..=14) with
    // 20-byte values and `[05, 50]` with one byte weigh 5,381: a root
    // branch over slot 0, a 7-byte bucket inline in it, and slots 1 to 14,
    // buckets of sixteen entries (384 bytes) referenced by hash.
    let mut model: BTreeMap<[u8; 2], Vec<u8>> = (1..=14u8)
        .flat_map(|high| (0..16u8).map(move |low| ([high << 4 | low, 0], vec![high; 20])))
        .collect();
    model.insert([0x05, 0x50], vec![b'x']);
    let map = build(&model);
    let root = map.root_hash();
    let proof = prove(&map, &[0x05, 0x50]);
    assert_eq!(proof.len(), 1);
    let (value, trace) = inspect_path(root, &[0x05, 0x50], &proof).unwrap();
    assert_eq!(value, Some(vec![b'x']));
    assert_eq!(trace.terminal, PathTerminal::Inclusion);
    assert_eq!(
        trace
            .nodes
            .iter()
            .map(|n| (n.kind, n.depth, n.source, n.proof_index))
            .collect::<Vec<_>>(),
        vec![
            (NodeKind::Branch, 0, PathSource::Root, 0),
            (NodeKind::Bucket, 1, PathSource::Inline, 0),
        ]
    );
    assert_eq!(trace.nodes[0].selected_nibble, Some(0));
    assert_eq!(trace.nodes[0].weight, Some(224 * 24 + 5));
    // [hp(550, 2) = 82 35 50, [hp((), 2) = 20, 'x']]
    let bucket = vec![0xc6, 0x82, 0x35, 0x50, 0xc2, 0x20, b'x'];
    assert_eq!(
        trace.nodes[0].children[0],
        PathChild::Inline(bucket.clone())
    );
    assert_eq!(trace.nodes[1].rlp, bucket);
    assert_eq!(trace.nodes[1].compressed_path, [5, 5, 0]);
    assert_eq!(
        trace.nodes[1].entries[0].value,
        EntryValue::Inline(vec![b'x'])
    );
    for (key, terminal) in [
        ([0xf0, 0x00], PathTerminal::EmptyBranchSlot),
        ([0x15, 0x01], PathTerminal::NotInBucket),
        ([0x05, 0x51], PathTerminal::NotInBucket),
    ] {
        let proof = prove(&map, &key);
        let (value, trace) = inspect_path(root, &key, &proof).unwrap();
        assert_eq!(value, None);
        assert_eq!(trace.terminal, terminal);
    }
    let (_, trace) = inspect_path(root, &[], &prove(&map, &[0xf0, 0])).unwrap();
    assert_eq!(trace.terminal, PathTerminal::KeyEndsAtBranch);
    let (_, trace) = inspect_path(EMPTY_ROOT_HASH, &[0; 2], &[] as &[Vec<u8>]).unwrap();
    assert!(trace.nodes.is_empty());
    assert_eq!(trace.terminal, PathTerminal::EmptyRoot);

    // Two keys of 2,100 bytes weigh 4,206: an extension over their shared
    // first byte, a branch, and one-entry buckets by hash.
    let long = |second: u8| {
        let mut key = [0u8; 2100];
        key[0] = 0x12;
        key[1] = second;
        key
    };
    let large = build(&BTreeMap::from([
        (long(0x30), vec![b'a'; 1]),
        (long(0x40), vec![b'b'; 1]),
    ]));
    let proof = prove(&large, &long(0x30));
    let (_, trace) = inspect_path(large.root_hash(), &long(0x30), &proof).unwrap();
    assert_eq!(
        trace
            .nodes
            .iter()
            .map(|n| (n.kind, n.source))
            .collect::<Vec<_>>(),
        vec![
            (NodeKind::Extension, PathSource::Root),
            (NodeKind::Branch, PathSource::Hash),
            (NodeKind::Bucket, PathSource::Hash),
        ]
    );
    for node in &trace.nodes {
        assert_eq!(node.rlp, proof[node.proof_index]);
        assert_eq!(node.hash, keccak256(&node.rlp));
    }
    let mut diverging = long(0x30);
    diverging[0] = 0x22;
    let proof = prove(&large, &diverging);
    let (_, trace) = inspect_path(large.root_hash(), &diverging, &proof).unwrap();
    assert_eq!(trace.terminal, PathTerminal::DivergentExtension);
    let proof = prove(&large, &long(0x30));
    for end in 0..proof.len() {
        assert!(inspect_path(large.root_hash(), &long(0x30), &proof[..end]).is_err());
    }
    let mut bad = proof.clone();
    bad.last_mut().unwrap()[2] ^= 1;
    assert!(inspect_path(large.root_hash(), &long(0x30), &bad).is_err());
    bad = proof.clone();
    bad.push(proof[0].clone());
    assert!(inspect_path(large.root_hash(), &long(0x30), &bad).is_err());
}
