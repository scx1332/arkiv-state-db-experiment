//! The write-order prototype (`ARKIV_STATE_WRITE_ORDER`): the same engine
//! history on a store keyed by hash, on one keyed by write order and on
//! one that only collects by dead lists gives the same roots, the
//! collector's counts stay exact, every retained snapshot stays whole, and
//! the kinds of file refuse each other.

use crate::{common::BenchDir, engine_support::*};
use arkiv_db::{
    Budget, Cell, Value, WriteOp,
    durable::{
        DurableEngine, Options, Retention,
        gc::{self, check_snapshot},
    },
};
use arkiv_db_redb::{RedbStore, WriteOrderMode};
use arkiv_db_storage::versioned::{StorageErrorKind, VersionedStore};
use std::{path::Path, sync::Arc};

fn pruned(window: u64) -> Options {
    Options {
        retention: Retention::Window(window),
        gc_release_budget: 3,
        gc_release_per_object: 0,
        gc_delete_budget: 3,
        ..options(0)
    }
}

/// Block `n`: records created with an attribute shared by many of them (so
/// postings grow past direct ids into directories), some deleted again, and
/// raw values put and removed.
fn block(branch: &mut arkiv_db::Branch, n: u64) {
    if n == 0 {
        namespace(branch, "target");
        namespace(branch, "other");
    }
    for i in 0..4 {
        let r = n * 4 + i;
        let _ = branch.try_execute(
            OWNER,
            WriteOp::CreateRecord {
                namespace: ns(1),
                key: key(r),
                cells: vec![
                    (name("kind"), Cell::attribute(Value::U64(r % 3))),
                    (name("rare"), Cell::attribute(Value::U64(r % 17))),
                    (
                        name("payload"),
                        Cell::field(Value::bytes(&vec![r as u8; 40 + (r as usize % 5) * 30])),
                    ),
                ],
            },
            Budget::unlimited(),
        );
        if r % 3 == 1 && r > 8 {
            let _ = branch.try_execute(
                OWNER,
                WriteOp::DeleteRecord {
                    namespace: ns(1),
                    key: key(r - 7),
                },
                Budget::unlimited(),
            );
        }
    }
    put(branch, ns(2), &(n % 6).to_be_bytes(), &[n as u8; 70]);
    if n % 5 == 4 {
        let _ = branch.try_execute(
            OWNER,
            WriteOp::Delete {
                namespace: ns(2),
                key: ((n + 1) % 6).to_be_bytes().to_vec(),
            },
            Budget::unlimited(),
        );
    }
}

fn store(path: &Path, create: bool, write_order: Option<WriteOrderMode>) -> Arc<RedbStore> {
    Arc::new(RedbStore::open_write_order(path, config(), create, write_order).unwrap())
}

fn engine(store: Arc<RedbStore>) -> DurableEngine {
    drop(initialize(store.clone(), 0));
    let mut engine = DurableEngine::open(store, genesis(), pruned(3)).unwrap();
    engine.enable_gc(None).unwrap();
    engine
}

fn step(engine: &mut DurableEngine, n: u64) {
    let mut branch = engine.begin(engine.head(), None).unwrap();
    block(&mut branch, n);
    publish(engine, branch);
}

#[test]
fn write_order_keeps_roots_counts_and_retained_snapshots() {
    same_history(WriteOrderMode::Sequence);
}

#[test]
fn dead_lists_keep_roots_counts_and_retained_snapshots() {
    same_history(WriteOrderMode::Hash);
}

fn same_history(mode: WriteOrderMode) {
    let dir = BenchDir::new("write-order");
    let (by_hash, in_order) = (dir.file("hash.redb"), dir.file("order.redb"));
    let hashed = store(&by_hash, true, None);
    let ordered = store(&in_order, true, Some(mode));
    let mut reference = engine(hashed.clone());
    let mut engine = engine(ordered.clone());
    for n in 0..80 {
        step(&mut reference, n);
        step(&mut engine, n);
        assert_eq!(
            engine.head_info().state_root,
            reference.head_info().state_root,
            "block {n}"
        );
        gc::verify(ordered.as_ref()).unwrap_or_else(|e| panic!("block {n}: {e}"));
        for sequence in engine.gc_horizon()..=engine.head().sequence() {
            check_snapshot(ordered.as_ref(), sequence)
                .unwrap_or_else(|e| panic!("block {n}, snapshot {sequence}: {e}"));
        }
    }
    let (hashed_state, ordered_state) = (
        hashed.gc_state().unwrap().unwrap(),
        ordered.gc_state().unwrap().unwrap(),
    );
    assert!(ordered_state.deleted_total > 0, "{ordered_state:?}");
    assert_eq!(ordered_state.stored_objects, hashed_state.stored_objects);
    assert_eq!(ordered_state.deleted_total, hashed_state.deleted_total);

    // Reopened, the index is rebuilt from the file, the head reads whole,
    // and the first commit rebuilds the counts that were in memory.
    let head = engine.head().sequence();
    drop(engine);
    ordered.close().unwrap();
    drop(ordered);
    let ordered = store(&in_order, false, Some(mode));
    check_snapshot(ordered.as_ref(), head).unwrap();
    let mut engine = DurableEngine::open(ordered.clone(), genesis(), pruned(3)).unwrap();
    assert!(engine.collects_garbage());
    for n in 80..110 {
        step(&mut reference, n);
        step(&mut engine, n);
        assert_eq!(
            engine.head_info().state_root,
            reference.head_info().state_root,
            "block {n}"
        );
        gc::verify(ordered.as_ref()).unwrap_or_else(|e| panic!("block {n}: {e}"));
        for sequence in engine.gc_horizon()..=engine.head().sequence() {
            check_snapshot(ordered.as_ref(), sequence)
                .unwrap_or_else(|e| panic!("block {n}, snapshot {sequence}: {e}"));
        }
    }
    let state = ordered.gc_state().unwrap().unwrap();
    assert!(state.deleted_total > 0, "{state:?}");
    drop(engine);
    ordered.close().unwrap();
    drop(ordered);

    // Each kind of file refuses the other mode.
    let refused = RedbStore::open_write_order(&in_order, config(), false, None).unwrap_err();
    assert_eq!(refused.kind, StorageErrorKind::Incompatible);
    let other = match mode {
        WriteOrderMode::Sequence => WriteOrderMode::Hash,
        WriteOrderMode::Hash => WriteOrderMode::Sequence,
    };
    let refused = RedbStore::open_write_order(&in_order, config(), false, Some(other)).unwrap_err();
    assert_eq!(refused.kind, StorageErrorKind::Incompatible);
    drop(reference);
    hashed.close().unwrap();
    drop(hashed);
    let refused = RedbStore::open_write_order(&by_hash, config(), false, Some(mode)).unwrap_err();
    assert_eq!(refused.kind, StorageErrorKind::Incompatible);
}
