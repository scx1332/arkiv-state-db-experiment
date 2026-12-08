//! Copy-migration of a store file: a new file holding every record and only
//! the objects some given snapshots reach.
//!
//! An archive keeps every object any snapshot ever reached. Deleting them in
//! place lets redb reuse the pages but never shrinks the file; copying what
//! the retained snapshots reach into a fresh file does, at the cost of one
//! walk of the live state and one write of about its size. Objects keep
//! their locators (a stored form names its children's locators, so copying
//! the bytes copies the references), and the counter is copied, so the copy
//! continues the source's numbering.
//!
//! The walk is the caller's: it knows the maps' types, which say which
//! locators of a stored form name objects of which space. It hands every
//! object it reaches to a [`CopySink`], head first: an object first reached
//! from a snapshot below the head is not part of the head, so the copy lists
//! it dead at the head's height, to be deleted once the horizon passes the
//! head. The source's dead lists and release list are not copied (what they
//! name is either gone from the copy or listed again that way), so the copy
//! collects completely from its head on, whatever the source did.

use std::time::{Duration, Instant};

use arkiv_db_storage::{
    collect::{self, COLLECTOR_KEY, CollectorState, NEXT_LOCATOR_KEY},
    versioned::{Locator, SpaceId, StorageError, StorageErrorKind},
};
use redb::{Database, Durability, ReadableTable, TableDefinition, WriteTransaction};

use crate::{
    error::Fault,
    store::{META, object_table, object_table_name},
};

const BLOCKS: TableDefinition<u64, &[u8]> = TableDefinition::new("blocks");
const MANIFESTS: TableDefinition<u64, &[u8]> = TableDefinition::new("manifests");
const INCLUSIONS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("inclusions");
const BLOCK_INDEX: TableDefinition<&[u8; 32], u64> = TableDefinition::new("block_index");
const DEAD: TableDefinition<u64, &[u8]> = TableDefinition::new("dead");
const RELEASE: TableDefinition<u64, &[u8]> = TableDefinition::new("release");

/// Bytes written per non-durable copy transaction.
const CHUNK_BYTES: usize = 64 << 20;

/// What a copy did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CopyReport {
    /// Records copied (every table but the object tables and the
    /// collection tables).
    pub records: u64,
    /// Objects the snapshots reach, copied once each.
    pub objects: u64,
    pub object_bytes: u64,
    /// Of them, objects the head does not reach: listed dead at its height.
    pub dead: u64,
    pub duration: Duration,
}

fn storage(error: impl Into<Fault>) -> StorageError {
    error.into().0
}

/// One write transaction of the copy, committed without durability when it
/// has written `CHUNK_BYTES`; the last one is durable.
struct Writer<'d> {
    db: &'d Database,
    txn: Option<WriteTransaction>,
    bytes: usize,
}

impl<'d> Writer<'d> {
    fn new(db: &'d Database) -> Self {
        Self {
            db,
            txn: None,
            bytes: 0,
        }
    }

    fn txn(&mut self) -> Result<&WriteTransaction, StorageError> {
        if self.txn.is_none() {
            let mut txn = self.db.begin_write().map_err(storage)?;
            txn.set_durability(Durability::None).map_err(storage)?;
            self.txn = Some(txn);
        }
        Ok(self.txn.as_ref().expect("begun"))
    }

    fn wrote(&mut self, bytes: usize) -> Result<(), StorageError> {
        self.bytes += bytes;
        if self.bytes >= CHUNK_BYTES {
            self.bytes = 0;
            if let Some(txn) = self.txn.take() {
                txn.commit().map_err(storage)?;
            }
        }
        Ok(())
    }

    fn finish(mut self) -> Result<(), StorageError> {
        let mut txn = match self.txn.take() {
            Some(txn) => txn,
            None => self.db.begin_write().map_err(storage)?,
        };
        txn.set_durability(Durability::Immediate).map_err(storage)?;
        txn.set_quick_repair(true);
        txn.commit().map_err(storage)
    }
}

/// Where the caller's walk puts the objects it reaches.
pub struct CopySink<'d> {
    writer: Writer<'d>,
    /// Locators copied, as a bitmap (locators are dense: one bit each).
    copied: Vec<u64>,
    /// Objects first reached from a snapshot below the head.
    dead: Vec<(SpaceId, Locator)>,
    head_done: bool,
    report: CopyReport,
}

impl CopySink<'_> {
    /// Whether `locator` was copied already.
    pub fn copied(&self, locator: Locator) -> bool {
        let (word, bit) = ((locator / 64) as usize, locator % 64);
        self.copied
            .get(word)
            .is_some_and(|word| word & (1 << bit) != 0)
    }

    /// Copies the object `bytes` stored at `locator` in `space`, unless it
    /// was copied already; returns whether it was new. A locator names one
    /// immutable subtree, so a walk that finds it copied skips what is
    /// below it.
    pub fn copy(
        &mut self,
        space: SpaceId,
        locator: Locator,
        bytes: &[u8],
    ) -> Result<bool, StorageError> {
        if self.copied(locator) {
            return Ok(false);
        }
        let (word, bit) = ((locator / 64) as usize, locator % 64);
        if self.copied.len() <= word {
            self.copied.resize(word + 1, 0);
        }
        self.copied[word] |= 1 << bit;
        let name = object_table_name(space);
        self.writer
            .txn()?
            .open_table(object_table(&name))
            .map_err(storage)?
            .insert(locator, bytes)
            .map_err(storage)?;
        self.report.objects += 1;
        self.report.object_bytes += bytes.len() as u64;
        if self.head_done {
            self.dead.push((space, locator));
        }
        self.writer.wrote(8 + bytes.len())?;
        Ok(true)
    }

    /// Called by the walk once it has reached every object of the head:
    /// from then on a new object is not part of the head.
    pub fn head_done(&mut self) {
        self.head_done = true;
    }
}

/// Copies the store file `source` (opened as `src`, offline) into the new
/// database `dst`: every record of every table, `meta` included (the
/// database id, format, head and counter stay the same), and each object
/// `walk` hands to the sink, once. `meta_overrides` replace or add metadata
/// records in the copy (a raised retention floor, say). The copy's dead
/// list at `head` names the objects the walk reached after
/// [`CopySink::head_done`].
pub(crate) fn copy_into(
    src: &Database,
    dst: &Database,
    head: u64,
    meta_overrides: &[(String, Vec<u8>)],
    walk: &mut dyn FnMut(&mut CopySink<'_>) -> Result<(), StorageError>,
) -> Result<CopyReport, StorageError> {
    use redb::ReadableDatabase as _;
    let started = Instant::now();
    let read = src.begin_read().map_err(storage)?;
    let mut sink = CopySink {
        writer: Writer::new(dst),
        copied: Vec::new(),
        dead: Vec::new(),
        head_done: false,
        report: CopyReport::default(),
    };
    let writer = &mut sink.writer;
    let mut totals = CollectorState::new();

    // Records, table by table in key order.
    {
        let meta = read.open_table(META).map_err(storage)?;
        for entry in meta.iter().map_err(storage)? {
            let (key, value) = entry.map_err(storage)?;
            let (key, value) = (key.value(), value.value());
            if key == COLLECTOR_KEY {
                totals = CollectorState::decode(value)?;
                continue;
            }
            writer
                .txn()?
                .open_table(META)
                .map_err(storage)?
                .insert(key, value)
                .map_err(storage)?;
            if key != NEXT_LOCATOR_KEY {
                sink.report.records += 1;
            }
            writer.wrote(key.len() + value.len())?;
        }
        for (key, value) in meta_overrides {
            writer
                .txn()?
                .open_table(META)
                .map_err(storage)?
                .insert(key.as_str(), value.as_slice())
                .map_err(storage)?;
        }
    }
    for definition in [BLOCKS, MANIFESTS] {
        let table = read.open_table(definition).map_err(storage)?;
        for entry in table.iter().map_err(storage)? {
            let (key, value) = entry.map_err(storage)?;
            writer
                .txn()?
                .open_table(definition)
                .map_err(storage)?
                .insert(key.value(), value.value())
                .map_err(storage)?;
            sink.report.records += 1;
            writer.wrote(8 + value.value().len())?;
        }
    }
    {
        let table = read.open_table(INCLUSIONS).map_err(storage)?;
        for entry in table.iter().map_err(storage)? {
            let (key, value) = entry.map_err(storage)?;
            writer
                .txn()?
                .open_table(INCLUSIONS)
                .map_err(storage)?
                .insert(key.value(), value.value())
                .map_err(storage)?;
            sink.report.records += 1;
            writer.wrote(key.value().len() + value.value().len())?;
        }
        let table = read.open_table(BLOCK_INDEX).map_err(storage)?;
        for entry in table.iter().map_err(storage)? {
            let (key, value) = entry.map_err(storage)?;
            writer
                .txn()?
                .open_table(BLOCK_INDEX)
                .map_err(storage)?
                .insert(key.value(), value.value())
                .map_err(storage)?;
            sink.report.records += 1;
            writer.wrote(40)?;
        }
    }
    // Every store table exists, even when empty.
    {
        let txn = writer.txn()?;
        txn.open_table(META).map_err(storage)?;
        txn.open_table(BLOCKS).map_err(storage)?;
        txn.open_table(MANIFESTS).map_err(storage)?;
        txn.open_table(INCLUSIONS).map_err(storage)?;
        txn.open_table(BLOCK_INDEX).map_err(storage)?;
        txn.open_table(DEAD).map_err(storage)?;
        txn.open_table(RELEASE).map_err(storage)?;
        for space in [SpaceId::Catalog, SpaceId::Host] {
            let name = object_table_name(space);
            txn.open_table(object_table(&name)).map_err(storage)?;
        }
    }
    drop(read);

    walk(&mut sink)?;

    let CopySink {
        mut writer,
        dead,
        report: mut copied,
        ..
    } = sink;
    // The collector's counters of the copy: its objects, its one dead
    // list; the running totals of the source.
    let collector = CollectorState {
        stored_objects: copied.objects,
        stored_bytes: copied.object_bytes,
        dead_objects: dead.len() as u64,
        dead_lists: u64::from(!dead.is_empty()),
        release_entries: 0,
        next_release: totals.next_release,
        ..totals
    };
    {
        let txn = writer.txn()?;
        if !dead.is_empty() {
            txn.open_table(DEAD)
                .map_err(storage)?
                .insert(head, collect::encode_dead_list(&dead).as_slice())
                .map_err(storage)?;
        }
        txn.open_table(META)
            .map_err(storage)?
            .insert(COLLECTOR_KEY, collector.encode().as_slice())
            .map_err(storage)?;
    }
    writer.finish()?;
    copied.dead = dead.len() as u64;
    copied.duration = started.elapsed();
    Ok(copied)
}

/// Refuses a target that exists.
pub(crate) fn fresh_target(target: &std::path::Path) -> Result<(), StorageError> {
    if target.exists() {
        return Err(StorageError::new(
            StorageErrorKind::Incompatible,
            format!("{} exists", target.display()),
        ));
    }
    Ok(())
}
