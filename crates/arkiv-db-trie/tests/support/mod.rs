//! Shared test support: a seeded generator, the independent reference
//! construction and closed-interval wrappers for the interval verifier.
//!
//! `reference` builds state layout 3 from a sorted list of entries, written
//! from the text of `docs/proposals/2026-11-29-state-layout-3.md` ("Leaf
//! buckets") with its own RLP, hex-prefix, weight and shape code. It shares
//! nothing with the crate under test except the two parameters of the
//! layout, `W` ([`BUCKET_WEIGHT`]) and `V` ([`INLINE_VALUE_MAX`]), which are
//! read from the crate so that tuning `W` is one change.
//! (`alloy_trie::HashBuilder` builds the Ethereum trie of state layout 2 and
//! is no oracle for layout 3.)

#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};

use alloy_primitives::{B256, keccak256};
use alloy_trie::EMPTY_ROOT_HASH;
use arkiv_db_trie::{
    BUCKET_WEIGHT, INLINE_VALUE_MAX, IntervalEntries, IntervalLimits, KeyRange, Locator,
    ProofError, StagedObject, VerifiedInterval,
};

/// SplitMix64: small, seeded and deterministic.
pub struct Rng(pub u64);

impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    pub fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound as u64) as usize
    }

    pub fn bytes(&mut self, len: usize) -> Vec<u8> {
        (0..len).map(|_| self.next() as u8).collect()
    }

    /// Between `min` and `min + spread - 1` random bytes.
    pub fn some_bytes(&mut self, min: usize, spread: usize) -> Vec<u8> {
        let len = min + self.below(spread);
        self.bytes(len)
    }

    /// A value of 1 to `max` random bytes (values are never empty).
    pub fn value(&mut self, max: usize) -> Vec<u8> {
        let len = 1 + self.below(max);
        self.bytes(len)
    }

    /// A key of `N` bytes, each below `alphabet`: a small alphabet makes
    /// keys share long prefixes and exercises extensions and deep paths.
    pub fn key<const N: usize>(&mut self, alphabet: u8) -> [u8; N] {
        let mut key = [0u8; N];
        for byte in &mut key {
            *byte = (self.next() % u64::from(alphabet)) as u8;
        }
        key
    }

    pub fn shuffle<T>(&mut self, items: &mut [T]) {
        for index in (1..items.len()).rev() {
            let other = self.below(index + 1);
            items.swap(index, other);
        }
    }
}

/// An independent construction of state layout 3 over sorted entries.
///
/// The shape rule, from the proposal: the node at a position holds the
/// entries whose keys share the position's nibbles; one entry, or entries
/// whose weight (key length + stored value length + 2, the stored length
/// being the value's when it is at most `V` bytes, else 32) is at most `W`,
/// are a bucket; otherwise the node is a branch at the first nibble where
/// the keys differ, with an extension above it when they share more.
pub mod reference {
    use super::*;

    const W: u64 = BUCKET_WEIGHT;
    const V: usize = INLINE_VALUE_MAX;

    fn length_prefix(offset: u8, len: usize) -> Vec<u8> {
        if len < 56 {
            return vec![offset + len as u8];
        }
        let be = len.to_be_bytes();
        let skip = be.iter().take_while(|byte| **byte == 0).count();
        let mut out = vec![offset + 55 + (be.len() - skip) as u8];
        out.extend_from_slice(&be[skip..]);
        out
    }

    /// RLP string (yellow paper appendix B).
    pub fn string(bytes: &[u8]) -> Vec<u8> {
        if bytes.len() == 1 && bytes[0] < 0x80 {
            return bytes.to_vec();
        }
        let mut out = length_prefix(0x80, bytes.len());
        out.extend_from_slice(bytes);
        out
    }

    /// RLP list of already encoded items.
    pub fn list(items: &[Vec<u8>]) -> Vec<u8> {
        let payload: Vec<u8> = items.concat();
        let mut out = length_prefix(0xc0, payload.len());
        out.extend_from_slice(&payload);
        out
    }

    /// RLP scalar: big-endian without leading zeros.
    pub fn integer(value: u64) -> Vec<u8> {
        let be = value.to_be_bytes();
        let skip = be.iter().take_while(|byte| **byte == 0).count();
        string(&be[skip..])
    }

    /// Hex-prefix encoding (yellow paper appendix C): flag 2 (bucket paths
    /// and entries with inline values) or 0 (extension paths and entries
    /// whose value is held by hash), plus one when the path is odd.
    pub fn compact(nibbles: &[u8], two: bool) -> Vec<u8> {
        let flag = if two { 2 } else { 0 };
        let mut out = Vec::new();
        let rest = if nibbles.len() % 2 == 1 {
            out.push(((flag + 1) << 4) | nibbles[0]);
            &nibbles[1..]
        } else {
            out.push(flag << 4);
            nibbles
        };
        for pair in rest.chunks(2) {
            out.push((pair[0] << 4) | pair[1]);
        }
        out
    }

    pub fn unpack(bytes: &[u8]) -> Vec<u8> {
        bytes
            .iter()
            .flat_map(|byte| [byte >> 4, byte & 15])
            .collect()
    }

    /// A value object: the value as an RLP string.
    pub fn value_object(value: &[u8]) -> Vec<u8> {
        string(value)
    }

    /// The weight of one entry.
    pub fn weight(key: &[u8], value: &[u8]) -> u64 {
        let stored = if value.len() <= V { value.len() } else { 32 };
        (key.len() + stored + 2) as u64
    }

    /// A child reference: the encoding if under 32 bytes, else its hash;
    /// a hashed child is an object of its own and is added to `objects`.
    fn reference(encoding: Vec<u8>, objects: &mut BTreeMap<B256, Vec<u8>>) -> Vec<u8> {
        if encoding.len() < 32 {
            encoding
        } else {
            let id = keccak256(&encoding);
            objects.insert(id, encoding);
            string(id.as_slice())
        }
    }

    /// One entry as a stored map holds it.
    struct Leaf<'a> {
        key: &'a [u8],
        path: Vec<u8>,
        value: &'a [u8],
    }

    type Objects = BTreeMap<B256, Vec<u8>>;

    fn total(leaves: &[Leaf<'_>]) -> u64 {
        leaves.iter().map(|leaf| weight(leaf.key, leaf.value)).sum()
    }

    fn is_bucket(leaves: &[Leaf<'_>]) -> bool {
        leaves.len() == 1 || total(leaves) <= W
    }

    /// The nibbles the paths of `leaves` (sorted) share from `depth` on.
    fn shared(leaves: &[Leaf<'_>], depth: usize) -> usize {
        let first = &leaves[0].path[depth..];
        let last = &leaves[leaves.len() - 1].path[depth..];
        first
            .iter()
            .zip(last)
            .take_while(|(left, right)| left == right)
            .count()
    }

    /// The bucket of `leaves` at `depth`.
    fn bucket(leaves: &[Leaf<'_>], depth: usize, objects: &mut Objects) -> Vec<u8> {
        let at = depth + shared(leaves, depth);
        let mut items = Vec::new();
        for leaf in leaves {
            let rest = &leaf.path[at..];
            if leaf.value.len() <= V {
                items.push(string(&compact(rest, true)));
                items.push(string(leaf.value));
            } else {
                let object = value_object(leaf.value);
                let id = keccak256(&object);
                objects.insert(id, object);
                items.push(string(&compact(rest, false)));
                items.push(string(id.as_slice()));
            }
        }
        list(&[
            string(&compact(&leaves[0].path[depth..at], true)),
            list(&items),
        ])
    }

    /// The branch whose children are the groups of `leaves` by the nibble
    /// at `depth`.
    fn branch(leaves: &[Leaf<'_>], depth: usize, objects: &mut Objects) -> Vec<u8> {
        let mut items = Vec::new();
        for nibble in 0..16u8 {
            // Sorted paths that share `depth` nibbles group by the next one.
            let start = leaves.partition_point(|leaf| leaf.path[depth] < nibble);
            let end = leaves.partition_point(|leaf| leaf.path[depth] <= nibble);
            let group = &leaves[start..end];
            items.push(if group.is_empty() {
                string(&[])
            } else {
                let child = node(group, depth + 1, objects);
                reference(child, objects)
            });
        }
        items.push(integer(total(leaves)));
        list(&items)
    }

    /// The encoding of the node holding `leaves` (sorted, sharing their
    /// first `depth` nibbles); adds every object below it to `objects`.
    fn node(leaves: &[Leaf<'_>], depth: usize, objects: &mut Objects) -> Vec<u8> {
        if is_bucket(leaves) {
            return bucket(leaves, depth, objects);
        }
        let shared = shared(leaves, depth);
        let below = branch(leaves, depth + shared, objects);
        if shared == 0 {
            return below;
        }
        list(&[
            string(&compact(&leaves[0].path[depth..depth + shared], false)),
            reference(below, objects),
        ])
    }

    /// The leaves whose path has `nibble` at `depth`.
    fn select<'s, 'a>(leaves: &'s [Leaf<'a>], depth: usize, nibble: u8) -> &'s [Leaf<'a>] {
        let start = leaves.partition_point(|leaf| leaf.path[depth] < nibble);
        let end = leaves.partition_point(|leaf| leaf.path[depth] <= nibble);
        &leaves[start..end]
    }

    fn leaves(entries: &BTreeMap<Vec<u8>, Vec<u8>>) -> Vec<Leaf<'_>> {
        entries
            .iter()
            .map(|(key, value)| Leaf {
                key,
                path: unpack(key),
                value,
            })
            .collect()
    }

    /// The root hash of the trie of `entries`.
    pub fn root(entries: &BTreeMap<Vec<u8>, Vec<u8>>) -> B256 {
        if entries.is_empty() {
            return EMPTY_ROOT_HASH;
        }
        keccak256(node(&leaves(entries), 0, &mut BTreeMap::new()))
    }

    /// The objects a store holds for the trie of `entries`, by id: the
    /// root, whatever its size, every node of 32 bytes or more and every
    /// value object.
    pub fn object_bytes(entries: &BTreeMap<Vec<u8>, Vec<u8>>) -> BTreeMap<B256, Vec<u8>> {
        let mut objects = BTreeMap::new();
        if !entries.is_empty() {
            let root = node(&leaves(entries), 0, &mut objects);
            objects.insert(keccak256(&root), root);
        }
        objects
    }

    /// The ids of [`object_bytes`].
    pub fn objects(entries: &BTreeMap<Vec<u8>, Vec<u8>>) -> BTreeSet<B256> {
        object_bytes(entries).into_keys().collect()
    }

    /// The node kinds on the path from the root to the bucket of `key` (or
    /// to where `key` leaves the trie): `'b'` branch, `'e'` extension, `'k'`
    /// bucket, with the number of entries of the bucket.
    pub fn path_shape(entries: &BTreeMap<Vec<u8>, Vec<u8>>, key: &[u8]) -> (String, usize) {
        let key = unpack(key);
        let all = leaves(entries);
        let mut group = all.as_slice();
        let mut depth = 0;
        let mut shape = String::new();
        while !group.is_empty() {
            if is_bucket(group) {
                shape.push('k');
                return (shape, group.len());
            }
            let shared = shared(group, depth);
            if shared > 0 {
                shape.push('e');
                if key.get(depth..depth + shared) != Some(&group[0].path[depth..depth + shared]) {
                    break;
                }
                depth += shared;
            }
            shape.push('b');
            let Some(&nibble) = key.get(depth) else {
                break;
            };
            group = select(group, depth, nibble);
            depth += 1;
        }
        (shape, 0)
    }

    /// The point proof of `key`: the root node and every node of 32 bytes
    /// or more on its path, then, when `key` is present with a value of more
    /// than `V` bytes, its value object.
    pub fn proof(entries: &BTreeMap<Vec<u8>, Vec<u8>>, key: &[u8]) -> Vec<Vec<u8>> {
        let key = unpack(key);
        let all = leaves(entries);
        let mut group = all.as_slice();
        let mut proof = Vec::new();
        let mut depth = 0;
        let mut root = true;
        fn push(proof: &mut Vec<Vec<u8>>, encoding: Vec<u8>, root: &mut bool) {
            if *root || encoding.len() >= 32 {
                proof.push(encoding);
            }
            *root = false;
        }
        while !group.is_empty() {
            if is_bucket(group) {
                push(
                    &mut proof,
                    bucket(group, depth, &mut BTreeMap::new()),
                    &mut root,
                );
                if let Some(leaf) = group.iter().find(|leaf| leaf.path == key)
                    && leaf.value.len() > V
                {
                    proof.push(value_object(leaf.value));
                }
                break;
            }
            let shared = shared(group, depth);
            if shared > 0 {
                push(
                    &mut proof,
                    node(group, depth, &mut BTreeMap::new()),
                    &mut root,
                );
                // A key leaving or ending inside the shared path is absent.
                if key.get(depth..depth + shared) != Some(&group[0].path[depth..depth + shared]) {
                    break;
                }
                depth += shared;
            }
            push(
                &mut proof,
                branch(group, depth, &mut BTreeMap::new()),
                &mut root,
            );
            // A key ending at this branch is absent (branches hold no value).
            let Some(&nibble) = key.get(depth) else {
                break;
            };
            group = select(group, depth, nibble);
            depth += 1;
        }
        proof
    }

    /// The complete interval witness of the trie of `entries` (every key),
    /// in depth-first key order: the root and every node of 32 bytes or
    /// more, each bucket followed by the value objects of its entries held
    /// by hash, in key order.
    pub fn witness(entries: &BTreeMap<Vec<u8>, Vec<u8>>) -> Vec<Vec<u8>> {
        fn push(out: &mut Vec<Vec<u8>>, encoding: Vec<u8>, root: bool) {
            if root || encoding.len() >= 32 {
                out.push(encoding);
            }
        }
        fn visit(leaves: &[Leaf<'_>], depth: usize, root: bool, out: &mut Vec<Vec<u8>>) {
            push(out, node(leaves, depth, &mut BTreeMap::new()), root);
            if is_bucket(leaves) {
                for leaf in leaves.iter().filter(|leaf| leaf.value.len() > V) {
                    out.push(value_object(leaf.value));
                }
                return;
            }
            let shared = shared(leaves, depth);
            let depth = depth + shared;
            if shared > 0 {
                // The extension's branch.
                push(out, branch(leaves, depth, &mut BTreeMap::new()), false);
            }
            for nibble in 0..16 {
                let group = select(leaves, depth, nibble);
                if !group.is_empty() {
                    visit(group, depth + 1, false, out);
                }
            }
        }
        let mut out = Vec::new();
        if !entries.is_empty() {
            visit(&leaves(entries), 0, true, &mut out);
        }
        out
    }
}

/// Staged objects with their locators replaced by what they name: each as
/// `(id, canonical bytes, ids it references in stored-form order)`, sorted.
/// Two constructions that write the same objects with the same references
/// agree on this whatever locators they handed out. `outside` names the
/// ids of committed objects the staged ones reference.
pub fn resolved(
    objects: &[StagedObject],
    outside: &BTreeMap<Locator, B256>,
) -> Vec<(B256, Vec<u8>, Vec<B256>)> {
    let ids: BTreeMap<Locator, B256> = objects
        .iter()
        .map(|object| (object.locator, object.id))
        .collect();
    let mut out: Vec<_> = objects
        .iter()
        .map(|object| {
            let named = object
                .locators()
                .into_iter()
                .map(|locator| {
                    *ids.get(&locator)
                        .or_else(|| outside.get(&locator))
                        .unwrap_or_else(|| panic!("locator {locator} names nothing"))
                })
                .collect();
            (object.id, object.canonical().to_vec(), named)
        })
        .collect();
    out.sort();
    out
}

/// The canonical objects of a staging walk by id (the reference
/// construction's view, which shares equal objects).
pub fn canonical_objects(objects: &[StagedObject]) -> BTreeMap<B256, Vec<u8>> {
    objects
        .iter()
        .map(|object| (object.id, object.canonical().to_vec()))
        .collect()
}

/// Converts a model with array keys into the byte-keyed form the oracles take.
pub fn byte_model<const N: usize>(
    model: &BTreeMap<[u8; N], Vec<u8>>,
) -> BTreeMap<Vec<u8>, Vec<u8>> {
    model
        .iter()
        .map(|(key, value)| (key.to_vec(), value.clone()))
        .collect()
}

/// `2·N + 1` keys that part from the all-zero key at every nibble: key `0`
/// is all zeros and key `j + 1` is zero except nibble `j`, which is one, so
/// key `j + 1` leaves the zero key's path at depth `j`. There is a branch
/// at depth `j` when the `2·N + 1 − j` keys below it weigh more than `W`.
pub fn deep_keys<const N: usize>() -> Vec<[u8; N]> {
    let mut keys = vec![[0u8; N]];
    for nibble in 0..2 * N {
        let mut key = [0u8; N];
        key[nibble / 2] = if nibble % 2 == 0 { 0x10 } else { 0x01 };
        keys.push(key);
    }
    keys
}

/// The key set that makes one insert create the most nodes, for keys of
/// `N` bytes whose entries all weigh `e` with `W/16 < e ≤ W/15`:
///
/// - side keys `j` for every nibble `j < 2N − 1`, zero except nibble `j`,
///   which is one, so the zero key's path has a branch at each of those
///   depths (more than 16 entries weigh more than `W` below each);
/// - spine keys `s` for `s` in `0..16`, zero except the last nibble, which
///   is `s`.
///
/// Returns `(side keys, spine keys)`. Fifteen spine keys weigh at most `W`
/// and are one bucket at depth `2N − 1`; the sixteenth splits it into a
/// branch with sixteen one-entry buckets.
pub fn spine_keys<const N: usize>() -> (Vec<[u8; N]>, Vec<[u8; N]>) {
    let mut side = Vec::new();
    for nibble in 0..2 * N - 1 {
        let mut key = [0u8; N];
        key[nibble / 2] = if nibble % 2 == 0 { 0x10 } else { 0x01 };
        side.push(key);
    }
    let spine = (0..16u8)
        .map(|last| {
            let mut key = [0u8; N];
            key[N - 1] = last;
            key
        })
        .collect();
    (side, spine)
}

/// [`arkiv_db_trie::walk_interval`] over the closed interval
/// `[lower, upper]`, with keys of at most 4,096 bytes.
pub fn walk_closed<N: AsRef<[u8]>>(
    root: arkiv_db_trie::ObjectId,
    lower: &[u8],
    upper: &[u8],
    nodes: &[N],
    max_entries: usize,
) -> Result<IntervalEntries, ProofError> {
    arkiv_db_trie::walk_interval(
        root,
        &KeyRange::closed(lower, upper),
        nodes,
        IntervalLimits {
            max_entries,
            max_key_len: 4096,
        },
    )
}

/// [`arkiv_db_trie::inspect_interval`] with the arguments of
/// [`walk_closed`].
pub fn inspect_closed<N: AsRef<[u8]>>(
    root: arkiv_db_trie::ObjectId,
    lower: &[u8],
    upper: &[u8],
    nodes: &[N],
    max_entries: usize,
) -> Result<(IntervalEntries, VerifiedInterval), ProofError> {
    arkiv_db_trie::inspect_interval(
        root,
        &KeyRange::closed(lower, upper),
        nodes,
        IntervalLimits {
            max_entries,
            max_key_len: 4096,
        },
    )
}
