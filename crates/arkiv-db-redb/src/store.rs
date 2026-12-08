//! [`RedbStore`]: the versioned storage contract over one redb file.

use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions, TryLockError},
    io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError, RwLock, Weak,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use arkiv_db_storage::{
    collect::{
        self, COLLECTOR_KEY, CollectReport, CollectTables, CollectorState, NEXT_LOCATOR_KEY,
    },
    session, trace,
    versioned::{
        BackendStats, CommitBatch, CommitOutcome, DatabaseId, FIRST_LOCATOR, Head, Health, Locator,
        ObjectReader, RESERVED_META_PREFIX, Relabel, SpaceId, StatsRecorder, StorageError,
        StorageErrorKind, StoreDump, StoreStats, Table, VersionedStore, Written, copy_bounded,
        head_mismatch, locator_mismatch, object_conflict, record_conflict, relabel_mismatch,
        validate_objects,
    },
};
use redb::{
    Builder, Database, Durability, ReadOnlyTable, ReadTransaction, ReadableDatabase, ReadableTable,
    ReadableTableMetadata, StorageBackend, TableDefinition, WriteTransaction,
    backends::FileBackend,
};

use crate::{
    counting::{CountingBackend, IoProbe},
    error::{Fault, latches},
    metrics::{OperationTiming, OperationTimingSnapshot},
};

/// The version of this store's table layout, kept under `store/format`:
/// objects keyed by locator, dead lists and a release list (format 3).
/// Files of earlier formats are refused ([`check_meta`]).
pub const STORE_FORMAT_VERSION: u32 = 3;

/// The marker the measurement prototype of write order (2026-12-08, never
/// released) left in its files; refused like the earlier formats.
const PROTOTYPE_MARK_KEY: &str = "store/write_order";

/// redb page-cache size used unless configured otherwise: 8 MiB.
///
/// Small on purpose: correctness must not depend on the cache, and the
/// experiment measures behaviour with little of the file cached. redb's own
/// default is 1 GiB.
pub const DEFAULT_CACHE_SIZE: usize = 8 << 20;

pub(crate) const FORMAT_KEY: &str = "store/format";
const DATABASE_ID_KEY: &str = "store/database_id";
const HEAD_KEY: &str = "store/head";
/// Present once the store has made a commit that was not durable by itself
/// ([`RedbConfig::durable_every`]); see [`RedbStore::shared_durability`].
const SHARED_DURABILITY_KEY: &str = "store/shared_durability";

pub(crate) const META: TableDefinition<&str, &[u8]> = TableDefinition::new("meta");
const BLOCKS: TableDefinition<u64, &[u8]> = TableDefinition::new("blocks");
const MANIFESTS: TableDefinition<u64, &[u8]> = TableDefinition::new("manifests");
const INCLUSIONS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("inclusions");
const BLOCK_INDEX: TableDefinition<&[u8; 32], u64> = TableDefinition::new("block_index");
/// Dead lists by the height of the commit that made them
/// ([`collect::encode_dead_list`]).
const DEAD: TableDefinition<u64, &[u8]> = TableDefinition::new("dead");
/// The release list: dropped subtrees later commits walk, by sequence.
const RELEASE: TableDefinition<u64, &[u8]> = TableDefinition::new("release");

/// The redb table holding the objects of `space`: `objects_catalog`,
/// `objects_host`, or `objects_ns_` followed by the namespace id as 16
/// lowercase hex digits. Formatted on the stack: object reads name a table
/// each time they open one.
pub(crate) fn object_table_name(space: SpaceId) -> TableName {
    const PREFIX: &[u8] = b"objects_ns_";
    let mut name = TableName {
        bytes: [0; TableName::MAX],
        len: 0,
    };
    let mut push = |part: &[u8]| {
        let start = usize::from(name.len);
        name.bytes[start..start + part.len()].copy_from_slice(part);
        name.len += part.len() as u8;
    };
    match space {
        SpaceId::Catalog => push(b"objects_catalog"),
        SpaceId::Host => push(b"objects_host"),
        SpaceId::Namespace(id) => {
            push(PREFIX);
            let mut digits = [0u8; 16];
            for (i, digit) in digits.iter_mut().enumerate() {
                let nibble = (id >> (60 - 4 * i)) & 0xf;
                *digit = b"0123456789abcdef"[nibble as usize];
            }
            push(&digits);
        }
    }
    name
}

/// An object table's name ([`object_table_name`]): ASCII, at most
/// [`TableName::MAX`] bytes.
pub(crate) struct TableName {
    bytes: [u8; TableName::MAX],
    len: u8,
}

impl TableName {
    /// `objects_ns_` and 16 hex digits.
    const MAX: usize = 27;
}

impl std::ops::Deref for TableName {
    type Target = str;

    fn deref(&self) -> &str {
        // Always ASCII; the empty fallback is unreachable.
        std::str::from_utf8(&self.bytes[..usize::from(self.len)]).unwrap_or_default()
    }
}

impl std::fmt::Display for TableName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self)
    }
}

pub(crate) fn object_table(name: &str) -> TableDefinition<'_, u64, &'static [u8]> {
    TableDefinition::new(name)
}

/// An object table opened for reading.
type ObjectTable = ReadOnlyTable<u64, &'static [u8]>;

/// Numbers stores apart in a thread's read session.
static INSTANCES: AtomicU64 = AtomicU64::new(0);

/// One store's read transaction for the object reads of one thread's read
/// session ([`RedbStore::session_object`]); `None` until the first read and
/// after a failure or a `recover`. The store keeps a weak handle to it, so
/// that `recover`, `close` and dropping the store end it first.
type SessionSlot = Arc<Mutex<Option<SessionTxn>>>;

/// What a read session keeps for one store (`arkiv_db_storage::session`).
struct SessionReads {
    store: u64,
    slot: SessionSlot,
}

impl Drop for SessionReads {
    /// Ends the transaction under the slot's lock: `recover`, `close` and
    /// dropping the store either find it gone or wait until it is.
    fn drop(&mut self) {
        lock(&self.slot).take();
    }
}

/// A read session's transaction and the object tables opened in it.
struct SessionTxn {
    /// The handle it was begun on ([`Slot::epoch`]).
    epoch: u64,
    /// [`RedbStore::removals`] read before it began.
    removals: u64,
    txn: ReadTransaction,
    /// By space; `None` where the transaction has no such table.
    tables: Vec<(SpaceId, Option<ObjectTable>)>,
}

impl SessionTxn {
    /// The object table of `space` in this transaction, opened on first use.
    fn table(&mut self, space: SpaceId) -> Result<Option<&ObjectTable>, Fault> {
        let index = match self.tables.iter().position(|(opened, _)| *opened == space) {
            Some(index) => index,
            None => {
                let table = open_object_table(&self.txn, space)?;
                self.tables.push((space, table));
                self.tables.len() - 1
            }
        };
        Ok(self.tables[index].1.as_ref())
    }
}

/// The object table of `space` in `txn`. A namespace's table is created by
/// its first object, so its absence is `None`; the catalog and host tables
/// exist from initialization, so their absence is damage (`Corrupt`, from
/// the conversion).
fn open_object_table(txn: &ReadTransaction, space: SpaceId) -> Result<Option<ObjectTable>, Fault> {
    let name = object_table_name(space);
    match txn.open_table(object_table(&name)) {
        Ok(table) => Ok(Some(table)),
        Err(redb::TableError::TableDoesNotExist(_)) if matches!(space, SpaceId::Namespace(_)) => {
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}

/// The object at `locator` in `space`, read the way a read outside a
/// session does: in a transaction of its own.
fn fresh_object(
    db: &Database,
    space: SpaceId,
    locator: Locator,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>, Fault> {
    trace::object_transaction();
    let txn = db.begin_read()?;
    object_in(&txn, space, locator, max_bytes)
}

/// The object at `locator` in `space` as `txn` holds it.
fn object_in(
    txn: &ReadTransaction,
    space: SpaceId,
    locator: Locator,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>, Fault> {
    let Some(table) = open_object_table(txn, space)? else {
        return Ok(None);
    };
    Ok(table
        .get(locator)?
        .map(|value| copy_bounded(value.value(), max_bytes))
        .transpose()?)
}

/// Settings of a [`RedbStore`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RedbConfig {
    /// redb page-cache size in bytes ([`DEFAULT_CACHE_SIZE`] by default).
    pub cache_size: usize,
    /// Whether commits save redb's allocator state (quick repair, with
    /// two-phase commit). On by default and required for the store's
    /// recovery claims; turning it off exists only to measure the
    /// difference.
    pub quick_repair: bool,
    /// Whether commits without quick repair still flush twice (redb's
    /// two-phase commit), so that the committed root never depends on page
    /// checksums. Quick repair always commits in two phases; this setting
    /// only matters when it is off. On by default.
    pub two_phase_commit: bool,
    /// How many `commit` calls share one durable commit. With 1 (the
    /// default) every commit is durable before it returns. With `n > 1`
    /// only every `n`-th commit, [`RedbStore::checkpoint`] and
    /// [`RedbStore::close`] are durable; the commits between them are
    /// visible to readers at once but are lost together by a crash, which
    /// leaves the store at its last durable commit. The caller must then
    /// be able to redo the lost commits from elsewhere.
    pub durable_every: u32,
}

impl Default for RedbConfig {
    fn default() -> Self {
        Self {
            cache_size: DEFAULT_CACHE_SIZE,
            quick_repair: true,
            two_phase_commit: true,
            durable_every: 1,
        }
    }
}

impl RedbConfig {
    /// The default configuration with another cache size.
    pub fn with_cache_size(cache_size: usize) -> Self {
        Self {
            cache_size,
            ..Self::default()
        }
    }
}

/// What the last open (at creation or by `recover`) did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OpenReport {
    /// redb ran its full repair (walking the whole file) instead of loading a
    /// saved allocator state.
    pub full_repair: bool,
    /// The store initialized an empty file.
    pub initialized: bool,
    /// Wall-clock time of the open, repair and metadata check included.
    pub duration: Duration,
    /// Backend I/O during the open.
    pub backend: BackendStats,
    /// Store-level reads the open performed (metadata entries).
    pub meta_reads: u32,
}

/// Physical shape of the file, for isolation measurements.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LayoutStats {
    /// Height of redb's table directory: the B-tree from table names to
    /// table roots, which every table open descends.
    pub directory_height: u32,
    /// Number of tables in the file.
    pub tables: u64,
    /// Pages allocated in the file.
    pub allocated_pages: u64,
    /// Bytes per page.
    pub page_size: usize,
    /// Per requested space: its table's shape (absent if it has no table).
    pub spaces: BTreeMap<SpaceId, TableLayout>,
}

/// Physical shape of one object table.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TableLayout {
    /// Pages from the table root to its deepest leaf.
    pub height: u32,
    /// Leaf pages.
    pub leaf_pages: u64,
    /// Branch pages.
    pub branch_pages: u64,
    /// Key and value bytes stored.
    pub stored_bytes: u64,
    /// Entries.
    pub entries: u64,
}

/// Aggregate statistics of user tables in a single committed snapshot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DataStats {
    /// Number of user tables.
    pub tables: u64,
    /// Number of key/value entries.
    pub entries: u64,
    /// Encoded key and value bytes, including application indexes and history.
    pub stored_bytes: u64,
    /// Table B-tree indexing and metadata bytes.
    pub metadata_bytes: u64,
    /// Unused bytes within table pages (not free database pages).
    pub fragmented_bytes: u64,
    /// Table leaf pages.
    pub leaf_pages: u64,
    /// Table branch pages.
    pub branch_pages: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OpenMode {
    /// Initialize an empty file; open an existing store.
    Create,
    /// Open an existing store only.
    Existing,
}

/// What checking or creating the store metadata of an opened database found.
struct Prepared {
    id: DatabaseId,
    /// Metadata entries read.
    meta_reads: u32,
    initialized: bool,
}

/// Checks or creates the store metadata of an opened database ([`prepare`]).
type Prepare<'a> = &'a dyn Fn(&Database) -> Result<Prepared, Fault>;

/// Opens the database and prepares its metadata, in the order crash safety
/// requires (see [`create_file`]).
type Opener = Box<
    dyn Fn(OpenMode, &Builder, &Arc<IoProbe>, Prepare<'_>) -> Result<(Database, Prepared), Fault>
        + Send
        + Sync,
>;

struct Slot {
    db: Option<Database>,
    /// Counts the handles `recover` opened; a read session's transaction
    /// belongs to the handle of its epoch.
    epoch: u64,
}

/// The versioned storage contract over one redb file (see the crate
/// documentation for the layout and the mechanism behind each guarantee).
pub struct RedbStore {
    opener: Opener,
    config: RedbConfig,
    database_id: DatabaseId,
    slot: RwLock<Slot>,
    failure: Mutex<Option<StorageError>>,
    /// Whether `failure` holds an error: lets the healthy path of
    /// [`VersionedStore::health`] and every read skip the mutex. Set after
    /// the error is stored and cleared before it is removed, both under the
    /// mutex, so a set flag always finds the latched error.
    failed: AtomicBool,
    writer: Mutex<()>,
    /// Commits since the last durable one (see
    /// [`RedbConfig::durable_every`]); changed under `writer`.
    undurable: AtomicU32,
    /// Whether this handle has seen or written the shared-durability
    /// marker; changed under `writer`.
    marked: AtomicBool,
    stats: StatsRecorder,
    timings: [OperationTiming; 5],
    probe: Arc<IoProbe>,
    repairs: Arc<AtomicU64>,
    last_open: Mutex<OpenReport>,
    /// The figures of this handle's last collecting commit (statistics
    /// only; nothing reads them back into a commit).
    collect_report: Mutex<Option<CollectReport>>,
    /// Wall time of the collection work inside commits (see
    /// [`Self::collect_seconds`]).
    collect_nanos: AtomicU64,
    /// This store among the stores a read session reads.
    instance: u64,
    /// Commits that deleted objects (collection), counted when each
    /// returns, failed ones included. A read session reuses its
    /// transaction only while this is what it was before the transaction
    /// began ([`Self::session_object`]).
    removals: AtomicU64,
    /// The transactions of the read sessions that read this store
    /// ([`Self::session_object`]), so that [`Self::end_sessions`] reaches
    /// them. Dead entries are pruned when a session joins.
    sessions: Mutex<Vec<Weak<Mutex<Option<SessionTxn>>>>>,
    /// Records the stored and deleted objects of every commit when
    /// [`TRACE_ENV`] names a file (a measurement aid).
    trace: Option<Mutex<std::io::BufWriter<File>>>,
}

impl Drop for RedbStore {
    /// Read sessions end their transactions here, before the database handle
    /// they belong to closes (a session can outlive the last other handle on
    /// the store by the end of its request).
    fn drop(&mut self) {
        self.end_sessions();
    }
}

impl std::fmt::Debug for RedbStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RedbStore")
            .field("database_id", &self.database_id)
            .field("config", &self.config)
            .field("epoch", &self.epoch())
            .field("health", &self.health())
            .finish_non_exhaustive()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn closed() -> StorageError {
    StorageError::new(StorageErrorKind::Closed, "the store has no open database")
}

/// The temporary file [`RedbStore::create`] builds a new store in: the
/// store's path with `.init` appended to its file name.
///
/// It exists only while a `create` runs or after one was interrupted; the
/// next `create` of the same path reuses and replaces it.
pub fn initialization_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".init");
    path.with_file_name(name)
}

impl RedbStore {
    /// Opens the store in the file at `path`, creating and initializing the
    /// file if it does not exist or is empty.
    ///
    /// A new store is built in [`initialization_path`]`(path)` and renamed
    /// to `path` once it is durable, so a crash during creation never leaves
    /// a partial file under `path`; it leaves at most the temporary file,
    /// which the next `create` discards. A concurrent `create` of the same
    /// path is `Locked` or opens the store the other one finished.
    ///
    /// A file holding a redb database without this store's metadata is
    /// initialized in place, in one redb transaction; a file with another
    /// store format, or one that is not a redb database, is `Incompatible`,
    /// and a file another process has open is `Locked`.
    pub fn create(path: impl AsRef<Path>, config: RedbConfig) -> Result<Self, StorageError> {
        Self::open_with(
            path_opener(path.as_ref().to_path_buf()),
            OpenMode::Create,
            config,
            file_name(path.as_ref()),
        )
    }

    /// Opens an existing store at `path`: a missing or empty file is
    /// `Missing`, a file without this store's metadata `Incompatible`.
    pub fn open(path: impl AsRef<Path>, config: RedbConfig) -> Result<Self, StorageError> {
        Self::open_with(
            path_opener(path.as_ref().to_path_buf()),
            OpenMode::Existing,
            config,
            file_name(path.as_ref()),
        )
    }

    /// Opens a store on a custom redb backend, creating it if the backend is
    /// empty. `open_backend` is called for the first open and again by every
    /// [`recover`](VersionedStore::recover); each call must return a handle
    /// on the same underlying storage.
    ///
    /// An empty backend is initialized in place: a crash during that first
    /// initialization can leave a backend that redb refuses (`Incompatible`),
    /// because redb writes its magic number last. [`RedbStore::create`]
    /// avoids this for files.
    pub fn with_backend<B, F>(open_backend: F, config: RedbConfig) -> Result<Self, StorageError>
    where
        B: StorageBackend,
        F: Fn() -> io::Result<B> + Send + Sync + 'static,
    {
        let opener: Opener = Box::new(move |mode, builder, probe, prepare| {
            let backend = open_backend()?;
            if mode == OpenMode::Existing && backend.len()? == 0 {
                return Err(Fault::new(
                    StorageErrorKind::Missing,
                    "the backend holds no database",
                ));
            }
            let db =
                builder.create_with_backend(CountingBackend::with_probe(backend, probe.clone()))?;
            let prepared = prepare(&db)?;
            Ok((db, prepared))
        });
        Self::open_with(opener, OpenMode::Create, config, "backend")
    }

    /// `name` is the file name read traces give the store's backend reads.
    fn open_with(
        opener: Opener,
        mode: OpenMode,
        config: RedbConfig,
        name: &str,
    ) -> Result<Self, StorageError> {
        let probe = IoProbe::named(name);
        let repairs = Arc::new(AtomicU64::new(0));
        let (db, database_id, report) = open_database(&opener, mode, &config, &probe, &repairs)?;
        let trace = match std::env::var_os(TRACE_ENV) {
            Some(path) if !path.is_empty() => Some(Mutex::new(std::io::BufWriter::new(
                OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&path)
                    .map_err(|error| {
                        StorageError::new(
                            StorageErrorKind::Io,
                            format!("{TRACE_ENV}={}: {error}", path.to_string_lossy()),
                        )
                    })?,
            ))),
            _ => None,
        };
        Ok(Self {
            opener,
            config,
            database_id,
            slot: RwLock::new(Slot {
                db: Some(db),
                epoch: 0,
            }),
            failure: Mutex::new(None),
            failed: AtomicBool::new(false),
            writer: Mutex::new(()),
            undurable: AtomicU32::new(0),
            marked: AtomicBool::new(false),
            stats: StatsRecorder::new(),
            timings: Default::default(),
            probe,
            repairs,
            last_open: Mutex::new(report),
            collect_report: Mutex::new(None),
            collect_nanos: AtomicU64::new(0),
            instance: INSTANCES.fetch_add(1, Ordering::Relaxed),
            removals: AtomicU64::new(0),
            sessions: Mutex::new(Vec::new()),
            trace,
        })
    }

    /// What the most recent successful open did.
    pub fn last_open(&self) -> OpenReport {
        *lock(&self.last_open)
    }

    /// The backend counters and kill switch of this store.
    pub fn probe(&self) -> &Arc<IoProbe> {
        &self.probe
    }

    /// Timings of reads, `commit` and `relabel` (one series) and `recover`,
    /// including validation failures.
    pub fn operation_timings(&self) -> [OperationTimingSnapshot; 5] {
        std::array::from_fn(|i| {
            self.timings[i].snapshot(["read_object", "read_record", "head", "commit", "recover"][i])
        })
    }

    /// Aggregates current user table statistics using only a read transaction.
    /// This walks table pages, so sample sparingly on a background thread. It
    /// never takes the writer lock, but pins its snapshot until the walk ends.
    /// Excludes free pages, the table directory and allocator metadata.
    pub fn data_stats(&self) -> Result<DataStats, StorageError> {
        self.with_db(|db| {
            let read = db.begin_read()?;
            let mut totals = DataStats::default();
            for handle in read.list_tables()? {
                let table = read.open_untyped_table(handle)?;
                let stats = table.stats()?;
                totals.tables += 1;
                totals.entries += table.len()?;
                totals.stored_bytes += stats.stored_bytes();
                totals.metadata_bytes += stats.metadata_bytes();
                totals.fragmented_bytes += stats.fragmented_bytes();
                totals.leaf_pages += stats.leaf_pages();
                totals.branch_pages += stats.branch_pages();
            }
            Ok(totals)
        })
    }

    /// What the object tables, the dead lists and the release list hold,
    /// counted from table lengths and the dead lists (no object is read):
    /// what the collector's counters must agree with. One read transaction;
    /// cost grows with the number of tables and dead lists, not objects.
    pub fn census(&self) -> Result<Census, StorageError> {
        self.with_db(|db| {
            use redb::TableHandle as _;
            let read = db.begin_read()?;
            let mut census = Census::default();
            for handle in read.list_tables()? {
                if handle.name().starts_with("objects_") {
                    census.objects += read.open_table(object_table(handle.name()))?.len()?;
                }
            }
            for entry in read.open_table(DEAD)?.iter()? {
                let (_, list) = entry?;
                census.dead_lists += 1;
                census.dead_objects += collect::decode_dead_list(list.value())?.len() as u64;
            }
            census.release_entries = read.open_table(RELEASE)?.len()?;
            Ok(census)
        })
    }

    /// Wall time of the collection work inside commits, since the store was
    /// opened: writing the dead list, the release list and deleting the
    /// lists the horizon passed, objects and all. Failed and retried
    /// attempts count.
    ///
    /// It excludes what a commit without collection does too: checking and
    /// storing the batch's own objects and records. It also excludes redb's
    /// commit (writing the dirty pages and the durability barriers), where
    /// the pages the collection dirtied are written together with the
    /// batch's and cannot be told apart. Compare it with the `commit`
    /// operation timing, which is the whole call.
    pub fn collect_seconds(&self) -> f64 {
        self.collect_nanos.load(Ordering::Relaxed) as f64 / 1e9
    }

    /// Per user table: name, entries, stored key and value bytes, and the
    /// bytes of its pages (stored, metadata and unused bytes within them). Walks every table in one read transaction, like
    /// [`Self::data_stats`]: offline diagnostics only.
    pub fn table_stats(&self) -> Result<Vec<(String, u64, u64, u64)>, StorageError> {
        use redb::TableHandle as _;
        self.with_db(|db| {
            let read = db.begin_read()?;
            let mut out = Vec::new();
            for handle in read.list_tables()? {
                let name = handle.name().to_owned();
                let table = read.open_untyped_table(handle)?;
                let stats = table.stats()?;
                let pages =
                    stats.stored_bytes() + stats.metadata_bytes() + stats.fragmented_bytes();
                out.push((name, table.len()?, stats.stored_bytes(), pages));
            }
            Ok(out)
        })
    }

    /// How many times the database handle has been replaced by `recover`.
    pub fn epoch(&self) -> u64 {
        self.slot
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .epoch
    }

    /// The latched failure. The flag is read first, so the healthy path
    /// takes no lock; the mutex is consulted only once a failure latched.
    fn failure(&self) -> Option<StorageError> {
        if !self.failed.load(Ordering::Acquire) {
            return None;
        }
        lock(&self.failure).clone()
    }

    /// Latches `error` unless a failure is already latched.
    fn latch(&self, error: &StorageError) {
        let mut failure = lock(&self.failure);
        failure.get_or_insert_with(|| error.clone());
        self.failed.store(true, Ordering::Release);
    }

    /// Replaces the latched failure (recovery's outcome).
    fn set_failure(&self, error: Option<StorageError>) {
        let mut failure = lock(&self.failure);
        self.failed.store(error.is_some(), Ordering::Release);
        *failure = error;
    }

    /// Latches `error` if it is an I/O failure and nothing latched yet.
    fn observe(&self, error: &StorageError) {
        if latches(error) {
            self.latch(error);
        }
    }

    /// Runs `read` on the live database, unless a failure has latched.
    fn with_db<T>(
        &self,
        read: impl FnOnce(&Database) -> Result<T, Fault>,
    ) -> Result<T, StorageError> {
        self.with_slot(|db, _| read(db))
    }

    /// [`Self::with_db`], also passing the handle's epoch. The slot stays
    /// shared until `read` returns, so `recover` and `close` wait for it.
    fn with_slot<T>(
        &self,
        read: impl FnOnce(&Database, u64) -> Result<T, Fault>,
    ) -> Result<T, StorageError> {
        if let Some(error) = self.failure() {
            return Err(error);
        }
        let slot = self.slot.read().unwrap_or_else(PoisonError::into_inner);
        let Some(db) = slot.db.as_ref() else {
            return Err(self.failure().unwrap_or_else(closed));
        };
        read(db, slot.epoch).map_err(|fault| {
            self.observe(&fault.0);
            fault.0
        })
    }

    /// Registers a read session of this thread with this store (the first
    /// object read the session makes here).
    fn join_session(&self) -> SessionReads {
        let slot: SessionSlot = Arc::new(Mutex::new(None));
        let mut sessions = lock(&self.sessions);
        sessions.retain(|session| session.strong_count() > 0);
        sessions.push(Arc::downgrade(&slot));
        SessionReads {
            store: self.instance,
            slot,
        }
    }

    /// Read sessions holding a transaction of this store now.
    #[cfg(any(test, feature = "testing"))]
    pub fn session_transactions(&self) -> usize {
        lock(&self.sessions)
            .iter()
            .filter_map(Weak::upgrade)
            .filter(|slot| lock(slot).is_some())
            .count()
    }

    /// Ends the transaction of every read session, before `recover` or
    /// `close` drops the database handle (with the slot held exclusively,
    /// so no read is using one) and when the store is dropped. A session
    /// that reads again begins a new transaction on the handle then
    /// current, or gets the store's error.
    fn end_sessions(&self) {
        let sessions = lock(&self.sessions);
        for session in sessions.iter() {
            if let Some(slot) = session.upgrade() {
                lock(&slot).take();
            }
        }
    }

    /// Measures the physical layout: the table directory height and the
    /// shape of each requested space's table. Diagnostics only; it runs a
    /// read transaction and an aborted write transaction.
    pub fn layout(&self, spaces: &[SpaceId]) -> Result<LayoutStats, StorageError> {
        let _writer = lock(&self.writer);
        self.with_db(|db| {
            let read = db.begin_read()?;
            let mut deepest_table = 0;
            let mut tables = 0;
            for handle in read.list_tables()? {
                let table = read.open_untyped_table(handle)?;
                deepest_table = deepest_table.max(table.stats()?.tree_height());
                tables += 1;
            }
            let mut per_space = BTreeMap::new();
            for space in spaces {
                let name = object_table_name(*space);
                match read.open_table(object_table(&name)) {
                    Ok(table) => {
                        let stats = table.stats()?;
                        per_space.insert(
                            *space,
                            TableLayout {
                                height: stats.tree_height(),
                                leaf_pages: stats.leaf_pages(),
                                branch_pages: stats.branch_pages(),
                                stored_bytes: stats.stored_bytes(),
                                entries: table.len()?,
                            },
                        );
                    }
                    Err(redb::TableError::TableDoesNotExist(_)) => {}
                    Err(error) => return Err(error.into()),
                }
            }
            drop(read);
            let write = db.begin_write()?;
            let stats = write.stats()?;
            write.abort()?;
            Ok(LayoutStats {
                // redb reports the directory height plus the deepest table.
                directory_height: stats.tree_height() - deepest_table,
                tables,
                allocated_pages: stats.allocated_pages(),
                page_size: stats.page_size(),
                spaces: per_space,
            })
        })
    }

    /// Runs `apply` in one durable write transaction after `validate`, under
    /// the writer lock, maps redb's outcome to a [`CommitOutcome`] and
    /// counts it.
    fn transact(
        &self,
        validate: impl FnOnce() -> Result<(), StorageError>,
        apply: impl FnOnce(&WriteTransaction) -> Result<Written, Fault>,
    ) -> CommitOutcome {
        let _writer = lock(&self.writer);
        self.stats
            .write(self.transact_locked(validate, apply, false))
    }

    /// [`Self::transact`] for the per-block commits, which may share a
    /// durable commit ([`RedbConfig::durable_every`]) when `shared`. The
    /// first commit of a head (a batch without an expected head: a genesis)
    /// is not shared: nothing before it could redo it.
    fn transact_block(
        &self,
        shared: bool,
        validate: impl FnOnce() -> Result<(), StorageError>,
        apply: impl FnOnce(&WriteTransaction) -> Result<Written, Fault>,
    ) -> CommitOutcome {
        let _writer = lock(&self.writer);
        self.stats
            .write(self.transact_locked(validate, apply, shared))
    }

    /// Whether this database ever made a commit that was not durable by
    /// itself ([`RedbConfig::durable_every`] above 1). The mark is written
    /// durably before the first such commit and stays in the file, so it
    /// travels with every copy: whoever opens the database knows that a
    /// crash may have left it several commits behind what it served, and
    /// must redo them before building on it.
    pub fn shared_durability(&self) -> Result<bool, StorageError> {
        if self.marked.load(Ordering::Relaxed) {
            return Ok(true);
        }
        self.with_db(|db| {
            let read = db.begin_read()?;
            let meta = read.open_table(META)?;
            Ok(meta.get(SHARED_DURABILITY_KEY)?.is_some())
        })
    }

    /// Removes the shared-durability mark, durably. For the owner of a
    /// store that commits durably every time again
    /// ([`RedbConfig::durable_every`] of 1), once it has redone whatever a
    /// crash lost: from then on the file is an ordinary one. Refused while
    /// this store shares durable commits.
    pub fn clear_shared_durability(&self) -> Result<(), StorageError> {
        let _writer = lock(&self.writer);
        if self.config.durable_every > 1 || self.undurable.load(Ordering::Relaxed) > 0 {
            return Err(StorageError::new(
                StorageErrorKind::Incompatible,
                "the store shares durable commits",
            ));
        }
        self.with_db(|db| {
            let mut txn = db.begin_write()?;
            txn.set_durability(Durability::Immediate)?;
            txn.set_two_phase_commit(self.config.two_phase_commit);
            txn.set_quick_repair(self.config.quick_repair);
            let present = txn
                .open_table(META)?
                .remove(SHARED_DURABILITY_KEY)?
                .is_some();
            if present {
                txn.commit()?;
            } else {
                txn.abort()?;
            }
            Ok(())
        })?;
        self.marked.store(false, Ordering::Relaxed);
        Ok(())
    }

    /// Writes the shared-durability mark in a durable commit of its own,
    /// unless the file has it. Called under `writer`.
    fn mark_shared_durability(&self, db: &Database) -> Result<(), Fault> {
        if self.marked.load(Ordering::Relaxed) {
            return Ok(());
        }
        let mut txn = db.begin_write()?;
        txn.set_durability(Durability::Immediate)?;
        txn.set_two_phase_commit(self.config.two_phase_commit);
        txn.set_quick_repair(self.config.quick_repair);
        let present = {
            let mut meta = txn.open_table(META)?;
            let present = meta.get(SHARED_DURABILITY_KEY)?.is_some();
            if !present {
                meta.insert(SHARED_DURABILITY_KEY, [1u8].as_slice())?;
            }
            present
        };
        if present {
            txn.abort()?;
        } else {
            txn.commit()?;
        }
        self.marked.store(true, Ordering::Relaxed);
        Ok(())
    }

    /// Commits since the last durable one.
    pub fn undurable_commits(&self) -> u32 {
        self.undurable.load(Ordering::Relaxed)
    }

    /// Makes every commit so far durable. A no-op when the last commit was.
    pub fn checkpoint(&self) -> Result<(), StorageError> {
        let _writer = lock(&self.writer);
        if self.undurable.load(Ordering::Relaxed) == 0 {
            return Ok(());
        }
        match self.transact_locked(|| Ok(()), |_| Ok(Written::default()), false) {
            Ok(_) => Ok(()),
            Err(CommitOutcome::NotCommitted(error) | CommitOutcome::Indeterminate(error)) => {
                Err(error)
            }
            Err(CommitOutcome::Committed) => Ok(()),
        }
    }

    /// Closes the database for a clean stop: every commit becomes durable
    /// and redb records its allocator state, so the next open neither
    /// loses a commit nor repairs. The store answers `Closed` afterwards.
    pub fn close(&self) -> Result<(), StorageError> {
        let _writer = lock(&self.writer);
        if let Some(error) = self.failure() {
            return Err(error);
        }
        let mut slot = self.slot.write().unwrap_or_else(PoisonError::into_inner);
        self.end_sessions();
        // Dropping the handle is redb's clean close: one last durable
        // commit that also carries the commits made without a flush.
        slot.db = None;
        self.undurable.store(0, Ordering::Relaxed);
        Ok(())
    }

    fn transact_locked(
        &self,
        validate: impl FnOnce() -> Result<(), StorageError>,
        apply: impl FnOnce(&WriteTransaction) -> Result<Written, Fault>,
        block: bool,
    ) -> Result<Written, CommitOutcome> {
        // A latched failure answers every call, even a malformed batch.
        if let Some(error) = self.failure() {
            return Err(CommitOutcome::NotCommitted(error));
        }
        validate().map_err(CommitOutcome::NotCommitted)?;
        let slot = self.slot.read().unwrap_or_else(PoisonError::into_inner);
        let Some(db) = slot.db.as_ref() else {
            let error = self.failure().unwrap_or_else(closed);
            return Err(CommitOutcome::NotCommitted(error));
        };
        let durable = !block
            || self.undurable.load(Ordering::Relaxed).saturating_add(1)
                >= self.config.durable_every;
        let staged = (|| -> Result<_, Fault> {
            if !durable {
                self.mark_shared_durability(db)?;
            }
            let mut txn = db.begin_write()?;
            txn.set_durability(if durable {
                Durability::Immediate
            } else {
                Durability::None
            })?;
            txn.set_two_phase_commit(self.config.two_phase_commit);
            txn.set_quick_repair(self.config.quick_repair);
            let written = apply(&txn)?;
            Ok((txn, written))
        })();
        let (txn, written) = match staged {
            Ok(staged) => staged,
            Err(fault) => {
                // The transaction was dropped, which aborts it.
                self.observe(&fault.0);
                return Err(CommitOutcome::NotCommitted(fault.0));
            }
        };
        match txn.commit() {
            Ok(()) => {
                if durable {
                    self.undurable.store(0, Ordering::Relaxed);
                } else {
                    self.undurable.fetch_add(1, Ordering::Relaxed);
                }
                Ok(written)
            }
            Err(redb::CommitError::TransactionPoisoned) => {
                // redb rolled the transaction back.
                let error = StorageError::new(
                    StorageErrorKind::Io,
                    "redb transaction poisoned and rolled back",
                );
                self.observe(&error);
                Err(CommitOutcome::NotCommitted(error))
            }
            Err(error) => {
                // redb refuses further writes on this handle whatever the
                // cause, so the store fails until it is reopened.
                let error = Fault::from(error).0;
                self.latch(&error);
                Err(CommitOutcome::Indeterminate(error))
            }
        }
    }
}

/// The head the store holds in `meta`.
fn read_head(meta: &redb::Table<'_, &str, &[u8]>) -> Result<Option<Head>, Fault> {
    Ok(match meta.get(HEAD_KEY)? {
        Some(guard) => Some(Head::decode(guard.value())?),
        None => None,
    })
}

/// The locator counter the store holds in `meta`.
fn read_counter<T: ReadableTable<&'static str, &'static [u8]>>(meta: &T) -> Result<Locator, Fault> {
    let value = meta
        .get(NEXT_LOCATOR_KEY)?
        .ok_or_else(|| Fault::new(StorageErrorKind::Corrupt, "the locator counter is missing"))?;
    let bytes: [u8; 8] = value
        .value()
        .try_into()
        .map_err(|_| Fault::new(StorageErrorKind::Corrupt, "malformed locator counter"))?;
    Ok(Locator::from_be_bytes(bytes))
}

/// The collector's counters the store holds in `meta`.
fn read_collector<T: ReadableTable<&'static str, &'static [u8]>>(
    meta: &T,
) -> Result<CollectorState, Fault> {
    let value = meta.get(COLLECTOR_KEY)?.ok_or_else(|| {
        Fault::new(
            StorageErrorKind::Corrupt,
            "the collector's counters are missing",
        )
    })?;
    Ok(CollectorState::decode(value.value())?)
}

/// Inserts `objects` at their locators, which continue the counter
/// `first`, and advances the counter; counts them into `collector`. A
/// locator already holding an object is damage (the counter was behind).
fn insert_objects(
    txn: &WriteTransaction,
    meta: &mut redb::Table<'_, &str, &[u8]>,
    first: Locator,
    objects: &[(SpaceId, Locator, Vec<u8>)],
    collector: &mut CollectorState,
    written: &mut Written,
) -> Result<(), Fault> {
    let counter = read_counter(meta)?;
    if first != counter {
        return Err(locator_mismatch(first, counter).into());
    }
    let mut by_space: BTreeMap<SpaceId, Vec<(Locator, &[u8])>> = BTreeMap::new();
    for (space, locator, bytes) in objects {
        by_space
            .entry(*space)
            .or_default()
            .push((*locator, bytes.as_slice()));
    }
    for (space, objects) in by_space {
        let name = object_table_name(space);
        let mut table = txn.open_table(object_table(&name))?;
        for (locator, bytes) in objects {
            if table.insert(locator, bytes)?.is_some() {
                return Err(object_conflict(space, locator).into());
            }
            written.objects.push((space, bytes.len()));
            collector.stored_objects += 1;
            collector.stored_bytes += bytes.len() as u64;
            collector.born_total += 1;
        }
    }
    let next = first + objects.len() as u64;
    meta.insert(NEXT_LOCATOR_KEY, next.to_be_bytes().as_slice())?;
    Ok(())
}

/// Removes `remove_records`; returns how many were present.
fn remove_records(
    txn: &WriteTransaction,
    meta: &mut redb::Table<'_, &str, &[u8]>,
    remove_records: &[(Table, Vec<u8>)],
) -> Result<u64, Fault> {
    let mut removed = 0;
    for (table, key) in remove_records {
        // A key that cannot have the table's shape is absent by
        // construction.
        removed += u64::from(match table {
            Table::Meta => match std::str::from_utf8(key) {
                Ok(name) => meta.remove(name)?.is_some(),
                Err(_) => false,
            },
            Table::Blocks | Table::Manifests => match <[u8; 8]>::try_from(key.as_slice()) {
                Ok(height) => txn
                    .open_table(if *table == Table::Blocks {
                        BLOCKS
                    } else {
                        MANIFESTS
                    })?
                    .remove(u64::from_be_bytes(height))?
                    .is_some(),
                Err(_) => false,
            },
            Table::Inclusions => txn
                .open_table(INCLUSIONS)?
                .remove(key.as_slice())?
                .is_some(),
            Table::BlockIndex => match <&[u8; 32]>::try_from(key.as_slice()) {
                Ok(hash) => txn.open_table(BLOCK_INDEX)?.remove(hash)?.is_some(),
                Err(_) => false,
            },
        });
    }
    Ok(removed)
}

/// Inserts `records` under the insert-only rule; returns how many were new.
fn insert_records(
    txn: &WriteTransaction,
    meta: &mut redb::Table<'_, &str, &[u8]>,
    records: &[(Table, Vec<u8>, Vec<u8>)],
) -> Result<u64, Fault> {
    let mut written = 0;
    for table in Table::ALL {
        let mut entries = records
            .iter()
            .filter(|(of, _, _)| *of == table)
            .map(|(_, key, value)| (key.as_slice(), value.as_slice()))
            .peekable();
        if entries.peek().is_none() {
            continue;
        }
        // Shapes were checked by `CommitBatch::validate`.
        match table {
            Table::Meta => {
                for (key, value) in entries {
                    let name = std::str::from_utf8(key).map_err(|_| shape(table))?;
                    let existing = meta.get(name)?.map(|stored| stored.value() == value);
                    written +=
                        insert_only(existing, table, key, || meta.insert(name, value).map(drop))?;
                }
            }
            Table::Blocks | Table::Manifests => {
                let mut records = txn.open_table(if table == Table::Blocks {
                    BLOCKS
                } else {
                    MANIFESTS
                })?;
                for (key, value) in entries {
                    let height = u64::from_be_bytes(key.try_into().map_err(|_| shape(table))?);
                    let existing = records.get(height)?.map(|stored| stored.value() == value);
                    written += insert_only(existing, table, key, || {
                        records.insert(height, value).map(drop)
                    })?;
                }
            }
            Table::Inclusions => {
                let mut records = txn.open_table(INCLUSIONS)?;
                for (key, value) in entries {
                    let existing = records.get(key)?.map(|stored| stored.value() == value);
                    written += insert_only(existing, table, key, || {
                        records.insert(key, value).map(drop)
                    })?;
                }
            }
            Table::BlockIndex => {
                let mut records = txn.open_table(BLOCK_INDEX)?;
                for (key, value) in entries {
                    let hash: &[u8; 32] = key.try_into().map_err(|_| shape(table))?;
                    let height = u64::from_be_bytes(value.try_into().map_err(|_| shape(table))?);
                    let existing = records.get(hash)?.map(|stored| stored.value() == height);
                    written += insert_only(existing, table, key, || {
                        records.insert(hash, height).map(drop)
                    })?;
                }
            }
        }
    }
    Ok(written)
}

/// The collection tables of one write transaction ([`collect::apply`]).
struct TxnTables<'t> {
    txn: &'t WriteTransaction,
    dead: redb::Table<'t, u64, &'static [u8]>,
    release: redb::Table<'t, u64, &'static [u8]>,
    /// The locators deleted, when the object trace records them.
    deleted: Option<Vec<Locator>>,
}

/// A redb error as the collection's storage error.
fn faulted(error: impl Into<Fault>) -> StorageError {
    error.into().0
}

impl CollectTables for TxnTables<'_> {
    fn remove_object(
        &mut self,
        space: SpaceId,
        locator: Locator,
    ) -> Result<Option<u64>, StorageError> {
        let name = object_table_name(space);
        let mut table = self.txn.open_table(object_table(&name)).map_err(faulted)?;
        let removed = table
            .remove(locator)
            .map_err(faulted)?
            .map(|bytes| bytes.value().len() as u64);
        if removed.is_some()
            && let Some(deleted) = self.deleted.as_mut()
        {
            deleted.push(locator);
        }
        Ok(removed)
    }

    fn first_dead_list(&mut self) -> Result<Option<(u64, Vec<u8>)>, StorageError> {
        Ok(self
            .dead
            .first()
            .map_err(faulted)?
            .map(|(height, list)| (height.value(), list.value().to_vec())))
    }

    fn insert_dead_list(&mut self, height: u64, list: &[u8]) -> Result<(), StorageError> {
        if self.dead.insert(height, list).map_err(faulted)?.is_some() {
            return Err(StorageError::new(
                StorageErrorKind::Corrupt,
                format!("a dead list of height {height} exists already"),
            ));
        }
        Ok(())
    }

    fn remove_dead_list(&mut self, height: u64) -> Result<(), StorageError> {
        self.dead.remove(height).map_err(faulted)?;
        Ok(())
    }

    fn insert_release(&mut self, sequence: u64, entry: &[u8]) -> Result<(), StorageError> {
        self.release.insert(sequence, entry).map_err(faulted)?;
        Ok(())
    }

    fn remove_release(&mut self, sequence: u64) -> Result<bool, StorageError> {
        Ok(self.release.remove(sequence).map_err(faulted)?.is_some())
    }
}

/// Stages a batch in `txn`: the head check, the counter check, record
/// removals, objects, records, collection and the new head. Returns what
/// it wrote, for a collecting batch the collection's figures, and with
/// `trace` the locators it deleted.
fn stage_batch(
    txn: &WriteTransaction,
    batch: &CommitBatch,
    trace: bool,
) -> Result<(Written, Option<CollectReport>, Vec<Locator>), Fault> {
    let mut meta = txn.open_table(META)?;
    let current = read_head(&meta)?;
    if current != batch.expected_head {
        return Err(head_mismatch(batch.expected_head, current).into());
    }
    let mut collector = read_collector(&meta)?;
    let mut written = Written {
        removed: remove_records(txn, &mut meta, &batch.remove_records)?,
        ..Written::default()
    };
    insert_objects(
        txn,
        &mut meta,
        batch.first_locator,
        &batch.objects,
        &mut collector,
        &mut written,
    )?;
    written.records = insert_records(txn, &mut meta, &batch.records)?;
    let mut deleted = Vec::new();
    let report = match &batch.collect {
        None => None,
        Some(collect) => {
            let mut tables = TxnTables {
                txn,
                dead: txn.open_table(DEAD)?,
                release: txn.open_table(RELEASE)?,
                deleted: trace.then(Vec::new),
            };
            let report = collect::apply(
                &mut tables,
                &mut collector,
                collect,
                batch.new_head.height,
                batch.objects.len() as u64,
            )?;
            deleted = tables.deleted.take().unwrap_or_default();
            written.removed += report.deleted;
            Some(report)
        }
    };
    meta.insert(COLLECTOR_KEY, collector.encode().as_slice())?;
    meta.insert(HEAD_KEY, batch.new_head.encode().as_slice())?;
    Ok((written, report, deleted))
}

/// Stages headless objects: the store must have no head.
fn stage_headless(
    txn: &WriteTransaction,
    first: Locator,
    objects: &[(SpaceId, Locator, Vec<u8>)],
) -> Result<Written, Fault> {
    let mut meta = txn.open_table(META)?;
    if let Some(head) = read_head(&meta)? {
        return Err(Fault::new(
            StorageErrorKind::Incompatible,
            format!(
                "object staging refused: the store is published at {}",
                head.height
            ),
        ));
    }
    let mut collector = read_collector(&meta)?;
    let mut written = Written::default();
    insert_objects(txn, &mut meta, first, objects, &mut collector, &mut written)?;
    meta.insert(COLLECTOR_KEY, collector.encode().as_slice())?;
    Ok(written)
}

/// Checks that the store holds exactly `relabel`'s head and retired records,
/// removes them all, then stages its batch as a first commit, in `txn`.
fn stage_relabel(txn: &WriteTransaction, relabel: &Relabel) -> Result<Written, Fault> {
    {
        let mut meta = txn.open_table(META)?;
        let current = match meta.get(HEAD_KEY)? {
            Some(guard) => Some(Head::decode(guard.value())?),
            None => None,
        };
        if current != Some(relabel.expected_head) {
            return Err(head_mismatch(Some(relabel.expected_head), current).into());
        }
        let retired = |table: Table| {
            relabel
                .retired
                .iter()
                .filter(move |(of, _, _)| *of == table)
                .map(|(_, key, value)| (key.as_slice(), value.as_slice()))
        };
        // The caller's metadata, the store's own records aside, must be
        // exactly the retired set: every name is checked, not only counted.
        let mut names = Vec::new();
        for entry in meta.iter()? {
            let (name, value) = entry?;
            let name = name.value();
            if name.starts_with(RESERVED_META_PREFIX) {
                continue;
            }
            if retired(Table::Meta).all(|(key, _)| key != name.as_bytes()) {
                return Err(relabel_mismatch(format!("unexpected meta record {name}")).into());
            }
            names.push((name.to_owned(), value.value().to_vec()));
        }
        if names.len() != retired(Table::Meta).count() {
            return Err(relabel_mismatch("meta records missing").into());
        }
        for (key, value) in retired(Table::Meta) {
            let name = std::str::from_utf8(key).map_err(|_| shape(Table::Meta))?;
            if !names.iter().any(|(n, v)| n == name && v == value) {
                return Err(relabel_mismatch(format!("meta record {name} differs")).into());
            }
            meta.remove(name)?;
        }
        meta.remove(HEAD_KEY)?;
        for table in [Table::Blocks, Table::Manifests] {
            let mut records = txn.open_table(if table == Table::Blocks {
                BLOCKS
            } else {
                MANIFESTS
            })?;
            if records.len()? != retired(table).count() as u64 {
                return Err(relabel_mismatch(format!("{} record count", table.name())).into());
            }
            for (key, value) in retired(table) {
                let height = u64::from_be_bytes(key.try_into().map_err(|_| shape(table))?);
                if records.remove(height)?.map(|v| v.value() == value) != Some(true) {
                    return Err(relabel_mismatch(format!("{} record differs", table.name())).into());
                }
            }
        }
        let mut inclusions = txn.open_table(INCLUSIONS)?;
        if inclusions.len()? != retired(Table::Inclusions).count() as u64 {
            return Err(relabel_mismatch("inclusions record count").into());
        }
        for (key, value) in retired(Table::Inclusions) {
            if inclusions.remove(key)?.map(|v| v.value() == value) != Some(true) {
                return Err(relabel_mismatch("inclusions record differs").into());
            }
        }
        let mut index = txn.open_table(BLOCK_INDEX)?;
        if index.len()? != retired(Table::BlockIndex).count() as u64 {
            return Err(relabel_mismatch("block_index record count").into());
        }
        for (key, value) in retired(Table::BlockIndex) {
            let hash: &[u8; 32] = key.try_into().map_err(|_| shape(Table::BlockIndex))?;
            let height =
                u64::from_be_bytes(value.try_into().map_err(|_| shape(Table::BlockIndex))?);
            if index.remove(hash)?.map(|v| v.value() == height) != Some(true) {
                return Err(relabel_mismatch("block_index record differs").into());
            }
        }
    }
    // Every table is empty of caller records and the head is gone, so the
    // replacement stages exactly like an initial commit.
    stage_batch(txn, &relabel.batch, false).map(|(written, _, _)| written)
}

fn shape(table: Table) -> Fault {
    Fault::new(
        StorageErrorKind::Incompatible,
        format!("{} record has the wrong shape", table.name()),
    )
}

/// Applies the insert-only rule given whether an existing record matches:
/// inserts when absent (returning 1), skips an identical record (0) and
/// refuses a different one.
fn insert_only(
    existing: Option<bool>,
    table: Table,
    key: &[u8],
    insert: impl FnOnce() -> Result<(), redb::StorageError>,
) -> Result<u64, Fault> {
    match existing {
        Some(true) => Ok(0),
        Some(false) => Err(record_conflict(table, key).into()),
        None => {
            insert()?;
            Ok(1)
        }
    }
}

/// The last component of `path`, which read traces name its reads by.
fn file_name(path: &Path) -> &str {
    path.file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("file")
}

fn path_opener(path: PathBuf) -> Opener {
    Box::new(move |mode, builder, probe, prepare| {
        if mode == OpenMode::Create
            && !has_contents(&path)?
            && let Some(created) = create_file(&path, builder, probe, prepare)?
        {
            return Ok(created);
        }
        // An existing store, or one another `create` just finished.
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .map_err(|error| {
                if error.kind() == io::ErrorKind::NotFound {
                    Fault::new(
                        StorageErrorKind::Missing,
                        format!("no database at {}", path.display()),
                    )
                } else {
                    error.into()
                }
            })?;
        if file.metadata()?.len() == 0 {
            return Err(Fault::new(
                StorageErrorKind::Missing,
                format!("{} is empty", path.display()),
            ));
        }
        let backend = FileBackend::new(file)?;
        let db =
            builder.create_with_backend(CountingBackend::with_probe(backend, probe.clone()))?;
        let prepared = prepare(&db)?;
        Ok((db, prepared))
    })
}

/// Whether `path` names a non-empty file (or anything else that is not an
/// absent or empty file, which the open then reports).
fn has_contents(path: &Path) -> io::Result<bool> {
    match fs::metadata(path) {
        Ok(metadata) => Ok(metadata.len() > 0),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// Creates a new store file at `path` without ever exposing a partial file
/// under that name; `None` if another process created it meanwhile.
///
/// redb initializes a file in place in several synced steps and writes its
/// magic number last, and the store's metadata commit follows. A power cut
/// in between leaves a non-empty file that redb refuses to open. So the
/// store is built in [`initialization_path`]: redb's creation and the
/// store's initialization commit, both synced before they return, and only
/// then is the file renamed to `path` and the directory synced. Before the
/// rename `path` does not exist, and the next `create` truncates the stale
/// temporary file and starts over; after it, `path` names a complete store.
///
/// The temporary file is locked (`flock`) from before it is truncated until
/// the returned handle closes, so concurrent `create`s of one path cannot
/// initialize the same file twice: a second one is `Locked`, or finds `path`
/// created and opens it. Only the lock holder renames or removes the
/// temporary name.
fn create_file(
    path: &Path,
    builder: &Builder,
    probe: &Arc<IoProbe>,
    prepare: Prepare<'_>,
) -> Result<Option<(Database, Prepared)>, Fault> {
    let temp = initialization_path(path);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&temp)?;
    match file.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            return Err(Fault::new(
                StorageErrorKind::Locked,
                format!("another process is creating {}", path.display()),
            ));
        }
        // Without file locks (some file systems) creation is unguarded
        // against a concurrent `create`, as redb's own open is.
        Err(TryLockError::Error(error)) if error.kind() == io::ErrorKind::Unsupported => {}
        Err(TryLockError::Error(error)) => return Err(error.into()),
    }
    if has_contents(path)? {
        // A `create` that held the lock before us finished. A temporary file
        // we created after its rename is ours to remove.
        if names_file(&temp, &file) {
            fs::remove_file(&temp)?;
        }
        return Ok(None);
    }
    // Whatever an interrupted initialization left is discarded. The
    // truncation need not be durable: a crash leaves a stale file again.
    file.set_len(0)?;
    // redb takes its own locks on the same open file, which already holds
    // ours; they are released together when the database closes.
    let backend = FileBackend::new(file)?;
    let db = builder.create_with_backend(CountingBackend::with_probe(backend, probe.clone()))?;
    let prepared = prepare(&db)?;
    fs::rename(&temp, path)?;
    sync_parent_directory(path)?;
    Ok(Some((db, prepared)))
}

/// Whether `path` names the open `file` (same device and inode).
#[cfg(unix)]
fn names_file(path: &Path, file: &File) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (fs::metadata(path), file.metadata()) {
        (Ok(named), Ok(open)) => named.dev() == open.dev() && named.ino() == open.ino(),
        _ => false,
    }
}

/// Without inode numbers a leftover temporary file is kept (it is empty).
#[cfg(not(unix))]
fn names_file(_path: &Path, _file: &File) -> bool {
    false
}

/// Makes a name created or renamed in `path`'s directory durable by syncing
/// the directory.
#[cfg(unix)]
fn sync_parent_directory(path: &Path) -> io::Result<()> {
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    File::open(parent)?.sync_all()
}

/// Directories cannot be opened for syncing on this platform; the rename's
/// durability is left to the file system.
#[cfg(not(unix))]
fn sync_parent_directory(_path: &Path) -> io::Result<()> {
    Ok(())
}

/// Opens the database, runs redb's repair if needed, and checks or creates
/// the store metadata.
fn open_database(
    opener: &Opener,
    mode: OpenMode,
    config: &RedbConfig,
    probe: &Arc<IoProbe>,
    repairs: &Arc<AtomicU64>,
) -> Result<(Database, DatabaseId, OpenReport), StorageError> {
    let started = Instant::now();
    let before = probe.stats();
    let repairs_before = repairs.load(Ordering::SeqCst);
    let mut builder = Builder::new();
    builder.set_cache_size(config.cache_size);
    let counter = Arc::clone(repairs);
    builder.set_repair_callback(move |_| {
        counter.fetch_add(1, Ordering::SeqCst);
    });
    let check = |db: &Database| prepare(db, mode, config);
    let (db, prepared) = opener(mode, &builder, probe, &check)?;
    let report = OpenReport {
        full_repair: repairs.load(Ordering::SeqCst) > repairs_before,
        initialized: prepared.initialized,
        duration: started.elapsed(),
        backend: probe.stats().since(&before),
        meta_reads: prepared.meta_reads,
    };
    Ok((db, prepared.id, report))
}

/// Reads and checks the store metadata, or initializes an empty database in
/// one durable, quick-repair transaction.
fn prepare(db: &Database, mode: OpenMode, config: &RedbConfig) -> Result<Prepared, Fault> {
    {
        let read = db.begin_read()?;
        match read.open_table(META) {
            Ok(meta) => {
                let id = check_store(&meta)?;
                return Ok(Prepared {
                    id,
                    meta_reads: 2,
                    initialized: false,
                });
            }
            Err(redb::TableError::TableDoesNotExist(_)) => {}
            Err(error) => return Err(error.into()),
        }
    }
    if mode == OpenMode::Existing {
        return Err(Fault::new(
            StorageErrorKind::Incompatible,
            "the database has no arkiv store metadata",
        ));
    }
    let id = DatabaseId::random();
    let mut txn = db.begin_write()?;
    txn.set_durability(Durability::Immediate)?;
    txn.set_quick_repair(config.quick_repair);
    {
        let mut meta = txn.open_table(META)?;
        meta.insert(FORMAT_KEY, STORE_FORMAT_VERSION.to_be_bytes().as_slice())?;
        meta.insert(DATABASE_ID_KEY, id.0.as_slice())?;
        meta.insert(NEXT_LOCATOR_KEY, FIRST_LOCATOR.to_be_bytes().as_slice())?;
        meta.insert(COLLECTOR_KEY, CollectorState::new().encode().as_slice())?;
        txn.open_table(BLOCKS)?;
        txn.open_table(MANIFESTS)?;
        txn.open_table(INCLUSIONS)?;
        txn.open_table(BLOCK_INDEX)?;
        txn.open_table(DEAD)?;
        txn.open_table(RELEASE)?;
        txn.open_table(object_table(&object_table_name(SpaceId::Catalog)))?;
        txn.open_table(object_table(&object_table_name(SpaceId::Host)))?;
    }
    txn.commit()?;
    Ok(Prepared {
        id,
        meta_reads: 0,
        initialized: true,
    })
}

/// Checks a store's metadata (format and identity; for a refused format,
/// the prototype's marker, to name it) and returns its database id: two
/// reads for a file of this format.
fn check_store<T: ReadableTable<&'static str, &'static [u8]>>(
    meta: &T,
) -> Result<DatabaseId, Fault> {
    let format = meta.get(FORMAT_KEY)?;
    let id = meta.get(DATABASE_ID_KEY)?;
    let current = format
        .as_ref()
        .is_some_and(|value| value.value() == STORE_FORMAT_VERSION.to_be_bytes());
    let prototype = !current && meta.get(PROTOTYPE_MARK_KEY)?.is_some();
    check_meta(
        format.as_ref().map(|value| value.value()),
        id.as_ref().map(|value| value.value()),
        prototype,
    )
}

/// The database id of a store of format [`STORE_FORMAT_VERSION`]. Every
/// other format is refused by name, with what to do: no earlier format is
/// read or converted (objects were keyed by hash and shared, which this
/// format cannot express), so a chain restarts from genesis.
fn check_meta(
    format: Option<&[u8]>,
    id: Option<&[u8]>,
    prototype: bool,
) -> Result<DatabaseId, Fault> {
    let format = format
        .and_then(|bytes| <[u8; 4]>::try_from(bytes).ok())
        .map(u32::from_be_bytes);
    let refused = |what: &str| {
        Err(Fault::new(
            StorageErrorKind::Incompatible,
            format!(
                "{what}; this build reads only store format {STORE_FORMAT_VERSION} \
                 (objects in write order, collected by dead lists). Earlier state \
                 files are not converted: remove the state directory and start the \
                 node from genesis (sync again, or rebuild a prebuilt state with \
                 this build)"
            ),
        ))
    };
    if prototype {
        return refused("the file was made by the write-order measurement prototype");
    }
    match format {
        Some(STORE_FORMAT_VERSION) => {}
        Some(1) => return refused("the file is store format 1 (objects by hash, no collection)"),
        Some(2) => {
            return refused("the file is store format 2 (objects by hash, reference counts)");
        }
        other => {
            return Err(Fault::new(
                StorageErrorKind::Incompatible,
                format!("unknown store format {other:?}, expected {STORE_FORMAT_VERSION}"),
            ));
        }
    }
    let id = id
        .and_then(|bytes| <[u8; 16]>::try_from(bytes).ok())
        .ok_or_else(|| {
            Fault::new(
                StorageErrorKind::Corrupt,
                "database id missing or malformed",
            )
        })?;
    Ok(DatabaseId(id))
}

/// The head of the store in the file at `path`, read through a read-only
/// open of the file, which never writes to it (opening a [`RedbStore`]
/// does: redb marks the file open and rewrites its header when it closes).
/// For checking a copy whose bytes must stay as they are.
///
/// `Locked` while a store has the file open; an error for a file that was
/// not closed cleanly, which only a writable open can repair, and for a
/// file without this store's metadata.
pub fn read_only_head(path: impl AsRef<Path>) -> Result<Option<Head>, StorageError> {
    let read = || -> Result<Option<Head>, Fault> {
        let mut builder = Builder::new();
        builder.set_cache_size(DEFAULT_CACHE_SIZE);
        let db = builder.open_read_only(path.as_ref())?;
        let txn = db.begin_read()?;
        let meta = txn.open_table(META)?;
        check_store(&meta)?;
        Ok(match meta.get(HEAD_KEY)? {
            Some(value) => Some(Head::decode(value.value())?),
            None => None,
        })
    };
    Ok(read()?)
}

/// A store file opened through redb's read-only open, which never writes to
/// the file: a file copied into a snapshot keeps the SHA-256 the snapshot's
/// manifest gives it. Reads only; commits are refused. A file that needs
/// redb's repair (not closed cleanly) does not open this way.
pub struct ReadOnlyStore {
    db: redb::ReadOnlyDatabase,
    database_id: DatabaseId,
}

impl ReadOnlyStore {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StorageError> {
        let open = || -> Result<Self, Fault> {
            let mut builder = Builder::new();
            builder.set_cache_size(DEFAULT_CACHE_SIZE);
            let db = builder.open_read_only(path.as_ref())?;
            let txn = db.begin_read()?;
            let meta = txn.open_table(META)?;
            let database_id = check_store(&meta)?;
            drop((meta, txn));
            Ok(Self { db, database_id })
        };
        Ok(open()?)
    }
}

impl ObjectReader for ReadOnlyStore {
    fn read_object_bounded(
        &self,
        space: SpaceId,
        locator: Locator,
        max_bytes: usize,
    ) -> Result<Option<Vec<u8>>, StorageError> {
        let read = || object_in(&self.db.begin_read()?, space, locator, max_bytes);
        Ok(read()?)
    }
}

impl VersionedStore for ReadOnlyStore {
    fn database_id(&self) -> DatabaseId {
        self.database_id
    }

    fn head(&self) -> Result<Option<Head>, StorageError> {
        let read = || -> Result<Option<Head>, Fault> {
            let txn = self.db.begin_read()?;
            let meta = txn.open_table(META)?;
            Ok(match meta.get(HEAD_KEY)? {
                Some(value) => Some(Head::decode(value.value())?),
                None => None,
            })
        };
        Ok(read()?)
    }

    fn read_record_bounded(
        &self,
        table: Table,
        key: &[u8],
        max_bytes: usize,
    ) -> Result<Option<Vec<u8>>, StorageError> {
        let read = || record_in(&self.db.begin_read()?, table, key, max_bytes);
        Ok(read()?)
    }

    fn commit(&self, _batch: &CommitBatch) -> CommitOutcome {
        CommitOutcome::NotCommitted(StorageError::new(
            StorageErrorKind::Incompatible,
            "the store is open read-only",
        ))
    }

    fn health(&self) -> Health {
        Health::Available
    }

    fn recover(&self) -> Result<Option<Head>, StorageError> {
        self.head()
    }

    fn stats(&self) -> StoreStats {
        StoreStats::default()
    }

    fn next_locator(&self) -> Result<Locator, StorageError> {
        let read = || read_counter(&self.db.begin_read()?.open_table(META)?);
        Ok(read()?)
    }

    fn collector(&self) -> Result<CollectorState, StorageError> {
        let read = || read_collector(&self.db.begin_read()?.open_table(META)?);
        Ok(read()?)
    }

    fn release_entries(&self, limit: usize) -> Result<Vec<(u64, Vec<u8>)>, StorageError> {
        let read = || release_in(&self.db.begin_read()?, limit);
        Ok(read()?)
    }

    fn dump(&self) -> Result<StoreDump, StorageError> {
        let read = || dump_in(&self.db.begin_read()?);
        Ok(read()?)
    }
}

/// Up to `limit` release-list entries in `txn`, lowest sequence first.
fn release_in(txn: &ReadTransaction, limit: usize) -> Result<Vec<(u64, Vec<u8>)>, Fault> {
    let table = txn.open_table(RELEASE)?;
    let mut out = Vec::new();
    for entry in table.iter()?.take(limit) {
        let (sequence, value) = entry?;
        out.push((sequence.value(), value.value().to_vec()));
    }
    Ok(out)
}

/// Every object, dead list and release entry in `txn`.
fn dump_in(txn: &ReadTransaction) -> Result<StoreDump, Fault> {
    let meta = txn.open_table(META)?;
    let mut dump = StoreDump {
        next_locator: read_counter(&meta)?,
        collector: read_collector(&meta)?,
        release: release_in(txn, usize::MAX)?.into_iter().collect(),
        ..StoreDump::default()
    };
    for space in object_spaces(txn)? {
        let name = object_table_name(space);
        let table = txn.open_table(object_table(&name))?;
        for entry in table.iter()? {
            let (locator, bytes) = entry?;
            dump.objects
                .insert((space, locator.value()), bytes.value().to_vec());
        }
    }
    for entry in txn.open_table(DEAD)?.iter()? {
        let (height, list) = entry?;
        dump.dead
            .insert(height.value(), collect::decode_dead_list(list.value())?);
    }
    Ok(dump)
}

/// The spaces whose object tables exist in `txn`.
pub(crate) fn object_spaces(txn: &ReadTransaction) -> Result<Vec<SpaceId>, Fault> {
    use redb::TableHandle as _;
    let mut spaces = Vec::new();
    for handle in txn.list_tables()? {
        let name = handle.name();
        let space = match name {
            "objects_catalog" => SpaceId::Catalog,
            "objects_host" => SpaceId::Host,
            _ => match name.strip_prefix("objects_ns_") {
                Some(hex) => SpaceId::Namespace(u64::from_str_radix(hex, 16).map_err(|_| {
                    Fault::new(
                        StorageErrorKind::Corrupt,
                        format!("object table {name} has no namespace id"),
                    )
                })?),
                None => continue,
            },
        };
        spaces.push(space);
    }
    Ok(spaces)
}

impl RedbStore {
    /// [`ObjectReader::read_object_bounded`] without the read trace's
    /// store-read hook, which wraps it: in this thread's read session if
    /// one is open ([`Self::session_object`]), else in a transaction of its
    /// own. The bytes are not checked here: the reader checks the canonical
    /// part against the hash the reference names.
    #[inline(never)]
    fn object_bounded(
        &self,
        space: SpaceId,
        locator: Locator,
        max_bytes: usize,
    ) -> Result<Option<Vec<u8>>, StorageError> {
        let mut timing = self.timings[0].start();
        let in_session = session::with_state(
            |reads: &SessionReads| reads.store == self.instance,
            || self.join_session(),
            |reads| self.session_object(&reads.slot, space, locator, max_bytes),
        );
        let found = match in_session {
            Some(found) => found,
            None => self.with_db(|db| fresh_object(db, space, locator, max_bytes)),
        }?;
        self.stats.object_read(space, found.as_ref().map(Vec::len));
        timing.success();
        Ok(found)
    }

    /// An object read inside a read session of this thread: from the
    /// session's transaction, begun by its first object read here.
    ///
    /// It answers what [`fresh_object`] would answer during the call. A
    /// locator names one object for as long as this handle is open (the
    /// counter only moves forward; only a lost commit, which takes a
    /// `recover` and so ends every session first, can hand a locator out
    /// again), so an object the session's transaction holds has the bytes
    /// any transaction holding it finds. The session's transaction is
    /// reused only while no commit that deleted objects has returned since
    /// it began ([`Self::removals`]), so what it holds is still stored,
    /// short of a deletion concurrent with this read. An object it does not
    /// hold (committed after it began, or absent) is read in a new
    /// transaction exactly as outside a session; if that one holds it, it
    /// replaces the session's. `docs/redb-experiment.md` has the argument.
    ///
    /// A failure ends the session's transaction (the next read begins a new
    /// one), and the read runs under the shared slot like any other, so a
    /// latched failure answers it first and `recover` and `close` wait.
    fn session_object(
        &self,
        slot: &SessionSlot,
        space: SpaceId,
        locator: Locator,
        max_bytes: usize,
    ) -> Result<Option<Vec<u8>>, StorageError> {
        self.with_slot(|db, epoch| {
            let mut state = lock(slot);
            // Read before any transaction this read begins: a deletion that
            // returns later makes the next read begin a new one.
            let removals = self.removals.load(Ordering::SeqCst);
            let read = (|| {
                let open = match &mut *state {
                    Some(open) if open.epoch == epoch && open.removals == removals => open,
                    stale => {
                        *stale = None;
                        trace::object_transaction();
                        stale.insert(SessionTxn {
                            epoch,
                            removals,
                            txn: db.begin_read()?,
                            tables: Vec::new(),
                        })
                    }
                };
                if let Some(table) = open.table(space)?
                    && let Some(value) = table.get(locator)?
                {
                    return Ok(Some(copy_bounded(value.value(), max_bytes)?));
                }
                trace::object_transaction();
                let txn = db.begin_read()?;
                let table = open_object_table(&txn, space)?;
                let found = match &table {
                    Some(table) => table
                        .get(locator)?
                        .map(|value| copy_bounded(value.value(), max_bytes))
                        .transpose()?,
                    None => None,
                };
                if found.is_some() {
                    *open = SessionTxn {
                        epoch,
                        removals,
                        txn,
                        tables: vec![(space, table)],
                    };
                }
                Ok::<_, Fault>(found)
            })();
            if read.is_err() {
                *state = None;
            }
            read
        })
    }

    /// [`VersionedStore::read_record_bounded`] without the read trace's
    /// hook (see [`Self::object_bounded`]).
    #[inline(never)]
    fn record_bounded(
        &self,
        table: Table,
        key: &[u8],
        max_bytes: usize,
    ) -> Result<Option<Vec<u8>>, StorageError> {
        let mut timing = self.timings[1].start();
        let found = self.with_db(|db| record_in(&db.begin_read()?, table, key, max_bytes))?;
        self.stats.record_read(found.as_ref().map(Vec::len));
        timing.success();
        Ok(found)
    }
}

/// Record `key` of `table` read in `txn`, at most `max_bytes` long.
fn record_in(
    txn: &ReadTransaction,
    table: Table,
    key: &[u8],
    max_bytes: usize,
) -> Result<Option<Vec<u8>>, Fault> {
    // A key that cannot have the table's shape is absent by
    // construction.
    let found = match table {
        Table::Meta => match std::str::from_utf8(key) {
            Ok(name) => txn
                .open_table(META)?
                .get(name)?
                .map(|value| copy_bounded(value.value(), max_bytes)),
            Err(_) => None,
        },
        Table::Blocks | Table::Manifests => match <[u8; 8]>::try_from(key) {
            Ok(height) => txn
                .open_table(if table == Table::Blocks {
                    BLOCKS
                } else {
                    MANIFESTS
                })?
                .get(u64::from_be_bytes(height))?
                .map(|value| copy_bounded(value.value(), max_bytes)),
            Err(_) => None,
        },
        Table::Inclusions => txn
            .open_table(INCLUSIONS)?
            .get(key)?
            .map(|value| copy_bounded(value.value(), max_bytes)),
        Table::BlockIndex => match <&[u8; 32]>::try_from(key) {
            Ok(hash) => txn
                .open_table(BLOCK_INDEX)?
                .get(hash)?
                .map(|value| copy_bounded(&value.value().to_be_bytes(), max_bytes)),
            Err(_) => None,
        },
    };
    Ok(found.transpose()?)
}

impl ObjectReader for RedbStore {
    fn read_object_bounded(
        &self,
        space: SpaceId,
        locator: Locator,
        max_bytes: usize,
    ) -> Result<Option<Vec<u8>>, StorageError> {
        let Some(started) = trace::start() else {
            return self.object_bounded(space, locator, max_bytes);
        };
        let found = self.object_bounded(space, locator, max_bytes)?;
        let bytes = found.as_ref().map_or(0, Vec::len);
        trace::store_read(started, trace::StoreRead::Object, bytes);
        Ok(found)
    }
}

impl VersionedStore for RedbStore {
    fn database_id(&self) -> DatabaseId {
        self.database_id
    }

    fn head(&self) -> Result<Option<Head>, StorageError> {
        let mut timing = self.timings[2].start();
        let head = self.with_db(|db| {
            let txn = db.begin_read()?;
            let meta = txn.open_table(META)?;
            let head = match meta.get(HEAD_KEY)? {
                Some(value) => Some(Head::decode(value.value())?),
                None => None,
            };
            Ok(head)
        })?;
        self.stats.head_read();
        timing.success();
        Ok(head)
    }

    fn read_record_bounded(
        &self,
        table: Table,
        key: &[u8],
        max_bytes: usize,
    ) -> Result<Option<Vec<u8>>, StorageError> {
        let Some(started) = trace::start() else {
            return self.record_bounded(table, key, max_bytes);
        };
        let found = self.record_bounded(table, key, max_bytes)?;
        let bytes = found.as_ref().map_or(0, Vec::len);
        trace::store_read(started, trace::StoreRead::Record, bytes);
        Ok(found)
    }

    fn commit(&self, batch: &CommitBatch) -> CommitOutcome {
        let mut timing = self.timings[3].start();
        let mut report = None;
        let mut deleted = Vec::new();
        let tracing = self.trace.is_some();
        let outcome = self.transact_block(
            batch.expected_head.is_some(),
            || batch.validate(),
            |txn| {
                let started = Instant::now();
                let staged = stage_batch(txn, batch, tracing)?;
                if staged.1.is_some() {
                    self.collect_nanos
                        .fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
                }
                report = staged.1;
                deleted = staged.2;
                Ok(staged.0)
            },
        );
        if report.is_some_and(|report| report.deleted > 0) {
            self.removals.fetch_add(1, Ordering::SeqCst);
        }
        if matches!(outcome, CommitOutcome::Committed) {
            if let Some(report) = report {
                *lock(&self.collect_report) = Some(report);
            }
            self.trace_commit(batch, &deleted);
            timing.success();
        }
        outcome
    }

    fn next_locator(&self) -> Result<Locator, StorageError> {
        self.with_db(|db| read_counter(&db.begin_read()?.open_table(META)?))
    }

    fn stage_objects(
        &self,
        first_locator: Locator,
        objects: &[(SpaceId, Locator, Vec<u8>)],
    ) -> CommitOutcome {
        self.transact(
            || validate_objects(first_locator, objects),
            |txn| stage_headless(txn, first_locator, objects),
        )
    }

    fn relabel(&self, relabel: &Relabel) -> CommitOutcome {
        let mut timing = self.timings[3].start();
        let outcome = self.transact(|| relabel.validate(), |txn| stage_relabel(txn, relabel));
        if matches!(outcome, CommitOutcome::Committed) {
            timing.success();
        }
        outcome
    }

    fn health(&self) -> Health {
        match self.failure() {
            Some(error) => Health::Failed(error),
            None => Health::Available,
        }
    }

    fn recover(&self) -> Result<Option<Head>, StorageError> {
        let mut timing = self.timings[4].start();
        // Writer first, then the slot: the same order as `commit`. Taking the
        // slot exclusively waits for every in-flight read.
        let _writer = lock(&self.writer);
        let mut slot = self.slot.write().unwrap_or_else(PoisonError::into_inner);
        // No read session keeps a transaction of the handle being replaced.
        self.end_sessions();
        // Dropping the handle closes redb; after an I/O failure redb skips
        // its clean-close writes and the reopen repairs instead.
        slot.db = None;
        let reopened = open_database(
            &self.opener,
            OpenMode::Existing,
            &self.config,
            &self.probe,
            &self.repairs,
        )
        .and_then(|(db, id, report)| {
            if id == self.database_id {
                Ok((db, report))
            } else {
                Err(StorageError::new(
                    StorageErrorKind::Incompatible,
                    format!(
                        "reopened database {id} is not this store's database {}",
                        self.database_id
                    ),
                ))
            }
        });
        match reopened {
            Ok((db, report)) => {
                slot.db = Some(db);
                slot.epoch += 1;
                // The reopened file holds durable commits only: its counter
                // may be behind what this handle handed out.
                self.undurable.store(0, Ordering::Relaxed);
                *lock(&self.last_open) = report;
                *lock(&self.collect_report) = None;
                self.set_failure(None);
            }
            Err(error) => {
                self.set_failure(Some(error.clone()));
                return Err(error);
            }
        }
        drop(slot);
        let head = self.head()?;
        self.stats.recovered();
        timing.success();
        Ok(head)
    }

    fn stats(&self) -> StoreStats {
        self.stats.snapshot(Some(self.probe.stats()))
    }

    fn collector(&self) -> Result<CollectorState, StorageError> {
        self.with_db(|db| read_collector(&db.begin_read()?.open_table(META)?))
    }

    fn collect_report(&self) -> Option<CollectReport> {
        *lock(&self.collect_report)
    }

    fn release_entries(&self, limit: usize) -> Result<Vec<(u64, Vec<u8>)>, StorageError> {
        self.with_db(|db| release_in(&db.begin_read()?, limit))
    }

    fn dump(&self) -> Result<StoreDump, StorageError> {
        self.with_db(|db| dump_in(&db.begin_read()?))
    }
}

impl RedbStore {
    /// Copies this store into a new file at `target` (which must not exist):
    /// every record, and the objects `walk` reads from this store and hands
    /// to the sink, head first (see [`crate::migrate`]). Offline: nothing
    /// may commit to this store meanwhile (the copy holds its writer lock,
    /// so `walk` must only read). A crash leaves a partial `target` and this
    /// store untouched.
    pub fn copy_retained(
        &self,
        target: &Path,
        head: u64,
        meta_overrides: &[(String, Vec<u8>)],
        walk: &mut dyn FnMut(&mut crate::CopySink<'_>) -> Result<(), StorageError>,
    ) -> Result<crate::CopyReport, StorageError> {
        crate::migrate::fresh_target(target)?;
        let _writer = lock(&self.writer);
        self.with_db(|db| {
            let dst = Database::create(target)?;
            Ok(crate::migrate::copy_into(
                db,
                &dst,
                head,
                meta_overrides,
                &mut *walk,
            )?)
        })
    }
}

/// A store's object and collection tables, counted ([`RedbStore::census`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Census {
    pub objects: u64,
    pub dead_lists: u64,
    pub dead_objects: u64,
    pub release_entries: u64,
}

impl Census {
    /// Whether `state`'s counters agree with what is stored.
    pub fn agrees(&self, state: &CollectorState) -> bool {
        (
            self.objects,
            self.dead_lists,
            self.dead_objects,
            self.release_entries,
        ) == (
            state.stored_objects,
            state.dead_lists,
            state.dead_objects,
            state.release_entries,
        )
    }
}

/// The environment variable naming a file the store appends its object
/// lifetimes to, a measurement aid read by the tools in
/// `scripts/write-order`: `I locator bytes height` for every object a
/// commit stores and `D locator height` for every object it deletes.
/// Unset or empty: nothing is recorded.
pub const TRACE_ENV: &str = "ARKIV_STATE_OBJECT_TRACE";

impl RedbStore {
    /// Appends a committed batch's stored and deleted objects to the object
    /// trace, when one is open ([`TRACE_ENV`]).
    fn trace_commit(&self, batch: &CommitBatch, deleted: &[Locator]) {
        let Some(trace) = &self.trace else {
            return;
        };
        use std::io::Write as _;
        let height = batch.new_head.height;
        let mut out = lock(trace);
        for (_, locator, bytes) in &batch.objects {
            let _ = writeln!(out, "I {locator} {} {height}", bytes.len());
        }
        for locator in deleted {
            let _ = writeln!(out, "D {locator} {height}");
        }
        let _ = out.flush();
    }
}

#[cfg(test)]
mod metrics_tests {
    use super::*;
    use crate::testing::{CrashDisk, DiskOp};

    #[test]
    fn timings_include_bounded_rejections_conflicts_and_backend_failures() {
        let disk = CrashDisk::new();
        let device = disk.clone();
        let store =
            RedbStore::with_backend(move || Ok(device.backend()), RedbConfig::with_cache_size(0))
                .unwrap();
        let head = Head {
            height: 0,
            hash: [1; 32],
        };
        let bytes = vec![42; 1024];
        let mut batch = CommitBatch::new(None, head, FIRST_LOCATOR);
        let at = batch.push_object(SpaceId::Host, bytes.clone());
        assert!(matches!(store.commit(&batch), CommitOutcome::Committed));
        assert!(matches!(
            store.commit(&batch),
            CommitOutcome::NotCommitted(_)
        ));
        assert!(store.read_object_bounded(SpaceId::Host, at, 1).is_err());
        assert_eq!(store.read_object(SpaceId::Host, at).unwrap(), Some(bytes));
        assert!(
            store
                .read_record_bounded(Table::Meta, FORMAT_KEY.as_bytes(), 0)
                .is_err()
        );
        let before = store.probe().operation_timings()[0];
        disk.fail(DiskOp::Read, 0, io::ErrorKind::Other);
        assert!(store.head().is_err());
        let after = store.probe().operation_timings()[0];
        assert_eq!(after.errors, before.errors + 1);
        assert!(after.count > before.count);
        assert_eq!(store.recover().unwrap(), Some(head));
        let timings = store.operation_timings();
        assert_eq!((timings[0].count, timings[0].errors), (2, 1));
        assert_eq!((timings[1].count, timings[1].errors), (1, 1));
        assert_eq!((timings[2].count, timings[2].errors), (2, 1));
        assert_eq!((timings[3].count, timings[3].errors), (2, 1));
        assert_eq!((timings[4].count, timings[4].errors), (1, 0));
    }

    #[test]
    fn data_stats_do_not_write_or_wait_for_writer_lock() {
        let disk = CrashDisk::new();
        let store =
            RedbStore::with_backend(move || Ok(disk.backend()), RedbConfig::default()).unwrap();
        // Holding the writer mutex would deadlock a diagnostic that uses it.
        let _writer = lock(&store.writer);
        let before = store.probe().stats();
        let stats = store.data_stats().unwrap();
        let after = store.probe().stats();
        // meta, blocks, manifests, inclusions, block_index, dead, release
        // and the catalog's and host map's object tables.
        assert_eq!(stats.tables, 9);
        // Format, database id, locator counter, collector record.
        assert_eq!(stats.entries, 4);
        assert_eq!(
            stats.stored_bytes,
            (FORMAT_KEY.len()
                + 4
                + DATABASE_ID_KEY.len()
                + 16
                + NEXT_LOCATOR_KEY.len()
                + 8
                + COLLECTOR_KEY.len()
                + CollectorState::new().encode().len()) as u64
        );
        assert!(stats.metadata_bytes > 0);
        assert!(stats.leaf_pages > 0);
        assert_eq!(after.writes, before.writes);
        assert_eq!(after.syncs, before.syncs);
    }
}

#[cfg(test)]
mod name_tests {
    use super::*;

    /// The names are on disk: they must stay the ones `format!` wrote.
    #[test]
    fn object_table_names_are_the_stored_ones() {
        assert_eq!(&*object_table_name(SpaceId::Catalog), "objects_catalog");
        assert_eq!(&*object_table_name(SpaceId::Host), "objects_host");
        for id in [0, 1, 9, 10, 0xabc, 0x1234_5678_9abc_def0, u64::MAX] {
            let name = object_table_name(SpaceId::Namespace(id));
            assert_eq!(&*name, format!("objects_ns_{id:016x}"));
            assert_eq!(name.to_string(), format!("objects_ns_{id:016x}"));
        }
    }
}

#[cfg(test)]
mod trace_tests {
    use super::*;
    use arkiv_db_storage::trace;

    #[test]
    fn reads_and_the_file_reads_below_them_are_traced_on_the_reading_thread() {
        let dir = std::env::temp_dir().join(format!("redb-read-trace-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        // No page cache: every page a read needs comes from the file.
        let store =
            RedbStore::create(dir.join("node.redb"), RedbConfig::with_cache_size(0)).unwrap();
        let bytes = vec![7; 3000];
        let mut batch = CommitBatch::new(
            None,
            Head {
                height: 0,
                hash: [1; 32],
            },
            FIRST_LOCATOR,
        );
        let id = batch.push_object(SpaceId::Host, bytes.clone());
        assert!(matches!(store.commit(&batch), CommitOutcome::Committed));
        let armed = trace::arm(64);
        let before = store.probe().stats().reads;
        assert_eq!(store.read_object(SpaceId::Host, id).unwrap(), Some(bytes));
        let format = store.read_record(Table::Meta, FORMAT_KEY.as_bytes());
        assert_eq!(format.unwrap().map(|value| value.len()), Some(4));
        let reads = store.probe().stats().reads - before;
        // Another thread's reads are not this trace's.
        std::thread::scope(|scope| {
            scope.spawn(|| store.read_object(SpaceId::Host, id).unwrap());
        });
        let traced = armed.finish();
        let counts = traced.store();
        assert_eq!((counts.object_reads, counts.object_bytes), (1, 3000));
        assert_eq!((counts.record_reads, counts.record_bytes), (1, 4));
        assert!(reads > 0);
        assert_eq!(traced.backend().reads, reads);
        assert_eq!(traced.files(), [Box::from("node.redb")]);
        assert_eq!(traced.io().len() as u64, reads);
        let listed: u64 = traced.io().iter().map(|io| io.len).sum();
        assert_eq!(listed, traced.backend().bytes);
        // Unarmed, nothing is recorded anywhere.
        assert!(trace::start().is_none());
        drop(store);
        let _ = fs::remove_dir_all(&dir);
    }
}
