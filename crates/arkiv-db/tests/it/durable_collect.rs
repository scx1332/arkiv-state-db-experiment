//! Collection of the durable engine by dead lists, differential against an
//! archive: two engines run the same random blocks over tiny value domains
//! (so equal postings, rows and whole subtrees appear in several places and
//! objects die and are built again), one keeping everything and one pruning
//! to a window. Inside the window every receipt, root, read, query page,
//! count and proof must be identical; below it the pruned engine refuses
//! with `HistoryPruned`.
//!
//! The pruned engine checks the whole store after every commit
//! ([`Options::verify_collection`]: no state reaches an object twice, the
//! store holds exactly the retained states' objects and the listed ones),
//! and every commit's dead list is compared with two full walks: the
//! objects the old head reaches and the new one does not are exactly the
//! listed ones and the subtrees put on the release list.

use std::{collections::HashSet, sync::Arc};

use arkiv_db::{
    Budget, EngineError, Projection, Query, ReadResult, SealedCandidate, Snapshot, Term, Value,
    WriteOp,
    durable::{
        DurableEngine, DurableError, Options, Publication, Retention,
        collect::{self, check_snapshot},
    },
    proof::{EqQuery, EqRequest, ProofLimits},
};
use arkiv_db_memory::MemoryVersionedStore;
use arkiv_db_storage::versioned::{Locator, SpaceId, VersionedStore};

use crate::support::{
    durable::{genesis, initialize, snapshot_id},
    proofs::snapshot_ref,
    random::Generator64,
    vocab::{
        OWNER, add_namespace, attr, create_record, delete, delete_record, field, name, ns,
        patch_record, put,
    },
};

fn options(retention: Retention, budget: u64) -> Options {
    Options {
        retention,
        gc_release_budget: budget,
        gc_delete_budget: budget,
        verify_collection: retention.window().is_some(),
        ..Options::default()
    }
}

type Objects = HashSet<(SpaceId, Locator)>;

/// What one collecting commit did, checked against full walks of the states
/// before and after it.
struct Exact {
    store: Arc<MemoryVersionedStore>,
    /// The objects the head reaches.
    head: Objects,
    /// Release-list entries before the commit.
    release: Vec<Vec<u8>>,
}

impl Exact {
    fn new(store: &Arc<MemoryVersionedStore>, engine: &DurableEngine) -> Self {
        let store = store.clone();
        let head = collect::reachable(store.clone(), engine.head().sequence()).unwrap();
        let release = store.dump().unwrap().release.into_values().collect();
        Self {
            store,
            head,
            release,
        }
    }

    /// Commits `candidate` and checks its dead list: of the objects the old
    /// head reaches, exactly those the new head does not are listed dead or
    /// in a subtree the commit put on the release list; nothing the new
    /// head reaches is listed; what else is listed was released earlier.
    /// Returns the objects listed and released.
    fn commit(&mut self, engine: &mut DurableEngine, candidate: SealedCandidate) -> (u64, u64) {
        let info = engine.prepare(candidate).unwrap();
        assert_eq!(engine.commit().unwrap(), Publication::Committed(info));
        let height = engine.head().sequence();
        let new_head = collect::reachable(self.store.clone(), height).unwrap();
        let dump = self.store.dump().unwrap();
        let listed: Objects = dump
            .dead
            .get(&height)
            .into_iter()
            .flatten()
            .copied()
            .collect();
        let release: Vec<Vec<u8>> = dump.release.into_values().collect();
        let pushed: Vec<Vec<u8>> = release
            .iter()
            .filter(|entry| !self.release.contains(entry))
            .cloned()
            .collect();
        let dropped = collect::released(self.store.clone(), &pushed).unwrap();
        let left: Objects = self.head.difference(&new_head).copied().collect();
        // Subtrees pushed now are dropped from the old head, or what is left
        // of subtrees released earlier and walked in part by this commit.
        let from_head: Objects = listed.intersection(&self.head).copied().collect();
        let dropped_now: Objects = dropped.intersection(&self.head).copied().collect();
        let accounted: Objects = from_head.union(&dropped_now).copied().collect();
        assert_eq!(
            accounted, left,
            "height {height}: listed and dropped are the objects that left the head"
        );
        assert!(
            listed.is_disjoint(&new_head),
            "height {height}: listed a live object"
        );
        assert!(
            dropped.is_disjoint(&new_head),
            "height {height}: dropped a live object"
        );
        let earlier = collect::released(self.store.clone(), &self.release).unwrap();
        assert!(
            listed
                .difference(&self.head)
                .all(|key| earlier.contains(key))
                && dropped
                    .difference(&self.head)
                    .all(|key| earlier.contains(key)),
            "height {height}: listed an object neither the old head nor the release list had"
        );
        self.head = new_head;
        self.release = release;
        (listed.len() as u64, dropped_now.len() as u64)
    }
}

/// One random write over tiny domains: four record keys per namespace,
/// three values per attribute, and two attributes that often hold the same
/// value, so a one-member posting moves between terms and equal postings,
/// rows and subtrees appear in several places (each stored on its own).
fn random_op(rng: &mut Generator64, namespaces: u64) -> WriteOp {
    let namespace = ns(1 + rng.below(namespaces as usize) as u64);
    let record = [rng.below(4) as u8 + 1];
    let colour = Value::str(["red", "green", "blue"][rng.below(3)]);
    let shade = if rng.below(2) == 0 {
        colour.clone()
    } else {
        Value::str(["red", "teal"][rng.below(2)])
    };
    let size = Value::U64(rng.below(3) as u64);
    match rng.below(10) {
        0..=2 => create_record(
            namespace,
            record,
            vec![
                (name("colour"), attr(colour)),
                (name("shade"), attr(shade)),
                (name("size"), attr(size)),
                (name("note"), field(Value::bytes(&[rng.below(2) as u8; 40]))),
            ],
        ),
        3..=5 => patch_record(
            namespace,
            record,
            vec![(name("colour"), attr(colour))],
            vec![],
        ),
        6 => patch_record(
            namespace,
            record,
            vec![(name("shade"), attr(shade))],
            vec![name("size")],
        ),
        7 => delete_record(namespace, record),
        // A raw value of 36 bytes encodes to 40, the length of a chunked
        // posting: only the value type says which names a nested root.
        8 => put(namespace, &record, &[rng.below(3) as u8; 36]),
        _ => delete(namespace, &record),
    }
}

/// The same block on both engines: receipts must agree.
fn block(
    archive: &DurableEngine,
    pruned: &DurableEngine,
    ops: &[WriteOp],
    namespaces: &mut u64,
    rng: &mut Generator64,
) -> (SealedCandidate, SealedCandidate) {
    let mut a = archive.begin(archive.head(), None).unwrap();
    let mut p = pruned.begin(pruned.head(), None).unwrap();
    if *namespaces < 3 && (archive.head() == snapshot_id(0) || rng.below(20) == 0) {
        assert_eq!(
            add_namespace(&mut a, OWNER, &format!("n{namespaces}")),
            add_namespace(&mut p, OWNER, &format!("n{namespaces}"))
        );
        *namespaces += 1;
    }
    for op in ops {
        let left = a.execute(OWNER, op.clone(), Budget::unlimited());
        let right = p.execute(OWNER, op.clone(), Budget::unlimited());
        match (left, right) {
            (Ok(l), Ok(r)) => assert_eq!((l.effect, l.receipt), (r.effect, r.receipt)),
            (Err(l), Err(r)) => assert_eq!(l, r),
            (l, r) => panic!("engines disagree: {l:?} / {r:?}"),
        }
    }
    if rng.below(4) == 0 {
        let key = [rng.below(3) as u8; 32];
        let value = [rng.below(2) as u8 + 1; 3];
        assert_eq!(
            a.try_host_put(key, &value).unwrap(),
            p.try_host_put(key, &value).unwrap()
        );
    }
    (a.try_seal().unwrap(), p.try_seal().unwrap())
}

fn strip<T: PartialEq + std::fmt::Debug>(
    result: ReadResult<T>,
) -> Result<(T, arkiv_db::Receipt), arkiv_db::Rejected> {
    result.map(|metered| (metered.value, metered.receipt))
}

/// Every read the window promises, compared between the two snapshots.
fn same_reads(a: &Snapshot, p: &Snapshot, namespaces: u64) {
    assert_eq!(a.state_root(), p.state_root());
    let budget = Budget::unlimited;
    for n in 1..=namespaces {
        let namespace = ns(n);
        for record in 1..=4u8 {
            assert_eq!(
                strip(a.try_get(namespace, &[record], budget()).unwrap()),
                strip(p.try_get(namespace, &[record], budget()).unwrap())
            );
        }
        let queries = [
            Query::term(Term::Eq {
                name: name("colour"),
                value: Value::str("red"),
            }),
            Query::term(Term::Eq {
                name: name("shade"),
                value: Value::str("teal"),
            }),
            Query::term(Term::Range {
                name: name("size"),
                lower: std::ops::Bound::Included(Value::U64(1)),
                upper: std::ops::Bound::Unbounded,
            }),
            Query::match_all(),
        ];
        for query in &queries {
            assert_eq!(
                strip(a.try_count(namespace, query, budget()).unwrap()),
                strip(p.try_count(namespace, query, budget()).unwrap())
            );
            // Page through with a cursor, two rows at a time.
            let (mut ca, mut cp) = (None, None);
            loop {
                let pa = a
                    .try_query(namespace, query, &Projection::ALL, 2, ca.as_ref(), budget())
                    .unwrap();
                let pp = p
                    .try_query(namespace, query, &Projection::ALL, 2, cp.as_ref(), budget())
                    .unwrap();
                let (pa, pp) = match (pa, pp) {
                    (Ok(pa), Ok(pp)) => (pa, pp),
                    (pa, pp) => {
                        // Refused alike (a namespace not created yet).
                        assert_eq!(pa.err(), pp.err());
                        break;
                    }
                };
                assert_eq!(pa.value.rows, pp.value.rows);
                assert_eq!(pa.receipt, pp.receipt);
                assert_eq!(pa.value.next.is_some(), pp.value.next.is_some());
                match (pa.value.next, pp.value.next) {
                    (Some(x), Some(y)) => {
                        ca = Some(x);
                        cp = Some(y);
                    }
                    _ => break,
                }
            }
        }
        for colour in ["red", "green", "blue"] {
            let request = |s: &Snapshot| EqRequest {
                snapshot: snapshot_ref(s),
                query: EqQuery {
                    namespace,
                    attribute: name("colour"),
                    value: Value::str(colour),
                },
                limit: 3,
                continuation: None,
            };
            let left = a.prove_eq(&request(a), ProofLimits::default(), budget());
            let right = p.prove_eq(&request(p), ProofLimits::default(), budget());
            assert_eq!(
                left.map(|g| g.bytes).map_err(|e| e.to_string()),
                right.map(|g| g.bytes).map_err(|e| e.to_string())
            );
        }
    }
    for key in 0..3u8 {
        assert_eq!(
            a.try_host_get(&[key; 32]).unwrap(),
            p.try_host_get(&[key; 32]).unwrap()
        );
    }
}

struct Run {
    pruned_store: Arc<MemoryVersionedStore>,
    archive_store: Arc<MemoryVersionedStore>,
    /// Objects listed dead and released over the run.
    listed: u64,
    released: u64,
}

fn run(seed: u64, blocks: u64, window: u64, budget: u64) -> Run {
    let mut rng = Generator64(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let archive_store = Arc::new(MemoryVersionedStore::new());
    let pruned_store = Arc::new(MemoryVersionedStore::new());
    let mut archive = initialize(archive_store.clone(), options(Retention::Archive, budget));
    let mut pruned = initialize(
        pruned_store.clone(),
        options(Retention::Window(window), budget),
    );
    let mut exact = Exact::new(&pruned_store, &pruned);
    let (mut listed, mut released) = (0, 0);
    let mut namespaces = 0u64;
    // Handles a reader keeps open for a while: deletion must wait for them.
    let mut held: Vec<(u64, Snapshot, Snapshot)> = Vec::new();
    for _ in 0..blocks {
        let ops: Vec<WriteOp> = (0..rng.below(5))
            .map(|_| random_op(&mut rng, namespaces.max(1)))
            .collect();
        let (a, p) = block(&archive, &pruned, &ops, &mut namespaces, &mut rng);
        let info = archive.prepare(a).unwrap();
        assert_eq!(archive.commit().unwrap(), Publication::Committed(info));
        let (l, r) = exact.commit(&mut pruned, p);
        listed += l;
        released += r;
        assert_eq!(archive.head_info(), pruned.head_info());
        let head = pruned.head().sequence();
        let floor = pruned.state_floor().sequence();
        // Every snapshot a reader may still open is whole.
        for sequence in pruned.gc_horizon()..=head {
            check_snapshot(pruned_store.clone(), sequence)
                .unwrap_or_else(|e| panic!("seed {seed}: snapshot {sequence} at head {head}: {e}"));
        }
        // Inside the window: identical answers. Below: refused.
        for sequence in floor..=head {
            let a = archive.snapshot(snapshot_id(sequence)).unwrap();
            let p = pruned.snapshot(snapshot_id(sequence)).unwrap();
            if sequence == head || rng.below(3) == 0 {
                same_reads(&a, &p, namespaces);
            }
        }
        for sequence in floor.saturating_sub(3)..floor {
            assert!(matches!(
                pruned.snapshot(snapshot_id(sequence)),
                Err(DurableError::Engine(EngineError::HistoryPruned { .. }))
            ));
            archive.snapshot(snapshot_id(sequence)).unwrap();
        }
        for (_, a, p) in &held {
            same_reads(a, p, namespaces);
        }
        if rng.below(6) == 0 {
            held.push((
                head,
                archive.snapshot(snapshot_id(head)).unwrap(),
                pruned.snapshot(snapshot_id(head)).unwrap(),
            ));
        }
        held.retain(|(at, _, _)| at + 12 > head);
    }
    Run {
        pruned_store,
        archive_store,
        listed,
        released,
    }
}

#[test]
fn pruned_and_archive_engines_answer_alike_inside_the_window() {
    let (mut deleted, mut listed) = (0, 0);
    for seed in 0..16 {
        let window = [0, 1, 2, 5][seed as usize % 4];
        let budget = [0, 1, 2, 4096][seed as usize / 4 % 4];
        let run = run(seed, 50, window, budget);
        let state = run.pruned_store.collector().unwrap();
        deleted += state.deleted_total;
        listed += run.listed;
        assert_eq!(state.absent_deletes_total, 0);
    }
    assert!(
        deleted > 0 && listed > 0,
        "{deleted} deleted, {listed} listed"
    );
}

#[test]
fn a_window_bounds_the_stored_objects() {
    let run = run(99, 160, 2, 4096);
    let pruned = run.pruned_store.collector().unwrap();
    let archive_objects: u64 = run
        .archive_store
        .stats()
        .spaces
        .values()
        .map(|s| s.objects_written)
        .sum();
    assert!(pruned.deleted_total > 0, "{pruned:?}");
    assert!(
        pruned.stored_objects * 3 < archive_objects,
        "pruned keeps {} of {archive_objects}: {pruned:?}",
        pruned.stored_objects
    );
    let _ = run.released;
}

/// Count-only mode lists what leaves the head and deletes nothing.
#[test]
fn count_only_mode_deletes_nothing() {
    let store = Arc::new(MemoryVersionedStore::new());
    let mut engine = initialize(
        store.clone(),
        Options {
            gc_count_only: true,
            ..options(Retention::Window(1), 4096)
        },
    );
    let mut exact = Exact::new(&store, &engine);
    for n in 0..30u64 {
        let mut branch = engine.begin(engine.head(), None).unwrap();
        if n == 0 {
            add_namespace(&mut branch, OWNER, "count");
        }
        branch
            .execute(
                OWNER,
                put(ns(1), b"key", &n.to_be_bytes()),
                Budget::unlimited(),
            )
            .unwrap();
        exact.commit(&mut engine, branch.try_seal().unwrap());
    }
    let state = store.collector().unwrap();
    assert!(state.died_total > 20, "{state:?}");
    assert_eq!(state.deleted_total, 0);
    assert_eq!(
        state.dead_lists, 29,
        "one list per commit that replaced something"
    );
}

/// An archive collects nothing and lists nothing; once a window collected,
/// archive retention is refused.
#[test]
fn archive_retention_is_refused_on_a_collecting_store() {
    let store = Arc::new(MemoryVersionedStore::new());
    let mut engine = initialize(store.clone(), options(Retention::Archive, 4096));
    for n in 0..3u64 {
        let mut branch = engine.begin(engine.head(), None).unwrap();
        if n == 0 {
            add_namespace(&mut branch, OWNER, "archive");
        }
        branch
            .execute(OWNER, put(ns(1), b"k", &[n as u8 + 1]), Budget::unlimited())
            .unwrap();
        let info = engine.prepare(branch.try_seal().unwrap()).unwrap();
        assert_eq!(engine.commit().unwrap(), Publication::Committed(info));
    }
    assert!(!engine.collects_garbage());
    assert_eq!(engine.collects_from(), None);
    assert!(store.dump().unwrap().dead.is_empty());
    drop(engine);
    // A window from now on: collection starts with the next commit. The
    // archive's earlier garbage is not listed (`state copy-retained` drops
    // it), so the whole-store check does not hold for this file.
    let mut engine = DurableEngine::open(
        store.clone(),
        genesis(),
        Options {
            verify_collection: false,
            ..options(Retention::Window(3), 4096)
        },
    )
    .unwrap();
    let mut branch = engine.begin(engine.head(), None).unwrap();
    branch
        .execute(OWNER, put(ns(1), b"k", &[9]), Budget::unlimited())
        .unwrap();
    let info = engine.prepare(branch.try_seal().unwrap()).unwrap();
    assert_eq!(engine.commit().unwrap(), Publication::Committed(info));
    assert_eq!(engine.collects_from(), Some(4));
    assert_eq!(store.dump().unwrap().dead.len(), 1);
    drop(engine);
    let error = DurableEngine::open(store.clone(), genesis(), options(Retention::Archive, 4096))
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("archive retention cannot be restored"),
        "{error}"
    );
}

/// Collection keeps exactly the objects the head reaches, through every
/// posting form and every shape transition: rows over 64 bytes (value
/// objects of their own, equal ones stored apart), direct postings,
/// chunked postings with lists and a bitmap (a value object of 2,048
/// bytes), a posting falling to seven ids (its directory dies) and rising
/// to eight again (a new directory), a bitmap falling to a list, buckets
/// splitting into branches and branches merging and collapsing as records
/// come and go, a rollback inside a branch, and a namespace whose maps are
/// emptied in one commit (their subtrees go on the release list and are
/// walked within the budget by later commits).
#[test]
fn collection_keeps_exactly_the_reachable_objects_of_every_shape() {
    for budget in [3, 1 << 20] {
        let store = Arc::new(MemoryVersionedStore::new());
        let mut engine = initialize(store.clone(), options(Retention::Window(0), budget));
        let mut exact = Exact::new(&store, &engine);
        let key = |n: u64| n.to_be_bytes();
        let cells = |colour: &str| {
            vec![
                (name("colour"), attr(Value::str(colour))),
                // 48 bytes: every row is over 64 bytes and held by hash.
                (name("note"), field(Value::bytes(&[7; 48]))),
            ]
        };
        let mut step = |what: &str, ops: Vec<WriteOp>, rollback: bool| {
            let mut branch = engine.begin(engine.head(), None).unwrap();
            if engine.head() == snapshot_id(0) {
                add_namespace(&mut branch, OWNER, "forms");
            }
            let checkpoint = branch.checkpoint();
            for op in &ops {
                branch
                    .execute(OWNER, op.clone(), Budget::unlimited())
                    .unwrap();
            }
            if rollback {
                // Undo the block's writes and redo them: the new state is
                // the same, built through a rollback.
                branch.rollback_to(checkpoint).unwrap();
                for op in ops {
                    branch.execute(OWNER, op, Budget::unlimited()).unwrap();
                }
            }
            let figures = exact.commit(&mut engine, branch.try_seal().unwrap());
            check_snapshot(store.clone(), engine.head().sequence())
                .unwrap_or_else(|e| panic!("{what}: {e}"));
            figures
        };
        step(
            "ten red",
            (1..=10)
                .map(|n| create_record(ns(1), key(n), cells("red")))
                .collect(),
            false,
        );
        step(
            "red falls to seven",
            (1..=3).map(|n| delete_record(ns(1), key(n))).collect(),
            true,
        );
        step(
            "red rises to eight",
            vec![create_record(ns(1), key(11), cells("red"))],
            false,
        );
        step(
            "a bitmap and splits",
            (100..1_200)
                .map(|n| create_record(ns(1), key(n), cells("blue")))
                .collect(),
            false,
        );
        step(
            "the bitmap falls to a list, merges",
            (100..200).map(|n| delete_record(ns(1), key(n))).collect(),
            true,
        );
        step(
            "patches",
            vec![
                patch_record(ns(1), key(5), cells("red"), vec![]),
                patch_record(ns(1), key(6), cells("blue"), vec![]),
            ],
            false,
        );
        step(
            "patched back",
            vec![patch_record(ns(1), key(6), cells("red"), vec![])],
            false,
        );
        // Everything removed in one commit: the namespace's maps empty, and
        // their old subtrees are dropped whole.
        let (_, dropped) = step(
            "all removed",
            (4..=11)
                .chain(200..1_200)
                .map(|n| delete_record(ns(1), key(n)))
                .collect(),
            false,
        );
        assert!(dropped > 100, "budget {budget}: {dropped} dropped");
        // Later commits walk the release list; once it and the dead lists
        // drain, only the reachable objects are stored.
        for _ in 0..2_000 {
            let state = store.collector().unwrap();
            if state.release_entries == 0 && state.dead_objects == 0 {
                break;
            }
            step("drain", Vec::new(), false);
        }
        let state = store.collector().unwrap();
        assert_eq!(
            (state.release_entries, state.dead_objects),
            (0, 0),
            "{state:?}"
        );
        let reach = collect::reachable(store.clone(), engine.head().sequence()).unwrap();
        assert_eq!(state.stored_objects, reach.len() as u64);
        assert!(state.deleted_total > 0, "{state:?}");
    }
}
