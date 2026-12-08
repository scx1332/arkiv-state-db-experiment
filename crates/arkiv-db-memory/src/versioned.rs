//! The volatile reference implementation of the versioned storage contract.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard},
};

use arkiv_db_storage::{
    collect::{self, CollectReport, CollectTables, CollectorState},
    versioned::{
        CommitBatch, CommitOutcome, DatabaseId, FIRST_LOCATOR, Head, Health, Locator, ObjectReader,
        Relabel, SpaceId, StatsRecorder, StorageError, StorageErrorKind, StoreDump, StoreStats,
        Table, VersionedStore, Written, copy_bounded, head_mismatch, locator_mismatch,
        record_conflict, relabel_mismatch, validate_objects,
    },
};

/// A [`VersionedStore`] held entirely in process memory.
///
/// It implements the whole contract — objects under the locator counter
/// per space, insert-only records, the head compare-and-set, collection by
/// dead lists and atomic batches — under one lock, and serves as the
/// reference the durable stores are compared with. It has no I/O failures:
/// health is always `Available`, and `recover` only returns the head.
/// Bounded reads still reject oversized values. Everything is lost when the
/// store is dropped.
#[derive(Debug)]
pub struct MemoryVersionedStore {
    id: DatabaseId,
    state: RwLock<MemoryState>,
    report: Mutex<Option<CollectReport>>,
    stats: StatsRecorder,
}

#[derive(Clone, Debug)]
struct MemoryState {
    head: Option<Head>,
    next_locator: Locator,
    objects: BTreeMap<SpaceId, BTreeMap<Locator, Arc<[u8]>>>,
    records: BTreeMap<(Table, Vec<u8>), Vec<u8>>,
    dead: BTreeMap<u64, Vec<u8>>,
    release: BTreeMap<u64, Vec<u8>>,
    collector: CollectorState,
}

impl Default for MemoryState {
    fn default() -> Self {
        Self {
            head: None,
            next_locator: FIRST_LOCATOR,
            objects: BTreeMap::new(),
            records: BTreeMap::new(),
            dead: BTreeMap::new(),
            release: BTreeMap::new(),
            collector: CollectorState::new(),
        }
    }
}

impl MemoryVersionedStore {
    /// Creates an empty store with a random [`DatabaseId`].
    pub fn new() -> Self {
        Self::with_database_id(DatabaseId::random())
    }

    /// Creates an empty store with the given identity.
    pub fn with_database_id(id: DatabaseId) -> Self {
        Self {
            id,
            state: RwLock::new(MemoryState::default()),
            report: Mutex::new(None),
            stats: StatsRecorder::new(),
        }
    }

    fn read(&self) -> RwLockReadGuard<'_, MemoryState> {
        // Every mutation is built on a copy and swapped in, so a poisoned
        // lock still guards consistent state.
        self.state.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn write(&self) -> RwLockWriteGuard<'_, MemoryState> {
        self.state.write().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Default for MemoryVersionedStore {
    fn default() -> Self {
        Self::new()
    }
}

impl ObjectReader for MemoryVersionedStore {
    fn read_object_bounded(
        &self,
        space: SpaceId,
        locator: Locator,
        max_bytes: usize,
    ) -> Result<Option<Vec<u8>>, StorageError> {
        let found = self
            .read()
            .objects
            .get(&space)
            .and_then(|objects| objects.get(&locator))
            .map(|bytes| copy_bounded(bytes, max_bytes))
            .transpose()?;
        self.stats.object_read(space, found.as_ref().map(Vec::len));
        Ok(found)
    }
}

impl VersionedStore for MemoryVersionedStore {
    fn database_id(&self) -> DatabaseId {
        self.id
    }

    fn head(&self) -> Result<Option<Head>, StorageError> {
        let head = self.read().head;
        self.stats.head_read();
        Ok(head)
    }

    fn read_record_bounded(
        &self,
        table: Table,
        key: &[u8],
        max_bytes: usize,
    ) -> Result<Option<Vec<u8>>, StorageError> {
        let found = self
            .read()
            .records
            .get(&(table, key.to_vec()))
            .map(|bytes| copy_bounded(bytes, max_bytes))
            .transpose()?;
        self.stats.record_read(found.as_ref().map(Vec::len));
        Ok(found)
    }

    fn commit(&self, batch: &CommitBatch) -> CommitOutcome {
        self.stats
            .write(self.apply(batch).map_err(CommitOutcome::NotCommitted))
    }

    fn next_locator(&self) -> Result<Locator, StorageError> {
        Ok(self.read().next_locator)
    }

    fn stage_objects(
        &self,
        first_locator: Locator,
        objects: &[(SpaceId, Locator, Vec<u8>)],
    ) -> CommitOutcome {
        // A refused staging is not counted.
        match self.apply_objects(first_locator, objects) {
            Ok(written) => self.stats.write(Ok(written)),
            Err(error) => CommitOutcome::NotCommitted(error),
        }
    }

    fn relabel(&self, relabel: &Relabel) -> CommitOutcome {
        self.stats.write(
            self.apply_relabel(relabel)
                .map_err(CommitOutcome::NotCommitted),
        )
    }

    fn health(&self) -> Health {
        Health::Available
    }

    fn recover(&self) -> Result<Option<Head>, StorageError> {
        let head = self.read().head;
        self.stats.recovered();
        Ok(head)
    }

    fn stats(&self) -> StoreStats {
        self.stats.snapshot(None)
    }

    fn collector(&self) -> Result<CollectorState, StorageError> {
        Ok(self.read().collector)
    }

    fn collect_report(&self) -> Option<CollectReport> {
        *self.report.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn release_entries(&self, limit: usize) -> Result<Vec<(u64, Vec<u8>)>, StorageError> {
        Ok(self
            .read()
            .release
            .iter()
            .take(limit)
            .map(|(sequence, entry)| (*sequence, entry.clone()))
            .collect())
    }

    fn dump(&self) -> Result<StoreDump, StorageError> {
        let state = self.read();
        let mut dump = StoreDump {
            next_locator: state.next_locator,
            collector: state.collector,
            release: state.release.clone(),
            ..StoreDump::default()
        };
        for (space, objects) in &state.objects {
            for (locator, bytes) in objects {
                dump.objects.insert((*space, *locator), bytes.to_vec());
            }
        }
        for (height, list) in &state.dead {
            dump.dead.insert(*height, collect::decode_dead_list(list)?);
        }
        Ok(dump)
    }
}

/// The collection tables of a commit, for [`collect::apply`]: the dead and
/// release lists as copies, object removals collected and applied only once
/// the whole commit succeeded.
struct Tables<'a> {
    objects: &'a BTreeMap<SpaceId, BTreeMap<Locator, Arc<[u8]>>>,
    dead: BTreeMap<u64, Vec<u8>>,
    release: BTreeMap<u64, Vec<u8>>,
    removed: BTreeSet<(SpaceId, Locator)>,
}

impl CollectTables for Tables<'_> {
    fn remove_object(
        &mut self,
        space: SpaceId,
        locator: Locator,
    ) -> Result<Option<u64>, StorageError> {
        let present = self
            .objects
            .get(&space)
            .and_then(|objects| objects.get(&locator))
            .filter(|_| !self.removed.contains(&(space, locator)))
            .map(|bytes| bytes.len() as u64);
        if present.is_some() {
            self.removed.insert((space, locator));
        }
        Ok(present)
    }

    fn first_dead_list(&mut self) -> Result<Option<(u64, Vec<u8>)>, StorageError> {
        Ok(self
            .dead
            .first_key_value()
            .map(|(height, list)| (*height, list.clone())))
    }

    fn insert_dead_list(&mut self, height: u64, list: &[u8]) -> Result<(), StorageError> {
        if self.dead.insert(height, list.to_vec()).is_some() {
            return Err(StorageError::new(
                StorageErrorKind::Corrupt,
                format!("a dead list of height {height} exists already"),
            ));
        }
        Ok(())
    }

    fn remove_dead_list(&mut self, height: u64) -> Result<(), StorageError> {
        self.dead.remove(&height);
        Ok(())
    }

    fn insert_release(&mut self, sequence: u64, entry: &[u8]) -> Result<(), StorageError> {
        self.release.insert(sequence, entry.to_vec());
        Ok(())
    }

    fn remove_release(&mut self, sequence: u64) -> Result<bool, StorageError> {
        Ok(self.release.remove(&sequence).is_some())
    }
}

impl MemoryVersionedStore {
    /// Checks the whole batch against the current state, then applies it
    /// to a copy that replaces the state only once everything succeeded.
    fn apply(&self, batch: &CommitBatch) -> Result<Written, StorageError> {
        batch.validate()?;
        let mut guard = self.write();
        let state = &mut *guard;
        if state.head != batch.expected_head {
            return Err(head_mismatch(batch.expected_head, state.head));
        }
        state.check(batch.first_locator, &batch.remove_records, &batch.records)?;
        // Collection is planned on copies of the lists; nothing changes
        // before it succeeds.
        let collected = match &batch.collect {
            None => None,
            Some(collect) => {
                let mut collector = state.collector;
                let born = batch.objects.len() as u64;
                collector.stored_objects += born;
                collector.stored_bytes += batch
                    .objects
                    .iter()
                    .map(|(_, _, bytes)| bytes.len() as u64)
                    .sum::<u64>();
                collector.born_total += born;
                let mut tables = Tables {
                    objects: &state.objects,
                    dead: state.dead.clone(),
                    release: state.release.clone(),
                    removed: BTreeSet::new(),
                };
                let report = collect::apply(
                    &mut tables,
                    &mut collector,
                    collect,
                    batch.new_head.height,
                    born,
                )?;
                Some((
                    tables.dead,
                    tables.release,
                    tables.removed,
                    collector,
                    report,
                ))
            }
        };
        let mut written = state.put(
            batch.first_locator,
            &batch.remove_records,
            &batch.objects,
            &batch.records,
        );
        if let Some((dead, release, removed, collector, report)) = collected {
            for (space, locator) in &removed {
                if let Some(objects) = state.objects.get_mut(space) {
                    objects.remove(locator);
                }
            }
            state.dead = dead;
            state.release = release;
            state.collector = collector;
            written.removed += report.deleted;
            *self.report.lock().unwrap_or_else(PoisonError::into_inner) = Some(report);
        }
        state.head = Some(batch.new_head);
        Ok(written)
    }

    /// Puts objects into a store that has no head, leaving it headless.
    fn apply_objects(
        &self,
        first_locator: Locator,
        objects: &[(SpaceId, Locator, Vec<u8>)],
    ) -> Result<Written, StorageError> {
        validate_objects(first_locator, objects)?;
        let mut guard = self.write();
        if let Some(head) = guard.head {
            return Err(StorageError::new(
                StorageErrorKind::Incompatible,
                format!(
                    "object staging refused: the store is published at {}",
                    head.height
                ),
            ));
        }
        guard.check(first_locator, &[], &[])?;
        Ok(guard.put(first_locator, &[], objects, &[]))
    }

    /// Checks the retired records and the head, then replaces them with the
    /// batch under one lock (see [`Relabel`]).
    fn apply_relabel(&self, relabel: &Relabel) -> Result<Written, StorageError> {
        relabel.validate()?;
        let mut state = self.write();
        if state.head != Some(relabel.expected_head) {
            return Err(head_mismatch(Some(relabel.expected_head), state.head));
        }
        if state.records.len() != relabel.retired.len() {
            return Err(relabel_mismatch(format!(
                "{} records, {} retired",
                state.records.len(),
                relabel.retired.len()
            )));
        }
        for (table, key, value) in &relabel.retired {
            if state.records.get(&(*table, key.clone())) != Some(value) {
                return Err(relabel_mismatch(format!("{} record differs", table.name())));
            }
        }
        let batch = &relabel.batch;
        if batch.first_locator != state.next_locator {
            return Err(locator_mismatch(batch.first_locator, state.next_locator));
        }
        state.records.clear();
        state.head = None;
        let written = state.put(batch.first_locator, &[], &batch.objects, &batch.records);
        state.head = Some(batch.new_head);
        Ok(written)
    }
}

impl MemoryState {
    /// Checks the entries against the counter and the stored records.
    fn check(
        &self,
        first_locator: Locator,
        remove_records: &[(Table, Vec<u8>)],
        records: &[(Table, Vec<u8>, Vec<u8>)],
    ) -> Result<(), StorageError> {
        if first_locator != self.next_locator {
            return Err(locator_mismatch(first_locator, self.next_locator));
        }
        let removes = |table: Table, key: &[u8]| {
            remove_records
                .iter()
                .any(|(of, removed)| *of == table && removed == key)
        };
        for (table, key, value) in records {
            if let Some(existing) = self.records.get(&(*table, key.clone()))
                && existing != value
                && !removes(*table, key)
            {
                return Err(record_conflict(*table, key));
            }
        }
        Ok(())
    }

    /// Removes `remove_records`, inserts the objects and records and
    /// advances the counter, after [`check`](Self::check); cannot fail.
    fn put(
        &mut self,
        first_locator: Locator,
        remove_records: &[(Table, Vec<u8>)],
        objects: &[(SpaceId, Locator, Vec<u8>)],
        records: &[(Table, Vec<u8>, Vec<u8>)],
    ) -> Written {
        let mut written = Written::default();
        for (table, key) in remove_records {
            written.removed += u64::from(self.records.remove(&(*table, key.clone())).is_some());
        }
        for (space, locator, bytes) in objects {
            self.objects
                .entry(*space)
                .or_default()
                .insert(*locator, bytes.as_slice().into());
            written.objects.push((*space, bytes.len()));
            self.collector.stored_objects += 1;
            self.collector.stored_bytes += bytes.len() as u64;
            self.collector.born_total += 1;
        }
        self.next_locator = first_locator + objects.len() as u64;
        for (table, key, value) in records {
            if let std::collections::btree_map::Entry::Vacant(slot) =
                self.records.entry((*table, key.clone()))
            {
                written.records += 1;
                slot.insert(value.clone());
            }
        }
        written
    }
}
