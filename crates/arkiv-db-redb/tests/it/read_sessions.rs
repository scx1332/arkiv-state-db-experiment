//! Read sessions (`arkiv_db_storage::session`) on the redb store.
//!
//! - In a session, object reads share one read transaction, begun by the
//!   first of them; an object that transaction does not hold (committed
//!   after it began, or absent) is read in a new transaction, which the
//!   session keeps if it holds the object. Present, absent and oversized
//!   objects, and spaces without a table, answer as outside a session.
//! - A pinned snapshot reads the same inside sessions as outside, while
//!   other threads commit blocks and collection deletes objects.
//! - A commit that deletes objects (collection) ends the transaction of
//!   every session when it returns, so a session never answers with an
//!   object the store no longer holds.
//! - Failures: a latched failure answers reads in a session too and ends
//!   its transaction; `recover`, `close` and dropping the store end every
//!   session's transaction before the database handle goes, and a session
//!   reads the new handle after `recover`. A session ends with its guard.

use std::{
    io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use crate::common::{BenchDir, block, block_after, commit, crash_store, head};
use crate::engine_support::*;
use arkiv_db::{
    Budget, Projection, Snapshot,
    durable::{DurableEngine, Options, Retention},
};
use arkiv_db_redb::{
    RedbConfig, RedbStore,
    testing::{CrashDisk, DiskOp},
};
use arkiv_db_storage::{
    collect::Collect,
    session, trace,
    versioned::{
        CommitBatch, CommitOutcome, Locator, ObjectReader, SpaceId, StorageErrorKind,
        VersionedStore,
    },
};

#[test]
fn a_session_shares_one_transaction_and_reads_newer_objects_in_a_new_one() {
    let disk = CrashDisk::new();
    let store = crash_store(&disk, RedbConfig::default());
    let genesis = block(
        None,
        0,
        1,
        &[
            (SpaceId::Namespace(1), 3, 100),
            (SpaceId::Catalog, 1, 50),
            (SpaceId::Host, 1, 50),
        ],
    );
    commit(&store, &genesis);
    let next = block_after(
        &genesis,
        1,
        1,
        &[
            (SpaceId::Namespace(1), 2, 100),
            (SpaceId::Namespace(2), 1, 60),
        ],
    );
    let read = |space, at: Locator| store.read_object(space, at).unwrap();

    let armed = trace::arm(0);
    let session = session::begin();
    // One transaction for all of these.
    for (space, at, bytes) in &genesis.objects {
        assert_eq!(read(*space, *at).as_ref(), Some(bytes));
    }
    assert_eq!(store.session_transactions(), 1);
    // Absent: each is asked again in a new transaction, which says absent too.
    assert_eq!(read(SpaceId::Namespace(1), 1_000), None);
    assert_eq!(read(SpaceId::Namespace(9), 1), None);
    // Committed after the session's transaction began: read in a new one,
    // which the session keeps.
    commit(&store, &next);
    for (space, at, bytes) in next.objects.iter().chain(&genesis.objects) {
        assert_eq!(read(*space, *at).as_ref(), Some(bytes));
    }
    // An oversized object is `Corrupt` in a session too; the store stays
    // available, and the next read begins a new transaction.
    let (space, at, bytes) = &genesis.objects[0];
    let error = store.read_object_bounded(*space, *at, 1).unwrap_err();
    assert_eq!(error.kind, StorageErrorKind::Corrupt);
    assert_eq!(read(*space, *at).as_ref(), Some(bytes));
    drop(session);
    assert_eq!(store.session_transactions(), 0);
    let in_session = *armed.finish().store();
    assert_eq!(in_session.object_reads, 16);
    assert_eq!(in_session.object_transactions, 5);

    // Outside a session: one transaction per read, as before.
    let armed = trace::arm(0);
    for (space, at, bytes) in &next.objects {
        assert_eq!(read(*space, *at).as_ref(), Some(bytes));
    }
    let outside = *armed.finish().store();
    assert_eq!((outside.object_reads, outside.object_transactions), (3, 3));
    assert_eq!(store.session_transactions(), 0);
}

#[test]
fn a_commit_that_removes_objects_ends_the_session_transaction() {
    let disk = CrashDisk::new();
    let store = crash_store(&disk, RedbConfig::default());
    let genesis = block(None, 0, 1, &[(SpaceId::Namespace(1), 2, 100)]);
    commit(&store, &genesis);
    let (space, removed, bytes) = genesis.objects[0].clone();
    let (_, kept, kept_bytes) = genesis.objects[1].clone();
    let armed = trace::arm(0);
    let session = session::begin();
    assert_eq!(
        store.read_object(space, removed).unwrap(),
        Some(bytes.clone())
    );
    // A commit that adds objects (and lists one dead) keeps the session's
    // transaction.
    let mut next = block_after(&genesis, 1, 1, &[(SpaceId::Namespace(1), 1, 80)]);
    next.collect = Some(Collect {
        dead: vec![(space, removed)],
        ..Collect::default()
    });
    commit(&store, &next);
    assert_eq!(
        store.read_object(space, kept).unwrap(),
        Some(kept_bytes.clone())
    );
    assert_eq!(store.read_object(space, removed).unwrap(), Some(bytes));
    // One that deletes an object ends it: the session's transaction holds
    // the object, the store no longer does, and the read says so.
    let mut expire = CommitBatch::new(Some(next.new_head), head(2, 1), next.next_locator());
    expire.collect = Some(Collect {
        horizon: 1,
        delete_budget: 1,
        ..Collect::default()
    });
    assert_eq!(store.commit(&expire), CommitOutcome::Committed);
    assert_eq!(store.collect_report().unwrap().deleted, 1);
    assert_eq!(store.read_object(space, removed).unwrap(), None);
    assert_eq!(store.read_object(space, kept).unwrap(), Some(kept_bytes));
    drop(session);
    // The first read, the removed object (twice: the new transaction does
    // not hold it either) and nothing else.
    assert_eq!(armed.finish().store().object_transactions, 3);
    assert_eq!(store.read_object(space, removed).unwrap(), None);
}

#[test]
fn a_failure_ends_the_session_transaction_and_recover_and_close_end_every_one() {
    let disk = CrashDisk::new();
    // No page cache, and leaves below the table's root (which an open table
    // holds): every lookup reads the device.
    let store = crash_store(&disk, RedbConfig::with_cache_size(0));
    let genesis = block(None, 0, 1, &[(SpaceId::Namespace(1), 40, 400)]);
    commit(&store, &genesis);
    let objects = genesis.objects.clone();
    let read = |i: usize| store.read_object(objects[i].0, objects[i].1);

    let _session = session::begin();
    assert_eq!(read(0).unwrap(), Some(objects[0].2.clone()));
    assert_eq!(store.session_transactions(), 1);
    disk.fail(DiskOp::Read, 0, io::ErrorKind::Other);
    let error = read(1).unwrap_err();
    assert_eq!(error.kind, StorageErrorKind::Io);
    assert_eq!(store.session_transactions(), 0);
    // Latched: the same error inside the session, as outside.
    assert_eq!(read(0).unwrap_err(), error);
    assert_eq!(store.session_transactions(), 0);

    assert_eq!(store.recover().unwrap(), Some(genesis.new_head));
    for (i, (_, _, bytes)) in objects.iter().enumerate() {
        assert_eq!(read(i).unwrap().as_ref(), Some(bytes));
    }
    assert_eq!(store.session_transactions(), 1);
    // A healthy recover ends the session's transaction too; the next read
    // begins one on the new handle.
    assert_eq!(store.recover().unwrap(), Some(genesis.new_head));
    assert_eq!(store.session_transactions(), 0);
    assert_eq!(read(2).unwrap().as_ref(), Some(&objects[2].2));
    assert_eq!(store.session_transactions(), 1);

    store.close().unwrap();
    assert_eq!(store.session_transactions(), 0);
    assert_eq!(read(0).unwrap_err().kind, StorageErrorKind::Closed);
}

#[test]
fn a_store_dropped_inside_a_session_closes_cleanly() {
    let dir = BenchDir::new("read-session-drop");
    let path = dir.file("store.redb");
    let genesis = block(None, 0, 1, &[(SpaceId::Namespace(1), 2, 300)]);
    let session = session::begin();
    {
        let store = RedbStore::create(&path, RedbConfig::default()).unwrap();
        commit(&store, &genesis);
        let (space, at, bytes) = &genesis.objects[0];
        assert_eq!(
            store.read_object(*space, *at).unwrap().as_ref(),
            Some(bytes)
        );
        assert_eq!(store.session_transactions(), 1);
        // Dropped while the session still holds the store's state.
    }
    drop(session);
    let store = RedbStore::open(&path, RedbConfig::default()).unwrap();
    assert!(!store.last_open().full_repair);
    let (space, at, bytes) = &genesis.objects[1];
    assert_eq!(
        store.read_object(*space, *at).unwrap().as_ref(),
        Some(bytes)
    );
}

#[test]
fn session_reads_wait_out_recover_on_another_thread() {
    let disk = CrashDisk::new();
    let store = crash_store(&disk, RedbConfig::with_cache_size(0));
    let genesis = block(None, 0, 1, &[(SpaceId::Namespace(1), 8, 150)]);
    commit(&store, &genesis);
    let done = AtomicBool::new(false);
    let reads = AtomicU64::new(0);
    std::thread::scope(|scope| {
        for reader in 0..2 {
            let (store, genesis, done, reads) = (&store, &genesis, &done, &reads);
            scope.spawn(move || {
                let mut round = reader;
                while !done.load(Ordering::Acquire) {
                    let _session = session::begin();
                    for _ in 0..4 {
                        let (space, at, bytes) = &genesis.objects[round % 8];
                        let found = store.read_object(*space, *at).unwrap();
                        assert_eq!(found.as_ref(), Some(bytes));
                        reads.fetch_add(1, Ordering::Relaxed);
                        round += 1;
                    }
                }
            });
        }
        for _ in 0..20 {
            let before = reads.load(Ordering::Relaxed);
            while reads.load(Ordering::Relaxed) < before + 8 {
                std::thread::yield_now();
            }
            assert_eq!(store.recover().unwrap(), Some(genesis.new_head));
        }
        done.store(true, Ordering::Release);
    });
    assert_eq!(store.epoch(), 20);
    assert_eq!(store.session_transactions(), 0);
}

fn pruned(window: u64) -> Options {
    Options {
        retention: Retention::Window(window),
        gc_release_budget: 4,
        gc_delete_budget: 4,
        verify_collection: true,
        // No decoded-node cache: every load reads the store.
        ..options(0)
    }
}

/// Block `n` of a churning workload: records of namespace 1 are deleted
/// and created again under other keys, raw values of namespace 2 come and
/// go, so every block releases objects for garbage collection.
fn churn(engine: &mut DurableEngine, n: u64) {
    let mut branch = engine.begin(engine.head(), None).unwrap();
    if n == 0 {
        namespace(&mut branch, "records");
        namespace(&mut branch, "values");
    }
    for i in 0..4 {
        let k = (n * 4 + i) % 12;
        let _ = branch.try_execute(
            OWNER,
            arkiv_db::WriteOp::DeleteRecord {
                namespace: ns(1),
                key: key(k),
            },
            Budget::unlimited(),
        );
        let _ = branch.try_execute(
            OWNER,
            arkiv_db::WriteOp::CreateRecord {
                namespace: ns(1),
                key: key((k + n) % 24),
                cells: vec![
                    (
                        name("kind"),
                        arkiv_db::Cell::attribute(arkiv_db::Value::U64(n % 3)),
                    ),
                    (
                        name("payload"),
                        arkiv_db::Cell::field(arkiv_db::Value::bytes(&[n as u8; 120])),
                    ),
                ],
            },
            Budget::unlimited(),
        );
        match (n + i) % 3 {
            0 => {
                let _ = branch.try_execute(
                    OWNER,
                    arkiv_db::WriteOp::Delete {
                        namespace: ns(2),
                        key: k.to_be_bytes().to_vec(),
                    },
                    Budget::unlimited(),
                );
            }
            _ => put(&mut branch, ns(2), &k.to_be_bytes(), &[n as u8; 48]),
        }
    }
    publish(engine, branch);
}

/// Everything a reader can see of the churn's namespaces at `snapshot`.
fn contents(snapshot: &Snapshot) -> Vec<String> {
    let mut seen = Vec::new();
    for k in 0..24 {
        let row = snapshot
            .try_get_record(ns(1), &key(k), &Projection::ALL, Budget::unlimited())
            .unwrap();
        seen.push(format!("{row:?}"));
    }
    for k in 0..12u64 {
        let value = snapshot
            .try_get(ns(2), &k.to_be_bytes(), Budget::unlimited())
            .unwrap();
        seen.push(format!("{value:?}"));
    }
    seen
}

#[test]
fn a_pinned_snapshot_reads_the_same_in_sessions_while_blocks_commit_and_collect() {
    let disk = CrashDisk::new();
    let store = disk_store(&disk);
    drop(initialize(store.clone(), 0));
    let mut engine = DurableEngine::open(store.clone(), genesis(), pruned(1)).unwrap();
    for n in 0..8 {
        churn(&mut engine, n);
    }
    let pinned = Mutex::new(Some(engine.head_snapshot()));
    let expected = contents(&engine.head_snapshot());
    let head = Mutex::new(engine.head_snapshot());
    let deleted_before = store.collector().unwrap().deleted_total;
    let done = AtomicBool::new(false);
    let (reads, transactions) = (AtomicU64::new(0), AtomicU64::new(0));
    std::thread::scope(|scope| {
        for _ in 0..2 {
            scope.spawn(|| {
                let armed = trace::arm(0);
                let mut rounds = 0;
                while !done.load(Ordering::Acquire) || rounds < 10 {
                    let old = pinned.lock().unwrap().clone();
                    let current = head.lock().unwrap().clone();
                    let session = session::begin();
                    if let Some(old) = &old {
                        assert_eq!(contents(old), expected);
                    }
                    let first = contents(&current);
                    // Usually newer than the session's transaction: its new
                    // objects are read in a new one.
                    let newer = head.lock().unwrap().clone();
                    let second = contents(&newer);
                    drop(session);
                    assert_eq!(first, contents(&current));
                    assert_eq!(second, contents(&newer));
                    rounds += 1;
                }
                let store = *armed.finish().store();
                reads.fetch_add(store.object_reads, Ordering::Relaxed);
                transactions.fetch_add(store.object_transactions, Ordering::Relaxed);
            });
        }
        for n in 8..70 {
            churn(&mut engine, n);
            *head.lock().unwrap() = engine.head_snapshot();
            if n == 40 {
                // Unpinned from here on: its objects may go.
                pinned.lock().unwrap().take();
            }
        }
        done.store(true, Ordering::Release);
    });
    let state = store.collector().unwrap();
    assert!(state.deleted_total > deleted_before, "{state:?}");
    let (reads, transactions) = (reads.into_inner(), transactions.into_inner());
    // Sessions share transactions; reads outside them do not.
    assert!(transactions < reads / 2, "{transactions} of {reads}");
    assert_eq!(store.session_transactions(), 0);
}

#[test]
fn reads_outside_a_session_are_unchanged_by_one_on_another_thread() {
    let disk = CrashDisk::new();
    let store = Arc::new(crash_store(&disk, RedbConfig::default()));
    let genesis = block(None, 0, 1, &[(SpaceId::Namespace(1), 2, 100)]);
    commit(&store, &genesis);
    let _session = session::begin();
    let (space, at, _) = genesis.objects[0].clone();
    store.read_object(space, at).unwrap();
    let other = store.clone();
    std::thread::spawn(move || {
        assert!(!session::active());
        let armed = trace::arm(0);
        other.read_object(space, at).unwrap();
        other.read_object(space, at).unwrap();
        assert_eq!(armed.finish().store().object_transactions, 2);
    })
    .join()
    .unwrap();
    assert_eq!(store.session_transactions(), 1);
}
