//! The versioned storage contract for durable engine state and block history.
//!
//! Durable block production needs more than a mutable map whose failed
//! writes leave it unchanged. This module defines the contract:
//!
//! - **Immutable objects** under [`Locator`]s, grouped in [`SpaceId`]s (the
//!   namespace catalog, host state, and one space per namespace). A
//!   locator is a number from one counter per store, taken in the order
//!   commits write their objects; a batch's objects take the next ones, so
//!   a commit's objects are appended together. A space is one physical
//!   table in a disk store, so the objects of one namespace never share a
//!   B-tree with another namespace's. Objects are not shared or
//!   deduplicated: what a commit makes unreachable is listed by its writer
//!   and deleted by the store once no reader can open a snapshot that
//!   holds it ([`crate::collect`]).
//! - **Records** in five fixed [`Table`]s (metadata, blocks, manifests,
//!   inclusion identities, block index), insert-only under
//!   [`VersionedStore::commit`] except for explicit removals named by the
//!   batch ([`CommitBatch::remove_records`]), which expire history.
//! - **One durable head** ([`Head`]), moved by a compare-and-set together
//!   with every object and record of the same [`CommitBatch`], atomically.
//! - **Three commit outcomes** ([`CommitOutcome`]): committed and durable,
//!   definitely not committed, or indeterminate. An indeterminate outcome is
//!   never resolved by the store itself; the caller reconciles it from durable
//!   state after [`VersionedStore::recover`] (see [`reconcile`]).
//! - **Explicit health.** An I/O failure, an indeterminate commit or a failed
//!   recovery can leave a disk handle unusable. Such a store reports
//!   [`Health::Failed`] and answers every call with the failure, never with
//!   "absent", until [`VersionedStore::recover`] succeeds.
//!
//! Storage failures are availability errors. They must never be read as a
//! missing record, an empty result or a deterministic user rejection.
//!
//! [`VersionedStore`] states the rules, including the two operations beside
//! `commit`: [`stage_objects`](VersionedStore::stage_objects) and
//! [`relabel`](VersionedStore::relabel), the only one that removes records.
//!
//! This module uses only the standard library. It does not hash: an object's
//! bytes are its stored form (canonical bytes and the locators of what it
//! references), which the reader checks against the hash the referencing
//! object names.

use std::{
    collections::BTreeMap,
    fmt::{self, Write as _},
    sync::{Arc, Mutex, MutexGuard},
};

use crate::collect::{Collect, CollectReport, CollectorState};

/// The stable identity of one durable database.
///
/// Chosen at random when the database is initialized and stored in its
/// metadata, so caches and handles can tell two databases apart even when
/// their chains are identical. It is not part of any logical hash.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DatabaseId(pub [u8; 16]);

impl DatabaseId {
    /// Returns a fresh identity from the operating system's random source.
    ///
    /// Reads `/dev/urandom` where it exists. Elsewhere, or if the read fails,
    /// it falls back to the standard library's randomly keyed hasher mixed
    /// with the time and process id, which is unique in practice but not a
    /// cryptographic random source.
    pub fn random() -> Self {
        let mut bytes = [0u8; 16];
        if read_urandom(&mut bytes).is_err() || bytes == [0u8; 16] {
            bytes = fallback_random();
        }
        Self(bytes)
    }
}

impl fmt::Display for DatabaseId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in self.0 {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

fn read_urandom(out: &mut [u8]) -> std::io::Result<()> {
    use std::io::Read;
    std::fs::File::open("/dev/urandom")?.read_exact(out)
}

fn fallback_random() -> [u8; 16] {
    use std::{
        collections::hash_map::RandomState,
        hash::{BuildHasher, Hasher},
        time::{SystemTime, UNIX_EPOCH},
    };
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    let mut out = [0u8; 16];
    for (index, chunk) in out.chunks_mut(8).enumerate() {
        let mut hasher = RandomState::new().build_hasher();
        hasher.write_u128(nanos);
        hasher.write_u32(std::process::id());
        hasher.write_usize(index);
        chunk.copy_from_slice(&hasher.finish().to_be_bytes());
    }
    out
}

/// An object space: one group of objects (the catalog, the host map, or one namespace).
///
/// A durable store keeps each space in its own physical table, so reading
/// one namespace's objects never searches a structure that holds another
/// namespace's objects. Spaces order as `Catalog < Host < Namespace(0) <
/// Namespace(1) < …`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SpaceId {
    /// The namespace catalog (directory) shared by every namespace.
    Catalog,
    /// Host-owned state, such as the expiry schedule.
    Host,
    /// The objects of one namespace, by its ordinal id.
    Namespace(u64),
}

/// The content address of an object: `keccak256` of its canonical bytes.
/// Stores do not key objects by it; references and checks do.
pub type ObjectId = [u8; 32];

/// Where an object is stored: a number from the store's counter, never
/// reused while the head moves forward. Zero is not a locator.
pub type Locator = u64;

/// The locator of a fresh store's first object.
pub const FIRST_LOCATOR: Locator = 1;

/// The durable head: the sequence and identity of the last committed item.
///
/// The node profile uses a block height and block hash. The engine-only
/// profile uses a snapshot sequence and a domain-separated manifest digest;
/// these are not protocol block identities. A profile is identified by the
/// caller's immutable metadata and must never be silently reinterpreted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Head {
    /// Block height, or snapshot sequence in the engine-only profile.
    pub height: u64,
    /// Block hash, or manifest digest in the engine-only profile.
    pub hash: [u8; 32],
}

impl Head {
    /// Length of [`Head::encode`]: an 8-byte height and a 32-byte hash.
    pub const ENCODED_LEN: usize = 40;

    /// Encodes the head as `height (u64 big-endian) ‖ hash`, the form a disk
    /// store keeps in its metadata.
    pub fn encode(&self) -> [u8; Self::ENCODED_LEN] {
        let mut out = [0u8; Self::ENCODED_LEN];
        out[..8].copy_from_slice(&self.height.to_be_bytes());
        out[8..].copy_from_slice(&self.hash);
        out
    }

    /// Decodes [`Head::encode`]'s form; any other length is `Corrupt`.
    pub fn decode(bytes: &[u8]) -> Result<Self, StorageError> {
        if bytes.len() != Self::ENCODED_LEN {
            return Err(StorageError::new(
                StorageErrorKind::Corrupt,
                format!("stored head has {} bytes, expected 40", bytes.len()),
            ));
        }
        let mut height = [0u8; 8];
        height.copy_from_slice(&bytes[..8]);
        let mut hash = [0u8; 32];
        hash.copy_from_slice(&bytes[8..]);
        Ok(Self {
            height: u64::from_be_bytes(height),
            hash,
        })
    }
}

/// The record tables. Every table is insert-only.
///
/// Keys and values follow a fixed shape per table, checked by
/// [`Table::check_record`] before a commit touches the store:
///
/// | Table | Key | Value |
/// | --- | --- | --- |
/// | `Meta` | UTF-8 name, 1–64 bytes, not starting with `store/` | any bytes |
/// | `Blocks` | height, 8 bytes big-endian ([`height_key`]) | any bytes |
/// | `Manifests` | height, 8 bytes big-endian | any bytes |
/// | `Inclusions` | 1–256 bytes | any bytes |
/// | `BlockIndex` | block hash, 32 bytes | height, 8 bytes big-endian |
///
/// In the engine-only profile, manifest keys are snapshot sequences and
/// `BlockIndex` maps manifest digest to snapshot sequence. These retain
/// the same widths. The profile never uses a state root as a unique commit
/// identity, since distinct publications can have the same state.
///
/// Metadata names starting with [`RESERVED_META_PREFIX`] belong to the store
/// itself (its format version, database id and head) and can be read but not
/// written through a batch.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Table {
    /// Database metadata: genesis identity, format and protocol versions.
    Meta,
    /// Encoded blocks by height.
    Blocks,
    /// Engine manifests (state header and roots) by height.
    Manifests,
    /// Request inclusion records by request identity.
    Inclusions,
    /// Block height by block hash.
    BlockIndex,
}

/// Metadata names with this prefix are owned by the store implementation.
pub const RESERVED_META_PREFIX: &str = "store/";

/// Returns the record key of a height in [`Table::Blocks`] and
/// [`Table::Manifests`] (and the value shape of [`Table::BlockIndex`]).
pub const fn height_key(height: u64) -> [u8; 8] {
    height.to_be_bytes()
}

impl Table {
    /// Every table, in order.
    pub const ALL: [Table; 5] = [
        Table::Meta,
        Table::Blocks,
        Table::Manifests,
        Table::Inclusions,
        Table::BlockIndex,
    ];

    /// A short lowercase name for diagnostics.
    pub const fn name(self) -> &'static str {
        match self {
            Table::Meta => "meta",
            Table::Blocks => "blocks",
            Table::Manifests => "manifests",
            Table::Inclusions => "inclusions",
            Table::BlockIndex => "block_index",
        }
    }

    /// Checks that `key` and `value` have this table's shape (see the table
    /// above) and that a metadata name is not reserved.
    ///
    /// A violation is [`StorageErrorKind::Incompatible`]: the record cannot
    /// be stored in this table's format.
    pub fn check_record(self, key: &[u8], value: &[u8]) -> Result<(), StorageError> {
        let fault = |what: &str| {
            Err(StorageError::new(
                StorageErrorKind::Incompatible,
                format!("{} record: {what}", self.name()),
            ))
        };
        match self {
            Table::Meta => {
                let Ok(name) = std::str::from_utf8(key) else {
                    return fault("name is not UTF-8");
                };
                if name.is_empty() || name.len() > 64 {
                    return fault("name must have 1 to 64 bytes");
                }
                if name.starts_with(RESERVED_META_PREFIX) {
                    return fault("name uses the store's reserved prefix");
                }
            }
            Table::Blocks | Table::Manifests => {
                if key.len() != 8 {
                    return fault("key must be an 8-byte height");
                }
            }
            Table::Inclusions => {
                if key.is_empty() || key.len() > 256 {
                    return fault("key must have 1 to 256 bytes");
                }
            }
            Table::BlockIndex => {
                if key.len() != 32 {
                    return fault("key must be a 32-byte block hash");
                }
                if value.len() != 8 {
                    return fault("value must be an 8-byte height");
                }
            }
        }
        Ok(())
    }
}

/// Everything one block commits, applied atomically or not at all.
///
/// The batch applies only if the store's current head equals
/// `expected_head` (`None`: the store has no head yet) and its locator
/// counter equals `first_locator`. It then inserts every object under its
/// locator, inserts every record, applies `collect`, sets the head to
/// `new_head` and the counter past the batch's objects. A batch must
/// advance the head: `new_head.height` is greater than the expected head's
/// height. This keeps a head from ever returning to an earlier value, which
/// [`reconcile`] relies on.
///
/// The objects take consecutive locators from `first_locator`, in order;
/// a batch whose objects name other locators is malformed. Duplicate records
/// inside a batch follow the same rules as duplicates against committed
/// state: identical entries are idempotent, different values under one key
/// are a conflict.
///
/// A batch may also remove records (history expiry). Removals apply before
/// insertions, in the same atomic transaction: removing an absent record is
/// a no-op, and a record both removed and inserted is replaced. Objects
/// leave only through collection.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CommitBatch {
    /// The head this batch builds on; `None` for the first commit.
    pub expected_head: Option<Head>,
    /// The head after this batch.
    pub new_head: Head,
    /// The store's locator counter before this batch: the first object's
    /// locator.
    pub first_locator: Locator,
    /// Objects to insert: space, locator (`first_locator`, then each one
    /// more) and stored form.
    pub objects: Vec<(SpaceId, Locator, Vec<u8>)>,
    /// Records to insert.
    pub records: Vec<(Table, Vec<u8>, Vec<u8>)>,
    /// Records to remove before the insertions.
    pub remove_records: Vec<(Table, Vec<u8>)>,
    /// What left the head and what to delete; `None` keeps every object.
    pub collect: Option<Collect>,
}

impl CommitBatch {
    /// Creates a batch with no objects or records whose objects would start
    /// at `first_locator`.
    pub const fn new(expected_head: Option<Head>, new_head: Head, first_locator: Locator) -> Self {
        Self {
            expected_head,
            new_head,
            first_locator,
            objects: Vec::new(),
            records: Vec::new(),
            remove_records: Vec::new(),
            collect: None,
        }
    }

    /// Adds a record removal and returns the batch for chaining.
    pub fn remove_record(&mut self, table: Table, key: impl Into<Vec<u8>>) -> &mut Self {
        self.remove_records.push((table, key.into()));
        self
    }

    /// Whether the batch removes `(table, key)`.
    pub fn removes_record(&self, table: Table, key: &[u8]) -> bool {
        self.remove_records
            .iter()
            .any(|(of, removed)| *of == table && removed == key)
    }

    /// Adds an object under the next locator and returns it.
    pub fn push_object(&mut self, space: SpaceId, bytes: Vec<u8>) -> Locator {
        let locator = self.next_locator();
        self.objects.push((space, locator, bytes));
        locator
    }

    /// The locator counter after this batch.
    pub fn next_locator(&self) -> Locator {
        self.first_locator + self.objects.len() as u64
    }

    /// Adds a record and returns the batch for chaining.
    pub fn put_record(
        &mut self,
        table: Table,
        key: impl Into<Vec<u8>>,
        value: impl Into<Vec<u8>>,
    ) -> &mut Self {
        self.records.push((table, key.into(), value.into()));
        self
    }

    /// The object and record bytes the batch carries (locators, stored
    /// forms, keys and values), excluding the head and collection. Used to
    /// report write amplification.
    pub fn logical_bytes(&self) -> u64 {
        let objects: usize = self
            .objects
            .iter()
            .map(|(_, _, bytes)| 8 + bytes.len())
            .sum();
        let records: usize = self
            .records
            .iter()
            .map(|(_, key, value)| key.len() + value.len())
            .sum();
        (objects + records) as u64
    }

    /// Checks everything that can be decided without the store's contents:
    /// the head advances, the objects take consecutive locators from the
    /// first, every record has its table's shape, and no two entries of
    /// the batch conflict.
    ///
    /// Stores call this before touching their state, so a malformed batch is
    /// `NotCommitted` with nothing applied.
    pub fn validate(&self) -> Result<(), StorageError> {
        if let Some(expected) = self.expected_head
            && self.new_head.height <= expected.height
        {
            return Err(StorageError::new(
                StorageErrorKind::Incompatible,
                format!(
                    "new head height {} does not advance expected head height {}",
                    self.new_head.height, expected.height
                ),
            ));
        }
        validate_objects(self.first_locator, &self.objects)?;
        for (table, key) in &self.remove_records {
            if *table == Table::Meta && key.starts_with(RESERVED_META_PREFIX.as_bytes()) {
                return Err(StorageError::new(
                    StorageErrorKind::Incompatible,
                    "meta record removal uses the store's reserved prefix",
                ));
            }
        }
        let mut records: BTreeMap<(Table, &[u8]), &[u8]> = BTreeMap::new();
        for (table, key, value) in &self.records {
            table.check_record(key, value)?;
            if *records.entry((*table, key)).or_insert(value) != value.as_slice() {
                return Err(record_conflict(*table, key));
            }
        }
        if let Some(collect) = &self.collect {
            let mut dead = std::collections::BTreeSet::new();
            for entry in &collect.dead {
                if entry.1 == 0 || entry.1 >= self.first_locator || !dead.insert(*entry) {
                    return Err(StorageError::new(
                        StorageErrorKind::Incompatible,
                        format!(
                            "dead list entry {:?} at {} is not a stored object listed once",
                            entry.0, entry.1
                        ),
                    ));
                }
            }
        }
        Ok(())
    }
}

/// Checks that `objects` take consecutive locators from `first` (zero is
/// not a locator): the object half of [`CommitBatch::validate`].
pub fn validate_objects(
    first: Locator,
    objects: &[(SpaceId, Locator, Vec<u8>)],
) -> Result<(), StorageError> {
    if first == 0 {
        return Err(StorageError::new(
            StorageErrorKind::Incompatible,
            "locator zero is not a locator",
        ));
    }
    for (index, (space, locator, _)) in objects.iter().enumerate() {
        if *locator != first + index as u64 {
            return Err(StorageError::new(
                StorageErrorKind::Incompatible,
                format!(
                    "object {index} of the batch in {space:?} is at locator {locator}, not {}",
                    first + index as u64
                ),
            ));
        }
    }
    Ok(())
}

/// The `Conflict` error for a batch whose first locator is not the store's
/// counter.
pub fn locator_mismatch(expected: Locator, actual: Locator) -> StorageError {
    StorageError::new(
        StorageErrorKind::Conflict,
        format!("batch starts at locator {expected}, the store's counter is {actual}"),
    )
}

/// A one-time relabelling of a private store ([`VersionedStore::relabel`]).
///
/// It replaces every record and the head of a store and keeps its objects
/// and locator counter. The store must have exactly `expected_head` and
/// hold exactly the `retired` records, byte for byte, besides the store's
/// own metadata. All of them are removed, and `batch` is then applied as
/// the store's first commit: its `expected_head` is `None`, its objects
/// continue the counter and its records are inserted into the emptied
/// tables. A relabelling batch collects nothing.
///
/// This is the only operation that removes records or gives a head a value
/// that does not advance. It lets a privately built store become a database
/// of another profile without copying its objects. It must never be applied
/// to a store whose publication anything else has served or relied on.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Relabel {
    /// The head the store must have now.
    pub expected_head: Head,
    /// Every record the store holds now, with its exact value.
    pub retired: Vec<(Table, Vec<u8>, Vec<u8>)>,
    /// The publication that replaces them; a first commit.
    pub batch: CommitBatch,
}

impl Relabel {
    /// Checks everything that can be decided without the store's contents:
    /// the batch is a valid first commit and the retired records have their
    /// tables' shapes, each key once.
    pub fn validate(&self) -> Result<(), StorageError> {
        if self.batch.expected_head.is_some() {
            return Err(StorageError::new(
                StorageErrorKind::Incompatible,
                "a relabelling batch must be a first commit",
            ));
        }
        self.batch.validate()?;
        if self.batch.collect.is_some() {
            return Err(StorageError::new(
                StorageErrorKind::Incompatible,
                "a relabelling batch collects nothing",
            ));
        }
        let mut keys = std::collections::BTreeSet::new();
        for (table, key, value) in &self.retired {
            table.check_record(key, value)?;
            if !keys.insert((*table, key.as_slice())) {
                return Err(StorageError::new(
                    StorageErrorKind::Incompatible,
                    format!("{} record {} retired twice", table.name(), hex_prefix(key)),
                ));
            }
        }
        Ok(())
    }
}

/// The `Incompatible` error for a store whose records are not exactly the
/// ones a [`Relabel`] retires.
pub fn relabel_mismatch(detail: impl fmt::Display) -> StorageError {
    StorageError::new(
        StorageErrorKind::Incompatible,
        format!("store does not hold exactly the relabelled publication: {detail}"),
    )
}

/// Copies a stored value a backend still borrows, after checking its length
/// against a bounded read's limit ([`ObjectReader::read_object_bounded`]).
pub fn copy_bounded(bytes: &[u8], max_bytes: usize) -> Result<Vec<u8>, StorageError> {
    if bytes.len() > max_bytes {
        return Err(StorageError::new(
            StorageErrorKind::Corrupt,
            format!(
                "stored value has {} bytes, exceeds read limit {max_bytes}",
                bytes.len()
            ),
        ));
    }
    Ok(bytes.to_vec())
}

/// The `Conflict` error for an object stored where one already is.
pub fn object_conflict(space: SpaceId, locator: Locator) -> StorageError {
    StorageError::new(
        StorageErrorKind::Conflict,
        format!("locator {locator} in {space:?} already holds an object"),
    )
}

/// The `Conflict` error for a different value under one record key.
pub fn record_conflict(table: Table, key: &[u8]) -> StorageError {
    StorageError::new(
        StorageErrorKind::Conflict,
        format!(
            "{} record {} already holds a different value",
            table.name(),
            hex_prefix(key)
        ),
    )
}

/// The `HeadMismatch` error for a failed compare-and-set.
pub fn head_mismatch(expected: Option<Head>, actual: Option<Head>) -> StorageError {
    StorageError::new(
        StorageErrorKind::HeadMismatch,
        format!(
            "expected head {}, store head is {}",
            describe_head(expected),
            describe_head(actual)
        ),
    )
}

fn missing_object(space: SpaceId, locator: Locator) -> StorageError {
    StorageError::new(
        StorageErrorKind::Missing,
        format!("referenced object at locator {locator} is absent from {space:?}"),
    )
}

fn describe_head(head: Option<Head>) -> String {
    match head {
        None => "none".to_owned(),
        Some(head) => format!("{}@{}", head.height, hex_prefix(&head.hash)),
    }
}

fn hex_prefix(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(18);
    for byte in bytes.iter().take(8) {
        let _ = write!(out, "{byte:02x}");
    }
    if bytes.len() > 8 {
        out.push('…');
    }
    out
}

/// The result of [`VersionedStore::commit`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommitOutcome {
    /// The whole batch is applied and durable, and the head is the batch's
    /// new head.
    Committed,
    /// Nothing from the batch was applied: the head check, a conflict, a
    /// malformed batch, a failed store or an error before the storage
    /// transaction started to commit.
    NotCommitted(StorageError),
    /// The storage transaction failed while committing: the batch may or may
    /// not be durable, but it is never partially applied. The caller must
    /// reconcile from durable state (see [`reconcile`]) and must not execute
    /// the block again.
    Indeterminate(StorageError),
}

/// Whether a store can serve calls.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Health {
    /// Calls are served.
    Available,
    /// A failure latched: every call returns this error until
    /// [`VersionedStore::recover`] succeeds.
    Failed(StorageError),
}

/// What went wrong in a storage call.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum StorageErrorKind {
    /// An I/O error of the medium, or a handle latched by an earlier one.
    Io,
    /// The medium is out of space or quota.
    Full,
    /// Stored bytes are damaged: a checksum or content-hash mismatch, or a
    /// structure that cannot be decoded.
    Corrupt,
    /// A durable item the caller relies on is absent: an object a committed
    /// structure references, or the database itself.
    Missing,
    /// The store's head is not the batch's expected head.
    HeadMismatch,
    /// Different bytes under an existing object id or record key.
    Conflict,
    /// A format, version or shape this store does not accept.
    Incompatible,
    /// Another writer holds the database.
    Locked,
    /// The store is closed.
    Closed,
}

/// A storage failure: its kind and a human-readable detail.
///
/// The detail is diagnostic text only. It never enters a logical hash, a
/// receipt or a block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StorageError {
    /// The failure class callers act on.
    pub kind: StorageErrorKind,
    /// Diagnostic text.
    pub detail: String,
}

impl StorageError {
    pub fn new(kind: StorageErrorKind, detail: impl Into<String>) -> Self {
        Self {
            kind,
            detail: detail.into(),
        }
    }
}

impl fmt::Display for StorageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.detail)
    }
}

impl std::error::Error for StorageError {}

/// Fallible reads of committed immutable objects.
///
/// This is the only access lazy engine structures need: a reference stored
/// in a committed structure names an object's locator, loaded on demand
/// from its space.
pub trait ObjectReader: Send + Sync {
    /// Returns the stored form committed at `locator` in `space`, or `None`
    /// if no committed object in that space has this locator.
    ///
    /// `Ok(None)` is an authoritative answer about committed state; a store
    /// that cannot answer returns an error instead. Objects in other spaces
    /// are never consulted. The store does not check the bytes: the reader
    /// checks the canonical part against the hash the reference names.
    fn read_object(
        &self,
        space: SpaceId,
        locator: Locator,
    ) -> Result<Option<Vec<u8>>, StorageError> {
        self.read_object_bounded(space, locator, usize::MAX)
    }

    /// Reads an object only if its stored length is at most `max_bytes`.
    ///
    /// Implementations check the stored value's length **before** copying
    /// it into the returned buffer or decoding it. An oversized value is
    /// [`StorageErrorKind::Corrupt`], not absence or a truncated answer. The
    /// limit is inclusive; zero permits an empty value. This bounds the
    /// value copy, not the backend's page-cache or I/O buffers. Successful
    /// and absent reads have the ordinary read's counter and failure
    /// semantics; an oversized value is a failed read.
    ///
    /// Reading first and checking the allocated `Vec` later does not
    /// satisfy the contract. Wrappers must forward this method.
    fn read_object_bounded(
        &self,
        space: SpaceId,
        locator: Locator,
        max_bytes: usize,
    ) -> Result<Option<Vec<u8>>, StorageError>;

    /// Loads an object that a committed structure references: absence is
    /// [`StorageErrorKind::Missing`], never `None`.
    fn load_object(&self, space: SpaceId, locator: Locator) -> Result<Vec<u8>, StorageError> {
        self.read_object(space, locator)?
            .ok_or_else(|| missing_object(space, locator))
    }

    /// The bounded counterpart of [`load_object`](Self::load_object).
    ///
    /// Preserves size/read errors and reports an absent referenced object
    /// as [`StorageErrorKind::Missing`].
    fn load_object_bounded(
        &self,
        space: SpaceId,
        locator: Locator,
        max_bytes: usize,
    ) -> Result<Vec<u8>, StorageError> {
        self.read_object_bounded(space, locator, max_bytes)?
            .ok_or_else(|| missing_object(space, locator))
    }
}

/// A store of immutable objects, insert-only records and one durable head.
///
/// # Semantics
///
/// - [`commit`](Self::commit) is atomic: after `Committed` the whole batch
///   is durable and readable; after `NotCommitted` nothing of it was applied;
///   after `Indeterminate` either all or nothing of it is durable, and which
///   one is decided only by reading durable state after
///   [`recover`](Self::recover).
/// - Objects are inserted under the locators the batch names, which must
///   continue the store's counter ([`next_locator`](Self::next_locator)):
///   a batch that starts elsewhere is `Conflict` and `NotCommitted`, as a
///   batch built on another head is `HeadMismatch`. The counter advances
///   with the head; a locator is never handed out twice while the head
///   moves forward.
/// - Records are insert-only: an identical record is idempotent, a different
///   value is `Conflict`. Records leave only through a batch's explicit
///   removals ([`CommitBatch::remove_records`]) or [`relabel`](Self::relabel);
///   objects only through collection ([`CommitBatch::collect`]): a dead
///   list is deleted, objects and all, by the first commit whose horizon is
///   at or above its height.
/// - [`stage_objects`](Self::stage_objects) puts objects into a store that
///   has no head yet, outside any commit.
/// - The head changes only by compare-and-set; a mismatch is
///   `NotCommitted(HeadMismatch)` with nothing applied.
/// - A store may enter [`Health::Failed`] after an `Io`, `Full` or `Corrupt`
///   failure of any call, after any `Indeterminate` commit whatever its
///   kind, and after a failed `recover`. From then on **every** call, reads
///   included, returns the latched error — never `None`, never an empty
///   answer — until `recover` succeeds. A failed `recover` latches its own
///   error in place of the earlier one. `recover` waits for in-flight calls,
///   is idempotent and may be retried after it fails. Which of these
///   failures latch is up to the store.
/// - A referenced object that is absent is `Missing`
///   ([`ObjectReader::load_object`]); a stored object whose bytes do not hash
///   to its id is `Corrupt`.
///
/// Reads may run concurrently with each other and with a commit; they see
/// either the state before the commit or after it.
pub trait VersionedStore: ObjectReader {
    /// The database's stable identity.
    fn database_id(&self) -> DatabaseId;

    /// The durable head, or `None` before the first commit.
    fn head(&self) -> Result<Option<Head>, StorageError>;

    /// Returns the committed record under `key` in `table`, or `None`.
    fn read_record(&self, table: Table, key: &[u8]) -> Result<Option<Vec<u8>>, StorageError> {
        self.read_record_bounded(table, key, usize::MAX)
    }

    /// Reads a record only if its stored value is at most `max_bytes`.
    ///
    /// The record counterpart of [`ObjectReader::read_object_bounded`], in
    /// every table: same inclusive limit on the value, `Corrupt` when
    /// exceeded, same counter rules.
    fn read_record_bounded(
        &self,
        table: Table,
        key: &[u8],
        max_bytes: usize,
    ) -> Result<Option<Vec<u8>>, StorageError>;

    /// Applies a batch atomically against the expected head and locator
    /// counter.
    fn commit(&self, batch: &CommitBatch) -> CommitOutcome;

    /// The locator the next object gets: one above every locator handed
    /// out ([`FIRST_LOCATOR`] for a store that has stored nothing).
    fn next_locator(&self) -> Result<Locator, StorageError>;

    /// Durably stores objects in an unpublished, headless store, at
    /// consecutive locators from `first_locator`, which must be the
    /// counter; advances it. Rejects a published store. Retrying a staging
    /// that was applied is refused by the counter. No records or head are
    /// published. Callers must bound the supplied batch.
    fn stage_objects(
        &self,
        _first_locator: Locator,
        _objects: &[(SpaceId, Locator, Vec<u8>)],
    ) -> CommitOutcome {
        CommitOutcome::NotCommitted(StorageError::new(
            StorageErrorKind::Incompatible,
            "headless object staging unsupported",
        ))
    }

    /// Atomically replaces every record and the head of a private store and
    /// keeps its objects and counter (see [`Relabel`]). The outcomes mean
    /// what they mean for [`commit`](Self::commit); `NotCommitted` leaves
    /// the store as it was. Stores that cannot relabel refuse.
    fn relabel(&self, _relabel: &Relabel) -> CommitOutcome {
        CommitOutcome::NotCommitted(StorageError::new(
            StorageErrorKind::Incompatible,
            "store relabelling unsupported",
        ))
    }

    /// Whether calls are served or a failure has latched.
    fn health(&self) -> Health;

    /// Drops any live handle, reopens the durable state (running the medium's
    /// crash repair if needed) and returns the durable head.
    ///
    /// Clears a latched failure on success. On failure the store may be left
    /// [`Health::Failed`] with the returned error (a disk store has no handle
    /// until a later `recover` succeeds). It waits for in-flight calls to
    /// finish, is idempotent, and can be retried after an error. A store
    /// whose undurable commits were lost returns an older head and counter:
    /// the locators those commits used are handed out again, so nothing a
    /// caller derived from them may be trusted afterwards.
    fn recover(&self) -> Result<Option<Head>, StorageError>;

    /// Physical and logical counters since the store was created (see
    /// [`StoreStats`]). Never fails.
    fn stats(&self) -> StoreStats;

    /// The object and collection counters, kept by the commits themselves:
    /// reading them walks nothing.
    fn collector(&self) -> Result<CollectorState, StorageError>;

    /// The figures of the last collecting commit of this handle, if any.
    fn collect_report(&self) -> Option<CollectReport> {
        None
    }

    /// Up to `limit` release-list entries, lowest sequence first.
    fn release_entries(&self, limit: usize) -> Result<Vec<(u64, Vec<u8>)>, StorageError>;

    /// Every object, dead list and release entry, for verifiers. Reads the
    /// whole store: tests and small stores.
    fn dump(&self) -> Result<StoreDump, StorageError>;
}

/// Everything a store holds besides its records and head, for verifiers
/// ([`VersionedStore::dump`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StoreDump {
    /// Every object by space and locator.
    pub objects: BTreeMap<(SpaceId, Locator), Vec<u8>>,
    /// Every dead list by height.
    pub dead: BTreeMap<u64, Vec<(SpaceId, Locator)>>,
    /// Every release-list entry by sequence.
    pub release: BTreeMap<u64, Vec<u8>>,
    /// The counter.
    pub next_locator: Locator,
    pub collector: CollectorState,
}

macro_rules! forward_to_pointee {
    ($($pointer:ident),+) => {$(
        impl<T: ObjectReader + ?Sized> ObjectReader for $pointer<T> {
            fn read_object(
                &self,
                space: SpaceId,
                locator: Locator,
            ) -> Result<Option<Vec<u8>>, StorageError> {
                (**self).read_object(space, locator)
            }
            fn read_object_bounded(
                &self,
                space: SpaceId,
                locator: Locator,
                max_bytes: usize,
            ) -> Result<Option<Vec<u8>>, StorageError> {
                (**self).read_object_bounded(space, locator, max_bytes)
            }
        }

        impl<T: VersionedStore + ?Sized> VersionedStore for $pointer<T> {
            fn database_id(&self) -> DatabaseId {
                (**self).database_id()
            }
            fn head(&self) -> Result<Option<Head>, StorageError> {
                (**self).head()
            }
            fn read_record(
                &self,
                table: Table,
                key: &[u8],
            ) -> Result<Option<Vec<u8>>, StorageError> {
                (**self).read_record(table, key)
            }
            fn read_record_bounded(
                &self,
                table: Table,
                key: &[u8],
                max_bytes: usize,
            ) -> Result<Option<Vec<u8>>, StorageError> {
                (**self).read_record_bounded(table, key, max_bytes)
            }
            fn commit(&self, batch: &CommitBatch) -> CommitOutcome {
                (**self).commit(batch)
            }
            fn next_locator(&self) -> Result<Locator, StorageError> {
                (**self).next_locator()
            }
            fn stage_objects(
                &self,
                first_locator: Locator,
                objects: &[(SpaceId, Locator, Vec<u8>)],
            ) -> CommitOutcome {
                (**self).stage_objects(first_locator, objects)
            }
            fn relabel(&self, relabel: &Relabel) -> CommitOutcome {
                (**self).relabel(relabel)
            }
            fn health(&self) -> Health {
                (**self).health()
            }
            fn recover(&self) -> Result<Option<Head>, StorageError> {
                (**self).recover()
            }
            fn stats(&self) -> StoreStats {
                (**self).stats()
            }
            fn collector(&self) -> Result<CollectorState, StorageError> {
                (**self).collector()
            }
            fn collect_report(&self) -> Option<CollectReport> {
                (**self).collect_report()
            }
            fn release_entries(&self, limit: usize) -> Result<Vec<(u64, Vec<u8>)>, StorageError> {
                (**self).release_entries(limit)
            }
            fn dump(&self) -> Result<StoreDump, StorageError> {
                (**self).dump()
            }
        }
    )+};
}

forward_to_pointee!(Arc, Box);

/// The result of [`reconcile`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reconciliation {
    /// The durable head is the batch's new head and every record of the batch
    /// is stored with identical bytes: the batch committed.
    Committed,
    /// The durable head is still the batch's expected head: the batch did
    /// not commit and may be retried unchanged.
    NotCommitted,
    /// Durable state matches neither: another head, or the new head with
    /// different records. The caller must stop writing.
    Diverged {
        /// The durable head found.
        head: Option<Head>,
    },
}

/// Decides from durable state whether `batch` committed, after an
/// `Indeterminate` outcome or a lost acknowledgement.
///
/// Calls [`VersionedStore::recover`] first, so a latched handle is replaced
/// and the answer is read through a fresh handle rather than from state the
/// failed handle kept. Records are compared byte for byte; objects are not
/// read back, because a commit applies them in the same atomic transaction
/// as the head and records. Because a batch always advances the head height,
/// a head equal to the expected head proves the batch is absent. The store
/// never calls this itself.
///
/// # Durability after a failed sync
///
/// A fresh handle still reads through the operating system's page cache.
/// When the indeterminate outcome came from a failed sync, the bytes read
/// back may never have reached the medium: after an `fsync` error, Linux can
/// mark the unwritten pages clean, so they keep serving reads but a later
/// sync does not write them. `Committed` then means "committed as far as the
/// operating system reports", not "durable". A caller that must acknowledge
/// only durable blocks needs more than this answer after a sync failure (for
/// example, stopping until the data is reread from the medium after the page
/// cache is dropped).
pub fn reconcile<S: VersionedStore + ?Sized>(
    store: &S,
    batch: &CommitBatch,
) -> Result<Reconciliation, StorageError> {
    let head = store.recover()?;
    if head == Some(batch.new_head) {
        for (table, key, value) in &batch.records {
            if store.read_record(*table, key)?.as_deref() != Some(value.as_slice()) {
                return Ok(Reconciliation::Diverged { head });
            }
        }
        Ok(Reconciliation::Committed)
    } else if head == batch.expected_head {
        Ok(Reconciliation::NotCommitted)
    } else {
        Ok(Reconciliation::Diverged { head })
    }
}

/// Counters for one object space.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SpaceStats {
    /// `read_object` calls that returned an answer (present or absent).
    pub reads: u64,
    /// Of those, the calls that found an object.
    pub hits: u64,
    /// Object bytes returned.
    pub read_bytes: u64,
    /// Objects newly stored by committed batches (idempotent repeats excluded).
    pub objects_written: u64,
    /// Bytes of those objects.
    pub bytes_written: u64,
}

/// Backend I/O counters, where the store can observe its medium.
///
/// These are physical measurements of one process's calls into the storage
/// medium (for redb: its `StorageBackend`), below every cache the store
/// keeps. They are non-canonical and never enter charges or hashes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BackendStats {
    /// Read calls.
    pub reads: u64,
    /// Bytes read.
    pub read_bytes: u64,
    /// Write calls.
    pub writes: u64,
    /// Bytes written.
    pub write_bytes: u64,
    /// Durability barriers (`fsync`/`fdatasync` equivalents).
    pub syncs: u64,
    /// Length changes.
    pub set_lens: u64,
}

impl BackendStats {
    /// Field-wise difference `self − earlier`, saturating at zero.
    pub fn since(&self, earlier: &Self) -> Self {
        Self {
            reads: self.reads.saturating_sub(earlier.reads),
            read_bytes: self.read_bytes.saturating_sub(earlier.read_bytes),
            writes: self.writes.saturating_sub(earlier.writes),
            write_bytes: self.write_bytes.saturating_sub(earlier.write_bytes),
            syncs: self.syncs.saturating_sub(earlier.syncs),
            set_lens: self.set_lens.saturating_sub(earlier.set_lens),
        }
    }
}

/// Logical and physical counters of a store.
///
/// Logical counters count calls through this contract; `backend` counts the
/// medium's I/O when the store can observe it. All counters are
/// measurements: they are never part of canonical charges.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StoreStats {
    /// Object reads and writes per space; spaces never touched are absent.
    pub spaces: BTreeMap<SpaceId, SpaceStats>,
    /// `read_record` calls that returned an answer.
    pub record_reads: u64,
    /// Record bytes returned.
    pub record_read_bytes: u64,
    /// `head` calls that returned an answer.
    pub head_reads: u64,
    /// Records newly stored by committed batches.
    pub records_written: u64,
    /// Records and objects removed by committed batches (history expiry).
    pub removed: u64,
    /// Commits that returned `Committed`.
    pub committed: u64,
    /// Commits that returned `NotCommitted`.
    pub not_committed: u64,
    /// Commits that returned `Indeterminate`.
    pub indeterminate: u64,
    /// Successful `recover` calls.
    pub recoveries: u64,
    /// Backend I/O, when known.
    pub backend: Option<BackendStats>,
}

impl StoreStats {
    /// The counters of one space (zero if it was never touched).
    pub fn space(&self, space: SpaceId) -> SpaceStats {
        self.spaces.get(&space).copied().unwrap_or_default()
    }

    /// Object reads summed over every space.
    pub fn object_reads(&self) -> u64 {
        self.spaces.values().map(|space| space.reads).sum()
    }

    /// Field-wise difference `self − earlier`, saturating at zero; spaces
    /// with no activity in between are omitted.
    pub fn since(&self, earlier: &Self) -> Self {
        let mut spaces = BTreeMap::new();
        for (space, now) in &self.spaces {
            let before = earlier.space(*space);
            let delta = SpaceStats {
                reads: now.reads.saturating_sub(before.reads),
                hits: now.hits.saturating_sub(before.hits),
                read_bytes: now.read_bytes.saturating_sub(before.read_bytes),
                objects_written: now.objects_written.saturating_sub(before.objects_written),
                bytes_written: now.bytes_written.saturating_sub(before.bytes_written),
            };
            if delta != SpaceStats::default() {
                spaces.insert(*space, delta);
            }
        }
        Self {
            spaces,
            record_reads: self.record_reads.saturating_sub(earlier.record_reads),
            record_read_bytes: self
                .record_read_bytes
                .saturating_sub(earlier.record_read_bytes),
            head_reads: self.head_reads.saturating_sub(earlier.head_reads),
            records_written: self.records_written.saturating_sub(earlier.records_written),
            removed: self.removed.saturating_sub(earlier.removed),
            committed: self.committed.saturating_sub(earlier.committed),
            not_committed: self.not_committed.saturating_sub(earlier.not_committed),
            indeterminate: self.indeterminate.saturating_sub(earlier.indeterminate),
            recoveries: self.recoveries.saturating_sub(earlier.recoveries),
            backend: match (self.backend, earlier.backend) {
                (Some(now), Some(before)) => Some(now.since(&before)),
                (now, _) => now,
            },
        }
    }
}

/// What an applied write newly stored: each object's space and byte length,
/// and the number of records.
#[derive(Debug, Default)]
pub struct Written {
    pub objects: Vec<(SpaceId, usize)>,
    pub records: u64,
    /// Records and objects the write removed (present before it).
    pub removed: u64,
}

/// Shared bookkeeping for [`StoreStats`], for store implementations.
///
/// Every method takes a short internal lock; counters are updated only after
/// the call they describe has an answer.
#[derive(Debug, Default)]
pub struct StatsRecorder {
    stats: Mutex<StoreStats>,
}

impl StatsRecorder {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, StoreStats> {
        // Counters stay meaningful even if a panicking thread held the lock.
        self.stats
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Records an answered object read: `Some(len)` if found.
    pub fn object_read(&self, space: SpaceId, found: Option<usize>) {
        let mut stats = self.lock();
        let entry = stats.spaces.entry(space).or_default();
        entry.reads += 1;
        if let Some(len) = found {
            entry.hits += 1;
            entry.read_bytes += len as u64;
        }
    }

    /// Records an answered record read: `Some(len)` if found.
    pub fn record_read(&self, found: Option<usize>) {
        let mut stats = self.lock();
        stats.record_reads += 1;
        if let Some(len) = found {
            stats.record_read_bytes += len as u64;
        }
    }

    /// Records an answered head read.
    pub fn head_read(&self) {
        self.lock().head_reads += 1;
    }

    /// Counts a write and returns its outcome: `Ok` is `Committed` with
    /// what the write newly stored, `Err` is any other outcome.
    pub fn write(&self, result: Result<Written, CommitOutcome>) -> CommitOutcome {
        let mut stats = self.lock();
        let written = match result {
            Ok(written) => written,
            Err(outcome) => {
                match outcome {
                    CommitOutcome::Committed => stats.committed += 1,
                    CommitOutcome::NotCommitted(_) => stats.not_committed += 1,
                    CommitOutcome::Indeterminate(_) => stats.indeterminate += 1,
                }
                return outcome;
            }
        };
        stats.committed += 1;
        stats.records_written += written.records;
        stats.removed += written.removed;
        for (space, len) in written.objects {
            let entry = stats.spaces.entry(space).or_default();
            entry.objects_written += 1;
            entry.bytes_written += len as u64;
        }
        CommitOutcome::Committed
    }

    /// Records a successful recovery.
    pub fn recovered(&self) {
        self.lock().recoveries += 1;
    }

    /// Returns the counters, with the given backend counters attached.
    pub fn snapshot(&self, backend: Option<BackendStats>) -> StoreStats {
        let mut stats = self.lock().clone();
        stats.backend = backend;
        stats
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn head(height: u64, tag: u8) -> Head {
        Head {
            height,
            hash: [tag; 32],
        }
    }

    #[test]
    fn head_encoding_round_trips_and_rejects_other_lengths() {
        let value = Head {
            height: 0x0102_0304_0506_0708,
            hash: [0xab; 32],
        };
        let bytes = value.encode();
        assert_eq!(&bytes[..8], &[1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(&bytes[8..], &[0xab; 32]);
        assert_eq!(Head::decode(&bytes), Ok(value));
        assert_eq!(
            Head::decode(&bytes[..39]).unwrap_err().kind,
            StorageErrorKind::Corrupt
        );
    }

    #[test]
    fn record_shapes_are_checked_per_table() {
        let ok = |table: Table, key: &[u8], value: &[u8]| table.check_record(key, value).is_ok();
        assert!(ok(Table::Meta, b"genesis_hash", b""));
        assert!(!ok(Table::Meta, b"", b""));
        assert!(!ok(Table::Meta, &[0xff], b""));
        assert!(!ok(Table::Meta, &[b'a'; 65], b""));
        assert!(!ok(Table::Meta, b"store/head", b""));
        assert!(ok(Table::Blocks, &height_key(7), b"block"));
        assert!(!ok(Table::Blocks, &[0; 7], b"block"));
        assert!(!ok(Table::Manifests, &[0; 9], b"m"));
        assert!(ok(Table::Inclusions, &[1; 256], b""));
        assert!(!ok(Table::Inclusions, &[], b""));
        assert!(!ok(Table::Inclusions, &[1; 257], b""));
        assert!(ok(Table::BlockIndex, &[3; 32], &height_key(3)));
        assert!(!ok(Table::BlockIndex, &[3; 31], &height_key(3)));
        assert!(!ok(Table::BlockIndex, &[3; 32], &[0; 4]));
    }

    #[test]
    fn validate_rejects_non_advancing_heads_and_batch_conflicts() {
        assert!(CommitBatch::new(None, head(0, 1), 1).validate().is_ok());
        let same = CommitBatch::new(Some(head(4, 1)), head(4, 2), 1);
        assert_eq!(
            same.validate().unwrap_err().kind,
            StorageErrorKind::Incompatible
        );
        let back = CommitBatch::new(Some(head(4, 1)), head(3, 2), 1);
        assert_eq!(
            back.validate().unwrap_err().kind,
            StorageErrorKind::Incompatible
        );

        let mut dup = CommitBatch::new(None, head(0, 1), 5);
        assert_eq!(dup.push_object(SpaceId::Host, vec![1]), 5);
        assert_eq!(dup.push_object(SpaceId::Catalog, vec![1]), 6);
        dup.put_record(Table::Blocks, height_key(0), b"b".to_vec())
            .put_record(Table::Blocks, height_key(0), b"b".to_vec());
        assert!(dup.validate().is_ok());
        assert_eq!(dup.next_locator(), 7);

        let mut repeat = dup.clone();
        repeat.objects.push((SpaceId::Host, 6, vec![9]));
        assert_eq!(
            repeat.validate().unwrap_err().kind,
            StorageErrorKind::Incompatible
        );
        let mut zero = dup.clone();
        zero.first_locator = 0;
        assert_eq!(
            zero.validate().unwrap_err().kind,
            StorageErrorKind::Incompatible
        );
        let mut conflict = dup;
        conflict.put_record(Table::Blocks, height_key(0), b"c".to_vec());
        assert_eq!(
            conflict.validate().unwrap_err().kind,
            StorageErrorKind::Conflict
        );
    }

    #[test]
    fn relabel_validation_requires_a_first_commit_and_distinct_retired_records() {
        let mut relabel = Relabel {
            expected_head: head(0, 1),
            retired: vec![
                (Table::Meta, b"engine/profile".to_vec(), b"a".to_vec()),
                (Table::Manifests, height_key(0).to_vec(), b"m".to_vec()),
            ],
            batch: CommitBatch::new(None, head(0, 2), 1),
        };
        assert!(relabel.validate().is_ok());
        let mut later = relabel.clone();
        later.batch.expected_head = Some(head(0, 1));
        later.batch.new_head = head(1, 2);
        assert_eq!(
            later.validate().unwrap_err().kind,
            StorageErrorKind::Incompatible
        );
        let mut twice = relabel.clone();
        twice
            .retired
            .push((Table::Meta, b"engine/profile".to_vec(), b"a".to_vec()));
        assert_eq!(
            twice.validate().unwrap_err().kind,
            StorageErrorKind::Incompatible
        );
        let mut reserved = relabel.clone();
        reserved
            .retired
            .push((Table::Meta, b"store/head".to_vec(), Vec::new()));
        assert!(reserved.validate().is_err());
        relabel
            .batch
            .put_record(Table::Blocks, height_key(0), b"one".to_vec())
            .put_record(Table::Blocks, height_key(0), b"two".to_vec());
        assert_eq!(
            relabel.validate().unwrap_err().kind,
            StorageErrorKind::Conflict
        );
    }

    #[test]
    fn stats_differences_saturate_and_drop_idle_spaces() {
        let recorder = StatsRecorder::new();
        recorder.object_read(SpaceId::Namespace(1), Some(10));
        recorder.object_read(SpaceId::Catalog, None);
        let before = recorder.snapshot(None);
        recorder.object_read(SpaceId::Namespace(1), Some(5));
        recorder.record_read(Some(3));
        let after = recorder.snapshot(None);
        let delta = after.since(&before);
        assert_eq!(delta.spaces.len(), 1);
        assert_eq!(
            delta.space(SpaceId::Namespace(1)),
            SpaceStats {
                reads: 1,
                hits: 1,
                read_bytes: 5,
                objects_written: 0,
                bytes_written: 0,
            }
        );
        assert_eq!(delta.record_reads, 1);
        assert_eq!(delta.record_read_bytes, 3);
        assert_eq!(before.since(&after).object_reads(), 0);
    }

    #[test]
    fn database_id_displays_as_lowercase_hex() {
        assert_eq!(DatabaseId([0xa5; 16]).to_string(), "a5".repeat(16));
    }
}
