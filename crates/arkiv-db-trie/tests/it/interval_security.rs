use crate::support::walk_closed;
use alloy_primitives::keccak256;
use arkiv_db_trie::{IntervalLimits, KeyRange, MemoryOnly, MerkleMap, Probe};

#[test]
fn self_consistent_malformed_intersecting_nodes_are_rejected() {
    use crate::support::reference::{compact, list, string};
    // Each root is hashed *after* construction: hash mismatch is not what
    // rejects these witnesses.
    let bucket = |shared: &[u8], value: &[u8]| {
        list(&[
            string(&compact(shared, true)),
            list(&[string(&compact(&[], true)), string(value)]),
        ])
    };
    // An extension over an inline bucket rather than the mandatory branch.
    let extension_bucket = list(&[string(&compact(&[1], false)), bucket(&[1], &[1])]);
    // An extension reaching the key bound.
    let extension_end = list(&[string(&compact(&[0, 1], false)), bucket(&[], &[1])]);
    let short_bucket = bucket(&[], &[1]);
    let long_bucket = bucket(&[0, 0], &[1]);
    let odd_bucket = bucket(&[1], &[1]);
    // Two entries of 2,000-byte keys and 64-byte values: 2 · 2,066 > W.
    let rest = |first: u8| {
        let mut rest = vec![first];
        rest.extend(std::iter::repeat_n(0, 3999));
        compact(&rest, true)
    };
    let heavy = list(&[
        string(&compact(&[], true)),
        list(&[
            string(&rest(1)),
            string(&[1; 64]),
            string(&rest(2)),
            string(&[2; 64]),
        ]),
    ]);
    // (node, lower, upper, key bound, entries: `None` for a rejection)
    type Entries = Option<Vec<(Vec<u8>, Vec<u8>)>>;
    type Case<'a> = (&'a Vec<u8>, &'a [u8], &'a [u8], usize, Entries);
    let cases: [Case<'_>; 9] = [
        (&extension_bucket, &[0], &[255], 1, None),
        (&extension_end, &[0], &[255], 1, None),
        (&odd_bucket, &[0], &[255], 1, None),
        // A bucket for the empty key is well formed (the key sorts below `00`).
        (&short_bucket, &[0], &[255], 1, Some(vec![])),
        (&short_bucket, &[], &[255], 1, Some(vec![(vec![], vec![1])])),
        // `long_bucket` holds the one-byte key `00`: over a zero-byte bound
        // wherever it lies, and in range for a one-byte bound.
        (&long_bucket, &[0], &[255], 0, None),
        (
            &long_bucket,
            &[0],
            &[255],
            1,
            Some(vec![(vec![0], vec![1])]),
        ),
        // `00` is a proper prefix of `00 00`, so it sorts below it.
        (&long_bucket, &[0, 0], &[255, 255], 1, Some(vec![])),
        // Keys of 2,000 bytes: 2 · (2,000 + 66) > W.
        (&heavy, &[0], &[255], 2000, None),
    ];
    for (node, lower, upper, max_key_len, expected) in cases {
        let result = arkiv_db_trie::walk_interval(
            keccak256(node),
            &KeyRange::closed(lower, upper),
            std::slice::from_ref(node),
            IntervalLimits {
                max_entries: 10,
                max_key_len,
            },
        );
        assert_eq!(
            result.ok(),
            expected,
            "{node:02x?} over {lower:02x?}..={upper:02x?}, key bound {max_key_len}"
        );
    }
    // A nonempty interval under a non-empty root needs the root node.
    assert!(walk_closed(keccak256([]), &[], &[], &[] as &[Vec<u8>], 1).is_err());
    assert!(walk_closed(keccak256([]), &[0], &[0, 1], &[] as &[Vec<u8>], 1).is_err());
}

#[test]
fn random_untrusted_bytes_and_root_rebinding_never_panic() {
    let mut map = MerkleMap::<[u8; 2], Vec<u8>>::new();
    for n in 0u16..400 {
        map = map
            .insert(
                &n.to_be_bytes(),
                vec![n as u8; [40, 70][usize::from(n % 2)]],
                &MemoryOnly,
                &mut Probe::new(),
            )
            .unwrap()
            .0;
    }
    let lower = 17u16.to_be_bytes();
    let upper = 261u16.to_be_bytes();
    let proof = map
        .interval_proof(&KeyRange::closed(&lower, &upper), &MemoryOnly)
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    for index in 0..proof.len() {
        for at in (0..proof[index].len()).step_by(7) {
            let mut mutated = proof.clone();
            mutated[index][at] ^= 255;
            assert!(walk_closed(map.root_hash(), &lower, &upper, &mutated, 400).is_err());
            // Rebind the trusted root as well, exercising canonical decoding even
            // when a malformed root is self-consistent rather than a hash mismatch.
            let _ = walk_closed(keccak256(&mutated[0]), &lower, &upper, &mutated, 400);
        }
    }
    let mut seed = 7u64;
    for len in 0..512 {
        let bytes = (0..len)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                seed as u8
            })
            .collect::<Vec<_>>();
        let _ = walk_closed(keccak256(&bytes), &lower, &upper, &[bytes], 400);
    }
}
