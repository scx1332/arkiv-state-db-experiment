//! Bounded preparation must reject before encoding, and abort synchronously.
//! New nodes and new value objects both spend the visit allowance and are
//! both checked against the object ceiling.

use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

use arkiv_db_trie::{
    CodecError, Locator, MemoryNodeStore, MemoryOnly, MerkleMap, ObjectId, ObjectSink, Probe,
    StageBudget, StageError, Staged, TrieValue, TryObjectSink,
};

#[derive(Clone)]
struct Measured {
    len: usize,
    calls: Arc<AtomicUsize>,
    allowed: Arc<AtomicBool>,
}

impl Measured {
    fn new(len: usize) -> Self {
        Self {
            len,
            calls: Arc::new(AtomicUsize::new(0)),
            allowed: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl TrieValue for Measured {
    fn encode(&self) -> Vec<u8> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        assert!(
            self.allowed.load(Ordering::Relaxed),
            "encoded before preflight"
        );
        vec![0x81; self.len]
    }
    fn encoded_len(&self) -> usize {
        self.len
    }
    fn decode(_: &[u8]) -> Result<Self, CodecError> {
        Err(CodecError::new("test-only value"))
    }
}

fn one<V: TrieValue>(value: V) -> MerkleMap<[u8; 1], V> {
    MerkleMap::new()
        .insert(&[0x12], value, &MemoryOnly, &mut Probe::new())
        .unwrap()
        .0
}

fn measured_size(value: &Measured, _: &mut StageBudget) -> Result<usize, StageError> {
    Ok(value.len)
}

// The callback receives the map's exact TrieValue type, not a slice.
#[allow(clippy::ptr_arg)]
fn byte_size(value: &Vec<u8>, _: &mut StageBudget) -> Result<usize, StageError> {
    Ok(value.len())
}

#[derive(Debug, PartialEq, Eq)]
enum Error {
    Stage(StageError),
    Full,
    Nested,
}

impl From<StageError> for Error {
    fn from(value: StageError) -> Self {
        Self::Stage(value)
    }
}

struct Sink {
    objects: Staged,
    calls: usize,
    allowed_calls: usize,
}

impl Sink {
    fn new(allowed_calls: usize) -> Self {
        Self {
            objects: Staged::new(),
            calls: 0,
            allowed_calls,
        }
    }
}

impl TryObjectSink for Sink {
    type Error = Error;
    fn record(&mut self, id: ObjectId, bytes: &[u8]) -> Result<Locator, Error> {
        self.calls += 1;
        if self.calls > self.allowed_calls {
            return Err(Error::Full);
        }
        Ok(self.objects.record(id, bytes))
    }
}

#[test]
fn oversize_overflow_and_zero_visit_budget_never_encode() {
    // A value of 1,024 bytes is an object of its own: 1,027 bytes framed.
    for (len, overflows) in [(1024, false), (usize::MAX, true)] {
        let value = Measured::new(len);
        let map = one(value.clone());
        let error = map
            .preflight_with(1024, &mut StageBudget::new(2), &mut measured_size)
            .unwrap_err();
        if overflows {
            assert_eq!(error, StageError::SizeOverflow);
        } else {
            assert_eq!(
                error,
                StageError::ObjectTooLarge {
                    size: 1027,
                    limit: 1024
                }
            );
        }
        assert_eq!(value.calls.load(Ordering::Relaxed), 0);
        assert_eq!(
            map.preflight_with(usize::MAX, &mut StageBudget::new(0), &mut measured_size),
            Err(StageError::VisitLimit)
        );
        let mut sink = Sink::new(usize::MAX);
        assert_eq!(
            map.try_stage_with(
                &mut sink,
                &mut StageBudget::new(0),
                &mut |_, _, _, _| Ok(())
            ),
            Err(Error::Stage(StageError::VisitLimit))
        );
        assert_eq!(sink.calls, 0);
        assert_eq!(value.calls.load(Ordering::Relaxed), 0);
    }
}

#[test]
fn already_hashed_new_objects_are_still_preflighted() {
    let value = Measured::new(512);
    value.allowed.store(true, Ordering::Relaxed);
    let map = one(value.clone());
    let _ = map.root_hash();
    value.calls.store(0, Ordering::Relaxed);
    value.allowed.store(false, Ordering::Relaxed);
    assert!(matches!(
        map.preflight_with(512, &mut StageBudget::new(2), &mut measured_size),
        Err(StageError::ObjectTooLarge { .. })
    ));
    assert_eq!(value.calls.load(Ordering::Relaxed), 0);
}

fn bucket_boundaries<const N: usize>() {
    for len in [
        1, 2, 26, 27, 28, 31, 32, 54, 55, 56, 63, 64, 65, 66, 254, 255, 256, 65535,
    ] {
        // A one-byte value >= 0x80 uses the full string framing bound.
        let map: MerkleMap<[u8; N], Vec<u8>> = MerkleMap::new()
            .insert(&[0x12; N], vec![0x81; len], &MemoryOnly, &mut Probe::new())
            .unwrap()
            .0;
        let mut reference = Staged::new();
        map.stage(&mut reference);
        // The bucket, and for a value over 64 bytes its value object.
        assert_eq!(reference.len(), if len > 64 { 2 } else { 1 });
        let size = reference
            .objects()
            .iter()
            .map(|object| object.canonical().len())
            .max()
            .unwrap();
        let visits = reference.len() as u64;
        map.preflight_with(size, &mut StageBudget::new(visits), &mut byte_size)
            .unwrap();
        assert_eq!(
            map.preflight_with(size - 1, &mut StageBudget::new(visits), &mut byte_size),
            Err(StageError::ObjectTooLarge {
                size,
                limit: size - 1
            })
        );
    }
}

#[test]
fn full_bucket_rlp_and_path_overhead_is_counted_at_boundaries() {
    bucket_boundaries::<1>();
    bucket_boundaries::<32>();
    bucket_boundaries::<55>();
    bucket_boundaries::<97>();
    // Length-only bounds intentionally allow conservative rejection of 01.
    let map = one(vec![1]);
    let mut actual = Staged::new();
    map.stage(&mut actual);
    let size = actual.objects()[0].canonical().len();
    assert!(matches!(
        map.preflight_with(size, &mut StageBudget::new(1), &mut byte_size),
        Err(StageError::ObjectTooLarge { .. })
    ));
    map.preflight_with(size + 1, &mut StageBudget::new(1), &mut byte_size)
        .unwrap();
}

#[test]
fn visit_failure_stops_preflight_before_the_next_value_callback() {
    // Three values of 100 bytes in one bucket: the bucket, then each value
    // object, is a visit.
    let value = Measured::new(100);
    let mut map: MerkleMap<[u8; 1], Measured> = MerkleMap::new();
    for key in [0x10, 0x20, 0x30] {
        map = map
            .insert(&[key], value.clone(), &MemoryOnly, &mut Probe::new())
            .unwrap()
            .0;
    }
    let mut budget = StageBudget::new(2); // The bucket, then only the first value.
    let mut callbacks = 0;
    assert_eq!(
        map.preflight_with(1024, &mut budget, &mut |v, _| {
            callbacks += 1;
            Ok(v.len)
        }),
        Err(StageError::VisitLimit)
    );
    assert_eq!(callbacks, 1);
    assert_eq!(budget.visited(), 2);
    assert_eq!(budget.remaining(), 0);
    assert_eq!(value.calls.load(Ordering::Relaxed), 0);
}

#[derive(Clone)]
struct Nested<V: TrieValue>(MerkleMap<[u8; 1], V>);

impl<V: TrieValue> TrieValue for Nested<V> {
    fn encode(&self) -> Vec<u8> {
        let mut bytes = self.0.root_hash().to_vec();
        bytes.extend_from_slice(&self.0.len().to_be_bytes());
        bytes
    }
    fn encoded_len(&self) -> usize {
        40
    }
    fn decode(_: &[u8]) -> Result<Self, CodecError> {
        Err(CodecError::new("test-only nested value"))
    }
    fn nested_count(&self) -> usize {
        usize::from(!self.0.is_empty())
    }
    fn stage_nested(&self, sink: &mut dyn ObjectSink, locators: &mut Vec<Locator>) {
        locators.extend(self.0.stage(sink));
    }
}

#[test]
fn nested_preflight_shares_the_budget_and_precedes_indirect_hashing() {
    let value = Measured::new(1024);
    let outer = one(Nested(one(value.clone())));
    // Visits: the outer bucket, the nested bucket, the nested value object
    // (1,027 bytes framed).
    for (limit, expected) in [
        (1, StageError::VisitLimit),
        (2, StageError::VisitLimit),
        (
            3,
            StageError::ObjectTooLarge {
                size: 1027,
                limit: 1024,
            },
        ),
    ] {
        let mut budget = StageBudget::new(limit);
        let result = outer.preflight_with(1024, &mut budget, &mut |nested, budget| {
            nested.0.preflight_with(1024, budget, &mut measured_size)?;
            Ok(40)
        });
        assert_eq!(result, Err(expected));
        assert_eq!(budget.visited(), limit);
        assert_eq!(value.calls.load(Ordering::Relaxed), 0);
    }
}

#[test]
fn sink_and_nested_errors_stop_at_the_first_failure() {
    // One bucket holding three values of 100 bytes: the walk visits the
    // bucket, then for each entry visits its value object, calls its nested
    // callback and records it, and records the bucket last (children
    // before parents).
    let mut map: MerkleMap<[u8; 1], Vec<u8>> = MerkleMap::new();
    for key in [0x10, 0x20, 0x30] {
        map = map
            .insert(&[key], vec![key; 100], &MemoryOnly, &mut Probe::new())
            .unwrap()
            .0;
    }
    map.preflight_with(1024, &mut StageBudget::new(4), &mut byte_size)
        .unwrap();
    let mut sink = Sink::new(1);
    let mut callbacks = 0;
    let mut budget = StageBudget::new(4);
    assert_eq!(
        map.try_stage_with(&mut sink, &mut budget, &mut |_, _, _, _| {
            callbacks += 1;
            Ok(())
        }),
        Err(Error::Full)
    );
    assert_eq!(sink.calls, 2);
    assert_eq!(sink.objects.len(), 1);
    assert_eq!(budget.visited(), 3);
    assert_eq!(callbacks, 2);

    let mut sink = Sink::new(usize::MAX);
    let mut budget = StageBudget::new(4);
    assert_eq!(
        map.try_stage_with(&mut sink, &mut budget, &mut |_, _, _, _| Err(Error::Nested)),
        Err(Error::Nested)
    );
    assert_eq!(sink.calls, 0);
    assert_eq!(budget.visited(), 2);

    let mut sink = Sink::new(usize::MAX);
    let mut budget = StageBudget::new(2);
    let mut callbacks = 0;
    assert_eq!(
        map.try_stage_with(&mut sink, &mut budget, &mut |_, _, _, _| {
            callbacks += 1;
            Ok(())
        }),
        Err(Error::Stage(StageError::VisitLimit))
    );
    assert_eq!(sink.calls, 1);
    assert_eq!(callbacks, 1);
    assert_eq!(budget.visited(), 2);
}

#[test]
fn extension_and_branch_framing_are_checked_against_the_object_ceiling() {
    // 256 keys `12 k` with 20-byte values weigh 6,144: an extension over
    // `1 2`, a branch over sixteen buckets of sixteen entries.
    let mut map: MerkleMap<[u8; 2], Vec<u8>> = MerkleMap::new();
    for key in 0_u8..=255 {
        map = map
            .insert(&[0x12, key], vec![0x81; 20], &MemoryOnly, &mut Probe::new())
            .unwrap()
            .0;
    }
    let mut objects = Staged::new();
    map.stage(&mut objects);
    let largest = objects
        .objects()
        .iter()
        .map(|object| object.canonical().len())
        .max()
        .unwrap();
    // The branch: sixteen hash references and the weight (82 18 00) under
    // a three-byte list header.
    assert_eq!(largest, 534);
    let mut budget = StageBudget::new(18);
    map.preflight_with(largest, &mut budget, &mut byte_size)
        .unwrap();
    assert_eq!(budget.visited(), 18);
    assert_eq!(
        map.preflight_with(largest - 1, &mut StageBudget::new(18), &mut byte_size),
        Err(StageError::ObjectTooLarge {
            size: largest,
            limit: largest - 1
        })
    );
}

#[test]
fn committed_inline_children_are_not_preflighted_or_reencoded() {
    // Two keys of 2,047 bytes parting at their last nibble weigh 2 · 2,050:
    // an extension (the root), a branch of 28 bytes inline in it, and two
    // one-entry buckets of 5 bytes inline in the branch.
    let key = |last: u8| {
        let mut key = [0x77; 2047];
        key[2046] = last;
        key
    };
    let mut map: MerkleMap<[u8; 2047], Vec<u8>> = MerkleMap::new();
    for last in [0x70, 0x71] {
        map = map
            .insert(&key(last), vec![0x81], &MemoryOnly, &mut Probe::new())
            .unwrap()
            .0;
    }
    let mut objects = Staged::new();
    let root = map.stage(&mut objects);
    assert_eq!(objects.len(), 1);
    let mut store = MemoryNodeStore::new();
    store.commit(&objects);
    let updated = map
        .to_stored(root)
        .insert(&key(0x70), vec![0x82], &store, &mut Probe::new())
        .unwrap()
        .0;
    let mut updated_objects = store.staging();
    updated.stage(&mut updated_objects);
    let ceiling = updated_objects.objects()[0].canonical().len();
    let reads = store.reads();
    // New: the extension, the branch and the updated bucket; the other
    // bucket is the committed inline child and neither visited nor encoded.
    let mut budget = StageBudget::new(3);
    let mut values = 0;
    updated
        .preflight_with(ceiling, &mut budget, &mut |value, _| {
            values += 1;
            assert_eq!(value, &[0x82]);
            Ok::<_, StageError>(value.len())
        })
        .unwrap();
    assert_eq!(values, 1);
    assert_eq!(budget.visited(), 3);
    let mut actual = Sink::new(1);
    actual.objects = store.staging();
    updated
        .try_stage_with(&mut actual, &mut StageBudget::new(3), &mut |_, _, _, _| {
            Ok(())
        })
        .unwrap();
    assert_eq!(actual.objects.objects(), updated_objects.objects());
    assert_eq!(store.reads(), reads);
}

#[test]
fn staging_spends_the_preflight_visits_and_skips_committed_subtrees() {
    let mut map: MerkleMap<[u8; 2], Vec<u8>> = MerkleMap::new();
    for i in 0_u16..512 {
        map = map
            .insert(
                &i.to_be_bytes(),
                vec![0x81; 1 + usize::from(i % 70)],
                &MemoryOnly,
                &mut Probe::new(),
            )
            .unwrap()
            .0;
    }
    let mut store = MemoryNodeStore::new();
    let stored = store.commit_map(&map);
    let updated = stored
        .insert(&[0, 3], vec![0x81; 60], &store, &mut Probe::new())
        .unwrap()
        .0;
    let before = store.reads();
    let mut budget = StageBudget::new(100);
    updated
        .preflight_with(4096, &mut budget, &mut byte_size)
        .unwrap();
    assert!(budget.visited() <= 6);
    let preflight_visits = budget.visited();
    let mut budget = StageBudget::new(preflight_visits);
    updated
        .try_stage_with(
            &mut Sink::new(usize::MAX),
            &mut budget,
            &mut |_, _, _, _| Ok(()),
        )
        .unwrap();
    assert_eq!(budget.visited(), preflight_visits);
    assert_eq!(store.reads(), before);
    stored
        .preflight_with(0, &mut StageBudget::new(0), &mut |_,
                                                           _|
         -> Result<
            usize,
            StageError,
        > {
            panic!("stored value callback")
        })
        .unwrap();
    stored
        .try_stage_with(
            &mut Sink::new(0),
            &mut StageBudget::new(0),
            &mut |_, _, _, _| panic!("stored nested callback"),
        )
        .unwrap();
}

/// The same canonical bucket is two stored forms: as a plain value it holds
/// no locator, as a value naming a nested map it holds the nested root's.
/// The value type decides, never the bytes, and nothing is shared.
#[test]
fn equal_canonical_bytes_get_the_locators_their_value_type_names() {
    let nested = Nested(one(vec![0x81; 64]));
    let outer = one(nested.clone());
    outer
        .preflight_with(1024, &mut StageBudget::new(2), &mut |nested, budget| {
            nested.0.preflight_with(1024, budget, &mut byte_size)?;
            Ok::<_, StageError>(40)
        })
        .unwrap();
    let plain = one(nested.encode());
    assert_eq!(outer.root_hash(), plain.root_hash());
    let mut actual = Sink::new(usize::MAX);
    let mut budget = StageBudget::new(3);
    let plain_root = plain
        .try_stage_with(&mut actual, &mut budget, &mut |_, _, _, _| Ok(()))
        .unwrap();
    let outer_root = outer
        .try_stage_with(
            &mut actual,
            &mut budget,
            &mut |nested, sink, budget, locators| {
                locators.extend(
                    nested
                        .0
                        .try_stage_with(sink, budget, &mut |_, _, _, _| Ok(()))?,
                );
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(actual.calls, 3);
    assert_eq!(actual.objects.len(), 3, "nothing is shared");
    assert_eq!(budget.visited(), 3);
    let objects = actual.objects.objects();
    // Plain bucket, then the nested map's bucket, then the outer bucket.
    assert_eq!((plain_root, outer_root), (Some(1), Some(3)));
    assert_eq!(objects[0].canonical(), objects[2].canonical());
    assert_eq!(objects[0].locators(), Vec::<Locator>::new());
    assert_eq!(objects[2].locators(), vec![2]);
    let mut expected = Staged::starting_at(2);
    outer.stage(&mut expected);
    assert_eq!(&objects[1..], expected.objects());
}

#[test]
fn short_roots_are_emitted_and_every_value_of_a_new_bucket_is_visited() {
    let mut map: MerkleMap<[u8; 1], Vec<u8>> = MerkleMap::new();
    for key in [0x10, 0x20] {
        map = map
            .insert(&[key], vec![0x81], &MemoryOnly, &mut Probe::new())
            .unwrap()
            .0;
    }
    map.preflight_with(32, &mut StageBudget::new(1), &mut byte_size)
        .unwrap();
    let mut sink = Sink::new(1);
    let mut callbacks = 0;
    map.try_stage_with(&mut sink, &mut StageBudget::new(1), &mut |_, _, _, _| {
        callbacks += 1;
        Ok(())
    })
    .unwrap();
    assert_eq!(sink.calls, 1);
    assert_eq!(callbacks, 2);
    assert!(sink.objects.objects()[0].stored.len() < 32);
}
