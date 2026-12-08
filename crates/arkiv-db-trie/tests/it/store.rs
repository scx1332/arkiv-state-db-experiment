//! Stored links: staging, committing, reopening from a root and lazy,
//! fallible operation through a loader.
//!
//! The store is the `HashMap`-backed `MemoryNodeStore` with loaders written
//! here. Expected object sets (nodes and value objects) come from the
//! independent reference construction in `support`, and visit counts are
//! compared with the in-memory map, so they do not depend on what is cached.
//! Missing, corrupt and unreadable objects (value objects included) must
//! surface as errors, never as absent keys. The per-update creation bounds
//! are reached by the crafted spine key set. The last test hand-builds
//! tries with valid hashes and a non-canonical shape.

use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::{Arc, Mutex},
};

use crate::support::{Rng, byte_model, reference, spine_keys};
use alloy_primitives::{B256, keccak256};
use arkiv_db_trie::{
    CodecError, INLINE_VALUE_MAX, Locator, MemoryNodeStore, MemoryOnly, MerkleMap, NodeBox,
    NodeLoader, ObjectSink, Probe, Staged, StoredRef, TrieError, TrieValue, walk,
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

fn staged_ids(staged: &Staged) -> BTreeSet<B256> {
    staged.objects().iter().map(|object| object.id).collect()
}

/// Every staged object's canonical part hashes to its id, only a root may
/// be short, no node exceeds the bound on node encodings for the longest
/// keys the tests use, objects come children first (every locator a staged
/// object names is staged before it, or committed), and every staged object
/// but the root is named exactly once: one parent per object.
fn check_staged(staged: &Staged, root: B256) {
    for object in staged.objects() {
        let bytes = object.canonical();
        assert_eq!(keccak256(bytes), object.id);
        assert!(
            object.id == root || bytes.len() >= 32,
            "short non-root object"
        );
        if bytes[0] >= 0xc0 {
            assert!(bytes.len() <= arkiv_db_trie::max_node_len(2048));
        }
    }
    check_tree(staged);
}

/// Children first, and one parent per staged object but the last (the
/// root), for a sink that starts after every committed locator.
fn check_tree(staged: &Staged) {
    let mut named = BTreeMap::<Locator, usize>::new();
    let first = staged.objects().first().map_or(0, |object| object.locator);
    for object in staged.objects() {
        for locator in object.locators() {
            assert!(locator < object.locator, "a parent before its child");
            if locator >= first {
                *named.entry(locator).or_default() += 1;
            }
        }
    }
    let last = staged.objects().last().map(|object| object.locator);
    for object in staged.objects() {
        let expected = usize::from(Some(object.locator) != last);
        assert_eq!(
            named.get(&object.locator).copied().unwrap_or(0),
            expected,
            "object at {} named once",
            object.locator
        );
    }
}

/// `ℓ` for keys of `n` bytes and values of 1 to `max_value` bytes: the
/// largest entry weight less one, divided by the smallest.
fn spread(n: usize, max_value: usize) -> u64 {
    let stored = max_value.min(INLINE_VALUE_MAX) as u64;
    (n as u64 + stored + 1) / (n as u64 + 3)
}

/// Values of 1 to 100 bytes: some held in buckets, some as value objects.
const MAX_VALUE: usize = 100;

fn store_and_reopen<const N: usize>(seed: u64, count: usize, alphabet: u8) {
    let mut rng = Rng(seed);
    let mut model: BTreeMap<[u8; N], Vec<u8>> = (0..count)
        .map(|_| (rng.key::<N>(alphabet), rng.value(MAX_VALUE)))
        .collect();
    let update = 2 * N as u64 + 17 + spread(N, MAX_VALUE);
    let memory = build(&model);
    let root = memory.root_hash();

    // Staging emits exactly the trie's objects, nodes and value objects,
    // each once and byte for byte.
    let mut staged = Staged::new();
    let root_locator = memory.stage(&mut staged);
    check_staged(&staged, root);
    let expected = reference::object_bytes(&byte_model(&model));
    let objects: BTreeSet<B256> = expected.keys().copied().collect();
    assert_eq!(staged_ids(&staged), objects);
    assert_eq!(
        staged.len(),
        objects.len(),
        "random values: no equal objects"
    );
    for object in staged.objects() {
        assert_eq!(expected[&object.id], object.canonical());
    }
    let mut store = MemoryNodeStore::new();
    assert_eq!(store.commit(&staged), objects.len());

    // Reopen from the root alone; nothing is read until used.
    let stored = memory.to_stored(root_locator);
    assert_eq!(store.reads(), 0);
    assert_eq!(stored.root_hash(), root);
    for (key, value) in model.iter().take(300) {
        let mut in_memory = Probe::new();
        let mut loaded = Probe::new();
        let reads = store.reads();
        assert_eq!(
            stored.get(key, &store, &mut loaded).unwrap().as_ref(),
            Some(value)
        );
        memory.get(key, &MemoryOnly, &mut in_memory).unwrap();
        assert_eq!(
            loaded.nodes, in_memory.nodes,
            "visits independent of residency"
        );
        assert_eq!(in_memory.loads, 0);
        assert!(loaded.loads >= 1 && loaded.loads <= loaded.nodes);
        assert_eq!(store.reads() - reads, loaded.loads, "one read per load");
    }
    // Bounded ranges and proofs read through the store agree with memory.
    for _ in 0..20 {
        let lower = rng.key::<N>(alphabet);
        let mut range = stored.range_from(&lower, &store);
        let first: Vec<_> = range.by_ref().take(5).map(Result::unwrap).collect();
        let expected: Vec<_> = model
            .range(lower..)
            .take(5)
            .map(|(key, value)| (*key, value.clone()))
            .collect();
        assert_eq!(first, expected);
        // Lazy: five entries never load the whole map.
        assert!(range.probe().loads < objects.len() as u64 / 2 || objects.len() < 40);
        let mut probe = Probe::new();
        let proof = stored.prove(&lower, &store, &mut probe).unwrap();
        assert_eq!(
            proof,
            memory
                .prove(&lower, &MemoryOnly, &mut Probe::new())
                .unwrap()
        );
        assert_eq!(walk(root, &lower, &proof), Ok(model.get(&lower).cloned()));
        // Every proof item is a stored object (a node or the value object)
        // loaded once, and nothing else is.
        assert_eq!(probe.loads as usize, proof.len());
    }
    // A full iteration loads every object exactly once (the values are
    // random, so no two keys share a value object).
    let mut range = stored.iter(&store);
    let entries: Vec<_> = range.by_ref().map(Result::unwrap).collect();
    assert_eq!(
        entries,
        model
            .iter()
            .map(|(k, v)| (*k, v.clone()))
            .collect::<Vec<_>>()
    );
    assert_eq!(range.probe().loads, objects.len() as u64);
    let mut from_memory = memory.iter(&MemoryOnly);
    from_memory.by_ref().for_each(drop);
    assert_eq!(range.probe().nodes, from_memory.probe().nodes);

    // Update the reopened map lazily: new keys, removals, replacements.
    let old_model = model.clone();
    let mut map = stored.clone();
    let reads_before = store.reads();
    let mut loads = 0;
    let mut operations = 0u64;
    for step in 0..90 {
        let mut probe = Probe::new();
        match step % 3 {
            0 => {
                let (key, value) = (rng.key::<N>(alphabet), rng.value(MAX_VALUE));
                let (next, previous) = map.insert(&key, value.clone(), &store, &mut probe).unwrap();
                assert_eq!(previous, model.insert(key, value));
                map = next;
            }
            1 => {
                let key = *model.keys().nth(rng.below(model.len())).unwrap();
                let (next, removed) = map.remove(&key, &store, &mut probe).unwrap();
                assert_eq!(removed, model.remove(&key));
                // The path, the removed value and the merge siblings.
                assert!(probe.nodes <= update);
                map = next;
            }
            _ => {
                let key = *model.keys().nth(rng.below(model.len())).unwrap();
                let value = rng.value(MAX_VALUE);
                map = map
                    .insert(&key, value.clone(), &store, &mut probe)
                    .unwrap()
                    .0;
                model.insert(key, value);
            }
        }
        assert!(probe.loads <= probe.nodes);
        loads += probe.loads;
        operations += 1;
    }
    assert_eq!(store.reads() - reads_before, loads);
    assert!(loads <= operations * update, "only touched paths load");
    assert_eq!(map.root_hash(), reference::root(&byte_model(&model)));

    // Staging again emits only nodes of the new trie, every one the old
    // trie lacks, and no more than the touched paths can hold.
    let mut again = store.staging();
    let again_root = map.stage(&mut again);
    check_staged(&again, map.root_hash());
    let new_objects = reference::objects(&byte_model(&model));
    let again_ids = staged_ids(&again);
    assert!(
        again_ids.is_subset(&new_objects),
        "staged an unreachable node"
    );
    assert!(
        new_objects
            .difference(&objects)
            .all(|id| again_ids.contains(id)),
        "a needed node was not staged"
    );
    // An update creates at most 2·N + 16 + ℓ nodes and one value object;
    // `update_creation_bounds` reaches the bound for an insert and a
    // removal.
    assert!(again.len() as u64 <= operations * (2 * N as u64 + 17 + spread(N, MAX_VALUE)));
    assert!(
        again.len() < objects.len(),
        "staging did not rewrite the map"
    );
    store.commit(&again);

    let reopened = map.to_stored(again_root);
    let entries: Vec<_> = reopened.iter(&store).map(Result::unwrap).collect();
    assert_eq!(
        entries,
        model
            .iter()
            .map(|(k, v)| (*k, v.clone()))
            .collect::<Vec<_>>()
    );
    // History: the old root is still complete in the store.
    let old = stored.clone();
    let entries: Vec<_> = old.iter(&store).map(Result::unwrap).collect();
    assert_eq!(entries.len(), old_model.len());
    assert!(
        entries
            .iter()
            .all(|(key, value)| old_model.get(key) == Some(value))
    );
    // After the commit, a stored handle has nothing left to stage: its
    // root is kept.
    let mut nothing = store.staging();
    assert_eq!(reopened.stage(&mut nothing), again_root);
    assert!(nothing.is_empty());
    assert_eq!(nothing.kept().len(), 1);
    // Staging the same map again writes it again: nothing is shared.
    let mut twice = store.staging();
    map.stage(&mut twice);
    assert_eq!(twice.len(), again.len());
}

/// What garbage collection relies on: a walk from a root reaches exactly
/// the objects (nodes and value objects) of that version, for the old and
/// the new version after lazy updates of a committed map, and the objects
/// one version no longer reaches are exactly the reference's difference.
#[test]
fn walks_reach_exactly_the_objects_of_their_version() {
    let walk_ids = |map: &Map<8>, store: &MemoryNodeStore| {
        let mut ids = BTreeSet::new();
        let mut locators = BTreeSet::new();
        let mut kinds = [0usize; 2];
        map.walk_stored::<_, TrieError>(
            store,
            &mut |at: &StoredRef, _, kind| {
                kinds[usize::from(kind == arkiv_db_trie::ObjectKind::Value)] += 1;
                ids.insert(at.id);
                locators.insert(at.locator)
            },
            &mut |_| Ok(()),
        )
        .unwrap();
        (ids, kinds, locators)
    };
    let mut rng = Rng(31);
    let mut model: BTreeMap<[u8; 8], Vec<u8>> = (0..1500)
        .map(|_| (rng.key::<8>(16), rng.value(MAX_VALUE)))
        .collect();
    let (mut store, stored) = committed(&model);
    let old_model = model.clone();
    let mut map = stored.clone();
    for step in 0..300 {
        let key = *model.keys().nth(rng.below(model.len())).unwrap();
        if step % 3 == 0 {
            map = map.remove(&key, &store, &mut Probe::new()).unwrap().0;
            model.remove(&key);
        } else {
            let (key, value) = (rng.key::<8>(16), rng.value(MAX_VALUE));
            map = map
                .insert(&key, value.clone(), &store, &mut Probe::new())
                .unwrap()
                .0;
            model.insert(key, value);
        }
    }
    let mut staged = store.staging();
    let root = map.stage(&mut staged);
    store.commit(&staged);
    let new = map.to_stored(root);
    let (old_ids, old_kinds, old_locators) = walk_ids(&stored, &store);
    let (new_ids, new_kinds, new_locators) = walk_ids(&new, &store);
    assert_eq!(old_ids, reference::objects(&byte_model(&old_model)));
    assert_eq!(new_ids, reference::objects(&byte_model(&model)));
    assert!(
        old_kinds[1] > 0 && new_kinds[1] > 0,
        "value objects reached"
    );
    // The store holds the union; the new version reaches what the commit
    // staged and what it kept of the old; the objects only the old version
    // reaches are what collection may delete once that version is
    // released.
    let union: BTreeSet<Locator> = old_locators.union(&new_locators).copied().collect();
    assert_eq!(store.locators().collect::<BTreeSet<_>>(), union);
    let staged_locators: BTreeSet<Locator> = staged.objects().iter().map(|o| o.locator).collect();
    assert_eq!(
        new_locators
            .difference(&old_locators)
            .copied()
            .collect::<BTreeSet<_>>(),
        staged_locators
    );
    assert!(
        staged
            .kept()
            .iter()
            .all(|at| old_locators.contains(&at.locator) && new_locators.contains(&at.locator))
    );
}

#[test]
fn build_stage_store_reopen_and_update_lazily() {
    store_and_reopen::<8>(1, 2000, 255);
    store_and_reopen::<8>(2, 800, 3);
    store_and_reopen::<21>(3, 600, 16);
    store_and_reopen::<33>(4, 500, 2);
    store_and_reopen::<88>(5, 300, 255);
}

#[test]
fn a_short_root_is_stored_by_hash() {
    let map = build(&BTreeMap::from([([1u8; 4], vec![2])]));
    let mut staged = Staged::new();
    let root = map.stage(&mut staged);
    assert_eq!(staged.len(), 1);
    let object = &staged.objects()[0];
    let id = &object.id;
    assert!(object.stored.len() < 32);
    assert_eq!(*id, map.root_hash());
    assert_eq!(root, Some(object.locator));
    let mut store = MemoryNodeStore::new();
    store.commit(&staged);
    let stored = Map::<4>::from_stored(StoredRef::new(*id, object.locator), 1).unwrap();
    let mut probe = Probe::new();
    assert_eq!(
        stored.get(&[1; 4], &store, &mut probe).unwrap(),
        Some(vec![2])
    );
    let proof = stored.prove(&[1; 4], &store, &mut probe).unwrap();
    assert_eq!(walk(*id, &[1; 4], &proof), Ok(Some(vec![2])));
    // The empty map stages nothing.
    let mut nothing = Staged::new();
    Map::<4>::new().stage(&mut nothing);
    assert!(nothing.is_empty());
}

/// Commits `model` and reopens it from its root.
fn committed<const N: usize>(model: &BTreeMap<[u8; N], Vec<u8>>) -> (MemoryNodeStore, Map<N>) {
    let memory = build(model);
    let mut store = MemoryNodeStore::new();
    let stored = store.commit_map(&memory);
    (store, stored)
}

#[test]
fn collapses_and_merges_load_the_stored_siblings() {
    // Keys of 300 bytes with 40-byte values weigh 342: eleven are 3,762
    // bytes (a bucket), twelve 4,104 (a branch).
    const N: usize = 300;
    let key = |first: u8, second: u8| {
        let mut key = [0u8; N];
        key[0] = first;
        key[1] = second;
        key
    };
    // A root branch over twelve one-entry buckets (first nibbles 0..=11).
    let model: BTreeMap<[u8; N], Vec<u8>> = (0..12u8)
        .map(|first| (key(first << 4, 0), vec![first; 40]))
        .collect();
    let (store, stored) = committed(&model);
    // Removing one leaves 3,762 bytes: the branch merges its eleven other
    // children, each loaded: the root, the removed key's bucket and eleven
    // siblings.
    let mut probe = Probe::new();
    let (merged, removed) = stored.remove(&key(0x30, 0), &store, &mut probe).unwrap();
    assert_eq!(removed, Some(vec![3; 40]));
    assert_eq!(
        probe,
        Probe {
            nodes: 13,
            loads: 13
        }
    );
    let mut smaller = byte_model(&model);
    smaller.remove(key(0x30, 0).as_slice());
    assert_eq!(merged.root_hash(), reference::root(&smaller));
    let mut again = Staged::new();
    merged.stage(&mut again);
    assert_eq!(again.len(), 1, "one bucket of the eleven entries");

    // A root branch over a heavy branch (twelve keys under first byte 0)
    // and one other key: removing the other key leaves one child, a branch,
    // which the root collapses into: an extension over the stored branch,
    // examined (loaded) to learn its kind.
    let mut model: BTreeMap<[u8; N], Vec<u8>> = (0..12u8)
        .map(|second| (key(0, second << 4), vec![second; 40]))
        .collect();
    model.insert(key(0x10, 0), vec![0xff; 40]);
    let (store, stored) = committed(&model);
    let mut probe = Probe::new();
    let (collapsed, _) = stored.remove(&key(0x10, 0), &store, &mut probe).unwrap();
    assert_eq!(probe, Probe { nodes: 3, loads: 3 });
    let mut smaller = byte_model(&model);
    smaller.remove(key(0x10, 0).as_slice());
    assert_eq!(collapsed.root_hash(), reference::root(&smaller));
    assert_eq!(reference::path_shape(&smaller, &key(0, 0)).0, "ebk");
    let mut again = Staged::new();
    collapsed.stage(&mut again);
    assert_eq!(again.len(), 1, "only the extension is new");
}

/// The most nodes one update creates, reached exactly, for key length `N`
/// and values of `value_len` bytes whose entries weigh 264: fifteen weigh
/// 3,960 (a bucket), sixteen 4,224 (a branch).
fn update_creation_bounds<const N: usize>(value_len: usize) {
    let (side, spine) = spine_keys::<N>();
    let value = |seed: u8| vec![seed; value_len];
    // A value no other key holds, so its object is new.
    let fresh = {
        let mut fresh = vec![0xee; value_len];
        fresh[0] = 0xff;
        fresh
    };
    assert_eq!(reference::weight(&spine[0], &value(0)), 264);
    let hashed = value_len > INLINE_VALUE_MAX;
    let without: BTreeMap<[u8; N], Vec<u8>> = side
        .iter()
        .chain(&spine[..15])
        .enumerate()
        .map(|(index, key)| (*key, value(index as u8)))
        .collect();
    let (mut store, stored) = committed(&without);
    let last = spine[15];
    assert_eq!(
        reference::path_shape(&byte_model(&without), &last),
        ("b".repeat(2 * N - 1) + "k", 15)
    );

    // Inserting the sixteenth spine key visits the 2·N − 1 branches and the
    // spine bucket, and splits the bucket into a branch over sixteen
    // one-entry buckets: 2·N − 1 rebuilt branches, the new branch and
    // sixteen buckets, 2·N + 16 nodes (and the new value's object).
    let mut probe = Probe::new();
    let (grown, previous) = stored
        .insert(&last, fresh.clone(), &store, &mut probe)
        .unwrap();
    assert_eq!(previous, None);
    assert_eq!(probe.nodes, 2 * N as u64);
    let mut again = store.staging();
    let grown_root = grown.stage(&mut again);
    check_staged(&again, grown.root_hash());
    assert_eq!(again.len(), 2 * N + 16 + usize::from(hashed));
    // Independently: exactly the objects of the new trie the old one lacks.
    let mut with = byte_model(&without);
    with.insert(last.to_vec(), fresh.clone());
    let old_objects = reference::objects(&byte_model(&without));
    let new_objects: BTreeSet<B256> = reference::objects(&with)
        .difference(&old_objects)
        .copied()
        .collect();
    let staged = staged_ids(&again);
    assert_eq!(
        (
            staged.difference(&new_objects).count(),
            new_objects.difference(&staged).count()
        ),
        (0, 0)
    );

    // Removing it again from the committed trie visits its path (2·N
    // branches and its bucket), the removed value when it is held by hash,
    // and the fifteen siblings the deepest branch merges: 2·N + 16, or
    // 2·N + 17. It creates the 2·N − 1 branches above and the merged
    // bucket: 2·N nodes, every one already stored.
    store.commit(&again);
    let full = grown.to_stored(grown_root);
    let mut probe = Probe::new();
    let (shrunk, removed) = full.remove(&last, &store, &mut probe).unwrap();
    assert_eq!(removed, Some(fresh));
    assert_eq!(probe.nodes, 2 * N as u64 + 16 + u64::from(hashed));
    assert_eq!(shrunk.root_hash(), stored.root_hash());
    let mut restaged = Staged::new();
    shrunk.stage(&mut restaged);
    assert_eq!(restaged.len(), 2 * N);
    assert!(staged_ids(&restaged).is_subset(&old_objects));
}

#[test]
fn update_creation_bounds_are_reached() {
    crate::map::deep(|| {
        // 200 + 62 + 2 = 264, values in the bucket.
        update_creation_bounds::<200>(62);
        // 230 + 32 + 2 = 264, values held by hash.
        update_creation_bounds::<230>(65);
    });
}

/// The insert bound with unequal weights, `2L + 16 + ℓ` with `ℓ = 1`,
/// reached exactly: 200-byte keys, values of 30 to 64 bytes, so entries
/// weigh 232 to 266 and `ℓ = (266 − 1) / 232 = 1`.
///
/// The spine bucket holds fifteen spine keys (the zero key but for its last
/// nibble, 0 to 14, values of 54 bytes: 256 each) and the light key (the
/// zero key with nibble 2·N − 2 set, a 30-byte value: 232): 4,072 bytes, one
/// bucket at depth 2·N − 2, under a branch at each of the nibbles 0 to
/// 2·N − 3 (a side key parting there). Inserting the sixteenth spine key
/// with a 64-byte value (266) makes 4,338 bytes: the bucket splits into a
/// branch on nibble 2·N − 2 whose spine child (4,106 bytes, more than a
/// bucket) is a branch on the last nibble over sixteen one-entry buckets,
/// beside the light key's bucket. The update creates the 2·N − 2 rebuilt
/// ancestors, the two new branches, the light bucket and the sixteen spine
/// buckets: 2·N + 17 = 2L + 16 + ℓ nodes, each of 32 bytes or more.
#[test]
fn the_insert_bound_with_unequal_weights_is_reached() {
    const N: usize = 200;
    crate::map::deep(|| {
        let (side, spine) = spine_keys::<N>();
        let (ancestors, light) = (&side[..2 * N - 2], side[2 * N - 2]);
        let mut without: BTreeMap<[u8; N], Vec<u8>> = ancestors
            .iter()
            .enumerate()
            .map(|(index, key)| (*key, vec![index as u8; 54]))
            .collect();
        for (index, key) in spine[..15].iter().enumerate() {
            without.insert(*key, vec![0x80 | index as u8; 54]);
        }
        without.insert(light, vec![0x55; 30]);
        let fresh = vec![0xee; 64];
        assert_eq!(reference::weight(&spine[0], &without[&spine[0]]), 256);
        assert_eq!(reference::weight(&light, &without[&light]), 232);
        assert_eq!(reference::weight(&spine[15], &fresh), 266);
        let last = spine[15];
        assert_eq!(
            reference::path_shape(&byte_model(&without), &last),
            ("b".repeat(2 * N - 2) + "k", 16)
        );
        let (store, stored) = committed(&without);
        // The insert visits its path: the ancestors and the bucket.
        let mut probe = Probe::new();
        let (grown, previous) = stored
            .insert(&last, fresh.clone(), &store, &mut probe)
            .unwrap();
        assert_eq!(previous, None);
        assert_eq!(probe.nodes, 2 * N as u64 - 1);
        let mut with = byte_model(&without);
        with.insert(last.to_vec(), fresh);
        assert_eq!(grown.root_hash(), reference::root(&with));
        assert_eq!(
            reference::path_shape(&with, &last),
            ("b".repeat(2 * N) + "k", 1)
        );
        let mut again = store.staging();
        grown.stage(&mut again);
        check_staged(&again, grown.root_hash());
        // 2L + 16 + ℓ, every one a new object of the new trie.
        assert_eq!(again.len(), 2 * N + 16 + 1);
        let old_objects = reference::objects(&byte_model(&without));
        let new_objects: BTreeSet<B256> = reference::objects(&with)
            .difference(&old_objects)
            .copied()
            .collect();
        assert_eq!(staged_ids(&again), new_objects);
    });
}

#[test]
fn missing_and_corrupt_objects_are_errors_not_absence() {
    let mut rng = Rng(9);
    let model: BTreeMap<[u8; 8], Vec<u8>> = (0..500)
        .map(|_| (rng.key::<8>(255), rng.value(90)))
        .collect();
    let memory = build(&model);
    let root = memory.root_hash();
    let mut staged = Staged::new();
    let root_locator = memory.stage(&mut staged);
    let locator_of = |id: B256| {
        staged
            .objects()
            .iter()
            .find(|object| object.id == id)
            .unwrap()
            .locator
    };
    let (victim_key, victim_value) = model
        .iter()
        .filter(|(_, value)| value.len() <= 64)
        .nth(77)
        .unwrap();
    let proof = memory
        .prove(victim_key, &MemoryOnly, &mut Probe::new())
        .unwrap();
    let victim = keccak256(proof.last().unwrap());
    assert_ne!(victim, root);

    // A lost object: reads through it fail with `Missing`.
    let mut store = MemoryNodeStore::new();
    store.commit(&staged);
    let victim_at = locator_of(victim);
    let lost = store.remove(victim_at).unwrap();
    let map = memory.to_stored(root_locator);
    let mut probe = Probe::new();
    let missing = TrieError::Missing { id: victim };
    assert_eq!(
        map.get(victim_key, &store, &mut probe),
        Err(missing.clone())
    );
    assert_eq!(
        map.insert(victim_key, vec![1], &store, &mut probe)
            .unwrap_err(),
        missing
    );
    assert_eq!(
        map.remove(victim_key, &store, &mut probe).unwrap_err(),
        missing
    );
    assert_eq!(
        map.prove(victim_key, &store, &mut probe),
        Err(missing.clone())
    );
    // Iteration yields every entry before the lost node, then the error,
    // then ends.
    let items: Vec<_> = map.iter(&store).collect();
    let before = items.iter().take_while(|item| item.is_ok()).count();
    assert_eq!(items.len(), before + 1);
    assert_eq!(items[before], Err(missing));
    assert!(before <= model.keys().position(|key| key == victim_key).unwrap());
    // Keys that leave the victim's path at the root branch still read.
    let (other_key, other_value) = model
        .iter()
        .find(|(key, _)| key[0] >> 4 != victim_key[0] >> 4)
        .unwrap();
    assert_eq!(
        map.get(other_key, &store, &mut probe).unwrap().as_ref(),
        Some(other_value)
    );

    // Corrupt bytes under the id: `HashMismatch`. Bytes of another valid
    // node under the id are corrupt too.
    let mut flipped = lost.clone();
    flipped[5] ^= 0x40;
    store.overwrite(victim_at, flipped);
    assert_eq!(
        map.get(victim_key, &store, &mut probe),
        Err(TrieError::HashMismatch { id: victim })
    );
    store.overwrite(victim_at, proof[0].clone());
    assert_eq!(
        map.get(victim_key, &store, &mut probe),
        Err(TrieError::HashMismatch { id: victim })
    );
    // The right canonical bytes with a malformed locator table.
    let mut torn = lost.clone();
    torn.push(0);
    store.overwrite(victim_at, torn);
    assert!(matches!(
        map.get(victim_key, &store, &mut probe),
        Err(TrieError::Malformed { id, .. }) if id == victim
    ));
    store.overwrite(victim_at, lost);
    assert_eq!(
        map.get(victim_key, &store, &mut probe).unwrap().as_ref(),
        Some(victim_value)
    );

    // A lost or corrupt value object: reading the value fails, finding the
    // key does not depend on it.
    let (held_key, held_value) = model.iter().find(|(_, value)| value.len() > 64).unwrap();
    let proof = memory
        .prove(held_key, &MemoryOnly, &mut Probe::new())
        .unwrap();
    let object = keccak256(proof.last().unwrap());
    let object_at = locator_of(object);
    let bytes = store.remove(object_at).unwrap();
    let missing = TrieError::Missing { id: object };
    assert_eq!(
        map.get(held_key, &store, &mut Probe::new()),
        Err(missing.clone())
    );
    assert_eq!(
        map.prove(held_key, &store, &mut Probe::new()),
        Err(missing.clone())
    );
    assert_eq!(
        map.remove(held_key, &store, &mut Probe::new()).unwrap_err(),
        missing
    );
    assert!(map.iter(&store).any(|item| item == Err(missing.clone())));
    let mut flipped = bytes.clone();
    flipped[9] ^= 1;
    store.overwrite(object_at, flipped);
    assert_eq!(
        map.get(held_key, &store, &mut Probe::new()),
        Err(TrieError::HashMismatch { id: object })
    );
    store.overwrite(object_at, bytes);
    assert_eq!(
        map.get(held_key, &store, &mut Probe::new())
            .unwrap()
            .as_ref(),
        Some(held_value)
    );

    // A lost root.
    let empty_store = MemoryNodeStore::new();
    assert_eq!(
        map.get(victim_key, &empty_store, &mut probe),
        Err(TrieError::Missing { id: root })
    );
    // A memory-only loader never sees stored links; if it does, `Missing`.
    assert_eq!(
        map.get(victim_key, &MemoryOnly, &mut probe),
        Err(TrieError::Missing { id: root })
    );
    // A handle known by its root hash alone is never read: `Unlocated`,
    // before the loader is asked.
    let reads = store.reads();
    let unlocated = Map::<8>::from_root(root, model.len() as u64).unwrap();
    assert_eq!(
        unlocated.get(victim_key, &store, &mut probe),
        Err(TrieError::Unlocated { id: root })
    );
    assert_eq!(store.reads(), reads);
    let located = unlocated.with_locator(root_locator.unwrap()).unwrap();
    assert_eq!(
        located
            .get(victim_key, &store, &mut probe)
            .unwrap()
            .as_ref(),
        Some(victim_value)
    );
}

/// A host storage error type, as an engine would define it.
#[derive(Debug, PartialEq)]
enum HostError {
    Io,
    Trie(TrieError),
}

impl From<TrieError> for HostError {
    fn from(error: TrieError) -> Self {
        Self::Trie(error)
    }
}

/// Fails every read after the first `budget` reads.
struct FlakyStore<'a> {
    store: &'a MemoryNodeStore,
    budget: Cell<u64>,
}

impl<V: TrieValue> NodeLoader<V> for FlakyStore<'_> {
    type Error = HostError;

    fn read(&self, at: &StoredRef) -> Result<Option<Vec<u8>>, HostError> {
        let left = self.budget.get();
        if left == 0 {
            return Err(HostError::Io);
        }
        self.budget.set(left - 1);
        NodeLoader::<V>::read(self.store, at).map_err(HostError::Trie)
    }
}

#[test]
fn host_loader_errors_pass_through_unchanged() {
    let mut rng = Rng(10);
    let model: BTreeMap<[u8; 8], Vec<u8>> = (0..300)
        .map(|_| (rng.key::<8>(255), rng.value(40)))
        .collect();
    let memory = build(&model);
    let mut store = MemoryNodeStore::new();
    let map = store.commit_map(&memory);
    let (key, value) = model.iter().next().unwrap();
    for budget in 0..4 {
        let flaky = FlakyStore {
            store: &store,
            budget: Cell::new(budget),
        };
        let mut probe = Probe::new();
        match map.get(key, &flaky, &mut probe) {
            Ok(found) => assert_eq!(found.as_ref(), Some(value)),
            Err(error) => assert_eq!(error, HostError::Io),
        }
        let flaky = FlakyStore {
            store: &store,
            budget: Cell::new(budget),
        };
        let items: Vec<_> = map.iter(&flaky).take(50).collect();
        assert!(items.contains(&Err(HostError::Io)));
        assert_eq!(
            items.last(),
            Some(&Err(HostError::Io)),
            "ends after the error"
        );
    }
    // Trie errors arrive through `From<TrieError>`.
    let empty = MemoryNodeStore::new();
    let flaky = FlakyStore {
        store: &empty,
        budget: Cell::new(10),
    };
    assert_eq!(
        map.get(key, &flaky, &mut Probe::new()),
        Err(HostError::Trie(TrieError::Missing {
            id: memory.root_hash()
        }))
    );
}

/// A loader with a decoded-node cache, as an engine would plug one in.
struct CachingLoader<'a> {
    store: &'a MemoryNodeStore,
    cache: Mutex<HashMap<StoredRef, Arc<NodeBox<Vec<u8>>>>>,
}

impl NodeLoader<Vec<u8>> for CachingLoader<'_> {
    type Error = TrieError;

    fn read(&self, at: &StoredRef) -> Result<Option<Vec<u8>>, TrieError> {
        NodeLoader::<Vec<u8>>::read(self.store, at)
    }

    fn load(&self, at: &StoredRef) -> Result<Arc<NodeBox<Vec<u8>>>, TrieError> {
        if let Some(node) = self.cache.lock().unwrap().get(at) {
            return Ok(Arc::clone(node));
        }
        let bytes = self.read(at)?.ok_or(TrieError::Missing { id: at.id })?;
        let node = NodeBox::decode_stored(at, &bytes)?;
        self.cache.lock().unwrap().insert(*at, Arc::clone(&node));
        Ok(node)
    }
}

#[test]
fn a_caching_loader_changes_reads_but_not_visits() {
    let mut rng = Rng(11);
    let model: BTreeMap<[u8; 8], Vec<u8>> = (0..400)
        .map(|_| (rng.key::<8>(255), rng.value(40)))
        .collect();
    let memory = build(&model);
    let mut store = MemoryNodeStore::new();
    let map = store.commit_map(&memory);
    let loader = CachingLoader {
        store: &store,
        cache: Mutex::new(HashMap::new()),
    };
    let key = model.keys().nth(123).unwrap();
    let mut cold = Probe::new();
    let reads = store.reads();
    map.get(key, &loader, &mut cold).unwrap();
    assert_eq!(store.reads() - reads, cold.loads);
    let mut warm = Probe::new();
    let reads = store.reads();
    map.get(key, &loader, &mut warm).unwrap();
    assert_eq!(store.reads(), reads, "served from the cache");
    assert_eq!(warm, cold, "cache hits count like loads");
    // Cached nodes hold no loader: dropping the cache leaves the handle and
    // the nodes fully usable.
    let cached: Vec<_> = loader.cache.lock().unwrap().values().cloned().collect();
    drop(loader);
    assert!(cached.iter().all(|node| node.from_store()));
    assert_eq!(
        map.get(key, &store, &mut Probe::new()).unwrap(),
        model.get(key).cloned()
    );
}

/// A posting set nested in a leaf value: the value encodes the nested
/// root and length and stages the nested nodes into the same space.
#[derive(Clone, Debug)]
struct Postings(MerkleMap<u64, Vec<u8>>);

impl TrieValue for Postings {
    fn encode(&self) -> Vec<u8> {
        let mut out = self.0.root_hash().to_vec();
        out.extend_from_slice(&self.0.len().to_be_bytes());
        out
    }

    /// Known without hashing the posting map.
    fn encoded_len(&self) -> usize {
        40
    }

    fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let (root, len) = bytes
            .split_at_checked(32)
            .filter(|(_, len)| len.len() == 8)
            .ok_or_else(|| CodecError::new("posting handle is not 40 bytes"))?;
        let len = u64::from_be_bytes(len.try_into().expect("8 bytes"));
        MerkleMap::from_root(B256::from_slice(root), len)
            .map(Self)
            .map_err(|_| CodecError::new("invalid posting handle"))
    }

    fn nested_count(&self) -> usize {
        usize::from(!self.0.is_empty())
    }

    fn locate(&mut self, locators: &[Locator]) -> Result<(), CodecError> {
        match locators {
            [] if self.0.is_empty() => Ok(()),
            [locator] => {
                self.0 = self
                    .0
                    .clone()
                    .with_locator(*locator)
                    .map_err(|error| CodecError::new(error.to_string()))?;
                Ok(())
            }
            _ => Err(CodecError::new("a posting names one root")),
        }
    }

    fn stage_nested(&self, sink: &mut dyn ObjectSink, locators: &mut Vec<Locator>) {
        locators.extend(self.0.stage(sink));
    }
}

type Terms = MerkleMap<[u8; 4], Postings>;

fn postings(ids: &BTreeSet<u64>) -> Postings {
    let mut map = MerkleMap::new();
    for id in ids {
        map = map
            .insert(id, vec![0x01], &MemoryOnly, &mut Probe::new())
            .unwrap()
            .0;
    }
    Postings(map)
}

/// The byte model of a posting set, and of the terms map over those sets.
fn posting_model(ids: &BTreeSet<u64>) -> BTreeMap<Vec<u8>, Vec<u8>> {
    ids.iter()
        .map(|id| (id.to_be_bytes().to_vec(), vec![0x01]))
        .collect()
}

fn terms_model(terms: &BTreeMap<[u8; 4], BTreeSet<u64>>) -> BTreeMap<Vec<u8>, Vec<u8>> {
    terms
        .iter()
        .map(|(term, ids)| {
            let mut value = reference::root(&posting_model(ids)).to_vec();
            value.extend_from_slice(&(ids.len() as u64).to_be_bytes());
            (term.to_vec(), value)
        })
        .collect()
}

#[test]
fn nested_maps_stage_through_the_value_hook() {
    let mut rng = Rng(12);
    let mut model: BTreeMap<[u8; 4], BTreeSet<u64>> = BTreeMap::new();
    for _ in 0..40 {
        let size = 1 + rng.below(60);
        let ids = (0..size).map(|_| rng.next() % 1000).collect();
        model.insert(rng.key::<4>(255), ids);
    }
    // Two terms with identical postings: equal nested nodes, stored twice.
    let shared: BTreeSet<u64> = (1..=30).collect();
    model.insert(*b"aaaa", shared.clone());
    model.insert(*b"bbbb", shared);
    let mut terms = Terms::new();
    for (term, ids) in &model {
        terms = terms
            .insert(term, postings(ids), &MemoryOnly, &mut Probe::new())
            .unwrap()
            .0;
    }
    let outer = terms_model(&model);
    assert_eq!(terms.root_hash(), reference::root(&outer));

    let mut staged = Staged::new();
    let root = terms.stage(&mut staged);
    check_tree(&staged);
    let mut expected = reference::objects(&outer);
    let mut copies = expected.len();
    for ids in model.values() {
        let nested = reference::objects(&posting_model(ids));
        copies += nested.len();
        expected.extend(nested);
    }
    assert_eq!(staged_ids(&staged), expected);
    assert_eq!(staged.len(), copies, "one copy per reference");
    let old_objects = expected;
    let mut store = MemoryNodeStore::new();
    store.commit(&staged);

    // Reopen the outer map; the nested map loads lazily from its handle.
    let reopened = terms.to_stored(root);
    let mut probe = Probe::new();
    let term = *model.keys().nth(5).unwrap();
    let found = reopened.get(&term, &store, &mut probe).unwrap().unwrap();
    assert!(matches!(
        found.0.root_link(),
        arkiv_db_trie::Link::Stored(_)
    ));
    let ids: Vec<u64> = found.0.iter(&store).map(|entry| entry.unwrap().0).collect();
    assert_eq!(ids, model[&term].iter().copied().collect::<Vec<_>>());

    // Add a posting to one term through the reopened handles: only the new
    // outer path and the new posting path are staged.
    let (posting, _) = found
        .0
        .insert(&5000, vec![0x01], &store, &mut Probe::new())
        .unwrap();
    let (updated, _) = reopened
        .insert(&term, Postings(posting), &store, &mut Probe::new())
        .unwrap();
    model.get_mut(&term).unwrap().insert(5000);
    let outer = terms_model(&model);
    assert_eq!(updated.root_hash(), reference::root(&outer));
    let mut again = store.staging();
    updated.stage(&mut again);
    check_tree(&again);
    let mut expected = reference::objects(&outer);
    for ids in model.values() {
        expected.extend(reference::objects(&posting_model(ids)));
    }
    let again_ids = staged_ids(&again);
    assert!(again_ids.is_subset(&expected));
    assert!(
        expected
            .difference(&old_objects)
            .all(|id| again_ids.contains(id))
    );
    // Replacing the term's value by one of the same length rebuilds its
    // path (≤ 2·4 + 1 nodes); inserting a posting, all of whose entries
    // weigh the same, creates at most 2·8 + 16.
    assert!(again.len() <= 9 + 32, "staged {}", again.len());
}

#[test]
fn stage_with_routes_nested_maps_to_another_space() {
    let mut rng = Rng(13);
    let mut model: BTreeMap<[u8; 4], BTreeSet<u64>> = BTreeMap::new();
    for _ in 0..20 {
        let size = 1 + rng.below(40);
        model.insert(
            rng.key::<4>(255),
            (0..size).map(|_| rng.next() % 500).collect(),
        );
    }
    let mut terms = Terms::new();
    for (term, ids) in &model {
        terms = terms
            .insert(term, postings(ids), &MemoryOnly, &mut Probe::new())
            .unwrap()
            .0;
    }
    let mut outer_space = Staged::new();
    let mut inner_space = Staged::starting_at(1000);
    terms.stage_with(&mut outer_space, &mut |value: &Postings, locators| {
        locators.extend(value.0.stage(&mut inner_space))
    });
    // The outer buckets name roots in the other space's locator range.
    assert!(
        outer_space
            .objects()
            .iter()
            .flat_map(|object| object.locators())
            .any(|locator| locator >= 1000)
    );
    assert_eq!(
        staged_ids(&outer_space),
        reference::objects(&terms_model(&model))
    );
    let mut inner = BTreeSet::new();
    for ids in model.values() {
        inner.extend(reference::objects(&posting_model(ids)));
    }
    assert_eq!(staged_ids(&inner_space), inner);
}

/// Maps with different value types share a space, and so a sink. Here a
/// plain map holds, as bytes, exactly the encoding of a terms map's value,
/// so the two single-entry maps have the same root leaf (same path, same
/// value bytes) and the same id, but only the terms leaf names a nested
/// posting map: the two are separate objects whose stored forms differ by
/// the nested root's locator, whichever map is staged first, and both maps
/// read back in full after the commit.
#[test]
fn equal_leaves_of_different_value_types_are_separate_objects() {
    let ids: BTreeSet<u64> = (1..=20).collect();
    let term = *b"term";
    let terms = Terms::new()
        .insert(&term, postings(&ids), &MemoryOnly, &mut Probe::new())
        .unwrap()
        .0;
    // The terms value's encoding, from the independent posting model.
    let mut plain_value = reference::root(&posting_model(&ids)).to_vec();
    plain_value.extend_from_slice(&(ids.len() as u64).to_be_bytes());
    let plain = Map::<4>::new()
        .insert(&term, plain_value.clone(), &MemoryOnly, &mut Probe::new())
        .unwrap()
        .0;
    assert_eq!(plain.root_hash(), terms.root_hash(), "one leaf, one id");
    let mut expected = reference::objects(&terms_model(&BTreeMap::from([(term, ids.clone())])));
    let nested = reference::objects(&posting_model(&ids));
    expected.extend(nested.iter().copied());

    for plain_first in [true, false] {
        let mut sink = Staged::new();
        let (plain_root, terms_root) = if plain_first {
            let plain_root = plain.stage(&mut sink);
            (plain_root, terms.stage(&mut sink))
        } else {
            let terms_root = terms.stage(&mut sink);
            (plain.stage(&mut sink), terms_root)
        };
        assert_eq!(staged_ids(&sink), expected, "plain first: {plain_first}");
        assert_eq!(sink.len(), nested.len() + 2);
        let leaf = |locator: Option<Locator>| {
            sink.objects()
                .iter()
                .find(|object| Some(object.locator) == locator)
                .unwrap()
                .clone()
        };
        let (plain_leaf, terms_leaf) = (leaf(plain_root), leaf(terms_root));
        assert_eq!(plain_leaf.canonical(), terms_leaf.canonical());
        assert!(plain_leaf.locators().is_empty());
        assert_eq!(terms_leaf.locators().len(), 1);
        let mut store = MemoryNodeStore::new();
        store.commit(&sink);

        let reopened = terms.to_stored(terms_root);
        let found = reopened
            .get(&term, &store, &mut Probe::new())
            .unwrap()
            .unwrap();
        let read: Vec<u64> = found.0.iter(&store).map(|entry| entry.unwrap().0).collect();
        assert_eq!(read, ids.iter().copied().collect::<Vec<_>>());
        let reopened = plain.to_stored(plain_root);
        assert_eq!(
            reopened.get(&term, &store, &mut Probe::new()).unwrap(),
            Some(plain_value.clone())
        );
        // Read as the other type, each leaf's locator table is refused.
        let wrong =
            Terms::from_stored(StoredRef::new(plain.root_hash(), plain_root.unwrap()), 1).unwrap();
        assert!(matches!(
            wrong.get(&term, &store, &mut Probe::new()),
            Err(TrieError::Malformed { .. })
        ));
    }
}

/// A stored object kept by two references of one staging walk is refused:
/// the single-parent invariant collection by dead lists relies on.
#[test]
#[should_panic(expected = "referenced twice")]
fn a_stored_object_kept_twice_in_one_walk_is_refused() {
    let model: BTreeMap<[u8; 4], Vec<u8>> = (0..200u32)
        .map(|i| (i.to_be_bytes(), vec![7; 20]))
        .collect();
    let (store, stored) = committed(&model);
    let mut sink = store.staging();
    stored.stage(&mut sink);
    stored.stage(&mut sink);
}

/// Stores hand-built nodes, each with the locators of the others it names
/// by hash (in the order it names them), and returns the first's reference.
fn put_all(store: &mut MemoryNodeStore, nodes: &[Vec<u8>]) -> StoredRef {
    let first = store.next_locator();
    let ids: Vec<B256> = nodes.iter().map(keccak256).collect();
    let mut staged = store.staging();
    for node in nodes {
        let mut named: Vec<(usize, Locator)> = Vec::new();
        for (index, id) in ids.iter().enumerate() {
            let mut reference = vec![0xa0];
            reference.extend_from_slice(id.as_slice());
            named.extend(
                node.windows(33)
                    .enumerate()
                    .filter(|(_, window)| *window == reference.as_slice())
                    .map(|(at, _)| (at, first + index as u64)),
            );
        }
        named.sort_unstable();
        let mut stored = Vec::new();
        arkiv_db_trie::encode_stored(
            node,
            &named
                .iter()
                .map(|(_, locator)| *locator)
                .collect::<Vec<_>>(),
            &mut stored,
        );
        staged.record(keccak256(node), &stored);
    }
    store.commit(&staged);
    StoredRef::new(ids[0], first)
}

/// A bucket from raw parts: the shared path and `(rest, value)` entries,
/// inline values under flag 2.
fn bucket(shared: &[u8], entries: &[(&[u8], &[u8])]) -> Vec<u8> {
    use reference::{compact, list, string};
    let mut items = Vec::new();
    for (rest, value) in entries {
        items.push(string(&compact(rest, true)));
        items.push(string(value));
    }
    list(&[string(&compact(shared, true)), list(&items)])
}

/// A branch from raw parts: references by slot and a weight.
fn branch(children: &[(usize, Vec<u8>)], weight: u64) -> Vec<u8> {
    let mut items = vec![vec![0x80]; 16];
    for (slot, reference) in children {
        items[*slot] = reference.clone();
    }
    items.push(reference::integer(weight));
    reference::list(&items)
}

#[test]
fn hash_valid_but_noncanonical_tries_are_inconsistent() {
    use reference::{compact, list, string};
    let hashed = |node: &[u8]| string(keccak256(node).as_slice());
    let key = [0x12u8, 0x34];
    let mut store = MemoryNodeStore::new();
    let inconsistent = |reason| TrieError::Inconsistent { reason };

    // An extension whose hashed child is a bucket, not a branch.
    let child = bucket(&[2, 3, 4], &[(&[], &[9; 40])]);
    let extension = list(&[string(&compact(&[1], false)), hashed(&child)]);
    let root = put_all(&mut store, &[extension.clone(), child.clone()]);
    let map = Map::<2>::from_stored(root, 1).unwrap();
    assert_eq!(
        map.get(&key, &store, &mut Probe::new()),
        Err(inconsistent("extension child is not a branch"))
    );
    assert!(matches!(
        walk(root.id, &key, &[extension, child]),
        Err(arkiv_db_trie::ProofError::InvalidNode { index: 1, .. })
    ));

    // A branch referencing an 8-byte bucket by hash instead of inline.
    let small = bucket(&[2, 3, 4], &[(&[], &[5])]);
    assert_eq!(small.len(), 7);
    let big = bucket(&[3, 4, 5], &[(&[], &[6; 40])]);
    let root_branch = branch(&[(1, hashed(&small)), (2, hashed(&big))], 5000);
    let root = put_all(&mut store, &[root_branch.clone(), small.clone(), big]);
    let map = Map::<2>::from_stored(root, 2).unwrap();
    assert_eq!(
        map.get(&key, &store, &mut Probe::new()),
        Err(inconsistent("hash-referenced node shorter than 32 bytes"))
    );
    assert!(matches!(
        walk(root.id, &key, &[root_branch, small]),
        Err(arkiv_db_trie::ProofError::InvalidNode { index: 1, .. })
    ));

    // A root bucket two nibbles short of the four-nibble key: its key is a
    // whole byte within the 2-byte bound, so a lookup proves the key absent;
    // iteration decodes the stored key and rejects its width.
    let short = bucket(&[1, 2], &[(&[], &[7])]);
    let root = put_all(&mut store, std::slice::from_ref(&short));
    let map = Map::<2>::from_stored(root, 1).unwrap();
    assert_eq!(map.get(&key, &store, &mut Probe::new()), Ok(None));
    let items: Vec<_> = map.iter(&store).collect();
    assert!(
        matches!(items.as_slice(), [Err(TrieError::Key { .. })]),
        "{items:?}"
    );
    assert_eq!(walk(root.id, &key, &[short]), Ok(None));

    // A root bucket whose key ends inside a byte, or beyond the key bound.
    let odd = bucket(&[1, 2, 3], &[(&[], &[7])]);
    let root = put_all(&mut store, std::slice::from_ref(&odd));
    let map = Map::<2>::from_stored(root, 1).unwrap();
    assert_eq!(
        map.get(&key, &store, &mut Probe::new()),
        Err(inconsistent("bucket key ends inside a byte"))
    );
    assert!(matches!(
        walk(root.id, &key, &[odd]),
        Err(arkiv_db_trie::ProofError::InvalidNode { index: 0, .. })
    ));
    let long = bucket(&[1, 2, 3, 4, 5, 6], &[(&[], &[7])]);
    let root = put_all(&mut store, std::slice::from_ref(&long));
    let map = Map::<2>::from_stored(root, 1).unwrap();
    assert_eq!(
        map.get(&key, &store, &mut Probe::new()),
        Err(inconsistent("bucket key exceeds the key length bound"))
    );
    let items: Vec<_> = map.iter(&store).collect();
    assert_eq!(
        items,
        [Err(inconsistent("bucket key exceeds the key length bound"))]
    );
}

/// A bucket over the weight only at its depth (each key is one byte longer
/// there than its nibbles in the bucket show), and branch weights that
/// disagree with what the children hold: hash-valid, decodable, and
/// rejected where the depth or the children are known.
#[test]
fn weights_are_checked_where_they_are_known() {
    use reference::{compact, list, string};
    let hashed = |node: &[u8]| string(keccak256(node).as_slice());
    let mut store = MemoryNodeStore::new();

    // Below an extension over one nibble and a branch, a bucket at depth 2
    // with two entries of 3,964 nibbles below it: keys of 1,983 bytes at
    // depth 2 (weights 2 · (1,983 + 64 + 2) = 4,098), of 1,982 bytes by the
    // bytes alone (2 · 2,048 = 4,096).
    let rest = |first: u8| {
        let mut rest = vec![first];
        rest.extend(std::iter::repeat_n(0, 3963));
        rest
    };
    let (low, high) = (rest(1), rest(2));
    let heavy = bucket(&[], &[(&low, &[1; 64]), (&high, &[2; 64])]);
    assert!(
        arkiv_db_trie::NodeBox::<Vec<u8>>::decode_stored(
            &StoredRef::new(keccak256(&heavy), 1),
            &heavy
        )
        .is_ok()
    );
    let other = bucket(&[0; 3964], &[(&[], &[3; 64])]);
    let inner = branch(&[(0, hashed(&heavy)), (1, hashed(&other))], 9000);
    let root_node = list(&[string(&compact(&[5], false)), hashed(&inner)]);
    let root = put_all(
        &mut store,
        &[root_node.clone(), inner.clone(), heavy.clone(), other],
    );
    let map = MerkleMap::<[u8; 1983], Vec<u8>>::from_stored(root, 3).unwrap();
    let mut key = [0u8; 1983];
    key[0] = 0x50;
    key[1] = 0x10;
    assert_eq!(
        map.get(&key, &store, &mut Probe::new()),
        Err(TrieError::Inconsistent {
            reason: "bucket of several entries over the weight bound"
        })
    );
    assert!(matches!(
        walk(root.id, &key, &[root_node, inner, heavy]),
        Err(arkiv_db_trie::ProofError::InvalidNode { index: 2, .. })
    ));

    // A branch claiming 4,200 bytes over three one-entry buckets of 12
    // bytes each (2-byte keys, 8-byte values): removing one would leave
    // 4,188 by the claim, 24 in fact. Nothing checks the claim until a
    // merge or a collapse needs the children.
    let leaf = |nibbles: &[u8], value: u8| bucket(nibbles, &[(&[], &[value; 8])]);
    let children: Vec<Vec<u8>> = (0..3u8).map(|slot| leaf(&[1, 2, 3], slot)).collect();
    let forged = branch(
        &children
            .iter()
            .enumerate()
            .map(|(slot, child)| (slot, child.clone()))
            .collect::<Vec<_>>(),
        4200,
    );
    let root = put_all(&mut store, std::slice::from_ref(&forged));
    let map = Map::<2>::from_stored(root, 3).unwrap();
    // A removal that keeps the branch over the bound rebuilds it with the
    // claimed weight less the entry: not detectable from the path.
    let removed = map.remove(&[0x01, 0x23], &store, &mut Probe::new());
    assert!(removed.is_ok());
    // A claim at the bound's edge: the removal brings it to `W` and the
    // merge finds 24 bytes.
    let forged = branch(
        &children
            .iter()
            .enumerate()
            .map(|(slot, child)| (slot, child.clone()))
            .collect::<Vec<_>>(),
        4108,
    );
    let root = put_all(&mut store, std::slice::from_ref(&forged));
    let map = Map::<2>::from_stored(root, 3).unwrap();
    assert_eq!(
        map.remove(&[0x01, 0x23], &store, &mut Probe::new())
            .unwrap_err(),
        TrieError::Inconsistent {
            reason: "branch weight disagrees with its children"
        }
    );
    // Two children: the collapse compares the survivor's weight.
    let forged = branch(&[(0, children[0].clone()), (1, children[1].clone())], 5000);
    let root = put_all(&mut store, std::slice::from_ref(&forged));
    let map = Map::<2>::from_stored(root, 2).unwrap();
    assert_eq!(
        map.remove(&[0x01, 0x23], &store, &mut Probe::new())
            .unwrap_err(),
        TrieError::Inconsistent {
            reason: "branch weight disagrees with its child"
        }
    );
    // A child weighing as much as its parent branch claims.
    let heavy_child = branch(&[(0, children[0].clone()), (1, children[1].clone())], 5000);
    let parent = branch(&[(0, hashed(&heavy_child)), (1, children[2].clone())], 5000);
    let root = put_all(&mut store, &[parent.clone(), heavy_child.clone()]);
    assert!(matches!(
        walk(root.id, &[0x00, 0x23], &[parent, heavy_child]),
        Err(arkiv_db_trie::ProofError::InvalidNode { index: 1, .. })
    ));
}

/// The largest node a dense map of `N`-byte keys with `value`-byte values
/// builds.
fn largest_node<const N: usize>(count: u32, value: usize) -> usize {
    let mut map = Map::<N>::new();
    for index in 0..count {
        let bytes = index.to_be_bytes();
        let mut key = [0u8; N];
        let take = N.min(4);
        key[N - take..].copy_from_slice(&bytes[4 - take..]);
        map = map
            .insert(&key, vec![0x81; value], &MemoryOnly, &mut Probe::new())
            .unwrap()
            .0;
    }
    let mut staged = Staged::new();
    map.stage(&mut staged);
    staged
        .objects()
        .iter()
        .map(|object| object.canonical())
        .filter(|bytes| bytes[0] >= 0xc0)
        .map(<[u8]>::len)
        .max()
        .unwrap()
}

/// No node exceeds the bound on node encodings, for the densest buckets:
/// one-byte keys with one-byte values (weight 4, four bytes an entry),
/// and keys and values whose entries carry the most header bytes per
/// byte of weight.
#[test]
fn node_encodings_stay_within_the_bound() {
    let bound = |n| arkiv_db_trie::max_node_len(n);
    assert!(largest_node::<1>(256, 1) <= bound(1));
    assert!(largest_node::<2>(4000, 1) <= bound(2));
    assert!(largest_node::<2>(4000, 54) <= bound(2));
    assert!(largest_node::<8>(4000, 56) <= bound(8));
    assert!(largest_node::<60>(2000, 64) <= bound(60));
    assert!(largest_node::<300>(200, 2) <= bound(300));
}

/// `put` and `delete` make the maps `insert` and `remove` make, report
/// whether the key was present, and never read the value they replace or
/// remove: on a committed map with values held by hash, each visits one
/// object fewer than its reading twin when the key is present.
#[test]
fn put_and_delete_match_insert_and_remove_without_reading_the_value() {
    let mut rng = Rng(0x5eed_0909);
    let model: BTreeMap<[u8; 8], Vec<u8>> = (0..400)
        .map(|_| (rng.key::<8>(255), rng.some_bytes(65, 40)))
        .collect();
    let (store, stored) = committed(&model);
    let present = *model.keys().nth(123).unwrap();
    let absent = [0xab; 8];
    assert!(!model.contains_key(&absent));
    let fresh = vec![0x42; 90];
    for key in [present, absent] {
        let (mut by_insert, mut by_put) = (Probe::new(), Probe::new());
        let (inserted, previous) = stored
            .insert(&key, fresh.clone(), &store, &mut by_insert)
            .unwrap();
        let (put, found) = stored
            .put(&key, fresh.clone(), &store, &mut by_put)
            .unwrap();
        assert_eq!(put.root_hash(), inserted.root_hash());
        assert_eq!(put.len(), inserted.len());
        assert_eq!(found, previous.is_some());
        assert_eq!(previous.as_ref(), model.get(&key));
        let read = u64::from(found);
        assert_eq!(by_put.nodes + read, by_insert.nodes, "put reads no value");

        let (mut by_remove, mut by_delete) = (Probe::new(), Probe::new());
        let (removed, previous) = stored.remove(&key, &store, &mut by_remove).unwrap();
        let (deleted, found) = stored.delete(&key, &store, &mut by_delete).unwrap();
        assert_eq!(deleted.root_hash(), removed.root_hash());
        assert_eq!(deleted.len(), removed.len());
        assert_eq!(found, previous.is_some());
        assert_eq!(
            by_delete.nodes + read,
            by_remove.nodes,
            "delete reads no value"
        );
        if !found {
            assert_eq!(deleted.root_hash(), stored.root_hash());
        }
    }
}
