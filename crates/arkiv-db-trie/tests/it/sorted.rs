//! Streaming construction must preserve both the root and the exact object
//! set: the persistent map's staging and the reference construction's
//! objects, byte for byte, value objects included.

use std::collections::BTreeMap;

use crate::support::{Rng, reference};
use arkiv_db_trie::{
    CodecError, EMPTY_ROOT_HASH, Locator, MemoryNodeStore, MemoryOnly, MerkleMap, ObjectId,
    ObjectSink, Probe, SortedTrieBuilder, SortedTrieError, StageError, Staged, StoredRef, TrieKey,
    TryObjectSink,
    order::{ByteKey, encode_bytes},
    walk,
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

#[derive(Default)]
struct Sink {
    staged: Staged,
    calls: usize,
    fail_at: Option<usize>,
}

impl TryObjectSink for Sink {
    type Error = StageError;

    fn record(&mut self, id: ObjectId, bytes: &[u8]) -> Result<Locator, Self::Error> {
        self.calls += 1;
        if self.fail_at == Some(self.calls) {
            return Err(StageError::VisitLimit);
        }
        Ok(self.staged.record(id, bytes))
    }
}

fn check(model: &BTreeMap<Vec<u8>, Vec<u8>>) -> Sink {
    let mut oracle = MerkleMap::<Raw, Vec<u8>>::new();
    // A different insertion order also exercises canonical shape.
    for (key, value) in model.iter().rev() {
        oracle = oracle
            .insert(
                &Raw(key.clone()),
                value.clone(),
                &MemoryOnly,
                &mut Probe::new(),
            )
            .unwrap()
            .0;
    }
    let mut expected = Staged::new();
    oracle.stage(&mut expected);

    let mut builder = SortedTrieBuilder::<Raw>::new();
    let mut actual = Sink::default();
    for (key, value) in model {
        builder.push(key, value, &[], &mut actual).unwrap();
    }
    assert_eq!(builder.len(), model.len() as u64);
    let (root, locator, len) = builder.finish(&mut actual).unwrap();
    assert_eq!((root, len), (oracle.root_hash(), oracle.len()));
    assert_eq!(root, reference::root(model));
    assert_eq!(
        crate::support::canonical_objects(actual.staged.objects()),
        reference::object_bytes(model),
        "streaming emits exactly the reference's objects"
    );
    assert_eq!(
        crate::support::resolved(actual.staged.objects(), &BTreeMap::new()),
        crate::support::resolved(expected.objects(), &BTreeMap::new()),
        "streaming emits exactly the persistent trie's stored forms"
    );

    let mut store = MemoryNodeStore::new();
    store.commit(&actual.staged);
    let reopened =
        MerkleMap::<Raw, Vec<u8>>::from_stored(StoredRef::new(root, locator.unwrap()), len)
            .unwrap();
    let recovered = reopened
        .iter(&store)
        .map(|entry| entry.map(|(key, value)| (key.0, value)))
        .collect::<Result<BTreeMap<_, _>, _>>()
        .unwrap();
    assert_eq!(recovered, *model);
    for (key, value) in model.iter().step_by((model.len() / 8).max(1)) {
        let proof = reopened
            .prove(&Raw(key.clone()), &store, &mut Probe::new())
            .unwrap();
        assert_eq!(walk(root, key, &proof), Ok(Some(value.clone())));
    }
    actual
}

#[test]
fn empty_single_inline_root_and_inline_children() {
    let mut sink = Sink::default();
    let empty = SortedTrieBuilder::<Raw>::new();
    assert!(empty.is_empty());
    assert_eq!(empty.finish(&mut sink), Ok((EMPTY_ROOT_HASH, None, 0)));
    assert_eq!(sink.calls, 0);

    // Both an empty encoded key and an ordinary key are valid singleton maps.
    for key in [vec![], vec![0x12]] {
        let sink = check(&BTreeMap::from([(key, vec![1])]));
        assert_eq!(sink.staged.len(), 1);
        assert!(
            sink.staged.objects()[0].stored.len() < 32,
            "inline roots are emitted"
        );
    }
    // Tiny entries: one small bucket, the root.
    let sink = check(&BTreeMap::from([
        (vec![0x12, 0x30], vec![1]),
        (vec![0x12, 0x31], vec![2]),
    ]));
    assert_eq!(sink.staged.len(), 1);
    // Two keys of 2,047 bytes parting at their last nibble weigh 2 · 2,050:
    // an extension over the 4,093 shared nibbles (the root), a branch of 28
    // bytes inline in it, and two one-entry buckets of 5 bytes inline in
    // the branch.
    let mut low = vec![0x77; 2047];
    let mut high = low.clone();
    low[2046] = 0x70;
    high[2046] = 0x71;
    let sink = check(&BTreeMap::from([(low, vec![1]), (high, vec![2])]));
    assert_eq!(
        sink.staged.len(),
        1,
        "inline descendants are not separate objects"
    );
}

#[test]
fn values_over_64_bytes_and_recursive_splits() {
    // Values of 1 to 200 bytes, held in buckets and as value objects, some
    // repeated (one object for several keys).
    for seed in 0..12 {
        let mut rng = Rng(100 + seed);
        let mut model = BTreeMap::new();
        for _ in 0..400 {
            let mut key = Vec::new();
            encode_bytes(&rng.some_bytes(1, 30), &mut key);
            let len = 1 + rng.below(200);
            let byte = rng.below(4) as u8;
            model.insert(key, vec![byte; len]);
        }
        check(&model);
    }
    // Keys sharing a long prefix around the threshold: recursive splits.
    for heavy in [1, 2, 3, 6] {
        let mut model = BTreeMap::new();
        for index in 0..heavy {
            let mut key = vec![0x5a; 1400];
            key[1399] = index;
            model.insert(key, vec![index; 1]);
        }
        let mut apart = vec![0x5a; 1400];
        apart[0] = 0x6a;
        model.insert(apart, vec![9]);
        for extra in 0..6u8 {
            model.insert(vec![0x10 + extra, 0x00], vec![extra; 70]);
        }
        check(&model);
    }
}

#[test]
fn variable_keys_long_extensions_and_rlp_boundaries() {
    let sizes = [1, 2, 25, 26, 27, 28, 29, 30, 31, 32, 33, 55, 56, 80, 256];
    let mut model = BTreeMap::new();
    for (index, size) in sizes.into_iter().enumerate() {
        for length in [0, 1, 31, 32, 33, 127, 512, 900] {
            let mut raw = vec![0x56; length];
            raw.push(index as u8);
            let mut key = Vec::new();
            encode_bytes(&raw, &mut key);
            model.insert(key, vec![index as u8; size]);
        }
    }
    // Force all sixteen slots of branches to fill.
    for first in 0..=255 {
        model.insert(ByteKey::<16>(vec![first, 0x55]).encode(), vec![first; 33]);
    }
    check(&model);
}

#[test]
fn random_sorted_streams_match_merkle_map_objects() {
    for seed in 0..24 {
        let mut rng = Rng(seed);
        let mut model = BTreeMap::new();
        for index in 0..300 {
            let len = rng.below(80);
            let mut raw = Vec::new();
            for _ in 0..len {
                raw.push(rng.below(if seed % 2 == 0 { 3 } else { 256 }) as u8);
            }
            let mut key = Vec::new();
            encode_bytes(&raw, &mut key);
            let value_len = if index % 2 == 0 { 1 } else { 1 + rng.below(90) };
            model.insert(key, vec![rng.below(256) as u8; value_len]);
        }
        check(&model);
    }
}

#[test]
fn input_errors_preserve_frontier_and_allow_corrected_input() {
    let mut builder = SortedTrieBuilder::<Raw>::new();
    let mut sink = Sink::default();
    builder
        .push(&[0x12, 0x34], &[1; 40], &[], &mut sink)
        .unwrap();
    builder
        .push(&[0x12, 0x35], &[2; 40], &[], &mut sink)
        .unwrap();
    let calls = sink.calls;
    for (key, value, error) in [
        (vec![0x12, 0x35], vec![3], SortedTrieError::OutOfOrder),
        (vec![0x12, 0x30], vec![3], SortedTrieError::OutOfOrder),
        (vec![0x12], vec![3], SortedTrieError::KeyNotPrefixFree),
        (
            vec![0x12, 0x35, 0x01],
            vec![3],
            SortedTrieError::KeyNotPrefixFree,
        ),
        (vec![0x13], vec![], SortedTrieError::EmptyValue),
        (
            vec![0x13; Raw::MAX_LEN + 1],
            vec![3],
            SortedTrieError::KeyTooLong {
                len: Raw::MAX_LEN + 1,
                max: Raw::MAX_LEN,
            },
        ),
    ] {
        assert_eq!(builder.push(&key, &value, &[], &mut sink), Err(error));
        assert_eq!(builder.len(), 2);
        assert_eq!(sink.calls, calls, "invalid input must not emit anything");
    }
    builder.push(&[0x13], &[3; 40], &[], &mut sink).unwrap();
    let (root, _, len) = builder.finish(&mut sink).unwrap();
    let model = BTreeMap::from([
        (vec![0x12, 0x34], vec![1; 40]),
        (vec![0x12, 0x35], vec![2; 40]),
        (vec![0x13], vec![3; 40]),
    ]);
    let expected = check(&model);
    let mut store = MemoryNodeStore::new();
    store.commit(&expected.staged);
    let root = StoredRef::new(root, expected.staged.objects().last().unwrap().locator);
    let reopened = MerkleMap::<Raw, Vec<u8>>::from_stored(root, len).unwrap();
    let recovered = reopened
        .iter(&store)
        .map(|entry| entry.map(|(key, value)| (key.0, value)))
        .collect::<Result<BTreeMap<_, _>, _>>()
        .unwrap();
    assert_eq!(recovered, model);
}

#[test]
fn sink_errors_abort_immediately_and_poison_the_builder() {
    // Two keys of 2,040 bytes and 10-byte values weigh 2 · 2,052 > W: the
    // second push makes their branch a branch for good and emits the first
    // key's bucket; the third push completes the second key's bucket, the
    // branch and the extension above it. Fail each emission of the third
    // push in turn and ensure no subsequent output or root can escape.
    let key = |first: u8, second: u8| {
        let mut key = vec![0u8; 2040];
        key[0] = first;
        key[1] = second;
        key
    };
    for fail_at in 2..=4 {
        let mut builder = SortedTrieBuilder::<Raw>::new();
        let mut sink = Sink {
            fail_at: Some(fail_at),
            ..Sink::default()
        };
        builder
            .push(&key(0x12, 0x30), &[1; 10], &[], &mut sink)
            .unwrap();
        builder
            .push(&key(0x12, 0x31), &[2; 10], &[], &mut sink)
            .unwrap();
        assert_eq!(sink.calls, 1);
        assert_eq!(
            builder.push(&key(0x22, 0), &[3; 10], &[], &mut sink),
            Err(SortedTrieError::Sink(StageError::VisitLimit))
        );
        assert_eq!(sink.calls, fail_at);
        assert_eq!(
            builder.push(&[0x23], &[3], &[], &mut sink),
            Err(SortedTrieError::Failed)
        );
        assert_eq!(builder.finish(&mut sink), Err(SortedTrieError::Failed));
        assert_eq!(sink.calls, fail_at);
    }
}

#[test]
fn finish_propagates_inline_and_hashed_root_sink_errors() {
    for size in [1, 40] {
        let mut builder = SortedTrieBuilder::<Raw>::new();
        let mut sink = Sink {
            fail_at: Some(1),
            ..Sink::default()
        };
        builder
            .push(&[0x12], &vec![1; size], &[], &mut sink)
            .unwrap();
        assert_eq!(
            builder.finish(&mut sink),
            Err(SortedTrieError::Sink(StageError::VisitLimit))
        );
        assert_eq!(sink.calls, 1);
    }
}

/// Locators passed with a value follow its value object, or the bucket
/// holding it inline after the values held by hash; a node shorter than a
/// hash reference cannot carry them.
#[test]
fn nested_locators_follow_their_value() {
    let mut builder = SortedTrieBuilder::<Raw>::new();
    let mut sink = Sink::default();
    builder.push(&[0x10], &[1; 40], &[], &mut sink).unwrap();
    builder.push(&[0x20], &[2; 40], &[7], &mut sink).unwrap();
    builder.push(&[0x30], &[3; 70], &[9], &mut sink).unwrap();
    builder.push(&[0x40], &[4; 70], &[], &mut sink).unwrap();
    let (_, root, _) = builder.finish(&mut sink).unwrap();
    let objects = sink.staged.objects();
    // The two value objects, then the bucket (the root).
    assert_eq!(objects.len(), 3);
    assert_eq!(objects[0].locators(), vec![9]);
    assert_eq!(objects[1].locators(), Vec::<Locator>::new());
    assert_eq!(root, Some(objects[2].locator));
    assert_eq!(
        objects[2].locators(),
        vec![objects[0].locator, objects[1].locator, 7]
    );

    let mut builder = SortedTrieBuilder::<Raw>::new();
    let mut sink = Sink::default();
    builder.push(&[0x10], &[1; 3], &[5], &mut sink).unwrap();
    assert_eq!(
        builder.finish(&mut sink),
        Err(SortedTrieError::InlineNested)
    );
}
