//! The posting and container codecs, their form transitions, history
//! independence (in memory, through a store and through the bulk builder)
//! and lazy ranges, against a `BTreeSet` model.

use std::collections::{BTreeMap, BTreeSet};

use arkiv_db_trie::{MemoryNodeStore, ObjectId, StageError, Staged};

use super::*;

fn id(ordinal: u64) -> RecordId {
    RecordId::from_ordinal(ordinal).unwrap()
}

fn at(chunk: u64, low: u16) -> RecordId {
    id_at(chunk, low).unwrap()
}

/// The largest chunk number: the chunk of `u64::MAX`.
const LAST_CHUNK: u64 = u64::MAX >> POSTING_CHUNK_BITS;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        // xorshift64*
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, bound: u64) -> u64 {
        self.next() % bound
    }
}

/// A fallible sink that keeps every object's canonical part, by id.
#[derive(Default)]
struct Collect(BTreeMap<ObjectId, Vec<u8>>, u64);

impl TryObjectSink for Collect {
    type Error = StageError;

    fn record(&mut self, id: ObjectId, stored: &[u8]) -> Result<u64, StageError> {
        let canonical = arkiv_db_trie::split_stored(stored).unwrap().0;
        self.0.insert(id, canonical.to_vec());
        self.1 += 1;
        Ok(self.1)
    }
}

/// Commits `posting`'s new directory objects after the store's and decodes
/// it back from its term-entry bytes with its directory root's locator, as
/// a term entry read from a stored term map is.
fn committed(store: &mut MemoryNodeStore, posting: &Posting, bytes: &[u8]) -> Posting {
    let mut staged = store.staging();
    let mut locators = Vec::new();
    posting.stage_nested(&mut staged, &mut locators);
    store.commit(&staged);
    let mut stored = Posting::decode(bytes).unwrap();
    stored.locate(&locators).unwrap();
    stored
}

/// Every object of an in-memory directory: canonical parts by id.
fn objects(posting: &Posting) -> BTreeMap<ObjectId, Vec<u8>> {
    let mut staged = Staged::new();
    if let Some(directory) = posting.directory() {
        directory.stage(&mut staged);
    }
    staged
        .into_objects()
        .into_iter()
        .map(|object| (object.id, object.canonical().to_vec()))
        .collect()
}

/// The term-entry value and the objects the bulk builder writes for `ids`.
fn built(ids: &[RecordId]) -> (Option<Vec<u8>>, BTreeMap<ObjectId, Vec<u8>>) {
    let mut sink = Collect::default();
    let mut builder = PostingBuilder::new();
    for id in ids {
        builder.push(*id, &mut sink).unwrap();
    }
    let value = builder.finish(&mut sink).unwrap().map(|(value, _)| value);
    (value, sink.0)
}

fn sorted(model: &BTreeSet<RecordId>) -> Vec<RecordId> {
    model.iter().copied().collect()
}

fn encoded(posting: Option<&Posting>) -> Option<Vec<u8>> {
    posting.map(TrieValue::encode)
}

fn ids_of<L: NodeLoader<Container> + ?Sized>(posting: &Posting, loader: &L) -> Vec<RecordId>
where
    L::Error: std::fmt::Debug,
{
    posting.iter(loader).collect::<Result<Vec<_>, _>>().unwrap()
}

/// `count` low parts spread evenly over a chunk, ascending.
fn spread(count: usize) -> Vec<u16> {
    (0..count).map(|k| (k * CHUNK_IDS / count) as u16).collect()
}

#[test]
fn the_constants_follow_from_the_chunk_bits() {
    assert_eq!(POSTING_DIRECT_MAX, 7);
    assert_eq!(POSTING_CHUNK_BITS, 14);
    assert_eq!(CHUNK_IDS, 16_384);
    assert_eq!(BITMAP_BYTES, 2_048);
    assert_eq!(BITMAP_MIN_IDS, 1_024);
    // A list of 1,023 ids is the longest list and shorter than a bitmap;
    // one of 1,024 would be exactly as long.
    assert_eq!(2 * (BITMAP_MIN_IDS - 1), 2_046);
    assert_eq!(2 * BITMAP_MIN_IDS, BITMAP_BYTES);
    // Direct postings fit a bucket inline: at most 64 bytes.
    assert_eq!(8 + 8 * POSTING_DIRECT_MAX, 64);
    assert_eq!(chunk_of(at(5, 3)), 5);
    assert_eq!(low_of(at(5, 3)), 3);
    assert_eq!(at(5, 3).ordinal(), 5 * 16_384 + 3);
    assert_eq!(chunk_of(id(u64::MAX)), LAST_CHUNK);
    assert_eq!(low_of(id(u64::MAX)), 16_383);
    assert_eq!(id_at(0, 0), None, "id zero");
    assert_eq!(id_at(LAST_CHUNK + 1, 0), None, "no id has that chunk");
}

#[test]
fn containers_have_the_documented_bytes_in_both_forms() {
    // A list: the low parts as u16 big-endian.
    let list = Container::from_lows(&[0, 1, 0x0102, 0x3fff]);
    assert_eq!(list.bytes(), [0, 0, 0, 1, 1, 2, 0x3f, 0xff]);
    assert!(!list.is_bitmap());
    assert_eq!(list.len(), 4);
    // A bitmap: low part i is bit 0x80 >> (i & 7) of byte i >> 3.
    let mut lows: Vec<u16> = (0..1_023).collect();
    lows.push(0x3fff);
    let bitmap = Container::from_lows(&lows);
    let mut expected = vec![0u8; 2_048];
    expected[..127].fill(0xff);
    expected[127] = 0xfe; // bits 1,016 to 1,022; 1,023 is clear
    expected[2_047] = 0x01; // 16,383 is the last bit of the last byte
    assert_eq!(bitmap.bytes(), expected.as_slice());
    assert!(bitmap.is_bitmap());
    assert_eq!(bitmap.len(), 1_024);
}

#[test]
fn containers_round_trip_and_switch_form_at_1024_ids() {
    for count in [1, 2, 7, 512, 1_022, 1_023, 1_024, 1_025, 4_000, 16_384] {
        let lows = spread(count);
        let container = Container::from_lows(&lows);
        assert_eq!(container.len(), count);
        assert_eq!(container.is_bitmap(), count >= 1_024, "{count}");
        let len = if count < 1_024 { 2 * count } else { 2_048 };
        assert_eq!(container.bytes().len(), len, "{count}");
        assert_eq!(container.encoded_len(), len);
        let decoded = Container::decode_strict(container.bytes()).unwrap();
        assert_eq!(decoded, container);
        assert_eq!(
            <Container as TrieValue>::decode(&container.encode()).unwrap(),
            container
        );
        assert_eq!(container.lows(), lows);
        let held: BTreeSet<u16> = lows.iter().copied().collect();
        for low in (0..16_384u16).step_by(37).chain([0, 1, 16_382, 16_383]) {
            assert_eq!(
                container.contains(low),
                held.contains(&low),
                "{count} {low}"
            );
            assert_eq!(
                container.next_from(u32::from(low)),
                held.range(low..).next().copied(),
                "{count} {low}"
            );
        }
        assert_eq!(container.next_from(16_384), None);
        assert!(!container.contains(16_384));
    }
}

#[test]
fn containers_change_form_at_the_threshold_in_both_directions() {
    // 1,023 ids: a list. The 1,024th makes a bitmap; taking any one out
    // again makes the list of the rest.
    let lows: Vec<u16> = (0..1_023).map(|k| 2 * k).collect();
    let list = Container::from_lows(&lows);
    assert!(!list.is_bitmap());
    let bitmap = list.inserted(9).unwrap();
    assert!(bitmap.is_bitmap());
    assert_eq!(bitmap.len(), 1_024);
    let mut with_nine = lows.clone();
    with_nine.insert(5, 9);
    assert_eq!(bitmap, Container::from_lows(&with_nine));
    assert_eq!(bitmap.removed(9).unwrap().unwrap(), list);
    let other = bitmap.removed(0).unwrap().unwrap();
    assert!(!other.is_bitmap());
    assert_eq!(other, Container::from_lows(&with_nine[1..]));
    // A bitmap above the threshold stays one.
    let bigger = bitmap.inserted(11).unwrap();
    assert!(bigger.is_bitmap());
    assert_eq!(bigger.removed(11).unwrap().unwrap(), bitmap);
    // Below it, lists stay lists.
    let small = Container::from_lows(&lows[..1_022]);
    assert_eq!(small.inserted(2_044).unwrap(), list);
    assert_eq!(list.removed(2_044).unwrap().unwrap(), small);
    // Held and missing ids, and the last id.
    assert_eq!(list.inserted(0), None);
    assert_eq!(list.removed(1), None);
    assert_eq!(bitmap.inserted(9), None);
    assert_eq!(bitmap.removed(1), None);
    assert_eq!(Container::from_lows(&[7]).removed(7), Some(None));
}

#[test]
fn container_decoding_refuses_every_other_byte_string() {
    let refused = |bytes: &[u8]| {
        assert!(Container::decode_strict(bytes).is_err(), "{bytes:?}");
        assert!(<Container as TrieValue>::decode(bytes).is_err());
    };
    // Empty, odd lengths.
    refused(&[]);
    refused(&[0]);
    refused(&[0, 1, 2]);
    refused(&vec![0; 2_047]);
    // A low part outside the chunk.
    refused(&[0x40, 0x00]);
    refused(&[0, 1, 0xff, 0xff]);
    // Out of order, repeated.
    refused(&[0, 2, 0, 1]);
    refused(&[0, 1, 0, 1]);
    // Lists of 1,024 ids or more are longer than a bitmap...
    let list = |count: u16| -> Vec<u8> { (0..count).flat_map(u16::to_be_bytes).collect() };
    refused(&list(1_025));
    refused(&list(2_000));
    refused(&vec![0xff; 2_050]);
    // ... and 1,024 of them are exactly as long as a bitmap, so the bytes
    // are read as one: the length decides the form, never the content.
    let read = Container::decode_strict(&list(1_024)).unwrap();
    assert!(read.is_bitmap());
    assert_ne!(read.lows(), (0..1_024).collect::<Vec<u16>>());
    // Bitmaps of fewer than 1,024 ids.
    refused(&[0; 2_048]);
    let mut bitmap = vec![0u8; 2_048];
    bitmap[..127].fill(0xff);
    bitmap[127] = 0xfe;
    refused(&bitmap);
    // 1,024 bits and all bits are accepted.
    bitmap[2_047] = 0x01;
    assert_eq!(Container::decode_strict(&bitmap).unwrap().len(), 1_024);
    assert_eq!(
        Container::decode_strict(&[0xff; 2_048]).unwrap().len(),
        16_384
    );
    // The longest list.
    assert_eq!(Container::decode_strict(&list(1_023)).unwrap().len(), 1_023);
}

#[test]
fn postings_have_the_documented_bytes_in_both_forms() {
    let direct = Posting::from_sorted(&[id(1), id(258)]).unwrap();
    assert_eq!(
        direct.encode(),
        [
            [0, 0, 0, 0, 0, 0, 0, 2],
            [0, 0, 0, 0, 0, 0, 0, 1],
            [0, 0, 0, 0, 0, 0, 1, 2]
        ]
        .concat()
    );
    let ids: Vec<RecordId> = (1..=8).map(id).collect();
    let chunked = Posting::from_sorted(&ids).unwrap();
    let root = chunked.directory_root().unwrap();
    assert_eq!(
        chunked.encode(),
        [&8u64.to_be_bytes()[..], root.as_slice()].concat()
    );
    // Its directory is chunk 0 → the list 1..=8.
    let mut directory = Directory::new();
    directory = directory
        .put(
            &0,
            Container::from_lows(&[1, 2, 3, 4, 5, 6, 7, 8]),
            &MemoryOnly,
            &mut Probe::new(),
        )
        .unwrap()
        .0;
    assert_eq!(root, directory.root_hash());
}

#[test]
fn postings_round_trip_in_both_forms() {
    let mut store = MemoryNodeStore::new();
    for count in 1..=10u64 {
        // Ids in two chunks, so a directory has two containers.
        let ids: Vec<RecordId> = (0..count)
            .map(|k| at(k % 2 * 3, (k * 100) as u16 + 1))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let posting = Posting::from_sorted(&ids).unwrap();
        let bytes = posting.encode();
        assert_eq!(posting.encoded_len(), bytes.len());
        assert_eq!(&bytes[..8], &count.to_be_bytes());
        if count <= 7 {
            assert!(matches!(posting, Posting::Direct(_)));
            assert_eq!(bytes.len(), 8 + 8 * count as usize);
        } else {
            assert!(matches!(posting, Posting::Chunked { .. }));
            assert_eq!(bytes.len(), 40);
        }
        let decoded = committed(&mut store, &posting, &bytes);
        assert_eq!(decoded.encode(), bytes);
        assert_eq!(decoded.len(), count);
        assert_eq!(ids_of(&decoded, &store), ids);
        assert_eq!(ids_of(&posting, &MemoryOnly), ids);
    }
}

#[test]
fn posting_decoding_refuses_every_other_form() {
    let refused = |bytes: Vec<u8>| {
        assert!(Posting::decode(&bytes).is_err(), "{bytes:?}");
    };
    let len = |n: u64| n.to_be_bytes().to_vec();
    let ids =
        |ordinals: &[u64]| -> Vec<u8> { ordinals.iter().flat_map(|n| n.to_be_bytes()).collect() };
    // Shorter than the count.
    refused(Vec::new());
    refused(vec![0; 7]);
    // No ids.
    refused(len(0));
    refused([len(0), ids(&[1])].concat());
    // A direct posting with fewer or more ids than its count.
    refused(len(1));
    refused([len(2), ids(&[1])].concat());
    refused([len(2), ids(&[1, 2, 3])].concat());
    refused([len(7), ids(&[1, 2, 3, 4, 5, 6])].concat());
    refused([len(7), ids(&[1, 2, 3, 4, 5, 6, 7, 8])].concat());
    refused([len(1), vec![7; 32]].concat());
    // Id zero, ids out of order or repeated.
    refused([len(1), ids(&[0])].concat());
    refused([len(2), ids(&[5, 3])].concat());
    refused([len(2), ids(&[5, 5])].concat());
    // A chunked posting of the wrong length, or with eight ids.
    let root = [7u8; 32];
    refused([len(8), root[..31].to_vec()].concat());
    refused([len(8), root.to_vec(), vec![0]].concat());
    refused([len(8), ids(&[1, 2, 3, 4, 5, 6, 7, 8])].concat());
    refused(len(8));
    // A chunked posting with an empty directory.
    refused([len(8), EMPTY_ROOT_HASH.to_vec()].concat());
    refused([len(u64::MAX), EMPTY_ROOT_HASH.to_vec()].concat());
    // The form follows from the count alone: 40 bytes of four ids are a
    // direct posting, 40 bytes with a count of eight a chunked one.
    let four = Posting::decode(&[len(4), ids(&[1, 2, 3, 4])].concat()).unwrap();
    assert!(matches!(&four, Posting::Direct(ids) if ids.len() == 4));
    let eight = Posting::decode(&[len(8), root.to_vec()].concat()).unwrap();
    assert_eq!(eight.directory_root().unwrap().0, root);
    assert_eq!(eight.len(), 8);
    // The largest id is a valid direct id.
    let last = Posting::decode(&[len(1), ids(&[u64::MAX])].concat()).unwrap();
    assert_eq!(ids_of(&last, &MemoryOnly), vec![id(u64::MAX)]);
}

#[test]
fn the_eighth_id_builds_a_directory_and_the_seventh_last_returns_to_ids() {
    let ids: Vec<RecordId> = [1, 2, 3, 16_384, 16_385, 50_000, 50_001, 90_000]
        .into_iter()
        .map(id)
        .collect();
    let seven = Posting::from_sorted(&ids[..7]).unwrap();
    assert!(matches!(seven, Posting::Direct(_)));
    // In memory.
    let eight = seven
        .insert(ids[7], &MemoryOnly, &mut Probe::new())
        .unwrap();
    assert!(matches!(eight, Posting::Chunked { len: 8, .. }));
    assert_eq!(eight.encode(), Posting::from_sorted(&ids).unwrap().encode());
    for (index, gone) in ids.iter().enumerate() {
        let back = eight
            .remove(*gone, &MemoryOnly, &mut Probe::new())
            .unwrap()
            .unwrap();
        let mut rest = ids.clone();
        rest.remove(index);
        assert!(matches!(back, Posting::Direct(_)));
        assert_eq!(back.encode(), Posting::from_sorted(&rest).unwrap().encode());
    }
    // Through a store: the stored directory is read back to return to
    // direct ids, and a stored chunked posting grows in place.
    let mut store = MemoryNodeStore::new();
    let stored = committed(&mut store, &eight, &eight.encode());
    let mut probe = Probe::new();
    let back = stored.remove(ids[3], &store, &mut probe).unwrap().unwrap();
    assert!(probe.nodes > 0, "the directory was read");
    let mut rest = ids.clone();
    rest.remove(3);
    assert_eq!(back.encode(), Posting::from_sorted(&rest).unwrap().encode());
    let nine = stored.insert(id(7), &store, &mut Probe::new()).unwrap();
    let mut more = ids.clone();
    more.insert(3, id(7));
    assert_eq!(nine.encode(), Posting::from_sorted(&more).unwrap().encode());
    // Ids that are held or missing are inconsistencies, never silent.
    assert!(stored.insert(ids[0], &store, &mut Probe::new()).is_err());
    assert!(stored.remove(id(4), &store, &mut Probe::new()).is_err());
    assert!(
        seven
            .insert(ids[0], &MemoryOnly, &mut Probe::new())
            .is_err()
    );
    assert!(seven.remove(id(4), &MemoryOnly, &mut Probe::new()).is_err());
    assert!(
        nine.remove(id(4), &store, &mut Probe::new()).is_err(),
        "missing from a held chunk"
    );
    assert!(
        nine.remove(id(1 << 30), &store, &mut Probe::new()).is_err(),
        "missing chunk"
    );
    // The last id leaves no posting.
    let one = Posting::single(id(9));
    assert!(
        one.remove(id(9), &MemoryOnly, &mut Probe::new())
            .unwrap()
            .is_none()
    );
}

/// The ids random histories draw from: a chunk that passes the bitmap
/// threshold, sparse chunks and the last chunk (ids up to `u64::MAX`).
fn universe() -> Vec<RecordId> {
    let mut ids: Vec<RecordId> = (1..1_200).map(|low| at(0, low)).collect();
    ids.extend((0..16_384).step_by(997).map(|low| at(1, low as u16)));
    ids.extend([at(3, 0), at(3, 16_383), at(4, 0)]);
    ids.extend((16_378..16_384).map(|low| at(LAST_CHUNK, low)));
    ids
}

/// Random insertions and removals, rising to nine tenths of the universe
/// (more than 1,024 ids in chunk 0) and falling to two ids, twice, so that
/// every transition happens in both directions. Seven of eight operations
/// go the phase's way. `apply` performs one operation; after each, the
/// posting must be the one built from its id set.
fn random_history(
    seed: u64,
    mut apply: impl FnMut(Option<Posting>, RecordId, bool) -> Option<Posting>,
) {
    let mut free = universe();
    let high = free.len() * 9 / 10;
    let mut held: Vec<RecordId> = Vec::new();
    let mut rng = Rng(seed);
    let mut model = BTreeSet::new();
    let mut posting: Option<Posting> = None;
    let (mut bitmaps, mut lists, mut chunked, mut direct) = (0, 0, 0, 0);
    for phase in 0..4 {
        let rising = phase % 2 == 0;
        while (rising && held.len() < high) || (!rising && held.len() > 2) {
            let toward = rng.below(8) != 0;
            let insert = if held.is_empty() {
                true
            } else if free.is_empty() {
                false
            } else {
                toward == rising
            };
            let (from, to) = if insert {
                (&mut free, &mut held)
            } else {
                (&mut held, &mut free)
            };
            let id = from.swap_remove(rng.below(from.len() as u64) as usize);
            to.push(id);
            if insert {
                model.insert(id);
            } else {
                model.remove(&id);
            }
            posting = apply(posting, id, insert);
            let expected = Posting::from_sorted(&sorted(&model));
            assert_eq!(encoded(posting.as_ref()), encoded(expected.as_ref()));
            match &posting {
                None => assert!(model.is_empty()),
                Some(Posting::Direct(_)) => direct += 1,
                Some(Posting::Chunked { len, .. }) => {
                    assert_eq!(*len, model.len() as u64);
                    chunked += 1;
                    let zero = model.iter().filter(|id| chunk_of(**id) == 0).count();
                    if zero >= BITMAP_MIN_IDS {
                        bitmaps += 1;
                    } else {
                        lists += 1;
                    }
                }
            }
        }
    }
    assert!(direct > 0 && chunked > 0 && bitmaps > 0 && lists > 0);
}

#[test]
fn random_histories_in_memory_build_the_posting_of_their_id_set() {
    let mut steps = 0u64;
    random_history(0x5eed_0101, |posting, id, insert| {
        let mut probe = Probe::new();
        let next = match (posting, insert) {
            (None, true) => Some(Posting::single(id)),
            (Some(posting), true) => Some(posting.insert(id, &MemoryOnly, &mut probe).unwrap()),
            (Some(posting), false) => posting.remove(id, &MemoryOnly, &mut probe).unwrap(),
            (None, false) => unreachable!("removal from no posting"),
        };
        steps += 1;
        if steps.is_multiple_of(64)
            && let Some(posting) = &next
        {
            // The same objects as the posting built at once and as the bulk
            // builder's.
            let ids = ids_of(posting, &MemoryOnly);
            let fresh = Posting::from_sorted(&ids).unwrap();
            assert_eq!(objects(posting), objects(&fresh));
            let (value, written) = built(&ids);
            assert_eq!(value, Some(posting.encode()));
            assert_eq!(written, objects(&fresh));
        }
        next
    });
}

#[test]
fn random_histories_through_a_store_build_the_posting_of_their_id_set() {
    let mut store = MemoryNodeStore::new();
    random_history(0x5eed_0202, |posting, id, insert| {
        let mut probe = Probe::new();
        let next = match (posting, insert) {
            (None, true) => Some(Posting::single(id)),
            (Some(posting), true) => Some(posting.insert(id, &store, &mut probe).unwrap()),
            (Some(posting), false) => posting.remove(id, &store, &mut probe).unwrap(),
            (None, false) => unreachable!("removal from no posting"),
        };
        // Commit the new objects and continue from the stored handle, as a
        // term entry decoded from a stored term map is.
        next.map(|posting| {
            let stored = committed(&mut store, &posting, &posting.encode());
            assert_eq!(ids_of(&stored, &store), ids_of(&posting, &store));
            stored
        })
    });
}

#[test]
fn the_builder_writes_the_bytes_and_objects_of_the_posting() {
    let cases: Vec<Vec<RecordId>> = vec![
        vec![id(5)],
        (1..=7).map(id).collect(),
        (1..=8).map(id).collect(),
        (1..1_024).map(|low| at(2, low)).collect(),
        (0..1_024).map(|low| at(2, low)).collect(),
        (0..16_384).map(|low| at(2, low as u16)).collect(),
        // Many chunks: a directory of branches over buckets.
        (0..3_000)
            .map(|chunk| at(chunk * 7 + 1, (chunk % 16_384) as u16))
            .collect(),
        // Lists and bitmaps of every size around the threshold, and the
        // largest ids.
        (0..2_100)
            .map(|k| at(10 + k / 1_050, (k % 1_050) as u16))
            .chain((16_000..16_384).map(|low| at(LAST_CHUNK, low)))
            .collect(),
    ];
    for ids in cases {
        let posting = Posting::from_sorted(&ids).unwrap();
        let (value, written) = built(&ids);
        assert_eq!(value, Some(posting.encode()), "{} ids", ids.len());
        assert_eq!(written, objects(&posting), "{} ids", ids.len());
        // And the store copy of those objects reads back the same ids.
        let mut store = MemoryNodeStore::new();
        let stored = committed(&mut store, &posting, &value.unwrap());
        assert_eq!(ids_of(&stored, &store), ids);
    }
    assert_eq!(built(&[]).0, None);
}

#[test]
fn the_builder_refuses_ids_out_of_order() {
    let mut sink = Collect::default();
    for ids in [
        vec![id(5), id(5)],
        vec![id(9), id(3)],
        // Out of order once collecting chunks.
        (1..=9).map(id).chain([id(4)]).collect(),
        (1..=9).map(id).chain([id(9)]).collect(),
        vec![
            at(3, 1),
            at(3, 2),
            at(3, 3),
            at(4, 4),
            at(4, 5),
            at(4, 6),
            at(4, 7),
            at(4, 8),
            at(2, 0),
        ],
    ] {
        let mut builder = PostingBuilder::new();
        let (last, first) = ids.split_last().unwrap();
        for id in first {
            builder.push(*id, &mut sink).unwrap();
        }
        assert!(matches!(
            builder.push(*last, &mut sink),
            Err(SortedTrieError::OutOfOrder)
        ));
    }
}

#[test]
fn ranges_and_membership_match_the_model_from_every_start() {
    let mut model = BTreeSet::new();
    model.extend((0..1_100).map(|k| at(0, 3 + 13 * k as u16 % 16_000)));
    model.extend([at(1, 0), at(1, 16_383), at(2, 8_000)]);
    model.extend((0..300).map(|k| at(9, 50 * k)));
    model.extend([id(u64::MAX - 1), id(u64::MAX)]);
    let ids = sorted(&model);
    let posting = Posting::from_sorted(&ids).unwrap();
    let mut store = MemoryNodeStore::new();
    let stored = committed(&mut store, &posting, &posting.encode());
    let mut starts: Vec<RecordId> = vec![RecordId::MIN, id(2), id(u64::MAX - 1), id(u64::MAX)];
    for chunk in [0, 1, 2, 3, 8, 9, 10, LAST_CHUNK] {
        for low in [
            0, 1, 2, 3, 4, 16, 8_000, 8_001, 14_950, 14_951, 16_382, 16_383,
        ] {
            if let Some(start) = id_at(chunk, low) {
                starts.push(start);
            }
        }
    }
    starts.extend(ids.iter().step_by(17).copied());
    for start in starts {
        let expected: Vec<RecordId> = model.range(start..).copied().collect();
        for (what, got) in [
            (
                "memory",
                posting
                    .range_from(start, &MemoryOnly)
                    .collect::<Result<Vec<_>, _>>()
                    .unwrap(),
            ),
            (
                "store",
                stored
                    .range_from(start, &store)
                    .collect::<Result<Vec<_>, _>>()
                    .unwrap(),
            ),
        ] {
            assert_eq!(got, expected, "{what} from {start}");
        }
        assert_eq!(
            stored.contains(start, &store, &mut Probe::new()).unwrap(),
            model.contains(&start)
        );
        assert_eq!(
            posting
                .contains(start, &MemoryOnly, &mut Probe::new())
                .unwrap(),
            model.contains(&start)
        );
    }
    // A direct posting's range reads nothing.
    let direct = Posting::from_sorted(&ids[..5]).unwrap();
    let mut range = direct.range_from(ids[2], &store);
    assert_eq!(range.next().unwrap().unwrap(), ids[2]);
    assert_eq!(range.probe(), Probe::new());
}

#[test]
fn a_missing_container_ends_a_range_with_an_error() {
    // 1,000 chunks of 12-byte entries: a branch over buckets.
    let ids: Vec<RecordId> = (0..1_000).map(|chunk| at(chunk, 1)).collect();
    let posting = Posting::from_sorted(&ids).unwrap();
    let mut store = MemoryNodeStore::new();
    let mut staged = store.staging();
    let mut locators = Vec::new();
    posting.stage_nested(&mut staged, &mut locators);
    store.commit(&staged);
    // Drop every object but the root: a walk past the root fails, once.
    for object in staged.objects() {
        if object.locator != locators[0] {
            store.remove(object.locator);
        }
    }
    let mut stored = Posting::decode(&posting.encode()).unwrap();
    stored.locate(&locators).unwrap();
    let results: Vec<_> = stored.iter(&store).collect();
    assert!(results.last().unwrap().is_err());
    assert_eq!(results.iter().filter(|result| result.is_err()).count(), 1);
}
