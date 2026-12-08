//! Namespace isolation measurements (gate 2).
//!
//! Namespace A (`Namespace(1)`) is written once and then frozen. Between
//! phases, namespace B (`Namespace(2)`) grows, the number of namespaces
//! grows, and the history grows (more blocks). In every phase the store is
//! closed and reopened, and A's whole object set is read in a fixed order:
//!
//! - **uncached**: a fresh open with a zero-byte redb cache, so every page
//!   of every read comes from the backend;
//! - **cold / warm**: a fresh open with a small cache, reading A twice.
//!
//! The application-level reads (the store's per-space counters) and the
//! backend reads are recorded per phase together with the physical layout
//! (redb's table-directory height and A's table height).

use std::path::Path;

use arkiv_db_redb::{RedbConfig, RedbStore};
use arkiv_db_storage::versioned::{
    BackendStats, CommitBatch, FIRST_LOCATOR, Head, Locator, ObjectReader, SpaceId, SpaceStats,
    Table, VersionedStore, height_key,
};

use super::{BenchDir, block, commit, object};

pub const A: SpaceId = SpaceId::Namespace(1);
pub const B: SpaceId = SpaceId::Namespace(2);

/// Sizes of one isolation run.
#[derive(Clone, Debug)]
pub struct Params {
    pub a_objects: u64,
    pub object_len: usize,
    /// B's object count as multiples of A's, in phase order (the first is
    /// the baseline).
    pub b_factors: Vec<u64>,
    /// Total namespace counts to grow to after B's growth, in order.
    pub namespace_counts: Vec<u64>,
    /// Blocks of history added in the last phase.
    pub history_blocks: u64,
    /// Objects per committed block while growing.
    pub objects_per_block: u64,
    /// redb cache for the cold/warm passes.
    pub small_cache: usize,
}

/// Measurements of one phase.
#[derive(Clone, Debug)]
pub struct Phase {
    /// What grew.
    pub name: String,
    pub b_objects: u64,
    /// Namespaces holding objects.
    pub namespaces: u64,
    pub blocks: u64,
    pub file_bytes: u64,
    /// redb's table-directory height.
    pub directory_height: u32,
    pub tables: u64,
    pub a_height: u32,
    /// Application-level reads per space during the uncached pass.
    pub app: Vec<(SpaceId, SpaceStats)>,
    /// Backend I/O of the uncached pass.
    pub uncached: BackendStats,
    /// Backend I/O of the first pass with the small cache.
    pub cold: BackendStats,
    /// Backend I/O of the second pass with the small cache.
    pub warm: BackendStats,
    /// Object reads per pass.
    pub reads: u64,
}

impl Phase {
    /// The page-read bound for the uncached pass derived from B-tree depth:
    /// each object read descends the table directory and A's table once.
    pub fn uncached_bound(&self) -> u64 {
        self.reads * u64::from(self.directory_height + self.a_height)
    }
}

struct Chain {
    parent: Option<Head>,
    height: u64,
    next: Locator,
}

impl Chain {
    /// An empty batch of the next block.
    fn batch(&self) -> CommitBatch {
        CommitBatch::new(self.parent, super::head(self.height, 1), self.next)
    }

    fn commit(&mut self, store: &RedbStore, mut batch: CommitBatch) {
        batch.expected_head = self.parent;
        batch.new_head = super::head(self.height, 1);
        // The objects take the store's next locators.
        let objects = std::mem::take(&mut batch.objects);
        batch.first_locator = self.next;
        for (space, _, bytes) in objects {
            batch.push_object(space, bytes);
        }
        self.next = batch.next_locator();
        // Keep the records consistent with the (re-numbered) head.
        batch.records.clear();
        let hash = batch.new_head.hash;
        batch
            .put_record(
                Table::Blocks,
                height_key(self.height),
                super::block_bytes(self.height, 1, 300),
            )
            .put_record(Table::BlockIndex, hash, height_key(self.height));
        self.parent = Some(batch.new_head);
        self.height += 1;
        commit(store, &batch);
    }
}

fn a_objects(params: &Params) -> Vec<Vec<u8>> {
    (0..params.a_objects)
        .map(|n| object(0xa, n, params.object_len).1)
        .collect()
}

fn file_len(path: &Path) -> u64 {
    std::fs::metadata(path).map_or(0, |meta| meta.len())
}

fn read_a(store: &RedbStore, objects: &[(Locator, Vec<u8>)]) {
    for (locator, bytes) in objects {
        assert_eq!(
            store.read_object(A, *locator).expect("read A").as_ref(),
            Some(bytes),
            "A's object changed"
        );
    }
}

fn measure(
    path: &Path,
    objects: &[(Locator, Vec<u8>)],
    small_cache: usize,
    name: &str,
    chain: &Chain,
    b_objects: u64,
    namespaces: u64,
) -> Phase {
    let (directory_height, tables, a_height) = {
        let store = RedbStore::open(path, RedbConfig::default()).expect("open for layout");
        let layout = store.layout(&[A]).expect("layout");
        (
            layout.directory_height,
            layout.tables,
            layout.spaces[&A].height,
        )
    };

    let store = RedbStore::open(path, RedbConfig::with_cache_size(0)).expect("uncached open");
    let before = store.stats();
    read_a(&store, objects);
    let delta = store.stats().since(&before);
    drop(store);

    let store =
        RedbStore::open(path, RedbConfig::with_cache_size(small_cache)).expect("small-cache open");
    let start = store.stats().backend.expect("backend");
    read_a(&store, objects);
    let mid = store.stats().backend.expect("backend");
    read_a(&store, objects);
    let end = store.stats().backend.expect("backend");
    drop(store);

    Phase {
        name: name.to_owned(),
        b_objects,
        namespaces,
        blocks: chain.height,
        file_bytes: file_len(path),
        directory_height,
        tables,
        a_height,
        app: delta.spaces.into_iter().collect(),
        uncached: delta.backend.expect("backend"),
        cold: mid.since(&start),
        warm: end.since(&mid),
        reads: objects.len() as u64,
    }
}

/// Runs every phase and returns their measurements, baseline first.
pub fn run(dir: &BenchDir, params: &Params) -> Vec<Phase> {
    let path = dir.file("isolation.redb");
    let mut chain = Chain {
        parent: None,
        height: 0,
        next: FIRST_LOCATOR,
    };
    let mut phases = Vec::new();

    // Baseline: A, and B at the first factor, interleaved in the same blocks.
    let a = a_objects(params);
    let store = RedbStore::create(&path, RedbConfig::default()).expect("create");
    let mut b_objects = 0;
    let first_b = params.b_factors[0] * params.a_objects;
    let mut stored_a = Vec::with_capacity(a.len());
    for chunk in a.chunks(params.objects_per_block as usize) {
        let mut batch = chain.batch();
        for bytes in chunk {
            stored_a.push((batch.push_object(A, bytes.clone()), bytes.clone()));
        }
        let b_now = (chunk.len() as u64 * params.b_factors[0]).min(first_b - b_objects);
        for n in b_objects..b_objects + b_now {
            let (_, bytes) = object(0xb, n, params.object_len);
            batch.push_object(B, bytes);
        }
        b_objects += b_now;
        chain.commit(&store, batch);
    }
    drop(store);
    let mut namespaces = 2;
    phases.push(measure(
        &path,
        &stored_a,
        params.small_cache,
        "baseline",
        &chain,
        b_objects,
        namespaces,
    ));

    // B grows.
    for factor in &params.b_factors[1..] {
        let store = RedbStore::open(&path, RedbConfig::default()).expect("open");
        let target = factor * params.a_objects;
        while b_objects < target {
            let mut batch = chain.batch();
            let end = (b_objects + params.objects_per_block).min(target);
            for n in b_objects..end {
                let (_, bytes) = object(0xb, n, params.object_len);
                batch.push_object(B, bytes);
            }
            b_objects = end;
            chain.commit(&store, batch);
        }
        drop(store);
        phases.push(measure(
            &path,
            &stored_a,
            params.small_cache,
            &format!("B x{factor}"),
            &chain,
            b_objects,
            namespaces,
        ));
    }

    // The namespace count grows: each new namespace gets two objects.
    for count in &params.namespace_counts {
        let store = RedbStore::open(&path, RedbConfig::default()).expect("open");
        while namespaces < *count {
            let mut batch = chain.batch();
            let end = (namespaces + params.objects_per_block / 2).min(*count);
            for ns in namespaces..end {
                let space = SpaceId::Namespace(ns + 1);
                for n in 0..2 {
                    let (_, bytes) = object(0xc0_0000 + ns, n, params.object_len);
                    batch.push_object(space, bytes);
                }
            }
            namespaces = end;
            chain.commit(&store, batch);
        }
        drop(store);
        phases.push(measure(
            &path,
            &stored_a,
            params.small_cache,
            &format!("{count} namespaces"),
            &chain,
            b_objects,
            namespaces,
        ));
    }

    // History grows: many small blocks touching B and the catalog.
    if params.history_blocks > 0 {
        let store = RedbStore::open(&path, RedbConfig::default()).expect("open");
        for _ in 0..params.history_blocks {
            let height = chain.height;
            let batch = block(
                None,
                height,
                1,
                &[(B, 4, params.object_len), (SpaceId::Catalog, 1, 120)],
            );
            b_objects += 4;
            chain.commit(&store, batch);
        }
        drop(store);
        phases.push(measure(
            &path,
            &stored_a,
            params.small_cache,
            &format!("+{} blocks", params.history_blocks),
            &chain,
            b_objects,
            namespaces,
        ));
    }
    phases
}
