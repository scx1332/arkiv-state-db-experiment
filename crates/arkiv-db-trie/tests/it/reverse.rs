//! Descending prefix iteration ([`MerkleMap::prefix_rev`]) and descending
//! iteration from an upper bound ([`MerkleMap::range_rev`]) against a
//! byte-ordered `BTreeMap`: in memory, reopened from a store, and through a
//! caching loader that misses part of the nodes. Every prefix length is
//! tried, from the empty one (the whole map) to whole keys and past them,
//! with prefixes drawn from present keys (so the walk ends inside buckets,
//! extensions and branches) and at random (mostly absent); each prefix with
//! upper bounds at present keys, beside them, cut short or extended, at
//! the prefix itself, and above and below every key that starts with it.

use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex},
};

use crate::support::Rng;
use arkiv_db_trie::{
    MemoryNodeStore, MemoryOnly, MerkleMap, NodeBox, NodeLoader, ObjectId, Probe, Staged,
    TrieError,
    order::{ByteKey, encode_bytes},
};

/// The model's entries whose (encoded) keys start with `prefix`, last first.
fn expected<K: Clone>(model: &BTreeMap<Vec<u8>, (K, Vec<u8>)>, prefix: &[u8]) -> Vec<(K, Vec<u8>)> {
    let mut entries: Vec<(K, Vec<u8>)> = model
        .range(prefix.to_vec()..)
        .take_while(|(encoded, _)| encoded.starts_with(prefix))
        .map(|(_, entry)| entry.clone())
        .collect();
    entries.reverse();
    entries
}

/// The model's entries whose (encoded) keys start with `prefix` and are at
/// most `upper`, last first.
fn expected_below<K: Clone>(
    model: &BTreeMap<Vec<u8>, (K, Vec<u8>)>,
    prefix: &[u8],
    upper: &[u8],
) -> Vec<(K, Vec<u8>)> {
    let mut entries: Vec<(K, Vec<u8>)> = model
        .range(prefix.to_vec()..)
        .take_while(|(encoded, _)| encoded.starts_with(prefix))
        .filter(|(encoded, _)| encoded.as_slice() <= upper)
        .map(|(_, entry)| entry.clone())
        .collect();
    entries.reverse();
    entries
}

fn descend<K, L>(
    map: &MerkleMap<K, Vec<u8>>,
    prefix: &[u8],
    loader: &L,
) -> (Vec<(K, Vec<u8>)>, Probe)
where
    K: arkiv_db_trie::TrieKey,
    L: NodeLoader<Vec<u8>, Error = TrieError>,
{
    let mut walk = map.prefix_rev(prefix, loader);
    let entries = walk.by_ref().collect::<Result<Vec<_>, _>>().unwrap();
    (entries, walk.probe())
}

fn descend_from<K, L>(
    map: &MerkleMap<K, Vec<u8>>,
    prefix: &[u8],
    upper: &[u8],
    loader: &L,
) -> (Vec<(K, Vec<u8>)>, Probe)
where
    K: arkiv_db_trie::TrieKey,
    L: NodeLoader<Vec<u8>, Error = TrieError>,
{
    let mut walk = map.range_rev(prefix, upper, loader);
    let entries = walk.by_ref().collect::<Result<Vec<_>, _>>().unwrap();
    (entries, walk.probe())
}

/// Upper bounds worth trying with `prefix` against `encoded` keys: present
/// keys that start with it, each one byte lower and higher at its end, cut
/// short and extended; the prefix itself and extended; and random bytes.
fn uppers(rng: &mut Rng, encoded: &[Vec<u8>], prefix: &[u8]) -> Vec<Vec<u8>> {
    let mut out = vec![Vec::new(), prefix.to_vec(), vec![0xff; 8]];
    let mut past = prefix.to_vec();
    past.push(rng.next() as u8);
    out.push(past);
    let inside: Vec<&Vec<u8>> = encoded
        .iter()
        .filter(|key| key.starts_with(prefix))
        .collect();
    for _ in 0..4 {
        if inside.is_empty() {
            break;
        }
        let key = inside[rng.below(inside.len())];
        out.push(key.clone());
        let last = key.len() - 1;
        for step in [1u8, 0xff] {
            let mut near = key.clone();
            near[last] = near[last].wrapping_add(step);
            out.push(near);
        }
        out.push(key[..rng.below(key.len() + 1)].to_vec());
        let mut longer = key.clone();
        longer.push(rng.next() as u8);
        out.push(longer);
    }
    for _ in 0..3 {
        let len = rng.below(6);
        out.push(rng.bytes(len));
    }
    out
}

/// Prefixes worth trying against `encoded` keys: every length of some
/// present keys, one past a key, and random bytes.
fn prefixes(rng: &mut Rng, encoded: &[Vec<u8>]) -> Vec<Vec<u8>> {
    let mut out = vec![Vec::new()];
    for _ in 0..12 {
        if encoded.is_empty() {
            break;
        }
        let key = &encoded[rng.below(encoded.len())];
        for len in 0..=key.len() {
            out.push(key[..len].to_vec());
        }
        let mut past = key.clone();
        past.push(rng.next() as u8);
        out.push(past);
    }
    for _ in 0..12 {
        let len = rng.below(5);
        out.push(rng.bytes(len));
    }
    out
}

/// Decoded nodes by id.
type Nodes = HashMap<ObjectId, Arc<NodeBox<Vec<u8>>>>;

/// A loader with a decoded-node cache that keeps only every other node it
/// loads, so a walk mixes hits and misses.
struct ForgetfulCache<'a> {
    store: &'a MemoryNodeStore,
    /// The cached nodes and the loads so far.
    cache: Mutex<(Nodes, u64)>,
}

impl NodeLoader<Vec<u8>> for ForgetfulCache<'_> {
    type Error = TrieError;

    fn read(&self, id: &ObjectId) -> Result<Option<Vec<u8>>, TrieError> {
        NodeLoader::<Vec<u8>>::read(self.store, id)
    }

    fn load(&self, id: &ObjectId) -> Result<Arc<NodeBox<Vec<u8>>>, TrieError> {
        let mut cache = self.cache.lock().unwrap();
        if let Some(node) = cache.0.get(id) {
            return Ok(Arc::clone(node));
        }
        let bytes = self.read(id)?.ok_or(TrieError::Missing { id: *id })?;
        let node = NodeBox::decode_stored(id, &bytes)?;
        cache.1 += 1;
        if cache.1.is_multiple_of(2) {
            cache.0.insert(*id, Arc::clone(&node));
        }
        Ok(node)
    }
}

/// Builds `model` into a map in memory, then commits it and reopens it
/// from its root, and checks every prefix's descending walk, whole and
/// from each upper bound, in memory, through the store and through the
/// forgetful cache: the entries, their order, the same node visits on
/// every path, and no more visits from a bound than for the whole prefix.
fn check_everywhere<K>(model: &BTreeMap<Vec<u8>, (K, Vec<u8>)>, rng: &mut Rng)
where
    K: arkiv_db_trie::TrieKey + Clone + PartialEq + std::fmt::Debug,
{
    let mut memory = MerkleMap::<K, Vec<u8>>::new();
    for (key, value) in model.values() {
        memory = memory
            .insert(key, value.clone(), &MemoryOnly, &mut Probe::new())
            .unwrap()
            .0;
    }
    let mut staged = Staged::new();
    memory.stage(&mut staged);
    let mut store = MemoryNodeStore::new();
    store.commit(&staged);
    let stored = MerkleMap::<K, Vec<u8>>::from_root(memory.root_hash(), memory.len()).unwrap();
    let cache = ForgetfulCache {
        store: &store,
        cache: Mutex::new((HashMap::new(), 0)),
    };
    let encoded: Vec<Vec<u8>> = model.keys().cloned().collect();
    for prefix in prefixes(rng, &encoded) {
        let want = expected(model, &prefix);
        let (in_memory, memory_probe) = descend(&memory, &prefix, &MemoryOnly);
        assert_eq!(in_memory, want, "in memory, prefix {prefix:02x?}");
        let reads = store.reads();
        let (from_store, store_probe) = descend(&stored, &prefix, &store);
        assert_eq!(from_store, want, "from the store, prefix {prefix:02x?}");
        assert_eq!(store.reads() - reads, store_probe.loads, "every load reads");
        assert_eq!(store_probe.nodes, memory_probe.nodes, "visits are content");
        let (cached, cached_probe) = descend(&stored, &prefix, &cache);
        assert_eq!(cached, want, "through the cache, prefix {prefix:02x?}");
        assert_eq!(cached_probe, store_probe, "cache hits count like loads");
        // A walk stopped early visits no more than the whole walk.
        if !want.is_empty() {
            let take = 1 + rng.below(want.len());
            let mut walk = stored.prefix_rev(&prefix, &store);
            let first: Vec<_> = walk.by_ref().take(take).map(Result::unwrap).collect();
            assert_eq!(first, want[..take]);
            assert!(walk.probe().nodes <= store_probe.nodes);
        }
        for upper in uppers(rng, &encoded, &prefix) {
            let want = expected_below(model, &prefix, &upper);
            let label = format!("prefix {prefix:02x?}, upper {upper:02x?}");
            let (in_memory, bounded_memory) = descend_from(&memory, &prefix, &upper, &MemoryOnly);
            assert_eq!(in_memory, want, "in memory, {label}");
            let reads = store.reads();
            let (from_store, bounded) = descend_from(&stored, &prefix, &upper, &store);
            assert_eq!(from_store, want, "from the store, {label}");
            assert_eq!(store.reads() - reads, bounded.loads, "every load reads");
            assert_eq!(bounded.nodes, bounded_memory.nodes, "visits are content");
            let (cached, cached_probe) = descend_from(&stored, &prefix, &upper, &cache);
            assert_eq!(cached, want, "through the cache, {label}");
            assert_eq!(cached_probe, bounded, "cache hits count like loads");
            assert!(bounded.nodes <= store_probe.nodes, "{label}");
            if !want.is_empty() {
                let take = 1 + rng.below(want.len());
                let mut walk = stored.range_rev(&prefix, &upper, &store);
                let first: Vec<_> = walk.by_ref().take(take).map(Result::unwrap).collect();
                assert_eq!(first, want[..take]);
                assert!(walk.probe().nodes <= bounded.nodes);
            }
        }
    }
}

#[test]
fn fixed_keys_descend_every_prefix_as_the_model() {
    let mut rng = Rng(23);
    for (size, alphabet, max_value) in [
        (0usize, 4u8, 8usize),
        (1, 4, 8),
        (2, 4, 8),
        (9, 3, 8),
        (60, 4, 40),
        (400, 5, 90),
        (2_000, 16, 20),
        (3_000, 255, 8),
    ] {
        let mut model = BTreeMap::new();
        for _ in 0..size {
            let key = rng.key::<5>(alphabet);
            let value = rng.value(max_value);
            model.insert(key.to_vec(), (key, value));
        }
        check_everywhere(&model, &mut rng);
    }
}

#[test]
fn variable_keys_descend_every_prefix_as_the_model() {
    // Escaped, terminated byte strings over an alphabet rich in 00, 01
    // and ff: raw strings that are prefixes of each other, whose encodings
    // are not, as name ‖ tag ‖ value term keys are.
    const ALPHABET: [u8; 6] = [0x00, 0x01, 0x02, b'a', b'b', 0xff];
    let mut rng = Rng(29);
    for size in [1usize, 7, 80, 700] {
        let mut model = BTreeMap::new();
        for _ in 0..size {
            let len = rng.below(9);
            let raw: Vec<u8> = (0..len)
                .map(|_| ALPHABET[rng.below(ALPHABET.len())])
                .collect();
            let mut encoded = Vec::new();
            encode_bytes(&raw, &mut encoded);
            let max = if rng.below(2) == 0 { 8 } else { 80 };
            let value = rng.value(max);
            model.insert(encoded, (ByteKey::<12>(raw), value));
        }
        check_everywhere(&model, &mut rng);
    }
}

#[test]
fn a_bound_starts_the_walk_below_the_keys_above_it() {
    let mut rng = Rng(37);
    let mut memory = MerkleMap::<[u8; 6], Vec<u8>>::new();
    let mut keys = Vec::new();
    for _ in 0..4_000 {
        let mut key = rng.key::<6>(255);
        key[0] = 7;
        keys.push(key);
        memory = memory
            .insert(&key, rng.value(20), &MemoryOnly, &mut Probe::new())
            .unwrap()
            .0;
    }
    keys.sort_unstable();
    keys.dedup();
    let mut staged = Staged::new();
    memory.stage(&mut staged);
    let mut store = MemoryNodeStore::new();
    store.commit(&staged);
    let stored =
        MerkleMap::<[u8; 6], Vec<u8>>::from_root(memory.root_hash(), memory.len()).unwrap();
    // A key a tenth of the way up: the five entries at and below it.
    let upper = keys[keys.len() / 10];
    let want: Vec<[u8; 6]> = keys[..=keys.len() / 10]
        .iter()
        .rev()
        .take(5)
        .copied()
        .collect();
    let mut bounded = stored.range_rev(&[7], &upper, &store);
    let first: Vec<[u8; 6]> = bounded
        .by_ref()
        .take(5)
        .map(|entry| entry.unwrap().0)
        .collect();
    assert_eq!(first, want);
    // The whole prefix walk reaches them after every key above.
    let mut whole = stored.prefix_rev(&[7], &store);
    let skipped = whole
        .by_ref()
        .map(|entry| entry.unwrap().0)
        .take_while(|key| *key > upper)
        .count();
    assert_eq!(skipped, keys.len() - keys.len() / 10 - 1);
    assert!(
        bounded.probe().nodes * 20 < whole.probe().nodes,
        "{:?} {:?}",
        bounded.probe(),
        whole.probe()
    );
    // A bound above or below every key with the prefix.
    let all = stored.range_rev(&[7], &[8], &store).count();
    assert_eq!(all, keys.len());
    assert_eq!(stored.range_rev(&[7], &[6, 0xff], &store).count(), 0);
    assert_eq!(stored.range_rev(&[7], &[], &store).count(), 0);
    assert_eq!(stored.range_rev(&[7], &[6], &store).probe(), Probe::new());
}

#[test]
fn a_failed_load_ends_the_walk_with_its_error() {
    let mut rng = Rng(31);
    let mut memory = MerkleMap::<[u8; 4], Vec<u8>>::new();
    for _ in 0..300 {
        let key = rng.key::<4>(8);
        memory = memory
            .insert(&key, rng.value(40), &MemoryOnly, &mut Probe::new())
            .unwrap()
            .0;
    }
    let stored =
        MerkleMap::<[u8; 4], Vec<u8>>::from_root(memory.root_hash(), memory.len()).unwrap();
    let empty = MemoryNodeStore::new();
    let mut walk = stored.prefix_rev(&[], &empty);
    assert_eq!(
        walk.next(),
        Some(Err(TrieError::Missing {
            id: memory.root_hash()
        }))
    );
    assert_eq!(walk.next(), None, "ends after the error");
    // Nothing is visited before the first step.
    assert_eq!(stored.prefix_rev(&[1], &empty).probe(), Probe::new());
    let mut walk = stored.range_rev(&[], &[3, 3], &empty);
    assert_eq!(walk.probe(), Probe::new());
    assert_eq!(
        walk.next(),
        Some(Err(TrieError::Missing {
            id: memory.root_hash()
        }))
    );
    assert_eq!(walk.next(), None, "ends after the error");
}
