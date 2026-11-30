//! Physical traces of queries and counts that stop part way.
//!
//! A read's `PhysicalTrace` is not canonical, but the isolation tests and
//! disk measurements read it, so a rejected read must report the nodes it
//! actually visited. The bug these tests guard against: a rejection while a
//! query was opening a later group or pulling a head dropped every source
//! opened so far, and a `Range`/`StartsWith` run stopped at a `TermVisit`
//! dropped the postings it had positioned.
//!
//! Each read runs under every budget from 0 to its success total. Every
//! expected count is a literal derived by hand from the trie shapes
//! documented at the fixture, each part counted once; every receipt is
//! hand-derived from the FIXTURE weights. The counts describe the trie
//! layout of state format 3 and change with it. Charge rules are owned by
//! `query_metering.rs`, query semantics by `queries.rs`.

use std::{fmt::Debug, ops::Bound};

use arkiv_db::{
    Budget, Effect, Engine, Literal, Metered, NamespaceId, Outcome, PhysicalTrace, PriceSchedule,
    Projection, Query, QueryPage, ReadResult, Rejection, Snapshot, Term, TypeTag, Value,
};

use crate::support::vocab::{
    ALICE, OUT_OF_BUDGET, add_namespace, apply, attr, begin, create_record, name, publish,
    read_receipt, rid,
};

/// Every page in this file fits in one page of this size.
const LIMIT: usize = 10;

/// The records, created in this order in one block: ids 1 to 4, each with
/// the attributes `c: Str` and `n: I64`.
const RECORDS: [(&str, &str, i64); 4] = [
    ("a", "red", 1),
    ("b", "rise", 2),
    ("c", "red", 3),
    ("d", "ruby", 4),
];

/// Snapshot 1: namespace 1 (the only namespace) holding [`RECORDS`].
///
/// The shapes every count below is derived from. Every map is a bucket
/// trie (see `docs/state-trie.md`): entries are grouped in buckets of at
/// most 4,096 bytes of entry weight (the key, the value or 32 for a value
/// held by hash, and 2), and a branch exists only where more lies below. A
/// node visit counts once per step that examines it; a value object held
/// by hash counts as one.
///
/// Directory: one namespace, whose leaf is over 64 bytes: one bucket and
/// the leaf's value object. Every read that gets past the
/// `DirectoryLookup` charge visits both: `directory_nodes = 2`.
///
/// Row map: four rows of 35 or 36 bytes (a 1-byte key, two cells), each
/// entry 8 + 36 + 2 bytes at most: one bucket holding every row. A row
/// load visits it: 1 node. A walk of the row map visits it at its first
/// step; its later steps stay inside it.
///
/// Term map: T1 = c:Str:∅ (`63 00 02 00`, posting {1, 2, 3, 4}: 40
/// bytes), T2 = c:"red" ({1, 3}: 24), T3 = c:"rise" and T4 = c:"ruby" (one
/// id: 16), T5 = n:I64:∅ ({1, 2, 3, 4}), T6 to T9 = n:1 to n:4 (one id):
/// 46 + 34 + 27 + 27 + 46 + 4 × 30 = 300 bytes, one bucket. A term lookup
/// (`Eq`, `Exists`, `NotEq`) visits it: 1 node. A run's seek visits it
/// and every later step of the run stays inside it.
///
/// Postings: at most seven ids each, so every posting here is direct: its
/// ids are in its term entry, and stepping it visits nothing. (The
/// positioned postings of a run whose rejection must keep their visits are
/// chunked in [`chunked_fixture`].)
///
/// Where the engine notes them: the directory lookup, term lookups and row
/// loads are noted as they happen. A term run's own traversal is noted when
/// the group finishes opening or stops; a run steps each posting of the run
/// once while opening (its seek and first entry, to prime the merge). A
/// single posting and the row map are stepped first at the group's first
/// head pull. Source traversals (postings, the row map) are noted once when
/// the read stops, whether it succeeded or was rejected. A step happens
/// before the charge of the entry it reveals, so a charge that fails leaves
/// that step's nodes visited.
fn fixture() -> (Snapshot, NamespaceId) {
    let mut engine = Engine::new(PriceSchedule::FIXTURE);
    let mut branch = begin(&engine, None);
    let ns = add_namespace(&mut branch, ALICE, "shop");
    for (ordinal, (key, colour, number)) in (1..).zip(RECORDS) {
        let cells = vec![
            (name("c"), attr(Value::str(colour))),
            (name("n"), attr(Value::I64(number))),
        ];
        let created = apply(&mut branch, ALICE, create_record(ns, key, cells));
        assert_eq!(created.effect, Effect::RecordCreated { id: rid(ordinal) });
    }
    publish(&mut engine, branch);
    let snapshot = engine.head_snapshot();
    // The sizes the shapes above assume.
    assert_eq!(snapshot.namespace_count(), 1);
    assert_eq!(snapshot.typed_record_count(ns), Some(4));
    assert_eq!(snapshot.term_count(ns), Some(9));
    (snapshot, ns)
}

fn eq_c(value: &str) -> Literal {
    Literal::of(Term::eq(name("c"), Value::str(value)))
}

/// `PhysicalTrace` as `(directory, record, index)` node counts.
const fn nodes(directory_nodes: u64, record_nodes: u64, index_nodes: u64) -> PhysicalTrace {
    PhysicalTrace {
        directory_nodes,
        record_nodes,
        index_nodes,
    }
}

/// One charge point of a read, in charge order.
struct Point {
    /// The charge, for failure messages.
    charge: &'static str,
    /// Its FIXTURE price (the total of an atomic group).
    cost: u64,
    /// Units charged before it: the receipt's `spent` when it rejects.
    spent: u64,
    /// The trace of a rejection at this charge: every node visited before
    /// the charge, once.
    trace: PhysicalTrace,
}

const fn point(charge: &'static str, cost: u64, spent: u64, trace: PhysicalTrace) -> Point {
    Point {
        charge,
        cost,
        spent,
        trace,
    }
}

/// How a read ends when every charge fits.
struct Success<T> {
    total: u64,
    trace: PhysicalTrace,
    value: T,
}

/// Whether every component of `smaller` is at most that of `larger`.
fn at_most(smaller: PhysicalTrace, larger: PhysicalTrace) -> bool {
    smaller.directory_nodes <= larger.directory_nodes
        && smaller.record_nodes <= larger.record_nodes
        && smaller.index_nodes <= larger.index_nodes
}

/// Runs `read` under every budget from 0 to the success total, then
/// unlimited. A budget below the total must reject at the first charge that
/// does not fit (spent = the units before it, `OutOfBudget`) with that
/// point's exact trace. The total and an unlimited budget must succeed with
/// the success trace and value. Then checks monotonicity over the failing
/// budgets.
fn assert_every_budget<T: Debug + PartialEq>(
    what: &str,
    points: &[Point],
    success: &Success<T>,
    read: impl Fn(Budget) -> ReadResult<T>,
) {
    let mut end = 0;
    for point in points {
        assert_eq!(
            point.spent, end,
            "{what}: the table's {} starts where the previous charge ended",
            point.charge
        );
        end += point.cost;
    }
    assert_eq!(end, success.total, "{what}: the table ends at the total");

    let mut failing: Vec<(u64, PhysicalTrace)> = Vec::new();
    for budget in 0..=success.total {
        let result = read(Budget::limit(budget));
        // The abort-point rule: every earlier charge fit, this one does not.
        match points
            .iter()
            .find(|point| budget < point.spent + point.cost)
        {
            Some(point) => {
                let rejected = result.expect_err("a budget below the total rejects");
                assert_eq!(
                    rejected.reason,
                    Rejection::OutOfBudget,
                    "{what}: budget {budget}"
                );
                assert_eq!(
                    rejected.receipt,
                    read_receipt(point.spent, OUT_OF_BUDGET),
                    "{what}: budget {budget} rejects at {}",
                    point.charge
                );
                assert_eq!(
                    rejected.physical, point.trace,
                    "{what}: budget {budget} rejects at {}",
                    point.charge
                );
                failing.push((budget, rejected.physical));
            }
            None => check_success(what, success, result),
        }
    }
    check_success(what, success, read(Budget::unlimited()));

    for (index, &(small_budget, small)) in failing.iter().enumerate() {
        assert!(
            at_most(small, success.trace),
            "{what}: budget {small_budget}'s {small:?} exceeds the success {:?}",
            success.trace
        );
        for &(large_budget, large) in &failing[index + 1..] {
            assert!(
                at_most(small, large),
                "{what}: budget {small_budget}'s {small:?} exceeds budget \
                 {large_budget}'s {large:?}"
            );
        }
    }
}

fn check_success<T: Debug + PartialEq>(what: &str, success: &Success<T>, result: ReadResult<T>) {
    let metered = result.unwrap_or_else(|rejected| panic!("{what}: rejected {rejected:?}"));
    assert_eq!(
        metered.receipt,
        read_receipt(success.total, Outcome::Applied),
        "{what}: success receipt"
    );
    assert_eq!(metered.physical, success.trace, "{what}: success trace");
    assert_eq!(metered.value, success.value, "{what}: success value");
}

/// A page as `(id, projected key)` rows and whether a continuation exists.
type KeyedPage = (Vec<(u64, Option<Vec<u8>>)>, bool);

fn keyed_page(result: ReadResult<QueryPage>) -> ReadResult<KeyedPage> {
    result.map(|metered| Metered {
        value: (
            metered
                .value
                .rows
                .iter()
                .map(|row| {
                    (
                        row.id.ordinal(),
                        row.key.as_ref().map(|key| key.as_bytes().to_vec()),
                    )
                })
                .collect(),
            metered.value.next.is_some(),
        ),
        receipt: metered.receipt,
        physical: metered.physical,
    })
}

/// One page of `query` from the start, with at most [`LIMIT`] rows.
fn first_page(
    snapshot: &Snapshot,
    ns: NamespaceId,
    query: &Query,
    projection: &Projection,
) -> impl Fn(Budget) -> ReadResult<KeyedPage> {
    move |budget| keyed_page(snapshot.query(ns, query, projection, LIMIT, None, budget))
}

/// Rows of the given ids, with keys when the projection has them.
fn rows(ids: &[u64], keys: bool) -> KeyedPage {
    let rows = ids
        .iter()
        .map(|&ordinal| {
            let key = RECORDS[usize::try_from(ordinal - 1).expect("small")].0;
            (ordinal, keys.then(|| key.as_bytes().to_vec()))
        })
        .collect();
    (rows, false)
}

/// `[Eq(c, "red"), Range(n, >= 2)] OR [StartsWith(c, "r")] OR
/// [NOT Eq(c, "red")]`. G1's source is c:red's posting with one probe; G2's
/// is the run c:red, c:rise, c:ruby; G3's is the row map, probed by its own
/// negated literal. G1 matches {3}, G2 {1, 2, 3, 4}, G3 {2, 4}.
fn three_groups() -> Query {
    Query {
        groups: vec![
            vec![
                eq_c("red"),
                Literal::of(Term::range(
                    name("n"),
                    Bound::Included(Value::I64(2)),
                    Bound::Unbounded,
                )),
            ],
            vec![Literal::of(Term::starts_with(name("c"), "r"))],
            vec![Literal::not(Term::eq(name("c"), Value::str("red")))],
        ],
    }
}

/// The charges of [`three_groups`] up to its primed heads, shared by the
/// page and the count. Index counts are cumulative: G1's lookup, then G2's
/// run and postings, then the head steps.
fn three_groups_opening_and_heads() -> Vec<Point> {
    vec![
        // Nothing is resolved before the lookup charge.
        point("DirectoryLookup", 1, 0, nodes(0, 0, 0)),
        // The directory's bucket and A's value object (2).
        point("G1 QueryGroup", 5, 1, nodes(2, 0, 0)),
        point("G1 TermSeek", 4, 6, nodes(2, 0, 0)),
        // G1 is open: the lookup of c:red, the term bucket (1). Its posting
        // is not stepped until G1's first head pull.
        point("G2 QueryGroup", 5, 10, nodes(2, 0, 1)),
        point("G2 TermSeek", 4, 15, nodes(2, 0, 1)),
        // The run's seek for c:"r" visits the term bucket, which reveals
        // c:red (run 1).
        point("G2 TermVisit c:red", 3, 19, nodes(2, 0, 1 + 1)),
        // c:red's posting is positioned (direct: nothing visited); c:rise
        // is in the same bucket.
        point("G2 TermVisit c:rise", 3, 22, nodes(2, 0, 2)),
        point("G2 TermVisit c:ruby", 3, 25, nodes(2, 0, 2)),
        // The step to T5, which ends the run, stays in the bucket.
        point("G3 QueryGroup", 5, 28, nodes(2, 0, 2)),
        // G3 is open with no seek. G1's first pull steps its posting (0).
        point("G1 PostingEntry id 1", 1, 33, nodes(2, 0, 2)),
        point("G1 RecordProbe id 1", 2, 34, nodes(2, 0, 2)),
        // The probe loaded row 1 (the row bucket: 1) and rejected it
        // (n = 1).
        point("G1 PostingEntry id 3", 1, 36, nodes(2, 1, 2)),
        point("G1 RecordProbe id 3", 2, 37, nodes(2, 1, 2)),
        // Row 3 loaded (1) and accepted: G1's head is 3. G2 pops id 1 from
        // its merge.
        point("G2 PostingEntry id 1", 1, 39, nodes(2, 2, 2)),
        // G3's first pull steps the row map from id 1 (its bucket: 1).
        point("G3 RowVisit id 1", 1, 40, nodes(2, 2 + 1, 2)),
        point("G3 RecordProbe id 1", 2, 41, nodes(2, 3, 2)),
        // The row map hands row 1 to the probe (no load); the next step
        // stays in the bucket.
        point("G3 RowVisit id 2", 1, 43, nodes(2, 3, 2)),
        point("G3 RecordProbe id 2", 2, 44, nodes(2, 3, 2)),
    ]
}

#[test]
fn every_budget_of_a_three_group_page_notes_each_visited_node_once() {
    let (snapshot, ns) = fixture();
    let query = three_groups();
    let mut points = three_groups_opening_and_heads();
    points.extend([
        // Heads 3, 1, 2. The head of id 1 (G2) holds no row: the page loads
        // row 1 for its emission (1) before charging it. KEY_ONLY projects
        // the 1-byte key: {ResultRow 1, ReadByte 1} = 4.
        point("emit id 1", 4, 46, nodes(2, 4, 2)),
        point("G2 PostingEntry id 2", 1, 50, nodes(2, 4, 2)),
        // G3 holds row 2.
        point("emit id 2", 4, 51, nodes(2, 4, 2)),
        point("G2 PostingEntry id 3", 1, 55, nodes(2, 4, 2)),
        // The row map steps to rows 3 and 4 inside its bucket.
        point("G3 RowVisit id 3", 1, 56, nodes(2, 4, 2)),
        point("G3 RecordProbe id 3", 2, 57, nodes(2, 4, 2)),
        point("G3 RowVisit id 4", 1, 59, nodes(2, 4, 2)),
        point("G3 RecordProbe id 4", 2, 60, nodes(2, 4, 2)),
        // G1 holds row 3; advancing G1 finds its posting exhausted (no charge).
        point("emit id 3", 4, 62, nodes(2, 4, 2)),
        point("G2 PostingEntry id 4", 1, 66, nodes(2, 4, 2)),
        // G3 holds row 4; advancing G2 and G3 finds both exhausted.
        point("emit id 4", 4, 67, nodes(2, 4, 2)),
    ]);
    let success = Success {
        // 1 + 5 × 3 groups + 4 × 2 seeks + 3 × 3 terms + 10 candidates
        // (PostingEntry 2 + 4, RowVisit 4) + 2 × 6 probes + 4 × 4 rows.
        total: 1 + 15 + 8 + 9 + 10 + 12 + 16,
        trace: nodes(
            2,
            // The row map (1) + rows 1 and 3 loaded by G1's probes (1 + 1)
            // + row 1 loaded for emission (1).
            1 + 1 + 1 + 1,
            // G1's lookup (1) and G2's run (1); the postings are direct.
            1 + 1,
        ),
        value: rows(&[1, 2, 3, 4], true),
    };
    assert_eq!(success.total, 71);
    assert_eq!(success.trace, nodes(2, 4, 2));
    assert_every_budget(
        "three-group page",
        &points,
        &success,
        first_page(&snapshot, ns, &query, &Projection::KEY_ONLY),
    );
}

#[test]
fn every_budget_of_a_three_group_count_notes_each_visited_node_once() {
    let (snapshot, ns) = fixture();
    let query = three_groups();
    // The same enumeration as the page, with no emission and so no row load
    // for it.
    let mut points = three_groups_opening_and_heads();
    points.extend([
        point("G2 PostingEntry id 2", 1, 46, nodes(2, 3, 2)),
        point("G2 PostingEntry id 3", 1, 47, nodes(2, 3, 2)),
        // The row map steps to rows 3 and 4 inside its bucket.
        point("G3 RowVisit id 3", 1, 48, nodes(2, 3, 2)),
        point("G3 RecordProbe id 3", 2, 49, nodes(2, 3, 2)),
        point("G3 RowVisit id 4", 1, 51, nodes(2, 3, 2)),
        point("G3 RecordProbe id 4", 2, 52, nodes(2, 3, 2)),
        point("G2 PostingEntry id 4", 1, 54, nodes(2, 3, 2)),
    ]);
    let success = Success {
        // The page's total without its four emissions: 71 − 16.
        total: 1 + 15 + 8 + 9 + 10 + 12,
        // The page's parts minus the emission load of row 1.
        trace: nodes(2, 1 + 1 + 1, 1 + 1),
        value: 4,
    };
    assert_eq!(success.total, 55);
    assert_eq!(success.trace, nodes(2, 3, 2));
    assert_every_budget("three-group count", &points, &success, |budget| {
        snapshot.count(ns, &query, budget)
    });
}

#[test]
fn a_later_group_failing_to_open_keeps_the_earlier_groups_visits() {
    let (snapshot, ns) = fixture();
    // [Exists(c, Str)] OR [NotEq(n, 1)] OR [StartsWith(c, "ri")]: G1 walks
    // c:∅'s posting, G2 n:∅'s posting probed by its own literal, and G3 the
    // one-term run c:rise. G1 matches {1, 2, 3, 4}, G2 {2, 3, 4}, G3 {2}.
    // G1 and G2 look their terms up while opening; their postings are
    // stepped at their first head pulls.
    let query = Query {
        groups: vec![
            vec![Literal::of(Term::exists(name("c"), TypeTag::Str))],
            vec![Literal::of(Term::not_eq(name("n"), Value::I64(1)))],
            vec![Literal::of(Term::starts_with(name("c"), "ri"))],
        ],
    };
    let points = [
        point("DirectoryLookup", 1, 0, nodes(0, 0, 0)),
        point("G1 QueryGroup", 5, 1, nodes(2, 0, 0)),
        point("G1 TermSeek", 4, 6, nodes(2, 0, 0)),
        // G1 is open: the lookup of c:∅ (the term bucket: 1).
        point("G2 QueryGroup", 5, 10, nodes(2, 0, 1)),
        point("G2 TermSeek", 4, 15, nodes(2, 0, 1)),
        // G2 is open: the lookup of n:∅ (1).
        point("G3 QueryGroup", 5, 19, nodes(2, 0, 1 + 1)),
        point("G3 TermSeek", 4, 24, nodes(2, 0, 2)),
        // The run's seek for c:"ri" visits the term bucket, which reveals
        // c:rise (1).
        point("G3 TermVisit c:rise", 3, 28, nodes(2, 0, 2 + 1)),
        // c:rise's posting is positioned (direct: 0); the step to c:ruby,
        // which ends the run, stays in the bucket. G1's first pull steps
        // c:∅'s posting (direct: 0).
        point("G1 PostingEntry id 1", 1, 31, nodes(2, 0, 3)),
        // G2's first pull steps n:∅'s posting (direct: 0).
        point("G2 PostingEntry id 1", 1, 32, nodes(2, 0, 3)),
        point("G2 RecordProbe id 1", 2, 33, nodes(2, 0, 3)),
        // Row 1 loaded (1) and rejected (n = 1).
        point("G2 PostingEntry id 2", 1, 35, nodes(2, 1, 3)),
        point("G2 RecordProbe id 2", 2, 36, nodes(2, 1, 3)),
        // Row 2 loaded (1) and accepted.
        point("G3 PostingEntry id 2", 1, 38, nodes(2, 2, 3)),
        // Heads 1, 2, 2. G1's head holds no row: row 1 is loaded for
        // emission (1). ID_ONLY: {ResultRow 1, ReadByte 0} = 3.
        point("emit id 1", 3, 39, nodes(2, 3, 3)),
        point("G1 PostingEntry id 2", 1, 42, nodes(2, 3, 3)),
        // G2 holds row 2.
        point("emit id 2", 3, 43, nodes(2, 3, 3)),
        point("G1 PostingEntry id 3", 1, 46, nodes(2, 3, 3)),
        // G3's merge is then empty.
        point("G2 PostingEntry id 3", 1, 47, nodes(2, 3, 3)),
        point("G2 RecordProbe id 3", 2, 48, nodes(2, 3, 3)),
        // Row 3 loaded by the probe (1); the emission reuses it.
        point("emit id 3", 3, 50, nodes(2, 4, 3)),
        point("G1 PostingEntry id 4", 1, 53, nodes(2, 4, 3)),
        point("G2 PostingEntry id 4", 1, 54, nodes(2, 4, 3)),
        point("G2 RecordProbe id 4", 2, 55, nodes(2, 4, 3)),
        // Row 4 loaded by the probe (1); the emission reuses it.
        point("emit id 4", 3, 57, nodes(2, 5, 3)),
    ];
    let success = Success {
        // 1 + 5 × 3 + 4 × 3 seeks + 3 × 1 term + 9 candidates (4 + 4 + 1)
        // + 2 × 4 probes + 3 × 4 rows.
        total: 1 + 15 + 12 + 3 + 9 + 8 + 12,
        trace: nodes(
            2,
            // Rows 1, 2, 3, 4 loaded by G2's probes (4 × 1) and row 1
            // loaded for emission (1).
            4 + 1,
            // G1's and G2's lookups (1 each) and G3's run (1); the postings
            // are direct.
            1 + 1 + 1,
        ),
        value: rows(&[1, 2, 3, 4], false),
    };
    assert_eq!(success.total, 60);
    assert_eq!(success.trace, nodes(2, 5, 3));
    assert_every_budget(
        "later groups failing to open",
        &points,
        &success,
        first_page(&snapshot, ns, &query, &Projection::ID_ONLY),
    );
}

#[test]
fn a_prefix_run_failing_at_each_term_visit_keeps_its_positioned_postings() {
    let (snapshot, ns) = fixture();
    let query = Query::term(Term::starts_with(name("c"), "r"));
    let points = [
        point("DirectoryLookup", 1, 0, nodes(0, 0, 0)),
        point("QueryGroup", 5, 1, nodes(2, 0, 0)),
        point("TermSeek", 4, 6, nodes(2, 0, 0)),
        // The seek for c:"r" visits the term bucket, which reveals c:red
        // (run 1); c:rise and c:ruby are in it too, and their postings, as
        // c:red's, are direct.
        point("TermVisit c:red", 3, 10, nodes(2, 0, 1)),
        point("TermVisit c:rise", 3, 13, nodes(2, 0, 1)),
        point("TermVisit c:ruby", 3, 16, nodes(2, 0, 1)),
        point("PostingEntry id 1", 1, 19, nodes(2, 0, 1)),
        // Every head holds no row: each emission loads its row (1) first.
        point("emit id 1", 3, 20, nodes(2, 1, 1)),
        point("PostingEntry id 2", 1, 23, nodes(2, 1, 1)),
        point("emit id 2", 3, 24, nodes(2, 2, 1)),
        point("PostingEntry id 3", 1, 27, nodes(2, 2, 1)),
        point("emit id 3", 3, 28, nodes(2, 3, 1)),
        point("PostingEntry id 4", 1, 31, nodes(2, 3, 1)),
        point("emit id 4", 3, 32, nodes(2, 4, 1)),
    ];
    let success = Success {
        // 1 + 5 + 4 + 3 × 3 terms + 4 candidates + 3 × 4 rows.
        total: 1 + 5 + 4 + 9 + 4 + 12,
        // Rows 1 to 4 loaded for emission; the run (1).
        trace: nodes(2, 4, 1),
        value: rows(&[1, 2, 3, 4], false),
    };
    assert_eq!(success.total, 35);
    assert_every_budget(
        "prefix run",
        &points,
        &success,
        first_page(&snapshot, ns, &query, &Projection::ID_ONLY),
    );
}

#[test]
fn a_range_run_failing_at_each_term_visit_keeps_its_positioned_postings() {
    let (snapshot, ns) = fixture();
    let query = Query::term(Term::range(
        name("n"),
        Bound::Included(Value::I64(1)),
        Bound::Excluded(Value::I64(4)),
    ));
    let points = [
        point("DirectoryLookup", 1, 0, nodes(0, 0, 0)),
        point("QueryGroup", 5, 1, nodes(2, 0, 0)),
        point("TermSeek", 4, 6, nodes(2, 0, 0)),
        // The seek for n:1 visits the term bucket; n:1 is the first entry
        // (1). n:2, n:3 and n:4, which is excluded and ends the run, are in
        // the same bucket; every posting is direct.
        point("TermVisit n:1", 3, 10, nodes(2, 0, 1)),
        point("TermVisit n:2", 3, 13, nodes(2, 0, 1)),
        point("TermVisit n:3", 3, 16, nodes(2, 0, 1)),
        point("PostingEntry id 1", 1, 19, nodes(2, 0, 1)),
        point("emit id 1", 3, 20, nodes(2, 1, 1)),
        point("PostingEntry id 2", 1, 23, nodes(2, 1, 1)),
        point("emit id 2", 3, 24, nodes(2, 2, 1)),
        point("PostingEntry id 3", 1, 27, nodes(2, 2, 1)),
        point("emit id 3", 3, 28, nodes(2, 3, 1)),
    ];
    let success = Success {
        // 1 + 5 + 4 + 3 × 3 terms + 3 candidates + 3 × 3 rows.
        total: 1 + 5 + 4 + 9 + 3 + 9,
        // Rows 1 to 3 loaded for emission; the run (1).
        trace: nodes(2, 3, 1),
        value: rows(&[1, 2, 3], false),
    };
    assert_eq!(success.total, 31);
    assert_every_budget(
        "range run",
        &points,
        &success,
        first_page(&snapshot, ns, &query, &Projection::ID_ONLY),
    );
}

#[test]
fn pulls_failing_at_posting_entries_probes_and_row_visits_keep_the_source() {
    let (snapshot, ns) = fixture();

    // NotEq(c, "red"): the source is c:∅'s posting and every candidate is
    // probed. Candidates 1 and 3 (red) are rejected, 2 and 4 accepted.
    let query = Query::term(Term::not_eq(name("c"), Value::str("red")));
    let points = [
        point("DirectoryLookup", 1, 0, nodes(0, 0, 0)),
        point("QueryGroup", 5, 1, nodes(2, 0, 0)),
        point("TermSeek", 4, 6, nodes(2, 0, 0)),
        // The lookup of c:∅ (1); its posting is direct, so its first step
        // visits nothing.
        point("PostingEntry id 1", 1, 10, nodes(2, 0, 1)),
        point("RecordProbe id 1", 2, 11, nodes(2, 0, 1)),
        // Row 1 loaded (1) and rejected.
        point("PostingEntry id 2", 1, 13, nodes(2, 1, 1)),
        point("RecordProbe id 2", 2, 14, nodes(2, 1, 1)),
        // Row 2 loaded (1) and accepted; the emission reuses it.
        point("emit id 2", 3, 16, nodes(2, 2, 1)),
        point("PostingEntry id 3", 1, 19, nodes(2, 2, 1)),
        point("RecordProbe id 3", 2, 20, nodes(2, 2, 1)),
        // Row 3 loaded (1) and rejected.
        point("PostingEntry id 4", 1, 22, nodes(2, 3, 1)),
        point("RecordProbe id 4", 2, 23, nodes(2, 3, 1)),
        // Row 4 loaded (1) and accepted; the emission reuses it.
        point("emit id 4", 3, 25, nodes(2, 4, 1)),
    ];
    let success = Success {
        // 1 + 5 + 4 + 4 candidates + 2 × 4 probes + 3 × 2 rows.
        total: 1 + 5 + 4 + 4 + 8 + 6,
        // Rows 1 to 4 loaded by the probes; the lookup (1).
        trace: nodes(2, 4, 1),
        value: rows(&[2, 4], false),
    };
    assert_eq!(success.total, 28);
    assert_every_budget(
        "NotEq page",
        &points,
        &success,
        first_page(&snapshot, ns, &query, &Projection::ID_ONLY),
    );

    // Match-all: the source is the row map, which hands its rows over, so
    // nothing is loaded and nothing is probed.
    let query = Query::match_all();
    let points = [
        point("DirectoryLookup", 1, 0, nodes(0, 0, 0)),
        point("QueryGroup", 5, 1, nodes(2, 0, 0)),
        // The row map's first step visits its bucket (1). Before the fix a
        // match-all read failing here reported no record node at all.
        point("RowVisit id 1", 1, 6, nodes(2, 1, 0)),
        point("emit id 1", 3, 7, nodes(2, 1, 0)),
        // Each later step stays in the bucket.
        point("RowVisit id 2", 1, 10, nodes(2, 1, 0)),
        point("emit id 2", 3, 11, nodes(2, 1, 0)),
        point("RowVisit id 3", 1, 14, nodes(2, 1, 0)),
        point("emit id 3", 3, 15, nodes(2, 1, 0)),
        point("RowVisit id 4", 1, 18, nodes(2, 1, 0)),
        point("emit id 4", 3, 19, nodes(2, 1, 0)),
    ];
    let success = Success {
        // 1 + 5 + 4 row visits + 3 × 4 rows.
        total: 1 + 5 + 4 + 12,
        // The whole row map, once.
        trace: nodes(2, 1, 0),
        value: rows(&[1, 2, 3, 4], false),
    };
    assert_eq!(success.total, 22);
    assert_every_budget(
        "match-all page",
        &points,
        &success,
        first_page(&snapshot, ns, &query, &Projection::ID_ONLY),
    );
}

#[test]
fn row_emission_failures_keep_every_source_and_row_load() {
    let (snapshot, ns) = fixture();
    // Eq(c, "red") with KEY_ONLY: each emission loads its row (the head of
    // a posting holds none) and then charges {ResultRow 1, ReadByte 1}.
    let query = Query::all(vec![eq_c("red")]);
    let points = [
        point("DirectoryLookup", 1, 0, nodes(0, 0, 0)),
        point("QueryGroup", 5, 1, nodes(2, 0, 0)),
        point("TermSeek", 4, 6, nodes(2, 0, 0)),
        // The lookup of c:red (1); its posting is direct.
        point("PostingEntry id 1", 1, 10, nodes(2, 0, 1)),
        // Row 1 loaded for emission (1), before the emission charge.
        point("emit id 1", 4, 11, nodes(2, 1, 1)),
        point("PostingEntry id 3", 1, 15, nodes(2, 1, 1)),
        // Row 3 loaded for emission (1).
        point("emit id 3", 4, 16, nodes(2, 1 + 1, 1)),
    ];
    let success = Success {
        // 1 + 5 + 4 + 2 candidates + 4 × 2 rows.
        total: 1 + 5 + 4 + 2 + 8,
        // Rows 1 and 3 loaded once each; the lookup (1).
        trace: nodes(2, 1 + 1, 1),
        value: rows(&[1, 3], true),
    };
    assert_eq!(success.total, 20);
    assert_every_budget(
        "Eq page emission",
        &points,
        &success,
        first_page(&snapshot, ns, &query, &Projection::KEY_ONLY),
    );
}

/// Snapshot 1 of a namespace with nine records: ids 1 to 8 hold
/// `c: "red"`, id 9 `c: "rise"`.
///
/// Directory: one bucket and the namespace's value object (2). Row map: nine
/// rows of 20 or 21 bytes, one bucket; a row load visits it (1). Term map:
/// c:Str:∅ (nine ids: chunked, `len ‖ root`, 40 bytes), c:"red" (eight
/// ids: chunked) and c:"rise" (one id: direct), 123 bytes in one bucket; a
/// lookup or a run's seek visits it (1). The two chunked postings have a
/// directory each: chunk 0 and a list of nine or eight low parts (18 or 16
/// bytes, inside the bucket), one bucket. A chunked posting's first step
/// visits its directory's bucket (1); its later steps stay inside the
/// container.
fn chunked_fixture() -> (Snapshot, NamespaceId) {
    let mut engine = Engine::new(PriceSchedule::FIXTURE);
    let mut branch = begin(&engine, None);
    let ns = add_namespace(&mut branch, ALICE, "shop");
    for ordinal in 1..=9u64 {
        let colour = if ordinal <= 8 { "red" } else { "rise" };
        let key = format!("{ordinal}");
        let cells = vec![(name("c"), attr(Value::str(colour)))];
        let created = apply(&mut branch, ALICE, create_record(ns, &key, cells));
        assert_eq!(created.effect, Effect::RecordCreated { id: rid(ordinal) });
    }
    publish(&mut engine, branch);
    let snapshot = engine.head_snapshot();
    assert_eq!(snapshot.term_count(ns), Some(3));
    (snapshot, ns)
}

#[test]
fn chunked_postings_keep_their_directory_visits_when_a_read_stops() {
    let (snapshot, ns) = chunked_fixture();
    let ids = |range: std::ops::RangeInclusive<u64>| -> KeyedPage {
        (range.map(|id| (id, None)).collect(), false)
    };

    // StartsWith(c, "r"): a run of c:red (chunked) and c:rise (direct).
    // c:red's posting is positioned (its directory's bucket visited) before
    // the TermVisit of c:rise is charged: a rejection there must report it.
    let query = Query::term(Term::starts_with(name("c"), "r"));
    let mut points = vec![
        point("DirectoryLookup", 1, 0, nodes(0, 0, 0)),
        point("QueryGroup", 5, 1, nodes(2, 0, 0)),
        point("TermSeek", 4, 6, nodes(2, 0, 0)),
        // The run's seek visits the term bucket and reveals c:red (1).
        point("TermVisit c:red", 3, 10, nodes(2, 0, 1)),
        // c:red's posting positioned: its directory's bucket (1).
        point("TermVisit c:rise", 3, 13, nodes(2, 0, 1 + 1)),
    ];
    // c:rise positioned (direct: 0); the run ends inside the bucket. Each
    // head holds no row: its emission loads it (1) first. ID_ONLY: 3.
    for id in 1..=9u64 {
        let at = 16 + 4 * (id - 1);
        points.push(point("PostingEntry", 1, at, nodes(2, id - 1, 2)));
        points.push(point("emit", 3, at + 1, nodes(2, id, 2)));
    }
    let success = Success {
        // 1 + 5 + 4 + 2 × 3 terms + 9 candidates + 3 × 9 rows.
        total: 1 + 5 + 4 + 6 + 9 + 27,
        // Nine row loads; the run (1) and c:red's directory (1).
        trace: nodes(2, 9, 2),
        value: ids(1..=9),
    };
    assert_eq!(success.total, 52);
    assert_every_budget(
        "chunked prefix run",
        &points,
        &success,
        first_page(&snapshot, ns, &query, &Projection::ID_ONLY),
    );

    // NotEq(c, "red"): the source is c:∅'s chunked posting, every
    // candidate probed. Its first step (its directory's bucket) precedes
    // the first PostingEntry charge: a rejection there must report it.
    let query = Query::term(Term::not_eq(name("c"), Value::str("red")));
    let mut points = vec![
        point("DirectoryLookup", 1, 0, nodes(0, 0, 0)),
        point("QueryGroup", 5, 1, nodes(2, 0, 0)),
        point("TermSeek", 4, 6, nodes(2, 0, 0)),
    ];
    // The lookup of c:∅ (1) and its directory's bucket (1); each probe
    // loads its row (1); rows 1 to 8 are red and rejected, row 9 accepted.
    for id in 1..=9u64 {
        let at = 10 + 3 * (id - 1);
        points.push(point("PostingEntry", 1, at, nodes(2, id - 1, 2)));
        points.push(point("RecordProbe", 2, at + 1, nodes(2, id - 1, 2)));
    }
    // The emission reuses row 9.
    points.push(point("emit id 9", 3, 37, nodes(2, 9, 2)));
    let success = Success {
        // 1 + 5 + 4 + 9 candidates + 2 × 9 probes + 3 × 1 row.
        total: 1 + 5 + 4 + 9 + 18 + 3,
        trace: nodes(2, 9, 2),
        value: ids(9..=9),
    };
    assert_eq!(success.total, 40);
    assert_every_budget(
        "chunked NotEq page",
        &points,
        &success,
        first_page(&snapshot, ns, &query, &Projection::ID_ONLY),
    );
}
