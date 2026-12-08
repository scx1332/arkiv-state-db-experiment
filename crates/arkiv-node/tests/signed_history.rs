//! Storage outcomes and trust boundaries for retained bodies and light
//! headers, on the append-only stores
//! (docs/proposals/2026-12-08-append-only-history.md).

use alloy_primitives::keccak256;
use arkiv_db::{
    B256, Budget, CellName, Engine, NamespaceId, Value, decode_exact, encode,
    proof::{EqQuery, EqRequest, SnapshotRef, VerifiedEq},
};
use arkiv_node::signed::{
    appendlog::{DiskMedia, Limits, MemoryMedia},
    crypto::Signer,
    history::{BODY_CAP, BodyRef, History},
    legacy,
    light::Light,
    protocol::{SignedGenesis, SignedHeader},
};
use std::sync::Arc;

mod signed_support;

fn signed_genesis() -> (SignedGenesis, Signer) {
    (
        signed_support::genesis(9003, 1000, [7; 16], 1, 100, &[1]),
        signed_support::signer(1),
    )
}

fn certificate(genesis: &SignedGenesis, signer: &Signer) -> SignedHeader {
    SignedHeader::sign(genesis, genesis.header(), signer).unwrap()
}

fn next(genesis: &SignedGenesis, signer: &Signer, parent: &SignedHeader, tag: u8) -> SignedHeader {
    let mut header = parent.header;
    header.height += 1;
    header.parent_hash = parent.header.hash();
    header.timestamp_ms = genesis.earliest_timestamp(header.height).unwrap();
    header.inputs_digest = B256::repeat_byte(tag);
    SignedHeader::sign(genesis, header, signer).unwrap()
}

fn conflict(genesis: &SignedGenesis, signer: &Signer, header: &SignedHeader) -> SignedHeader {
    let mut native = header.header;
    native.inputs_digest = B256::repeat_byte(0xee);
    SignedHeader::sign(genesis, native, signer).unwrap()
}

fn message<T>(result: arkiv_node::signed::Result<T>) -> &'static str {
    result.err().expect("expected rejection").code.as_str()
}

/// A body of the block `certificate` names: a block's encoding starts with
/// its format version and its certificate.
fn body(certificate: &SignedHeader, rest: &[u8]) -> Vec<u8> {
    let mut bytes = 1u32.to_be_bytes().to_vec();
    bytes.extend_from_slice(&encode(certificate));
    bytes.extend_from_slice(rest);
    bytes
}

/// The certificates of heights `0..=height` of one chain.
fn chain(genesis: &SignedGenesis, signer: &Signer, height: u64) -> Vec<SignedHeader> {
    let mut chain = vec![certificate(genesis, signer)];
    for _ in 0..height {
        let parent = chain.last().unwrap().clone();
        chain.push(next(genesis, signer, &parent, 1));
    }
    chain
}

#[test]
fn bodies_keep_their_references_and_a_later_candidate_replaces_the_first() {
    let media = MemoryMedia::new();
    let (genesis, signer) = signed_genesis();
    let headers = chain(&genesis, &signer, 1);
    let mut history = History::create(media.clone(), genesis.hash()).unwrap();
    history
        .persist_block(&headers[0], &body(&headers[0], b""))
        .unwrap();
    let a = body(&headers[1], b"candidate A, retained payload sentinel");
    let expected = history.reference(&a).unwrap();
    let first = history.persist_block(&headers[1], &a).unwrap();
    assert_eq!(first, expected);
    // The reference is the raw keccak of the frame, as node.redb holds it.
    let mut framed = b"ARKSIGNEDBODY1".to_vec();
    framed.extend_from_slice(genesis.hash().as_slice());
    framed.extend_from_slice(&(a.len() as u32).to_be_bytes());
    framed.extend_from_slice(&a);
    assert_eq!(first.id, keccak256(&framed));
    // Idempotent: nothing is written again.
    let records = history.records();
    assert_eq!(history.persist_block(&headers[1], &a).unwrap(), first);
    assert_eq!(history.records(), records);
    // Another candidate at the height replaces the first.
    let other = next(&genesis, &signer, &headers[0], 2);
    let b = body(&other, b"candidate B");
    let second = history.persist_block(&other, &b).unwrap();
    assert_ne!(first, second);
    assert_eq!(history.read_body(1, &second).unwrap(), b);
    assert_eq!(message(history.read_body(1, &first)), "HistoryUnavailable");
    assert_eq!(history.indexed(1).unwrap().unwrap().certificate, other);
    // The body must be the certificate's block.
    let third = next(&genesis, &signer, &other, 3);
    assert_eq!(
        message(history.persist_block(&third, &body(&other, b""))),
        "InvalidRequest"
    );
    drop(history);
    let reopened = History::open(media, genesis.hash()).unwrap();
    assert_eq!(reopened.read_body(1, &second).unwrap(), b);
    let (indexed, bytes) = reopened.read_height(0).unwrap().unwrap();
    assert_eq!(
        (indexed.certificate, bytes),
        (headers[0].clone(), body(&headers[0], b""))
    );
}

#[test]
fn a_disk_history_reopens_with_the_same_references_and_refuses_a_second_handle() {
    let dir = std::env::temp_dir().join(format!(
        "arkiv-signed-history-{}",
        arkiv_db_storage::versioned::DatabaseId::random()
    ));
    let (genesis, signer) = signed_genesis();
    let headers = chain(&genesis, &signer, 3);
    let references: Vec<BodyRef> = {
        let media = Arc::new(DiskMedia::open(&dir, true).unwrap());
        let mut history = History::create(media, genesis.hash()).unwrap();
        assert!(
            DiskMedia::open(&dir, true).is_err(),
            "the directory is locked"
        );
        headers
            .iter()
            .map(|h| {
                history
                    .persist_block(h, &body(h, &[h.header.height as u8; 100]))
                    .unwrap()
            })
            .collect()
    };
    let media = Arc::new(DiskMedia::open(&dir, false).unwrap());
    let history = History::open(media, genesis.hash()).unwrap();
    for (h, reference) in headers.iter().zip(&references) {
        assert_eq!(
            history.read_body(h.header.height, reference).unwrap(),
            body(h, &[h.header.height as u8; 100])
        );
    }
    drop(history);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn body_limits_and_the_reference_codec_are_exact() {
    let (genesis, signer) = signed_genesis();
    let root = certificate(&genesis, &signer);
    let mut history = History::create(MemoryMedia::new(), genesis.hash()).unwrap();
    let mut bytes = body(&root, &[]);
    bytes.resize(BODY_CAP, 0xab);
    let reference = history.persist_block(&root, &bytes).unwrap();
    assert_eq!(history.read_body(0, &reference).unwrap(), bytes);
    let encoded = encode(&reference);
    assert_eq!(encoded.len(), 36);
    assert_eq!(decode_exact::<BodyRef>(&encoded).unwrap(), reference);
    for end in 0..encoded.len() {
        assert!(decode_exact::<BodyRef>(&encoded[..end]).is_err());
    }
    let mut trailing = encoded;
    trailing.push(0);
    assert!(decode_exact::<BodyRef>(&trailing).is_err());
    let invalid = BodyRef {
        id: reference.id,
        len: (BODY_CAP + 1) as u32,
    };
    assert!(decode_exact::<BodyRef>(&encode(&invalid)).is_err());
    assert_eq!(message(history.read_body(0, &invalid)), "StorageCorrupt");
    let records = history.records();
    bytes.push(0);
    assert_eq!(
        message(history.persist_block(&root, &bytes)),
        "CapacityReached"
    );
    assert_eq!(history.records(), records);
}

#[test]
fn another_chain_role_or_damaged_body_is_refused() {
    let media = MemoryMedia::new();
    let (genesis, signer) = signed_genesis();
    let root = certificate(&genesis, &signer);
    let mut history = History::create(media.clone(), genesis.hash()).unwrap();
    let reference = history.persist_block(&root, &body(&root, b"body")).unwrap();
    assert_eq!(
        message(History::open(media.clone(), B256::repeat_byte(2))),
        "IdentityMismatch"
    );
    assert_eq!(
        message(History::open(MemoryMedia::new(), genesis.hash())),
        "IdentityMismatch"
    );
    assert_eq!(
        message(Light::open(media.clone(), &genesis)),
        "IdentityMismatch"
    );
    for len in [reference.len - 1, reference.len + 1] {
        assert_eq!(
            message(history.read_body(0, &BodyRef { len, ..reference })),
            "HistoryUnavailable"
        );
    }
    drop(history);
    // A flipped byte in the body: the frame no longer hashes to its
    // reference, at open (the newest body is checked) and on read.
    let name = "00000001.seg";
    let mut bytes = media.contents(name).unwrap();
    let at = bytes.windows(4).position(|w| w == b"body").unwrap();
    bytes[at] ^= 1;
    media.replace(name, bytes);
    assert_eq!(
        message(History::open(media.clone(), genesis.hash())),
        "StorageCorrupt"
    );
}

#[test]
fn absent_pending_body_requires_the_exact_retry() {
    let (genesis, signer) = signed_genesis();
    let root = certificate(&genesis, &signer);
    let candidate = body(&root, b"sole pending body");
    // A write that fails, and a sync that fails and loses the write.
    for fault in [0, 1] {
        let media = MemoryMedia::new();
        let mut history = History::create(media.clone(), genesis.hash()).unwrap();
        let expected = history.reference(&candidate).unwrap();
        let records = history.records();
        if fault == 0 {
            media.fail_writes(1);
        } else {
            media.fail_syncs(1, true);
        }
        assert!(history.persist_block(&root, &candidate).is_err());
        let other = body(&root, b"replacement");
        assert_eq!(
            message(history.persist_block(&root, &other)),
            "CommitUncertain"
        );
        assert_eq!(message(history.read_body(0, &expected)), "CommitUncertain");
        assert_eq!(
            message(history.retry_exact_block(&root, &other)),
            "PendingHistoryMismatch"
        );
        assert_eq!(history.retry_pending().unwrap(), expected);
        assert_eq!(history.read_body(0, &expected).unwrap(), candidate);
        assert_eq!(history.records(), records + 1);
        assert_eq!(message(history.retry_pending()), "NoPendingHistory");
    }
}

#[test]
fn a_body_written_but_not_acknowledged_never_becomes_acknowledged() {
    let (genesis, signer) = signed_genesis();
    let root = certificate(&genesis, &signer);
    let media = MemoryMedia::new();
    let mut history = History::create(media.clone(), genesis.hash()).unwrap();
    let candidate = body(&root, b"unknown durability");
    let reference = history.reference(&candidate).unwrap();
    // The sync fails; the bytes stay readable.
    media.fail_syncs(1, false);
    assert_eq!(
        message(history.persist_block(&root, &candidate)),
        "CommitUncertain"
    );
    for _ in 0..2 {
        assert_eq!(message(history.retry_pending()), "CommitUncertain");
        assert_eq!(message(history.read_body(0, &reference)), "CommitUncertain");
        assert_eq!(
            message(history.persist_block(&root, &candidate)),
            "CommitUncertain"
        );
    }
    drop(history);
    // After a restart it is an orphan the state may or may not name.
    let history = History::open(media, genesis.hash()).unwrap();
    assert_eq!(history.read_body(0, &reference).unwrap(), candidate);
}

#[test]
fn a_failed_recovery_keeps_the_candidate_for_the_next_retry() {
    let (genesis, signer) = signed_genesis();
    let root = certificate(&genesis, &signer);
    let media = MemoryMedia::new();
    let mut history = History::create(media.clone(), genesis.hash()).unwrap();
    let candidate = body(&root, b"candidate");
    let expected = history.reference(&candidate).unwrap();
    media.fail_writes(1);
    assert!(history.persist_block(&root, &candidate).is_err());
    media.fail_reads(1);
    assert_eq!(message(history.retry_pending()), "StorageUnavailable");
    assert_eq!(
        message(history.persist_block(&root, &body(&root, b"replacement"))),
        "CommitUncertain"
    );
    assert_eq!(history.retry_pending().unwrap(), expected);
}

#[test]
fn a_read_failure_before_the_body_is_taken_is_retried_exactly() {
    let (genesis, signer) = signed_genesis();
    let root = certificate(&genesis, &signer);
    let media = MemoryMedia::new();
    let mut history = History::create(media.clone(), genesis.hash()).unwrap();
    let candidate = body(&root, b"exact candidate");
    let reference = history.reference(&candidate).unwrap();
    media.fail_reads(1);
    assert_eq!(
        message(history.persist_block(&root, &candidate)),
        "StorageUnavailable"
    );
    assert_eq!(message(history.retry_pending()), "NoPendingHistory");
    assert_eq!(
        history.retry_exact_block(&root, &candidate).unwrap(),
        reference
    );
    assert_eq!(history.read_body(0, &reference).unwrap(), candidate);
}

#[test]
fn a_conflict_during_a_pending_write_blocks_every_retry() {
    let (genesis, signer) = signed_genesis();
    let root = certificate(&genesis, &signer);
    let media = MemoryMedia::new();
    let mut history = History::create(media.clone(), genesis.hash()).unwrap();
    let candidate = body(&root, b"candidate");
    media.fail_syncs(1, true);
    assert_eq!(
        message(history.persist_block(&root, &candidate)),
        "CommitUncertain"
    );
    assert_eq!(
        message(history.freeze_conflict(b"caller-authenticated evidence")),
        "CommitUncertain"
    );
    assert_eq!(message(history.retry_pending()), "ChainConflict");
    assert_eq!(
        message(history.retry_exact_block(&root, &candidate)),
        "ChainConflict"
    );
    assert_eq!(
        message(history.persist_block(&root, &candidate)),
        "ChainConflict"
    );
}

#[test]
fn conflict_evidence_survives_reopen() {
    let media = MemoryMedia::new();
    let (genesis, signer) = signed_genesis();
    let headers = chain(&genesis, &signer, 1);
    let mut history = History::create(media.clone(), genesis.hash()).unwrap();
    history
        .persist_block(&headers[0], &body(&headers[0], b""))
        .unwrap();
    let second = conflict(&genesis, &signer, &headers[1]);
    history
        .freeze_conflict(&encode(&(headers[1].clone(), second)))
        .unwrap();
    assert_eq!(
        message(history.persist_block(&headers[1], &body(&headers[1], b""))),
        "ChainConflict"
    );
    drop(history);
    assert_eq!(
        message(History::open(media, genesis.hash())),
        "ChainConflict"
    );
}

/// The first certificate seen at a height is kept and returned against a
/// different one, across a reopen; a block's certificate counts as seen.
#[test]
fn observations_survive_reopen_and_a_block_is_its_own_observation() {
    let media = MemoryMedia::new();
    let (genesis, signer) = signed_genesis();
    let headers = chain(&genesis, &signer, 2);
    let mut history = History::create(media.clone(), genesis.hash()).unwrap();
    for h in &headers[..2] {
        history.persist_block(h, &body(h, b"")).unwrap();
    }
    assert!(history.remember_header(&headers[2]).unwrap().is_none());
    assert!(history.remember_header(&headers[2]).unwrap().is_none());
    assert_eq!(
        history
            .remember_header(&conflict(&genesis, &signer, &headers[1]))
            .unwrap(),
        Some(headers[1].clone())
    );
    drop(history);
    let mut history = History::open(media.clone(), genesis.hash()).unwrap();
    let other = conflict(&genesis, &signer, &headers[2]);
    let prior = history.remember_header(&other).unwrap().unwrap();
    assert_eq!(prior, headers[2]);
    history.freeze_conflict(&encode(&(prior, other))).unwrap();
    assert_eq!(
        message(History::open(media, genesis.hash())),
        "ChainConflict"
    );
}

/// A follower observes a block's certificate and then imports the block:
/// one record and one sync. An observation no block followed is written
/// and synced by `sync`.
#[test]
fn an_observed_block_costs_one_record_and_one_sync() {
    let media = MemoryMedia::new();
    let (genesis, signer) = signed_genesis();
    let headers = chain(&genesis, &signer, 3);
    let mut history = History::create(media.clone(), genesis.hash()).unwrap();
    history
        .persist_block(&headers[0], &body(&headers[0], b""))
        .unwrap();
    for h in &headers[1..3] {
        let (records, syncs) = (history.records(), media.syncs());
        assert!(history.remember_header(h).unwrap().is_none());
        history.persist_block(h, &body(h, b"block")).unwrap();
        assert_eq!((history.records(), media.syncs()), (records + 1, syncs + 1));
    }
    let (records, syncs) = (history.records(), media.syncs());
    assert!(history.remember_header(&headers[3]).unwrap().is_none());
    history.sync().unwrap();
    assert_eq!((history.records(), media.syncs()), (records + 1, syncs + 1));
    // Nothing left to sync.
    history.sync().unwrap();
    assert_eq!(media.syncs(), syncs + 1);
    // A power cut keeps every acknowledged body and the synced observation.
    history.abandon();
    media.power_cut();
    let mut history = History::open(media, genesis.hash()).unwrap();
    assert_eq!(history.indexed(2).unwrap().unwrap().certificate, headers[2]);
    assert_eq!(
        history
            .remember_header(&conflict(&genesis, &signer, &headers[3]))
            .unwrap(),
        Some(headers[3].clone())
    );
}

/// A failed observation write fences the history like a failed body.
#[test]
fn an_uncertain_observation_write_fences_body_publication() {
    let (genesis, signer) = signed_genesis();
    let headers = chain(&genesis, &signer, 2);
    let media = MemoryMedia::new();
    let mut history = History::create(media.clone(), genesis.hash()).unwrap();
    history
        .persist_block(&headers[0], &body(&headers[0], b""))
        .unwrap();
    history.remember_header(&headers[2]).unwrap();
    media.fail_writes(1);
    assert!(history.sync().is_err());
    assert_eq!(
        message(history.persist_block(&headers[1], &body(&headers[1], b""))),
        "CommitUncertain"
    );
    assert_eq!(
        message(history.retry_exact_block(&headers[1], &body(&headers[1], b""))),
        "CommitUncertain"
    );
}

fn small() -> Limits {
    Limits {
        segment_bytes: 8 << 10,
        runway_bytes: 1 << 10,
        ..Limits::default()
    }
}

/// The prune floor moves per call as before; a segment is deleted once all
/// its blocks are below it, after the genesis body and the observations
/// above the floor in it are written again.
#[test]
fn pruning_serves_nothing_below_the_floor_and_deletes_whole_segments() {
    let media = MemoryMedia::new();
    let (genesis, signer) = signed_genesis();
    let headers = chain(&genesis, &signer, 120);
    let mut history = History::create_with(media.clone(), genesis.hash(), small()).unwrap();
    history
        .persist_block(&headers[0], &body(&headers[0], b"genesis"))
        .unwrap();
    // An observation far ahead lands in the first segment.
    let far = next(&genesis, &signer, &headers[120], 9);
    history.remember_header(&far).unwrap();
    for h in &headers[1..=100] {
        history.persist_block(h, &body(h, &[7; 300])).unwrap();
    }
    let segments = history.segments().len();
    assert!(segments > 3, "{segments} segments");
    let floor = history.prune_below(50, 10).unwrap().height;
    assert!((11..50).contains(&floor), "{floor}");
    assert_eq!(history.indexed(floor - 1).unwrap(), None);
    assert!(history.indexed(floor).unwrap().is_some());
    assert!(history.read_height(floor - 1).unwrap().is_none());
    while history.pruned().unwrap().height < 90 {
        history.prune_below(90, 10).unwrap();
    }
    assert_eq!(history.pruned().unwrap().height, 90);
    assert!(history.segments().len() < segments, "segments were deleted");
    assert!(history.segments()[0].1.max_block.unwrap() >= 90);
    // Kept: the genesis body, the bodies from the floor up, the far
    // observation.
    assert_eq!(
        history.read_height(0).unwrap().unwrap().1,
        body(&headers[0], b"genesis")
    );
    for height in 90..=100 {
        assert!(history.read_height(height).unwrap().is_some(), "{height}");
    }
    assert_eq!(
        history
            .remember_header(&conflict(&genesis, &signer, &far))
            .unwrap(),
        Some(far.clone())
    );
    drop(history);
    let mut history = History::open_with(media, genesis.hash(), small()).unwrap();
    assert_eq!(history.pruned().unwrap().height, 90);
    assert!(history.indexed(89).unwrap().is_none());
    assert_eq!(
        history.read_height(0).unwrap().unwrap().0.certificate,
        headers[0]
    );
    assert_eq!(
        history
            .remember_header(&conflict(&genesis, &signer, &far))
            .unwrap(),
        Some(far)
    );
    for h in &headers[101..=120] {
        history.persist_block(h, &body(h, &[7; 300])).unwrap();
    }
}

/// A run directory of 0.2.0-alpha.2 (a `history.redb` or `headers.redb`
/// database) is refused, with a message naming the file; a new one gets
/// the text file that an earlier version refuses to open.
#[test]
fn a_run_directory_of_an_earlier_version_is_refused() {
    use arkiv_db_redb::{RedbConfig, RedbStore};
    let dir = std::env::temp_dir().join(format!(
        "arkiv-legacy-{}",
        arkiv_db_storage::versioned::DatabaseId::random()
    ));
    let (genesis, signer) = signed_genesis();
    let root = certificate(&genesis, &signer);
    for (file, light) in [("history.redb", false), ("headers.redb", true)] {
        let old = dir.join(format!("old-{file}"));
        std::fs::create_dir_all(&old).unwrap();
        drop(RedbStore::create(old.join(file), RedbConfig::default()).unwrap());
        let refused = if light {
            legacy::headers(&old, genesis.clone(), root.clone())
                .err()
                .unwrap()
        } else {
            legacy::history(&old, genesis.hash(), true).err().unwrap()
        };
        assert_eq!(refused.code.as_str(), "IdentityMismatch");
        let cause = refused.cause.unwrap();
        assert!(
            cause.contains(file) && cause.contains("empty run directory"),
            "{cause}"
        );
        assert!(!old.join(if light { "headers" } else { "history" }).exists());
        let new = dir.join(format!("new-{file}"));
        std::fs::create_dir_all(&new).unwrap();
        if light {
            legacy::headers(&new, genesis.clone(), root.clone()).unwrap();
        } else {
            legacy::history(&new, genesis.hash(), true).unwrap();
        }
        let marker = std::fs::read(new.join(file)).unwrap();
        assert!(marker.starts_with(b"arkiv: "));
        assert!(RedbStore::open(new.join(file), RedbConfig::default()).is_err());
        // The marked directory opens again.
        if light {
            legacy::headers(&new, genesis.clone(), root.clone()).unwrap();
        } else {
            legacy::history(&new, genesis.hash(), false).unwrap();
        }
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn light_authenticates_chain_and_reopens_only_the_pinned_profile() {
    let store = MemoryMedia::new();
    let (genesis, signer) = signed_genesis();
    let root = certificate(&genesis, &signer);
    let mut light = Light::create(store.clone(), genesis.clone(), root.clone()).unwrap();
    let first = next(&genesis, &signer, &root, 1);
    let second = next(&genesis, &signer, &first, 2);
    light
        .append(&[first.clone(), second.clone()], &second)
        .unwrap();
    light
        .append(&[first.clone(), second.clone()], &second)
        .unwrap();
    assert_eq!(light.head, second.header);
    assert_eq!(light.header(1).unwrap(), first);
    let reopened = Light::open(store.clone(), &genesis).unwrap();
    assert_eq!(reopened.head, second.header);
    assert_eq!(reopened.header(0).unwrap(), root);
    let mut other = genesis.clone();
    other.run_id = [8; 16];
    assert_eq!(
        message(Light::open(store.clone(), &other)),
        "IdentityMismatch"
    );
    assert_eq!(
        message(History::open(store, genesis.hash())),
        "IdentityMismatch"
    );
    let history_store = MemoryMedia::new();
    History::create(history_store.clone(), genesis.hash()).unwrap();
    assert_eq!(
        message(Light::open(history_store, &genesis)),
        "IdentityMismatch"
    );
}

#[test]
fn light_rejects_invalid_signature_parent_time_and_gap_without_freezing() {
    let store = MemoryMedia::new();
    let (genesis, signer) = signed_genesis();
    let root = certificate(&genesis, &signer);
    let mut light = Light::create(store.clone(), genesis.clone(), root.clone()).unwrap();
    let first = next(&genesis, &signer, &root, 1);
    let mut bad = first.clone();
    bad.signature = [0; 65];
    assert!(light.append(std::slice::from_ref(&bad), &bad).is_err());
    let mut parent = first.header;
    parent.parent_hash = B256::repeat_byte(4);
    let bad_parent = SignedHeader::sign(&genesis, parent, &signer).unwrap();
    let mut invalid_parent_light =
        Light::create(MemoryMedia::new(), genesis.clone(), root.clone()).unwrap();
    assert_eq!(
        message(invalid_parent_light.append(std::slice::from_ref(&bad_parent), &bad_parent)),
        "InvalidHeader"
    );
    assert_eq!(invalid_parent_light.head, root.header);
    // Before the schedule floor (start + height × period).
    let mut bad_time = first.clone();
    bad_time.header.timestamp_ms -= 1;
    bad_time.signature = signer.sign_digest(bad_time.intent_digest()).unwrap();
    assert_eq!(
        message(light.append(std::slice::from_ref(&bad_time), &bad_time)),
        "InvalidHeader"
    );
    let second = next(&genesis, &signer, &first, 2);
    assert_eq!(
        message(light.append(std::slice::from_ref(&second), &second)),
        "BlockNotSynced"
    );
    assert_eq!(light.head, root.header);
    assert_eq!(light.health.as_str(), "following");
    light.append(&[first], &second).unwrap();
    assert_eq!(light.health.as_str(), "stalled");
    light
        .append(std::slice::from_ref(&second), &second)
        .unwrap();
    assert_eq!(Light::open(store, &genesis).unwrap().head, second.header);
}

#[test]
fn light_persists_both_authentic_conflicting_certificates_and_refuses_reopen() {
    let store = MemoryMedia::new();
    let (genesis, signer) = signed_genesis();
    let root = certificate(&genesis, &signer);
    let mut light = Light::create(store.clone(), genesis.clone(), root.clone()).unwrap();
    let first = next(&genesis, &signer, &root, 1);
    light.append(std::slice::from_ref(&first), &first).unwrap();
    let other = conflict(&genesis, &signer, &first);
    let mut forged = other.clone();
    forged.signature[0] ^= 1;
    assert!(light.append(&[], &forged).is_err());
    assert_eq!(light.header(1).unwrap(), first);
    assert_eq!(message(light.append(&[], &other)), "ChainConflict");
    // Both certificates are in the store, as the evidence.
    let segment = store.contents("00000001.seg").unwrap();
    let evidence = encode(&(first, other));
    assert!(segment.windows(evidence.len()).any(|w| w == evidence));
    assert_eq!(message(light.header(0)), "ChainConflict");
    assert_eq!(message(Light::open(store, &genesis)), "ChainConflict");
}

#[test]
fn light_accepts_a_different_valid_signature_for_the_same_native_header() {
    use k256::{
        Scalar,
        ecdsa::{SigningKey, hazmat::SignPrimitive},
    };
    let store = MemoryMedia::new();
    let (genesis, signer) = signed_genesis();
    let root = certificate(&genesis, &signer);
    let first = next(&genesis, &signer, &root, 1);
    // Explicit alternate ECDSA nonce, only for this fixed test key/vector.
    let key = SigningKey::from_slice(&[1; 32]).unwrap();
    let (signature, recovery) = key
        .as_nonzero_scalar()
        .as_ref()
        .try_sign_prehashed(Scalar::from(17u64), &first.intent_digest().0.into())
        .unwrap();
    let recovery = recovery.unwrap();
    assert!(!recovery.is_x_reduced());
    let mut alternate = first.clone();
    alternate.signature[..64].copy_from_slice(&signature.to_bytes());
    alternate.signature[64] = u8::from(recovery.is_y_odd());
    assert_ne!(first.signature, alternate.signature);
    alternate.authenticate(&genesis).unwrap();
    let mut light = Light::create(store.clone(), genesis.clone(), root).unwrap();
    light.append(std::slice::from_ref(&first), &first).unwrap();
    light
        .append(std::slice::from_ref(&alternate), &alternate)
        .unwrap();
    assert_eq!(light.head, first.header);
    assert_eq!(Light::open(store, &genesis).unwrap().head, first.header);
}

#[test]
fn light_detects_conflicts_inside_a_batch_and_between_batch_and_sample() {
    for include_conflict in [true, false] {
        let store = MemoryMedia::new();
        let (genesis, signer) = signed_genesis();
        let root = certificate(&genesis, &signer);
        let first = next(&genesis, &signer, &root, 1);
        let other = conflict(&genesis, &signer, &first);
        let mut light = Light::create(store.clone(), genesis.clone(), root.clone()).unwrap();
        let batch = if include_conflict {
            vec![first, other.clone()]
        } else {
            vec![first]
        };
        assert_eq!(message(light.append(&batch, &other)), "ChainConflict");
        assert_eq!(light.head, root.header);
        assert_eq!(message(Light::open(store, &genesis)), "ChainConflict");
    }
}

#[test]
fn future_sampled_certificates_are_durable_evidence_but_not_accepted_headers() {
    let store = MemoryMedia::new();
    let (genesis, signer) = signed_genesis();
    let root = certificate(&genesis, &signer);
    let mut future = root.header;
    future.height = 10;
    future.timestamp_ms = genesis.earliest_timestamp(10).unwrap();
    future.inputs_digest = B256::repeat_byte(1);
    let sampled = SignedHeader::sign(&genesis, future, &signer).unwrap();
    let mut light = Light::create(store.clone(), genesis.clone(), root.clone()).unwrap();
    light.append(&[], &sampled).unwrap();
    assert_eq!(light.head, root.header);
    assert_eq!(light.observed, 10);
    assert_eq!(message(light.header(10)), "BlockNotSynced");
    drop(light);
    let mut light = Light::open(store.clone(), &genesis).unwrap();
    assert_eq!(light.head, root.header);
    assert_eq!(light.observed, 10);
    assert_eq!(
        message(light.append(&[], &conflict(&genesis, &signer, &sampled))),
        "ChainConflict"
    );
    assert_eq!(message(Light::open(store, &genesis)), "ChainConflict");
}

#[test]
fn light_catalog_commit_sequence_is_independent_of_batched_chain_height() {
    let store = MemoryMedia::new();
    let (genesis, signer) = signed_genesis();
    let root = certificate(&genesis, &signer);
    let first = next(&genesis, &signer, &root, 1);
    let second = next(&genesis, &signer, &first, 2);
    let third = next(&genesis, &signer, &second, 3);
    let mut light = Light::create(store.clone(), genesis.clone(), root.clone()).unwrap();
    let syncs = store.syncs();
    light.append(&[], &third).unwrap();
    assert_eq!(light.head, root.header);
    light
        .append(&[first, second, third.clone()], &third)
        .unwrap();
    assert_eq!(light.head.height, 3);
    // One record and one sync per poll.
    assert_eq!(store.syncs(), syncs + 2);
    let reopened = Light::open(store, &genesis).unwrap();
    assert_eq!(reopened.head, third.header);
    assert_eq!(reopened.header(3).unwrap(), third);
}

#[test]
fn light_storage_failure_never_advances_the_acknowledged_head() {
    // A failed write, a failed sync that loses the write, one that keeps it.
    for fault in [0, 1, 2] {
        let store = MemoryMedia::new();
        let (genesis, signer) = signed_genesis();
        let root = certificate(&genesis, &signer);
        let mut light = Light::create(store.clone(), genesis.clone(), root.clone()).unwrap();
        let first = next(&genesis, &signer, &root, 1);
        match fault {
            0 => store.fail_writes(1),
            1 => store.fail_syncs(1, true),
            _ => store.fail_syncs(1, false),
        }
        assert!(light.append(std::slice::from_ref(&first), &first).is_err());
        assert_eq!(light.head, root.header);
        assert_eq!(message(light.header(0)), "CommitUncertain");
        assert_eq!(
            message(light.append(std::slice::from_ref(&first), &first)),
            "CommitUncertain"
        );
    }
}

#[test]
fn light_verifies_native_eq_bytes_only_for_the_authenticated_snapshot() {
    let (genesis, signer) = signed_genesis();
    let root = certificate(&genesis, &signer);
    let first = next(&genesis, &signer, &root, 1);
    let mut light = Light::create(MemoryMedia::new(), genesis.clone(), root).unwrap();
    light.append(std::slice::from_ref(&first), &first).unwrap();
    let engine = Engine::with_limits(genesis.genesis.pricing.clone(), genesis.genesis.limits);
    let request = EqRequest {
        snapshot: SnapshotRef {
            genesis_hash: genesis.hash(),
            height: 1,
            block_hash: first.header.hash(),
            state_root: first.header.state_root,
        },
        query: EqQuery {
            namespace: NamespaceId::from_ordinal(1).unwrap(),
            attribute: CellName::new("group").unwrap(),
            value: Value::U64(1),
        },
        limit: 16,
        continuation: None,
    };
    let proof = engine
        .head_snapshot()
        .prove_eq(
            &request,
            arkiv_node::simulator::wire::proof_limits(),
            Budget::unlimited(),
        )
        .unwrap();
    assert!(matches!(
        light.verify(&request, None, &proof.bytes).unwrap(),
        VerifiedEq::NamespaceAbsent
    ));
    for part in 0..3 {
        let mut altered = request.clone();
        match part {
            0 => altered.snapshot.genesis_hash = genesis.genesis.hash(),
            1 => altered.snapshot.block_hash = B256::ZERO,
            _ => altered.snapshot.state_root = B256::ZERO,
        }
        assert_eq!(
            message(light.verify(&altered, None, &proof.bytes)),
            "InvalidRequest"
        );
    }
    let mut bad = proof.bytes.clone();
    bad.push(0);
    assert!(light.verify(&request, None, &bad).is_err());
    let other = conflict(&genesis, &signer, &first);
    assert_eq!(message(light.append(&[], &other)), "ChainConflict");
    assert_eq!(
        message(light.verify(&request, None, &proof.bytes)),
        "ChainConflict"
    );
}

/// The used length of a segment: up to its last non-zero byte, padded as
/// records are.
fn used(bytes: &[u8]) -> usize {
    let end = bytes.iter().rposition(|b| *b != 0).map_or(0, |at| at + 1);
    end.div_ceil(8) * 8
}

/// A process killed while a body was being synced: the record may be
/// anywhere from absent to whole, and its index row was never written.
/// Cut at every byte of the record, the history opens with every earlier
/// block, the cut one absent unless its record is whole, and takes the
/// block again.
#[test]
fn a_body_cut_at_every_byte_reopens_with_the_blocks_before() {
    let (genesis, signer) = signed_genesis();
    let headers = chain(&genesis, &signer, 3);
    let media = MemoryMedia::new();
    let mut history = History::create(media.clone(), genesis.hash()).unwrap();
    for h in &headers[..3] {
        history
            .persist_block(h, &body(h, &[h.header.height as u8; 50]))
            .unwrap();
    }
    let segment = "00000001.seg";
    let start = used(&media.contents(segment).unwrap());
    let last = body(&headers[3], &[3; 90]);
    media.fail_syncs(1, false);
    assert_eq!(
        message(history.persist_block(&headers[3], &last)),
        "CommitUncertain"
    );
    history.abandon();
    let full = media.contents(segment).unwrap();
    let end = used(&full);
    // The record: a 24-byte header, height, reference and body, padded.
    let data_end = start + 24 + 8 + 36 + last.len();
    assert_eq!(end, data_end.div_ceil(8) * 8);
    for cut in start..=end {
        for zeroed in [false, true] {
            let copy = media.copy();
            let mut bytes = full.clone();
            if zeroed {
                bytes[cut..].fill(0);
            } else {
                bytes.truncate(cut);
            }
            copy.replace(segment, bytes);
            let mut history = History::open(copy.clone(), genesis.hash()).unwrap();
            for h in &headers[..3] {
                assert_eq!(
                    history
                        .indexed(h.header.height)
                        .unwrap()
                        .unwrap()
                        .certificate,
                    *h,
                    "cut at {cut}"
                );
            }
            // Zeros over the padding only leave the record whole.
            let whole = cut >= if zeroed { data_end } else { end };
            assert_eq!(history.indexed(3).unwrap().is_some(), whole, "cut at {cut}");
            let reference = history.persist_block(&headers[3], &last).unwrap();
            assert_eq!(history.read_body(3, &reference).unwrap(), last);
        }
    }
}

/// Every poll a light client acknowledged survives a power cut.
#[test]
fn a_light_catalog_survives_a_power_cut_after_every_poll() {
    let (genesis, signer) = signed_genesis();
    let headers = chain(&genesis, &signer, 6);
    let store = MemoryMedia::new();
    let mut light = Light::create(store.clone(), genesis.clone(), headers[0].clone()).unwrap();
    for (index, h) in headers.iter().enumerate().skip(1) {
        light.append(std::slice::from_ref(h), h).unwrap();
        if index % 2 == 0 {
            // A power cut keeps what was synced: every acknowledged poll.
            drop(light);
            store.power_cut();
            light = Light::open(store.clone(), &genesis).unwrap();
            assert_eq!(light.head, h.header);
        }
    }
    store.power_cut();
    let light = Light::open(store, &genesis).unwrap();
    assert_eq!(light.head, headers[6].header);
    for h in &headers {
        assert_eq!(light.header(h.header.height).unwrap(), *h);
    }
}
