//! Collection by dead lists in a redb file: lists and deletions that
//! survive reopening, a collecting commit cut at every mutating disk call,
//! the store format and the archive refusal, the copy of the retained
//! states into a new file, and undurable commits lost under a live engine
//! and replayed with other objects under the same locators.

use crate::engine_support::*;
use arkiv_db::{
    Budget, Projection, Query, Snapshot,
    durable::{DurableEngine, Options, Publication, Retention, collect},
};
use arkiv_db_redb::{
    RedbConfig, RedbStore,
    testing::{CrashDisk, CrashMode, Granularity},
};
use arkiv_db_storage::versioned::{ObjectReader, Table, VersionedStore};
use std::{
    cell::RefCell,
    sync::{Arc, Mutex},
};

fn pruned(window: u64) -> Options {
    Options {
        retention: Retention::Window(window),
        gc_release_budget: 2,
        gc_delete_budget: 2,
        verify_collection: true,
        ..options(0)
    }
}

/// Block `n` of a churning workload over few keys and kinds: rows move
/// between postings, are deleted and created again, raw values come and go.
fn churn(branch: &mut arkiv_db::Branch, n: u64) {
    if n == 0 {
        namespace(branch, "target");
        namespace(branch, "other");
    }
    for i in 0..3 {
        let k = (n * 3 + i) % 5;
        match (n + i) % 4 {
            0 | 1 => {
                let _ = branch.try_execute(
                    OWNER,
                    arkiv_db::WriteOp::DeleteRecord {
                        namespace: ns(1),
                        key: key(k),
                    },
                    Budget::unlimited(),
                );
                let r = k + 16 * (n % 2);
                // May exist already: the rejection is part of the block.
                let _ = branch.try_execute(
                    OWNER,
                    arkiv_db::WriteOp::CreateRecord {
                        namespace: ns(1),
                        key: key(r),
                        cells: vec![
                            (
                                name("kind"),
                                arkiv_db::Cell::attribute(arkiv_db::Value::U64(r % 3)),
                            ),
                            (
                                name("payload"),
                                arkiv_db::Cell::field(arkiv_db::Value::bytes(&[r as u8; 64])),
                            ),
                        ],
                    },
                    Budget::unlimited(),
                );
            }
            2 => put(branch, ns(2), &k.to_be_bytes(), &[n as u8 % 3; 36]),
            _ => {
                let _ = branch.try_execute(
                    OWNER,
                    arkiv_db::WriteOp::Delete {
                        namespace: ns(2),
                        key: k.to_be_bytes().to_vec(),
                    },
                    Budget::unlimited(),
                );
            }
        }
    }
}

fn step(engine: &mut DurableEngine, n: u64) {
    let mut branch = engine.begin(engine.head(), None).unwrap();
    churn(&mut branch, n);
    publish(engine, branch);
}

/// The whole store against its retained states, and every snapshot a
/// reader may still open read in full.
fn check(engine: &DurableEngine, store: &Arc<RedbStore>) {
    collect::verify(store.clone())
        .unwrap_or_else(|e| panic!("head {}: {e}", engine.head().sequence()));
    for sequence in engine.gc_horizon()..=engine.head().sequence() {
        collect::check_snapshot(store.clone(), sequence)
            .unwrap_or_else(|e| panic!("snapshot {sequence}: {e}"));
    }
}

#[test]
fn dead_lists_survive_reopen_and_deletion_bounds_the_file() {
    let disk = CrashDisk::new();
    let store = disk_store(&disk);
    let mut engine = DurableEngine::initialize(store.clone(), genesis(), pruned(2))
        .map(|init| match init {
            arkiv_db::durable::Initialization::Committed(engine) => engine,
            other => panic!("{other:?}"),
        })
        .unwrap();
    assert!(engine.collects_garbage());
    assert_eq!(engine.collects_from(), Some(0));
    for n in 0..20 {
        step(&mut engine, n);
        check(&engine, &store);
    }
    let image = disk.crash((engine, store), CrashMode::DurableOnly);
    let disk = CrashDisk::from_image(image);
    let store = disk_store(&disk);
    let before = store.collector().unwrap();
    assert!(before.deleted_total > 0, "{before:?}");
    let mut engine = DurableEngine::open(store.clone(), genesis(), pruned(2)).unwrap();
    assert!(engine.collects_garbage());
    for n in 20..60 {
        step(&mut engine, n);
        check(&engine, &store);
    }
    let after = store.collector().unwrap();
    assert!(after.deleted_total > before.deleted_total, "{after:?}");
    assert_eq!(after.absent_deletes_total, 0);
    // Only the window's states and what died inside it are stored.
    assert!(after.stored_objects * 3 < after.born_total, "{after:?}");
    assert!(store.collect_report().is_some());
}

#[test]
fn a_collecting_commit_cut_at_every_mutating_call_reopens_whole() {
    // A file with dead lists the horizon has passed, so the cut commit
    // stores, lists and deletes.
    let disk = CrashDisk::new();
    let store = disk_store(&disk);
    let engine = initialize(store.clone(), 0);
    drop(engine);
    let mut engine = DurableEngine::open(store.clone(), genesis(), pruned(1)).unwrap();
    for n in 0..8 {
        step(&mut engine, n);
    }
    let image = disk.crash((engine, store), CrashMode::DurableOnly);
    let open = || {
        let disk = CrashDisk::from_image(image.clone());
        let store = disk_store(&disk);
        let mut engine = DurableEngine::open(store.clone(), genesis(), pruned(1)).unwrap();
        let mut branch = engine.begin(engine.head(), None).unwrap();
        churn(&mut branch, 8);
        engine.prepare(branch.seal()).unwrap();
        (disk, store, engine)
    };
    let (disk, store, mut engine) = open();
    let start = disk.mutating_trace().len();
    assert!(matches!(
        engine.commit().unwrap(),
        Publication::Committed(_)
    ));
    let report = store.collect_report().unwrap();
    assert!(
        report.born > 0 && report.died > 0 && report.deleted > 0,
        "{report:?}"
    );
    let calls = disk.mutating_trace().len() - start;
    drop((engine, store));
    let modes = [
        CrashMode::DurableOnly,
        CrashMode::AllUnsynced,
        CrashMode::Torn {
            seed: 5,
            granularity: Granularity::Sector,
        },
    ];
    let (mut old, mut new) = (0, 0);
    for cut in 0..=calls {
        let (disk, store, mut engine) = open();
        disk.crash_after(cut as u64);
        let _ = engine.commit();
        disk.cut_off();
        drop((engine, store));
        for mode in modes {
            let disk = CrashDisk::from_image(disk.crash_image(mode));
            let store = disk_store(&disk);
            let engine = DurableEngine::open(store.clone(), genesis(), pruned(1))
                .unwrap_or_else(|e| panic!("cut {cut} {mode:?}: {e}"));
            check(&engine, &store);
            if engine.head().sequence() == 9 {
                new += 1;
            } else {
                assert_eq!(engine.head().sequence(), 8);
                old += 1;
            }
        }
    }
    assert!(old > 0 && new > 0, "{old} {new}");
    assert!(calls > 4);
}

#[test]
fn a_store_file_is_format_three_and_refuses_archive_once_it_collects() {
    let dir = crate::common::BenchDir::new("collect-format");
    let path = dir.file("node.redb");
    {
        let store = Arc::new(RedbStore::create(&path, config()).unwrap());
        let format = store
            .read_record(Table::Meta, b"store/format")
            .unwrap()
            .unwrap();
        assert_eq!(format, 3u32.to_be_bytes());
        // An archive lists and deletes nothing.
        let mut engine = initialize(store.clone(), 0);
        for n in 0..4 {
            step(&mut engine, n);
        }
        let state = store.collector().unwrap();
        assert_eq!((state.died_total, state.dead_lists), (0, 0), "{state:?}");
        assert!(store.dump().unwrap().dead.is_empty());
    }
    {
        // A window from the next commit on.
        let store = Arc::new(RedbStore::open(&path, config()).unwrap());
        let mut engine = DurableEngine::open(
            store.clone(),
            genesis(),
            Options {
                verify_collection: false,
                ..pruned(2)
            },
        )
        .unwrap();
        step(&mut engine, 4);
        assert_eq!(engine.collects_from(), Some(5));
        assert!(store.collector().unwrap().died_total > 0);
    }
    let store = Arc::new(RedbStore::open(&path, config()).unwrap());
    let error = DurableEngine::open(store, genesis(), options(0)).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("archive retention cannot be restored"),
        "{error}"
    );
}

/// An archive copied to a window keeps every record and only the objects
/// of the retained states (each once, under its locator), refuses older
/// states, and collects from then on like any window file.
#[test]
fn copy_retained_keeps_the_window_and_drops_older_history() {
    let dir = crate::common::BenchDir::new("collect-copy");
    let source = dir.file("node.redb");
    let target = dir.file("copy.redb");
    let archive_objects = {
        let store: Arc<RedbStore> = Arc::new(RedbStore::create(&source, config()).unwrap());
        let mut engine = initialize(store.clone(), 0);
        for n in 0..30 {
            step(&mut engine, n);
        }
        store.collector().unwrap().stored_objects
    };
    let source_store = Arc::new(RedbStore::open(&source, config()).unwrap());
    let retained = collect::retained(source_store.as_ref(), 3).unwrap();
    assert_eq!((retained.head, retained.floor), (30, 27));
    let reader: Arc<dyn ObjectReader> = source_store.clone();
    let report = source_store
        .copy_retained(
            &target,
            retained.head,
            &retained.meta_overrides(),
            &mut |sink| {
                let sink = RefCell::new(sink);
                collect::walk_retained(
                    reader.clone(),
                    &retained,
                    &mut |space, locator, bytes| sink.borrow_mut().copy(space, locator, bytes),
                    &mut || sink.borrow_mut().head_done(),
                )
            },
        )
        .unwrap();
    assert!(
        report.objects > 0 && report.objects < archive_objects && report.dead > 0,
        "{report:?}"
    );
    let store = Arc::new(RedbStore::open(&target, config()).unwrap());
    let state = store.collector().unwrap();
    assert_eq!(state.stored_objects, report.objects);
    assert_eq!(state.dead_objects, report.dead);
    assert_eq!(store.next_locator(), source_store.next_locator());
    // The objects the head reaches, and the rest of the window listed dead
    // at the head's height.
    let head = collect::reachable(store.clone(), 30).unwrap();
    assert_eq!(head.len() as u64 + report.dead, report.objects);
    assert_eq!(collect::collects_from(store.as_ref()).unwrap(), Some(0));
    for sequence in 27..=30 {
        collect::check_snapshot(store.clone(), sequence).unwrap();
    }
    // Records are all there: every manifest, even below the floor.
    for height in 0..=30u64 {
        for table in [Table::Manifests, Table::Blocks] {
            assert_eq!(
                store.read_record(table, &height.to_be_bytes()).unwrap(),
                source_store
                    .read_record(table, &height.to_be_bytes())
                    .unwrap()
            );
        }
    }
    drop(source_store);
    // Archive is refused; a window opens at the copied floor, and the
    // copy's dead list is deleted once the horizon passes the head.
    assert!(DurableEngine::open(store.clone(), genesis(), options(0)).is_err());
    let mut engine = DurableEngine::open(store.clone(), genesis(), pruned(3)).unwrap();
    assert_eq!(engine.state_floor().sequence(), 27);
    assert!(engine.collects_garbage());
    check(&engine, &store);
    for n in 30..40 {
        step(&mut engine, n);
        check(&engine, &store);
    }
    let state = store.collector().unwrap();
    assert!(state.deleted_total >= report.dead, "{state:?}");
}

/// What a reader sees of `snapshot`: every record of the target namespace
/// and the raw values of the other, or the first error.
fn reads(snapshot: &Snapshot) -> Result<String, String> {
    let budget = Budget::unlimited();
    let page = snapshot
        .try_query(
            ns(1),
            &Query::match_all(),
            &Projection::ALL,
            100,
            None,
            budget,
        )
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("{e:?}"))?
        .value;
    let mut out = format!("{:?}", page.rows);
    for k in 0..5u64 {
        let value = snapshot
            .try_get(ns(2), &k.to_be_bytes(), budget)
            .map_err(|e| e.to_string())?
            .map_err(|e| format!("{e:?}"))?
            .value;
        out.push_str(&format!("{value:?}"));
    }
    Ok(out)
}

/// A store's undurable commits (`durable_every` above one) are lost under a
/// live engine: the store reopens at its last durable commit, and the lost
/// heights are committed again with other contents, whose objects take the
/// lost objects' locators. Nothing a reader of the old engine held answers
/// with the new objects: its node cache is keyed by locator and id and
/// cleared by its recovery, its handles' loads check every object's hash,
/// its cursors are bound to it, and its head is refused. A new engine
/// reads the replayed states exactly as an in-memory engine computes them.
#[test]
fn lost_undurable_commits_replayed_under_the_same_locators_read_nothing_stale() {
    // A device that can be swapped under the store: `recover` then opens
    // the durable image of the old one, as after an unclean restart.
    let current = Arc::new(Mutex::new(CrashDisk::new()));
    let factory = {
        let current = current.clone();
        move || Ok(current.lock().unwrap().backend())
    };
    let config = RedbConfig {
        durable_every: 4,
        ..config()
    };
    let store = Arc::new(RedbStore::with_backend(factory, config).unwrap());
    let options = Options {
        cache_bytes: 1 << 20,
        ..pruned(3)
    };
    let mut engine =
        match DurableEngine::initialize(store.clone(), genesis(), options.clone()).unwrap() {
            arkiv_db::durable::Initialization::Committed(engine) => engine,
            other => panic!("{other:?}"),
        };
    // The reference: an in-memory engine fed the same blocks.
    let mut memory = arkiv_db::Engine::new(arkiv_db::PriceSchedule::FIXTURE);
    let mut reference = |blocks: &[u64]| {
        for n in blocks {
            let mut branch = memory.begin(memory.head(), None).unwrap();
            churn(&mut branch, *n);
            memory.publish(&branch.seal()).unwrap();
        }
        memory.head_snapshot()
    };
    let mut durable_blocks = Vec::new();
    let mut lost_blocks = Vec::new();
    let mut n = 0;
    while durable_blocks.is_empty() || lost_blocks.len() < 3 || store.undurable_commits() == 0 {
        step(&mut engine, n);
        lost_blocks.push(n);
        if store.undurable_commits() == 0 {
            durable_blocks.append(&mut lost_blocks);
        }
        n += 1;
    }
    let lost = lost_blocks.len() as u64;
    assert!(lost >= 3 && store.undurable_commits() as u64 == lost);
    // A reader warms the cache and keeps a handle and a cursor.
    let old = engine.head_snapshot();
    let old_height = old.id().sequence();
    let before = reads(&old).unwrap();
    let cursor = old
        .query(
            ns(1),
            &Query::match_all(),
            &Projection::ALL,
            1,
            None,
            Budget::unlimited(),
        )
        .unwrap()
        .value
        .next
        .expect("more than one record");
    let stats = engine.cache_stats();
    assert!(stats.entries > 0 && stats.hits > 0, "{stats:?}");

    // The unclean restart of the device: the store reopens at its last
    // durable commit.
    {
        let mut disk = current.lock().unwrap();
        let image = disk.crash_image(CrashMode::DurableOnly);
        *disk = CrashDisk::from_image(image);
    }
    let durable_head = store.recover().unwrap().unwrap();
    assert_eq!(durable_head.height, durable_blocks.len() as u64);
    assert_eq!(store.undurable_commits(), 0);
    let stale = |what: &str| {
        let now = reads(&old);
        assert!(
            now.is_err() || now.as_ref() == Ok(&before),
            "{what}: the old handle answered with other data"
        );
    };
    stale("after the loss");

    // A new engine on the same store replays the lost heights, and more,
    // with other contents; their objects take the lost locators again.
    let mut replay = DurableEngine::open(store.clone(), genesis(), options.clone()).unwrap();
    assert_eq!(replay.head().sequence(), durable_head.height);
    let lost_counter = store.next_locator().unwrap();
    reference(&durable_blocks);
    let mut replayed = 0;
    for n in 100..100 + lost + 4 {
        step(&mut replay, n);
        replayed += 1;
        let expected = reference(&[n]);
        let head = replay.head_snapshot();
        assert_eq!(head.state_root(), expected.state_root(), "block {n}");
        assert_eq!(reads(&head), reads(&expected), "block {n}");
        // And again from the warm cache.
        assert_eq!(reads(&head), reads(&expected), "block {n}, cached");
        stale(&format!("after replayed block {n}"));
    }
    assert!(replayed > lost);
    assert!(store.next_locator().unwrap() > lost_counter);
    let hits = replay.cache_stats().hits;
    assert!(hits > 0);
    // The old engine's recovery clears its cache and refuses the head it no
    // longer finds; its cursor means nothing to the new engine.
    assert!(engine.recover().is_err());
    assert_eq!(engine.cache_stats().entries, 0);
    stale("after the old engine's recovery");
    if let Ok(snapshot) = replay.snapshot(old.id()) {
        assert_eq!(snapshot.id().sequence(), old_height);
        let continued = snapshot
            .try_query(
                ns(1),
                &Query::match_all(),
                &Projection::ALL,
                10,
                Some(&cursor),
                Budget::unlimited(),
            )
            .unwrap();
        assert!(continued.is_err(), "a cursor of another engine is refused");
    }
    // The file holds exactly the new history.
    store.checkpoint().unwrap();
    let image = current.lock().unwrap().crash_image(CrashMode::DurableOnly);
    drop((engine, replay, store));
    let disk = CrashDisk::from_image(image);
    let store = disk_store(&disk);
    let engine = DurableEngine::open(store.clone(), genesis(), options).unwrap();
    assert_eq!(engine.head().sequence(), durable_head.height + lost + 4);
    check(&engine, &store);
}
