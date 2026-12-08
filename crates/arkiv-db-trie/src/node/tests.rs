//! Encodings by hand, strict decoding and its refusals.

use alloy_primitives::{B256, keccak256};
use alloy_rlp::Encodable;
use alloy_trie::{
    Nibbles,
    nodes::{ExtensionNode, RlpNode, TrieNode},
};

use super::{
    BUCKET_WEIGHT, Entry, Held, INLINE_VALUE_MAX, Link, Node, NodeBox, NodeKind, RawChild,
    RawEntry, RawNode, RawValue, StoredRef, decode_raw, decode_value_object, encode_branch,
    encode_bucket, encode_entry, encode_extension, encode_stored, encode_value_object,
};
use crate::{CodecError, Locator, TrieError, TrieValue};

/// A stored link to `id` at locator `locator`.
fn stored<V>(id: B256, locator: Locator) -> Link<V> {
    Link::Stored(StoredRef::new(id, locator))
}

/// The locators a node's stored form takes: one per hash reference, in
/// stored-form order (no value of these tests names a nested root).
fn hash_references(node: &Node<Vec<u8>>) -> usize {
    match node {
        Node::Bucket { entries, .. } => entries
            .iter()
            .filter(|entry| !matches!(entry.value, Held::Inline { .. }))
            .count(),
        Node::Extension { child, .. } => usize::from(matches!(child, Link::Stored(_))),
        Node::Branch { children, .. } => children
            .iter()
            .filter(|child| matches!(child, Link::Stored(_)))
            .count(),
    }
}

/// The stored form of `node` with locators `first, first + 1, ...`.
fn stored_form(node: &Node<Vec<u8>>, first: Locator) -> (B256, Vec<u8>, Vec<Locator>) {
    let canonical = encode(node);
    let locators: Vec<Locator> = (first..).take(hash_references(node)).collect();
    let mut bytes = Vec::new();
    encode_stored(&canonical, &locators, &mut bytes);
    (keccak256(&canonical), bytes, locators)
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        // SplitMix64.
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound as u64) as usize
    }

    fn bytes(&mut self, len: usize) -> Vec<u8> {
        (0..len).map(|_| self.next() as u8).collect()
    }

    fn nibbles(&mut self, len: usize) -> Vec<u8> {
        (0..len).map(|_| (self.next() & 0x0f) as u8).collect()
    }

    /// Between `min` and `min + spread - 1` random nibbles.
    fn some_nibbles(&mut self, min: usize, spread: usize) -> Vec<u8> {
        let len = min + self.below(spread);
        self.nibbles(len)
    }

    /// Between `min` and `min + spread - 1` random bytes.
    fn some_bytes(&mut self, min: usize, spread: usize) -> Vec<u8> {
        let len = min + self.below(spread);
        self.bytes(len)
    }
}

fn encode(node: &Node<Vec<u8>>) -> Vec<u8> {
    let mut out = Vec::new();
    node.encode(&mut out);
    out
}

fn held(value: &[u8]) -> Held<Vec<u8>> {
    Held::new(value.to_vec()).unwrap()
}

fn bucket(shared: &[u8], entries: &[(&[u8], &[u8])]) -> Node<Vec<u8>> {
    Node::Bucket {
        shared: shared.into(),
        entries: entries
            .iter()
            .map(|(rest, value)| Entry {
                rest: (*rest).into(),
                value: held(value),
            })
            .collect(),
    }
}

/// An RLP list of already encoded items.
fn list(items: &[&[u8]]) -> Vec<u8> {
    let payload = items.concat();
    let mut out = Vec::new();
    alloy_rlp::Header {
        list: true,
        payload_length: payload.len(),
    }
    .encode(&mut out);
    out.extend_from_slice(&payload);
    out
}

fn string(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    bytes.encode(&mut out);
    out
}

#[test]
fn bucket_branch_and_value_object_encodings_by_hand() {
    // One entry: the shared path is the whole key, the entry's rest empty.
    // [hp(abcd, 2) = 83 20ab cd, [hp((), 2) = 20, 01]]
    let one = encode(&bucket(&[0xa, 0xb, 0xc, 0xd], &[(&[], &[0x01])]));
    assert_eq!(one, [0xc7, 0x83, 0x20, 0xab, 0xcd, 0xc2, 0x20, 0x01]);

    // Two entries share one nibble: [hp(1, 2) = 31, [hp(2, 2) = 32, 05,
    // hp(3, 2) = 33, 06]].
    let two = encode(&bucket(&[0x1], &[(&[0x2], &[0x05]), (&[0x3], &[0x06])]));
    assert_eq!(two, [0xc6, 0x31, 0xc4, 0x32, 0x05, 0x33, 0x06]);

    // A 65-byte value is an object of its own, `b8 41 ‖ value`, and the
    // entry holds its hash under the hash flag: hp((), 0) = 00.
    let value = [0x07; 65];
    let mut object = vec![0xb8, 0x41];
    object.extend_from_slice(&value);
    let mut encoded = Vec::new();
    encode_value_object(&value, &mut encoded);
    assert_eq!(encoded, object);
    let id = keccak256(&object);
    let hashed = encode(&bucket(&[0x1, 0x2], &[(&[], &value)]));
    let mut expected = vec![0xe6, 0x82, 0x20, 0x12, 0xe2, 0x00, 0xa0];
    expected.extend_from_slice(id.as_slice());
    assert_eq!(hashed, expected);
    assert_eq!(decode_value_object(&object), Ok(&value[..]));

    // A branch carries its weight as the 17th item: 5000 = 82 13 88.
    let children: [Link<Vec<u8>>; 16] = std::array::from_fn(|slot| match slot {
        0 => stored(B256::repeat_byte(1), 1),
        1 => stored(B256::repeat_byte(2), 2),
        _ => Link::Empty,
    });
    let branch = encode(&Node::Branch {
        children: Box::new(children),
        weight: 5000,
    });
    let mut expected = vec![0xf8, 0x53, 0xa0];
    expected.extend_from_slice(&[1; 32]);
    expected.push(0xa0);
    expected.extend_from_slice(&[2; 32]);
    expected.extend_from_slice(&[0x80; 14]);
    expected.extend_from_slice(&[0x82, 0x13, 0x88]);
    assert_eq!(branch, expected);
    assert_eq!(
        decode_raw(&branch),
        Ok(RawNode::Branch {
            children: Box::new(std::array::from_fn(|slot| match slot {
                0 => RawChild::Hash(B256::repeat_byte(1)),
                1 => RawChild::Hash(B256::repeat_byte(2)),
                _ => RawChild::Empty,
            })),
            weight: 5000,
        })
    );
    assert_eq!(
        decode_raw(&two),
        Ok(RawNode::Bucket {
            shared: vec![1],
            entries: vec![
                RawEntry {
                    rest: vec![2],
                    value: RawValue::Inline(&[5]),
                },
                RawEntry {
                    rest: vec![3],
                    value: RawValue::Inline(&[6]),
                },
            ],
        })
    );
}

#[test]
fn extensions_still_encode_as_alloy_does() {
    let mut rng = Rng(11);
    for _ in 0..300 {
        let path = rng.some_nibbles(1, 63);
        let child = if rng.next().is_multiple_of(2) {
            stored(B256::from_slice(&rng.bytes(32)), 1)
        } else {
            Link::Mem(NodeBox::new(bucket(
                &rng.some_nibbles(0, 4),
                &[(&[], &[1])],
            )))
        };
        let reference = child.reference().unwrap();
        let ours = encode(&Node::Extension {
            path: path.clone().into_boxed_slice(),
            child,
        });
        let alloy = alloy_rlp::encode(ExtensionNode::new(Nibbles::from_nibbles(&path), reference));
        assert_eq!(ours, alloy);
    }
}

#[test]
fn values_go_inline_up_to_64_bytes_and_by_hash_above() {
    for len in [1, 2, 63, 64] {
        assert!(matches!(held(&vec![9; len]), Held::Inline { .. }), "{len}");
        assert_eq!(held(&vec![9; len]).stored_len(), len);
    }
    for len in [65, 66, 1000] {
        assert!(matches!(held(&vec![9; len]), Held::Object(_)), "{len}");
        assert_eq!(held(&vec![9; len]).stored_len(), 32);
    }
    assert!(matches!(
        Held::new(Vec::<u8>::new()),
        Err(TrieError::EmptyValue)
    ));
    assert_eq!(INLINE_VALUE_MAX, 64);
    assert_eq!(BUCKET_WEIGHT, 4096);
}

/// A random canonical node: a bucket with sorted, prefix-free rests below a
/// maximal shared path, or a branch over random children and a weight.
fn random_node(rng: &mut Rng) -> Node<Vec<u8>> {
    if rng.below(2) == 0 {
        let children: [Link<Vec<u8>>; 16] = std::array::from_fn(|index| {
            if index < 2 || rng.next().is_multiple_of(2) {
                stored(B256::from_slice(&rng.bytes(32)), 1)
            } else if rng.next().is_multiple_of(2) {
                Link::Mem(NodeBox::new(bucket(
                    &rng.some_nibbles(0, 5),
                    &[(&[], &[3])],
                )))
            } else {
                Link::Empty
            }
        });
        return Node::Branch {
            children: Box::new(children),
            weight: BUCKET_WEIGHT + 1 + rng.next() % (1 << (rng.below(40))),
        };
    }
    let shared = rng.some_nibbles(0, 12);
    let count = 1 + rng.below(8);
    if count == 1 {
        let value = rng.some_bytes(1, 100);
        return bucket(&shared, &[(&[], &value)]);
    }
    // Distinct first nibbles keep the shared path maximal and the rests
    // prefix-free.
    let mut firsts: Vec<u8> = (0..16).collect();
    for index in (1..16).rev() {
        firsts.swap(index, rng.below(index + 1));
    }
    let mut firsts = firsts[..count].to_vec();
    firsts.sort_unstable();
    let entries: Vec<(Vec<u8>, Vec<u8>)> = firsts
        .iter()
        .map(|first| {
            let mut rest = vec![*first];
            rest.extend(rng.some_nibbles(0, 6));
            (rest, rng.some_bytes(1, 90))
        })
        .collect();
    let refs: Vec<(&[u8], &[u8])> = entries
        .iter()
        .map(|(rest, value)| (rest.as_slice(), value.as_slice()))
        .collect();
    bucket(&shared, &refs)
}

#[test]
fn decoding_round_trips_canonical_nodes() {
    let mut rng = Rng(5);
    for _ in 0..400 {
        let node = random_node(&mut rng);
        let bytes = encode(&node);
        let raw = decode_raw(&bytes).unwrap();
        assert_eq!(reencode(&raw), bytes);
        let (id, stored_bytes, locators) = stored_form(&node, 100);
        let at = StoredRef::new(id, 7);
        let decoded = NodeBox::<Vec<u8>>::decode_stored(&at, &stored_bytes).unwrap();
        assert!(decoded.from_store());
        assert_eq!(decoded.locator(), Some(7));
        let mut again = Vec::new();
        decoded.encode(&mut again);
        assert_eq!(again, bytes);
        // Every hash reference got its locator, in stored-form order.
        let mut named = Vec::new();
        match &decoded.node {
            Node::Branch { children, .. } => {
                assert_eq!(decoded.kind(), NodeKind::Branch);
                for child in children.iter() {
                    match child {
                        Link::Mem(child) => {
                            assert!(child.from_store());
                            assert_eq!(child.locator(), None, "inline children have none");
                            assert_eq!(child.kind(), NodeKind::Bucket);
                        }
                        Link::Stored(at) => named.push(at.locator),
                        Link::Empty => {}
                    }
                }
            }
            Node::Extension { child, .. } => {
                if let Link::Stored(at) = child {
                    named.push(at.locator);
                }
            }
            Node::Bucket { entries, .. } => {
                for entry in entries.iter() {
                    if let Held::Stored(at) = &entry.value {
                        named.push(at.locator);
                    }
                }
            }
        }
        assert_eq!(named, locators);
    }
}

#[test]
fn decode_stored_verifies_the_hash() {
    let node = encode(&bucket(&[1; 40], &[(&[], &[9; 20])]));
    let id = keccak256(&node);
    let at = StoredRef::new(id, 1);
    assert!(NodeBox::<Vec<u8>>::decode_stored(&at, &node).is_ok());
    let mut flipped = node;
    flipped[10] ^= 1;
    assert_eq!(
        NodeBox::<Vec<u8>>::decode_stored(&at, &flipped).unwrap_err(),
        TrieError::HashMismatch { id }
    );
}

/// A locator that names another object (here, the right bytes under the
/// wrong id) fails on the hash, never decodes as that object.
#[test]
fn a_locator_naming_another_object_fails_on_the_hash() {
    let first = encode(&bucket(&[1; 40], &[(&[], &[9; 20])]));
    let second = encode(&bucket(&[2; 40], &[(&[], &[8; 20])]));
    let at = StoredRef::new(keccak256(&first), 1);
    assert_eq!(
        NodeBox::<Vec<u8>>::decode_stored(&at, &second).unwrap_err(),
        TrieError::HashMismatch { id: at.id }
    );
}

/// One refusal per malformed locator table: too few, too many, trailing
/// bytes, and locator zero; for a node and for a value object.
#[test]
fn stored_forms_refuse_malformed_locator_tables() {
    let children: [Link<Vec<u8>>; 16] = std::array::from_fn(|slot| match slot {
        0 => stored(B256::repeat_byte(1), 1),
        9 => stored(B256::repeat_byte(2), 2),
        _ => Link::Empty,
    });
    let branch = Node::Branch {
        children: Box::new(children),
        weight: 9999,
    };
    let canonical = encode(&branch);
    let id = keccak256(&canonical);
    let at = StoredRef::new(id, 3);
    let with = |locators: &[Locator], extra: &[u8]| {
        let mut bytes = Vec::new();
        encode_stored(&canonical, locators, &mut bytes);
        bytes.extend_from_slice(extra);
        NodeBox::<Vec<u8>>::decode_stored(&at, &bytes).map(|_| ())
    };
    let malformed = |reason| Err(TrieError::Malformed { id, reason });
    assert_eq!(with(&[5, 6], &[]), Ok(()));
    assert_eq!(with(&[5], &[]), malformed("fewer locators than references"));
    assert_eq!(with(&[], &[]), malformed("fewer locators than references"));
    assert_eq!(
        with(&[5, 6, 7], &[]),
        malformed("more locators than references")
    );
    assert_eq!(
        with(&[5, 6], &[1, 2, 3]),
        malformed("locator table is not a whole number of locators")
    );
    assert_eq!(
        with(&[5, 0], &[]),
        malformed("locator table holds locator zero")
    );
    // The decoded links name the locators in slot order.
    let mut bytes = Vec::new();
    encode_stored(&canonical, &[5, 6], &mut bytes);
    let decoded = NodeBox::<Vec<u8>>::decode_stored(&at, &bytes).unwrap();
    let Node::Branch { children, .. } = &decoded.node else {
        panic!("a branch");
    };
    assert!(matches!(&children[0], Link::Stored(at) if at.locator == 5));
    assert!(matches!(&children[9], Link::Stored(at) if at.locator == 6));

    // A value object of a plain value takes no locator.
    let mut object = Vec::new();
    encode_value_object(&[5; 65], &mut object);
    let value_at = StoredRef::new(keccak256(&object), 4);
    let value_id = value_at.id;
    assert_eq!(
        super::decode_stored_value::<Vec<u8>>(&value_at, &object),
        Ok(vec![5; 65])
    );
    let mut extra = object.clone();
    extra.extend_from_slice(&9u64.to_be_bytes());
    assert_eq!(
        super::decode_stored_value::<Vec<u8>>(&value_at, &extra),
        Err(TrieError::Malformed {
            id: value_id,
            reason: "more locators than references"
        })
    );
    let mut torn = object;
    torn.push(1);
    assert_eq!(
        super::decode_stored_value::<Vec<u8>>(&value_at, &torn),
        Err(TrieError::Malformed {
            id: value_id,
            reason: "locator table is not a whole number of locators"
        })
    );
}

/// A value type that names one nested root when its first byte is odd:
/// the type, never the bytes alone, says how many locators follow.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Nesting {
    bytes: Vec<u8>,
    located: Option<Locator>,
}

impl TrieValue for Nesting {
    fn encode(&self) -> Vec<u8> {
        self.bytes.clone()
    }

    fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        if bytes.is_empty() {
            return Err(CodecError::new("empty"));
        }
        Ok(Self {
            bytes: bytes.to_vec(),
            located: None,
        })
    }

    fn nested_count(&self) -> usize {
        usize::from(self.bytes[0] % 2 == 1)
    }

    fn locate(&mut self, locators: &[Locator]) -> Result<(), CodecError> {
        match (self.nested_count(), locators) {
            (0, []) => Ok(()),
            (1, [locator]) => {
                self.located = Some(*locator);
                Ok(())
            }
            _ => Err(CodecError::new("wrong locator count")),
        }
    }
}

/// Nested roots follow the values held by hash: inline values' roots in
/// entry order, and a value object carries its own value's roots.
#[test]
fn nested_roots_take_locators_after_hashed_values() {
    let object_value = {
        let mut bytes = vec![3];
        bytes.extend_from_slice(&[0; 70]);
        bytes
    };
    let mut object = Vec::new();
    encode_value_object(&object_value, &mut object);
    let object_id = keccak256(&object);
    let node: Node<Nesting> = Node::Bucket {
        shared: Box::new([]),
        entries: vec![
            Entry {
                rest: vec![1, 0].into(),
                value: Held::Inline {
                    value: Nesting::decode(&[1, 7]).unwrap(),
                    len: 2,
                },
            },
            Entry {
                rest: vec![2, 0].into(),
                value: Held::Stored(StoredRef::new(object_id, 11)),
            },
            Entry {
                rest: vec![3, 0].into(),
                value: Held::Inline {
                    value: Nesting::decode(&[2, 7]).unwrap(),
                    len: 2,
                },
            },
            Entry {
                rest: vec![4, 0].into(),
                value: Held::Inline {
                    value: Nesting::decode(&[5, 7]).unwrap(),
                    len: 2,
                },
            },
        ]
        .into_boxed_slice(),
    };
    let mut canonical = Vec::new();
    node.encode(&mut canonical);
    let id = keccak256(&canonical);
    let mut bytes = Vec::new();
    // The value object's locator, then the two odd inline values' roots.
    encode_stored(&canonical, &[11, 21, 22], &mut bytes);
    let decoded = NodeBox::<Nesting>::decode_stored(&StoredRef::new(id, 1), &bytes).unwrap();
    let Node::Bucket { entries, .. } = &decoded.node else {
        panic!("a bucket");
    };
    let located: Vec<_> = entries
        .iter()
        .map(|entry| match &entry.value {
            Held::Inline { value, .. } => value.located,
            Held::Stored(at) => Some(at.locator + 1000),
            Held::Object(_) => None,
        })
        .collect();
    assert_eq!(located, vec![Some(21), Some(1011), None, Some(22)]);
    // One locator short of the two nested roots.
    let mut short = Vec::new();
    encode_stored(&canonical, &[11, 21], &mut short);
    assert_eq!(
        NodeBox::<Nesting>::decode_stored(&StoredRef::new(id, 1), &short).unwrap_err(),
        TrieError::Malformed {
            id,
            reason: "fewer locators than references"
        }
    );
    // The value object names one root of its own.
    let mut stored_object = Vec::new();
    encode_stored(&object, &[31], &mut stored_object);
    let value =
        super::decode_stored_value::<Nesting>(&StoredRef::new(object_id, 11), &stored_object)
            .unwrap();
    assert_eq!(value.located, Some(31));
    assert!(matches!(
        super::decode_stored_value::<Nesting>(&StoredRef::new(object_id, 11), &object),
        Err(TrieError::Malformed { .. })
    ));
}

fn raw_bucket(shared: &[u8], entries: &[(Vec<u8>, Vec<u8>)]) -> Vec<u8> {
    let mut items = Vec::new();
    for (path, value) in entries {
        items.extend(string(path));
        items.extend(string(value));
    }
    let mut path = Vec::new();
    crate::nibbles::encode_path(shared, true, &mut path);
    list(&[&string(&path), &list(&[&items])[..]])
}

/// The hex-prefix bytes of an entry's rest: `inline` selects flag 2, else 0.
fn hp(rest: &[u8], inline: bool) -> Vec<u8> {
    let mut out = Vec::new();
    crate::nibbles::encode_path(rest, inline, &mut out);
    out
}

fn branch_with(weight: &[u8]) -> Vec<u8> {
    let hash = [0xa0].into_iter().chain([0x11; 32]).collect::<Vec<u8>>();
    let mut items: Vec<&[u8]> = vec![&hash, &hash];
    items.extend(std::iter::repeat_n(&[0x80][..], 14));
    items.push(weight);
    list(&items)
}

#[test]
fn decoder_refuses_every_noncanonical_form() {
    let small = |rest: &[u8], value: &[u8]| (hp(rest, true), value.to_vec());
    // A bucket whose two entries weigh more than `W` wherever it sits: two
    // values of 64 bytes under rests of 2,000 bytes each weigh at least
    // 2 · (2000 + 64 + 2) = 4132.
    let long = |first: u8| {
        let mut rest = vec![first];
        rest.extend(std::iter::repeat_n(0, 3999));
        small(&rest, &[1; 64])
    };
    let mut two_bucket_shared = Vec::new();
    crate::nibbles::encode_path(&[1], true, &mut two_bucket_shared);
    let entries_not_list = list(&[&string(&two_bucket_shared), &string(&[0x20, 0x01])[..]]);
    let cases: Vec<(&str, Vec<u8>, &str)> = vec![
        (
            "bucket over the weight with more than one entry",
            raw_bucket(&[], &[long(1), long(2)]),
            "bucket of several entries over the weight bound",
        ),
        (
            "entries out of order",
            raw_bucket(&[], &[small(&[2], &[1]), small(&[1], &[1])]),
            "bucket entries out of order",
        ),
        (
            "an entry repeated",
            raw_bucket(&[], &[small(&[1], &[1]), small(&[1], &[2])]),
            "bucket repeats a key",
        ),
        (
            "a key that is a prefix of another",
            raw_bucket(&[], &[small(&[1], &[1]), small(&[1, 2], &[1])]),
            "bucket keys are not prefix-free",
        ),
        (
            "a shared path that is not the longest",
            raw_bucket(&[], &[small(&[1, 2], &[1]), small(&[1, 3], &[1])]),
            "bucket shared path is not the longest",
        ),
        (
            "one entry with a rest of its own",
            raw_bucket(&[1], &[small(&[2], &[1])]),
            "bucket shared path is not the longest",
        ),
        (
            "an inline value over 64 bytes",
            raw_bucket(&[], &[small(&[], &[1; 65])]),
            "inline value over 64 bytes",
        ),
        (
            "an empty value",
            raw_bucket(&[], &[small(&[], &[])]),
            "empty value",
        ),
        (
            "a value reference that is not a hash",
            raw_bucket(&[], &[(hp(&[], false), vec![0x33; 31])]),
            "value reference is not a 32-byte hash",
        ),
        (
            "an entry without its value",
            {
                let mut path = Vec::new();
                crate::nibbles::encode_path(&[], true, &mut path);
                list(&[&string(&path), &list(&[&string(&hp(&[], true))])[..]])
            },
            "bucket entry without a value",
        ),
        (
            "a bucket without entries",
            raw_bucket(&[1], &[]),
            "bucket without entries",
        ),
        (
            "bucket entries that are not a list",
            entries_not_list,
            "expected an RLP list",
        ),
        (
            "a branch at the weight bound",
            branch_with(&[0x82, 0x10, 0x00]),
            "branch weight at or under the bucket bound",
        ),
        (
            "a branch with a leading zero in its weight",
            branch_with(&[0x83, 0x00, 0x13, 0x88]),
            "branch weight is not a canonical integer",
        ),
        (
            "a branch with an empty weight",
            branch_with(&[0x80]),
            "branch weight is not a canonical integer",
        ),
        (
            "a branch weight of nine bytes",
            branch_with(&[0x89, 1, 0, 0, 0, 0, 0, 0, 0, 0]),
            "branch weight is not a canonical integer",
        ),
        (
            "a branch with one child",
            {
                let mut hash = vec![0xa0];
                hash.extend_from_slice(&[0x11; 32]);
                let items: Vec<&[u8]> = std::iter::once(&hash[..])
                    .chain(std::iter::repeat_n(&[0x80][..], 15))
                    .chain(std::iter::once(&[0x82, 0x13, 0x88][..]))
                    .collect();
                list(&items)
            },
            "branch node with fewer than two children",
        ),
        (
            "an empty extension",
            vec![0xc2, 0x00, 0x80],
            "empty extension path",
        ),
        (
            "an extension without a child",
            vec![0xc2, 0x11, 0x80],
            "extension without a child",
        ),
        (
            "an inline child of 32 bytes",
            {
                let child = encode(&bucket(&[1; 30], &[(&[], &[3; 20])]));
                assert!(child.len() >= 32);
                list(&[&[0x11], &child[..]])
            },
            "inline child of 32 bytes or more",
        ),
        (
            "trailing bytes",
            {
                let mut bytes = encode(&bucket(&[1, 2], &[(&[], &[5])]));
                bytes.push(0);
                bytes
            },
            "bytes after the node",
        ),
        (
            "a nonzero padding nibble",
            {
                let mut bytes = encode(&bucket(&[1, 2], &[(&[], &[5])]));
                bytes[2] = 0x21;
                bytes
            },
            "nonzero padding nibble in an even node path",
        ),
        ("a string", vec![0x80], "node is not an RLP list"),
        ("no bytes", vec![], "invalid RLP header"),
        (
            "an empty list",
            vec![0xc0],
            "node is neither a 2-item nor a 17-item list",
        ),
    ];
    for (name, bytes, reason) in cases {
        assert_eq!(decode_raw(&bytes).err(), Some(reason), "{name}");
    }
}

#[test]
fn value_objects_are_strict_rlp_strings_over_64_bytes() {
    let mut object = Vec::new();
    encode_value_object(&[5; 65], &mut object);
    assert!(decode_value_object(&object).is_ok());
    let mut short = Vec::new();
    encode_value_object(&[5; 64], &mut short);
    assert_eq!(
        decode_value_object(&short),
        Err("value object of 64 bytes or less")
    );
    let mut trailing = object.clone();
    trailing.push(0);
    assert_eq!(
        decode_value_object(&trailing),
        Err("bytes after the value object")
    );
    assert_eq!(
        decode_value_object(&list(&[&[0x01]])),
        Err("value object is an RLP list")
    );
    // A non-canonical length (long form for 65 bytes takes one length byte).
    let mut wide = vec![0xb9, 0x00, 0x41];
    wide.extend_from_slice(&[5; 65]);
    assert_eq!(decode_value_object(&wide), Err("invalid RLP header"));
    let id = keccak256(&object);
    let at = StoredRef::new(id, 1);
    assert_eq!(
        super::decode_stored_value::<Vec<u8>>(&at, &object),
        Ok(vec![5; 65])
    );
    assert_eq!(
        super::decode_stored_value::<Vec<u8>>(&at, &short),
        Err(TrieError::HashMismatch { id })
    );
    let short_at = StoredRef::new(keccak256(&short), 1);
    assert!(matches!(
        super::decode_stored_value::<Vec<u8>>(&short_at, &short),
        Err(TrieError::Malformed { .. })
    ));
}

#[test]
fn decoder_never_panics_and_accepts_only_canonical_bytes() {
    let mut rng = Rng(99);
    let seeds: Vec<Vec<u8>> = (0..60).map(|_| encode(&random_node(&mut rng))).collect();
    let mut accepted = 0;
    for round in 0..20_000 {
        let mut bytes = seeds[rng.below(seeds.len())].clone();
        match round % 4 {
            0 => {
                let at = rng.below(bytes.len());
                bytes[at] ^= 1 << rng.below(8);
            }
            1 => bytes.truncate(rng.below(bytes.len())),
            2 => {
                let at = rng.below(bytes.len());
                bytes[at] = rng.next() as u8;
                bytes.push(rng.next() as u8);
            }
            _ => bytes = rng.some_bytes(0, 80),
        }
        if let Ok(raw) = decode_raw(&bytes) {
            // Whatever decodes must re-encode to the same bytes.
            assert_eq!(reencode(&raw), bytes, "accepted a noncanonical encoding");
            accepted += 1;
        }
    }
    assert!(accepted > 0);
}

#[test]
fn alloy_node_decoder_panics_on_paths_beyond_32_bytes() {
    // Evidence for decoding nodes here: alloy's `TrieNode::decode` unpacks
    // paths into `Nibbles`, which asserts at most 32 path bytes, so an
    // adversarial (or merely long-keyed) node aborts the decoder instead
    // of returning an error. Our decoder returns the node.
    let node = encode(&Node::Extension {
        path: vec![0x5; 70].into_boxed_slice(),
        child: stored(B256::repeat_byte(3), 1),
    });
    let outcome = std::panic::catch_unwind(|| {
        <TrieNode as alloy_rlp::Decodable>::decode(&mut node.as_slice())
    });
    assert!(outcome.is_err(), "alloy decoded a 35-byte path");
    assert!(matches!(decode_raw(&node), Ok(RawNode::Extension { .. })));
}

/// Re-encodes a raw node, copying child references verbatim.
fn reencode(raw: &RawNode<'_>) -> Vec<u8> {
    fn child(child: &RawChild<'_>) -> Vec<u8> {
        match child {
            RawChild::Empty => vec![0x80],
            RawChild::Hash(hash) => RlpNode::word_rlp(hash).to_vec(),
            RawChild::Inline(bytes) => bytes.to_vec(),
        }
    }
    let mut out = Vec::new();
    match raw {
        RawNode::Bucket { shared, entries } => {
            let mut payload = Vec::new();
            for entry in entries {
                encode_entry(&entry.rest, entry.value, &mut payload);
            }
            encode_bucket(shared, &payload, &mut out);
        }
        RawNode::Extension { path, child: next } => encode_extension(path, &child(next), &mut out),
        RawNode::Branch { children, weight } => {
            let references: [Option<RlpNode>; 16] =
                std::array::from_fn(|slot| match children[slot] {
                    RawChild::Empty => None,
                    other => Some(RlpNode::from_raw(&child(&other)).unwrap()),
                });
            encode_branch(&references, *weight, &mut out);
        }
    }
    out
}
