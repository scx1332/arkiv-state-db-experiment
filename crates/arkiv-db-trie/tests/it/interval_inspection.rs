//! Interval traces: which nodes the strict verifier visited, how each was
//! reached, and every entry of every bucket it saw, over hand-derived
//! layout-3 shapes.

use crate::support::{inspect_closed, walk_closed};
use alloy_primitives::keccak256;
use arkiv_db_trie::{
    EMPTY_ROOT_HASH, IntervalDecision, KeyRange, MAX_INTERVAL_TRACE_NODES, MemoryOnly, MerkleMap,
    NodeKind, PathChild, PathSource, Probe, ProofError,
};

fn map<const N: usize>(
    entries: impl IntoIterator<Item = ([u8; N], Vec<u8>)>,
) -> MerkleMap<[u8; N], Vec<u8>> {
    entries
        .into_iter()
        .fold(MerkleMap::new(), |map, (key, value)| {
            map.insert(&key, value, &MemoryOnly, &mut Probe::new())
                .unwrap()
                .0
        })
}

fn proof<const N: usize>(
    map: &MerkleMap<[u8; N], Vec<u8>>,
    lower: &[u8; N],
    upper: &[u8; N],
) -> Vec<Vec<u8>> {
    map.interval_proof(&KeyRange::closed(lower, upper), &MemoryOnly)
        .collect::<Result<_, _>>()
        .unwrap()
}

/// Groups of 22 keys `[g, j]` (`j` in `0..22`) with 64-byte values, for each
/// first byte `g` in `09 0a 0f 14 15`: 1,496 bytes a group. Slot 0 of the
/// root (three groups, 4,488) is a branch over a bucket per group, slot 1
/// (two groups, 2,992) one bucket.
fn groups() -> MerkleMap<[u8; 2], Vec<u8>> {
    map([0x09u8, 0x0a, 0x0f, 0x14, 0x15]
        .into_iter()
        .flat_map(|group| (0..22u8).map(move |low| ([group, low], vec![group; 64]))))
}

#[test]
fn branch_trace_distinguishes_open_opaque_and_authenticated_empty_slots() {
    let map = groups();
    let (lower, upper) = ([0x0a, 0], [0x13, 0xff]);
    let proof = proof(&map, &lower, &upper);
    let (entries, trace) = inspect_closed(map.root_hash(), &lower, &upper, &proof, 200).unwrap();
    let expected: Vec<_> = [0x0au8, 0x0f]
        .into_iter()
        .flat_map(|group| (0..22u8).map(move |low| (vec![group, low], vec![group; 64])))
        .collect();
    assert_eq!(entries, expected);
    assert_eq!(
        walk_closed(map.root_hash(), &lower, &upper, &proof, 200).unwrap(),
        entries
    );
    assert_eq!(trace.nodes.len(), 5);
    assert_eq!(trace.nodes[0].prefix, Vec::<u8>::new());
    assert_eq!(trace.nodes[0].parent_index, None);
    assert_eq!(trace.nodes[0].path_node.source, PathSource::Root);
    assert_eq!(trace.nodes[0].path_node.weight, Some(5 * 22 * 68));
    assert_eq!(
        trace.nodes[0].child_decisions[..2],
        [IntervalDecision::Open; 2]
    );

    let low = &trace.nodes[1];
    assert_eq!(low.path_node.kind, NodeKind::Branch);
    assert_eq!(low.parent_index, Some(0));
    assert_eq!(low.parent_slot, Some(0));
    assert_eq!(low.prefix, [0]);
    assert_eq!(low.child_decisions[9], IntervalDecision::Outside);
    assert!(matches!(low.path_node.children[9], PathChild::Hash(_)));
    for slot in 11..=14 {
        assert_eq!(low.child_decisions[slot], IntervalDecision::Empty);
        assert_eq!(low.path_node.children[slot], PathChild::Empty);
    }
    assert_eq!(low.child_decisions[10], IntervalDecision::Open);
    assert_eq!(low.child_decisions[15], IntervalDecision::Open);
    let bucket = &trace.nodes[2];
    assert_eq!(bucket.path_node.kind, NodeKind::Bucket);
    assert_eq!(bucket.parent_index, Some(1));
    assert_eq!(bucket.parent_slot, Some(10));
    assert_eq!(bucket.prefix, [0, 10]);
    assert_eq!(bucket.entries.len(), 22);
    assert_eq!(bucket.entries[0].key, vec![0x0a, 0]);
    assert_eq!(bucket.entries[0].value, Some(vec![0x0a; 64]));
    assert!(bucket.entries.iter().all(|entry| entry.included));

    let high = &trace.nodes[4];
    assert_eq!(high.path_node.kind, NodeKind::Bucket);
    assert_eq!(high.parent_index, Some(0));
    assert_eq!(high.parent_slot, Some(1));
    assert_eq!(high.prefix, [1]);
    assert_eq!(high.entries.len(), 44);
    assert!(high.entries.iter().all(|entry| !entry.included));
    for (index, node) in trace.nodes.iter().enumerate() {
        assert_eq!(node.path_node.proof_index, index);
        assert_eq!(node.path_node.rlp, proof[index]);
        assert_eq!(node.path_node.hash, keccak256(&proof[index]));
        assert_eq!(node.path_node.depth, node.prefix.len());
        assert_eq!(node.path_node.selected_nibble, None);
    }
}

/// Three keys of 2,100 bytes parting at their last byte's high nibble: an
/// extension (the root), a branch by hash, the first key's bucket by hash
/// (a 40-byte value) and the other two buckets inline in the branch.
#[test]
fn inline_visits_keep_their_supplied_ancestor_after_a_hashed_sibling() {
    let key = |last: u8| {
        let mut key = [0x77; 2100];
        key[2099] = last;
        key
    };
    let map = map([
        (key(0x10), vec![1; 40]),
        (key(0x20), vec![2]),
        (key(0x30), vec![3]),
    ]);
    let proof = proof(&map, &[0; 2100], &[0xff; 2100]);
    assert_eq!(proof.len(), 3);
    let (entries, trace) =
        inspect_closed(map.root_hash(), &[0; 2100], &[0xff; 2100], &proof, 4).unwrap();
    assert_eq!(entries.len(), 3);
    assert_eq!(trace.nodes.len(), 5);
    assert_eq!(trace.nodes[0].path_node.kind, NodeKind::Extension);
    assert_eq!(trace.nodes[1].path_node.kind, NodeKind::Branch);
    assert_eq!(trace.nodes[1].path_node.source, PathSource::Hash);
    assert_eq!(trace.nodes[2].path_node.source, PathSource::Hash);
    assert_eq!(trace.nodes[2].path_node.proof_index, 2);
    for (index, node) in trace.nodes.iter().enumerate().skip(3) {
        assert_eq!(node.path_node.source, PathSource::Inline);
        assert_eq!(node.path_node.proof_index, 1, "the branch, not its sibling");
        assert_eq!(node.path_node.hash, keccak256(&node.path_node.rlp));
        let parent_index = node.parent_index.unwrap();
        assert!(parent_index < index);
        let parent = &trace.nodes[parent_index];
        assert_eq!(
            parent.path_node.children[usize::from(node.parent_slot.unwrap())],
            PathChild::Inline(node.path_node.rlp.clone())
        );
        assert_eq!(parent_index, 1);
    }
}

#[test]
fn extension_edges_record_prefixes_and_outside_decisions() {
    // Two keys of 2,100 bytes sharing their first byte weigh 4,206: an
    // extension over `a a`, a branch and two one-entry buckets.
    let key = |second: u8| {
        let mut key = [0; 2100];
        key[0] = 0xaa;
        key[1] = second;
        key
    };
    let map = map([(key(0x10), vec![1]), (key(0x20), vec![2])]);
    let mut lower = [0; 2100];
    lower[0] = 0xab;
    let outside_proof = proof(&map, &lower, &[0xff; 2100]);
    assert_eq!(outside_proof.len(), 1);
    let (entries, outside) =
        inspect_closed(map.root_hash(), &lower, &[0xff; 2100], &outside_proof, 0).unwrap();
    assert!(entries.is_empty());
    assert_eq!(outside.nodes.len(), 1);
    assert_eq!(outside.nodes[0].path_node.kind, NodeKind::Extension);
    assert_eq!(outside.nodes[0].path_node.compressed_path, [10, 10]);
    assert_eq!(
        outside.nodes[0].child_decisions,
        [IntervalDecision::Outside]
    );
    assert!(matches!(
        outside.nodes[0].path_node.children[0],
        PathChild::Hash(_)
    ));

    let all_proof = proof(&map, &[0; 2100], &[0xff; 2100]);
    let (_, all) =
        inspect_closed(map.root_hash(), &[0; 2100], &[0xff; 2100], &all_proof, 2).unwrap();
    assert_eq!(all.nodes[0].child_decisions, [IntervalDecision::Open]);
    assert_eq!(all.nodes[1].parent_index, Some(0));
    assert_eq!(all.nodes[1].parent_slot, None);
    assert_eq!(all.nodes[1].prefix, [10, 10]);
}

#[test]
fn a_visited_bucket_can_hold_entries_excluded_from_results() {
    let map = map([([0x10, 0], vec![1; 40]), ([0x20, 0], vec![2; 70])]);
    let witness = proof(&map, &[0x10, 1], &[0x11, 0]);
    // The bucket alone: no value object for an entry outside the interval.
    assert_eq!(witness.len(), 1);
    let (entries, trace) =
        inspect_closed(map.root_hash(), &[0x10, 1], &[0x11, 0], &witness, 0).unwrap();
    assert!(entries.is_empty());
    assert_eq!(trace.nodes.len(), 1);
    let bucket = &trace.nodes[0];
    assert_eq!(bucket.prefix, Vec::<u8>::new());
    assert_eq!(bucket.path_node.compressed_path, Vec::<u8>::new());
    assert_eq!(bucket.entries.len(), 2);
    assert_eq!(bucket.entries[0].key, vec![0x10, 0]);
    assert_eq!(bucket.entries[0].value, Some(vec![1; 40]));
    assert!(!bucket.entries[0].included);
    assert_eq!(bucket.entries[1].value, None);
    assert!(bucket.entries[1].value_hash.is_some());
    assert!(!bucket.entries[1].included);

    // In the interval, the value object follows the bucket.
    let witness = proof(&map, &[0x20, 0], &[0x20, 0]);
    assert_eq!(witness.len(), 2);
    let (entries, trace) =
        inspect_closed(map.root_hash(), &[0x20, 0], &[0x20, 0], &witness, 1).unwrap();
    assert_eq!(entries, vec![(vec![0x20, 0], vec![2; 70])]);
    assert_eq!(trace.nodes[0].entries[1].value_index, Some(1));
}

#[test]
fn empty_and_reversed_intervals_have_no_visited_nodes() {
    let nodes: Vec<Vec<u8>> = Vec::new();
    for (root, lower, upper) in [(EMPTY_ROOT_HASH, [0], [255]), (keccak256([]), [255], [0])] {
        let (entries, trace) = inspect_closed(root, &lower, &upper, &nodes, 0).unwrap();
        assert!(entries.is_empty());
        assert!(trace.nodes.is_empty());
        assert_eq!(
            inspect_closed(root, &lower, &upper, &[vec![0xc0]], 0),
            Err(ProofError::TrailingNodes { index: 0 })
        );
    }
}

#[test]
fn inspected_witnesses_reject_missing_reordered_mutated_and_trailing_nodes() {
    let map = groups();
    let (lower, upper) = ([0x0a, 0], [0x13, 0xff]);
    let proof = proof(&map, &lower, &upper);
    for omitted in 0..proof.len() {
        let mut incomplete = proof.clone();
        incomplete.remove(omitted);
        assert!(inspect_closed(map.root_hash(), &lower, &upper, &incomplete, 200).is_err());
    }
    let mut reordered = proof.clone();
    reordered.swap(2, 3);
    assert!(matches!(
        inspect_closed(map.root_hash(), &lower, &upper, &reordered, 200),
        Err(ProofError::HashMismatch { index: 2 })
    ));
    let mut trailing = proof.clone();
    trailing.push(vec![0xc0]);
    assert_eq!(
        inspect_closed(map.root_hash(), &lower, &upper, &trailing, 200),
        Err(ProofError::TrailingNodes { index: proof.len() })
    );
    let mut mutated = proof.clone();
    mutated[2][0] ^= 1;
    assert!(inspect_closed(map.root_hash(), &lower, &upper, &mutated, 200).is_err());
    assert_eq!(
        inspect_closed(map.root_hash(), &lower, &upper, &proof, 1),
        Err(ProofError::EntryLimitExceeded)
    );
    assert!(matches!(
        inspect_closed(
            map.root_hash(),
            &lower,
            &upper,
            &proof[..proof.len() - 1],
            200
        ),
        Err(ProofError::Incomplete { .. })
    ));
}

#[test]
fn inspection_trace_limit_rejects_instead_of_truncating_an_otherwise_valid_walk() {
    // Nodes and entries count toward the trace limit: as many entries as
    // the limit allows, plus the nodes holding them, exceed it.
    let count = MAX_INTERVAL_TRACE_NODES;
    let map = map((0..count).map(|key| ((key as u32).to_be_bytes(), vec![1])));
    let lower = [0; 4];
    let upper = [255; 4];
    let proof = proof(&map, &lower, &upper);
    assert_eq!(
        walk_closed(map.root_hash(), &lower, &upper, &proof, count)
            .unwrap()
            .len(),
        count
    );
    assert_eq!(
        inspect_closed(map.root_hash(), &lower, &upper, &proof, count),
        Err(ProofError::EntryLimitExceeded)
    );
}
