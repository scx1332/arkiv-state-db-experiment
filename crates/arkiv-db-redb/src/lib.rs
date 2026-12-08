//! A redb adapter for the versioned storage contract.
//!
//! [`RedbStore`] implements
//! [`VersionedStore`](arkiv_db_storage::versioned::VersionedStore) in one
//! redb file; `docs/redb-experiment.md` has the measurements. This crate
//! adds no engine integration: it stores the objects, records and head that
//! callers commit.
//!
//! # Layout
//!
//! | Table | Key → value | Contents |
//! | --- | --- | --- |
//! | `meta` | `&str` → bytes | `store/format` (u32 BE), `store/database_id` (16 bytes), `store/head` ([`Head::encode`](arkiv_db_storage::versioned::Head::encode)), and the caller's metadata records |
//! | `blocks` | `u64` → bytes | block records by height |
//! | `manifests` | `u64` → bytes | manifest records by height |
//! | `inclusions` | bytes → bytes | inclusion records |
//! | `block_index` | `[u8; 32]` → `u64` | block height by hash |
//! | `objects_catalog` | `[u8; 32]` → bytes | catalog objects |
//! | `objects_host` | `[u8; 32]` → bytes | host objects |
//! | `objects_ns_<16 hex digits>` | `[u8; 32]` → bytes | one table per namespace, created by its first object |
//!
//! The engine-only profile described on
//! [`Head`](arkiv_db_storage::versioned::Head) uses the same tables and
//! widths.
//!
//! # Guarantees and their mechanism
//!
//! - Every commit is one redb `WriteTransaction` covering the head check,
//!   all tables and the new head, with `Durability::Immediate` and
//!   quick repair on (two-phase commit plus a saved allocator state), so
//!   `Committed` means redb's commit returned after its final sync. The
//!   store's own initialization commit uses the same settings.
//! - With [`RedbConfig::durable_every`] above 1, `commit` calls share a
//!   durable commit: only every n-th one, [`RedbStore::checkpoint`] and
//!   [`RedbStore::close`] sync, and the ones between use redb's
//!   `Durability::None`. Readers see each commit at once; a crash leaves
//!   the store at its last durable commit, complete, with every later
//!   commit absent. redb writes the pages of such commits only to pages no
//!   durable commit uses, so the durable state is never at risk. Before
//!   its first such commit the store durably records a mark
//!   ([`RedbStore::shared_durability`]) that stays in the file: its owner
//!   must be able to redo lost commits. Initialization, relabelling,
//!   object staging and garbage-collection setup stay durable each time.
//!   After an I/O failure in this mode the lost commits make
//!   [`recover`](arkiv_db_storage::versioned::VersionedStore::recover)
//!   return an older head than the caller committed.
//! - Without quick repair ([`RedbConfig::quick_repair`] off), commits
//!   still sync twice by default ([`RedbConfig::two_phase_commit`]), and
//!   an unclean stop is followed by redb's full repair, which reads the
//!   whole file. [`RedbStore::close`] ends a process cleanly: the next
//!   open neither repairs nor loses a commit.
//! - [`RedbStore::create`] builds a new store in a temporary file
//!   ([`initialization_path`]) and renames it into place only after the
//!   initialization commit, then syncs the directory, so a crash while
//!   creating never leaves a partial file under the store's name.
//! - Historical objects are ordinary immutable entries of the current
//!   tables. The store never creates savepoints and never restores one to
//!   answer a read.
//! - Every read opens a fresh redb `ReadTransaction` and drops it before
//!   returning, so no read pins an old redb version across calls, except
//!   object reads inside a read session (`arkiv_db_storage::session`): the
//!   session's object reads on one thread share one transaction, begun by
//!   the first of them and dropped when the session ends (the node opens
//!   one per detached read). An object that transaction does not hold is
//!   read in a new transaction, as outside a session, which the session
//!   keeps if it holds the object; a commit that removed objects ends it
//!   at the session's next read, and so does a failure; `recover`, `close`
//!   and dropping the store end every session's transaction before the
//!   database handle goes. Object reads verify `keccak256(bytes) == id`
//!   ([`ObjectReader::verifies_object_hashes`](arkiv_db_storage::versioned::ObjectReader::verifies_object_hashes)
//!   is `true`), so the engine does not hash them again.
//! - Bounded object and record reads inspect the borrowed redb value guard's
//!   length before copying it into the returned buffer. An oversized value
//!   is `Corrupt`, does not count as an answered read, and does not latch
//!   the store.
//! - The redb `Database` lives in a swappable slot. Any redb I/O error
//!   (including `PreviousIo`) latches the store `Failed`; every call then
//!   returns that error until [`recover`](arkiv_db_storage::versioned::VersionedStore::recover)
//!   drops the handle, reopens the file (running redb's repair) and checks
//!   the database identity; a failed `recover` latches its own error.
//!   Errors before redb's `commit()` are `NotCommitted`; any error from
//!   `commit()` itself is `Indeterminate` and latches whatever its kind,
//!   because redb refuses further writes on that handle. Other errors (a
//!   corrupted page or object, a conflict) do not latch. The store never
//!   resolves an indeterminate commit itself.
//! - redb's page cache is set explicitly ([`RedbConfig::cache_size`],
//!   [`DEFAULT_CACHE_SIZE`] by default instead of redb's 1 GiB).
//!
//! # Backends
//!
//! Every store reads and writes through a [`CountingBackend`], so
//! [`StoreStats::backend`](arkiv_db_storage::versioned::StoreStats) reports
//! the actual backend I/O. With the `testing` feature, `testing::CrashDisk`
//! is a simulated device with a power-loss and torn-write model, fault
//! injection and a space quota, for [`RedbStore::with_backend`].

mod counting;
mod error;
mod gc;
mod metrics;
mod migrate;
mod store;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
mod write_order;

#[doc(hidden)]
pub use write_order::Mode as WriteOrderMode;

pub use counting::{CountingBackend, IoProbe};
pub use metrics::{
    DURATION_BUCKETS_NANOSECONDS, OperationTiming, OperationTimingSnapshot, TimingGuard,
};
pub use migrate::{CopyReport, copy_reachable};
pub use store::{
    DEFAULT_CACHE_SIZE, DataStats, LayoutStats, OpenReport, ReadOnlyStore, RedbConfig, RedbStore,
    STORE_FORMAT_VERSION, TableLayout, initialization_path, read_only_head,
};
