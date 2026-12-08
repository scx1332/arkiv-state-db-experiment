//! Adversarial durable-facade lifecycle checks over controlled atomic stores.
//! These are engine boundary tests, not evidence of physical media durability.

use std::{
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use arkiv_db::{
    B256, Budget, Engine, EngineError, MapKind, PriceSchedule, Projection, Query, RootLocators,
    Snapshot, StateHeader, StorageError, StorageErrorKind, Term, Value, decode_exact,
    durable::{
        DurableEngine, DurableError, EngineManifest, Initialization, Options, Publication,
        Recovery, WriterState,
    },
};
use arkiv_db_memory::MemoryVersionedStore;
use arkiv_db_storage::{
    testing::{CommitFault, FaultyStore},
    versioned::{CommitBatch, CommitOutcome, Head, Health, SpaceId, Table, VersionedStore},
};
use arkiv_db_trie::{
    CodecError, EMPTY_ROOT_HASH, Locator, MemoryOnly, MerkleMap, ObjectSink, Probe, Staged,
    TrieKey, TrieValue,
};

use crate::support::{
    durable::{
        FAULTS_APPLIED, FAULTS_NOT_APPLIED, commit, committed, genesis, initialize, put_candidate,
        snapshot_id, value,
    },
    vocab::{OWNER, add_namespace, apply, key, name, ns, put},
};

type Faults = FaultyStore<MemoryVersionedStore>;

fn seeded() -> (Arc<Faults>, DurableEngine) {
    let store = Arc::new(FaultyStore::latching(MemoryVersionedStore::new()));
    let mut engine = initialize(store.clone(), Options::default());
    let candidate = put_candidate(&engine, b"old");
    commit(&mut engine, candidate);
    (store, engine)
}

fn storage_kind(error: DurableError) -> StorageErrorKind {
    match error {
        DurableError::Storage(error) => error.kind,
        other => panic!("expected storage error, got {other:?}"),
    }
}

#[test]
fn failed_health_cannot_be_bypassed_by_a_warm_cache_and_recovery_clears_it() {
    let (store, mut engine) = seeded();
    let pinned = engine.head_snapshot();
    assert_eq!(value(&pinned), b"old");
    let reads = store.stats().object_reads();
    assert_eq!(value(&pinned), b"old");
    assert_eq!(store.stats().object_reads(), reads);
    assert!(engine.stats().cache.hits > 0);
    assert!(engine.stats().cache.entries > 0);
    let doomed_branch = engine.begin(engine.head(), None).unwrap();
    store.latch(StorageError::new(
        StorageErrorKind::Io,
        "latched after warm reads",
    ));
    assert_eq!(
        pinned
            .try_get(ns(1), b"key", Budget::unlimited())
            .unwrap_err()
            .kind,
        StorageErrorKind::Io
    );
    assert_eq!(
        doomed_branch
            .try_get(ns(1), b"key", Budget::unlimited())
            .unwrap_err()
            .kind,
        StorageErrorKind::Io
    );
    assert!(doomed_branch.is_poisoned());
    assert!(engine.begin(engine.head(), None).is_err());
    assert_eq!(engine.recover().unwrap(), Recovery::Ready);
    assert_eq!(engine.stats().cache.entries, 0);
    assert_eq!(engine.stats().cache.retained_bytes, 0);
    assert_eq!(engine.stats().cache.generation, 1);
    assert_eq!(value(&pinned), b"old");
    assert!(store.stats().object_reads() > reads);
    assert!(
        doomed_branch
            .try_get(ns(1), b"key", Budget::unlimited())
            .is_err()
    );
    assert_eq!(doomed_branch.try_seal().unwrap_err(), EngineError::Poisoned);
}

#[test]
fn a_failed_store_and_every_recovery_reach_the_cached_manifests() {
    let (store, mut engine) = seeded();
    let candidate = put_candidate(&engine, b"new");
    commit(&mut engine, candidate);
    // The record reads of opening a snapshot, and its value.
    let opened = |engine: &DurableEngine, sequence: u64| {
        let before = store.stats();
        let snapshot = engine.snapshot(snapshot_id(sequence)).unwrap();
        let reads = store.stats().since(&before).record_reads;
        (reads, value(&snapshot))
    };
    assert_eq!(opened(&engine, 1), (0, b"old".to_vec()));
    // A failed store refuses the head and a cached height alike.
    store.latch(StorageError::new(StorageErrorKind::Io, "latched"));
    for sequence in [1, 2] {
        let refused = engine.snapshot(snapshot_id(sequence)).unwrap_err();
        assert_eq!(storage_kind(refused), StorageErrorKind::Io);
    }
    // A recovery forgets them: height 1 is read and validated again.
    assert_eq!(engine.recover().unwrap(), Recovery::Ready);
    assert_eq!(opened(&engine, 1), (4, b"old".to_vec()));
    assert_eq!(opened(&engine, 1), (0, b"old".to_vec()));
    assert_eq!(opened(&engine, 2), (0, b"new".to_vec()));
    // So does the recovery of a prepared publication.
    let candidate = put_candidate(&engine, b"newer");
    engine.prepare(candidate).unwrap();
    store.push_commit_fault(FAULTS_NOT_APPLIED[1]);
    assert!(matches!(
        engine.commit().unwrap(),
        Publication::Indeterminate(_)
    ));
    assert_eq!(engine.recover_pending().unwrap(), Recovery::RetryPrepared);
    assert_eq!(opened(&engine, 1), (4, b"old".to_vec()));
    assert_eq!(opened(&engine, 2), (0, b"new".to_vec()));
}

#[test]
fn failed_recovery_fences_cached_and_uncached_reads_until_validated_recovery() {
    let (store, mut engine) = seeded();
    let pinned = engine.head_snapshot();
    value(&pinned);
    store.fail_next_recoveries(1, StorageErrorKind::Io);
    assert_eq!(
        storage_kind(engine.recover().unwrap_err()),
        StorageErrorKind::Io
    );
    assert_eq!(engine.writer_state(), WriterState::Unavailable);
    assert_eq!(engine.stats().cache.entries, 0);
    assert!(pinned.try_get(ns(1), b"key", Budget::unlimited()).is_err());
    assert!(engine.snapshot(snapshot_id(1)).is_err());
    assert!(engine.begin(engine.head(), None).is_err());
    assert_eq!(engine.recover().unwrap(), Recovery::Ready);
    assert_eq!(engine.stats().cache.generation, 2);
    assert_eq!(value(&pinned), b"old");
}

#[test]
fn unchanged_parent_reauthorizes_only_the_owned_prepared_retry() {
    for fault in FAULTS_NOT_APPLIED {
        let (store, mut engine) = seeded();
        let candidate = put_candidate(&engine, b"new");
        let external_clone = candidate.clone();
        let expected = engine.prepare(candidate).unwrap();
        let published = engine.head_info();
        store.push_commit_fault(fault);
        let outcome = engine.commit().unwrap();
        assert!(matches!(
            outcome,
            Publication::NotCommitted(_) | Publication::Indeterminate(_)
        ));
        assert_eq!(engine.head_info(), published);
        assert!(engine.commit().is_err());
        assert!(engine.begin(engine.head(), None).is_err());
        assert_eq!(engine.recover_pending().unwrap(), Recovery::RetryPrepared);
        assert_eq!(engine.head_info(), published);
        assert_eq!(engine.commit().unwrap(), Publication::Committed(expected));
        assert_eq!(value(&engine.head_snapshot()), b"new");
        assert_eq!(
            engine.prepare(external_clone).unwrap_err().error,
            DurableError::StaleGeneration
        );
        assert_eq!(store.stats().committed, 3); // Genesis, seed, exactly one retry.
        assert_eq!(engine.stats().pending_payload_bytes, 0);
    }
}

#[test]
fn healthy_definite_noncommit_retries_the_exact_preparation_without_reexecution() {
    let (store, mut engine) = seeded();
    let candidate = put_candidate(&engine, b"new");
    let info = engine.prepare(candidate).unwrap();
    let before = engine.head_info();
    store.push_commit_fault(CommitFault::NotCommitted(StorageErrorKind::Conflict));
    assert!(
        matches!(engine.commit().unwrap(), Publication::NotCommitted(error) if error.kind == StorageErrorKind::Conflict)
    );
    assert_eq!(store.health(), Health::Available);
    assert_eq!(engine.writer_state(), WriterState::Prepared);
    assert_eq!(engine.head_info(), before);
    assert_eq!(engine.commit().unwrap(), Publication::Committed(info));
    assert_eq!(engine.head(), snapshot_id(2));
}

#[test]
fn applied_uncertainty_and_lost_ack_never_become_durable_success() {
    for fault in FAULTS_APPLIED {
        let (store, mut engine) = seeded();
        let candidate = put_candidate(&engine, b"new");
        let info = engine.prepare(candidate).unwrap();
        let before = engine.head_info();
        store.push_commit_fault(fault);
        assert!(matches!(
            engine.commit().unwrap(),
            Publication::Indeterminate(_)
        ));
        assert_eq!(engine.head_info(), before);
        assert_eq!(
            engine.recover_pending().unwrap(),
            Recovery::ObservedCommittedDurabilityUnknown(info)
        );
        assert_eq!(engine.writer_state(), WriterState::Uncertain);
        assert_eq!(engine.head_info(), before);
        assert_eq!(value(&engine.head_snapshot()), b"old");
        assert!(engine.commit().is_err());
        assert!(engine.discard_prepared().is_err());
        assert!(engine.begin(engine.head(), None).is_err());
        assert!(matches!(
            engine.snapshot(info.snapshot),
            Err(DurableError::Engine(EngineError::UnknownSnapshot(_)))
        ));
        // This volatile adapter models visibility only: no medium assurance is
        // inferred from the separate open below.
        let reopened = DurableEngine::open(store.clone(), genesis(), Options::default()).unwrap();
        assert_eq!(reopened.head_info(), info);
        assert_eq!(value(&reopened.head_snapshot()), b"new");
    }
}

#[test]
fn reader_recovery_rejects_old_candidates_but_keeps_pinned_snapshots_readable() {
    let (store, mut engine) = seeded();
    let candidate = put_candidate(&engine, b"old generation");
    let pinned = engine.head_snapshot();
    // The head's manifest is in memory: no record read, so the failure is
    // latched directly, and even the head is refused until recovery.
    store.latch(StorageError::new(StorageErrorKind::Io, "latched"));
    assert!(engine.snapshot(engine.head()).is_err());
    assert_eq!(engine.recover().unwrap(), Recovery::Ready);
    assert_eq!(
        engine.prepare(candidate).unwrap_err().error,
        DurableError::StaleGeneration
    );
    assert_eq!(value(&pinned), b"old");
    let candidate = put_candidate(&engine, b"new generation");
    commit(&mut engine, candidate);
    assert_eq!(value(&pinned), b"old");
}

#[test]
fn foreign_stale_and_reopened_candidates_are_rejected_without_a_commit() {
    let (store, mut engine) = seeded();
    let memory = Engine::new(PriceSchedule::FIXTURE);
    let foreign = memory.begin(memory.head(), None).unwrap().seal();
    assert_eq!(
        engine.prepare(foreign).unwrap_err().error,
        DurableError::Engine(EngineError::ForeignCandidate)
    );
    let stale = put_candidate(&engine, b"stale");
    let current = put_candidate(&engine, b"current");
    commit(&mut engine, current);
    assert!(matches!(
        engine.prepare(stale).unwrap_err().error,
        DurableError::Engine(EngineError::StaleHead { .. })
    ));
    let prereopen = put_candidate(&engine, b"prereopen");
    drop(engine);
    let mut reopened = DurableEngine::open(store.clone(), genesis(), Options::default()).unwrap();
    let commits = store.stats().committed;
    assert_eq!(
        reopened.prepare(prereopen).unwrap_err().error,
        DurableError::Engine(EngineError::ForeignCandidate)
    );
    assert_eq!(store.stats().committed, commits);
}

#[test]
fn initialization_failure_and_uncertainty_expose_only_recovery_tokens() {
    for fault in [
        CommitFault::NotCommitted(StorageErrorKind::Io),
        CommitFault::IndeterminateNotApplied(StorageErrorKind::Io),
    ] {
        let store = Arc::new(FaultyStore::latching(MemoryVersionedStore::new()));
        store.push_commit_fault(fault);
        let mut pending = match DurableEngine::initialize(
            store.clone(),
            genesis(),
            Options::default(),
        )
        .unwrap()
        {
            Initialization::NotCommitted { pending, .. }
            | Initialization::Indeterminate { pending, .. } => pending,
            other => panic!("unexpected success: {other:?}"),
        };
        assert!(DurableEngine::open(store.clone(), genesis(), Options::default()).is_err());
        assert!(pending.recover().unwrap());
        let engine = committed(pending.commit().unwrap());
        assert_eq!(engine.head(), snapshot_id(0));
        assert_eq!(store.stats().committed, 1);
    }
    for fault in FAULTS_APPLIED {
        let store = Arc::new(FaultyStore::latching(MemoryVersionedStore::new()));
        store.push_commit_fault(fault);
        let mut pending = match DurableEngine::initialize(
            store.clone(),
            genesis(),
            Options::default(),
        )
        .unwrap()
        {
            Initialization::Indeterminate { pending, .. } => pending,
            other => panic!("unexpected outcome: {other:?}"),
        };
        assert!(!pending.recover().unwrap());
        assert!(matches!(
            pending.commit(),
            Err(DurableError::WriterUnavailable)
        ));
        // The token was consumed/dropped above. This separate open checks only
        // the volatile adapter's retained complete genesis, not disk durability.
        let reopened = DurableEngine::open(store, genesis(), Options::default()).unwrap();
        assert_eq!(reopened.head(), snapshot_id(0));
    }
}

/// A store whose reads can be replaced, with the normal atomic write path.
/// Unbounded reads panic, so a facade regression cannot accidentally exercise
/// a post-copy size check.
fn corruptible_store() -> Arc<Faults> {
    let store = FaultyStore::new(MemoryVersionedStore::new());
    store.forbid_unbounded_reads();
    Arc::new(store)
}

fn corruptible() -> (Arc<Faults>, DurableEngine) {
    let store = corruptible_store();
    let mut engine = initialize(store.clone(), Options::default());
    for text in [b"first".as_slice(), b"second"] {
        let candidate = put_candidate(&engine, text);
        commit(&mut engine, candidate);
    }
    (store, engine)
}

#[test]
fn missing_old_manifest_is_corruption_while_future_snapshot_is_unknown() {
    let (store, engine) = corruptible();
    store.override_record(Table::Manifests, &1_u64.to_be_bytes(), None);
    // The engine that committed height 1 holds its manifest and does not
    // read it again; a reopened one reads it and finds it missing.
    drop(engine);
    let engine = DurableEngine::open(store.clone(), genesis(), Options::default()).unwrap();
    assert_eq!(
        storage_kind(engine.snapshot(snapshot_id(1)).unwrap_err()),
        StorageErrorKind::Corrupt
    );
    assert!(matches!(
        engine.snapshot(snapshot_id(3)),
        Err(DurableError::Engine(EngineError::UnknownSnapshot(_)))
    ));
    assert_eq!(value(&engine.head_snapshot()), b"second");
}

#[test]
fn metadata_and_manifest_damage_is_rejected_on_open() {
    let (store, engine) = corruptible();
    let head = engine.head_info();
    let manifest_key = head.snapshot.sequence().to_be_bytes().to_vec();
    let original_manifest = store
        .inner()
        .read_record(Table::Manifests, &manifest_key)
        .unwrap()
        .unwrap();
    let original_genesis = store
        .inner()
        .read_record(Table::Meta, b"engine/genesis")
        .unwrap()
        .unwrap();
    let mut bad_digest = original_manifest.clone();
    *bad_digest.last_mut().unwrap() ^= 1;
    let mut wrong_genesis = original_genesis.clone();
    *wrong_genesis.last_mut().unwrap() ^= 1;
    let cases = [
        (Table::Meta, b"engine/profile".to_vec(), None),
        (
            Table::Meta,
            b"engine/profile".to_vec(),
            Some(b"ARKENG01".to_vec()),
        ),
        (Table::Meta, b"engine/profile".to_vec(), Some(vec![0; 13])),
        (Table::Meta, b"engine/genesis".to_vec(), Some(wrong_genesis)),
        (
            Table::Meta,
            b"engine/genesis".to_vec(),
            Some(original_genesis[..original_genesis.len() - 1].to_vec()),
        ),
        (Table::Manifests, manifest_key.clone(), None),
        (Table::Manifests, manifest_key.clone(), Some(bad_digest)),
        (
            Table::Manifests,
            manifest_key.clone(),
            Some(original_manifest[..original_manifest.len() - 1].to_vec()),
        ),
        (
            Table::Manifests,
            manifest_key,
            Some([original_manifest.as_slice(), &[0]].concat()),
        ),
        (Table::BlockIndex, head.commit_id.as_slice().to_vec(), None),
        (
            Table::BlockIndex,
            head.commit_id.as_slice().to_vec(),
            Some(99_u64.to_be_bytes().to_vec()),
        ),
    ];
    for (table, key, bytes) in cases {
        store.override_record(table, &key, bytes);
        assert_eq!(
            storage_kind(
                DurableEngine::open(store.clone(), genesis(), Options::default()).unwrap_err()
            ),
            StorageErrorKind::Corrupt,
            "{table:?}/{key:?}"
        );
        store.clear_overrides();
    }
    store.override_head(Some(Head {
        height: 2,
        hash: [0x99; 32],
    }));
    assert_eq!(
        storage_kind(DurableEngine::open(store, genesis(), Options::default()).unwrap_err()),
        StorageErrorKind::Corrupt
    );
}

#[test]
fn expected_identity_and_unknown_complete_versions_are_incompatible() {
    let (store, _) = corruptible();
    let mut expected = genesis();
    expected.deployment[0] ^= 1;
    assert_eq!(
        storage_kind(DurableEngine::open(store.clone(), expected, Options::default()).unwrap_err()),
        StorageErrorKind::Incompatible
    );
    let mut expected = genesis();
    expected.limits.max_cells += 1;
    assert_eq!(
        storage_kind(DurableEngine::open(store.clone(), expected, Options::default()).unwrap_err()),
        StorageErrorKind::Incompatible
    );
    let mut bytes = b"ARKENG01".to_vec();
    bytes.extend_from_slice(&2_u32.to_be_bytes());
    store.override_record(Table::Meta, b"engine/profile", Some(bytes));
    assert_eq!(
        storage_kind(
            DurableEngine::open(store.clone(), genesis(), Options::default()).unwrap_err()
        ),
        StorageErrorKind::Incompatible
    );
    assert_eq!(
        storage_kind(DurableEngine::initialize(store, genesis(), Options::default()).unwrap_err()),
        StorageErrorKind::Incompatible
    );
}

#[test]
fn a_store_of_an_earlier_layout_is_refused_naming_both_versions() {
    let (store, _) = corruptible();
    let mut envelope = genesis().envelope();
    // The layout version follows the eight-byte profile magic; a layout-2
    // store is refused before anything of it is interpreted.
    envelope[8..12].copy_from_slice(&2u32.to_be_bytes());
    store.override_record(Table::Meta, b"engine/genesis", Some(envelope));
    let error = DurableEngine::open(store, genesis(), Options::default()).unwrap_err();
    let message = error.to_string();
    assert_eq!(storage_kind(error), StorageErrorKind::Incompatible);
    assert!(
        message.contains("unsupported engine profile version 2: this build reads version 3"),
        "{message}"
    );
}

#[test]
fn missing_corrupt_and_oversized_objects_are_never_absence_answers() {
    for corruption in [None, Some(vec![0; 20]), Some(vec![0; 1024 * 1024 + 1])] {
        let (store, engine) = corruptible();
        let root = engine.head_roots().catalog.unwrap();
        let cached_before = engine.stats().cache.entries;
        store.override_object(SpaceId::Catalog, root, corruption.clone());
        let error = engine
            .head_snapshot()
            .try_get(ns(1), b"key", Budget::unlimited())
            .unwrap_err();
        assert_eq!(
            error.kind,
            if corruption.is_none() {
                StorageErrorKind::Missing
            } else {
                StorageErrorKind::Corrupt
            }
        );
        assert_eq!(engine.stats().cache.entries, cached_before);
    }
}

#[test]
fn unexpected_head_during_recovery_is_fenced_and_cannot_rebase_pending_work() {
    let (store, mut engine) = seeded();
    let candidate = put_candidate(&engine, b"pending");
    engine.prepare(candidate).unwrap();
    store.push_commit_fault(CommitFault::NotCommitted(StorageErrorKind::Io));
    engine.commit().unwrap();
    let parent = store.inner().head().unwrap().unwrap();
    // Deliberately violate exclusive-writer ownership to test the CAS fence.
    assert_eq!(
        store.inner().commit(&CommitBatch::new(
            Some(parent),
            Head {
                height: parent.height + 7,
                hash: [0xcc; 32]
            },
            store.inner().next_locator().unwrap(),
        )),
        CommitOutcome::Committed
    );
    assert!(engine.recover_pending().is_err());
    assert_eq!(engine.writer_state(), WriterState::Unavailable);
    assert_eq!(engine.head(), snapshot_id(1));
    assert!(engine.commit().is_err());
    assert!(
        engine
            .head_snapshot()
            .try_get(ns(1), b"key", Budget::unlimited())
            .is_err()
    );
}

#[test]
fn preparation_caps_fail_before_commit_and_return_the_candidate() {
    let store = Arc::new(MemoryVersionedStore::new());
    let engine = initialize(store.clone(), Options::default());
    drop(engine);
    for options in [
        Options {
            prepare_objects: 0,
            ..Options::default()
        },
        Options {
            prepare_visits: 0,
            ..Options::default()
        },
        Options {
            prepare_bytes: 0,
            ..Options::default()
        },
    ] {
        let mut engine = DurableEngine::open(store.clone(), genesis(), options).unwrap();
        let candidate = put_candidate(&engine, b"new");
        let receipts = candidate.receipts().to_vec();
        let before = store.stats();
        let error = engine.prepare(candidate).unwrap_err();
        assert!(matches!(error.error, DurableError::ResourceLimit(_)));
        assert_eq!(error.candidate.receipts(), receipts);
        assert_eq!(engine.head(), snapshot_id(0));
        assert_eq!(engine.writer_state(), WriterState::Ready);
        assert_eq!(engine.stats().pending_payload_bytes, 0);
        assert_eq!(store.stats().committed, before.committed);
        assert_eq!(store.stats().not_committed, before.not_committed);
        assert_eq!(store.stats().object_reads(), before.object_reads());
    }
}

#[test]
fn oversized_raw_value_is_rejected_without_storage_work_or_state_publication() {
    let store = Arc::new(MemoryVersionedStore::new());
    let mut profile = genesis();
    profile.max_object_bytes = 1024;
    let mut engine =
        committed(DurableEngine::initialize(store.clone(), profile, Options::default()).unwrap());
    let candidate = put_candidate(&engine, &vec![0x55; 1024]);
    let receipts = candidate.receipts().to_vec();
    let before = store.stats();
    let failure = engine.prepare(candidate).unwrap_err();
    assert!(matches!(failure.error, DurableError::ResourceLimit(_)));
    assert_eq!(failure.candidate.receipts(), receipts);
    assert_eq!(store.stats().committed, before.committed);
    assert_eq!(store.stats().object_reads(), before.object_reads());
    assert_eq!(engine.head(), snapshot_id(0));
    assert_eq!(engine.stats().last_preparation.preflight_visits, 0);
}

#[test]
fn self_consistent_manifest_digests_do_not_bypass_semantic_validation() {
    let (store, engine) = corruptible();
    let key = engine.head().sequence().to_be_bytes().to_vec();
    let bytes = store
        .inner()
        .read_record(Table::Manifests, &key)
        .unwrap()
        .unwrap();
    let original: EngineManifest = decode_exact(&bytes[..bytes.len() - 32]).unwrap();
    let mut cases = Vec::new();
    let mut modified = original.clone();
    modified.state_root = B256::ZERO;
    cases.push(modified);
    let mut modified = original.clone();
    modified.genesis = B256::ZERO;
    cases.push(modified);
    let mut modified = original.clone();
    modified.parent = None;
    cases.push(modified);
    let mut modified = original.clone();
    modified.parent.as_mut().unwrap().0 = 0;
    cases.push(modified);
    let mut modified = original.clone();
    modified.parent.as_mut().unwrap().1 = engine.snapshot(snapshot_id(0)).unwrap().state_root();
    cases.push(modified);
    let mut modified = original.clone();
    modified.state.next_namespace = 0;
    modified.state_root = modified.state.root();
    cases.push(modified);
    let mut modified = original;
    modified.state.catalog_len = 0;
    modified.state_root = modified.state.root();
    cases.push(modified);
    for manifest in cases {
        store.override_record(Table::Manifests, &key, Some(manifest.envelope()));
        assert_eq!(
            storage_kind(
                DurableEngine::open(store.clone(), genesis(), Options::default()).unwrap_err()
            ),
            StorageErrorKind::Corrupt
        );
    }
}

#[test]
fn impossible_persisted_genesis_is_corrupt_but_invalid_requested_config_is_incompatible() {
    let (store, _) = corruptible();
    let mut invalid = genesis();
    invalid.max_object_bytes = 0;
    store.override_record(Table::Meta, b"engine/genesis", Some(invalid.envelope()));
    assert_eq!(
        storage_kind(
            DurableEngine::open(store.clone(), genesis(), Options::default()).unwrap_err()
        ),
        StorageErrorKind::Corrupt
    );
    assert_eq!(
        storage_kind(DurableEngine::open(store, invalid, Options::default()).unwrap_err()),
        StorageErrorKind::Incompatible
    );
    for max in [0, u64::MAX] {
        let store = Arc::new(MemoryVersionedStore::new());
        let mut invalid = genesis();
        invalid.max_object_bytes = max;
        assert_eq!(
            storage_kind(
                DurableEngine::initialize(store.clone(), invalid, Options::default()).unwrap_err()
            ),
            StorageErrorKind::Incompatible
        );
        assert_eq!(store.stats().committed, 0);
        assert_eq!(store.head().unwrap(), None);
    }
}

#[test]
fn partial_initialization_records_are_not_treated_as_a_fresh_store() {
    let store = corruptible_store();
    store.override_record(
        Table::Meta,
        b"engine/profile",
        Some([b"ARKENG01".as_slice(), &1_u32.to_be_bytes()].concat()),
    );
    assert_eq!(
        storage_kind(
            DurableEngine::initialize(store.clone(), genesis(), Options::default()).unwrap_err()
        ),
        StorageErrorKind::Incompatible
    );
    assert_eq!(
        storage_kind(
            DurableEngine::open(store.clone(), genesis(), Options::default()).unwrap_err()
        ),
        StorageErrorKind::Corrupt
    );
    assert_eq!(store.stats().committed, 0);
}

#[test]
fn exact_preparation_boundaries_accept_and_one_less_rejects() {
    let store = Arc::new(MemoryVersionedStore::new());
    let mut engine = initialize(store.clone(), Options::default());
    let candidate = put_candidate(&engine, &vec![0x55; 1024]);
    let expected = engine.prepare(candidate).unwrap();
    let stats = engine.stats().last_preparation;
    engine.discard_prepared().unwrap();
    drop(engine);
    for deficit in [0, 1] {
        for options in [
            Options {
                prepare_bytes: stats.payload_bytes - deficit,
                ..Options::default()
            },
            Options {
                prepare_objects: stats.objects - deficit,
                ..Options::default()
            },
            Options {
                prepare_visits: stats.preflight_visits - deficit as u64,
                ..Options::default()
            },
        ] {
            let mut engine = DurableEngine::open(store.clone(), genesis(), options).unwrap();
            let candidate = put_candidate(&engine, &vec![0x55; 1024]);
            let prepared = engine.prepare(candidate);
            if deficit == 0 {
                assert_eq!(prepared.unwrap(), expected);
            } else {
                assert!(matches!(
                    prepared.unwrap_err().error,
                    DurableError::ResourceLimit(_)
                ));
            }
            assert_eq!(engine.head(), snapshot_id(0));
            assert_eq!(store.stats().committed, 1);
        }
    }
}

#[test]
fn encoded_object_ceiling_includes_trie_framing_and_persists_on_reopen() {
    let baseline = Arc::new(MemoryVersionedStore::new());
    let engine = initialize(baseline, Options::default());
    let candidate = put_candidate(&engine, &vec![0x55; 1024]);
    let largest = candidate
        .staged_objects()
        .iter()
        .map(|object| object.bytes.len())
        .max()
        .unwrap();
    assert!(largest > 1024);
    for deficit in [0, 1] {
        let store = Arc::new(MemoryVersionedStore::new());
        let mut profile = genesis();
        profile.max_object_bytes = (largest - deficit) as u64;
        let mut engine = committed(
            DurableEngine::initialize(store.clone(), profile.clone(), Options::default()).unwrap(),
        );
        let candidate = put_candidate(&engine, &vec![0x55; 1024]);
        if deficit == 0 {
            commit(&mut engine, candidate);
            drop(engine);
            let reopened = DurableEngine::open(store, profile, Options::default()).unwrap();
            assert_eq!(value(&reopened.head_snapshot()), vec![0x55; 1024]);
        } else {
            assert!(matches!(
                engine.prepare(candidate).unwrap_err().error,
                DurableError::ResourceLimit(_)
            ));
            assert_eq!(store.stats().committed, 1);
        }
    }
}

#[test]
fn cache_payload_and_entries_stay_within_configured_bounds() {
    for (bytes, entries) in [(0, 0), (512, 1), (512, 3), (2048, 17)] {
        let store = Arc::new(MemoryVersionedStore::new());
        let options = Options {
            cache_bytes: bytes,
            cache_entries: entries,
            ..Options::default()
        };
        let mut engine = initialize(store, options);
        let mut branch = engine.begin(engine.head(), None).unwrap();
        add_namespace(&mut branch, OWNER, "alpha");
        for i in 0_u8..50 {
            apply(&mut branch, OWNER, put(ns(1), &[i], &[i; 64]));
        }
        commit(&mut engine, branch.seal());
        let snapshot = engine.head_snapshot();
        for i in (0_u8..50).chain((0_u8..50).rev()) {
            assert_eq!(
                snapshot
                    .try_get(ns(1), &[i], Budget::unlimited())
                    .unwrap()
                    .unwrap()
                    .value,
                Some(vec![i; 64])
            );
            let stats = engine.stats().cache;
            assert!(stats.entries <= entries);
            assert!(stats.peak_entries <= entries);
            assert!(stats.retained_bytes <= bytes);
            assert!(stats.peak_retained_bytes <= bytes);
        }
    }
}

#[test]
fn identical_object_hashes_in_other_namespaces_cannot_fill_a_missing_object() {
    let store = corruptible_store();
    let mut engine = initialize(store.clone(), Options::default());
    let mut branch = engine.begin(engine.head(), None).unwrap();
    for name in ["alpha", "beta"] {
        let namespace = add_namespace(&mut branch, OWNER, name);
        apply(&mut branch, OWNER, put(namespace, b"key", b"same"));
    }
    commit(&mut engine, branch.seal());
    let snapshot = engine.head_snapshot();
    let second = ns(2);
    let first_root = snapshot
        .try_namespace_roots(ns(1))
        .unwrap()
        .unwrap()
        .records
        .0;
    let second_root = snapshot
        .try_namespace_roots(second)
        .unwrap()
        .unwrap()
        .records
        .0;
    assert_eq!(first_root, second_root);
    assert_eq!(value(&snapshot), b"same");
    let second_at = snapshot_locator(&snapshot, second);
    let _ = second_root;
    store.override_object(SpaceId::Namespace(2), second_at, None);
    assert_eq!(
        snapshot
            .try_get(second, b"key", Budget::unlimited())
            .unwrap_err()
            .kind,
        StorageErrorKind::Missing
    );
}

/// The locator of the root of `namespace`'s raw record map in `snapshot`,
/// as its catalog leaf names it.
fn snapshot_locator(snapshot: &Snapshot, namespace: arkiv_db::NamespaceId) -> Locator {
    snapshot
        .try_namespace_root_locators(namespace)
        .unwrap()
        .unwrap()[0]
        .unwrap()
}

/// A raw value that names the nested roots at the given locators, as an
/// engine value naming committed maps does: for crafted catalog leaves and
/// term entries.
#[derive(Clone, Debug)]
struct Naming(Vec<u8>, Vec<Locator>);

impl TrieValue for Naming {
    fn encode(&self) -> Vec<u8> {
        self.0.clone()
    }

    fn decode(_: &[u8]) -> Result<Self, CodecError> {
        Err(CodecError::new("written only"))
    }

    fn nested_count(&self) -> usize {
        self.1.len()
    }

    fn stage_nested(&self, _: &mut dyn ObjectSink, locators: &mut Vec<Locator>) {
        locators.extend_from_slice(&self.1);
    }
}

fn raw_map<K: TrieKey>(key: &K, value: Vec<u8>) -> MerkleMap<K, Vec<u8>> {
    MerkleMap::new()
        .insert(key, value, &MemoryOnly, &mut Probe::new())
        .unwrap()
        .0
}

fn naming_map<K: TrieKey>(key: &K, value: Vec<u8>, nested: Vec<Locator>) -> MerkleMap<K, Naming> {
    MerkleMap::new()
        .insert(key, Naming(value, nested), &MemoryOnly, &mut Probe::new())
        .unwrap()
        .0
}

/// Crafted objects of several maps under one counter, from locator 1 (the
/// crafted state's file holds no other object).
#[derive(Default)]
struct Crafted {
    objects: Vec<(SpaceId, Locator, Vec<u8>)>,
}

impl Crafted {
    /// Stages `map` into `space`; returns its root's locator.
    fn map<K: TrieKey, V: TrieValue>(&mut self, map: &MerkleMap<K, V>, space: SpaceId) -> Locator {
        let mut staged = Staged::starting_at(self.objects.len() as u64 + 1);
        let root = map.stage(&mut staged).unwrap();
        self.objects.extend(
            staged
                .into_objects()
                .into_iter()
                .map(|object| (space, object.locator, object.stored)),
        );
        root
    }
}

fn crafted_snapshot(header: StateHeader, crafted: Crafted, roots: RootLocators) -> Snapshot {
    crafted_engine(header, crafted.objects, roots, Options::default()).head_snapshot()
}

fn crafted_engine(
    header: StateHeader,
    objects: Vec<(SpaceId, Locator, Vec<u8>)>,
    roots: RootLocators,
    options: Options,
) -> DurableEngine {
    let store = Arc::new(MemoryVersionedStore::new());
    let engine = initialize(store.clone(), Options::default());
    let parent = engine.head_info();
    drop(engine);
    let manifest = EngineManifest {
        genesis: genesis().id(),
        sequence: 1,
        parent: Some((0, parent.commit_id)),
        state_root: header.root(),
        state: header,
    };
    let mut batch = CommitBatch::new(
        store.head().unwrap(),
        Head {
            height: 1,
            hash: manifest.id().0,
        },
        store.next_locator().unwrap(),
    );
    batch.objects = objects;
    batch.put_record(Table::Manifests, 1_u64.to_be_bytes(), manifest.envelope());
    batch.put_record(
        Table::Meta,
        "engine/state-roots/0000000000000001",
        roots.encode().to_vec(),
    );
    batch.put_record(Table::BlockIndex, manifest.id().0, 1_u64.to_be_bytes());
    assert_eq!(store.commit(&batch), CommitOutcome::Committed);
    let before = store.stats().object_reads();
    let engine = DurableEngine::open(store.clone(), genesis(), options).unwrap();
    assert_eq!(store.stats().object_reads(), before);
    engine
}

#[test]
fn zero_cache_bytes_never_retains_even_hash_valid_empty_objects() {
    let empty_hash = alloy_primitives::keccak256(b"");
    let mut header = genesis().initial_header();
    header.host_root = empty_hash;
    header.host_len = 1;
    let engine = crafted_engine(
        header,
        vec![(SpaceId::Host, 1, Vec::new())],
        RootLocators {
            catalog: None,
            host: Some(1),
        },
        Options {
            cache_bytes: 0,
            ..Options::default()
        },
    );
    // The content hash passes, but an empty byte string is no trie node.
    // Disabling retention must cover this path before typed decoding fails.
    assert_eq!(
        engine
            .head_snapshot()
            .try_host_get(&[0; 32])
            .unwrap_err()
            .kind,
        StorageErrorKind::Corrupt
    );
    let stats = engine.stats().cache;
    assert_eq!(stats.entries, 0);
    assert_eq!(stats.container_bytes, 0);
    assert_eq!(stats.retained_bytes, 0);
}

/// A catalog of namespace 1 whose leaf names the four maps `handles`
/// (root, entries, root locator).
fn catalog(handles: [(B256, u64, Option<Locator>); 4]) -> MerkleMap<u64, Naming> {
    let mut leaf = 1_u64.to_be_bytes().to_vec();
    leaf.extend(5_u32.to_be_bytes());
    leaf.extend(b"alpha");
    leaf.extend(OWNER.as_bytes());
    leaf.extend(0_u64.to_be_bytes());
    leaf.extend(2_u64.to_be_bytes());
    let mut nested = Vec::new();
    for (root, len, locator) in handles {
        leaf.extend(root);
        leaf.extend(len.to_be_bytes());
        nested.extend(locator);
    }
    naming_map(&1_u64, leaf, nested)
}

#[test]
fn content_addressed_but_malformed_host_row_and_posting_values_are_corruption() {
    let host = raw_map(&[0_u8; 32], vec![0, 0, 0, 1]); // Blob length 1, no byte.
    let mut header = genesis().initial_header();
    header.host_root = host.root_hash();
    header.host_len = 1;
    let mut crafted = Crafted::default();
    let host_at = crafted.map(&host, SpaceId::Host);
    let snapshot = crafted_snapshot(
        header,
        crafted,
        RootLocators {
            catalog: None,
            host: Some(host_at),
        },
    );
    assert_eq!(
        snapshot.try_host_get(&[0; 32]).unwrap_err().kind,
        StorageErrorKind::Corrupt
    );

    let key = key(b"r");
    let keys = raw_map(&[1, b'r'], 1_u64.to_be_bytes().to_vec());
    let rows = raw_map(&1_u64, vec![1, b'r', 0, 0, 0, 1]); // One cell with no encoding.
    let mut crafted = Crafted::default();
    let keys_at = crafted.map(&keys, SpaceId::Namespace(1));
    let rows_at = crafted.map(&rows, SpaceId::Namespace(1));
    let directory = catalog([
        (EMPTY_ROOT_HASH, 0, None),
        (keys.root_hash(), 1, Some(keys_at)),
        (rows.root_hash(), 1, Some(rows_at)),
        (EMPTY_ROOT_HASH, 0, None),
    ]);
    let mut header = genesis().initial_header();
    header.catalog_root = directory.root_hash();
    header.catalog_len = 1;
    header.next_namespace = 2;
    let catalog_at = crafted.map(&directory, SpaceId::Catalog);
    let snapshot = crafted_snapshot(
        header,
        crafted,
        RootLocators {
            catalog: Some(catalog_at),
            host: None,
        },
    );
    assert_eq!(
        snapshot
            .try_get_record(ns(1), &key, &Projection::ALL, Budget::unlimited())
            .unwrap_err()
            .kind,
        StorageErrorKind::Corrupt
    );

    // The term key of `kind = 1u64`: name ‖ 00 ‖ tag ‖ presence ‖ value.
    let mut term_key = b"kind\0".to_vec();
    term_key.extend([Value::U64(1).tag().id(), 1]);
    term_key.extend(1_u64.to_be_bytes());
    let term_key: [u8; 15] = term_key.try_into().unwrap();
    // A direct posting whose ids are out of order, and chunked postings
    // whose directory holds a container of odd length, a bitmap of fewer
    // than 1,024 ids, or a chunk no record id has: all content-addressed,
    // all malformed.
    let ids =
        |ordinals: &[u64]| -> Vec<u8> { ordinals.iter().flat_map(|n| n.to_be_bytes()).collect() };
    let mut few = vec![0u8; 2_048];
    few[0] = 0x7f;
    // (what, a direct posting's bytes, or a directory for a chunked one)
    type Case = (&'static str, Vec<u8>, Option<MerkleMap<u64, Vec<u8>>>);
    let cases: Vec<Case> = vec![
        ("direct ids out of order", ids(&[2, 5, 3]), None),
        (
            "odd container",
            Vec::new(),
            Some(raw_map(&0_u64, vec![0, 1, 2])),
        ),
        ("sparse bitmap", Vec::new(), Some(raw_map(&0_u64, few))),
        (
            "chunk without ids",
            Vec::new(),
            Some(raw_map(&(1_u64 << 50), vec![0, 1])),
        ),
    ];
    for (what, direct, directory) in cases {
        let mut crafted = Crafted::default();
        let (value, nested) = match &directory {
            None => (direct, Vec::new()),
            Some(directory) => (
                [&8u64.to_be_bytes()[..], directory.root_hash().as_slice()].concat(),
                vec![crafted.map(directory, SpaceId::Namespace(1))],
            ),
        };
        let terms = naming_map(&term_key, value, nested);
        let terms_at = crafted.map(&terms, SpaceId::Namespace(1));
        let catalog = catalog([
            (EMPTY_ROOT_HASH, 0, None),
            (EMPTY_ROOT_HASH, 0, None),
            (EMPTY_ROOT_HASH, 0, None),
            (terms.root_hash(), 1, Some(terms_at)),
        ]);
        let mut header = genesis().initial_header();
        header.catalog_root = catalog.root_hash();
        header.catalog_len = 1;
        header.next_namespace = 2;
        let catalog_at = crafted.map(&catalog, SpaceId::Catalog);
        let snapshot = crafted_snapshot(
            header,
            crafted,
            RootLocators {
                catalog: Some(catalog_at),
                host: None,
            },
        );
        let query = Query::all(vec![arkiv_db::Literal::of(Term::eq(
            name("kind"),
            Value::U64(1),
        ))]);
        assert_eq!(
            snapshot
                .try_count(ns(1), &query, Budget::unlimited())
                .unwrap_err()
                .kind,
            StorageErrorKind::Corrupt,
            "{what}"
        );
    }
}

#[test]
fn sequence_exhaustion_fails_before_hashing_staging_or_commit() {
    let (store, engine) = corruptible();
    let state = engine.head_snapshot().state_header();
    let roots = engine.head_roots();
    drop(engine);
    // Point-read fixture for the terminal numeric sequence; no history scan
    // or 2^64 physical publications are needed to test overflow admission.
    store.override_record(
        Table::Meta,
        format!("engine/state-roots/{:016x}", u64::MAX).as_bytes(),
        Some(roots.encode().to_vec()),
    );
    let parent_id = B256::repeat_byte(0xab);
    let manifest = EngineManifest {
        genesis: genesis().id(),
        sequence: u64::MAX,
        parent: Some((u64::MAX - 1, parent_id)),
        state_root: state.root(),
        state,
    };
    store.override_record(
        Table::Manifests,
        &u64::MAX.to_be_bytes(),
        Some(manifest.envelope()),
    );
    store.override_record(
        Table::BlockIndex,
        manifest.id().as_slice(),
        Some(u64::MAX.to_be_bytes().to_vec()),
    );
    store.override_record(
        Table::BlockIndex,
        parent_id.as_slice(),
        Some((u64::MAX - 1).to_be_bytes().to_vec()),
    );
    store.override_head(Some(Head {
        height: u64::MAX,
        hash: manifest.id().0,
    }));
    let mut engine = DurableEngine::open(store.clone(), genesis(), Options::default()).unwrap();
    assert_eq!(
        engine.snapshot_count(),
        Err(DurableError::SequenceExhausted)
    );
    let candidate = engine.begin(engine.head(), None).unwrap().seal();
    let before = store.stats();
    assert_eq!(
        engine.prepare(candidate).unwrap_err().error,
        DurableError::SequenceExhausted
    );
    assert_eq!(store.stats().object_reads(), before.object_reads());
    assert_eq!(store.stats().committed, before.committed);
    assert_eq!(engine.head(), snapshot_id(u64::MAX));
}

/// An engine over a latching store holding `keys` raw records, with a cold
/// cache.
fn hooked(keys: u8) -> (Arc<Faults>, DurableEngine) {
    let store = Arc::new(FaultyStore::latching(MemoryVersionedStore::new()));
    let mut engine = initialize(store.clone(), Options::default());
    let mut branch = engine.begin(engine.head(), None).unwrap();
    add_namespace(&mut branch, OWNER, "alpha");
    for i in 0..keys {
        apply(&mut branch, OWNER, put(ns(1), &[i], &[i; 48]));
    }
    commit(&mut engine, branch.seal());
    assert_eq!(engine.recover().unwrap(), Recovery::Ready);
    assert_eq!(engine.stats().cache.entries, 0);
    (store, engine)
}

fn get(snapshot: &Snapshot, key: u8) -> Result<Vec<u8>, StorageErrorKind> {
    snapshot
        .try_get(ns(1), &[key], Budget::unlimited())
        .map(|record| record.unwrap().value.unwrap())
        .map_err(|error| error.kind)
}

/// Waits until `count` threads arrived, or `timeout` passed; true if all did.
struct Rendezvous {
    arrived: Mutex<usize>,
    all: Condvar,
    count: usize,
}

impl Rendezvous {
    fn new(count: usize) -> Arc<Self> {
        Arc::new(Self {
            arrived: Mutex::new(0),
            all: Condvar::new(),
            count,
        })
    }

    fn arrive(&self, timeout: Duration) -> bool {
        let mut arrived = self.arrived.lock().unwrap();
        *arrived += 1;
        self.all.notify_all();
        let (arrived, _) = self
            .all
            .wait_timeout_while(arrived, timeout, |arrived| *arrived < self.count)
            .unwrap();
        *arrived >= self.count
    }
}

#[test]
fn concurrent_readers_are_inside_the_store_read_at_the_same_time() {
    let (store, engine) = hooked(16);
    let snapshot = engine.head_snapshot();
    let rendezvous = Rendezvous::new(2);
    let met = Arc::new(AtomicUsize::new(0));
    let entered = Arc::new(AtomicUsize::new(0));
    let hook = {
        let (rendezvous, met, entered) = (rendezvous, met.clone(), entered.clone());
        // Only each thread's first read waits: a serialized context would
        // let the second reader in only after the first gave up.
        move |_: SpaceId, _: Locator| {
            thread_local!(static WAITED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) });
            if !WAITED.with(|waited| waited.replace(true)) {
                entered.fetch_add(1, Ordering::SeqCst);
                if rendezvous.arrive(Duration::from_secs(10)) {
                    met.fetch_add(1, Ordering::SeqCst);
                }
            }
        }
    };
    store.set_object_read_hook(Some(Arc::new(hook)));
    thread::scope(|scope| {
        let readers: Vec<_> = [3_u8, 11]
            .into_iter()
            .map(|key| {
                let snapshot = snapshot.clone();
                scope.spawn(move || get(&snapshot, key))
            })
            .collect();
        for (reader, key) in readers.into_iter().zip([3_u8, 11]) {
            assert_eq!(reader.join().unwrap(), Ok(vec![key; 48]));
        }
    });
    store.set_object_read_hook(None);
    assert_eq!(entered.load(Ordering::SeqCst), 2);
    assert_eq!(
        met.load(Ordering::SeqCst),
        2,
        "both readers were inside a store read at once"
    );
    // Racing misses of one node keep one retained copy.
    let stats = engine.stats().cache;
    assert!(stats.entries > 0 && stats.hits + stats.misses > 0);
}

#[test]
fn recovery_waits_for_an_in_flight_reader() {
    let (store, mut engine) = hooked(16);
    let recoveries = store.injected().recover_calls;
    let snapshot = engine.head_snapshot();
    let entered = Rendezvous::new(2);
    let release = Arc::new((Mutex::new(false), Condvar::new()));
    let blocked = Arc::new(AtomicBool::new(false));
    // The store's recovery count when the blocked read returns.
    let at_return = Arc::new(AtomicU64::new(u64::MAX));
    let hook = {
        let (entered, release, blocked, at_return, store) = (
            entered.clone(),
            release.clone(),
            blocked,
            at_return.clone(),
            store.clone(),
        );
        move |_: SpaceId, _: Locator| {
            // Only the first read blocks.
            if blocked.swap(true, Ordering::SeqCst) {
                return;
            }
            entered.arrive(Duration::from_secs(10));
            let (released, wake) = &*release;
            let guard = released.lock().unwrap();
            let _guard = wake
                .wait_timeout_while(guard, Duration::from_secs(10), |released| !*released)
                .unwrap();
            at_return.store(store.injected().recover_calls, Ordering::SeqCst);
        }
    };
    store.set_object_read_hook(Some(Arc::new(hook)));
    let recovered = AtomicBool::new(false);
    thread::scope(|scope| {
        let reader = scope.spawn(|| get(&snapshot, 5));
        assert!(
            entered.arrive(Duration::from_secs(10)),
            "reader entered the store"
        );
        let recovery = scope.spawn(|| {
            let outcome = engine.recover();
            recovered.store(true, Ordering::SeqCst);
            outcome
        });
        thread::sleep(Duration::from_millis(200));
        assert!(
            !recovered.load(Ordering::SeqCst),
            "recovery completed while a load was in flight"
        );
        let (released, wake) = &*release;
        *released.lock().unwrap() = true;
        wake.notify_all();
        assert_eq!(recovery.join().unwrap().unwrap(), Recovery::Ready);
        assert_eq!(reader.join().unwrap(), Ok(vec![5; 48]));
    });
    store.set_object_read_hook(None);
    // Recovery reached the store once, and only after the read returned.
    assert_eq!(at_return.load(Ordering::SeqCst), recoveries);
    assert_eq!(store.injected().recover_calls, recoveries + 1);
    let stats = engine.stats().cache;
    assert_eq!(stats.generation, 2);
    // A catalog read loads two objects: the root, a bucket of one entry,
    // and that entry's value object (the namespace's leaf, over 64 bytes).
    // Both missed the cold cache once. The node of the blocked read (the
    // catalog root, read first) was retained before the recovery and
    // cleared by it, so reading again misses it; the value object was
    // loaded after the blocked read returned, on either side of the
    // recovery, so reading it again misses or hits.
    assert_eq!(get(&snapshot, 5), Ok(vec![5; 48]));
    let catalog = MapKind::Catalog.index();
    let again = engine.stats().cache;
    assert_eq!(stats.misses_by_map[catalog], 2);
    assert_eq!(stats.hits_by_map[catalog], 0);
    let missed = again.misses_by_map[catalog] - stats.misses_by_map[catalog];
    let hit = again.hits_by_map[catalog] - stats.hits_by_map[catalog];
    assert_eq!(missed + hit, 2);
    assert!(missed >= 1, "the cleared root misses");
}

#[test]
fn a_latch_in_a_burst_of_readers_fails_every_later_read_until_recovery() {
    let (store, mut engine) = hooked(64);
    let snapshot = engine.head_snapshot();
    let generation = engine.stats().cache.generation;
    let latched = AtomicBool::new(false);
    let reads = AtomicUsize::new(0);
    let deadline = Instant::now() + Duration::from_secs(20);
    thread::scope(|scope| {
        for reader in 0..8_u8 {
            let (snapshot, latched, reads) = (snapshot.clone(), &latched, &reads);
            scope.spawn(move || {
                let mut key = reader;
                loop {
                    let after_latch = latched.load(Ordering::SeqCst);
                    let result = get(&snapshot, key % 64);
                    reads.fetch_add(1, Ordering::SeqCst);
                    if after_latch {
                        assert_eq!(result, Err(StorageErrorKind::Io), "read after the latch");
                        return;
                    }
                    if let Ok(value) = result {
                        assert_eq!(value, vec![key % 64; 48]);
                    }
                    assert!(Instant::now() < deadline);
                    key = key.wrapping_add(7);
                }
            });
        }
        while reads.load(Ordering::SeqCst) < 200 {
            thread::yield_now();
        }
        store.latch(StorageError::new(StorageErrorKind::Io, "latched mid-burst"));
        latched.store(true, Ordering::SeqCst);
    });
    assert!(
        engine.stats().cache.entries > 0,
        "the burst warmed the cache"
    );
    assert_eq!(get(&snapshot, 1), Err(StorageErrorKind::Io));
    assert_eq!(engine.recover().unwrap(), Recovery::Ready);
    let stats = engine.stats().cache;
    assert_eq!((stats.entries, stats.retained_bytes), (0, 0));
    assert_eq!(stats.generation, generation + 1);
    assert_eq!(get(&snapshot, 1), Ok(vec![1; 48]));
}

#[test]
fn cold_warm_and_disabled_caches_report_identical_logical_work() {
    let store = Arc::new(MemoryVersionedStore::new());
    let mut engine = initialize(store.clone(), Options::default());
    let candidate = put_candidate(&engine, b"value");
    commit(&mut engine, candidate);
    let disabled = DurableEngine::open(
        store,
        genesis(),
        Options {
            cache_bytes: 0,
            ..Options::default()
        },
    )
    .unwrap();
    let probe = |snapshot: &Snapshot| {
        let read = snapshot
            .try_get(ns(1), b"key", Budget::unlimited().traced())
            .unwrap()
            .unwrap();
        (read.value, read.receipt)
    };
    assert_eq!(engine.recover().unwrap(), Recovery::Ready);
    let cold = probe(&engine.head_snapshot());
    let warm = probe(&engine.head_snapshot());
    assert!(engine.stats().cache.hits > 0);
    let uncached = probe(&disabled.head_snapshot());
    assert_eq!(disabled.stats().cache.entries, 0);
    assert_eq!(cold, warm);
    assert_eq!(cold, uncached);
}
