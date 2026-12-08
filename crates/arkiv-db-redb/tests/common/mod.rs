//! Helpers shared by the redb experiment tests and the examples.
//!
//! Measurement directories live on a real disk, never in
//! `std::env::temp_dir()` (a RAM tmpfs here, where `fsync` does nothing):
//! `ARKIV_BENCH_DIR` if set, otherwise Cargo's per-target temporary
//! directory for tests, otherwise `<workspace>/target/bench`.

#![allow(dead_code)]

pub mod amplification;
pub mod crash;
pub mod creation;
pub mod disk_full;
pub mod history;
pub mod isolation;
pub mod lost_sync;
pub mod reconcile;
pub mod recovery;

use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

use alloy_primitives::keccak256;
use arkiv_db_redb::{
    RedbConfig, RedbStore,
    testing::{CrashDisk, CrashMode, DiskOp},
};
use arkiv_db_storage::{
    collect::{Collect, decode_dead_list, encode_dead_list},
    versioned::{
        CommitBatch, CommitOutcome, FIRST_LOCATOR, Head, Locator, ObjectId, SpaceId, Table,
        VersionedStore, height_key,
    },
};

/// A unique directory on a real disk, removed on drop.
#[derive(Debug)]
pub struct BenchDir {
    path: PathBuf,
}

impl BenchDir {
    /// Creates `<base>/<name>-<pid>-<n>`.
    pub fn new(name: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = base_dir().join(format!("{name}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create bench dir");
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn file(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }
}

impl Drop for BenchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// The real-disk base directory for measurements.
pub fn base_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("ARKIV_BENCH_DIR") {
        return PathBuf::from(dir);
    }
    if let Some(dir) = option_env!("CARGO_TARGET_TMPDIR") {
        return PathBuf::from(dir).join("arkiv-bench");
    }
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/bench")
}

/// The file system type of `path` from `/proc/mounts` (longest mount prefix).
pub fn filesystem_of(path: &Path) -> String {
    let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mounts = std::fs::read_to_string("/proc/mounts").unwrap_or_default();
    let mut best = (0, "unknown".to_owned());
    for line in mounts.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 3 {
            continue;
        }
        let mount = Path::new(fields[1]);
        if path.starts_with(mount) && fields[1].len() >= best.0 {
            best = (fields[1].len(), fields[2].to_owned());
        }
    }
    best.1
}

/// `keccak256`, the content address the redb store verifies.
pub fn keccak(bytes: &[u8]) -> ObjectId {
    keccak256(bytes).0
}

/// A deterministic object of exactly `len` bytes (at least 16).
pub fn object(tag: u64, n: u64, len: usize) -> (ObjectId, Vec<u8>) {
    let mut bytes = Vec::with_capacity(len.max(16));
    bytes.extend_from_slice(&tag.to_be_bytes());
    bytes.extend_from_slice(&n.to_be_bytes());
    let mut state = tag
        .wrapping_mul(0x9e37_79b9_7f4a_7c15)
        .wrapping_add(n)
        .wrapping_add(1);
    while bytes.len() < len {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        bytes.extend_from_slice(&state.to_le_bytes());
    }
    bytes.truncate(len.max(16));
    (keccak(&bytes), bytes)
}

/// The head of block `height` on chain `fork`.
pub fn head(height: u64, fork: u8) -> Head {
    let mut hash = keccak(&[&height.to_be_bytes()[..], &[fork]].concat());
    hash[0] = fork;
    Head { height, hash }
}

/// Encoded bytes of a stand-in block record.
pub fn block_bytes(height: u64, fork: u8, len: usize) -> Vec<u8> {
    let (_, mut bytes) = object(0xb10c_0000 + u64::from(fork), height, len.max(16));
    bytes[..8].copy_from_slice(&height.to_be_bytes());
    bytes
}

/// A block-shaped batch: `objects` objects per listed space, plus a block,
/// manifest, block-index and one inclusion record, moving the head from
/// `parent` to `head(height, fork)`; a first block, whose objects start at
/// the first locator.
pub fn block(
    parent: Option<Head>,
    height: u64,
    fork: u8,
    objects: &[(SpaceId, u64, usize)],
) -> CommitBatch {
    block_at(FIRST_LOCATOR, parent, height, fork, objects)
}

/// [`block`] on top of `previous`, its objects after `previous`'s.
pub fn block_after(
    previous: &CommitBatch,
    height: u64,
    fork: u8,
    objects: &[(SpaceId, u64, usize)],
) -> CommitBatch {
    block_at(
        previous.next_locator(),
        Some(previous.new_head),
        height,
        fork,
        objects,
    )
}

/// [`block`] with its objects from locator `first`.
pub fn block_at(
    first: Locator,
    parent: Option<Head>,
    height: u64,
    fork: u8,
    objects: &[(SpaceId, u64, usize)],
) -> CommitBatch {
    let new = head(height, fork);
    let mut batch = CommitBatch::new(parent, new, first);
    for (space, count, len) in objects {
        let tag = match space {
            SpaceId::Catalog => 1,
            SpaceId::Host => 2,
            SpaceId::Namespace(id) => 1_000 + id,
        };
        for n in 0..*count {
            let (_, bytes) = object(
                tag * 1_000_003 + u64::from(fork),
                height * 100_000 + n,
                *len,
            );
            batch.push_object(*space, bytes);
        }
    }
    batch
        .put_record(
            Table::Blocks,
            height_key(height),
            block_bytes(height, fork, 300),
        )
        .put_record(
            Table::Manifests,
            height_key(height),
            block_bytes(height, fork.wrapping_add(100), 120),
        )
        .put_record(Table::BlockIndex, new.hash, height_key(height))
        .put_record(
            Table::Inclusions,
            [&[0u8][..], &height.to_be_bytes(), &[fork]].concat(),
            height_key(height).to_vec(),
        );
    batch
}

/// Consecutive blocks of one chain (fork 1), each built on the one before,
/// its objects after the one before's.
#[derive(Clone, Debug)]
pub struct Chain {
    head: Option<Head>,
    next: Locator,
    /// When collecting: each block lists the first `dead` objects of the
    /// block before it dead, with the horizon `lag` heights below the new
    /// head, and pushes and pops one release entry in turn.
    collecting: Option<Collecting>,
    previous: Vec<(SpaceId, Locator)>,
    release: u64,
}

#[derive(Clone, Copy, Debug)]
struct Collecting {
    dead: usize,
    lag: u64,
}

impl Default for Chain {
    fn default() -> Self {
        Self {
            head: None,
            next: FIRST_LOCATOR,
            collecting: None,
            previous: Vec::new(),
            release: 0,
        }
    }
}

impl Chain {
    /// The head of the last block built, `None` before the first.
    pub fn head(&self) -> Option<Head> {
        self.head
    }

    /// The height the next block will have.
    pub fn height(&self) -> u64 {
        self.head.map_or(0, |head| head.height + 1)
    }

    /// A chain whose blocks collect: each lists the first `dead` objects
    /// of the block before it dead, so every block from the second on
    /// writes a dead list, and deletes the lists `lag` or more heights
    /// below it (at least one: the horizon is below the new head).
    pub fn collecting(dead: usize, lag: u64) -> Self {
        Self {
            collecting: Some(Collecting {
                dead,
                lag: lag.max(1),
            }),
            ..Self::default()
        }
    }

    /// Builds the next block; see [`block`] for `objects`.
    pub fn next(&mut self, objects: &[(SpaceId, u64, usize)]) -> CommitBatch {
        let height = self.height();
        let mut batch = block_at(self.next, self.head, height, 1, objects);
        // The first block replaces nothing (and a horizon must be below the
        // new head): it lists nothing.
        if let Some(Collecting { dead, lag }) = self.collecting.filter(|_| height > 0) {
            let mut collect = Collect {
                dead: self.previous.iter().take(dead).copied().collect(),
                horizon: height.saturating_sub(lag),
                delete_budget: 0,
                ..Collect::default()
            };
            // Alternately push one opaque release entry and pop it.
            if height % 2 == 1 {
                collect.release_push.push(height.to_be_bytes().to_vec());
            } else if height > 0 {
                self.release += 1;
                collect.release_pop.push(self.release);
            }
            batch.collect = Some(collect);
        }
        self.previous = batch
            .objects
            .iter()
            .map(|(space, locator, _)| (*space, *locator))
            .collect();
        self.head = Some(batch.new_head);
        self.next = batch.next_locator();
        batch
    }
}

/// What a store holds after committing `batches` in order: objects, dead
/// lists (sorted as stored) and release entries, by the rules of
/// `arkiv_db_storage::collect::apply`.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Model {
    pub objects: BTreeMap<(SpaceId, Locator), Vec<u8>>,
    pub dead: BTreeMap<u64, Vec<(SpaceId, Locator)>>,
    pub release: BTreeMap<u64, Vec<u8>>,
    pub next_locator: Locator,
}

impl Model {
    pub fn of<'a>(batches: impl IntoIterator<Item = &'a CommitBatch>) -> Self {
        let mut model = Self {
            next_locator: FIRST_LOCATOR,
            ..Self::default()
        };
        let mut next_release = 1;
        for batch in batches {
            for (space, locator, bytes) in &batch.objects {
                model.objects.insert((*space, *locator), bytes.clone());
            }
            model.next_locator = batch.next_locator();
            let Some(collect) = &batch.collect else {
                continue;
            };
            let height = batch.new_head.height;
            if !collect.dead.is_empty() {
                let list = decode_dead_list(&encode_dead_list(&collect.dead)).unwrap();
                model.dead.insert(height, list);
            }
            for sequence in &collect.release_pop {
                model
                    .release
                    .remove(sequence)
                    .expect("popped entry present");
            }
            for entry in &collect.release_push {
                model.release.insert(next_release, entry.clone());
                next_release += 1;
            }
            let floor = collect.delete_budget + 2 * collect.dead.len() as u64;
            let mut deleted = 0;
            while deleted < floor {
                let Some((&listed, _)) = model.dead.first_key_value() else {
                    break;
                };
                if listed > collect.horizon {
                    break;
                }
                for key in model.dead.remove(&listed).unwrap() {
                    model.objects.remove(&key).expect("listed object present");
                    deleted += 1;
                }
            }
        }
        model
    }
}

/// Asserts that `store` holds exactly what committing `batches` leaves:
/// every object, dead list and release entry (none more), the counter, and
/// every record of the batches.
pub fn assert_holds<'a>(
    store: &dyn VersionedStore,
    batches: impl IntoIterator<Item = &'a CommitBatch> + Clone,
    context: &str,
) {
    let model = Model::of(batches.clone());
    let dump = store.dump().unwrap();
    assert_eq!(
        dump.objects.keys().collect::<Vec<_>>(),
        model.objects.keys().collect::<Vec<_>>(),
        "{context}: stored objects"
    );
    assert!(dump.objects == model.objects, "{context}: object bytes");
    assert_eq!(dump.dead, model.dead, "{context}: dead lists");
    assert_eq!(dump.release, model.release, "{context}: release list");
    assert_eq!(dump.next_locator, model.next_locator, "{context}: counter");
    assert_eq!(
        dump.collector.stored_objects,
        model.objects.len() as u64,
        "{context}: counted objects"
    );
    for batch in batches {
        for (table, key, value) in &batch.records {
            assert_eq!(
                store.read_record(*table, key).unwrap().as_ref(),
                Some(value),
                "{context}: {table:?} record of block {}",
                batch.new_head.height
            );
        }
    }
}

/// Asserts `Committed`.
pub fn commit(store: &dyn VersionedStore, batch: &CommitBatch) {
    let outcome = store.commit(batch);
    assert_eq!(outcome, CommitOutcome::Committed);
}

/// Asserts that every object and record of `batch` is stored.
pub fn assert_applied(store: &dyn VersionedStore, batch: &CommitBatch) {
    for (space, locator, bytes) in &batch.objects {
        assert_eq!(
            store.read_object(*space, *locator).unwrap().as_ref(),
            Some(bytes),
            "object of block {} in {space:?}",
            batch.new_head.height
        );
    }
    for (table, key, value) in &batch.records {
        assert_eq!(
            store.read_record(*table, key).unwrap().as_ref(),
            Some(value),
            "{table:?} record of block {}",
            batch.new_head.height
        );
    }
}

/// Asserts that no object and no record of `batch` is stored (for batches
/// whose objects and records are all new).
pub fn assert_absent(store: &dyn VersionedStore, batch: &CommitBatch) {
    for (space, locator, _) in &batch.objects {
        assert_eq!(
            store.read_object(*space, *locator).unwrap(),
            None,
            "object of uncommitted block {} in {space:?}",
            batch.new_head.height
        );
    }
    for (table, key, _) in &batch.records {
        assert_eq!(
            store.read_record(*table, key).unwrap(),
            None,
            "{table:?} record of uncommitted block {}",
            batch.new_head.height
        );
    }
}

/// A 1 MiB redb cache, with or without quick repair (two-phase commit).
pub fn config(quick_repair: bool) -> RedbConfig {
    RedbConfig {
        quick_repair,
        two_phase_commit: quick_repair,
        ..RedbConfig::with_cache_size(1 << 20)
    }
}

/// A 64 KiB redb cache with the store's default settings.
pub fn small_cache_config() -> RedbConfig {
    RedbConfig::with_cache_size(64 << 10)
}

/// A redb store on a simulated disk, reopenable on the same disk.
pub fn crash_store(disk: &CrashDisk, config: RedbConfig) -> RedbStore {
    let disk = disk.clone();
    RedbStore::with_backend(move || Ok(disk.backend()), config).expect("open store on crash disk")
}

/// The durable image of a new store after committing `batches` (every commit
/// synced; the store is then cut off, so no clean close runs).
pub fn durable_image(config: RedbConfig, batches: &[CommitBatch]) -> Vec<u8> {
    let disk = CrashDisk::new();
    let store = crash_store(&disk, config);
    for batch in batches {
        commit(&store, batch);
    }
    disk.crash(store, CrashMode::DurableOnly)
}

/// The mutating backend calls of one complete commit of `batch` on `image`.
pub fn commit_trace(image: &[u8], config: RedbConfig, batch: &CommitBatch) -> Vec<DiskOp> {
    let disk = CrashDisk::from_image(image.to_vec());
    let store = crash_store(&disk, config);
    let start = disk.mutating_trace().len();
    commit(&store, batch);
    disk.mutating_trace()[start..].to_vec()
}

/// Arms `disk` to fail call `k` of `trace` (a trace of the commit about to
/// run) with an error of `kind`.
pub fn fail_call(disk: &CrashDisk, trace: &[DiskOp], k: usize, kind: io::ErrorKind) {
    let op = trace[k];
    let skip = trace[..k].iter().filter(|earlier| **earlier == op).count() as u64;
    disk.fail(op, skip, kind);
}

pub fn timed<T>(work: impl FnOnce() -> T) -> (T, Duration) {
    let started = Instant::now();
    let value = work();
    (value, started.elapsed())
}

/// The value at quantile `q` (0..=1) of `samples` (sorted in place).
pub fn quantile(samples: &mut [Duration], q: f64) -> Duration {
    if samples.is_empty() {
        return Duration::ZERO;
    }
    samples.sort();
    let index = ((samples.len() - 1) as f64 * q).round() as usize;
    samples[index]
}

/// Megabytes (10^6 bytes) for reports.
pub fn mb(bytes: u64) -> f64 {
    bytes as f64 / 1e6
}
