//! Root hashes pinned from a second implementation of the layout.
//!
//! `scripts/state-layout-3-vectors.py` computes the roots (and the number of
//! stored objects) of the data sets below from `docs/state-trie.md` alone,
//! in Python, sharing no code with this crate or with `tests/support`. Every
//! way this crate builds a map must arrive at the same root: inserts in any
//! order, removals and re-inserts in memory and through a store (so that
//! splits, merges and collapses load committed siblings), and the builder
//! from sorted input. Regenerate the table with the script after a deliberate
//! change of the layout.

use std::collections::BTreeMap;

use crate::support::Rng;
use arkiv_db_trie::{
    CodecError, MemoryNodeStore, MemoryOnly, MerkleMap, ObjectId, Probe, SortedTrieBuilder,
    StageError, Staged, TrieKey, TryObjectSink,
};

#[derive(Clone, Debug, PartialEq, Eq)]
struct Raw(Vec<u8>);

impl TrieKey for Raw {
    const MAX_LEN: usize = 2048;

    fn encode(&self) -> Vec<u8> {
        self.0.clone()
    }

    fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        Ok(Self(bytes.to_vec()))
    }
}

type Entries = Vec<(Vec<u8>, Vec<u8>)>;
type Map = MerkleMap<Raw, Vec<u8>>;

fn sequential(count: u64, value_len: u64) -> Entries {
    (0..count)
        .map(|i| {
            let value = (0..value_len).map(|j| 1 + ((i + j) % 251) as u8).collect();
            (i.to_be_bytes().to_vec(), value)
        })
        .collect()
}

fn random_fixed(seed: u64, count: usize, key_len: usize, value_len: usize) -> Entries {
    let mut rng = Rng(seed);
    (0..count)
        .map(|_| {
            let key = rng.bytes(key_len);
            (key, rng.bytes(value_len))
        })
        .collect()
}

fn random_mixed(seed: u64, count: usize, key_len: usize, max_value: usize) -> Entries {
    let mut rng = Rng(seed);
    (0..count)
        .map(|_| {
            let key = rng.bytes(key_len);
            let len = 1 + rng.below(max_value);
            (key, rng.bytes(len))
        })
        .collect()
}

fn length_prefixed(seed: u64, count: usize, max_key: usize, max_value: usize) -> Entries {
    let mut rng = Rng(seed);
    (0..count)
        .map(|_| {
            let len = 1 + rng.below(max_key);
            let mut key = vec![len as u8];
            key.extend(rng.bytes(len));
            let len = 1 + rng.below(max_value);
            (key, rng.bytes(len))
        })
        .collect()
}

fn shared_prefix(seed: u64, count: u32, value_len: usize) -> Entries {
    let mut rng = Rng(seed);
    (0..count)
        .map(|i| {
            let mut key = vec![0xab; 20];
            key.extend(i.wrapping_mul(7919).to_be_bytes());
            (key, rng.bytes(value_len))
        })
        .collect()
}

fn boundary_values(seed: u64, count: usize) -> Entries {
    let mut rng = Rng(seed);
    (0..count)
        .map(|i| {
            let key = rng.bytes(16);
            (key, rng.bytes(64 + i % 2))
        })
        .collect()
}

/// Name, data set, root, number of stored objects: the output of
/// `scripts/state-layout-3-vectors.py --objects`.
type Vector = (&'static str, fn() -> Entries, &'static str, usize);

#[rustfmt::skip]
const VECTORS: &[Vector] = &[
    ("one entry", || sequential(1, 1), "03cbda583e3a4b5f163aadf89a28f01b336c5a54cc34854bbeda03b38b4c23e5", 1),
    ("two entries", || sequential(2, 1), "b7fe99a80260cc112a4a9067fe7bc7cfebd3a418da3044eaf9e00a5376e10545", 1),
    ("one bucket", || sequential(300, 1), "c5f558a2301a61cd9fb0f6ab4410e5d8fdab9a6686ee341013a3db8f03f36b85", 1),
    ("weight exactly W", || sequential(64, 54), "81087c81da0fe3312c65d3043369c37b4cc9dd776388533cf3567159d3ac9610", 1),
    ("weight W + 64", || sequential(65, 54), "17651d8a22a530905437acadffb2762593f9fc801d8826e10c7be31f88cfa868", 7),
    ("counters", || sequential(5000, 1), "cc54500a1228505d2c21616fce510cd912e7f8915f2ac225c41cbd633585087c", 24),
    ("random keys", || random_fixed(11, 3000, 32, 40), "a8fa61489ac55602390a0c8c6833b496c1db59225ab284d326ef25f8a00510ce", 273),
    ("inline and hashed", || random_mixed(12, 2000, 32, 200), "8854572805f09ff08eaee60262d8bdb05951468ab2f3280955d56cbf3313dd94", 1626),
    ("variable keys", || length_prefixed(13, 2500, 60, 130), "ab5aab21d5a9c2f770e9d8f45372e2a00bcfc1d9817cae40222c8b61fd395d9a", 1370),
    ("shared prefix", || shared_prefix(14, 4000, 65), "8600bed9a64d090f4917234154cf7e15058e43b7d70b70e6d4c95f3c0844715f", 4515),
    ("values of 64 and 65", || boundary_values(15, 200), "33d03353283255d0aaf54298b20b78aac4d72b6b52ef366ab966f311c678966b", 117),
    ("one heavy entry", || random_fixed(16, 1, 2000, 3000), "fcf633dc8805178e069560b87f0501c0fe3223eb95f67b5404e047b199c54d79", 2),
    ("two heavy entries", || random_fixed(17, 2, 2040, 64), "f27009bca1def7983ae69c02a5b3e3d36414013f99777a08574d990eee2da95e", 3),
];

fn insert_all<'a>(entries: impl Iterator<Item = &'a (Vec<u8>, Vec<u8>)>) -> Map {
    let mut map = Map::new();
    for (key, value) in entries {
        map = map
            .insert(
                &Raw(key.clone()),
                value.clone(),
                &MemoryOnly,
                &mut Probe::new(),
            )
            .unwrap()
            .0;
    }
    map
}

fn objects(map: &Map) -> BTreeMap<ObjectId, Vec<u8>> {
    let mut staged = Staged::new();
    map.stage(&mut staged);
    staged.into_objects().into_iter().collect()
}

struct Sink(Staged);

impl TryObjectSink for Sink {
    type Error = StageError;

    fn record(&mut self, id: ObjectId, bytes: &[u8]) -> Result<(), Self::Error> {
        arkiv_db_trie::ObjectSink::record(&mut self.0, id, bytes);
        Ok(())
    }
}

#[test]
fn every_construction_matches_the_second_implementation() {
    for (name, entries, root, object_count) in VECTORS {
        let entries = entries();
        let root: ObjectId = root.parse().unwrap();
        // A later entry replaces an earlier one with the same key.
        let model: BTreeMap<Vec<u8>, Vec<u8>> = entries.iter().cloned().collect();

        let forward = insert_all(entries.iter());
        assert_eq!(forward.root_hash(), root, "{name}: inserts in order");
        assert_eq!(forward.len(), model.len() as u64, "{name}");
        let forward_objects = objects(&forward);
        assert_eq!(forward_objects.len(), *object_count, "{name}: objects");

        let unique: Entries = model.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        let backward = insert_all(unique.iter().rev());
        assert_eq!(backward.root_hash(), root, "{name}: reversed inserts");

        // Remove a third in memory, compare with building the rest directly,
        // then put it back.
        let mut churned = forward.clone();
        for (key, _) in unique.iter().step_by(3) {
            churned = churned
                .remove(&Raw(key.clone()), &MemoryOnly, &mut Probe::new())
                .unwrap()
                .0;
        }
        let rest: Entries = unique
            .iter()
            .enumerate()
            .filter(|(index, _)| index % 3 != 0)
            .map(|(_, entry)| entry.clone())
            .collect();
        assert_eq!(
            churned.root_hash(),
            insert_all(rest.iter()).root_hash(),
            "{name}: removals"
        );
        for (key, value) in unique.iter().step_by(3) {
            churned = churned
                .insert(
                    &Raw(key.clone()),
                    value.clone(),
                    &MemoryOnly,
                    &mut Probe::new(),
                )
                .unwrap()
                .0;
        }
        assert_eq!(churned.root_hash(), root, "{name}: removals and re-inserts");

        // The same through a store, one committed version per pass, so that
        // merges and collapses load committed siblings and value objects.
        let mut store = MemoryNodeStore::new();
        let mut staged = Staged::new();
        forward.stage(&mut staged);
        store.commit(&staged);
        let mut stored = forward.to_stored();
        for (key, _) in unique.iter().skip(1).step_by(2) {
            stored = stored
                .remove(&Raw(key.clone()), &store, &mut Probe::new())
                .unwrap()
                .0;
        }
        let mut staged = Staged::new();
        stored.stage(&mut staged);
        store.commit(&staged);
        let mut stored = stored.to_stored();
        for (key, value) in unique.iter().skip(1).step_by(2).rev() {
            stored = stored
                .insert(&Raw(key.clone()), value.clone(), &store, &mut Probe::new())
                .unwrap()
                .0;
        }
        assert_eq!(stored.root_hash(), root, "{name}: through a store");

        let mut builder = SortedTrieBuilder::<Raw>::new();
        let mut sink = Sink(Staged::new());
        for (key, value) in &model {
            builder.push(key, value, &mut sink).unwrap();
        }
        let (built, len) = builder.finish(&mut sink).unwrap();
        assert_eq!(
            (built, len),
            (root, model.len() as u64),
            "{name}: sorted builder"
        );
        let built_objects: BTreeMap<_, _> = sink.0.into_objects().into_iter().collect();
        assert_eq!(
            built_objects, forward_objects,
            "{name}: sorted builder objects"
        );
    }
}
