//! A measurement prototype: objects keyed by the order they are written
//! instead of by their hash (docs/proposals/2026-12-08-state-store-write-order.md).
//!
//! Switched on by `ARKIV_STATE_WRITE_ORDER=1` when a store is created or
//! opened by path ([`RedbStore::create`](crate::RedbStore::create),
//! [`RedbStore::open`](crate::RedbStore::open)); a file created with it is
//! marked and refused without it, and the other way round. It is not a
//! format to keep: it exists to measure what the file would write.
//! `ARKIV_STATE_WRITE_ORDER=dead-lists` changes the collection only: the
//! objects stay keyed by hash, as without the switch.
//!
//! - **Objects.** Each space's objects are a table `oseq_<space>` keyed by a
//!   sequence number from one counter, taken in the order the objects are
//!   written. A value is the object's bytes followed by eight zero bytes for
//!   every reference the object makes (the room a real format needs for its
//!   children's sequence numbers) and the object's length (four bytes; a real
//!   format reads it from the RLP). A commit's new objects therefore go to
//!   the end of the table, one after another.
//! - **Which number holds an object id** is a map in memory, standing in for
//!   parents that carry their children's numbers. It is rebuilt at open by
//!   reading and hashing every object.
//! - **Garbage collection** decides what to delete with the reference counts
//!   and death queue of [`arkiv_db_storage::gc`], kept in memory: they stand
//!   in for exact lists of what each commit made unreachable. What reaches
//!   the file is what such lists need: one row per height listing the
//!   sequence numbers that died there (`oseq_dead`), deleted with them once
//!   the horizon passes, and the deletions themselves. The counts are lost
//!   when the process ends: the first collecting commit after a reopen
//!   rebuilds them from the head it replaces (one scan of every object, in
//!   memory), and what that head does not reach dies then.
//!
//! With `ARKIV_STATE_WRITE_ORDER_TRACE=<file>`, every object stored and
//! deleted is logged (`I seq bytes height`, `D seq height`), so that other
//! stores can be simulated on the same lifetimes.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::File,
    hash::{BuildHasherDefault, Hasher},
    io::{BufWriter, Write as _},
    sync::{Mutex, MutexGuard, PoisonError, RwLock},
};

use alloy_primitives::keccak256;
use arkiv_db_storage::{
    gc::{DeadEntry, GcKey, GcRead, GcTables, GcWrite, QueueKey, split_key},
    versioned::{ObjectId, SpaceId, StorageError, StorageErrorKind, copy_bounded, object_conflict},
};
use redb::{
    Database, ReadOnlyTable, ReadTransaction, ReadableDatabase, ReadableTable, Table,
    TableDefinition, TableHandle, WriteTransaction,
};

use crate::{error::Fault, store::object_table_name};

/// The switch.
pub(crate) const ENV: &str = "ARKIV_STATE_WRITE_ORDER";
/// The lifetime log.
const TRACE_ENV: &str = "ARKIV_STATE_WRITE_ORDER_TRACE";
/// `meta` record of a file created in this mode.
pub(crate) const MARK_KEY: &str = "store/write_order";
/// The counter's table and key.
const COUNTER: TableDefinition<&str, u64> = TableDefinition::new("oseq_counter");
const NEXT: &str = "next";
/// What died at a height: sequence numbers, eight bytes each (in the
/// dead-lists mode, `space ‖ id` keys of 41 bytes).
const DEAD_LISTS: TableDefinition<u64, &[u8]> = TableDefinition::new("oseq_dead");
const PREFIX: &str = "oseq_";

/// What the switch asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Objects keyed by write order, collection by dead lists (`1`).
    Sequence,
    /// Objects keyed by hash as without the switch, collection by dead
    /// lists (`dead-lists`).
    Hash,
}

impl Mode {
    pub(crate) fn mark(self) -> u8 {
        match self {
            Self::Sequence => 1,
            Self::Hash => 2,
        }
    }

    pub(crate) fn from_mark(bytes: &[u8]) -> Option<Self> {
        match bytes {
            [1] => Some(Self::Sequence),
            [2] => Some(Self::Hash),
            _ => None,
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Sequence => "1",
            Self::Hash => "dead-lists",
        }
    }
}

/// What the switch asks for, if anything.
pub(crate) fn requested() -> Option<Mode> {
    match std::env::var(ENV).as_deref() {
        Ok("1") => Some(Mode::Sequence),
        Ok("dead-lists") => Some(Mode::Hash),
        _ => None,
    }
}

type HashDef<'a> = TableDefinition<'a, &'static [u8; 32], &'static [u8]>;

fn hash_definition(name: &str) -> HashDef<'_> {
    TableDefinition::new(name)
}

/// `oseq_catalog`, `oseq_host`, `oseq_ns_<16 hex digits>`.
pub(crate) fn table_name(space: SpaceId) -> String {
    let name = object_table_name(space);
    format!("{PREFIX}{}", &name["objects_".len()..])
}

fn definition(name: &str) -> TableDefinition<'_, u64, &'static [u8]> {
    TableDefinition::new(name)
}

/// A space's object table opened for reading.
pub(crate) type SeqTable = ReadOnlyTable<u64, &'static [u8]>;

/// The object table of `space` in `txn`, `None` when it does not exist.
pub(crate) fn open_read(txn: &ReadTransaction, space: SpaceId) -> Result<Option<SeqTable>, Fault> {
    match txn.open_table(definition(&table_name(space))) {
        Ok(table) => Ok(Some(table)),
        Err(redb::TableError::TableDoesNotExist(_)) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// The spaces with an object table in `txn`.
fn spaces(txn: &ReadTransaction) -> Result<Vec<SpaceId>, Fault> {
    let mut out = Vec::new();
    for handle in txn.list_tables()? {
        let name = handle.name();
        let space = match name.strip_prefix(PREFIX) {
            Some("catalog") => SpaceId::Catalog,
            Some("host") => SpaceId::Host,
            Some(rest) => match rest.strip_prefix("ns_") {
                Some(hex) if hex.len() == 16 => match u64::from_str_radix(hex, 16) {
                    Ok(n) => SpaceId::Namespace(n),
                    Err(_) => continue,
                },
                _ => continue,
            },
            None => continue,
        };
        out.push(space);
    }
    Ok(out)
}

/// The length of the RLP item `bytes` starts with.
fn item_len(bytes: &[u8]) -> Option<(usize, usize)> {
    let first = *bytes.first()?;
    let (header, body) = match first {
        0x00..=0x7f => return Some((0, 1)),
        0x80..=0xb7 => (1, usize::from(first - 0x80)),
        0xc0..=0xf7 => (1, usize::from(first - 0xc0)),
        0xb8..=0xbf | 0xf8..=0xff => {
            let width = usize::from(if first >= 0xf8 {
                first - 0xf7
            } else {
                first - 0xb7
            });
            let mut len = 0usize;
            for byte in bytes.get(1..1 + width)? {
                len = len.checked_mul(256)?.checked_add(usize::from(*byte))?;
            }
            (1 + width, len)
        }
    };
    Some((header, body))
}

/// The object a stored value starts with.
fn canonical(stored: &[u8]) -> Result<&[u8], Fault> {
    let corrupt = || Fault::new(StorageErrorKind::Corrupt, "a stored object's length");
    let split = stored.len().checked_sub(4).ok_or_else(corrupt)?;
    let len = u32::from_be_bytes(stored[split..].try_into().expect("4 bytes")) as usize;
    stored[..split].get(..len).ok_or_else(corrupt)
}

/// References an object makes, by its bytes: 32-byte strings anywhere in a
/// node (child and value hashes), and 40-byte strings that read as a
/// chunked posting (a directory root). A value object makes none.
fn references(bytes: &[u8]) -> usize {
    fn walk(mut list: &[u8], depth: u32, count: &mut usize) {
        while !list.is_empty() {
            let Some((header, body)) = item_len(list) else {
                return;
            };
            let Some(item) = list.get(..header + body) else {
                return;
            };
            if item[0] >= 0xc0 {
                if depth < 4 {
                    walk(&item[header..], depth + 1, count);
                }
            } else if body == 32 {
                *count += 1;
            } else if body == 40 && header == 1 {
                let len = u64::from_be_bytes(item[1..9].try_into().expect("8 bytes"));
                *count += usize::from(len > 7);
            }
            list = &list[header + body..];
        }
    }
    match item_len(bytes) {
        Some((header, body)) if bytes[0] >= 0xc0 && header + body <= bytes.len() => {
            let mut count = 0;
            walk(&bytes[header..header + body], 0, &mut count);
            count
        }
        _ => 0,
    }
}

/// The stored form: the object, eight zero bytes per reference, and the
/// object's length.
fn stored(bytes: &[u8]) -> Vec<u8> {
    let padded = bytes.len() + 8 * references(bytes);
    let mut out = Vec::with_capacity(padded + 4);
    out.extend_from_slice(bytes);
    out.resize(padded, 0);
    out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    out
}

/// Hashes object ids (already uniform) by their first eight bytes.
#[derive(Default)]
pub(crate) struct IdHasher(u64);

impl Hasher for IdHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        let mut word = [0u8; 8];
        let n = bytes.len().min(8);
        word[..n].copy_from_slice(&bytes[..n]);
        self.0 = self.0.rotate_left(17) ^ u64::from_le_bytes(word);
    }
}

type Ids = HashMap<ObjectId, u64, BuildHasherDefault<IdHasher>>;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One change to the GC tables, applied once the commit is durable.
enum GcOp {
    Shared(GcKey, Option<u64>),
    Dead(GcKey, Option<DeadEntry>),
    Phantom(GcKey, Option<u64>),
    Queue(QueueKey, bool),
    Release(u64, Option<GcKey>),
    Epoch(u64, Option<u64>),
    EpochCount(u64, Option<u64>),
}

/// What one write transaction changes outside the file.
#[derive(Default)]
pub(crate) struct Pending {
    next: Option<u64>,
    inserted: HashMap<(SpaceId, ObjectId), u64>,
    removed: Vec<(SpaceId, ObjectId)>,
    gc: Vec<GcOp>,
    /// Objects whose count reached zero in this commit (GC commits).
    died: HashSet<GcKey>,
    epoch: u64,
    height: u64,
    events: Vec<(bool, u64, usize)>,
}

/// The state of the prototype beside one store.
pub(crate) struct WriteOrder {
    mode: Mode,
    index: RwLock<HashMap<SpaceId, Ids>>,
    /// The GC tables of a collecting store; `None` until enabled in this
    /// process.
    pub(crate) gc: Mutex<Option<GcTables>>,
    trace: Option<Mutex<BufWriter<File>>>,
}

impl WriteOrder {
    /// The prototype beside a store whose objects are in `db` (none for a
    /// new store), with the index built by reading every object.
    pub(crate) fn load(db: &Database, mode: Mode) -> Result<Self, Fault> {
        let trace = match std::env::var(TRACE_ENV) {
            Ok(path) if !path.is_empty() => Some(Mutex::new(BufWriter::new(
                File::options().create(true).append(true).open(&path)?,
            ))),
            _ => None,
        };
        let order = Self {
            mode,
            index: RwLock::new(HashMap::new()),
            gc: Mutex::new(None),
            trace,
        };
        order.rebuild(db)?;
        Ok(order)
    }

    pub(crate) fn mode(&self) -> Mode {
        self.mode
    }

    /// Whether objects are keyed by sequence number.
    pub(crate) fn by_sequence(&self) -> bool {
        self.mode == Mode::Sequence
    }

    /// Rebuilds the index from the file.
    pub(crate) fn rebuild(&self, db: &Database) -> Result<(), Fault> {
        if !self.by_sequence() {
            return Ok(());
        }
        let txn = db.begin_read()?;
        let mut index: HashMap<SpaceId, Ids> = HashMap::new();
        for space in spaces(&txn)? {
            let ids = index.entry(space).or_default();
            if let Some(table) = open_read(&txn, space)? {
                for entry in table.iter()? {
                    let (seq, value) = entry?;
                    ids.insert(keccak256(canonical(value.value())?).0, seq.value());
                }
            }
        }
        *self.index.write().unwrap_or_else(PoisonError::into_inner) = index;
        Ok(())
    }

    /// The sequence number holding `id`, among committed objects.
    pub(crate) fn lookup(&self, space: SpaceId, id: &ObjectId) -> Option<u64> {
        self.index
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&space)
            .and_then(|ids| ids.get(id))
            .copied()
    }

    /// Every committed object, in sequence order.
    pub(crate) fn entries(&self) -> Vec<(u64, SpaceId, ObjectId)> {
        let index = self.index.read().unwrap_or_else(PoisonError::into_inner);
        let mut out: Vec<_> = index
            .iter()
            .flat_map(|(space, ids)| ids.iter().map(|(id, seq)| (*seq, *space, *id)))
            .collect();
        out.sort_unstable();
        out
    }

    /// Object `id` of `space` read in `txn`.
    pub(crate) fn read_in(
        &self,
        txn: &ReadTransaction,
        space: SpaceId,
        id: &ObjectId,
        max_bytes: usize,
    ) -> Result<Option<Vec<u8>>, Fault> {
        let Some(seq) = self.lookup(space, id) else {
            return Ok(None);
        };
        let Some(table) = open_read(txn, space)? else {
            return Ok(None);
        };
        read_table(&table, seq, max_bytes)
    }

    /// Applies a committed transaction's changes: the index, the GC tables
    /// and the lifetime log.
    pub(crate) fn committed(&self, pending: Pending) {
        {
            let mut index = self.index.write().unwrap_or_else(PoisonError::into_inner);
            for (space, id) in &pending.removed {
                if let Some(ids) = index.get_mut(space) {
                    ids.remove(id);
                }
            }
            for ((space, id), seq) in &pending.inserted {
                index.entry(*space).or_default().insert(*id, *seq);
            }
        }
        if !pending.gc.is_empty()
            && let Some(tables) = lock(&self.gc).as_mut()
        {
            for op in pending.gc {
                match op {
                    GcOp::Shared(key, count) => tables.set_shared(&key, count),
                    GcOp::Dead(key, entry) => tables.set_dead(&key, entry),
                    GcOp::Phantom(key, count) => tables.set_phantom(&key, count),
                    GcOp::Queue(key, present) => tables.set_queue(&key, present),
                    GcOp::Release(seq, key) => tables.set_release(seq, key.as_ref()),
                    GcOp::Epoch(height, epoch) => tables.set_epoch(height, epoch),
                    GcOp::EpochCount(epoch, count) => tables.set_epoch_count(epoch, count),
                }
            }
        }
        if let Some(trace) = &self.trace {
            let mut out = lock(trace);
            for (insert, seq, len) in &pending.events {
                let _ = if *insert {
                    writeln!(out, "I {seq} {len} {}", pending.height)
                } else {
                    writeln!(out, "D {seq} {}", pending.height)
                };
            }
            let _ = out.flush();
        }
    }

    /// Seeds the GC tables (see `RedbStore::gc_enable`): every object, in
    /// sequence order, read from `txn`.
    pub(crate) fn for_each_object(
        &self,
        txn: &ReadTransaction,
        mut f: impl FnMut(SpaceId, &ObjectId, &[u8]) -> Result<(), StorageError>,
    ) -> Result<(), Fault> {
        if !self.by_sequence() {
            for space in crate::gc::object_spaces(txn)? {
                let name = object_table_name(space);
                let table = txn.open_table(hash_definition(&name))?;
                for entry in table.iter()? {
                    let (id, bytes) = entry?;
                    f(space, id.value(), bytes.value())?;
                }
            }
            return Ok(());
        }
        let mut tables: BTreeMap<SpaceId, Option<SeqTable>> = BTreeMap::new();
        for (seq, space, id) in self.entries() {
            if let std::collections::btree_map::Entry::Vacant(slot) = tables.entry(space) {
                slot.insert(open_read(txn, space)?);
            }
            let Some(Some(table)) = tables.get(&space) else {
                return Err(missing(space));
            };
            let value = table.get(seq)?.ok_or_else(|| missing(space))?;
            f(space, &id, canonical(value.value())?)?;
        }
        Ok(())
    }
}

fn missing(space: SpaceId) -> Fault {
    Fault::new(
        StorageErrorKind::Corrupt,
        format!("an indexed object of {space:?} is missing"),
    )
}

/// Object `seq` of `table`, its canonical bytes at most `max_bytes` long.
pub(crate) fn read_table(
    table: &SeqTable,
    seq: u64,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>, Fault> {
    match table.get(seq)? {
        Some(value) => Ok(Some(copy_bounded(canonical(value.value())?, max_bytes)?)),
        None => Ok(None),
    }
}

/// The prototype inside one write transaction.
pub(crate) struct SeqTxn<'a, 't> {
    order: &'a WriteOrder,
    pending: &'a mut Pending,
    txn: &'t WriteTransaction,
    tables: HashMap<SpaceId, Table<'t, u64, &'static [u8]>>,
    hashed: HashMap<SpaceId, Table<'t, &'static [u8; 32], &'static [u8]>>,
}

impl<'a, 't> SeqTxn<'a, 't> {
    pub(crate) fn new(
        order: &'a WriteOrder,
        pending: &'a mut Pending,
        txn: &'t WriteTransaction,
    ) -> Self {
        Self {
            order,
            pending,
            txn,
            tables: HashMap::new(),
            hashed: HashMap::new(),
        }
    }

    fn hashed(
        &mut self,
        space: SpaceId,
    ) -> Result<&mut Table<'t, &'static [u8; 32], &'static [u8]>, Fault> {
        if !self.hashed.contains_key(&space) {
            let table = self
                .txn
                .open_table(hash_definition(&object_table_name(space)))?;
            self.hashed.insert(space, table);
        }
        Ok(self.hashed.get_mut(&space).expect("opened"))
    }

    /// The prototype's state.
    pub(crate) fn order(&self) -> &'a WriteOrder {
        self.order
    }

    /// The height the transaction commits (for the dead lists and the log).
    pub(crate) fn set_height(&mut self, height: u64) {
        self.pending.height = height;
    }

    fn table(&mut self, space: SpaceId) -> Result<&mut Table<'t, u64, &'static [u8]>, Fault> {
        if !self.tables.contains_key(&space) {
            let table = self.txn.open_table(definition(&table_name(space)))?;
            self.tables.insert(space, table);
        }
        Ok(self.tables.get_mut(&space).expect("opened"))
    }

    fn seq_of(&self, space: SpaceId, id: &ObjectId) -> Option<u64> {
        if self.pending.removed.contains(&(space, *id)) {
            return None;
        }
        self.pending
            .inserted
            .get(&(space, *id))
            .copied()
            .or_else(|| self.order.lookup(space, id))
    }

    /// The canonical bytes of a stored object.
    fn get(&mut self, space: SpaceId, id: &ObjectId) -> Result<Option<Vec<u8>>, Fault> {
        if !self.order.by_sequence() {
            let table = self.hashed(space)?;
            let found = table.get(id)?;
            return Ok(found.map(|value| value.value().to_vec()));
        }
        let Some(seq) = self.seq_of(space, id) else {
            return Ok(None);
        };
        let table = self.table(space)?;
        let found = table.get(seq)?;
        match found {
            Some(value) => Ok(Some(canonical(value.value())?.to_vec())),
            None => Err(missing(space)),
        }
    }

    /// Puts an object if absent; its length when it was stored.
    pub(crate) fn put(
        &mut self,
        space: SpaceId,
        id: &ObjectId,
        bytes: &[u8],
    ) -> Result<Option<usize>, Fault> {
        if !self.order.by_sequence() {
            return match self.get(space, id)? {
                Some(existing) if existing == bytes => Ok(None),
                Some(_) => Err(object_conflict(space, id).into()),
                None => {
                    self.hashed(space)?.insert(id, bytes)?;
                    Ok(Some(bytes.len()))
                }
            };
        }
        if self.seq_of(space, id).is_some() {
            return match self.get(space, id)? {
                Some(existing) if existing == bytes => Ok(None),
                _ => Err(object_conflict(space, id).into()),
            };
        }
        let seq = match self.pending.next {
            Some(next) => next,
            None => self
                .txn
                .open_table(COUNTER)?
                .get(NEXT)?
                .map_or(1, |value| value.value()),
        };
        self.pending.next = Some(seq + 1);
        let value = stored(bytes);
        self.table(space)?.insert(seq, value.as_slice())?;
        self.pending.inserted.insert((space, *id), seq);
        self.pending.events.push((true, seq, value.len()));
        Ok(Some(bytes.len()))
    }

    /// Removes an object; whether it was stored.
    pub(crate) fn remove(&mut self, space: SpaceId, id: &ObjectId) -> Result<bool, Fault> {
        if !self.order.by_sequence() {
            return Ok(self.hashed(space)?.remove(id)?.is_some());
        }
        let Some(seq) = self.seq_of(space, id) else {
            return Ok(false);
        };
        let removed = self.table(space)?.remove(seq)?.is_some();
        self.pending.removed.push((space, *id));
        self.pending.events.push((false, seq, 0));
        Ok(removed)
    }

    /// Writes the counter; call once, last.
    pub(crate) fn finish(mut self) -> Result<(), Fault> {
        self.tables.clear();
        self.hashed.clear();
        if let Some(next) = self.pending.next {
            self.txn.open_table(COUNTER)?.insert(NEXT, next)?;
        }
        Ok(())
    }

    /// After a GC plan was applied: records the numbers that died at this
    /// height, and deletes the lists of heights at or below `horizon`.
    pub(crate) fn dead_lists(&mut self, horizon: u64) -> Result<(), Fault> {
        let mut died: Vec<GcKey> = self.pending.died.iter().copied().collect();
        died.sort_unstable();
        let mut list: Vec<u8> = Vec::new();
        if self.order.by_sequence() {
            let mut seqs: Vec<u64> = Vec::new();
            for key in died {
                let (space, id) = split_key(&key)?;
                if let Some(seq) = self.seq_of(space, &id) {
                    seqs.push(seq);
                }
            }
            seqs.sort_unstable();
            list = seqs.iter().flat_map(|seq| seq.to_be_bytes()).collect();
        } else {
            for key in died {
                list.extend_from_slice(&key);
            }
        }
        let mut lists = self.txn.open_table(DEAD_LISTS)?;
        let mut old = Vec::new();
        for entry in lists.range(..=horizon)? {
            old.push(entry?.0.value());
        }
        for height in old {
            lists.remove(height)?;
        }
        if !list.is_empty() {
            lists.insert(self.pending.height, list.as_slice())?;
        }
        Ok(())
    }
}

/// The GC planner's view in this mode: objects in the transaction, GC
/// tables from memory, GC changes collected for after the commit.
pub(crate) struct SeqGc<'s, 'a, 't> {
    pub(crate) seq: &'s mut SeqTxn<'a, 't>,
    pub(crate) tables: &'s GcTables,
}

impl<'s, 'a, 't> SeqGc<'s, 'a, 't> {
    pub(crate) fn new(seq: &'s mut SeqTxn<'a, 't>, tables: &'s GcTables, epoch: u64) -> Self {
        seq.pending.epoch = epoch;
        Self { seq, tables }
    }
}

fn storage(fault: Fault) -> StorageError {
    fault.0
}

impl GcRead for SeqGc<'_, '_, '_> {
    fn object_matches(
        &mut self,
        space: SpaceId,
        id: &ObjectId,
        bytes: &[u8],
    ) -> Result<Option<bool>, StorageError> {
        Ok(self
            .seq
            .get(space, id)
            .map_err(storage)?
            .map(|stored| stored == bytes))
    }
    fn object(&mut self, space: SpaceId, id: &ObjectId) -> Result<Option<Vec<u8>>, StorageError> {
        self.seq.get(space, id).map_err(storage)
    }
    fn shared(&mut self, key: &GcKey) -> Result<Option<u64>, StorageError> {
        Ok(self.tables.shared.get(key).copied())
    }
    fn dead(&mut self, key: &GcKey) -> Result<Option<DeadEntry>, StorageError> {
        Ok(self.tables.dead.get(key).copied())
    }
    fn phantom(&mut self, key: &GcKey) -> Result<Option<u64>, StorageError> {
        Ok(self.tables.phantom.get(key).copied())
    }
    fn epoch_at(&mut self, height: u64) -> Result<Option<(u64, u64)>, StorageError> {
        Ok(self.tables.epoch_at(height))
    }
    fn epochs_below(&mut self, height: u64) -> Result<Vec<u64>, StorageError> {
        Ok(self.tables.epochs_below(height))
    }
    fn queue_next(&mut self, after: Option<&QueueKey>) -> Result<Option<QueueKey>, StorageError> {
        Ok(self.tables.queue_next(after))
    }
    fn release_prev(&mut self, below: u64) -> Result<Option<(u64, GcKey)>, StorageError> {
        Ok(self.tables.release_prev(below))
    }
    fn epoch_counts_through(&mut self, epoch: u64) -> Result<Vec<(u64, u64)>, StorageError> {
        Ok(self.tables.epoch_counts_through(epoch))
    }
    fn epoch_count(&mut self, epoch: u64) -> Result<Option<u64>, StorageError> {
        Ok(self.tables.epoch_counts.get(&epoch).copied())
    }
}

impl GcWrite for SeqGc<'_, '_, '_> {
    fn insert_object(
        &mut self,
        space: SpaceId,
        id: &ObjectId,
        bytes: &[u8],
    ) -> Result<(), StorageError> {
        self.seq.put(space, id, bytes).map_err(storage)?;
        Ok(())
    }
    fn remove_object(&mut self, space: SpaceId, id: &ObjectId) -> Result<(), StorageError> {
        self.seq.remove(space, id).map_err(storage)?;
        Ok(())
    }
    fn set_shared(&mut self, key: &GcKey, count: Option<u64>) -> Result<(), StorageError> {
        self.seq.pending.gc.push(GcOp::Shared(*key, count));
        Ok(())
    }
    fn set_dead(&mut self, key: &GcKey, entry: Option<DeadEntry>) -> Result<(), StorageError> {
        if let Some(entry) = entry
            && entry.epoch == self.seq.pending.epoch
        {
            self.seq.pending.died.insert(*key);
        }
        self.seq.pending.gc.push(GcOp::Dead(*key, entry));
        Ok(())
    }
    fn set_phantom(&mut self, key: &GcKey, count: Option<u64>) -> Result<(), StorageError> {
        self.seq.pending.gc.push(GcOp::Phantom(*key, count));
        Ok(())
    }
    fn set_queue(&mut self, key: &QueueKey, present: bool) -> Result<(), StorageError> {
        self.seq.pending.gc.push(GcOp::Queue(*key, present));
        Ok(())
    }
    fn set_release(&mut self, seq: u64, key: Option<&GcKey>) -> Result<(), StorageError> {
        self.seq.pending.gc.push(GcOp::Release(seq, key.copied()));
        Ok(())
    }
    fn set_epoch(&mut self, height: u64, epoch: Option<u64>) -> Result<(), StorageError> {
        self.seq.pending.gc.push(GcOp::Epoch(height, epoch));
        Ok(())
    }
    fn set_epoch_count(&mut self, epoch: u64, count: Option<u64>) -> Result<(), StorageError> {
        self.seq.pending.gc.push(GcOp::EpochCount(epoch, count));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_objects_carry_room_for_their_references() {
        // A branch-like list with two 32-byte strings and an empty slot.
        let mut node = vec![0xf8, 0x43];
        for byte in [1u8, 2] {
            node.push(0xa0);
            node.extend_from_slice(&[byte; 32]);
        }
        node.push(0x80);
        assert_eq!(references(&node), 2);
        let value = stored(&node);
        assert_eq!(value.len(), node.len() + 16 + 4);
        assert_eq!(canonical(&value).unwrap(), node.as_slice());
        // A value object (an RLP string) makes none.
        let mut string = vec![0xb8, 0x41];
        string.extend_from_slice(&[7; 65]);
        assert_eq!(references(&string), 0);
        assert_eq!(canonical(&stored(&string)).unwrap(), string.as_slice());
        // Bytes that are not RLP are stored as they are.
        assert_eq!(canonical(&stored(b"\xffabc")).unwrap(), b"\xffabc");
    }

    #[test]
    fn sequence_tables_are_named_after_their_space() {
        assert_eq!(table_name(SpaceId::Catalog), "oseq_catalog");
        assert_eq!(table_name(SpaceId::Host), "oseq_host");
        assert_eq!(
            table_name(SpaceId::Namespace(10)),
            "oseq_ns_000000000000000a"
        );
    }
}
