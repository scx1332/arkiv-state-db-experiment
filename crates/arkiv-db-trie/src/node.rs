//! Trie nodes of state layout 3, their encoding, and strict decoding.
//!
//! The node at a position of a map is decided by the entries whose keys
//! share the position's nibble path, and by nothing else:
//!
//! - no entries: an empty slot;
//! - one entry, or entries whose [weight](entry_weight) is at most
//!   [`BUCKET_WEIGHT`]: a **bucket**;
//! - otherwise: a **branch** at the first nibble where the keys differ, with
//!   an **extension** above it when they share more nibbles.
//!
//! Encodings (RLP; `hp` is the hex-prefix path encoding of
//! [`nibbles`](crate::nibbles), flag `2`/`3` or `0`/`1`):
//!
//! - bucket: `[hp(shared, 2), [hp(rest_1, f_1), v_1, …, hp(rest_n, f_n), v_n]]`,
//!   entries in ascending key order, `shared` the longest common prefix of
//!   the keys below the position (the whole remaining key for one entry),
//!   `rest_i` what is left of key `i`. A value whose encoding has at most
//!   [`INLINE_VALUE_MAX`] bytes is `v_i` itself and `f_i` is `2`/`3`; a
//!   longer one is a [value object](encode_value_object) of its own, `v_i` is
//!   the 32-byte keccak256 of that object and `f_i` is `0`/`1`;
//! - extension: `[hp(path, 0), child]`;
//! - branch: sixteen child references and the subtree's weight as a
//!   canonical RLP integer.
//!
//! A child reference is the child's own encoding when that is shorter than
//! 32 bytes (an *inline* child) and otherwise `0xa0 ‖ keccak256(encoding)`.
//!
//! Decoding is strict and total: it never panics, accepts only the encoding
//! this module produces for some node (so `encode(decode(b)) == b`), and
//! rejects every shape a canonical map never contains that the bytes alone
//! show. The checks that need the node's depth (keys ending on a byte
//! boundary, the exact bucket weight) are made where the depth is known:
//! by the map's operations and by the proof verifiers.

use std::{
    fmt,
    sync::{Arc, OnceLock},
};

use alloy_primitives::{B256, keccak256};
use alloy_rlp::{EMPTY_STRING_CODE, Encodable, Header};
use alloy_trie::nodes::RlpNode;

use crate::{TrieError, TrieValue, nibbles};

/// The identity of a stored object: keccak256 of its bytes.
///
/// This is the same 32-byte value that a parent embeds as its hash
/// reference, so a store keyed by object id is content-addressed.
pub type ObjectId = B256;

/// `W`: the most a bucket of two or more entries may weigh. A subtree that
/// weighs more is a branch; one that weighs this much or less is a bucket.
pub const BUCKET_WEIGHT: u64 = 4096;

/// `V`: the longest value encoding a bucket holds. A longer value is an
/// object of its own and the bucket holds its keccak256.
pub const INLINE_VALUE_MAX: usize = 64;

/// What a value held by hash adds to its entry's weight: the hash.
const HASHED_VALUE_WEIGHT: usize = 32;

/// An upper bound on the encoding of any canonical node of a map whose keys
/// have at most `max_key_len` bytes (value objects are bounded by their
/// values instead): `2·W + max_key_len + 80`.
///
/// A bucket of several entries weighs at most `W`; an entry's encoding
/// exceeds its weight by at most four bytes (one for the hex-prefix flag
/// byte, up to three of string headers), and since an entry weighs at least
/// four bytes there are at most `W / 4` entries: at most `2·W` for the
/// entries, plus the shared path (`max_key_len + 1` bytes and a header) and
/// two list headers. A bucket of one entry is at most `max_key_len + 77`
/// bytes, an extension `max_key_len + 40`, a branch 540.
pub const fn max_node_len(max_key_len: usize) -> usize {
    2 * BUCKET_WEIGHT as usize + max_key_len + 80
}

/// The bytes a value of `len` encoded bytes adds to its entry's weight:
/// `len` when the bucket holds it, 32 when it is held by hash.
pub(crate) const fn stored_len(len: usize) -> usize {
    if len <= INLINE_VALUE_MAX {
        len
    } else {
        HASHED_VALUE_WEIGHT
    }
}

/// The weight of one entry: its whole key in bytes, plus its stored value
/// length ([`stored_len`]), plus two. `key_nibbles` is the key's length in
/// nibbles (always even for a stored key).
pub(crate) const fn entry_weight(key_nibbles: usize, stored: usize) -> u64 {
    (key_nibbles / 2 + stored + 2) as u64
}

/// A reference to a node from a map handle or a parent node.
///
/// A [`Stored`](Self::Stored) link is only an id; reading through it takes
/// a [`NodeLoader`](crate::NodeLoader) argument. Cloning a link is O(1).
pub enum Link<V> {
    /// No node: an empty map, or an unused branch slot.
    Empty,
    /// A node held in memory: built by an update, or decoded from the store.
    Mem(Arc<NodeBox<V>>),
    /// A committed node that has not been loaded into this handle.
    Stored(ObjectId),
}

impl<V> Clone for Link<V> {
    fn clone(&self) -> Self {
        match self {
            Self::Empty => Self::Empty,
            Self::Mem(node) => Self::Mem(Arc::clone(node)),
            Self::Stored(id) => Self::Stored(*id),
        }
    }
}

impl<V> fmt::Debug for Link<V> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => formatter.write_str("Empty"),
            Self::Mem(node) => formatter.debug_tuple("Mem").field(node).finish(),
            Self::Stored(id) => formatter.debug_tuple("Stored").field(id).finish(),
        }
    }
}

impl<V> Link<V> {
    /// Returns whether this is [`Link::Empty`].
    pub const fn is_empty(&self) -> bool {
        matches!(self, Self::Empty)
    }
}

impl<V: TrieValue> Link<V> {
    /// The reference a parent embeds for this link; `None` for an empty slot.
    pub(crate) fn reference(&self) -> Option<RlpNode> {
        match self {
            Self::Empty => None,
            Self::Mem(node) => Some(node.reference().clone()),
            Self::Stored(id) => Some(RlpNode::word_rlp(id)),
        }
    }
}

/// The type of a node, for inspection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeKind {
    /// A bucket: the entries of a subtree, each its key's rest and a value
    /// (or the hash of a value object).
    Bucket,
    /// An extension: a shared path segment followed by one branch.
    Extension,
    /// A branch: up to sixteen children indexed by the next nibble, and the
    /// subtree's weight.
    Branch,
}

/// The two kinds of stored object a map's object space holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObjectKind {
    /// A trie node: an RLP list.
    Node,
    /// A value of more than [`INLINE_VALUE_MAX`] bytes, referenced by hash
    /// from a bucket: an RLP string.
    Value,
}

/// A value of a bucket entry, as the entry holds it.
pub(crate) enum Held<V> {
    /// An encoding of at most [`INLINE_VALUE_MAX`] bytes, inside the bucket.
    Inline { value: V, len: u8 },
    /// A longer value built in memory: an object of its own, not committed.
    Object(Arc<ValueObject<V>>),
    /// A committed value object, known only by its id.
    Stored(ObjectId),
}

impl<V: Clone> Clone for Held<V> {
    fn clone(&self) -> Self {
        match self {
            Self::Inline { value, len } => Self::Inline {
                value: value.clone(),
                len: *len,
            },
            Self::Object(object) => Self::Object(Arc::clone(object)),
            Self::Stored(id) => Self::Stored(*id),
        }
    }
}

impl<V: TrieValue> Held<V> {
    /// Places a new value: inline when its encoding has at most
    /// [`INLINE_VALUE_MAX`] bytes, else as a value object. Asks
    /// [`TrieValue::encoded_len`], never hashes.
    pub(crate) fn new(value: V) -> Result<Self, TrieError> {
        match value.encoded_len() {
            0 => Err(TrieError::EmptyValue),
            len @ 1..=INLINE_VALUE_MAX => Ok(Self::Inline {
                value,
                len: len as u8,
            }),
            _ => Ok(Self::Object(Arc::new(ValueObject {
                value,
                id: OnceLock::new(),
            }))),
        }
    }

    /// What the value adds to its entry's weight.
    pub(crate) fn stored_len(&self) -> usize {
        match self {
            Self::Inline { len, .. } => usize::from(*len),
            Self::Object(_) | Self::Stored(_) => HASHED_VALUE_WEIGHT,
        }
    }
}

/// A value of more than [`INLINE_VALUE_MAX`] bytes built in memory. Its id
/// (keccak256 of its [object encoding](encode_value_object)) is computed on
/// first use and cached, like a node's reference.
pub(crate) struct ValueObject<V> {
    pub(crate) value: V,
    id: OnceLock<ObjectId>,
}

impl<V: TrieValue> ValueObject<V> {
    /// The object's bytes: the value's encoding as an RLP string.
    pub(crate) fn encoding(&self) -> Vec<u8> {
        let value = self.value.encode();
        assert!(
            value.len() > INLINE_VALUE_MAX,
            "TrieValue::encode is shorter than TrieValue::encoded_len promised"
        );
        let mut out = Vec::with_capacity(value.len() + 9);
        encode_value_object(&value, &mut out);
        out
    }

    /// The object's id, computed once.
    pub(crate) fn id(&self) -> ObjectId {
        *self.id.get_or_init(|| keccak256(self.encoding()))
    }
}

/// One entry of a bucket: what is left of its key below the bucket's
/// shared path, and its value.
pub(crate) struct Entry<V> {
    pub(crate) rest: Box<[u8]>,
    pub(crate) value: Held<V>,
}

impl<V: Clone> Clone for Entry<V> {
    fn clone(&self) -> Self {
        Self {
            rest: self.rest.clone(),
            value: self.value.clone(),
        }
    }
}

/// An immutable node plus its lazily computed reference.
///
/// `from_store` is true for a node decoded from committed bytes, including
/// the inline children decoded out of such a node; it is false for a node
/// built in memory by an update. The invariant is that a `from_store` node's
/// bytes are durably committed in the map's object space, either as an
/// object of their own or inside the committed object of an ancestor; the
/// staging walk relies on it to stop there. A `NodeBox` holds no store,
/// loader or cache reference, so a decoded-node cache can own it without
/// creating cycles.
pub struct NodeBox<V> {
    pub(crate) node: Node<V>,
    rlp: OnceLock<RlpNode>,
    from_store: bool,
    /// [`NodeBox::retained_bytes`] of a decoded node, measured once at
    /// decode; zero for a node built in memory.
    retained: usize,
}

impl<V> fmt::Debug for NodeBox<V> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("NodeBox")
            .field("kind", &self.kind())
            .field("from_store", &self.from_store)
            .finish_non_exhaustive()
    }
}

impl<V> NodeBox<V> {
    /// Wraps a node built in memory.
    pub(crate) fn new(node: Node<V>) -> Arc<Self> {
        Arc::new(Self {
            node,
            rlp: OnceLock::new(),
            from_store: false,
            retained: 0,
        })
    }

    /// Whether the node was decoded from committed bytes.
    pub const fn from_store(&self) -> bool {
        self.from_store
    }

    /// Reads only a reference installed by `decode_stored`, never computing it.
    pub(crate) fn stored_reference_len(&self) -> Option<usize> {
        self.from_store.then(|| {
            self.rlp
                .get()
                .expect("decoded nodes have a reference")
                .len()
        })
    }

    /// Approximate heap bytes this decoded node keeps alive while it is
    /// held in an `Arc`: the `Arc` allocation of the node itself, its path,
    /// a branch's child array, a bucket's entries, every inline child
    /// (recursively) and the [`TrieValue::heap_bytes`] of each inline value.
    ///
    /// A decoded node references other committed nodes and value objects
    /// only by id, and values decoded from the store hold nested maps only
    /// as stored roots, so this is everything it retains. Measured once at
    /// decode; a node built in memory reports zero (it is never retained by
    /// a host cache).
    pub const fn retained_bytes(&self) -> usize {
        self.retained
    }

    /// The node's type.
    pub const fn kind(&self) -> NodeKind {
        match self.node {
            Node::Bucket { .. } => NodeKind::Bucket,
            Node::Extension { .. } => NodeKind::Extension,
            Node::Branch { .. } => NodeKind::Branch,
        }
    }
}

impl<V: TrieValue> NodeBox<V> {
    /// The reference a parent embeds: the encoding itself when shorter than
    /// 32 bytes, else `0xa0 ‖ keccak256(encoding)`.
    ///
    /// Computed on first use and cached. Computing it for a node built in
    /// memory hashes its dirty descendants and new value objects; it never
    /// reads the store, because a stored child's reference is its id.
    pub(crate) fn reference(&self) -> &RlpNode {
        self.rlp.get_or_init(|| {
            let mut encoding = Vec::new();
            self.node.encode(&mut encoding);
            RlpNode::from_rlp(&encoding)
        })
    }

    /// Wraps a node decoded from committed bytes, with its reference.
    fn stored(node: Node<V>, rlp: RlpNode) -> Arc<Self> {
        Arc::new(Self {
            retained: measure(&node),
            node,
            rlp: OnceLock::from(rlp),
            from_store: true,
        })
    }

    /// Appends the node's canonical encoding.
    pub fn encode(&self, out: &mut Vec<u8>) {
        self.node.encode(out);
    }

    /// Verifies and decodes the committed object `id`.
    ///
    /// Checks `keccak256(bytes) == id`, decodes the node strictly, decodes
    /// its inline children into [`Link::Mem`] nodes and every inline value
    /// with [`TrieValue::decode`], and marks them all `from_store`. Values
    /// held by hash stay ids. Loaders that keep a decoded-node cache call
    /// this on a miss.
    pub fn decode_stored(id: &ObjectId, bytes: &[u8]) -> Result<Arc<Self>, TrieError> {
        if keccak256(bytes) != *id {
            return Err(TrieError::HashMismatch { id: *id });
        }
        Self::decode_verified(id, bytes)
    }

    /// [`decode_stored`](Self::decode_stored) without the hash check, for a
    /// caller that has itself checked `keccak256(bytes) == id` on exactly
    /// these bytes (a store that verifies every object it returns). Every
    /// other check is the same. Bytes nobody verified must go through
    /// `decode_stored`.
    pub fn decode_verified(id: &ObjectId, bytes: &[u8]) -> Result<Arc<Self>, TrieError> {
        let raw = decode_raw(bytes).map_err(|reason| TrieError::Malformed { id: *id, reason })?;
        let node = materialize(raw, id)?;
        // A committed object is at least 32 bytes unless it is a map root,
        // which is stored by hash whatever its size.
        let rlp = if bytes.len() < 32 {
            RlpNode::from_raw(bytes).ok_or(TrieError::Malformed {
                id: *id,
                reason: "node too long for an inline reference",
            })?
        } else {
            RlpNode::word_rlp(id)
        };
        Ok(Self::stored(node, rlp))
    }
}

/// Verifies and decodes the committed value object `id`: checks
/// `keccak256(bytes) == id` and the object's form (an RLP string of more
/// than [`INLINE_VALUE_MAX`] bytes), then decodes the value with
/// [`TrieValue::decode`]. Loaders that cache values call this on a miss.
pub fn decode_stored_value<V: TrieValue>(id: &ObjectId, bytes: &[u8]) -> Result<V, TrieError> {
    if keccak256(bytes) != *id {
        return Err(TrieError::HashMismatch { id: *id });
    }
    decode_verified_value(id, bytes)
}

/// [`decode_stored_value`] without the hash check, for a caller that has
/// itself checked `keccak256(bytes) == id` on exactly these bytes (see
/// [`NodeBox::decode_verified`]). The form check and decoding are the same.
pub fn decode_verified_value<V: TrieValue>(id: &ObjectId, bytes: &[u8]) -> Result<V, TrieError> {
    let value =
        decode_value_object(bytes).map_err(|reason| TrieError::Malformed { id: *id, reason })?;
    V::decode(value).map_err(|error| TrieError::Value { id: *id, error })
}

/// Checks that `bytes` are the committed value object `id`: its hash and its
/// form (an RLP string of more than [`INLINE_VALUE_MAX`] bytes).
pub(crate) fn check_value_object(id: &ObjectId, bytes: &[u8]) -> Result<(), TrieError> {
    if keccak256(bytes) != *id {
        return Err(TrieError::HashMismatch { id: *id });
    }
    decode_value_object(bytes).map_err(|reason| TrieError::Malformed { id: *id, reason })?;
    Ok(())
}

/// The `Arc` allocation of one node: the two reference counts plus the box.
const fn arc_node_bytes<V>() -> usize {
    2 * std::mem::size_of::<usize>() + std::mem::size_of::<NodeBox<V>>()
}

/// [`NodeBox::retained_bytes`] of a freshly decoded node.
fn measure<V: TrieValue>(node: &Node<V>) -> usize {
    let child = |link: &Link<V>| match link {
        Link::Mem(inline) => inline.retained,
        Link::Empty | Link::Stored(_) => 0,
    };
    arc_node_bytes::<V>()
        + match node {
            Node::Bucket { shared, entries } => {
                shared.len()
                    + std::mem::size_of_val::<[Entry<V>]>(entries)
                    + entries
                        .iter()
                        .map(|entry| {
                            entry.rest.len()
                                + match &entry.value {
                                    Held::Inline { value, .. } => value.heap_bytes(),
                                    Held::Object(_) | Held::Stored(_) => 0,
                                }
                        })
                        .sum::<usize>()
            }
            Node::Extension { path, child: link } => path.len() + child(link),
            Node::Branch { children, .. } => {
                std::mem::size_of::<[Link<V>; 16]>() + children.iter().map(child).sum::<usize>()
            }
        }
}

/// A trie node. Paths hold one nibble per byte.
pub(crate) enum Node<V> {
    /// The entries of a subtree, in ascending key order, below a shared path.
    Bucket {
        shared: Box<[u8]>,
        entries: Box<[Entry<V>]>,
    },
    /// A nonempty shared path segment; the child is always a branch.
    Extension { path: Box<[u8]>, child: Link<V> },
    /// Children by next nibble (at least two are nonempty) and the weight
    /// of every entry below, which is more than [`BUCKET_WEIGHT`].
    Branch {
        children: Box<[Link<V>; 16]>,
        weight: u64,
    },
}

impl<V: TrieValue> Node<V> {
    /// Appends the canonical encoding.
    pub(crate) fn encode(&self, out: &mut Vec<u8>) {
        match self {
            Self::Bucket { shared, entries } => {
                let mut payload = Vec::new();
                for entry in entries.iter() {
                    match &entry.value {
                        Held::Inline { value, len } => {
                            let value = value.encode();
                            assert!(
                                !value.is_empty(),
                                "TrieValue::encode returned an empty encoding"
                            );
                            assert_eq!(
                                value.len(),
                                usize::from(*len),
                                "TrieValue::encode disagrees with TrieValue::encoded_len"
                            );
                            encode_entry(&entry.rest, RawValue::Inline(&value), &mut payload);
                        }
                        Held::Object(object) => {
                            encode_entry(&entry.rest, RawValue::Hash(object.id()), &mut payload);
                        }
                        Held::Stored(id) => {
                            encode_entry(&entry.rest, RawValue::Hash(*id), &mut payload);
                        }
                    }
                }
                encode_bucket(shared, &payload, out);
            }
            Self::Extension { path, child } => {
                let child = child.reference();
                let child = child.as_deref().unwrap_or(&[EMPTY_STRING_CODE]);
                encode_extension(path, child, out);
            }
            Self::Branch { children, weight } => {
                let references: [Option<RlpNode>; 16] =
                    std::array::from_fn(|index| children[index].reference());
                encode_branch(&references, *weight, out);
            }
        }
    }
}

// The encoders shared by persistent and streaming construction.

/// Appends one bucket entry: `hp(rest)` with the inline flag (`2`/`3`) and
/// the value, or with the hash flag (`0`/`1`) and the value object's id.
pub(crate) fn encode_entry(rest: &[u8], value: RawValue<'_>, out: &mut Vec<u8>) {
    let mut path = Vec::with_capacity(nibbles::encoded_path_len(rest.len()));
    nibbles::encode_path(rest, matches!(value, RawValue::Inline(_)), &mut path);
    path.as_slice().encode(out);
    match value {
        RawValue::Inline(bytes) => bytes.encode(out),
        RawValue::Hash(id) => id.as_slice().encode(out),
    }
}

/// Appends a bucket over `shared`, given its entries already encoded and
/// concatenated (`entries` is the payload of the inner list).
pub(crate) fn encode_bucket(shared: &[u8], entries: &[u8], out: &mut Vec<u8>) {
    let mut path = Vec::with_capacity(nibbles::encoded_path_len(shared.len()));
    nibbles::encode_path(shared, true, &mut path);
    let inner = Header {
        list: true,
        payload_length: entries.len(),
    };
    Header {
        list: true,
        payload_length: path.as_slice().length() + inner.length_with_payload(),
    }
    .encode(out);
    path.as_slice().encode(out);
    inner.encode(out);
    out.extend_from_slice(entries);
}

pub(crate) fn encode_extension(path: &[u8], child: &[u8], out: &mut Vec<u8>) {
    let mut encoded_path = Vec::with_capacity(nibbles::encoded_path_len(path.len()));
    nibbles::encode_path(path, false, &mut encoded_path);
    Header {
        list: true,
        payload_length: encoded_path.as_slice().length() + child.len(),
    }
    .encode(out);
    encoded_path.as_slice().encode(out);
    out.extend_from_slice(child);
}

pub(crate) fn encode_branch(references: &[Option<RlpNode>; 16], weight: u64, out: &mut Vec<u8>) {
    // Sixteen child slots (an empty slot is 0x80) plus the weight.
    let payload_length = weight.length()
        + references
            .iter()
            .map(|reference| reference.as_ref().map_or(1, |reference| reference.len()))
            .sum::<usize>();
    Header {
        list: true,
        payload_length,
    }
    .encode(out);
    for reference in references {
        match reference {
            Some(reference) => out.extend_from_slice(reference),
            None => out.push(EMPTY_STRING_CODE),
        }
    }
    weight.encode(out);
}

/// Appends a value object: the value's encoding (more than
/// [`INLINE_VALUE_MAX`] bytes) as an RLP string. Nodes are RLP lists, so the
/// first byte tells the two kinds of object apart.
pub(crate) fn encode_value_object(value: &[u8], out: &mut Vec<u8>) {
    value.encode(out);
}

/// A child reference as it appears in an encoded node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RawChild<'a> {
    /// `0x80`: no child.
    Empty,
    /// `0xa0 ‖ hash`: a node of 32 or more bytes, identified by its hash.
    Hash(B256),
    /// A node shorter than 32 bytes, embedded in its parent.
    Inline(&'a [u8]),
}

/// A bucket entry's value as it appears in an encoded bucket.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RawValue<'a> {
    /// The value itself: 1 to [`INLINE_VALUE_MAX`] bytes.
    Inline(&'a [u8]),
    /// The id of the value object.
    Hash(B256),
}

impl RawValue<'_> {
    /// What the value adds to its entry's weight.
    pub(crate) const fn stored_len(&self) -> usize {
        match self {
            Self::Inline(bytes) => bytes.len(),
            Self::Hash(_) => HASHED_VALUE_WEIGHT,
        }
    }
}

/// A bucket entry as it appears in an encoded bucket.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct RawEntry<'a> {
    pub(crate) rest: Vec<u8>,
    pub(crate) value: RawValue<'a>,
}

/// A strictly decoded node whose children and values are still raw bytes.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RawNode<'a> {
    Bucket {
        shared: Vec<u8>,
        entries: Vec<RawEntry<'a>>,
    },
    Extension {
        path: Vec<u8>,
        child: RawChild<'a>,
    },
    Branch {
        children: Box<[RawChild<'a>; 16]>,
        weight: u64,
    },
}

/// Checks what a bucket's depth decides: every key ends on a byte boundary
/// within `max` nibbles, and a bucket of two or more entries weighs at most
/// [`BUCKET_WEIGHT`]. Returns the bucket's weight.
pub(crate) fn check_bucket_at(
    depth: usize,
    max: usize,
    shared: usize,
    rests: impl Iterator<Item = (usize, usize)>,
) -> Result<u64, &'static str> {
    let mut weight = 0u64;
    let mut count = 0usize;
    for (rest, stored) in rests {
        let end = depth + shared + rest;
        if !end.is_multiple_of(2) {
            return Err("bucket key ends inside a byte");
        }
        if end > max {
            return Err("bucket key exceeds the key length bound");
        }
        weight += entry_weight(end, stored);
        count += 1;
    }
    if count > 1 && weight > BUCKET_WEIGHT {
        return Err("bucket of several entries over the weight bound");
    }
    Ok(weight)
}

/// Decodes one canonical node occupying all of `bytes`.
///
/// Never panics. Returns a static reason on rejection.
pub(crate) fn decode_raw(bytes: &[u8]) -> Result<RawNode<'_>, &'static str> {
    let mut rest = bytes;
    let header = Header::decode(&mut rest).map_err(|_| "invalid RLP header")?;
    if !header.list {
        return Err("node is not an RLP list");
    }
    if rest.len() != header.payload_length {
        return Err("bytes after the node");
    }
    let mut items: [&[u8]; 17] = [&[]; 17];
    let mut count = 0;
    while !rest.is_empty() {
        let slot = items.get_mut(count).ok_or("node has more than 17 items")?;
        *slot = split_item(&mut rest)?;
        count += 1;
    }
    match count {
        2 => decode_short(items[0], items[1]),
        17 => decode_branch(&items),
        _ => Err("node is neither a 2-item nor a 17-item list"),
    }
}

/// Splits the next complete RLP item (header and payload) off `rest`.
fn split_item<'a>(rest: &mut &'a [u8]) -> Result<&'a [u8], &'static str> {
    let start = *rest;
    let header = Header::decode(rest).map_err(|_| "invalid RLP item")?;
    // A single byte below 0x80 is its own item: `Header::decode` reports a
    // one-byte payload without consuming it, so skipping the payload works
    // for both forms.
    let payload = rest
        .get(..header.payload_length)
        .ok_or("RLP item overruns the node")?;
    *rest = &rest[payload.len()..];
    Ok(&start[..start.len() - rest.len()])
}

/// Returns the payload of an item that must be an RLP string.
fn string_payload(item: &[u8]) -> Result<&[u8], &'static str> {
    let mut rest = item;
    Header::decode_bytes(&mut rest, false).map_err(|_| "expected an RLP string")
}

/// Returns the payload of an item that must be an RLP list.
fn list_payload(item: &[u8]) -> Result<&[u8], &'static str> {
    let mut rest = item;
    Header::decode_bytes(&mut rest, true).map_err(|_| "expected an RLP list")
}

fn decode_short<'a>(path: &'a [u8], second: &'a [u8]) -> Result<RawNode<'a>, &'static str> {
    let (path, bucket) = nibbles::decode_path(string_payload(path)?)?;
    if bucket {
        return decode_bucket(path, list_payload(second)?);
    }
    if path.is_empty() {
        return Err("empty extension path");
    }
    match decode_child(second)? {
        RawChild::Empty => Err("extension without a child"),
        child => Ok(RawNode::Extension { path, child }),
    }
}

fn decode_bucket(shared: Vec<u8>, mut list: &[u8]) -> Result<RawNode<'_>, &'static str> {
    let mut entries: Vec<RawEntry<'_>> = Vec::new();
    while !list.is_empty() {
        let (rest, inline) = nibbles::decode_path(string_payload(split_item(&mut list)?)?)?;
        if list.is_empty() {
            return Err("bucket entry without a value");
        }
        let value = string_payload(split_item(&mut list)?)?;
        let value = if inline {
            match value.len() {
                0 => return Err("empty value"),
                1..=INLINE_VALUE_MAX => RawValue::Inline(value),
                _ => return Err("inline value over 64 bytes"),
            }
        } else if value.len() == 32 {
            RawValue::Hash(B256::from_slice(value))
        } else {
            return Err("value reference is not a 32-byte hash");
        };
        if let Some(previous) = entries.last() {
            match previous.rest.as_slice().cmp(&rest) {
                std::cmp::Ordering::Equal => return Err("bucket repeats a key"),
                std::cmp::Ordering::Greater => return Err("bucket entries out of order"),
                std::cmp::Ordering::Less if rest.starts_with(&previous.rest) => {
                    return Err("bucket keys are not prefix-free");
                }
                std::cmp::Ordering::Less => {}
            }
        }
        entries.push(RawEntry { rest, value });
    }
    match entries.as_slice() {
        [] => return Err("bucket without entries"),
        [only] => {
            if !only.rest.is_empty() {
                return Err("bucket shared path is not the longest");
            }
        }
        [first, .., last] => {
            // Sorted and prefix-free: every rest is nonempty, and the keys
            // share no further nibble exactly when the first and the last
            // rest start differently.
            if first.rest.first() == last.rest.first() {
                return Err("bucket shared path is not the longest");
            }
            // Wherever it sits, every key has at least as many whole bytes
            // as its nibbles below the position fill.
            let lower: u64 = entries
                .iter()
                .map(|entry| {
                    entry_weight(
                        (shared.len() + entry.rest.len()).next_multiple_of(2),
                        entry.value.stored_len(),
                    )
                })
                .sum();
            if lower > BUCKET_WEIGHT {
                return Err("bucket of several entries over the weight bound");
            }
        }
    }
    Ok(RawNode::Bucket { shared, entries })
}

fn decode_branch<'a>(items: &[&'a [u8]; 17]) -> Result<RawNode<'a>, &'static str> {
    let mut children = Box::new([RawChild::Empty; 16]);
    for (slot, item) in children.iter_mut().zip(items) {
        *slot = decode_child(item)?;
    }
    let occupied = children
        .iter()
        .filter(|child| **child != RawChild::Empty)
        .count();
    if occupied < 2 {
        return Err("branch node with fewer than two children");
    }
    let weight = match string_payload(items[16])? {
        [] | [0, ..] => return Err("branch weight is not a canonical integer"),
        bytes if bytes.len() > 8 => return Err("branch weight is not a canonical integer"),
        bytes => bytes
            .iter()
            .fold(0u64, |weight, byte| (weight << 8) | u64::from(*byte)),
    };
    if weight <= BUCKET_WEIGHT {
        return Err("branch weight at or under the bucket bound");
    }
    Ok(RawNode::Branch { children, weight })
}

fn decode_child(item: &[u8]) -> Result<RawChild<'_>, &'static str> {
    match item {
        [EMPTY_STRING_CODE] => Ok(RawChild::Empty),
        [0xa0, hash @ ..] if hash.len() == 32 => Ok(RawChild::Hash(B256::from_slice(hash))),
        [first, ..] if *first >= 0xc0 => {
            if item.len() < 32 {
                Ok(RawChild::Inline(item))
            } else {
                Err("inline child of 32 bytes or more")
            }
        }
        _ => Err("invalid child reference"),
    }
}

/// Decodes a value object: an RLP string of more than [`INLINE_VALUE_MAX`]
/// bytes occupying all of `bytes`. Returns the value's encoding.
pub(crate) fn decode_value_object(bytes: &[u8]) -> Result<&[u8], &'static str> {
    let mut rest = bytes;
    let header = Header::decode(&mut rest).map_err(|_| "invalid RLP header")?;
    if header.list {
        return Err("value object is an RLP list");
    }
    if rest.len() != header.payload_length {
        return Err("bytes after the value object");
    }
    if rest.len() <= INLINE_VALUE_MAX {
        return Err("value object of 64 bytes or less");
    }
    Ok(rest)
}

/// The references one committed object makes, read from its bytes alone.
///
/// An object is a trie node (an RLP list) or a value object (an RLP
/// string); the first byte decides, and the kind is returned. For a node:
/// the id of every child stored as its own object goes to `nodes`, the id
/// of every value object its buckets reference goes to `value_objects`, and
/// every inline value goes to `values` (inline children are part of this
/// object and are searched too). For a value object: its value goes to
/// `values`.
///
/// This is the value-agnostic view garbage collection needs: it does not
/// check the hash and does not decode values. Fails on bytes that are
/// neither a canonical node nor a value object.
pub fn object_references(
    bytes: &[u8],
    nodes: &mut Vec<B256>,
    value_objects: &mut Vec<B256>,
    values: &mut Vec<Vec<u8>>,
) -> Result<ObjectKind, &'static str> {
    fn node(
        bytes: &[u8],
        nodes: &mut Vec<B256>,
        value_objects: &mut Vec<B256>,
        values: &mut Vec<Vec<u8>>,
    ) -> Result<(), &'static str> {
        let mut child = |child: RawChild<'_>| match child {
            RawChild::Empty => Ok(()),
            RawChild::Hash(hash) => {
                nodes.push(hash);
                Ok(())
            }
            RawChild::Inline(bytes) => node(bytes, nodes, value_objects, values),
        };
        match decode_raw(bytes)? {
            RawNode::Bucket { entries, .. } => {
                for entry in entries {
                    match entry.value {
                        RawValue::Inline(value) => values.push(value.to_vec()),
                        RawValue::Hash(id) => value_objects.push(id),
                    }
                }
                Ok(())
            }
            RawNode::Extension { child: link, .. } => child(link),
            RawNode::Branch { children, .. } => children.into_iter().try_for_each(child),
        }
    }
    match bytes.first() {
        Some(first) if *first >= 0xc0 => {
            node(bytes, nodes, value_objects, values)?;
            Ok(ObjectKind::Node)
        }
        _ => {
            values.push(decode_value_object(bytes)?.to_vec());
            Ok(ObjectKind::Value)
        }
    }
}

/// Builds a node from a decoded object, decoding inline children and values.
fn materialize<V: TrieValue>(raw: RawNode<'_>, id: &ObjectId) -> Result<Node<V>, TrieError> {
    Ok(match raw {
        RawNode::Bucket { shared, entries } => Node::Bucket {
            shared: shared.into_boxed_slice(),
            entries: entries
                .into_iter()
                .map(|entry| {
                    let value = match entry.value {
                        RawValue::Inline(bytes) => Held::Inline {
                            value: V::decode(bytes)
                                .map_err(|error| TrieError::Value { id: *id, error })?,
                            len: bytes.len() as u8,
                        },
                        RawValue::Hash(hash) => Held::Stored(hash),
                    };
                    Ok(Entry {
                        rest: entry.rest.into_boxed_slice(),
                        value,
                    })
                })
                .collect::<Result<_, TrieError>>()?,
        },
        RawNode::Extension { path, child } => {
            let child = materialize_child(child, id)?;
            if let Link::Mem(inline) = &child
                && inline.kind() != NodeKind::Branch
            {
                return Err(TrieError::Malformed {
                    id: *id,
                    reason: "extension child is not a branch",
                });
            }
            Node::Extension {
                path: path.into_boxed_slice(),
                child,
            }
        }
        RawNode::Branch { children, weight } => {
            let mut links: [Link<V>; 16] = std::array::from_fn(|_| Link::Empty);
            for (link, child) in links.iter_mut().zip(*children) {
                *link = materialize_child(child, id)?;
            }
            Node::Branch {
                children: Box::new(links),
                weight,
            }
        }
    })
}

fn materialize_child<V: TrieValue>(
    child: RawChild<'_>,
    id: &ObjectId,
) -> Result<Link<V>, TrieError> {
    Ok(match child {
        RawChild::Empty => Link::Empty,
        RawChild::Hash(hash) => Link::Stored(hash),
        RawChild::Inline(bytes) => {
            let malformed = |reason| TrieError::Malformed { id: *id, reason };
            let node = materialize(decode_raw(bytes).map_err(malformed)?, id)?;
            let rlp = RlpNode::from_raw(bytes).ok_or(malformed("inline child too long"))?;
            Link::Mem(NodeBox::stored(node, rlp))
        }
    })
}

#[cfg(test)]
mod tests;
