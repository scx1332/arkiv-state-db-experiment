//! The single engine profile: hard caps, scalar encodings, and adversarial proofs.

use arkiv_db::{CellName, NamespaceName, TypeTag, Value, decode_exact, encode};

use crate::support::vocab::{OWNER, add_namespace, apply, attr, begin, create_record, publish};

#[test]
fn profile_constants_and_name_length_bounds() {
    assert_eq!(arkiv_db::LAYOUT_VERSION, 3);
    assert_eq!(arkiv_db::state::STATE_FORMAT, arkiv_db::LAYOUT_VERSION);
    assert_eq!(arkiv_db::proof::PROOF_VERSION, arkiv_db::LAYOUT_VERSION);
    for len in [0, 20, 21, 32, 33] {
        assert_eq!(
            CellName::new(&"a".repeat(len)).is_ok(),
            len > 0 && len <= CellName::MAX_LEN
        );
        assert_eq!(
            NamespaceName::new(&"a".repeat(len)).is_ok(),
            len > 0 && len <= 20
        );
    }
}

fn values() -> Vec<Value> {
    vec![
        Value::I32(i32::MIN),
        Value::I32(-1),
        Value::I32(0),
        Value::I32(i32::MAX),
        Value::U256([255; 32]),
        Value::Dec([255; 32]),
        Value::Bytes32([255; 32]),
        Value::Addr([255; 20]),
        Value::Key([255; 32]),
        Value::Bytes4([255; 4]),
        Value::Bytes8([255; 8]),
        Value::Bytes16([255; 16]),
        Value::U32(u32::MAX),
        Value::U128(u128::MAX),
        Value::I128(i128::MIN),
        Value::I256([255; 32]),
        Value::Dec32(-1),
        Value::Dec64(i64::MAX),
        Value::Dec128(-1),
        Value::f32(-0.5).unwrap(),
        Value::f64(f64::INFINITY).unwrap(),
        Value::Date32(-1),
        Value::Timestamp64(i64::MIN),
    ]
}

#[test]
fn scalar_widths_and_tags_round_trip() {
    for v in values() {
        let wire = encode(&v);
        assert_eq!(wire.len(), 1 + v.encoded_len());
        assert_eq!(decode_exact::<TypeTag>(&[v.tag().id()]).unwrap(), v.tag());
        assert_eq!(decode_exact::<Value>(&wire).unwrap(), v);
        assert_eq!(
            Value::from_term_bytes(v.tag(), &v.term_bytes().unwrap()),
            Some(v.clone())
        );
        for n in 0..wire.len() {
            assert!(decode_exact::<Value>(&wire[..n]).is_err());
        }
        let mut long = wire.clone();
        long.push(0);
        assert!(decode_exact::<Value>(&long).is_err());
        assert!(Value::from_term_bytes(v.tag(), &vec![0; v.encoded_len() - 1]).is_none());
        assert!(Value::from_term_bytes(v.tag(), &vec![0; v.encoded_len() + 1]).is_none());
    }
    // `type id ‖ term bytes`: i32 is golem id 16, stored sign-flipped.
    assert_eq!(encode(&Value::I32(-1)), vec![16, 127, 255, 255, 255]);
    assert_eq!(
        Value::I32(-1).term_bytes().unwrap(),
        vec![127, 255, 255, 255]
    );
    let mut tags: Vec<_> = values().iter().map(|v| v.tag().id()).collect();
    tags.sort_unstable();
    tags.dedup();
    assert_eq!(
        tags,
        [
            4, 8, 9, 10, 11, 12, 14, 15, 16, 18, 19, 20, 21, 22, 23, 24, 25, 28, 29, 64
        ]
    );
    assert_ne!(
        encode(&Value::U256([0; 32])),
        encode(&Value::Bytes32([0; 32]))
    );
    assert_ne!(encode(&Value::Dec([0; 32])), encode(&Value::Key([0; 32])));
}

#[test]
fn all_scalars_prove_equality_and_reject_typed_substitution() {
    use arkiv_db::proof::{EqQuery, EqRequest, ProofLimits, SnapshotRef, verify_eq};
    use arkiv_db::{B256, Budget, Engine, Limits, PriceSchedule};
    let mut engine = Engine::new(PriceSchedule::FIXTURE);
    let mut branch = begin(&engine, None);
    let ns = add_namespace(&mut branch, OWNER, "scalars");
    let mut all = values();
    all.extend([
        Value::Bool(true),
        Value::U64(u64::MAX),
        Value::I64(i64::MIN),
        Value::str(&"é".repeat(Limits::DEFAULT_INDEXED_LEN / 2)),
    ]);
    let attribute = CellName::new(&"a".repeat(CellName::MAX_LEN)).unwrap();
    for (n, value) in all.iter().enumerate() {
        let cells = vec![(attribute.clone(), attr(value.clone()))];
        apply(&mut branch, OWNER, create_record(ns, [n as u8], cells));
    }
    publish(&mut engine, branch);
    let snapshot = engine.head_snapshot();
    let snapshot_ref = SnapshotRef {
        genesis_hash: B256::ZERO,
        height: 1,
        block_hash: B256::ZERO,
        state_root: snapshot.state_root(),
    };
    let verify = |request: &EqRequest, proof: &[u8]| {
        verify_eq(
            request,
            None,
            proof,
            ProofLimits::default(),
            Limits::DEFAULT,
        )
    };
    for value in all {
        let request = EqRequest {
            snapshot: snapshot_ref.clone(),
            query: EqQuery {
                namespace: ns,
                attribute: attribute.clone(),
                value,
            },
            limit: 20,
            continuation: None,
        };
        let proof = snapshot
            .prove_eq(&request, ProofLimits::default(), Budget::unlimited())
            .unwrap()
            .bytes;
        let arkiv_db::proof::VerifiedEq::Page(verified) = verify(&request, &proof).unwrap() else {
            panic!("expected page")
        };
        assert_eq!(verified.rows.len(), 1);
        let mut substituted = request.clone();
        substituted.query.value = Value::Addr([0; 20]);
        assert!(verify(&substituted, &proof).is_err());
        for n in [0, 4, proof.len() / 2, proof.len() - 1] {
            assert!(verify(&request, &proof[..n]).is_err());
        }
        let mut old = proof.clone();
        old[..4].copy_from_slice(&(arkiv_db::proof::PROOF_VERSION ^ 3).to_be_bytes());
        assert!(verify(&request, &old).is_err());
    }
}

#[test]
fn foreign_genesis_magic_and_state_format_are_rejected() {
    use arkiv_db::{PriceSchedule, StateHeader, durable::EngineGenesis};
    let genesis = EngineGenesis::new([3; 32], PriceSchedule::FIXTURE);
    let mut wire = encode(&genesis);
    wire[7] = b'2';
    assert!(decode_exact::<EngineGenesis>(&wire).is_err());
    // A state header (or genesis) of an earlier layout is rejected, never
    // reinterpreted, with an error naming the version found and the one
    // this build reads.
    for old in [1u32, 2] {
        let mut state = encode(&genesis.initial_header());
        state[..4].copy_from_slice(&old.to_be_bytes());
        let error = decode_exact::<StateHeader>(&state).unwrap_err();
        assert_eq!(
            error,
            arkiv_db::DecodeError::UnsupportedVersion {
                kind: "StateHeader",
                version: old,
                expected: 3,
            }
        );
        assert_eq!(
            error.to_string(),
            format!("unsupported StateHeader version {old}: this build reads version 3")
        );
        // The genesis profile carries the layout, the state format and the
        // proof version (after the magic and the codec version).
        for at in [8, 16, 28] {
            let mut wire = encode(&genesis);
            wire[at..at + 4].copy_from_slice(&old.to_be_bytes());
            assert_eq!(
                decode_exact::<EngineGenesis>(&wire).unwrap_err(),
                arkiv_db::DecodeError::UnsupportedVersion {
                    kind: "engine profile",
                    version: old,
                    expected: 3,
                }
            );
        }
    }
}
