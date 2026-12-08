//! Term-entry values pinned from a second implementation.
//!
//! `scripts/state-layout-3-vectors.py --postings` builds every posting
//! below from the rules of `docs/state-trie.md` alone (Python, sharing no
//! code with this crate or its test support) and prints the table. Every
//! way this crate builds a posting must give the same bytes and the same
//! number of directory objects: if one differs, either the crate or the
//! script does not implement the document.

use std::collections::BTreeSet;

use arkiv_db_trie::{MemoryOnly, ObjectId, StageError, Staged};

use super::*;

/// SplitMix64, as in the script.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, bound: u64) -> u64 {
        self.next() % bound
    }
}

/// `count` ids from `first`, `step` apart.
fn run(first: u64, count: u64, step: u64) -> Vec<u64> {
    (0..count).map(|i| first + step * i).collect()
}

/// `count` distinct ids in `1..=bound`, ascending.
fn random(seed: u64, count: usize, bound: u64) -> Vec<u64> {
    let mut rng = Rng(seed);
    let mut ids = BTreeSet::new();
    while ids.len() < count {
        ids.insert(1 + rng.below(bound));
    }
    ids.into_iter().collect()
}

type Vector = (&'static str, fn() -> Vec<u64>, &'static str, usize);

/// Name, ids, term-entry value, directory objects (nodes and containers
/// held by hash, each counted once).
const VECTORS: &[Vector] = &[
    (
        "one id",
        || run(1, 1, 1),
        "00000000000000010000000000000001",
        0,
    ),
    (
        "seven ids",
        || run(5, 7, 100_000),
        "0000000000000007000000000000000500000000000186a50000000000030d4500000000000493e50000000000061a85000000000007a12500000000000927c5",
        0,
    ),
    (
        "the largest id",
        || run(u64::MAX, 1, 1),
        "0000000000000001ffffffffffffffff",
        0,
    ),
    (
        "eight ids in one chunk",
        || run(1, 8, 1),
        "00000000000000085d398dce25f72d0019b30deb3eaeb9c5a010bbea1ebfc6829574da5d31b825eb",
        1,
    ),
    (
        "eight ids in eight chunks",
        || run(16_383, 8, 16_384),
        "0000000000000008f45f239f9a431d3c62b932d3d1aee827c0140cfc62aaa3261ee080957066c808",
        1,
    ),
    (
        "an inline list of 32 ids",
        || run(16_384, 32, 1),
        "0000000000000020c973a246cac5f854a226d9ff6a80c8d5508cf2f4febf3aae9cae67618282132e",
        1,
    ),
    (
        "a list of 33 ids by hash",
        || run(16_384, 33, 1),
        "00000000000000213641e11d9fb8ea6976ceb3d6aa01454769035dad9bc9ae869a07e1bd3c2e2204",
        2,
    ),
    (
        "the longest list",
        || run(1, 1_023, 16),
        "00000000000003ff6794aefd8fba60f5dc694797b87fdec2dbec8412a000c1ff7cdb8cd92b832be1",
        2,
    ),
    (
        "the smallest bitmap",
        || run(1, 1_024, 16),
        "000000000000040073a5575b4fa8508ef7ff1bc23bceb25fbb74bd5af08d20c8830672279f1e6ab6",
        2,
    ),
    (
        "a full chunk",
        || run(32_768, 16_384, 1),
        "00000000000040003011d7550121b14e40b8c13a651c16ed10005ebe3956bd939d7ffcb864925d22",
        2,
    ),
    (
        "chunk zero without id zero",
        || run(1, 16_383, 1),
        "0000000000003ffff0ae4f53f3255aa9ca89e646d6556cf44c59f1c8d7d201dc0e5f257d648148c5",
        2,
    ),
    (
        "a chunk boundary",
        || run(16_380, 8, 1),
        "0000000000000008d6e880a308c779159df57f1fc612a2e9a98f5e1504d9314c0e2c8c516d0c2e21",
        1,
    ),
    (
        "one id in each of 600 chunks",
        || run(7, 600, 16_384),
        "00000000000002586d2e37f1e0c964765dd5845f237abce18785380385a53b23f9f419b7b1e31866",
        4,
    ),
    (
        "sparse ids",
        || random(21, 5_000, 1 << 40),
        "0000000000001388604b9ece4b1bfd14fc52ca76e039b58d8c0a941eff8827619079ecc5ae9bfcff",
        70,
    ),
    (
        "dense ids",
        || random(22, 20_000, 100_000),
        "0000000000004e2005c1a80ed203b5bb0036acf858fd2133f624e08d51f1d27b514cccc037198db2",
        8,
    ),
    (
        "lists and bitmaps",
        || random(23, 8_000, 131_072),
        "0000000000001f40313515512e4186430f8f29749c5d548e3df22c8fec9f8c1a930fb4a2b2990f72",
        9,
    ),
    (
        "the last chunks",
        || run(u64::MAX - 40_000, 2_000, 20),
        "00000000000007d07822d051cb899f2f65401cc08cc224b15c54f78596a7923f40254ec140a9cfa3",
        4,
    ),
];

fn id(ordinal: u64) -> RecordId {
    RecordId::from_ordinal(ordinal).unwrap()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The distinct objects of a posting's directory.
fn objects(posting: &Posting) -> usize {
    let mut staged = Staged::new();
    if let Some(directory) = posting.directory() {
        directory.stage(&mut staged);
    }
    let ids: BTreeSet<ObjectId> = staged
        .into_objects()
        .into_iter()
        .map(|object| object.id)
        .collect();
    ids.len()
}

/// A sink that counts distinct objects.
#[derive(Default)]
struct Count(BTreeSet<ObjectId>);

impl TryObjectSink for Count {
    type Error = StageError;

    fn record(&mut self, id: ObjectId, _: &[u8]) -> Result<u64, StageError> {
        self.0.insert(id);
        Ok(self.0.len() as u64)
    }
}

fn shuffled(ids: &[u64], seed: u64) -> Vec<u64> {
    let mut ids = ids.to_vec();
    let mut rng = Rng(seed);
    for i in (1..ids.len()).rev() {
        ids.swap(i, rng.below(i as u64 + 1) as usize);
    }
    ids
}

fn add(posting: Option<Posting>, ordinal: u64) -> Option<Posting> {
    Some(match posting {
        None => Posting::single(id(ordinal)),
        Some(posting) => posting
            .insert(id(ordinal), &MemoryOnly, &mut Probe::new())
            .unwrap(),
    })
}

#[test]
fn every_construction_matches_the_second_implementation() {
    for (name, ids, value, count) in VECTORS {
        let ids = ids();
        let sorted: Vec<RecordId> = ids.iter().copied().map(id).collect();

        // Built at once.
        let direct = Posting::from_sorted(&sorted).unwrap();
        assert_eq!(hex(&direct.encode()), *value, "{name}: built at once");
        assert_eq!(objects(&direct), *count, "{name}: objects built at once");
        assert_eq!(direct.encoded_len(), value.len() / 2, "{name}: length");

        // The streaming builder of the bulk path.
        let mut sink = Count::default();
        let mut builder = PostingBuilder::new();
        for id in &sorted {
            builder.push(*id, &mut sink).unwrap();
        }
        let (built, _) = builder.finish(&mut sink).unwrap().unwrap();
        assert_eq!(hex(&built), *value, "{name}: streaming builder");
        assert_eq!(sink.0.len(), *count, "{name}: objects of the builder");

        // One id at a time, in a shuffled order.
        let mut posting = None;
        for ordinal in shuffled(&ids, 31) {
            posting = add(posting, ordinal);
        }
        let posting = posting.unwrap();
        assert_eq!(hex(&posting.encode()), *value, "{name}: shuffled inserts");
        assert_eq!(objects(&posting), *count, "{name}: objects after inserts");

        // A larger set first, then the extra ids removed.
        let held: BTreeSet<u64> = ids.iter().copied().collect();
        let extra: Vec<u64> = ids
            .iter()
            .flat_map(|ordinal| [ordinal ^ 1, ordinal ^ (1 << 14), ordinal ^ (1 << 30)])
            .filter(|ordinal| *ordinal != 0 && !held.contains(ordinal))
            .collect::<BTreeSet<u64>>()
            .into_iter()
            .collect();
        let mut all = ids.clone();
        all.extend(&extra);
        let mut posting = None;
        for ordinal in shuffled(&all, 32) {
            posting = add(posting, ordinal);
        }
        let mut posting = posting.unwrap();
        for ordinal in shuffled(&extra, 33) {
            posting = posting
                .remove(id(ordinal), &MemoryOnly, &mut Probe::new())
                .unwrap()
                .unwrap();
        }
        assert_eq!(hex(&posting.encode()), *value, "{name}: after removals");
        assert_eq!(objects(&posting), *count, "{name}: objects after removals");

        // The pinned bytes decode to a posting of that many ids.
        let bytes: Vec<u8> = (0..value.len() / 2)
            .map(|i| u8::from_str_radix(&value[2 * i..2 * i + 2], 16).unwrap())
            .collect();
        let decoded = <Posting as TrieValue>::decode(&bytes).unwrap();
        assert_eq!(decoded.len(), ids.len() as u64, "{name}: decoded count");
        assert_eq!(decoded.encode(), bytes, "{name}: decoded round trip");
    }
}
