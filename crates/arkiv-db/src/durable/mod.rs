//! Durable engine-only publications over a [`VersionedStore`].
//!
//! All retained states live in storage. The facade retains one stored-root
//! head and at most one bounded prepared batch, never a history vector; it
//! also keeps the validated manifests of up to [`MANIFEST_CACHE`] recent
//! heights (plain data, no snapshot or pin), so that opening a retained
//! snapshot reads no record (see [`DurableEngine::snapshot`]).
//! Callers grant it exclusive writer/recovery authority over the store.
//! This profile stores no node blocks, receipts or signing state.
//!
//! State history is retained according to [`Retention`] (archive by
//! default); see the [`retention`] module for the floor and pin semantics.

mod adopt;
mod bulk;
pub(crate) mod cache;
pub mod collect;
mod format;
mod prepare;
pub mod reachability;
pub mod records;
mod release;
pub mod retention;
pub mod simulator;
mod streaming;
pub(crate) mod walk;
pub use bulk::{BulkBuild, BulkGenesisBuilder};

use crate::{
    B256, Branch, Cost, EngineError, SealedCandidate, Snapshot, SnapshotId, nodes::Nodes,
    state::RootLocators,
};
use arkiv_db_storage::versioned::{
    CommitBatch, CommitOutcome, Head, Health, Locator, StorageError, StorageErrorKind, Table,
    VersionedStore,
};
pub use cache::CacheStats;
use cache::Context;
pub use format::{EngineGenesis, EngineManifest};
use format::{GENESIS_KEY, GENESIS_MAX_BYTES, MANIFEST_MAX_BYTES, PROFILE_KEY, profile_bytes};
pub use prepare::PreparationStats;
use retention::RetentionState;
pub use retention::{Retention, RetentionStatus};
use std::{
    collections::BTreeMap,
    fmt,
    sync::{Arc, Mutex, PoisonError, atomic::Ordering},
};

/// Visits a staging walk spends per object it stages, at most (state layout
/// 3). Every staged object is a node of 32 bytes or more or a value object,
/// visited once each (a value object is a visit of its own). The walk also
/// visits the inline nodes embedded in a new node: only a branch embeds any
/// (at most sixteen, one per slot), and only buckets are inline, since a
/// branch outweighs whatever fits in 31 bytes and an extension's child is a
/// branch, referenced by hash. So a node and its inline children are at
/// most 17 visits. (Nothing is shared: a node held in two places is staged,
/// and visited, once per place.)
pub const PREPARE_VISITS_PER_OBJECT: u64 = 17;

/// Runtime policy; none of these options changes logical state.
/// `retention` decides which historical snapshots this node serves; it is a
/// node-local choice, not part of genesis.
#[derive(Clone, Debug)]
pub struct Options {
    pub cache_bytes: usize,
    pub cache_entries: usize,
    pub prepare_bytes: usize,
    pub prepare_objects: usize,
    /// Nodes and value objects one preparation may visit. The default is
    /// [`PREPARE_VISITS_PER_OBJECT`] per object `prepare_objects` admits, so
    /// the visit budget never refuses a candidate the object cap admits.
    pub prepare_visits: u64,
    pub retention: Retention,
    /// With a retention window: objects of dropped subtrees (the store's
    /// release list) each commit walks and lists dead at most.
    pub gc_release_budget: u64,
    /// With a retention window: dead objects each commit deletes at least
    /// once the horizon allows, on top of twice the objects that died in
    /// it (whole dead lists, so a commit may delete more).
    pub gc_delete_budget: u64,
    /// List what leaves the head but delete nothing (measurement only).
    pub gc_count_only: bool,
    /// After every committed collecting commit, check the whole store
    /// against its retained states ([`collect::verify`]) and fail the
    /// commit's caller on a violation. Reads the whole store: tests only.
    #[doc(hidden)]
    pub verify_collection: bool,
    /// Simulator profile with a retention window: expire per-height
    /// records (blocks, manifests, index entries, inclusions, floor
    /// records) below the record floor, inside block commits (see
    /// [`records`]). The floor never moves back once records expired.
    pub prune_records: bool,
    /// Simulator profile: the host refuses an identity included in the
    /// last `k` heights, so inclusions of those heights are kept, and an
    /// older inclusion of the same identity is replaced by a new block.
    /// `None`: every inclusion is kept and none is replaced (the unsigned
    /// simulator's rule).
    pub inclusion_window: Option<u64>,
    /// Heights whose expired records each commit deletes at least, on top
    /// of a sixteenth of the backlog.
    pub record_delete_budget: u64,
}
impl Default for Options {
    fn default() -> Self {
        Self {
            // 2 GiB of decoded nodes, 512 bytes an entry: a cap that fills
            // with use. On a 16.8-million-entity state 8 MiB missed 95% of
            // the term map's loads (docs/read-study.md); resident memory
            // is two to three times the cap when it is full.
            cache_bytes: 2 * 1024 * 1024 * 1024,
            cache_entries: 4 * 1024 * 1024,
            prepare_bytes: 32 * 1024 * 1024,
            prepare_objects: 100_000,
            prepare_visits: PREPARE_VISITS_PER_OBJECT * 100_000,
            retention: Retention::Archive,
            gc_release_budget: 4096,
            gc_delete_budget: 4096,
            gc_count_only: false,
            verify_collection: false,
            prune_records: false,
            inclusion_window: None,
            record_delete_budget: 64,
        }
    }
}
impl Options {
    fn validate(&self) -> Result<(), DurableError> {
        for (count, width) in [(self.cache_entries, 128usize), (self.prepare_objects, 128)] {
            let bytes = count
                .checked_mul(width)
                .ok_or_else(|| incompatible("container limit overflow"))?;
            if bytes > isize::MAX as usize {
                return Err(incompatible(
                    "container limit exceeds addressable allocation",
                ));
            }
        }
        if self.cache_bytes > isize::MAX as usize || self.prepare_bytes > isize::MAX as usize {
            return Err(incompatible("payload limit exceeds addressable allocation"));
        }
        Ok(())
    }
}

/// Lifecycle failures issue no deterministic engine receipt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DurableError {
    Engine(EngineError),
    Storage(StorageError),
    ResourceLimit(String),
    SequenceExhausted,
    StaleGeneration,
    WriterUnavailable,
    AlreadyPrepared,
    NoPrepared,
}
impl fmt::Display for DurableError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Engine(e) => e.fmt(f),
            Self::Storage(e) => e.fmt(f),
            Self::ResourceLimit(s) => write!(f, "storage preparation limit: {s}"),
            other => write!(f, "durable lifecycle: {other:?}"),
        }
    }
}
impl std::error::Error for DurableError {}
impl From<StorageError> for DurableError {
    fn from(e: StorageError) -> Self {
        Self::Storage(e)
    }
}
impl From<EngineError> for DurableError {
    fn from(e: EngineError) -> Self {
        Self::Engine(e)
    }
}
pub(crate) fn corrupt(s: impl Into<String>) -> DurableError {
    StorageError::new(StorageErrorKind::Corrupt, s).into()
}
pub(crate) fn incompatible(s: impl Into<String>) -> DurableError {
    StorageError::new(StorageErrorKind::Incompatible, s).into()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriterState {
    Ready,
    Prepared,
    Uncertain,
    Unavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommitInfo {
    pub snapshot: SnapshotId,
    pub commit_id: B256,
    pub state_root: B256,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Publication {
    Committed(CommitInfo),
    NotCommitted(StorageError),
    Indeterminate(StorageError),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Recovery {
    Ready,
    RetryPrepared,
    /// Exact application observed after uncertainty. Reading it back does
    /// not certify medium durability; this handle may not write again.
    ObservedCommittedDurabilityUnknown(CommitInfo),
}

/// The original candidate is returned on every precommit preparation failure.
#[derive(Debug)]
pub struct PrepareFailure {
    pub error: DurableError,
    pub candidate: Box<SealedCandidate>,
}
impl fmt::Display for PrepareFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.error.fmt(f)
    }
}
impl std::error::Error for PrepareFailure {}

struct Prepared {
    batch: CommitBatch,
    manifest: EngineManifest,
    /// Where the new head's roots are stored.
    roots: RootLocators,
    snapshot: Snapshot,
    info: CommitInfo,
    generation: u64,
    /// The state floor this publication records.
    floor: u64,
    /// The record floor this publication records.
    records: records::RecordFloor,
}

/// Most manifests of heights below the head that an engine keeps for
/// [`DurableEngine::snapshot`]. About 600 bytes each.
pub const MANIFEST_CACHE: usize = 256;

/// Manifests of retained heights below the head, as [`read_manifest`]
/// returned them, each with the context generation it was read under.
///
/// Every entry is what the store holds for its height and keeps holding
/// while the height is retained: a manifest is written once, by the commit
/// of its height, and deleted only with the records of a height below the
/// record floor, which never passes the state floor. A lookup is made only
/// after the floor check of the read, and only an entry of the current
/// generation answers, so a recovery (which advances the generation)
/// discards every entry. Entries below the floor are dropped whenever one
/// is added, and the least recently used goes first when it is full.
#[derive(Default)]
struct ManifestCache {
    entries: BTreeMap<u64, CachedManifest>,
    /// Advances on every insertion and hit.
    clock: u64,
}

struct CachedManifest {
    generation: u64,
    manifest: Arc<(EngineManifest, RootLocators)>,
    used: u64,
}

impl ManifestCache {
    fn get(
        &mut self,
        sequence: u64,
        generation: u64,
    ) -> Option<Arc<(EngineManifest, RootLocators)>> {
        let entry = self
            .entries
            .get_mut(&sequence)
            .filter(|entry| entry.generation == generation)?;
        self.clock += 1;
        entry.used = self.clock;
        Some(entry.manifest.clone())
    }

    fn insert(
        &mut self,
        generation: u64,
        manifest: Arc<(EngineManifest, RootLocators)>,
        floor: u64,
    ) {
        self.clock += 1;
        let entry = CachedManifest {
            generation,
            manifest,
            used: self.clock,
        };
        self.entries.insert(entry.manifest.0.sequence, entry);
        self.entries = self.entries.split_off(&floor);
        while self.entries.len() > MANIFEST_CACHE {
            let oldest = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.used)
                .map(|(sequence, _)| *sequence)
                .expect("the cache is not empty");
            self.entries.remove(&oldest);
        }
    }
}

/// The release walks of an engine's prepared commits (what each commit
/// makes unreachable from the head): what the last one listed, and how
/// many ran and how long they took in this process.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ReleaseWalks {
    /// Objects of the paths the last commit replaced, and of the release
    /// list's subtrees, that its walk listed dead.
    pub last_replaced: u64,
    pub last_released: u64,
    pub walks: u64,
    pub seconds: f64,
}

/// Noncanonical resident-state and preparation counters; backend/caller
/// transient ownership is reported separately, not hidden in cache bytes.
#[derive(Clone, Debug)]
pub struct DurableStats {
    pub cache: CacheStats,
    pub last_preparation: PreparationStats,
    pub published_sequence: u64,
    pub resident_manifests: usize,
    pub pending_payload_bytes: u64,
    pub retention: RetentionStatus,
    /// The store's object and collection counters.
    pub collector: Option<arkiv_db_storage::collect::CollectorState>,
    /// Whether commits collect, and from which height the store does.
    pub collects: bool,
    pub collects_from: Option<u64>,
    /// The figures of the last collecting commit of this process.
    pub collect_report: Option<arkiv_db_storage::collect::CollectReport>,
    /// The release walks of this engine's commits.
    pub release: ReleaseWalks,
    /// The record floor and deletion cursor of the durable head.
    pub records: records::RecordFloor,
}

pub struct DurableEngine {
    context: Arc<Context>,
    genesis: EngineGenesis,
    options: Options,
    instance: u64,
    head: Snapshot,
    manifest: EngineManifest,
    /// Where the head's roots are stored.
    roots: RootLocators,
    pending: Option<Prepared>,
    state: WriterState,
    last_preparation: PreparationStats,
    simulator: Option<simulator::SimulatorIdentity>,
    retention: Arc<RetentionState>,
    /// Commits list what leaves the head and delete what the horizon
    /// passed (a retention window).
    collects: bool,
    /// The store's collection record ([`collect::COLLECTS_FROM_KEY`]).
    collects_from: Option<u64>,
    /// The last commit's release walk figures.
    release: ReleaseWalks,
    /// The record floor of the durable head.
    records: records::RecordFloor,
    /// Validated manifests of recent heights below the head.
    manifests: Mutex<ManifestCache>,
}
impl fmt::Debug for DurableEngine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DurableEngine")
            .field("head", &self.head())
            .field("writer", &self.state)
            .finish_non_exhaustive()
    }
}

fn required(
    store: &dyn VersionedStore,
    table: Table,
    key: &[u8],
    cap: usize,
) -> Result<Vec<u8>, DurableError> {
    store
        .read_record_bounded(table, key, cap)?
        .ok_or_else(|| corrupt(format!("required {table:?} record missing")))
}
/// Every record of `batch` is stored with the same bytes.
fn records_present(
    store: &dyn VersionedStore,
    batch: &CommitBatch,
    mismatch: &'static str,
) -> Result<(), DurableError> {
    for (table, key, bytes) in &batch.records {
        if required(store, *table, key, bytes.len())? != *bytes {
            return Err(corrupt(mismatch));
        }
    }
    Ok(())
}
/// No record of `batch` is stored.
fn records_absent(
    store: &dyn VersionedStore,
    batch: &CommitBatch,
    present: &'static str,
) -> Result<(), DurableError> {
    for (table, key, bytes) in &batch.records {
        // A record the batch replaces is present before it applies.
        if batch.removes_record(*table, key) {
            continue;
        }
        if store
            .read_record_bounded(*table, key, bytes.len())?
            .is_some()
        {
            return Err(corrupt(present));
        }
    }
    Ok(())
}
fn head_of(manifest: &EngineManifest) -> Head {
    Head {
        height: manifest.sequence,
        hash: manifest.id().0,
    }
}
fn info_of(manifest: &EngineManifest) -> CommitInfo {
    CommitInfo {
        snapshot: SnapshotId::from_sequence(manifest.sequence),
        commit_id: manifest.id(),
        state_root: manifest.state_root,
    }
}

fn read_manifest(
    store: &dyn VersionedStore,
    genesis: &EngineGenesis,
    sequence: u64,
) -> Result<EngineManifest, DurableError> {
    let bytes = required(
        store,
        Table::Manifests,
        &sequence.to_be_bytes(),
        MANIFEST_MAX_BYTES,
    )?;
    let manifest = EngineManifest::from_envelope(&bytes)?;
    if manifest.sequence != sequence || manifest.genesis != genesis.id() {
        return Err(corrupt("manifest sequence/genesis association"));
    }
    let index = required(store, Table::BlockIndex, manifest.id().as_slice(), 8)?;
    if index != sequence.to_be_bytes() {
        return Err(corrupt("manifest index association"));
    }
    if let Some((parent_sequence, id)) = manifest.parent {
        let index = required(store, Table::BlockIndex, id.as_slice(), 8)?;
        if index != parent_sequence.to_be_bytes() {
            return Err(corrupt("manifest parent index association"));
        }
    } else if manifest.state != genesis.initial_header() {
        return Err(corrupt(
            "genesis state does not match configured initial state",
        ));
    }
    Ok(manifest)
}

fn read_open(
    store: &dyn VersionedStore,
    expected: &EngineGenesis,
    simulator: Option<&simulator::SimulatorIdentity>,
) -> Result<EngineManifest, DurableError> {
    if let Health::Failed(e) = store.health() {
        return Err(e.into());
    }
    let profile = required(store, Table::Meta, PROFILE_KEY, 12)?;
    if profile.len() != 12 {
        return Err(corrupt("malformed engine profile length"));
    }
    let expected_profile = simulator.map_or_else(profile_bytes, |_| simulator::profile_bytes());
    if profile != expected_profile {
        return Err(incompatible("unknown engine profile/version"));
    }
    if let Some(identity) = simulator {
        let found = simulator::read_identity(store)?;
        if found != *identity {
            return Err(incompatible(
                "simulator identity/config does not match file",
            ));
        }
    }
    let bytes = required(store, Table::Meta, GENESIS_KEY, GENESIS_MAX_BYTES + 32)?;
    let genesis = EngineGenesis::from_envelope(&bytes)?;
    if genesis != *expected {
        return Err(incompatible(
            "expected engine genesis/config does not match file",
        ));
    }
    let head = store
        .head()?
        .ok_or_else(|| corrupt("engine head missing"))?;
    let zero = read_manifest(store, expected, 0)?;
    let manifest = if head.height == 0 {
        zero
    } else {
        read_manifest(store, expected, head.height)?
    };
    if head_of(&manifest) != head {
        return Err(corrupt("head/manifest association"));
    }
    if simulator.is_some() {
        simulator::read_block(store, &manifest)?;
    }
    Ok(manifest)
}

/// The state floor recorded with the commit of `sequence`; zero if none.
fn read_floor(store: &dyn VersionedStore, sequence: u64) -> Result<u64, DurableError> {
    let Some(bytes) =
        store.read_record_bounded(Table::Meta, retention::floor_key(sequence).as_bytes(), 8)?
    else {
        return Ok(0);
    };
    let floor = <[u8; 8]>::try_from(bytes.as_slice())
        .map(u64::from_be_bytes)
        .map_err(|_| corrupt("malformed state floor record"))?;
    if floor == 0 || floor > sequence {
        return Err(corrupt("state floor record outside the published range"));
    }
    Ok(floor)
}

/// Metadata name of the root locators of height `sequence`.
pub(crate) fn roots_key(sequence: u64) -> String {
    format!("engine/state-roots/{sequence:016x}")
}

/// The root locators recorded with the commit of `sequence`.
pub(crate) fn read_roots(
    store: &dyn VersionedStore,
    sequence: u64,
) -> Result<RootLocators, DurableError> {
    let bytes = required(
        store,
        Table::Meta,
        roots_key(sequence).as_bytes(),
        RootLocators::ENCODED_LEN,
    )?;
    RootLocators::decode(&bytes).ok_or_else(|| corrupt("malformed state roots record"))
}

fn manifest_batch(
    parent: Option<Head>,
    manifest: &EngineManifest,
    roots: RootLocators,
    first_locator: Locator,
) -> CommitBatch {
    let mut batch = CommitBatch::new(parent, head_of(manifest), first_locator);
    batch
        .put_record(
            Table::Meta,
            roots_key(manifest.sequence),
            roots.encode().to_vec(),
        )
        .put_record(
            Table::Manifests,
            manifest.sequence.to_be_bytes(),
            manifest.envelope(),
        )
        .put_record(
            Table::BlockIndex,
            manifest.id().0,
            manifest.sequence.to_be_bytes().to_vec(),
        );
    batch
}

/// The records of a height-zero publication, in the order every
/// initialization path writes them.
fn genesis_batch(
    manifest: &EngineManifest,
    roots: RootLocators,
    first_locator: Locator,
    genesis: &EngineGenesis,
    identity: Option<&simulator::SimulatorIdentity>,
    packet: Option<&simulator::SimulatorPacket>,
) -> Result<CommitBatch, DurableError> {
    let mut batch = manifest_batch(None, manifest, roots, first_locator);
    let profile = identity.map_or_else(profile_bytes, |_| simulator::profile_bytes());
    batch
        .put_record(Table::Meta, PROFILE_KEY, profile)
        .put_record(Table::Meta, GENESIS_KEY, genesis.envelope());
    if let Some(identity) = identity {
        batch.put_record(Table::Meta, simulator::IDENTITY_KEY, identity.envelope()?);
    }
    if let Some(packet) = packet {
        packet.append(&mut batch, manifest)?;
    }
    Ok(batch)
}

/// Whether a headless store already holds a profile,
/// genesis or simulator identity record.
fn has_engine_metadata(store: &dyn VersionedStore) -> Result<bool, DurableError> {
    for key in [PROFILE_KEY, GENESIS_KEY, simulator::IDENTITY_KEY] {
        let cap = GENESIS_MAX_BYTES + simulator::IDENTITY_MAX_BYTES + 32;
        if store.read_record_bounded(Table::Meta, key, cap)?.is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Prove that genesis is self-contained using only staged objects. Normal
/// commits may stop staging at stored links; an initializer must not inherit
/// those links from another database. Iteration retains only traversal stacks,
/// and the shared allowance bounds both object loads and decoded entries.
fn verify_genesis_objects(
    candidate: &SealedCandidate,
    genesis: &EngineGenesis,
    options: &Options,
    objects: &[(arkiv_db_storage::versioned::SpaceId, Locator, Vec<u8>)],
    roots: RootLocators,
) -> Result<(), DurableError> {
    use arkiv_db_storage::versioned::SpaceId;
    use arkiv_db_trie::{MerkleMap, NodeLoader, StoredRef, TrieKey, TrieValue};
    use std::{cell::Cell, collections::BTreeMap};

    struct Loader<'a> {
        objects: &'a BTreeMap<(SpaceId, Locator), &'a [u8]>,
        space: SpaceId,
        remaining: &'a Cell<u64>,
    }
    struct VerificationError(DurableError);
    impl From<arkiv_db_trie::TrieError> for VerificationError {
        fn from(error: arkiv_db_trie::TrieError) -> Self {
            Self(incompatible(format!(
                "genesis objects are not self-contained: {error}"
            )))
        }
    }
    impl Loader<'_> {
        fn spend(&self) -> Result<(), DurableError> {
            let remaining = self.remaining.get().checked_sub(1).ok_or_else(|| {
                DurableError::ResourceLimit("genesis verification visit cap".into())
            })?;
            self.remaining.set(remaining);
            Ok(())
        }
    }
    impl<V: TrieValue> NodeLoader<V> for Loader<'_> {
        type Error = VerificationError;
        fn read(&self, at: &StoredRef) -> Result<Option<Vec<u8>>, Self::Error> {
            self.spend().map_err(VerificationError)?;
            Ok(self
                .objects
                .get(&(self.space, at.locator))
                .map(|bytes| bytes.to_vec()))
        }
    }
    /// Reads the map back from the staged objects alone: the root, then
    /// every object by the locators the stored forms name.
    fn check_map<K: TrieKey, V: TrieValue>(
        stored: &MerkleMap<K, V>,
        loader: &Loader<'_>,
        mut visit: impl FnMut(K, V) -> Result<(), DurableError>,
    ) -> Result<(), DurableError> {
        let map = stored;
        let mut count = 0u64;
        for entry in stored.iter(loader) {
            loader.spend()?;
            let (key, value) = entry.map_err(|error| error.0)?;
            visit(key, value)?;
            count += 1;
        }
        if count != map.len() {
            return Err(incompatible("genesis map entry count mismatch"));
        }
        Ok(())
    }

    let objects: BTreeMap<_, _> = objects
        .iter()
        .map(|(space, locator, bytes)| ((*space, *locator), bytes.as_slice()))
        .collect();
    let stored = crate::engine::WorkingState::stored(&candidate.state_header(), roots)
        .map_err(|error| incompatible(format!("genesis roots: {error}")))?;
    let remaining = Cell::new(options.prepare_visits);
    let loader = |space| Loader {
        objects: &objects,
        space,
        remaining: &remaining,
    };
    check_map(&stored.catalog, &loader(SpaceId::Catalog), |id, leaf| {
        if leaf.descriptor.id != id || id.ordinal() >= candidate.state.next_namespace {
            return Err(incompatible("genesis namespace association/allocator"));
        }
        let loader = loader(SpaceId::Namespace(id.ordinal()));
        // Raw keys have a fixed codec bound; raw values intentionally have
        // no Limits value-length admission rule. Preflight has checked their
        // codec width and the genesis object-byte ceiling.
        check_map(&leaf.records, &loader, |_, _| Ok(()))?;
        check_map(&leaf.typed.keys, &loader, |_, _| Ok(()))?;
        check_map(&leaf.typed.rows, &loader, |_, row| {
            crate::typed::validate_create(&genesis.limits, &row.cells)
                .map_err(|fault| incompatible(format!("genesis row fails admission: {fault:?}")))
        })?;
        check_map(&leaf.typed.terms, &loader, |_, posting| {
            // Decoded from a stored term map, a chunked posting's
            // directory is a stored root: every read is a staged object.
            let ids = crate::posting::walk_directory(&posting, &loader, |_, _| {
                loader.spend().map_err(VerificationError)
            })
            .map_err(|error: VerificationError| error.0)?;
            if ids != posting.len() {
                return Err(incompatible("genesis map entry count mismatch"));
            }
            Ok(())
        })
    })?;
    check_map(&stored.host, &loader(SpaceId::Host), |_, blob| {
        if blob.0.len() > crate::HOST_VALUE_MAX {
            return Err(incompatible("genesis host value exceeds engine limit"));
        }
        Ok(())
    })
}

impl DurableEngine {
    /// Explicit initialization. Uncertainty returns a recovery token and no
    /// engine/head. Never call this as a fallback for an open error.
    pub fn initialize(
        store: Arc<dyn VersionedStore>,
        genesis: EngineGenesis,
        options: Options,
    ) -> Result<Initialization, DurableError> {
        Self::initialize_inner(store, genesis, options, None, None, None)
    }

    fn initialize_inner(
        store: Arc<dyn VersionedStore>,
        genesis: EngineGenesis,
        options: Options,
        simulator: Option<simulator::SimulatorIdentity>,
        packet: Option<simulator::SimulatorPacket>,
        candidate: Option<SealedCandidate>,
    ) -> Result<Initialization, DurableError> {
        genesis.validate()?;
        options.validate()?;
        if genesis.initial_state.is_some() != candidate.is_some() {
            return Err(incompatible(
                "explicit initial state requires a prefilled genesis candidate",
            ));
        }
        if simulator.is_some() != packet.is_some() {
            return Err(incompatible(
                "simulator initialization requires a host packet",
            ));
        }
        if let Some(packet) = &packet {
            packet.check_fits(&options)?;
        }
        if let Some(identity) = &simulator {
            identity.validate(&genesis)?;
            if store
                .read_record_bounded(
                    Table::Meta,
                    simulator::IDENTITY_KEY,
                    simulator::IDENTITY_MAX_BYTES,
                )?
                .is_some()
            {
                return Err(incompatible("store already contains simulator metadata"));
            }
        }
        if store.head()?.is_some()
            || store
                .read_record_bounded(Table::Meta, PROFILE_KEY, 12)?
                .is_some()
            || store
                .read_record_bounded(Table::Meta, GENESIS_KEY, GENESIS_MAX_BYTES + 32)?
                .is_some()
        {
            return Err(incompatible(
                "store already contains a head or engine metadata",
            ));
        }
        let visits = if let Some(candidate) = &candidate {
            if candidate.base().sequence() != 0 || candidate.generation != 0 {
                return Err(incompatible(
                    "prefilled candidate must originate at genesis",
                ));
            }
            // Bound traversal and object encodings before computing the root.
            let visits = prepare::preflight(
                &candidate.state,
                genesis.max_object_bytes as usize,
                options.prepare_visits,
            )?;
            if candidate.state_header() != genesis.initial_header() {
                return Err(incompatible(
                    "prefilled candidate/initial state association",
                ));
            }
            visits
        } else {
            0
        };
        let manifest = EngineManifest::genesis(&genesis, genesis.initial_header());
        let first = store.next_locator()?;
        let roots_only = genesis_batch(
            &manifest,
            RootLocators::default(),
            first,
            &genesis,
            simulator.as_ref(),
            packet.as_ref(),
        )?;
        if roots_only.logical_bytes() > options.prepare_bytes as u64 {
            return Err(DurableError::ResourceLimit(
                "genesis preparation bytes".into(),
            ));
        }
        let (objects, roots, preparation) = if let Some(candidate) = &candidate {
            let staging = prepare::Staging::collect(
                &candidate.state,
                &options,
                roots_only.logical_bytes() as usize,
                visits,
                first,
            )?;
            // A genesis has no earlier objects to inherit. Verify every root
            // and nested map using only this bounded batch before publishing.
            verify_genesis_objects(
                candidate,
                &genesis,
                &options,
                &staging.objects,
                staging.roots,
            )?;
            (staging.objects, staging.roots, staging.stats)
        } else {
            (
                Vec::new(),
                RootLocators::default(),
                PreparationStats::default(),
            )
        };
        let mut batch = genesis_batch(
            &manifest,
            roots,
            first,
            &genesis,
            simulator.as_ref(),
            packet.as_ref(),
        )?;
        batch.objects = objects;
        if options.retention.window().is_some() {
            batch.put_record(
                Table::Meta,
                collect::COLLECTS_FROM_KEY,
                0u64.to_be_bytes().to_vec(),
            );
        }
        let mut engine = Self::from_manifest(store, genesis, options, manifest, roots, simulator)?;
        engine.last_preparation = preparation;
        engine.collects_from = engine.collects.then_some(0);
        InitializationPending::first_commit(engine, batch)
    }

    /// Reads a bounded set of metadata/manifests/index entries and zero trie
    /// objects. The adapter must have completed its startup recovery first.
    pub fn open(
        store: Arc<dyn VersionedStore>,
        genesis: EngineGenesis,
        options: Options,
    ) -> Result<Self, DurableError> {
        genesis.validate()?;
        options.validate()?;
        let manifest = read_open(store.as_ref(), &genesis, None)?;
        let roots = read_roots(store.as_ref(), manifest.sequence)?;
        Self::from_manifest(store, genesis, options, manifest, roots, None)
    }

    fn from_manifest(
        store: Arc<dyn VersionedStore>,
        genesis: EngineGenesis,
        options: Options,
        manifest: EngineManifest,
        roots: RootLocators,
        simulator: Option<simulator::SimulatorIdentity>,
    ) -> Result<Self, DurableError> {
        let durable = read_floor(store.as_ref(), manifest.sequence)?;
        if durable > 0 && options.retention == Retention::Archive {
            return Err(incompatible(format!(
                "state history below snapshot {durable} is declared pruned; \
                 archive retention cannot be restored, configure a window"
            )));
        }
        let records = records::read_record_floor(store.as_ref(), manifest.sequence)?;
        let collects_from = collect::collects_from(store.as_ref())?;
        if collects_from.is_some() && options.retention == Retention::Archive {
            return Err(incompatible(
                "the store deletes state history (collection); \
                 archive retention cannot be restored, configure a window",
            ));
        }
        let collects = options.retention.window().is_some();
        let retention = RetentionState::new(
            durable,
            durable.max(options.retention.floor_at(manifest.sequence)),
        );
        let instance = crate::engine::NEXT_INSTANCE.fetch_add(1, Ordering::Relaxed);
        let context = Arc::new(Context::new(
            store,
            genesis.max_object_bytes as usize,
            &options,
        ));
        let head = Snapshot::from_header(
            SnapshotId::from_sequence(manifest.sequence),
            manifest.parent.map(|p| SnapshotId::from_sequence(p.0)),
            instance,
            genesis.limits,
            &manifest.state,
            roots,
            Nodes::durable(context.clone()),
            Some(retention.pin(manifest.sequence)),
        )?;
        Ok(Self {
            context,
            genesis,
            options,
            instance,
            head,
            manifest,
            roots,
            pending: None,
            state: WriterState::Ready,
            last_preparation: PreparationStats::default(),
            simulator,
            retention,
            collects,
            collects_from,
            release: ReleaseWalks::default(),
            records,
            manifests: Mutex::default(),
        })
    }

    pub fn head(&self) -> SnapshotId {
        self.head.id()
    }
    pub fn head_snapshot(&self) -> Snapshot {
        self.head.clone()
    }
    pub fn head_info(&self) -> CommitInfo {
        info_of(&self.manifest)
    }
    /// Where the head's roots are stored.
    pub fn head_roots(&self) -> RootLocators {
        self.roots
    }
    pub fn writer_state(&self) -> WriterState {
        self.state
    }
    pub fn genesis(&self) -> &EngineGenesis {
        &self.genesis
    }
    pub fn snapshot_count(&self) -> Result<u64, DurableError> {
        self.manifest
            .sequence
            .checked_add(1)
            .ok_or(DurableError::SequenceExhausted)
    }

    /// The lowest snapshot this engine serves. Every earlier one is refused
    /// with [`EngineError::HistoryPruned`]. Zero under archive retention.
    pub fn state_floor(&self) -> SnapshotId {
        SnapshotId::from_sequence(self.retention.floor())
    }

    /// The retention policy, floors and pins.
    pub fn retention_status(&self) -> RetentionStatus {
        RetentionStatus {
            retention: self.options.retention,
            floor: self.retention.floor(),
            durable_floor: self.retention.durable(),
            lowest_pinned: self.retention.lowest_pinned(),
            pinned_handles: self.retention.pinned_handles(),
        }
    }

    /// Fails with [`EngineError::HistoryPruned`] if `id` is below the floor,
    /// or [`EngineError::UnknownSnapshot`] if it is above the head. Reads
    /// nothing from storage.
    pub fn check_retained(&self, id: SnapshotId) -> Result<(), DurableError> {
        if id > self.head() {
            return Err(EngineError::UnknownSnapshot(id).into());
        }
        let floor = self.state_floor();
        if id < floor {
            return Err(EngineError::HistoryPruned {
                requested: id,
                floor,
            }
            .into());
        }
        Ok(())
    }

    /// Opens a retained snapshot. The pin on `id` is registered first and
    /// the floor is checked after it, before any manifest, object or cache
    /// access (a refusal releases the pin). This order matters for physical
    /// deletion, which is bounded by `min(durable floor, lowest pin)`: a
    /// floor that rises after the check can no longer pass an accepted
    /// reader unnoticed. The handle keeps the pin until its last clone is
    /// dropped and keeps reading even if the floor passes it meanwhile.
    ///
    /// The manifest of `id` comes from memory when it can: the head's is the
    /// engine's own, and a height below it is answered by the manifest
    /// cache ([`MANIFEST_CACHE`] heights) once read and validated, or once
    /// the head moved past it. Otherwise it is read and validated from the
    /// store (three record reads) and cached. A store that is unavailable
    /// or failed is refused first, as before.
    pub fn snapshot(&self, id: SnapshotId) -> Result<Snapshot, DurableError> {
        self.snapshot_hooked(id, &mut || {})
    }

    /// [`Self::snapshot`] with a hook run between pinning and the floor
    /// check (tests assert the ordering through it).
    fn snapshot_hooked(
        &self,
        id: SnapshotId,
        pinned: &mut dyn FnMut(),
    ) -> Result<Snapshot, DurableError> {
        let generation = self.context.generation()?;
        if id > self.head() {
            return Err(EngineError::UnknownSnapshot(id).into());
        }
        let pin = self.retention.pin(id.sequence());
        pinned();
        // On refusal the pin is dropped with the error return.
        self.check_retained(id)?;
        if id == self.head() {
            return self.open_at(id, &self.manifest, self.roots, pin);
        }
        let cached = self.manifest_cache().get(id.sequence(), generation);
        let manifest = match cached {
            Some(manifest) => manifest,
            None => {
                let store = self.context.store.as_ref();
                let manifest = read_manifest(store, &self.genesis, id.sequence())?;
                let roots = read_roots(store, id.sequence())?;
                let manifest = Arc::new((manifest, roots));
                self.cache_manifest(generation, manifest.clone());
                manifest
            }
        };
        self.open_at(id, &manifest.0, manifest.1, pin)
    }

    /// Snapshot `id` from its validated `manifest` and its root locators,
    /// holding `pin`.
    fn open_at(
        &self,
        id: SnapshotId,
        manifest: &EngineManifest,
        roots: RootLocators,
        pin: retention::Pin,
    ) -> Result<Snapshot, DurableError> {
        Snapshot::from_header(
            id,
            manifest.parent.map(|p| SnapshotId::from_sequence(p.0)),
            self.instance,
            self.genesis.limits,
            &manifest.state,
            roots,
            Nodes::durable(self.context.clone()),
            Some(pin),
        )
        .map_err(Into::into)
    }

    fn manifest_cache(&self) -> std::sync::MutexGuard<'_, ManifestCache> {
        self.manifests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Caches the validated `manifest` of a retained height below the head
    /// with its root locators, read or held under context `generation`.
    fn cache_manifest(&self, generation: u64, manifest: Arc<(EngineManifest, RootLocators)>) {
        let floor = self.retention.floor();
        self.manifest_cache().insert(generation, manifest, floor);
    }

    pub fn begin(
        &self,
        expected: SnapshotId,
        budget: Option<Cost>,
    ) -> Result<Branch, DurableError> {
        if self.state != WriterState::Ready {
            return Err(DurableError::WriterUnavailable);
        }
        let generation = self.context.generation()?;
        if expected != self.head() {
            return Err(EngineError::StaleHead {
                expected,
                head: self.head(),
            }
            .into());
        }
        Ok(self.head.branch(generation, budget))
    }

    pub fn prepare(&mut self, candidate: SealedCandidate) -> Result<CommitInfo, PrepareFailure> {
        self.prepare_packet(candidate, None)
    }

    fn prepare_packet(
        &mut self,
        candidate: SealedCandidate,
        packet: Option<simulator::SimulatorPacket>,
    ) -> Result<CommitInfo, PrepareFailure> {
        match self.prepare_inner(&candidate, packet.as_ref()) {
            Ok(prepared) => {
                let info = prepared.info;
                self.pending = Some(prepared);
                self.state = WriterState::Prepared;
                Ok(info)
            }
            Err(error) => Err(PrepareFailure {
                error,
                candidate: Box::new(candidate),
            }),
        }
    }

    fn prepare_inner(
        &mut self,
        candidate: &SealedCandidate,
        packet: Option<&simulator::SimulatorPacket>,
    ) -> Result<Prepared, DurableError> {
        if self.simulator.is_some() != packet.is_some() {
            return Err(incompatible(
                "publication API does not match durable profile",
            ));
        }
        if let Some(packet) = packet {
            packet.validate()?;
            packet.check_fits(&self.options)?;
        }
        if self.pending.is_some() {
            return Err(DurableError::AlreadyPrepared);
        }
        if self.state != WriterState::Ready {
            return Err(DurableError::WriterUnavailable);
        }
        let generation = self.context.generation()?;
        if candidate.instance != self.instance {
            return Err(EngineError::ForeignCandidate.into());
        }
        if candidate.generation != generation {
            return Err(DurableError::StaleGeneration);
        }
        if candidate.base() != self.head() {
            return Err(EngineError::StaleHead {
                expected: candidate.base(),
                head: self.head(),
            }
            .into());
        }
        let sequence = self
            .manifest
            .sequence
            .checked_add(1)
            .ok_or(DurableError::SequenceExhausted)?;
        // No state_header/root/leaf encoding until every reachable new node
        // and nested map has passed the shared bounded preflight.
        let visits = prepare::preflight(
            &candidate.state,
            self.genesis.max_object_bytes as usize,
            self.options.prepare_visits,
        )?;
        let header = candidate.state_header();
        let manifest = EngineManifest {
            genesis: self.genesis.id(),
            sequence,
            parent: Some((self.manifest.sequence, self.manifest.id())),
            state_root: header.root(),
            state: header,
        };
        let store = self.context.store.as_ref();
        let first = store.next_locator()?;
        // The root locators are known once staging ran; the record has the
        // same size either way.
        let mut batch = manifest_batch(
            Some(head_of(&self.manifest)),
            &manifest,
            RootLocators::default(),
            first,
        );
        let floor = self
            .retention
            .floor()
            .max(self.options.retention.floor_at(sequence));
        if floor > 0 {
            batch.put_record(
                Table::Meta,
                retention::floor_key(sequence).into_bytes(),
                floor.to_be_bytes().to_vec(),
            );
        }
        if let Some(packet) = packet {
            packet.append(&mut batch, &manifest)?;
        }
        let records = self.expire_records(&mut batch, sequence, floor, packet)?;
        let staging = prepare::Staging::collect(
            &candidate.state,
            &self.options,
            batch.logical_bytes() as usize,
            visits,
            first,
        )?;
        let roots = staging.roots;
        let key = roots_key(sequence).into_bytes();
        for (table, record, value) in &mut batch.records {
            if *table == Table::Meta && *record == key {
                *value = roots.encode().to_vec();
            }
        }
        if self.collects {
            let started = std::time::Instant::now();
            let released = release::release(
                self.head.working(),
                &candidate.state,
                self.head.nodes(),
                &staging.kept,
                store,
                self.options.gc_release_budget,
            )?;
            self.release.last_replaced = released.replaced;
            self.release.last_released = released.released;
            self.release.walks += 1;
            self.release.seconds += started.elapsed().as_secs_f64();
            batch.collect = Some(released.collect);
            if self.collects_from.is_none() {
                batch.put_record(
                    Table::Meta,
                    collect::COLLECTS_FROM_KEY,
                    sequence.to_be_bytes().to_vec(),
                );
            }
        }
        batch.objects = staging.objects;
        let info = info_of(&manifest);
        let snapshot = Snapshot::from_header(
            info.snapshot,
            Some(self.head()),
            self.instance,
            self.genesis.limits,
            &manifest.state,
            roots,
            Nodes::durable(self.context.clone()),
            Some(self.retention.pin(sequence)),
        )?;
        self.last_preparation = staging.stats;
        Ok(Prepared {
            batch,
            manifest,
            roots,
            snapshot,
            info,
            generation,
            floor,
            records,
        })
    }

    /// Commit the sole prepared batch. On failure it stays owned here for
    /// retry/recovery; operations are never executed again.
    pub fn commit(&mut self) -> Result<Publication, DurableError> {
        if self.state != WriterState::Prepared {
            return Err(DurableError::WriterUnavailable);
        }
        let generation = self.context.generation()?;
        // The horizon of this attempt: pins taken since the preparation
        // count.
        let horizon = if self.options.gc_count_only {
            0
        } else {
            self.gc_horizon()
        };
        let delete_budget = self.options.gc_delete_budget;
        let pending = self.pending.as_mut().ok_or(DurableError::NoPrepared)?;
        if pending.generation != generation {
            return Err(DurableError::StaleGeneration);
        }
        if let Some(collect) = pending.batch.collect.as_mut() {
            collect.horizon = horizon;
            collect.delete_budget = delete_budget;
        }
        let outcome = self.context.store.commit(&pending.batch);
        match outcome {
            CommitOutcome::Committed => {
                let p = self.pending.take().expect("prepared checked");
                if p.batch.collect.is_some() && self.collects_from.is_none() {
                    self.collects_from = Some(p.manifest.sequence);
                }
                self.head = p.snapshot;
                let parent = std::mem::replace(&mut self.manifest, p.manifest);
                let parent_roots = std::mem::replace(&mut self.roots, p.roots);
                self.retention.committed(p.floor);
                self.records = p.records;
                self.state = WriterState::Ready;
                // The old head's manifest is the stored one of its height.
                self.cache_manifest(generation, Arc::new((parent, parent_roots)));
                if self.options.verify_collection && p.batch.collect.is_some() {
                    collect::verify(self.context.store.clone()).map_err(|detail| {
                        corrupt(format!(
                            "collection check after {}: {detail}",
                            p.info.snapshot.sequence()
                        ))
                    })?;
                }
                Ok(Publication::Committed(p.info))
            }
            CommitOutcome::NotCommitted(e) => {
                if matches!(self.context.store.health(), Health::Failed(_))
                    || e.kind == StorageErrorKind::HeadMismatch
                {
                    self.state = WriterState::Unavailable;
                }
                Ok(Publication::NotCommitted(e))
            }
            CommitOutcome::Indeterminate(e) => {
                self.state = WriterState::Uncertain;
                Ok(Publication::Indeterminate(e))
            }
        }
    }

    /// Discard a prepared definite failure; uncertain writes cannot be forgotten.
    pub fn discard_prepared(&mut self) -> Result<(), DurableError> {
        if self.state != WriterState::Prepared {
            return Err(DurableError::WriterUnavailable);
        }
        self.pending = None;
        self.state = WriterState::Ready;
        Ok(())
    }

    /// Drops every cached manifest. A recovery advances the context
    /// generation, which already keeps them from answering; this frees them.
    fn forget_manifests(&mut self) {
        self.manifests
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .entries
            .clear();
    }

    pub fn recover_pending(&mut self) -> Result<Recovery, DurableError> {
        self.forget_manifests();
        let pending = self.pending.as_ref().ok_or(DurableError::NoPrepared)?;
        self.state = WriterState::Unavailable;
        let actual = self.context.recover(|| {
            let manifest = read_open(
                self.context.store.as_ref(),
                &self.genesis,
                self.simulator.as_ref(),
            )?;
            let actual = head_of(&manifest);
            if actual == pending.batch.new_head {
                records_present(
                    self.context.store.as_ref(),
                    &pending.batch,
                    "pending record mismatch",
                )?;
                Ok(true)
            } else if Some(actual) == pending.batch.expected_head && manifest == self.manifest {
                records_absent(
                    self.context.store.as_ref(),
                    &pending.batch,
                    "pending record exists under unchanged parent",
                )?;
                if head_of(&pending.manifest) != pending.batch.new_head {
                    return Err(corrupt("prepared identity mismatch"));
                }
                Ok(false)
            } else {
                Err(corrupt("unexpected head during pending recovery"))
            }
        })?;
        if actual {
            self.state = WriterState::Uncertain;
            Ok(Recovery::ObservedCommittedDurabilityUnknown(pending.info))
        } else {
            self.pending.as_mut().expect("pending retained").generation =
                self.context.generation()?;
            self.state = WriterState::Prepared;
            Ok(Recovery::RetryPrepared)
        }
    }

    pub fn recover(&mut self) -> Result<Recovery, DurableError> {
        if self.pending.is_some() {
            return Err(DurableError::AlreadyPrepared);
        }
        self.forget_manifests();
        self.state = WriterState::Unavailable;
        self.context.recover(|| {
            if read_open(
                self.context.store.as_ref(),
                &self.genesis,
                self.simulator.as_ref(),
            )? != self.manifest
            {
                return Err(corrupt("unexpected head during reader recovery"));
            }
            Ok(())
        })?;
        self.state = WriterState::Ready;
        Ok(Recovery::Ready)
    }

    /// The decoded-node cache counters alone: atomics and one short lock
    /// per shard, no store call.
    pub fn cache_stats(&self) -> CacheStats {
        self.context.stats()
    }

    pub fn stats(&self) -> DurableStats {
        DurableStats {
            cache: self.context.stats(),
            last_preparation: self.last_preparation.clone(),
            published_sequence: self.manifest.sequence,
            resident_manifests: 1 + usize::from(self.pending.is_some()),
            pending_payload_bytes: self.pending.as_ref().map_or(0, |p| p.batch.logical_bytes()),
            retention: self.retention_status(),
            collector: self.context.store.collector().ok(),
            collects: self.collects,
            collects_from: self.collects_from,
            collect_report: self.context.store.collect_report(),
            release: self.release,
            records: self.records,
        }
    }
}

/// Initialization can fail or be uncertain just like any later publication.
#[derive(Debug)]
pub enum Initialization {
    Committed(DurableEngine),
    NotCommitted {
        error: StorageError,
        pending: InitializationPending,
    },
    Indeterminate {
        error: StorageError,
        pending: InitializationPending,
    },
}

/// Owns one bounded genesis preparation. No public engine/head is exposed.
pub struct InitializationPending {
    engine: DurableEngine,
    batch: CommitBatch,
    retry_allowed: bool,
}
impl fmt::Debug for InitializationPending {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InitializationPending")
            .field("retry_allowed", &self.retry_allowed)
            .finish_non_exhaustive()
    }
}
impl InitializationPending {
    fn first_commit(
        engine: DurableEngine,
        batch: CommitBatch,
    ) -> Result<Initialization, DurableError> {
        Self {
            engine,
            batch,
            retry_allowed: true,
        }
        .commit()
    }

    pub fn commit(self) -> Result<Initialization, DurableError> {
        if !self.retry_allowed {
            return Err(DurableError::WriterUnavailable);
        }
        match self.engine.context.store.commit(&self.batch) {
            CommitOutcome::Committed => Ok(Initialization::Committed(self.engine)),
            CommitOutcome::NotCommitted(error) => Ok(Initialization::NotCommitted {
                error,
                pending: self,
            }),
            CommitOutcome::Indeterminate(error) => Ok(Initialization::Indeterminate {
                error,
                pending: Self {
                    retry_allowed: false,
                    ..self
                },
            }),
        }
    }

    /// True authorizes retry of the exact absent genesis. False means exact
    /// application was observed but durability is still unknown; no engine is
    /// returned. A fresh open requires an operational medium/recovery decision.
    pub fn recover(&mut self) -> Result<bool, DurableError> {
        self.retry_allowed = false;
        let absent = self
            .engine
            .context
            .recover(|| match self.engine.context.store.head()? {
                None => {
                    records_absent(
                        self.engine.context.store.as_ref(),
                        &self.batch,
                        "partial initialization metadata",
                    )?;
                    Ok(true)
                }
                Some(head) if head == self.batch.new_head => {
                    if read_open(
                        self.engine.context.store.as_ref(),
                        &self.engine.genesis,
                        self.engine.simulator.as_ref(),
                    )? != self.engine.manifest
                    {
                        return Err(corrupt("initialization identity mismatch"));
                    }
                    records_present(
                        self.engine.context.store.as_ref(),
                        &self.batch,
                        "initialization host packet mismatch",
                    )?;
                    for (space, locator, bytes) in &self.batch.objects {
                        if self.engine.context.store.load_object_bounded(
                            *space,
                            *locator,
                            bytes.len(),
                        )? != *bytes
                        {
                            return Err(corrupt("initialization object mismatch"));
                        }
                    }
                    Ok(false)
                }
                Some(_) => Err(corrupt("unexpected initialization head")),
            })?;
        self.retry_allowed = absent;
        Ok(absent)
    }
}

#[cfg(test)]
mod ownership_tests {
    use super::*;
    use crate::{
        Budget, NamespaceId, NamespaceName, OwnerId, PriceSchedule, WriteOp, layout::RawKey,
    };
    use arkiv_db_memory::MemoryVersionedStore;
    use arkiv_db_trie::{MemoryOnly, Probe};

    #[test]
    fn prepared_and_committed_facade_release_dirty_values_after_callers_drop_clones() {
        let store = Arc::new(MemoryVersionedStore::new());
        let Initialization::Committed(mut engine) = DurableEngine::initialize(
            store,
            EngineGenesis::new([1; 32], PriceSchedule::FIXTURE),
            Options::default(),
        )
        .unwrap() else {
            panic!("memory initialization commits")
        };
        let owner = OwnerId::new([1; 20]);
        let namespace = NamespaceId::from_ordinal(1).unwrap();
        let mut branch = engine.begin(engine.head(), None).unwrap();
        branch
            .execute(
                owner,
                WriteOp::CreateNamespace {
                    name: NamespaceName::new("drop").unwrap(),
                },
                Budget::unlimited(),
            )
            .unwrap();
        branch
            .execute(
                owner,
                WriteOp::Put {
                    namespace,
                    key: b"key".to_vec(),
                    value: vec![5; 4096],
                },
                Budget::unlimited(),
            )
            .unwrap();
        let candidate = branch.seal();
        let leaf = candidate
            .state
            .catalog
            .get(&namespace, &MemoryOnly, &mut Probe::new())
            .unwrap()
            .unwrap();
        let value = leaf
            .records
            .get(
                &RawKey(Arc::from(&b"key"[..])),
                &MemoryOnly,
                &mut Probe::new(),
            )
            .unwrap()
            .unwrap();
        let weak = Arc::downgrade(&value.0);
        drop(value);
        drop(leaf);
        let caller_clone = candidate.clone();
        engine.prepare(candidate).unwrap();
        assert!(
            weak.upgrade().is_some(),
            "the explicitly retained caller clone owns dirty data"
        );
        drop(caller_clone);
        assert!(
            weak.upgrade().is_none(),
            "preparation retains bytes and stored roots, not dirty nodes"
        );
        engine.commit().unwrap();
        assert!(weak.upgrade().is_none());
        let handles: Vec<_> = (0..128).map(|_| engine.head_snapshot()).collect();
        for handle in &handles {
            assert_eq!(
                handle
                    .try_get(namespace, b"key", Budget::unlimited())
                    .unwrap()
                    .unwrap()
                    .value,
                Some(vec![5; 4096])
            );
            assert!(handle.staged_objects().is_empty());
        }
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn snapshot_pins_before_checking_the_floor_and_releases_on_refusal() {
        let store = Arc::new(MemoryVersionedStore::new());
        let options = Options {
            retention: Retention::Window(1),
            ..Options::default()
        };
        let Initialization::Committed(mut engine) = DurableEngine::initialize(
            store,
            EngineGenesis::new([2; 32], PriceSchedule::FIXTURE),
            options,
        )
        .unwrap() else {
            panic!("memory initialization commits")
        };
        for _ in 0..3 {
            let branch = engine.begin(engine.head(), None).unwrap();
            engine.prepare(branch.seal()).unwrap();
            let publication = engine.commit().unwrap();
            assert!(
                matches!(publication, Publication::Committed(_)),
                "{publication:?}"
            );
        }
        assert_eq!(engine.state_floor(), SnapshotId::from_sequence(2));
        for (sequence, accepted) in [(2, true), (1, false)] {
            let mut seen = None;
            let result = engine.snapshot_hooked(SnapshotId::from_sequence(sequence), &mut || {
                seen = engine.retention.lowest_pinned();
            });
            // The pin was visible before the floor was read.
            assert_eq!(seen, Some(sequence));
            assert_eq!(result.is_ok(), accepted);
            drop(result);
            assert_eq!(engine.retention_status().lowest_pinned, Some(3));
        }
    }
}
