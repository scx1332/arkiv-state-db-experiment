//! Complete range results use an independent row model, never Engine::query.
use std::ops::Bound::{self, Excluded, Included, Unbounded};

use arkiv_db::{
    B256, Budget, Decoder, Encoder, Engine, Limits, Row, Snapshot, StateHeader, Value,
    decode_exact, encode,
    proof::{
        ProofError, RangeProofLimits, RangeQuery, RangeRequest, SnapshotRef, VerifiedRange,
        verify_range, verify_range_inspected,
    },
};

use crate::support::{
    object_store::reopen,
    proofs::{
        RowWitness, assert_no_other_length_is_accepted, complete, engine_with_rows, flipped,
        in_bounds, put_row_witnesses, range_proof, read_row_witnesses, snapshot_ref,
    },
    vocab::{attr, charged, field, name, ns, rid},
};

/// One record per value under `score`, an attribute where the flag is set
/// and a field otherwise.
fn fixture(values: Vec<(Value, bool)>) -> (Engine, Vec<Row>) {
    let cells = values.into_iter().map(|(value, attribute)| {
        let cell = if attribute { attr(value) } else { field(value) };
        vec![(name("score"), cell)]
    });
    engine_with_rows(Limits::DEFAULT, "ranges", cells)
}
fn request(snapshot: &Snapshot, lower: Bound<Value>, upper: Bound<Value>) -> RangeRequest {
    RangeRequest {
        snapshot: snapshot_ref(snapshot),
        query: RangeQuery {
            namespace: ns(1),
            attribute: name("score"),
            lower,
            upper,
        },
    }
}
fn verify(r: &RangeRequest, bytes: &[u8]) -> Result<VerifiedRange, ProofError> {
    let result = verify_range(r, bytes, RangeProofLimits::default(), Limits::DEFAULT);
    // The inspecting entry point must agree on every proof, honest or not.
    let inspected = verify_range_inspected(r, bytes, RangeProofLimits::default(), Limits::DEFAULT);
    assert_eq!(result, inspected.map(|(result, _)| result));
    result
}
fn verified(r: &RangeRequest, bytes: &[u8]) -> Vec<Row> {
    let result = complete(verify(r, bytes).unwrap());
    assert_eq!(result.posting_count, result.rows.len());
    result.rows
}

#[test]
fn typed_ranges_are_complete_in_record_order_with_exact_boundaries() {
    let values = [11, 0, 9, 20, 10, 15, 11, u64::MAX];
    let mut input = values
        .into_iter()
        .map(|n| (Value::U64(n), true))
        .collect::<Vec<_>>();
    input.extend([
        (Value::U64(11), false),
        (Value::str("11"), true),
        (Value::I64(11), true),
    ]);
    let (engine, model) = fixture(input);
    let snapshot = engine.head_snapshot();
    let bounds = [
        Unbounded,
        Included(Value::U64(0)),
        Excluded(Value::U64(0)),
        Included(Value::U64(10)),
        Excluded(Value::U64(11)),
        Included(Value::U64(12)),
        Included(Value::U64(20)),
        Excluded(Value::U64(u64::MAX)),
    ];
    for lower in &bounds {
        for upper in &bounds {
            if *lower == Unbounded && *upper == Unbounded {
                continue;
            }
            let r = request(&snapshot, lower.clone(), upper.clone());
            assert_eq!(decode_exact::<RangeRequest>(&encode(&r)).unwrap(), r);
            let expected = model
                .iter()
                .filter(|row| {
                    row.cells.iter().any(|(_, cell)| {
                        cell.is_attribute()
                            && cell.value.tag() == arkiv_db::TypeTag::U64
                            && in_bounds(&cell.value, lower, upper)
                    })
                })
                .cloned()
                .collect::<Vec<_>>();
            assert_eq!(
                verified(&r, &range_proof(&snapshot, &r)),
                expected,
                "{lower:?}..{upper:?}"
            );
        }
    }
}

#[test]
fn signed_numeric_extremes_and_each_supported_numeric_index() {
    let mut groups = vec![
        vec![
            Value::I64(i64::MAX),
            Value::I64(-1),
            Value::I64(i64::MIN),
            Value::I64(0),
        ],
        vec![Value::U64(u64::MAX), Value::U64(1), Value::U64(0)],
    ];
    groups.push(vec![
        Value::I32(i32::MAX),
        Value::I32(-1),
        Value::I32(i32::MIN),
        Value::I32(0),
    ]);
    groups.push(vec![
        Value::U256([255; 32]),
        Value::U256([1; 32]),
        Value::U256([0; 32]),
    ]);
    let mut min = [0; 32];
    min[0] = 128;
    let mut max = [255; 32];
    max[0] = 127;
    groups.push(vec![
        Value::Dec(max),
        Value::Dec([255; 32]),
        Value::Dec(min),
        Value::Dec([0; 32]),
    ]);
    for values in groups {
        let (engine, model) = fixture(values.iter().cloned().map(|v| (v, true)).collect());
        let snapshot = engine.head_snapshot();
        for value in values {
            for inclusive in [false, true] {
                let bound = if inclusive {
                    Included(value.clone())
                } else {
                    Excluded(value.clone())
                };
                for (lower, upper) in [
                    (bound.clone(), Unbounded),
                    (Unbounded, bound.clone()),
                    (bound.clone(), bound.clone()),
                ] {
                    let r = request(&snapshot, lower.clone(), upper.clone());
                    let expected = model
                        .iter()
                        .filter(|row| in_bounds(&row.cells[0].1.value, &lower, &upper))
                        .cloned()
                        .collect::<Vec<_>>();
                    assert_eq!(verified(&r, &range_proof(&snapshot, &r)), expected);
                }
            }
        }
    }
}

#[test]
fn absent_namespace_attribute_type_and_empty_index_are_authenticated() {
    for input in [vec![], vec![(Value::U64(10), true), (Value::U64(20), true)]] {
        let (engine, _) = fixture(input);
        let snapshot = engine.head_snapshot();
        let mut r = request(
            &snapshot,
            Included(Value::U64(12)),
            Included(Value::U64(18)),
        );
        assert!(verified(&r, &range_proof(&snapshot, &r)).is_empty());
        r.query.attribute = name("missing");
        assert!(verified(&r, &range_proof(&snapshot, &r)).is_empty());
        r.query.attribute = name("score");
        r.query.lower = Included(Value::I64(-2));
        r.query.upper = Unbounded;
        assert!(verified(&r, &range_proof(&snapshot, &r)).is_empty());
        r.query.namespace = ns(2);
        assert_eq!(
            verify(&r, &range_proof(&snapshot, &r)),
            Ok(VerifiedRange::NamespaceAbsent)
        );
    }
}

#[test]
fn unsupported_and_mixed_bounds_fail_before_reading() {
    let (engine, _) = fixture(vec![]);
    let snapshot = engine.head_snapshot();
    for (lower, upper) in [
        (Unbounded, Unbounded),
        (Included(Value::U64(1)), Included(Value::I64(2))),
        (Included(Value::str("a")), Included(Value::Bool(true))),
        (Included(Value::bytes(b"a")), Unbounded),
        (
            Unbounded,
            Excluded(Value::str(
                &"x".repeat(arkiv_db::Limits::DEFAULT_INDEXED_LEN + 1),
            )),
        ),
    ] {
        let r = request(&snapshot, lower, upper);
        assert!(
            snapshot
                .prove_range(&r, RangeProofLimits::default(), Budget::unlimited())
                .is_err()
        );
        assert!(verify(&r, &[]).is_err());
    }
}

#[test]
fn every_limit_fails_closed_and_never_becomes_a_partial_page() {
    let (engine, _) = fixture((0..65).map(|n| (Value::U64(n), true)).collect());
    let snapshot = engine.head_snapshot();
    let all = request(&snapshot, Included(Value::U64(0)), Unbounded);
    assert_eq!(
        snapshot
            .prove_range(
                &all,
                RangeProofLimits {
                    max_terms: 64,
                    max_rows: 64,
                    ..RangeProofLimits::default()
                },
                Budget::unlimited()
            )
            .unwrap_err(),
        ProofError::ProofLimitExceeded
    );
    let r = request(
        &snapshot,
        Included(Value::U64(10)),
        Included(Value::U64(12)),
    );
    let bytes = range_proof(&snapshot, &r);
    let mut limits = Vec::new();
    let default = RangeProofLimits::default();
    limits.push(RangeProofLimits {
        max_terms: 2,
        ..default
    });
    limits.push(RangeProofLimits {
        max_rows: 2,
        ..default
    });
    limits.push(RangeProofLimits {
        max_posting_ids: 2,
        ..default
    });
    limits.push(RangeProofLimits {
        max_proof_bytes: bytes.len() - 1,
        ..default
    });
    limits.push(RangeProofLimits {
        max_nodes: 0,
        ..default
    });
    limits.push(RangeProofLimits {
        max_allocated_bytes: 1,
        ..default
    });
    limits.push(RangeProofLimits {
        max_verification_work: 1,
        ..default
    });
    for caps in limits {
        assert!(
            snapshot.prove_range(&r, caps, Budget::unlimited()).is_err(),
            "{caps:?}"
        );
        assert!(
            verify_range(&r, &bytes, caps, Limits::DEFAULT).is_err(),
            "{caps:?}"
        );
    }
    assert_eq!(
        snapshot
            .prove_range(&r, default, Budget::limit(1))
            .unwrap_err(),
        ProofError::BudgetExceeded
    );
    // Neither max_page nor any continuation exists in this profile.
    let caps = RangeProofLimits {
        max_terms: 80,
        max_rows: 80,
        ..default
    };
    let bytes = snapshot
        .prove_range(&all, caps, Budget::unlimited())
        .unwrap()
        .bytes;
    assert!(
        verify_range(
            &all,
            &bytes,
            caps,
            Limits {
                max_page: 1,
                ..Limits::DEFAULT
            }
        )
        .is_ok()
    );
    let extreme = RangeProofLimits {
        max_nodes: usize::MAX,
        ..default
    };
    assert!(verify_range(&r, &range_proof(&snapshot, &r), extreme, Limits::DEFAULT).is_ok());
}

/// A range response, parsed by hand: the envelope, the catalog path, the
/// term interval's witness, one directory witness per term (empty for a
/// direct posting) and the rows.
#[derive(Clone)]
struct Wire {
    version: u32,
    tag: u8,
    snapshot: SnapshotRef,
    digest: B256,
    header: StateHeader,
    catalog: Vec<Vec<u8>>,
    interval: Vec<Vec<u8>>,
    postings: Vec<Vec<Vec<u8>>>,
    rows: Vec<RowWitness>,
}
impl Wire {
    fn read(bytes: &[u8], term_count: usize) -> Self {
        let mut d = Decoder::new(bytes);
        let mut wire = Self {
            version: d.u32().unwrap(),
            tag: d.u8().unwrap(),
            snapshot: d.get().unwrap(),
            digest: d.get().unwrap(),
            header: d.get().unwrap(),
            catalog: d.get().unwrap(),
            interval: d.get().unwrap(),
            postings: vec![],
            rows: vec![],
        };
        for _ in 0..term_count {
            wire.postings.push(d.get().unwrap());
        }
        wire.rows = read_row_witnesses(&mut d);
        d.finish().unwrap();
        wire
    }
    fn bytes(&self) -> Vec<u8> {
        let mut e = Encoder::new();
        e.u32(self.version);
        e.u8(self.tag);
        e.put(&self.snapshot);
        e.put(&self.digest);
        e.put(&self.header);
        e.put(&self.catalog);
        e.put(&self.interval);
        for posting in &self.postings {
            e.put(posting);
        }
        put_row_witnesses(&mut e, &self.rows);
        e.into_bytes()
    }
}

#[test]
fn omitted_terms_postings_rows_and_tampered_bindings_cannot_verify() {
    // 400 records: 20 at position 0, 30 at positions 100 to 108 (a chunked
    // posting of nine ids), 70 at position 399 and the rest outside the
    // range. 400 rows and key bindings need several buckets, so the first
    // and last records' paths end in different buckets of both maps and a
    // substituted path changes bytes.
    let (engine, _) = fixture(
        (0..400u64)
            .map(|position| match position {
                0 => 20,
                100..=108 => 30,
                399 => 70,
                _ => 1_000 + position,
            })
            .map(|n| (Value::U64(n), true))
            .collect(),
    );
    let snapshot = engine.head_snapshot();
    let r = request(
        &snapshot,
        Included(Value::U64(15)),
        Included(Value::U64(75)),
    );
    let bytes = range_proof(&snapshot, &r);
    let wire = Wire::read(&bytes, 3);
    assert_eq!(wire.bytes(), bytes);
    assert_eq!(verified(&r, &bytes).len(), 11);
    // Terms 20 and 70 are direct: their ids are in the term entries. Term
    // 30 is chunked: one bucket holding chunk 0's list.
    assert!(wire.postings[0].is_empty() && wire.postings[2].is_empty());
    assert_eq!(wire.postings[1].len(), 1);
    let (first, last) = (0, wire.rows.len() - 1);
    assert_ne!(wire.rows[first].1, wire.rows[last].1);
    assert_ne!(wire.rows[first].2, wire.rows[last].2);
    let reject = |what: &str, change: &dyn Fn(&mut Wire)| {
        let mut changed = wire.clone();
        change(&mut changed);
        assert!(verify(&r, &changed.bytes()).is_err(), "accepted: {what}");
    };
    for i in 0..wire.interval.len() {
        reject(&format!("interval node {i} omitted"), &|w| {
            w.interval.remove(i);
        });
    }
    reject("chunked posting's directory omitted", &|w| {
        w.postings[1].clear();
    });
    reject("directory node repeated", &|w| {
        let node = w.postings[1][0].clone();
        w.postings[1].push(node);
    });
    reject("directory node bit flipped", &|w| w.postings[1][0][5] ^= 1);
    reject("a directory witness for a direct posting", &|w| {
        w.postings[0] = w.postings[1].clone();
    });
    reject("two terms' evidence swapped", &|w| w.postings.swap(0, 1));
    for i in 0..wire.rows.len() {
        reject(&format!("row witness {i} omitted"), &|w| {
            w.rows.remove(i);
        });
    }
    reject("interval node repeated", &|w| {
        w.interval.push(w.interval[0].clone())
    });
    reject("row witnesses swapped", &|w| w.rows.swap(0, 1));
    reject("key binding of another row", &|w| {
        w.rows[first].2 = w.rows[last].2.clone()
    });
    reject("row path of another row", &|w| {
        w.rows[first].1 = w.rows[last].1.clone()
    });
    reject("state header changed", &|w| w.header.catalog_len += 1);
    reject("snapshot height changed", &|w| w.snapshot.height += 1);
    reject("query digest zeroed", &|w| w.digest = B256::ZERO);
    assert_no_other_length_is_accepted(&bytes, |bytes| verify(&r, bytes).is_ok());
    for index in (0..bytes.len()).step_by(31) {
        assert!(verify(&r, &flipped(&bytes, index, 128)).is_err());
    }
    let mut changed = r.clone();
    changed.query.lower = Excluded(Value::U64(15));
    assert!(verify(&changed, &bytes).is_err());
    changed = r.clone();
    changed.query.namespace = ns(2);
    assert!(verify(&changed, &bytes).is_err());
    changed = r.clone();
    changed.snapshot.state_root = B256::ZERO;
    assert!(verify(&changed, &bytes).is_err());
    // An empty gap still requires its boundary/interior-absence witness.
    let empty = request(
        &snapshot,
        Included(Value::U64(31)),
        Included(Value::U64(69)),
    );
    let mut w = Wire::read(&range_proof(&snapshot, &empty), 0);
    w.interval.clear();
    assert!(verify(&empty, &w.bytes()).is_err());
}

#[test]
fn a_range_proof_of_another_layout_is_refused_naming_both_versions() {
    let (engine, _) = fixture(vec![(Value::U64(5), true)]);
    let snapshot = engine.head_snapshot();
    let r = request(&snapshot, Included(Value::U64(1)), Unbounded);
    let bytes = range_proof(&snapshot, &r);
    assert_eq!(&bytes[..4], &3u32.to_be_bytes());
    for found in [1u32, 2, 4] {
        let mut old = bytes.clone();
        old[..4].copy_from_slice(&found.to_be_bytes());
        assert_eq!(
            verify(&r, &old),
            Err(ProofError::UnsupportedVersion { found, expected: 3 })
        );
    }
}

#[test]
fn reopened_proof_reads_only_matching_index_region_and_selected_rows() {
    use arkiv_db::{MapKind, OperationClass as Op};
    use arkiv_db_storage::versioned::SpaceId;
    use std::collections::BTreeSet;
    // 300 values 100 apart, and twenty records of value 50: a chunked
    // posting outside the range.
    let (engine, _) = fixture(
        (0..300)
            .map(|n| (Value::U64(n * 100), true))
            .chain((0..20).map(|_| (Value::U64(50), true)))
            .collect(),
    );
    let original = engine.head_snapshot();
    let r = request(
        &original,
        Included(Value::U64(12300)),
        Included(Value::U64(12500)),
    );
    let generated = original
        .prove_range(
            &r,
            RangeProofLimits::default(),
            Budget::unlimited().traced(),
        )
        .unwrap();
    let ledger = generated.receipt.ledger.unwrap();
    assert_eq!(charged(&ledger, Op::RecordProbe), 3);
    assert_eq!(charged(&ledger, Op::PostingEntry), 3);
    assert_eq!(charged(&ledger, Op::TermVisit), 3);
    assert_eq!(
        charged(&ledger, Op::ProofByte),
        generated.bytes.len() as u64
    );
    let wire = Wire::read(&generated.bytes, 3);
    let needed_terms = wire
        .interval
        .iter()
        .map(alloy_primitives::keccak256)
        .collect::<BTreeSet<_>>();
    let needed_rows = wire
        .rows
        .iter()
        .flat_map(|(_, path, _)| path)
        .map(alloy_primitives::keccak256)
        .collect::<BTreeSet<_>>();
    // The three terms in range hold one id each: direct postings, so no
    // directory is read at all.
    assert!(wire.postings.iter().all(Vec::is_empty));
    let staged = original.staged_state(1);
    let (kept, removed): (Vec<_>, Vec<_>) =
        staged.objects.iter().cloned().partition(|o| match o.map {
            MapKind::Terms => needed_terms.contains(&o.id),
            MapKind::Rows => needed_rows.contains(&o.id),
            MapKind::Postings => false,
            _ => true,
        });
    // Every term, row and directory object the proof does not supply is
    // unavailable: 300 terms and 320 rows fill several buckets each, of
    // which the interval needs at most two and three rows at most three.
    // Two postings outside the range are chunked: the existence term's (320
    // ids: one bucket and its 640-byte list as a value object) and value
    // 50's (twenty ids: one bucket), three directory objects in all.
    let count = |map| removed.iter().filter(|o| o.map == map).count();
    assert!(count(MapKind::Terms) > 0, "unrelated term buckets removed");
    assert!(count(MapKind::Rows) > 0, "unrelated row buckets removed");
    assert_eq!(
        count(MapKind::Postings),
        3,
        "the outside directories removed"
    );
    // Every object is stored; the ones the proof does not need read as
    // absent.
    let (store, reopened) = reopen(&original.state_header(), staged.clone());
    for object in &removed {
        store.override_object(object.space, object.locator, None);
    }
    let snapshot = reopened.head_snapshot();
    assert_eq!(range_proof(&snapshot, &r), generated.bytes);
    let required = *needed_terms.last().unwrap();
    let required = kept.iter().find(|o| o.id == required.0).unwrap().locator;
    store.override_object(SpaceId::Namespace(1), required, None);
    assert_eq!(
        snapshot
            .prove_range(&r, RangeProofLimits::default(), Budget::unlimited())
            .unwrap_err(),
        ProofError::StorageUnavailable
    );
}

#[test]
fn inspected_range_connects_exact_boundary_nodes_postings_and_rows() {
    let (engine, _) = fixture(
        [9, 10, 15, 20, 21]
            .into_iter()
            .map(|n| (Value::U64(n), true))
            .collect(),
    );
    let snapshot = engine.head_snapshot();
    let r = request(
        &snapshot,
        Included(Value::U64(10)),
        Excluded(Value::U64(20)),
    );
    let bytes = range_proof(&snapshot, &r);
    let (_, inspection) =
        verify_range_inspected(&r, &bytes, RangeProofLimits::default(), Limits::DEFAULT).unwrap();
    assert_eq!(inspection.state_header.root(), r.snapshot.state_root);
    let roots = inspection.namespace.unwrap();
    let interval = inspection.interval.unwrap();
    assert_eq!(interval.root, roots.terms.0);
    let leaves = interval.leaves.iter().flatten().collect::<Vec<_>>();
    // Five value terms and the existence term weigh far less than a
    // bucket: the interval opens the one bucket that holds them all, whole.
    // Its entries outside the interval (the existence term, 9, the excluded
    // endpoint 20, and 21) appear, decoded but never included; exactly 10
    // and 15 are included.
    assert_eq!(interval.trace.nodes.len(), 1);
    let shown: Vec<(Option<Value>, bool)> = leaves
        .iter()
        .map(|l| (l.value.clone(), l.included))
        .collect();
    let mut expected = vec![(None, false)];
    expected.extend(
        [(9, false), (10, true), (15, true), (20, false), (21, false)]
            .map(|(n, included)| (Some(Value::U64(n)), included)),
    );
    assert_eq!(shown, expected);
    assert_eq!(inspection.posting_sets.len(), 2);
    for (term, expected) in inspection.posting_sets.iter().zip([2, 3]) {
        let leaf = interval.leaves[term.term_node_index]
            .iter()
            .find(|leaf| leaf.key == term.term_key)
            .unwrap();
        assert_eq!(leaf.value.as_ref(), Some(&term.value));
        assert_eq!(leaf.key, term.term_key);
        // One id: a direct posting, whose id is in the term entry.
        assert_eq!(leaf.directory_root, term.posting.directory_root);
        assert_eq!(leaf.directory_root, None);
        assert_eq!(leaf.direct_ids, term.posting.ids);
        assert_eq!(term.posting.ids, vec![rid(expected)]);
        assert_eq!(term.posting.ids, term.posting.selected_ids);
        for map in [arkiv_db::MapKind::Rows, arkiv_db::MapKind::Keys] {
            let path = inspection
                .point_paths
                .iter()
                .find(|p| p.map == map && p.record_id == Some(term.posting.ids[0]))
                .unwrap();
            assert_eq!(
                path.root,
                if map == arkiv_db::MapKind::Rows {
                    roots.rows.0
                } else {
                    roots.keys.0
                }
            );
            assert_eq!(path.trace.terminal, arkiv_db_trie::PathTerminal::Inclusion);
        }
    }
    let wire = Wire::read(&bytes, 2);
    assert_eq!(interval.supplied_nodes, wire.interval.len());
    for node in &interval.trace.nodes {
        if node.path_node.source != arkiv_db_trie::PathSource::Inline {
            assert_eq!(
                node.path_node.rlp,
                wire.interval[node.path_node.proof_index]
            );
        }
    }
    for caps in [
        RangeProofLimits {
            max_proof_bytes: bytes.len() - 1,
            ..RangeProofLimits::default()
        },
        RangeProofLimits {
            max_allocated_bytes: 1,
            ..RangeProofLimits::default()
        },
        RangeProofLimits {
            max_verification_work: 1,
            ..RangeProofLimits::default()
        },
    ] {
        assert!(verify_range_inspected(&r, &bytes, caps, Limits::DEFAULT).is_err());
    }
    // Inspection consumes additional metered resources: find a budget just
    // sufficient for ordinary verification and ensure tracing cannot bypass it.
    let mut low = 0;
    let mut high = RangeProofLimits::default().max_allocated_bytes;
    while low < high {
        let middle = low + (high - low) / 2;
        let caps = RangeProofLimits {
            max_allocated_bytes: middle,
            ..RangeProofLimits::default()
        };
        if verify_range(&r, &bytes, caps, Limits::DEFAULT).is_ok() {
            high = middle;
        } else {
            low = middle + 1;
        }
    }
    let caps = RangeProofLimits {
        max_allocated_bytes: low,
        ..RangeProofLimits::default()
    };
    assert!(verify_range(&r, &bytes, caps, Limits::DEFAULT).is_ok());
    assert_eq!(
        verify_range_inspected(&r, &bytes, caps, Limits::DEFAULT).unwrap_err(),
        ProofError::ProofLimitExceeded
    );
    // Empty and reversed ranges retain authenticated structure where required.
    for (lower, upper) in [
        (Excluded(Value::U64(10)), Excluded(Value::U64(15))),
        (Included(Value::U64(20)), Included(Value::U64(10))),
        (Unbounded, Excluded(Value::U64(9))),
        (Excluded(Value::U64(21)), Unbounded),
    ] {
        let empty = request(&snapshot, lower, upper);
        let bytes = range_proof(&snapshot, &empty);
        let (result, trace) =
            verify_range_inspected(&empty, &bytes, RangeProofLimits::default(), Limits::DEFAULT)
                .unwrap();
        assert!(matches!(result,VerifiedRange::Complete(ref r) if r.rows.is_empty()));
        assert!(trace.posting_sets.is_empty());
        assert!(
            trace
                .interval
                .unwrap()
                .leaves
                .iter()
                .flatten()
                .all(|l| !l.included)
        );
    }
}

#[test]
fn thousand_row_ranges_are_complete_and_overflow_fails_closed() {
    for distinct in [false, true] {
        let (engine, expected) = fixture(
            (0..1_001)
                .map(|n| (Value::U64(if distinct { n } else { 7 }), true))
                .collect(),
        );
        let snapshot = engine.head_snapshot();
        let all = request(&snapshot, Included(Value::U64(0)), Unbounded);
        let caps = RangeProofLimits::default();
        assert_eq!(caps.max_rows, 1_000);
        assert_eq!(caps.max_terms, 1_000);
        assert_eq!(
            snapshot
                .prove_range(&all, caps, Budget::unlimited())
                .unwrap_err(),
            ProofError::ProofLimitExceeded
        );
        let (engine, expected) = if distinct {
            (engine, expected)
        } else {
            fixture(vec![(Value::U64(7), true); 1_000])
        };
        let snapshot = engine.head_snapshot();
        let query = request(
            &snapshot,
            Included(Value::U64(0)),
            Included(Value::U64(999)),
        );
        let bytes = snapshot
            .prove_range(
                &query,
                RangeProofLimits {
                    max_proof_bytes: (8 * 1024 * 1024 - 4096) / 2,
                    ..caps
                },
                Budget::limit(10_000_000),
            )
            .unwrap()
            .bytes;
        let result = complete(verify_range(&query, &bytes, caps, Limits::DEFAULT).unwrap());
        let rows = result.rows;
        assert_eq!(result.term_count, if distinct { 1_000 } else { 1 });
        assert_eq!(rows, expected[..1_000]);
        assert!(
            verify_range(
                &query,
                &bytes,
                RangeProofLimits {
                    max_rows: 999,
                    ..caps
                },
                Limits::DEFAULT
            )
            .is_err()
        );
        if distinct {
            assert!(
                verify_range(
                    &query,
                    &bytes,
                    RangeProofLimits {
                        max_terms: 999,
                        ..caps
                    },
                    Limits::DEFAULT
                )
                .is_err()
            );
        }
    }
}

/// Every golem-grid ordered type proves complete ranges in value order;
/// other types in the same attribute never leak in.
#[test]
fn golem_grid_ordered_types_prove_complete_ranges() {
    let f64v = |x: f64| Value::f64(x).unwrap();
    let f32v = |x: f32| Value::f32(x).unwrap();
    let mut neg = [0xff; 32];
    neg[31] = 0xfe;
    let families: Vec<Vec<Value>> = vec![
        [f64::NEG_INFINITY, -2.5, -0.0, 1e-300, 3.0, f64::INFINITY]
            .map(f64v)
            .to_vec(),
        [f32::MIN, -1.0, 0.0, 0.5, f32::MAX].map(f32v).to_vec(),
        [i32::MIN, -1, 0, 7, i32::MAX].map(Value::Dec32).to_vec(),
        [-5, 0, 5].map(Value::Dec64).to_vec(),
        [i128::MIN, 0, i128::MAX].map(Value::Dec128).to_vec(),
        [i128::MIN, -1, 1].map(Value::I128).to_vec(),
        [neg, [0; 32], [0x7f; 32]].map(Value::I256).to_vec(),
        [0, 9, u32::MAX].map(Value::U32).to_vec(),
        [0, 9, u128::MAX].map(Value::U128).to_vec(),
        [-719_162, 0, 20_000].map(Value::Date32).to_vec(),
        [i64::MIN, 0, 1_700_000_000_000_000]
            .map(Value::Timestamp64)
            .to_vec(),
    ];
    let mut input: Vec<(Value, bool)> = families
        .iter()
        .flatten()
        .map(|value| (value.clone(), true))
        .collect();
    input.push((Value::I64(0), true));
    input.push((Value::Bytes4([0; 4]), true));
    let (engine, rows) = fixture(input);
    let snapshot = engine.head_snapshot();
    for family in &families {
        let lower = Included(family[1].clone());
        let upper = Excluded(family[family.len() - 1].clone());
        let r = request(&snapshot, lower.clone(), upper.clone());
        let expected: Vec<Row> = rows
            .iter()
            .filter(|row| in_bounds(&row.cells[0].1.value, &lower, &upper))
            .cloned()
            .collect();
        assert_eq!(expected.len(), family.len() - 2, "{:?}", family[1]);
        assert_eq!(verified(&r, &range_proof(&snapshot, &r)), expected);
    }
}
