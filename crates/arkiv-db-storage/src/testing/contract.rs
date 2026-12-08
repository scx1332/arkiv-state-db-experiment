//! The behavioural suite every [`VersionedStore`] implementation runs.
//!
//! Each public function is one case. A store crate instantiates all of them
//! as `#[test]`s with [`versioned_store_contract!`](crate::versioned_store_contract),
//! passing a [`StoreFactory`]. The expected answers are written into the
//! cases (a store must return exactly the bytes it was given, the head and
//! counter it was told, and the outcomes the contract defines); nothing is
//! predicted by calling another store.
//!
//! Cases whose names start with `faulty_` wrap the factory's store in a
//! [`FaultyStore`] and check the failure contract: latching, reconciliation
//! of indeterminate commits, lost acknowledgements, disk full, scoped read
//! faults and retryable recovery. A factory whose store is already a
//! `FaultyStore` runs only the other cases, which shows that an unarmed
//! wrapper changes nothing.

use std::sync::Arc;

use crate::{
    collect::{Collect, CollectorState},
    testing::{CommitFault, DiskFull, FaultyStore, ReadScope},
    versioned::{
        CommitBatch, CommitOutcome, FIRST_LOCATOR, Head, Health, Locator, ObjectReader,
        Reconciliation, Relabel, SpaceId, StorageErrorKind, Table, VersionedStore, height_key,
        reconcile,
    },
};

/// A store under test and, for durable stores, a way to reopen it.
pub struct TestStore {
    /// The store, freshly created and empty.
    pub store: Box<dyn VersionedStore>,
    /// Opens the same durable state again. The caller drops `store` (and
    /// every other handle) first. `None` for volatile stores. It may own the
    /// storage's resources (such as a directory), so callers keep it alive as
    /// long as any store handle.
    pub reopen: Option<Box<dyn Fn() -> Box<dyn VersionedStore>>>,
}

/// Creates the stores a contract run uses.
pub trait StoreFactory {
    /// A fresh, empty store.
    fn create(&self) -> TestStore;
}

/// Generates one `#[test]` per contract case for a [`StoreFactory`] value.
///
/// ```text
/// mod memory_contract {
///     arkiv_db_storage::versioned_store_contract!(super::MemoryFactory);
/// }
/// ```
///
/// `versioned_store_contract!(@base factory)` leaves out the `faulty_*`
/// cases, for a factory whose store is already a `FaultyStore`.
#[macro_export]
macro_rules! versioned_store_contract {
    ($factory:expr) => {
        $crate::versioned_store_contract!(@base $factory);
        $crate::versioned_store_contract!(@cases $factory;
            faulty_latching_fails_every_call_until_recover,
            faulty_latching_kinds_follow_the_redb_rule,
            faulty_not_committed_applies_nothing,
            faulty_indeterminate_applied_reconciles_committed,
            faulty_indeterminate_not_applied_retries_once,
            faulty_ack_lost_keeps_store_available,
            faulty_space_read_faults_are_scoped,
            faulty_bounded_reads_preserve_faults,
            faulty_disk_full_then_retry_commits_once,
            faulty_failed_recovery_is_retryable,
            faulty_stage_and_relabel_take_commit_faults,
            faulty_overrides_replace_single_read_answers,
            faulty_skips_precede_faults_and_the_hook_sees_object_reads,
        );
    };
    (@base $factory:expr) => {
        $crate::versioned_store_contract!(@cases $factory;
            empty_store_answers_absent,
            first_commit_stores_everything,
            head_compare_and_set,
            locator_counter_compare_and_set,
            object_spaces_are_separate,
            records_are_insert_only,
            batch_duplicates,
            malformed_batches_are_not_committed,
            empty_batch_advances_head,
            retry_after_commit_is_rejected,
            reconcile_distinguishes_outcomes,
            history_stays_readable,
            reopen_preserves_state,
            stats_count_reads_per_space,
            concurrent_reads_during_commits,
            bounded_reads_enforce_lengths,
            bounded_reads_preserve_counters,
            recover_is_idempotent,
            stage_objects_is_headless_and_refuses_a_published_store,
            relabel_replaces_exactly_the_retired_records,
            removals_expire_records_atomically,
            dead_lists_are_deleted_at_the_horizon_and_not_before,
            deletion_takes_whole_lists_and_keeps_up,
            release_entries_stay_until_popped,
            collection_is_atomic_with_the_commit,
            collector_counts_follow_the_commits,
        );
    };
    (@cases $factory:expr; $($case:ident),* $(,)?) => {
        $(
            #[test]
            fn $case() {
                $crate::testing::contract::$case(&$factory);
            }
        )*
    };
}

/// A deterministic head for `height`, distinct per height and `fork`.
fn head(height: u64, fork: u8) -> Head {
    let mut hash = [fork; 32];
    hash[..8].copy_from_slice(&height.to_be_bytes());
    Head { height, hash }
}

/// A deterministic object of about `len` bytes for `tag` and `n`.
fn object(tag: &str, n: u64, len: usize) -> Vec<u8> {
    let mut bytes = format!("{tag}:{n}:").into_bytes();
    let mut filler = n.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    while bytes.len() < len {
        filler ^= filler << 13;
        filler ^= filler >> 7;
        filler ^= filler << 17;
        bytes.push(filler as u8);
    }
    bytes
}

fn committed(outcome: CommitOutcome) {
    assert_eq!(outcome, CommitOutcome::Committed);
}

fn not_committed(outcome: CommitOutcome, kind: StorageErrorKind) {
    match outcome {
        CommitOutcome::NotCommitted(error) => assert_eq!(error.kind, kind, "{error}"),
        other => panic!("expected NotCommitted({kind:?}), got {other:?}"),
    }
}

fn indeterminate(outcome: CommitOutcome, kind: StorageErrorKind) {
    match outcome {
        CommitOutcome::Indeterminate(error) => assert_eq!(error.kind, kind, "{error}"),
        other => panic!("expected Indeterminate({kind:?}), got {other:?}"),
    }
}

fn read(store: &dyn VersionedStore, space: SpaceId, locator: Locator) -> Option<Vec<u8>> {
    store.read_object(space, locator).expect("read_object")
}

fn record(store: &dyn VersionedStore, table: Table, key: &[u8]) -> Option<Vec<u8>> {
    store.read_record(table, key).expect("read_record")
}

fn next(store: &dyn VersionedStore) -> Locator {
    store.next_locator().expect("next_locator")
}

/// A batch at `height` on `parent` with one block, manifest and index record
/// and `objects` objects in namespace 1, from locator `first`.
fn block_batch_at(parent: Option<Head>, height: u64, first: Locator, objects: u64) -> CommitBatch {
    let new = head(height, 1);
    let mut batch = CommitBatch::new(parent, new, first);
    for n in 0..objects {
        batch.push_object(
            SpaceId::Namespace(1),
            object(&format!("h{height}"), n, 40 + (n as usize % 7) * 30),
        );
    }
    batch
        .put_record(
            Table::Blocks,
            height_key(height),
            format!("block {height}").into_bytes(),
        )
        .put_record(
            Table::Manifests,
            height_key(height),
            format!("manifest {height}").into_bytes(),
        )
        .put_record(Table::BlockIndex, new.hash, height_key(height));
    batch
}

/// [`block_batch_at`] from the store's counter.
fn block_batch(
    store: &dyn VersionedStore,
    parent: Option<Head>,
    height: u64,
    objects: u64,
) -> CommitBatch {
    block_batch_at(parent, height, next(store), objects)
}

/// Every read on an empty store answers "absent" (`load_object`: `Missing`),
/// the counter is at the first locator, and the store is healthy.
pub fn empty_store_answers_absent(factory: &dyn StoreFactory) {
    let test = factory.create();
    let store = test.store.as_ref();
    assert_eq!(store.head().unwrap(), None);
    assert_eq!(store.health(), Health::Available);
    assert_eq!(next(store), FIRST_LOCATOR);
    for space in [
        SpaceId::Catalog,
        SpaceId::Host,
        SpaceId::Namespace(0),
        SpaceId::Namespace(u64::MAX),
    ] {
        assert_eq!(read(store, space, 7), None);
    }
    let error = store.load_object(SpaceId::Namespace(8), 3).unwrap_err();
    assert_eq!(error.kind, StorageErrorKind::Missing);
    for table in Table::ALL {
        let key: &[u8] = match table {
            Table::Meta => b"genesis_hash",
            Table::BlockIndex => &[1; 32],
            Table::Inclusions => b"request",
            Table::Blocks | Table::Manifests => &[0; 8],
        };
        assert_eq!(record(store, table, key), None);
    }
    assert_eq!(store.collector().unwrap(), CollectorState::new());
    assert!(store.release_entries(10).unwrap().is_empty());
    assert_eq!(store.database_id(), store.database_id());
    assert_eq!(store.recover().unwrap(), None);
    assert_eq!(store.health(), Health::Available);
}

/// The first commit (no expected head) stores objects in every kind of space
/// under consecutive locators, records in every table and the head.
pub fn first_commit_stores_everything(factory: &dyn StoreFactory) {
    let test = factory.create();
    let store = test.store.as_ref();
    let genesis = head(0, 1);
    let mut batch = CommitBatch::new(None, genesis, FIRST_LOCATOR);
    let spaces = [
        SpaceId::Catalog,
        SpaceId::Host,
        SpaceId::Namespace(1),
        SpaceId::Namespace(u64::MAX),
    ];
    let mut expected = Vec::new();
    for (index, space) in spaces.into_iter().enumerate() {
        let bytes = object("genesis", index as u64, 100 + index * 900);
        let locator = batch.push_object(space, bytes.clone());
        assert_eq!(locator, FIRST_LOCATOR + index as u64);
        expected.push((space, locator, bytes));
    }
    batch
        .put_record(Table::Meta, "genesis_hash", genesis.hash.to_vec())
        .put_record(Table::Meta, "chain_id", 7u64.to_be_bytes().to_vec())
        .put_record(Table::Blocks, height_key(0), b"block zero".to_vec())
        .put_record(Table::Manifests, height_key(0), b"manifest zero".to_vec())
        .put_record(Table::Inclusions, b"no request".to_vec(), Vec::new())
        .put_record(Table::BlockIndex, genesis.hash, height_key(0));
    committed(store.commit(&batch));

    assert_eq!(store.head().unwrap(), Some(genesis));
    assert_eq!(next(store), FIRST_LOCATOR + 4);
    for (space, locator, bytes) in &expected {
        assert_eq!(read(store, *space, *locator).as_ref(), Some(bytes));
        assert_eq!(store.load_object(*space, *locator).unwrap(), *bytes);
    }
    for (table, key, value) in &batch.records {
        assert_eq!(record(store, *table, key).as_ref(), Some(value));
    }
    let collector = store.collector().unwrap();
    assert_eq!(collector.stored_objects, 4);
    assert_eq!(
        collector.stored_bytes,
        expected.iter().map(|(_, _, b)| b.len() as u64).sum::<u64>()
    );
    assert_eq!(store.health(), Health::Available);
}

/// A commit applies only on the expected head; a mismatch applies nothing.
pub fn head_compare_and_set(factory: &dyn StoreFactory) {
    let test = factory.create();
    let store = test.store.as_ref();

    // No head yet: an expected head is a mismatch.
    let wrong = block_batch(store, Some(head(0, 9)), 1, 3);
    not_committed(store.commit(&wrong), StorageErrorKind::HeadMismatch);
    assert_eq!(store.head().unwrap(), None);
    for (space, locator, _) in &wrong.objects {
        assert_eq!(read(store, *space, *locator), None);
    }
    assert_eq!(next(store), FIRST_LOCATOR);
    assert_eq!(record(store, Table::Blocks, &height_key(1)), None);

    committed(store.commit(&block_batch(store, None, 0, 2)));
    let genesis = head(0, 1);

    // A head exists: `None` and a different head are mismatches.
    not_committed(
        store.commit(&block_batch(store, None, 1, 1)),
        StorageErrorKind::HeadMismatch,
    );
    let fork = block_batch(store, Some(head(0, 2)), 1, 1);
    not_committed(store.commit(&fork), StorageErrorKind::HeadMismatch);
    assert_eq!(store.head().unwrap(), Some(genesis));
    assert_eq!(read(store, SpaceId::Namespace(1), fork.objects[0].1), None);

    committed(store.commit(&block_batch(store, Some(genesis), 1, 1)));
    assert_eq!(store.head().unwrap(), Some(head(1, 1)));

    // The old head is now stale.
    not_committed(
        store.commit(&block_batch(store, Some(genesis), 2, 1)),
        StorageErrorKind::HeadMismatch,
    );
    assert_eq!(store.head().unwrap(), Some(head(1, 1)));
    assert_eq!(record(store, Table::Blocks, &height_key(2)), None);
    let stats = store.stats();
    assert_eq!((stats.committed, stats.not_committed), (2, 4));
}

/// The counter is a second compare-and-set: a batch whose first locator is
/// not the store's counter is a `Conflict` and applies nothing, whether it
/// starts below (a locator handed out before) or above it; the counter
/// advances by the batch's objects.
pub fn locator_counter_compare_and_set(factory: &dyn StoreFactory) {
    let test = factory.create();
    let store = test.store.as_ref();
    committed(store.commit(&block_batch(store, None, 0, 3)));
    let counter = next(store);
    assert_eq!(counter, FIRST_LOCATOR + 3);
    for first in [FIRST_LOCATOR, counter - 1, counter + 1, counter + 100] {
        let batch = block_batch_at(Some(head(0, 1)), 1, first, 2);
        not_committed(store.commit(&batch), StorageErrorKind::Conflict);
        assert_eq!(next(store), counter);
        assert_eq!(store.head().unwrap(), Some(head(0, 1)));
        assert_eq!(record(store, Table::Blocks, &height_key(1)), None);
    }
    // Earlier objects are untouched by the refused batches.
    assert_eq!(
        read(store, SpaceId::Namespace(1), FIRST_LOCATOR),
        Some(object("h0", 0, 40))
    );
    committed(store.commit(&block_batch_at(Some(head(0, 1)), 1, counter, 2)));
    assert_eq!(next(store), counter + 2);
    // An empty batch leaves the counter where it is.
    committed(store.commit(&CommitBatch::new(Some(head(1, 1)), head(2, 1), counter + 2)));
    assert_eq!(next(store), counter + 2);
}

/// A locator names an object in one space: a space never answers from
/// another space's table.
pub fn object_spaces_are_separate(factory: &dyn StoreFactory) {
    let test = factory.create();
    let store = test.store.as_ref();
    let bytes = object("space", 1, 64);
    let mut batch = CommitBatch::new(None, head(0, 1), FIRST_LOCATOR);
    let first = batch.push_object(SpaceId::Namespace(1), bytes.clone());
    let second = batch.push_object(SpaceId::Catalog, bytes.clone());
    committed(store.commit(&batch));
    assert_eq!(
        read(store, SpaceId::Namespace(1), first),
        Some(bytes.clone())
    );
    assert_eq!(read(store, SpaceId::Catalog, second), Some(bytes));
    assert_eq!(read(store, SpaceId::Catalog, first), None);
    assert_eq!(read(store, SpaceId::Namespace(1), second), None);
    assert_eq!(read(store, SpaceId::Namespace(2), first), None);
    assert_eq!(read(store, SpaceId::Host, first), None);
}

/// Records are insert-only: identical is idempotent, different rejects the
/// whole batch.
pub fn records_are_insert_only(factory: &dyn StoreFactory) {
    let test = factory.create();
    let store = test.store.as_ref();
    let mut first = CommitBatch::new(None, head(0, 1), FIRST_LOCATOR);
    first
        .put_record(Table::Inclusions, b"actor/1".to_vec(), b"height 0".to_vec())
        .put_record(Table::Meta, "chain_id", b"7".to_vec());
    committed(store.commit(&first));

    let mut same = CommitBatch::new(Some(head(0, 1)), head(1, 1), FIRST_LOCATOR);
    same.put_record(Table::Inclusions, b"actor/1".to_vec(), b"height 0".to_vec())
        .put_record(Table::Inclusions, b"actor/2".to_vec(), b"height 1".to_vec());
    committed(store.commit(&same));
    // The repeated record is stored once.
    assert_eq!(store.stats().records_written, 3);

    let mut different = CommitBatch::new(Some(head(1, 1)), head(2, 1), FIRST_LOCATOR);
    let late = different.push_object(SpaceId::Host, object("late", 1, 32));
    different.put_record(Table::Meta, "chain_id", b"8".to_vec());
    not_committed(store.commit(&different), StorageErrorKind::Conflict);
    assert_eq!(store.head().unwrap(), Some(head(1, 1)));
    assert_eq!(record(store, Table::Meta, b"chain_id"), Some(b"7".to_vec()));
    assert_eq!(read(store, SpaceId::Host, late), None);
    assert_eq!(next(store), FIRST_LOCATOR);
    assert_eq!(
        record(store, Table::Inclusions, b"actor/2"),
        Some(b"height 1".to_vec())
    );
}

/// A batch's record removals apply before its insertions, atomically with
/// them and the head: records of every table leave, an absent record is a
/// no-op, a removed record can be inserted again with other bytes in the
/// same batch, and a refused batch removes nothing. They survive a reopen.
pub fn removals_expire_records_atomically(factory: &dyn StoreFactory) {
    let test = factory.create();
    let store = test.store;
    let mut parent = None;
    let mut objects = Vec::new();
    for height in 0..3 {
        let mut batch = block_batch(store.as_ref(), parent, height, 2);
        batch.put_record(
            Table::Inclusions,
            format!("identity/{height}").into_bytes(),
            format!("included at {height}").into_bytes(),
        );
        batch.put_record(
            Table::Meta,
            format!("engine/at/{height}"),
            height.to_be_bytes().to_vec(),
        );
        objects.extend(batch.objects.iter().cloned());
        committed(store.commit(&batch));
        parent = Some(head(height, 1));
    }
    let mut expire = CommitBatch::new(parent, head(3, 1), next(store.as_ref()));
    expire
        .remove_record(Table::Blocks, height_key(1).to_vec())
        .remove_record(Table::Manifests, height_key(1).to_vec())
        .remove_record(Table::BlockIndex, head(1, 1).hash.to_vec())
        .remove_record(Table::Inclusions, b"identity/1".to_vec())
        .remove_record(Table::Meta, b"engine/at/1".to_vec())
        // Absent entries are no-ops.
        .remove_record(Table::Blocks, height_key(77).to_vec())
        // Replaced within the batch.
        .remove_record(Table::Inclusions, b"identity/2".to_vec())
        .put_record(
            Table::Inclusions,
            b"identity/2".to_vec(),
            b"included again at 3".to_vec(),
        )
        .put_record(Table::Blocks, height_key(3), b"block 3".to_vec());

    // A refused batch (stale head) removes nothing.
    let mut stale = expire.clone();
    stale.expected_head = Some(head(1, 1));
    not_committed(store.commit(&stale), StorageErrorKind::HeadMismatch);
    assert_eq!(
        record(store.as_ref(), Table::Blocks, &height_key(1)),
        Some(b"block 1".to_vec())
    );
    // So is the removal of a store-owned metadata record.
    let mut reserved = expire.clone();
    reserved.remove_record(Table::Meta, b"store/head".to_vec());
    not_committed(store.commit(&reserved), StorageErrorKind::Incompatible);

    let before = store.stats().removed;
    committed(store.commit(&expire));
    assert_eq!(store.stats().removed - before, 6);
    let check = |store: &dyn VersionedStore| {
        assert_eq!(store.head().unwrap(), Some(head(3, 1)));
        for (table, key) in [
            (Table::Blocks, height_key(1).to_vec()),
            (Table::Manifests, height_key(1).to_vec()),
            (Table::BlockIndex, head(1, 1).hash.to_vec()),
            (Table::Inclusions, b"identity/1".to_vec()),
            (Table::Meta, b"engine/at/1".to_vec()),
        ] {
            assert_eq!(record(store, table, &key), None, "{table:?}");
        }
        // Objects stay: they leave only by collection.
        for (space, locator, bytes) in &objects {
            assert_eq!(read(store, *space, *locator).as_ref(), Some(bytes));
        }
        assert_eq!(
            record(store, Table::Inclusions, b"identity/2"),
            Some(b"included again at 3".to_vec())
        );
        for height in [0, 2] {
            assert!(record(store, Table::Blocks, &height_key(height)).is_some());
            assert!(record(store, Table::BlockIndex, &head(height, 1).hash).is_some());
        }
    };
    check(store.as_ref());
    if let Some(reopen) = test.reopen {
        drop(store);
        let store = reopen();
        check(store.as_ref());
    }
}

/// Identical duplicate records inside a batch are idempotent; conflicting
/// ones reject the batch. Two objects at one locator are malformed.
pub fn batch_duplicates(factory: &dyn StoreFactory) {
    let test = factory.create();
    let store = test.store.as_ref();
    let mut batch = CommitBatch::new(None, head(0, 1), FIRST_LOCATOR);
    batch
        .put_record(Table::Blocks, height_key(0), b"b".to_vec())
        .put_record(Table::Blocks, height_key(0), b"b".to_vec());
    let locator = batch.push_object(SpaceId::Host, object("dup", 1, 70));
    committed(store.commit(&batch));
    assert_eq!(
        read(store, SpaceId::Host, locator),
        Some(object("dup", 1, 70))
    );

    let first = next(store);
    let mut twice = CommitBatch::new(Some(head(0, 1)), head(1, 1), first);
    twice
        .objects
        .push((SpaceId::Host, first, object("dup", 2, 70)));
    twice
        .objects
        .push((SpaceId::Host, first, object("dup", 3, 70)));
    not_committed(store.commit(&twice), StorageErrorKind::Incompatible);
    let mut conflict = CommitBatch::new(Some(head(0, 1)), head(1, 1), first);
    conflict
        .put_record(Table::Blocks, height_key(1), b"one".to_vec())
        .put_record(Table::Blocks, height_key(1), b"two".to_vec());
    not_committed(store.commit(&conflict), StorageErrorKind::Conflict);
    assert_eq!(read(store, SpaceId::Host, first), None);
    assert_eq!(store.head().unwrap(), Some(head(0, 1)));
}

/// Malformed record shapes, reserved metadata names, non-advancing heads,
/// objects off the counter's sequence, locator zero and dead entries that
/// name the batch's own objects are `Incompatible` and apply nothing.
pub fn malformed_batches_are_not_committed(factory: &dyn StoreFactory) {
    let test = factory.create();
    let store = test.store.as_ref();
    committed(store.commit(&block_batch(store, None, 0, 1)));
    let parent = Some(head(0, 1));
    let first = next(store);
    let malformed: [(Table, &[u8], &[u8]); 6] = [
        (Table::Blocks, &[1; 7], b"x"),
        (Table::Manifests, &[1; 9], b"x"),
        (Table::BlockIndex, &[1; 31], &[0; 8]),
        (Table::BlockIndex, &[1; 32], &[0; 7]),
        (Table::Meta, b"store/head", b"x"),
        (Table::Inclusions, b"", b"x"),
    ];
    for (table, key, value) in malformed {
        let mut batch = CommitBatch::new(parent, head(1, 1), first);
        batch.put_record(Table::Blocks, height_key(1), b"block".to_vec());
        batch.put_record(table, key.to_vec(), value.to_vec());
        not_committed(store.commit(&batch), StorageErrorKind::Incompatible);
        assert_eq!(record(store, Table::Blocks, &height_key(1)), None);
    }
    not_committed(
        store.commit(&CommitBatch::new(parent, head(0, 2), first)),
        StorageErrorKind::Incompatible,
    );
    let mut gap = CommitBatch::new(parent, head(1, 1), first);
    gap.objects
        .push((SpaceId::Host, first + 1, b"gap".to_vec()));
    not_committed(store.commit(&gap), StorageErrorKind::Incompatible);
    not_committed(
        store.commit(&CommitBatch::new(parent, head(1, 1), 0)),
        StorageErrorKind::Incompatible,
    );
    let mut own = CommitBatch::new(parent, head(1, 1), first);
    let new = own.push_object(SpaceId::Host, b"new".to_vec());
    own.collect = Some(Collect {
        dead: vec![(SpaceId::Host, new)],
        ..Collect::default()
    });
    not_committed(store.commit(&own), StorageErrorKind::Incompatible);
    let mut twice = CommitBatch::new(parent, head(1, 1), first);
    twice.collect = Some(Collect {
        dead: vec![(SpaceId::Namespace(1), 1), (SpaceId::Namespace(1), 1)],
        ..Collect::default()
    });
    not_committed(store.commit(&twice), StorageErrorKind::Incompatible);
    assert_eq!(store.head().unwrap(), parent);
    assert_eq!(next(store), first);
    assert_eq!(store.health(), Health::Available);
}

/// A batch without objects or records still moves the head.
pub fn empty_batch_advances_head(factory: &dyn StoreFactory) {
    let test = factory.create();
    let store = test.store.as_ref();
    committed(store.commit(&CommitBatch::new(None, head(5, 1), FIRST_LOCATOR)));
    assert_eq!(store.head().unwrap(), Some(head(5, 1)));
    committed(store.commit(&CommitBatch::new(
        Some(head(5, 1)),
        head(9, 1),
        FIRST_LOCATOR,
    )));
    assert_eq!(store.head().unwrap(), Some(head(9, 1)));
}

/// Re-submitting a committed batch is a head mismatch: nothing is applied
/// twice.
pub fn retry_after_commit_is_rejected(factory: &dyn StoreFactory) {
    let test = factory.create();
    let store = test.store.as_ref();
    let batch = block_batch(store, None, 0, 4);
    committed(store.commit(&batch));
    let stats = store.stats();
    not_committed(store.commit(&batch), StorageErrorKind::HeadMismatch);
    let after = store.stats().since(&stats);
    assert_eq!(after.committed, 0);
    assert_eq!(after.not_committed, 1);
    assert_eq!(after.records_written, 0);
    assert!(
        after
            .spaces
            .values()
            .all(|space| space.objects_written == 0)
    );
    assert_eq!(store.head().unwrap(), Some(head(0, 1)));
    assert_eq!(next(store), FIRST_LOCATOR + 4);
}

/// [`reconcile`] tells a committed batch, an absent batch and a divergent
/// head apart.
pub fn reconcile_distinguishes_outcomes(factory: &dyn StoreFactory) {
    let test = factory.create();
    let store = test.store.as_ref();
    let genesis = block_batch(store, None, 0, 1);
    assert_eq!(
        reconcile(store, &genesis).unwrap(),
        Reconciliation::NotCommitted
    );
    committed(store.commit(&genesis));
    assert_eq!(
        reconcile(store, &genesis).unwrap(),
        Reconciliation::Committed
    );

    let next = block_batch(store, Some(head(0, 1)), 1, 1);
    assert_eq!(
        reconcile(store, &next).unwrap(),
        Reconciliation::NotCommitted
    );
    committed(store.commit(&next));

    // Same new head, different block bytes: divergence, not success.
    let mut forged = next;
    forged.records[0].2 = b"another block".to_vec();
    assert_eq!(
        reconcile(store, &forged).unwrap(),
        Reconciliation::Diverged {
            head: Some(head(1, 1))
        }
    );
    // A candidate on a head that is neither its parent nor its result.
    let mut stale = block_batch(store, Some(head(0, 1)), 1, 2);
    stale.new_head = head(1, 7);
    assert_eq!(
        reconcile(store, &stale).unwrap(),
        Reconciliation::Diverged {
            head: Some(head(1, 1))
        }
    );
}

/// Objects and records of every block stay readable, unchanged, after later
/// blocks, under the locators their batches gave them.
pub fn history_stays_readable(factory: &dyn StoreFactory) {
    let test = factory.create();
    let store = test.store.as_ref();
    let mut parent = None;
    let mut all = Vec::new();
    for height in 0..20 {
        let batch = block_batch(store, parent, height, 1 + height % 4);
        all.extend(batch.objects.iter().cloned());
        committed(store.commit(&batch));
        parent = Some(head(height, 1));
    }
    let locators: Vec<Locator> = all.iter().map(|(_, locator, _)| *locator).collect();
    assert_eq!(
        locators,
        (FIRST_LOCATOR..FIRST_LOCATOR + all.len() as u64).collect::<Vec<_>>()
    );
    for (space, locator, bytes) in &all {
        assert_eq!(read(store, *space, *locator).as_ref(), Some(bytes));
    }
    for height in 0..20 {
        assert_eq!(
            record(store, Table::Blocks, &height_key(height)),
            Some(format!("block {height}").into_bytes())
        );
        assert_eq!(
            record(store, Table::BlockIndex, &head(height, 1).hash),
            Some(height_key(height).to_vec())
        );
    }
}

/// Reopening a durable store preserves its identity, head, counter,
/// objects, records, dead lists, release list and counters. Skipped for
/// volatile stores.
pub fn reopen_preserves_state(factory: &dyn StoreFactory) {
    let test = factory.create();
    let Some(reopen) = test.reopen else {
        return;
    };
    let store = test.store;
    let id = store.database_id();
    let mut parent = None;
    let mut all: Vec<(SpaceId, Locator, Vec<u8>)> = Vec::new();
    for height in 0..5 {
        let mut batch = block_batch(store.as_ref(), parent, height, 3);
        if height > 0 {
            batch.collect = Some(Collect {
                dead: vec![(SpaceId::Namespace(1), all[0].1 + height - 1)],
                release_push: vec![format!("dropped {height}").into_bytes()],
                horizon: 0,
                delete_budget: 1,
                ..Collect::default()
            });
        }
        all.extend(batch.objects.iter().cloned());
        committed(store.commit(&batch));
        parent = Some(head(height, 1));
    }
    let dump = store.dump().unwrap();
    let counter = next(store.as_ref());
    drop(store);
    let store = reopen();
    assert_eq!(store.database_id(), id);
    assert_eq!(store.head().unwrap(), parent);
    assert_eq!(next(store.as_ref()), counter);
    assert_eq!(store.dump().unwrap(), dump);
    assert_eq!(dump.dead.len(), 4);
    assert_eq!(dump.release.len(), 4);
    for (space, locator, bytes) in &all {
        assert_eq!(read(store.as_ref(), *space, *locator).as_ref(), Some(bytes));
    }
    assert_eq!(
        record(store.as_ref(), Table::Manifests, &height_key(4)),
        Some(b"manifest 4".to_vec())
    );
    committed(store.commit(&block_batch(store.as_ref(), parent, 5, 1)));
    drop(store);
    let store = reopen();
    assert_eq!(store.head().unwrap(), Some(head(5, 1)));
    assert_eq!(next(store.as_ref()), counter + 1);
}

/// Object reads are counted per space, found or not; other spaces stay
/// untouched.
pub fn stats_count_reads_per_space(factory: &dyn StoreFactory) {
    let test = factory.create();
    let store = test.store.as_ref();
    let mut batch = CommitBatch::new(None, head(0, 1), FIRST_LOCATOR);
    let locator = batch.push_object(SpaceId::Namespace(4), object("stats", 1, 123));
    committed(store.commit(&batch));
    let before = store.stats();
    assert_eq!(before.space(SpaceId::Namespace(4)).objects_written, 1);
    assert_eq!(before.space(SpaceId::Namespace(4)).bytes_written, 123);
    for _ in 0..3 {
        read(store, SpaceId::Namespace(4), locator);
    }
    read(store, SpaceId::Namespace(4), 99);
    record(store, Table::Blocks, &height_key(0));
    store.head().unwrap();
    let delta = store.stats().since(&before);
    let space = delta.space(SpaceId::Namespace(4));
    assert_eq!(space.reads, 4);
    assert_eq!(space.hits, 3);
    assert_eq!(space.read_bytes, 369);
    assert_eq!(delta.spaces.len(), 1);
    assert_eq!(delta.record_reads, 1);
    assert_eq!(delta.head_reads, 1);
}

/// Readers running while commits happen always see complete, committed
/// objects and a head that only moves forward.
pub fn concurrent_reads_during_commits(factory: &dyn StoreFactory) {
    let test = factory.create();
    let store: Arc<dyn VersionedStore> = Arc::from(test.store);
    let genesis = block_batch_at(None, 0, FIRST_LOCATOR, 4);
    committed(store.commit(&genesis));
    let mut first = genesis.next_locator();
    let batches: Vec<CommitBatch> = (1..=12)
        .map(|height| {
            let batch = block_batch_at(Some(head(height - 1, 1)), height, first, 6);
            first = batch.next_locator();
            batch
        })
        .collect();
    std::thread::scope(|scope| {
        for _ in 0..3 {
            let store = Arc::clone(&store);
            let genesis_objects = &genesis.objects;
            let batches = &batches;
            scope.spawn(move || {
                let mut last = 0;
                for _ in 0..200 {
                    let now = store.head().unwrap().expect("genesis committed").height;
                    assert!(now >= last, "head moved backwards");
                    last = now;
                    for (space, locator, bytes) in genesis_objects {
                        assert_eq!(read(store.as_ref(), *space, *locator).as_ref(), Some(bytes));
                    }
                    // Every object of every block at or below the observed
                    // head is complete.
                    for batch in batches.iter().take(now as usize) {
                        for (space, locator, bytes) in &batch.objects {
                            assert_eq!(
                                read(store.as_ref(), *space, *locator).as_ref(),
                                Some(bytes)
                            );
                        }
                    }
                }
            });
        }
        for batch in &batches {
            committed(store.commit(batch));
        }
    });
    assert_eq!(store.head().unwrap(), Some(head(12, 1)));
}

/// Bounded reads distinguish absent, empty, exact-fit and oversized values
/// in every record table and object space, including through Arc/Box views.
pub fn bounded_reads_enforce_lengths(factory: &dyn StoreFactory) {
    let TestStore {
        store,
        reopen: _resources,
    } = factory.create();
    let store = Arc::new(store);
    let bytes = object("bounded", 1, 8192);
    let mut batch = CommitBatch::new(None, head(0, 1), FIRST_LOCATOR);
    let mut placed = Vec::new();
    for space in [SpaceId::Catalog, SpaceId::Host, SpaceId::Namespace(2)] {
        let full = batch.push_object(space, bytes.clone());
        let empty = batch.push_object(space, Vec::new());
        placed.push((space, full, empty));
    }
    let records = [
        (Table::Meta, b"bounded/value".to_vec(), bytes.clone()),
        (Table::Blocks, height_key(0).to_vec(), bytes.clone()),
        (Table::Manifests, height_key(0).to_vec(), bytes.clone()),
        (Table::Inclusions, b"request".to_vec(), bytes.clone()),
        (Table::BlockIndex, [7; 32].to_vec(), height_key(0).to_vec()),
    ];
    for (table, key, value) in &records {
        batch.put_record(*table, key.clone(), value.clone());
    }
    batch.put_record(Table::Meta, b"bounded/empty".to_vec(), Vec::new());
    committed(store.commit(&batch));

    for (space, full, empty) in &placed {
        assert_eq!(
            store
                .read_object_bounded(*space, *full, bytes.len())
                .unwrap(),
            Some(bytes.clone())
        );
        assert_eq!(
            store
                .load_object_bounded(*space, *full, bytes.len())
                .unwrap(),
            bytes
        );
        for cap in [0, bytes.len() - 1] {
            assert_eq!(
                store
                    .read_object_bounded(*space, *full, cap)
                    .unwrap_err()
                    .kind,
                StorageErrorKind::Corrupt
            );
        }
        assert_eq!(
            store.read_object_bounded(*space, *empty, 0).unwrap(),
            Some(Vec::new())
        );
    }
    let (_, full, _) = placed[0];
    assert_eq!(
        store
            .read_object_bounded(SpaceId::Namespace(3), full, 0)
            .unwrap(),
        None
    );
    assert_eq!(
        store
            .load_object_bounded(SpaceId::Namespace(3), full, 0)
            .unwrap_err()
            .kind,
        StorageErrorKind::Missing
    );
    for (table, key, value) in records {
        assert_eq!(
            store.read_record_bounded(table, &key, value.len()).unwrap(),
            Some(value.clone())
        );
        assert_eq!(
            store
                .read_record_bounded(table, &key, value.len() - 1)
                .unwrap_err()
                .kind,
            StorageErrorKind::Corrupt
        );
        assert_eq!(store.read_record(table, &key).unwrap(), Some(value));
    }
    assert_eq!(
        store
            .read_record_bounded(Table::Meta, b"bounded/empty", 0)
            .unwrap(),
        Some(Vec::new())
    );
    assert_eq!(
        store
            .read_record_bounded(Table::Manifests, &height_key(1), 0)
            .unwrap(),
        None
    );
    assert_eq!(store.health(), Health::Available);
}

/// Answered bounded reads count once; oversized values are errors with no
/// answered-read or byte counter, just like other failed storage reads.
pub fn bounded_reads_preserve_counters(factory: &dyn StoreFactory) {
    let test = factory.create();
    let store = test.store.as_ref();
    let bytes = object("bounded-counter", 1, 256);
    let space = SpaceId::Namespace(1);
    let mut batch = CommitBatch::new(None, head(0, 1), FIRST_LOCATOR);
    let locator = batch.push_object(space, bytes.clone());
    batch.put_record(Table::Manifests, height_key(0), bytes);
    committed(store.commit(&batch));
    let before = store.stats();
    assert!(store.read_object_bounded(space, locator, 255).is_err());
    assert!(
        store
            .read_record_bounded(Table::Manifests, &height_key(0), 255)
            .is_err()
    );
    let failed = store.stats().since(&before);
    assert_eq!(failed.object_reads(), 0);
    assert_eq!(failed.record_reads, 0);
    assert_eq!(failed.record_read_bytes, 0);
    store.read_object_bounded(space, locator, 256).unwrap();
    store
        .read_object_bounded(SpaceId::Host, locator, 0)
        .unwrap();
    store
        .read_record_bounded(Table::Manifests, &height_key(0), 256)
        .unwrap();
    store
        .read_record_bounded(Table::Manifests, &height_key(1), 0)
        .unwrap();
    let read = store.stats().since(&before);
    assert_eq!(read.object_reads(), 2);
    assert_eq!(read.space(space).hits, 1);
    assert_eq!(read.space(space).read_bytes, 256);
    assert_eq!(read.space(SpaceId::Host).hits, 0);
    assert_eq!(read.record_reads, 2);
    assert_eq!(read.record_read_bytes, 256);
}

/// `recover` on a healthy store is idempotent and loses nothing.
pub fn recover_is_idempotent(factory: &dyn StoreFactory) {
    let test = factory.create();
    let store = test.store.as_ref();
    let batch = block_batch(store, None, 0, 5);
    committed(store.commit(&batch));
    assert_eq!(store.recover().unwrap(), Some(head(0, 1)));
    assert_eq!(store.recover().unwrap(), Some(head(0, 1)));
    assert_eq!(store.health(), Health::Available);
    assert_eq!(next(store), batch.next_locator());
    for (space, locator, bytes) in &batch.objects {
        assert_eq!(read(store, *space, *locator).as_ref(), Some(bytes));
    }
    committed(store.commit(&block_batch(store, Some(head(0, 1)), 1, 1)));
    assert!(store.stats().recoveries >= 2);
}

/// `stage_objects` stores objects in a store that has no head, advancing
/// the counter and publishing nothing; a repeat is refused by the counter.
/// Once a head exists it is refused.
pub fn stage_objects_is_headless_and_refuses_a_published_store(factory: &dyn StoreFactory) {
    let test = factory.create();
    let store = test.store.as_ref();
    let bytes = object("staged", 1, 200);
    let staged = [(SpaceId::Namespace(1), FIRST_LOCATOR, bytes.clone())];
    committed(store.stage_objects(FIRST_LOCATOR, &staged));
    not_committed(
        store.stage_objects(FIRST_LOCATOR, &staged),
        StorageErrorKind::Conflict,
    );
    assert_eq!(store.head().unwrap(), None);
    assert_eq!(next(store), FIRST_LOCATOR + 1);
    assert_eq!(
        read(store, SpaceId::Namespace(1), FIRST_LOCATOR),
        Some(bytes)
    );

    committed(store.commit(&block_batch(store, None, 0, 1)));
    let late = next(store);
    let outcome = store.stage_objects(late, &[(SpaceId::Namespace(1), late, object("late", 2, 9))]);
    assert!(
        matches!(outcome, CommitOutcome::NotCommitted(_)),
        "{outcome:?}"
    );
    assert_eq!(read(store, SpaceId::Namespace(1), late), None);
    assert_eq!(next(store), late);
    assert_eq!(store.head().unwrap(), Some(head(0, 1)));
}

/// `relabel` replaces the head and exactly the retired records and keeps
/// every object and the counter; its batch's objects continue the counter.
/// Anything but the store's exact records under the expected head and
/// counter is refused and changes nothing.
pub fn relabel_replaces_exactly_the_retired_records(factory: &dyn StoreFactory) {
    let test = factory.create();
    let store = test.store.as_ref();
    let old_head = head(0, 1);
    let kept_bytes = object("kept", 1, 64);
    let mut first = CommitBatch::new(None, old_head, FIRST_LOCATOR);
    let kept = first.push_object(SpaceId::Namespace(1), kept_bytes.clone());
    first
        .put_record(Table::Meta, b"engine/profile".to_vec(), b"old".to_vec())
        .put_record(Table::Manifests, height_key(0), b"m0".to_vec());
    committed(store.commit(&first));
    let new_head = head(0, 9);
    let added_bytes = object("added", 1, 64);
    let mut batch = CommitBatch::new(None, new_head, next(store));
    let added = batch.push_object(SpaceId::Host, added_bytes.clone());
    batch
        .put_record(Table::Meta, b"engine/profile".to_vec(), b"new".to_vec())
        .put_record(Table::Blocks, height_key(0), b"b0".to_vec());
    let relabel = Relabel {
        expected_head: old_head,
        retired: first.records.clone(),
        batch,
    };

    let mut refused = Vec::new();
    let mut stale = relabel.clone();
    stale.expected_head = new_head;
    refused.push(stale);
    let mut partial = relabel.clone();
    partial.retired.pop();
    refused.push(partial);
    let mut differs = relabel.clone();
    differs.retired[0].2 = b"other".to_vec();
    refused.push(differs);
    let mut absent = relabel.clone();
    absent
        .retired
        .push((Table::Inclusions, b"never".to_vec(), b"x".to_vec()));
    refused.push(absent);
    let mut behind = relabel.clone();
    behind.batch.first_locator = kept;
    behind.batch.objects[0].1 = kept;
    refused.push(behind);
    let mut collecting = relabel.clone();
    collecting.batch.collect = Some(Collect::default());
    refused.push(collecting);
    for refusal in &refused {
        let outcome = store.relabel(refusal);
        assert!(
            matches!(outcome, CommitOutcome::NotCommitted(_)),
            "{outcome:?}"
        );
        assert_eq!(store.head().unwrap(), Some(old_head));
        assert_eq!(
            record(store, Table::Meta, b"engine/profile"),
            Some(b"old".to_vec())
        );
        assert_eq!(
            read(store, SpaceId::Namespace(1), kept),
            Some(kept_bytes.clone())
        );
        assert_eq!(read(store, SpaceId::Host, added), None);
        assert_eq!(next(store), added);
    }

    committed(store.relabel(&relabel));
    assert_eq!(store.head().unwrap(), Some(new_head));
    assert_eq!(
        record(store, Table::Meta, b"engine/profile"),
        Some(b"new".to_vec())
    );
    assert_eq!(record(store, Table::Manifests, &height_key(0)), None);
    assert_eq!(
        record(store, Table::Blocks, &height_key(0)),
        Some(b"b0".to_vec())
    );
    assert_eq!(read(store, SpaceId::Namespace(1), kept), Some(kept_bytes));
    assert_eq!(read(store, SpaceId::Host, added), Some(added_bytes));
    assert_eq!(next(store), added + 1);
    // A repeat does not find the retired records.
    let outcome = store.relabel(&relabel);
    assert!(
        matches!(outcome, CommitOutcome::NotCommitted(_)),
        "{outcome:?}"
    );
}

/// A collecting commit at `height` on `height - 1` with `objects` new
/// objects in namespace 1, listing `dead`, deleting what `horizon` allows.
fn collecting(
    store: &dyn VersionedStore,
    height: u64,
    objects: u64,
    dead: Vec<(SpaceId, Locator)>,
    horizon: u64,
    delete_budget: u64,
) -> CommitBatch {
    let mut batch = block_batch(store, Some(head(height - 1, 1)), height, objects);
    batch.collect = Some(Collect {
        dead,
        horizon,
        delete_budget,
        ..Collect::default()
    });
    batch
}

/// A dead list stays until a commit's horizon is at or above its height,
/// objects and all; snapshots below that height keep reading them. Then
/// the list and its objects are deleted in that commit, atomically.
pub fn dead_lists_are_deleted_at_the_horizon_and_not_before(factory: &dyn StoreFactory) {
    let test = factory.create();
    let store = test.store.as_ref();
    let genesis = block_batch(store, None, 0, 4);
    committed(store.commit(&genesis));
    let space = SpaceId::Namespace(1);
    let [a, b, c, d] = [0, 1, 2, 3].map(|i| genesis.objects[i].1);
    // Height 1 lists a and b dead, height 2 lists c.
    committed(store.commit(&collecting(
        store,
        1,
        2,
        vec![(space, a), (space, b)],
        0,
        100,
    )));
    committed(store.commit(&collecting(store, 2, 1, vec![(space, c)], 0, 100)));
    let dump = store.dump().unwrap();
    assert_eq!(dump.dead.len(), 2);
    assert_eq!(dump.dead[&1], vec![(space, a), (space, b)]);
    assert_eq!(dump.dead[&2], vec![(space, c)]);
    let collector = store.collector().unwrap();
    assert_eq!((collector.dead_objects, collector.dead_lists), (3, 2));
    // Horizon 0: the snapshot of height 0 may still be read; nothing goes.
    committed(store.commit(&collecting(store, 3, 0, vec![], 0, 100)));
    for locator in [a, b, c, d] {
        assert!(read(store, space, locator).is_some());
    }
    // Horizon 1: the list of height 1 goes, objects and all.
    committed(store.commit(&collecting(store, 4, 0, vec![], 1, 100)));
    assert_eq!(read(store, space, a), None);
    assert_eq!(read(store, space, b), None);
    assert!(read(store, space, c).is_some());
    let report = store.collect_report().unwrap();
    assert_eq!(
        (report.deleted, report.deleted_lists, report.horizon),
        (2, 1, 1)
    );
    assert_eq!(
        report.deleted_bytes,
        (genesis.objects[0].2.len() + genesis.objects[1].2.len()) as u64
    );
    assert_eq!(
        store
            .dump()
            .unwrap()
            .dead
            .keys()
            .copied()
            .collect::<Vec<_>>(),
        vec![2]
    );
    // Horizon 3: the rest; d was never listed and stays.
    committed(store.commit(&collecting(store, 5, 0, vec![], 3, 100)));
    assert_eq!(read(store, space, c), None);
    assert!(read(store, space, d).is_some());
    let collector = store.collector().unwrap();
    assert_eq!(
        (
            collector.dead_objects,
            collector.dead_lists,
            collector.deleted_total
        ),
        (0, 0, 3)
    );
    assert_eq!(collector.stored_objects, 4 + 3 - 3);
    assert_eq!(collector.absent_deletes_total, 0);
    // A horizon at or above the new head is refused.
    not_committed(
        store.commit(&collecting(store, 6, 0, vec![], 6, 100)),
        StorageErrorKind::Incompatible,
    );
}

/// Deletion takes whole lists in height order, at least the budget plus
/// twice the commit's dead when that many are deletable; finishing a list
/// past the floor is reported.
pub fn deletion_takes_whole_lists_and_keeps_up(factory: &dyn StoreFactory) {
    let test = factory.create();
    let store = test.store.as_ref();
    let genesis = block_batch(store, None, 0, 12);
    committed(store.commit(&genesis));
    let space = SpaceId::Namespace(1);
    let locators: Vec<Locator> = genesis.objects.iter().map(|(_, l, _)| *l).collect();
    // Lists of 3 at heights 1 to 4.
    for height in 1..=4u64 {
        let dead = locators[3 * (height as usize - 1)..3 * height as usize]
            .iter()
            .map(|locator| (space, *locator))
            .collect();
        committed(store.commit(&collecting(store, height, 0, dead, 0, 0)));
    }
    // Budget 4: two whole lists (6 objects), the second past the floor.
    committed(store.commit(&collecting(store, 5, 0, vec![], 4, 4)));
    let report = store.collect_report().unwrap();
    assert_eq!((report.deleted, report.deleted_lists), (6, 2));
    assert!(report.over_budget);
    assert_eq!(
        store
            .dump()
            .unwrap()
            .dead
            .keys()
            .copied()
            .collect::<Vec<_>>(),
        vec![3, 4]
    );
    // Budget 0 and no dead: nothing deleted.
    committed(store.commit(&collecting(store, 6, 0, vec![], 4, 0)));
    assert_eq!(store.collect_report().unwrap().deleted, 0);
    // One dead object in the commit: a floor of two takes one list.
    let fresh = next(store);
    let mut seed = collecting(store, 7, 1, vec![], 4, 0);
    seed.collect.as_mut().unwrap().dead.clear();
    committed(store.commit(&seed));
    committed(store.commit(&collecting(store, 8, 0, vec![(space, fresh)], 4, 0)));
    let report = store.collect_report().unwrap();
    assert_eq!(
        (report.deleted, report.deleted_lists, report.died),
        (3, 1, 1)
    );
    assert_eq!(store.collector().unwrap().over_budget_total, 2);
    assert_eq!(
        store
            .dump()
            .unwrap()
            .dead
            .keys()
            .copied()
            .collect::<Vec<_>>(),
        vec![4, 8]
    );
}

/// Release-list entries are kept in order under increasing sequences until
/// a commit pops them; popping an entry that is not listed refuses the
/// commit.
pub fn release_entries_stay_until_popped(factory: &dyn StoreFactory) {
    let test = factory.create();
    let store = test.store.as_ref();
    committed(store.commit(&block_batch(store, None, 0, 1)));
    let mut batch = collecting(store, 1, 0, vec![], 0, 0);
    batch.collect.as_mut().unwrap().release_push =
        vec![b"first".to_vec(), b"second".to_vec(), b"third".to_vec()];
    committed(store.commit(&batch));
    let entries = store.release_entries(10).unwrap();
    assert_eq!(
        entries,
        vec![
            (1, b"first".to_vec()),
            (2, b"second".to_vec()),
            (3, b"third".to_vec())
        ]
    );
    assert_eq!(store.release_entries(2).unwrap(), entries[..2].to_vec());
    let mut pop = collecting(store, 2, 0, vec![], 0, 0);
    let collect = pop.collect.as_mut().unwrap();
    collect.release_pop = vec![1, 3];
    collect.release_push = vec![b"fourth".to_vec()];
    committed(store.commit(&pop));
    assert_eq!(
        store.release_entries(10).unwrap(),
        vec![(2, b"second".to_vec()), (4, b"fourth".to_vec())]
    );
    let mut absent = collecting(store, 3, 0, vec![], 0, 0);
    absent.collect.as_mut().unwrap().release_pop = vec![1];
    not_committed(store.commit(&absent), StorageErrorKind::Incompatible);
    assert_eq!(store.head().unwrap(), Some(head(2, 1)));
    assert_eq!(store.collector().unwrap().release_entries, 2);
}

/// A collecting commit that is refused (stale head, counter, a bad pop)
/// lists, deletes and stores nothing.
pub fn collection_is_atomic_with_the_commit(factory: &dyn StoreFactory) {
    let test = factory.create();
    let store = test.store.as_ref();
    let genesis = block_batch(store, None, 0, 3);
    committed(store.commit(&genesis));
    let space = SpaceId::Namespace(1);
    let first = genesis.objects[0].1;
    committed(store.commit(&collecting(store, 1, 0, vec![(space, first)], 0, 9)));
    let before = store.dump().unwrap();
    let mut bad = collecting(store, 2, 2, vec![(space, first + 1)], 1, 9);
    bad.collect.as_mut().unwrap().release_pop = vec![7];
    not_committed(store.commit(&bad), StorageErrorKind::Incompatible);
    let mut stale = collecting(store, 2, 2, vec![(space, first + 1)], 1, 9);
    stale.expected_head = Some(head(0, 1));
    not_committed(store.commit(&stale), StorageErrorKind::HeadMismatch);
    assert_eq!(store.dump().unwrap(), before);
    committed(store.commit(&collecting(store, 2, 2, vec![(space, first + 1)], 1, 9)));
    assert_eq!(read(store, space, first), None);
    assert!(read(store, space, first + 1).is_some());
}

/// The collector's counters follow every commit: stored objects and bytes,
/// born, died and deleted.
pub fn collector_counts_follow_the_commits(factory: &dyn StoreFactory) {
    let test = factory.create();
    let store = test.store.as_ref();
    let genesis = block_batch(store, None, 0, 5);
    let genesis_bytes: u64 = genesis.objects.iter().map(|(_, _, b)| b.len() as u64).sum();
    committed(store.commit(&genesis));
    let space = SpaceId::Namespace(1);
    let dead: Vec<_> = genesis.objects[..2]
        .iter()
        .map(|(_, l, _)| (space, *l))
        .collect();
    let batch = collecting(store, 1, 3, dead, 0, 9);
    let batch_bytes: u64 = batch.objects.iter().map(|(_, _, b)| b.len() as u64).sum();
    committed(store.commit(&batch));
    committed(store.commit(&collecting(store, 2, 0, vec![], 1, 9)));
    let collector = store.collector().unwrap();
    let deleted_bytes: u64 = genesis.objects[..2]
        .iter()
        .map(|(_, _, b)| b.len() as u64)
        .sum();
    assert_eq!(collector.stored_objects, 5 + 3 - 2);
    assert_eq!(
        collector.stored_bytes,
        genesis_bytes + batch_bytes - deleted_bytes
    );
    assert_eq!(collector.born_total, 8);
    assert_eq!(collector.died_total, 2);
    assert_eq!(collector.deleted_total, 2);
    assert_eq!(collector.deleted_bytes_total, deleted_bytes);
    assert_eq!(collector.live_objects(), 6);
    assert_eq!(store.dump().unwrap().objects.len(), 6);
}

/// A latching `FaultyStore` around a fresh store, and the resources the
/// store needs (dropped after it).
type Faulty = (
    FaultyStore<Box<dyn VersionedStore>>,
    Option<Box<dyn Fn() -> Box<dyn VersionedStore>>>,
);

fn faulty(factory: &dyn StoreFactory) -> Faulty {
    let TestStore { store, reopen } = factory.create();
    (FaultyStore::latching(store), reopen)
}

/// In latching mode an injected I/O failure fails every later call — reads,
/// head, records, commits — with the same error, never `None`, until
/// `recover` succeeds; nothing is lost.
pub fn faulty_latching_fails_every_call_until_recover(factory: &dyn StoreFactory) {
    let (store, _resources) = faulty(factory);
    let batch = block_batch(&store, None, 0, 3);
    committed(store.commit(&batch));
    let (space, id, bytes) = batch.objects[0].clone();
    let after = block_batch_at(Some(head(0, 1)), 1, batch.next_locator(), 1);

    store.fail_reads(ReadScope::Space(space), StorageErrorKind::Io, Some(1));
    let error = store.read_object(space, id).unwrap_err();
    assert_eq!(error.kind, StorageErrorKind::Io);
    assert_eq!(store.health(), Health::Failed(error.clone()));
    // The fault was one-shot, but the latch answers every call.
    assert_eq!(store.read_object(space, id).unwrap_err(), error);
    assert_eq!(store.read_object(SpaceId::Catalog, 99).unwrap_err(), error);
    assert_eq!(store.head().unwrap_err(), error);
    assert_eq!(store.next_locator().unwrap_err(), error);
    assert_eq!(
        store
            .read_record(Table::Blocks, &height_key(0))
            .unwrap_err(),
        error
    );
    assert_eq!(
        store.load_object(space, id).unwrap_err().kind,
        StorageErrorKind::Io
    );
    assert_eq!(store.commit(&after), CommitOutcome::NotCommitted(error));
    assert!(store.injected().latched_calls >= 7);

    assert_eq!(store.recover().unwrap(), Some(head(0, 1)));
    assert_eq!(store.health(), Health::Available);
    assert_eq!(read(&store, space, id), Some(bytes));
    committed(store.commit(&after));
}

/// Latching mode latches what a `RedbStore` latches: `Io` and `Full` on any
/// call, every `Indeterminate` outcome whatever its kind; not `Corrupt`
/// (unless turned on) or a conflict before the commit, and never a lost
/// acknowledgement.
pub fn faulty_latching_kinds_follow_the_redb_rule(factory: &dyn StoreFactory) {
    let (store, _resources) = faulty(factory);
    let genesis = block_batch(&store, None, 0, 2);
    committed(store.commit(&genesis));
    let (space, id, bytes) = genesis.objects[0].clone();

    // Damaged bytes are reported on the call that found them only.
    store.fail_reads(ReadScope::Space(space), StorageErrorKind::Corrupt, Some(1));
    assert_eq!(
        store.read_object(space, id).unwrap_err().kind,
        StorageErrorKind::Corrupt
    );
    assert_eq!(store.health(), Health::Available);
    assert_eq!(read(&store, space, id), Some(bytes));

    // A refusal before the commit starts does not latch, unless it is I/O.
    for kind in [
        StorageErrorKind::Conflict,
        StorageErrorKind::Incompatible,
        StorageErrorKind::Corrupt,
    ] {
        store.push_commit_fault(CommitFault::NotCommitted(kind));
        not_committed(
            store.commit(&block_batch(&store, Some(head(0, 1)), 1, 1)),
            kind,
        );
        assert_eq!(store.health(), Health::Available, "{kind:?}");
    }

    // A lost acknowledgement never latches.
    let next = block_batch(&store, Some(head(0, 1)), 1, 1);
    store.push_commit_fault(CommitFault::AckLost);
    indeterminate(store.commit(&next), StorageErrorKind::Io);
    assert_eq!(store.health(), Health::Available);

    // Any indeterminate commit latches, whatever its kind.
    let after = block_batch(&store, Some(head(1, 1)), 2, 1);
    store.push_commit_fault(CommitFault::IndeterminateNotApplied(
        StorageErrorKind::Incompatible,
    ));
    let outcome = store.commit(&after);
    let CommitOutcome::Indeterminate(error) = outcome else {
        panic!("expected Indeterminate(Incompatible), got {outcome:?}");
    };
    assert_eq!(error.kind, StorageErrorKind::Incompatible);
    assert_eq!(store.health(), Health::Failed(error.clone()));
    assert_eq!(store.head().unwrap_err(), error);
    assert_eq!(
        reconcile(&store, &after).unwrap(),
        Reconciliation::NotCommitted
    );

    // With `Corrupt` latching on, damaged bytes latch too.
    store.set_latch_corrupt(true);
    store.fail_reads(ReadScope::Records, StorageErrorKind::Corrupt, Some(1));
    let error = store
        .read_record(Table::Blocks, &height_key(0))
        .unwrap_err();
    assert_eq!(error.kind, StorageErrorKind::Corrupt);
    assert_eq!(store.health(), Health::Failed(error.clone()));
    assert_eq!(store.read_object(space, id).unwrap_err(), error);
    assert_eq!(store.recover().unwrap(), Some(head(1, 1)));
    committed(store.commit(&after));
}

/// `NotCommitted` before apply leaves durable state untouched and the same
/// batch then commits.
pub fn faulty_not_committed_applies_nothing(factory: &dyn StoreFactory) {
    let (store, _resources) = faulty(factory);
    store.set_latching(false);
    let batch = block_batch(&store, None, 0, 3);
    store.push_commit_fault(CommitFault::NotCommitted(StorageErrorKind::Io));
    not_committed(store.commit(&batch), StorageErrorKind::Io);
    assert_eq!(store.health(), Health::Available);
    assert_eq!(store.head().unwrap(), None);
    assert_eq!(next(&store), FIRST_LOCATOR);
    for (space, locator, _) in &batch.objects {
        assert_eq!(read(&store, *space, *locator), None);
    }
    committed(store.commit(&batch));
}

/// An `Indeterminate` commit that did apply reconciles as committed; the
/// batch is never applied twice.
pub fn faulty_indeterminate_applied_reconciles_committed(factory: &dyn StoreFactory) {
    let (store, _resources) = faulty(factory);
    committed(store.commit(&block_batch(&store, None, 0, 1)));
    let batch = block_batch(&store, Some(head(0, 1)), 1, 4);
    store.push_commit_fault(CommitFault::IndeterminateApplied(StorageErrorKind::Io));
    indeterminate(store.commit(&batch), StorageErrorKind::Io);
    assert!(matches!(store.health(), Health::Failed(_)));
    assert_eq!(
        reconcile(&store, &batch).unwrap(),
        Reconciliation::Committed
    );
    assert_eq!(store.health(), Health::Available);
    let before = store.stats();
    not_committed(store.commit(&batch), StorageErrorKind::HeadMismatch);
    assert_eq!(store.stats().since(&before).committed, 0);
    assert_eq!(store.injected().commits_applied, 1);
}

/// An `Indeterminate` commit that did not apply reconciles as absent; the
/// identical batch then commits exactly once.
pub fn faulty_indeterminate_not_applied_retries_once(factory: &dyn StoreFactory) {
    let (store, _resources) = faulty(factory);
    committed(store.commit(&block_batch(&store, None, 0, 1)));
    let batch = block_batch(&store, Some(head(0, 1)), 1, 4);
    store.push_commit_fault(CommitFault::IndeterminateNotApplied(StorageErrorKind::Io));
    indeterminate(store.commit(&batch), StorageErrorKind::Io);
    assert_eq!(
        reconcile(&store, &batch).unwrap(),
        Reconciliation::NotCommitted
    );
    committed(store.commit(&batch));
    not_committed(store.commit(&batch), StorageErrorKind::HeadMismatch);
    assert_eq!(
        reconcile(&store, &batch).unwrap(),
        Reconciliation::Committed
    );
}

/// A lost acknowledgement is indeterminate for the caller but leaves the
/// store available; reconciliation finds the batch.
pub fn faulty_ack_lost_keeps_store_available(factory: &dyn StoreFactory) {
    let (store, _resources) = faulty(factory);
    let batch = block_batch(&store, None, 0, 2);
    store.push_commit_fault(CommitFault::AckLost);
    indeterminate(store.commit(&batch), StorageErrorKind::Io);
    assert_eq!(store.health(), Health::Available);
    assert_eq!(store.head().unwrap(), Some(head(0, 1)));
    assert_eq!(
        reconcile(&store, &batch).unwrap(),
        Reconciliation::Committed
    );
}

/// A read fault scoped to one space fails only that space's reads and never
/// answers "absent".
pub fn faulty_space_read_faults_are_scoped(factory: &dyn StoreFactory) {
    let (store, _resources) = faulty(factory);
    store.set_latching(false);
    let (a_bytes, b_bytes) = (object("a", 1, 40), object("b", 1, 40));
    let mut batch = CommitBatch::new(None, head(0, 1), FIRST_LOCATOR);
    let a = batch.push_object(SpaceId::Namespace(1), a_bytes.clone());
    let b = batch.push_object(SpaceId::Namespace(2), b_bytes.clone());
    committed(store.commit(&batch));
    store.fail_reads(
        ReadScope::Space(SpaceId::Namespace(2)),
        StorageErrorKind::Corrupt,
        None,
    );
    for _ in 0..3 {
        assert_eq!(
            read(&store, SpaceId::Namespace(1), a),
            Some(a_bytes.clone())
        );
        assert_eq!(
            store
                .read_object(SpaceId::Namespace(2), b)
                .unwrap_err()
                .kind,
            StorageErrorKind::Corrupt
        );
        // Even a locator that holds nothing is an error, not `None`.
        assert_eq!(
            store
                .read_object(SpaceId::Namespace(2), 999)
                .unwrap_err()
                .kind,
            StorageErrorKind::Corrupt
        );
    }
    assert_eq!(store.head().unwrap(), Some(head(0, 1)));
    store.clear_read_faults();
    assert_eq!(read(&store, SpaceId::Namespace(2), b), Some(b_bytes));
    assert_eq!(store.injected().reads_failed, 6);
}

/// Disk full, before the commit starts (`NotCommitted(Full)`) or inside it
/// (`Indeterminate(Full)`): latched, nothing applied, reconciled as absent;
/// while still full, recovery works but commits fail again; once space is
/// back the identical batch commits exactly once.
pub fn faulty_disk_full_then_retry_commits_once(factory: &dyn StoreFactory) {
    let (store, _resources) = faulty(factory);
    committed(store.commit(&block_batch(&store, None, 0, 1)));
    let mut parent = head(0, 1);
    for (height, full) in [(1, DiskFull::BeforeCommit), (2, DiskFull::DuringCommit)] {
        let batch = block_batch(&store, Some(parent), height, 3);
        store.set_disk_full(Some(full));
        for _ in 0..2 {
            let outcome = store.commit(&batch);
            match full {
                DiskFull::BeforeCommit => not_committed(outcome, StorageErrorKind::Full),
                DiskFull::DuringCommit => indeterminate(outcome, StorageErrorKind::Full),
            }
            assert!(matches!(
                store.health(),
                Health::Failed(error) if error.kind == StorageErrorKind::Full
            ));
            assert_eq!(
                reconcile(&store, &batch).unwrap(),
                Reconciliation::NotCommitted
            );
            for (space, locator, _) in &batch.objects {
                assert_eq!(read(&store, *space, *locator), None);
            }
        }
        store.set_disk_full(None);
        committed(store.commit(&batch));
        not_committed(store.commit(&batch), StorageErrorKind::HeadMismatch);
        parent = head(height, 1);
        assert_eq!(store.head().unwrap(), Some(parent));
    }
}

/// A failed recovery latches its own error in place of the earlier one —
/// from a failed store and from a healthy one — and can be retried.
pub fn faulty_failed_recovery_is_retryable(factory: &dyn StoreFactory) {
    let (store, _resources) = faulty(factory);
    committed(store.commit(&block_batch(&store, None, 0, 1)));
    store.fail_reads(ReadScope::Head, StorageErrorKind::Io, Some(1));
    let error = store.head().unwrap_err();
    assert_eq!(store.health(), Health::Failed(error.clone()));

    store.fail_next_recoveries(2, StorageErrorKind::Io);
    let recovery_error = store.recover().unwrap_err();
    assert_eq!(recovery_error.kind, StorageErrorKind::Io);
    assert_ne!(recovery_error, error);
    assert_eq!(store.health(), Health::Failed(recovery_error.clone()));
    assert_eq!(store.head().unwrap_err(), recovery_error);
    assert_eq!(store.recover().unwrap_err(), recovery_error);
    assert_eq!(
        store
            .read_record(Table::Blocks, &height_key(0))
            .unwrap_err(),
        recovery_error
    );
    assert_eq!(store.recover().unwrap(), Some(head(0, 1)));
    assert_eq!(store.health(), Health::Available);

    // A healthy store whose recovery fails is failed afterwards.
    store.fail_next_recoveries(1, StorageErrorKind::Corrupt);
    let recovery_error = store.recover().unwrap_err();
    assert_eq!(recovery_error.kind, StorageErrorKind::Corrupt);
    assert_eq!(store.health(), Health::Failed(recovery_error.clone()));
    assert_eq!(
        store.read_object(SpaceId::Catalog, 99).unwrap_err(),
        recovery_error
    );
    assert_eq!(store.recover().unwrap(), Some(head(0, 1)));
    assert_eq!(store.health(), Health::Available);
    let injected = store.injected();
    assert_eq!((injected.recoveries_failed, injected.recover_calls), (3, 5));
}

/// The write-fault queue also answers `stage_objects` and `relabel`:
/// a refusal applies nothing, and a write reported indeterminate after it was
/// applied is found by the caller.
pub fn faulty_stage_and_relabel_take_commit_faults(factory: &dyn StoreFactory) {
    let (store, _resources) = faulty(factory);
    store.set_latching(false);
    let bytes = object("staged", 1, 64);
    let staged = [(SpaceId::Host, FIRST_LOCATOR, bytes.clone())];
    store.push_commit_fault(CommitFault::NotCommitted(StorageErrorKind::Io));
    not_committed(
        store.stage_objects(FIRST_LOCATOR, &staged),
        StorageErrorKind::Io,
    );
    assert_eq!(read(&store, SpaceId::Host, FIRST_LOCATOR), None);
    committed(store.stage_objects(FIRST_LOCATOR, &staged));
    assert_eq!(read(&store, SpaceId::Host, FIRST_LOCATOR), Some(bytes));

    let first = block_batch(&store, None, 0, 1);
    committed(store.commit(&first));
    let relabel = Relabel {
        expected_head: head(0, 1),
        retired: first.records.clone(),
        batch: CommitBatch::new(None, head(0, 2), first.next_locator()),
    };
    store.push_commit_fault(CommitFault::IndeterminateApplied(StorageErrorKind::Io));
    indeterminate(store.relabel(&relabel), StorageErrorKind::Io);
    assert_eq!(store.head().unwrap(), Some(head(0, 2)));
    let injected = store.injected();
    assert_eq!((injected.commits_applied, injected.stage_calls), (1, 2));
}

/// A read override answers for one object, one record or the head and for
/// nothing else, under the bounded read's length check, until it is cleared.
pub fn faulty_overrides_replace_single_read_answers(factory: &dyn StoreFactory) {
    let (store, _resources) = faulty(factory);
    let (kept_bytes, target_bytes) = (object("kept", 1, 40), object("target", 2, 40));
    let space = SpaceId::Namespace(1);
    let mut batch = block_batch(&store, None, 0, 0);
    let kept = batch.push_object(space, kept_bytes.clone());
    let target = batch.push_object(space, target_bytes.clone());
    committed(store.commit(&batch));
    let key = height_key(0);
    let stored_record = record(&store, Table::Blocks, &key);

    store.override_object(space, target, None);
    store.override_record(Table::Blocks, &key, None);
    store.override_head(Some(head(7, 9)));
    assert_eq!(read(&store, space, target), None);
    assert_eq!(read(&store, space, kept), Some(kept_bytes));
    assert_eq!(record(&store, Table::Blocks, &key), None);
    assert_eq!(store.head().unwrap(), Some(head(7, 9)));
    assert_eq!(store.recover().unwrap(), Some(head(7, 9)));

    let mut flipped = target_bytes.clone();
    flipped[0] ^= 1;
    store.override_object(space, target, Some(flipped.clone()));
    store.override_record(Table::Blocks, &key, Some(vec![1, 2, 3]));
    assert_eq!(read(&store, space, target), Some(flipped.clone()));
    assert_eq!(
        store.read_object_bounded(space, target, flipped.len()),
        Ok(Some(flipped.clone()))
    );
    assert_eq!(
        store
            .read_object_bounded(space, target, flipped.len() - 1)
            .unwrap_err()
            .kind,
        StorageErrorKind::Corrupt
    );
    assert_eq!(
        store
            .read_record_bounded(Table::Blocks, &key, 2)
            .unwrap_err()
            .kind,
        StorageErrorKind::Corrupt
    );

    store.forbid_unbounded_reads();
    let panics =
        |read: &dyn Fn()| std::panic::catch_unwind(std::panic::AssertUnwindSafe(read)).is_err();
    assert!(panics(&|| drop(store.read_object(space, target))));
    assert!(panics(&|| drop(store.read_record(Table::Blocks, &key))));

    store.clear_overrides();
    assert_eq!(
        store.read_object_bounded(space, target, usize::MAX),
        Ok(Some(target_bytes))
    );
    assert_eq!(
        store.read_record_bounded(Table::Blocks, &key, usize::MAX),
        Ok(stored_record)
    );
    assert_eq!(store.head().unwrap(), Some(head(0, 1)));
}

/// `fail_reads_after` and `skip_writes` let a number of calls through before
/// the fault applies, and the object-read hook is told of every object read,
/// failed ones included.
pub fn faulty_skips_precede_faults_and_the_hook_sees_object_reads(factory: &dyn StoreFactory) {
    let (store, _resources) = faulty(factory);
    store.set_latching(false);
    let objects: Vec<_> = (0..3)
        .map(|n| (SpaceId::Host, FIRST_LOCATOR + n, object("staged", n, 48)))
        .collect();
    store.skip_writes(1);
    store.push_commit_fault(CommitFault::NotCommitted(StorageErrorKind::Io));
    committed(store.stage_objects(FIRST_LOCATOR, &objects[..1]));
    not_committed(
        store.stage_objects(FIRST_LOCATOR + 1, &objects[1..2]),
        StorageErrorKind::Io,
    );
    committed(store.stage_objects(FIRST_LOCATOR + 1, &objects[1..]));

    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = seen.clone();
    store.set_object_read_hook(Some(Arc::new(move |space, locator: Locator| {
        log.lock().unwrap().push((space, locator));
    })));
    store.fail_reads_after(ReadScope::AllObjects, 2, StorageErrorKind::Io);
    for (space, locator, bytes) in &objects[..2] {
        assert_eq!(read(&store, *space, *locator), Some(bytes.clone()));
    }
    for _ in 0..2 {
        assert_eq!(
            store
                .read_object(SpaceId::Host, objects[2].1)
                .unwrap_err()
                .kind,
            StorageErrorKind::Io
        );
    }
    store.clear_read_faults();
    store.set_object_read_hook(None);
    assert_eq!(
        read(&store, SpaceId::Host, objects[2].1),
        Some(objects[2].2.clone())
    );
    let ids = |range: &[usize]| -> Vec<_> {
        range
            .iter()
            .map(|&n| (SpaceId::Host, objects[n].1))
            .collect()
    };
    assert_eq!(*seen.lock().unwrap(), ids(&[0, 1, 2, 2]));
    assert_eq!(store.injected().reads_failed, 2);
}

/// FaultyStore forwards limits and gates bounded calls before touching the
/// inner store, including absent lookups and failed-handle recovery.
pub fn faulty_bounded_reads_preserve_faults(factory: &dyn StoreFactory) {
    let (store, _resources) = faulty(factory);
    let batch = block_batch(&store, None, 0, 1);
    let (space, locator, bytes) = batch.objects[0].clone();
    committed(store.commit(&batch));
    store.fail_reads(ReadScope::Space(space), StorageErrorKind::Io, Some(1));
    let before = store.stats();
    let error = store.read_object_bounded(space, locator, 0).unwrap_err();
    assert_eq!(error.kind, StorageErrorKind::Io);
    assert_eq!(
        store
            .read_object_bounded(SpaceId::Host, locator, usize::MAX)
            .unwrap_err(),
        error
    );
    assert_eq!(
        store
            .read_record_bounded(Table::Manifests, &height_key(1), 0)
            .unwrap_err(),
        error
    );
    assert_eq!(store.stats().since(&before).object_reads(), 0);
    assert_eq!(store.stats().since(&before).record_reads, 0);
    assert_eq!(store.recover().unwrap(), Some(head(0, 1)));
    assert_eq!(
        store
            .load_object_bounded(space, locator, bytes.len())
            .unwrap(),
        bytes
    );
    store.fail_reads(ReadScope::Records, StorageErrorKind::Full, Some(1));
    let error = store
        .read_record_bounded(Table::Manifests, &height_key(0), 0)
        .unwrap_err();
    assert_eq!(error.kind, StorageErrorKind::Full);
    assert_eq!(
        store
            .read_object_bounded(space, locator, usize::MAX)
            .unwrap_err(),
        error
    );
    assert_eq!(store.recover().unwrap(), Some(head(0, 1)));
    assert_eq!(
        store
            .read_record_bounded(Table::Manifests, &height_key(0), 0)
            .unwrap_err()
            .kind,
        StorageErrorKind::Corrupt
    );
}
