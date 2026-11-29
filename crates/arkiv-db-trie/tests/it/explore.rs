//! The explorer reaches exactly the root-reachable nodes, by routes of
//! branch slots, extension steps and, inside a bucket, the nibbles that
//! select an entry.

use std::collections::BTreeMap;

use alloy_primitives::keccak256;
use arkiv_db_trie::{MemoryNodeStore, MemoryOnly, MerkleMap, NodeKind, Probe, Staged};

#[test]
fn root_reachable_walk_preserves_inline_edges_and_complete_keys() {
    // 640 keys under sixteen first nibbles with 64-byte values weigh more
    // than `W`: a root branch over buckets; one key under `f` alone, with a
    // one-byte value, is a bucket inline in the root; one value of 100
    // bytes is held by hash.
    let mut model = BTreeMap::new();
    for high in 0..15u8 {
        for low in 0..40u8 {
            model.insert([high << 4, low], vec![low; 64]);
        }
    }
    model.insert([0xf5, 0x55], vec![1]);
    model.insert([0x30, 0x77], vec![9; 100]);
    let mut map: MerkleMap<[u8; 2], Vec<u8>> = MerkleMap::new();
    for (key, value) in &model {
        map = map
            .insert(key, value.clone(), &MemoryOnly, &mut Probe::new())
            .unwrap()
            .0;
    }
    let mut store = MemoryNodeStore::new();
    let mut staged = Staged::new();
    map.stage(&mut staged);
    store.commit(&staged);
    let map: MerkleMap<[u8; 2], Vec<u8>> =
        MerkleMap::from_root(map.root_hash(), model.len() as u64).unwrap();
    let mut pending = vec![(vec![], map.root_hash())];
    let mut found = BTreeMap::new();
    let mut inline = 0;
    while let Some((path, hash)) = pending.pop() {
        let node = map.explore(&path, &store).unwrap().unwrap();
        assert_eq!(node.hash, hash);
        assert_eq!(keccak256(&node.rlp), hash);
        if node.kind == NodeKind::Bucket {
            // Select every entry by its route; values held by hash are read.
            for entry in &node.entries {
                let selected = map.explore(&entry.route, &store).unwrap().unwrap();
                assert_eq!(selected.hash, hash);
                assert_eq!(selected.key.as_ref(), Some(&entry.key));
                let value = selected.value.unwrap();
                if let Some(inline) = &entry.value {
                    assert_eq!(inline, &value);
                } else {
                    assert_eq!(value.len(), 100);
                    assert!(entry.value_hash.is_some());
                }
                found.insert(entry.key.clone(), value);
            }
        }
        for child in node.children {
            if let Some(hash) = child.hash {
                if let Some(bytes) = child.inline {
                    inline += 1;
                    assert_eq!(keccak256(bytes), hash)
                }
                let mut next = path.clone();
                next.push(child.slot);
                pending.push((next, hash));
            }
        }
    }
    let expected: BTreeMap<Vec<u8>, Vec<u8>> = model
        .iter()
        .map(|(key, value)| (key.to_vec(), value.clone()))
        .collect();
    assert_eq!(found, expected);
    assert!(inline > 0);
    // Invalid routes: a slot above 16, too long, an empty slot, nibbles
    // that select no entry.
    assert!(map.explore(&[17], &store).unwrap().is_none());
    assert!(map.explore(&[0; 5], &store).unwrap().is_none());
    assert!(map.explore(&[0, 9, 9], &store).unwrap().is_none());
    // A one-entry bucket is selected by the route that reaches it.
    let single = map.explore(&[15], &store).unwrap().unwrap();
    assert_eq!(single.key, Some(vec![0xf5, 0x55]));
    assert_eq!(single.value, Some(vec![1]));
    // The root branch reports its weight.
    let root = map.explore(&[], &store).unwrap().unwrap();
    assert_eq!(root.kind, NodeKind::Branch);
    assert_eq!(root.weight, Some(600 * 68 + 5 + (2 + 32 + 2)));
}
