//! The key and value contracts of a [`MerkleMap`](crate::MerkleMap).

use std::{borrow::Cow, fmt};

use crate::{Locator, stage::ObjectSink};

/// A key or value encoding that could not be decoded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodecError {
    reason: Cow<'static, str>,
}

impl CodecError {
    /// Creates an error with a short description of what was wrong.
    pub fn new(reason: impl Into<Cow<'static, str>>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

impl fmt::Display for CodecError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.reason)
    }
}

impl std::error::Error for CodecError {}

/// A bounded, canonical, order-preserving and prefix-free key encoding.
///
/// The map orders its entries by unsigned bytewise lexicographic comparison
/// of the encodings (a proper prefix sorts first), so an implementation whose
/// encoding preserves the intended order gets iteration in that order.
/// Encodings may have different lengths. The contract:
///
/// - **Bounded.** Every encoding has at most [`MAX_LEN`](Self::MAX_LEN)
///   bytes. The map panics if `encode` returns more: that is a bug in the
///   implementation, not a data error. The bound is a safety limit used to
///   reject corrupt stored nodes and oversized proofs; it is never used to
///   preallocate.
/// - **Injective and canonical.** `decode(encode(k)) == k`, and `decode`
///   rejects every byte string `encode` does not produce (bad escapes, a
///   missing terminator, trailing bytes, a wrong fixed width).
/// - **Order-preserving.** Bytewise order of encodings is the key order.
/// - **Prefix-free.** No encoding is a strict prefix of another encoding
///   of the same type. Trie branches carry no values, so a key that is a
///   strict prefix of another stored key cannot be represented once the
///   subtree holding both is a branch, and buckets follow the same rule so
///   that the shape depends on the entries alone;
///   [`MerkleMap::insert`](crate::MerkleMap::insert) rejects such a key with
///   [`TrieError::KeyNotPrefixFree`](crate::TrieError::KeyNotPrefixFree)
///   and leaves the map unchanged. Fixed-width encodings are trivially
///   prefix-free; variable-length parts use a self-delimiting encoding such
///   as [`order::encode_bytes`](crate::order::encode_bytes).
///
/// Lookups, removals and proofs accept any byte string: a key that is
/// prefix-related to a stored key is simply absent, since only bucket
/// entries hold values. Seek positions and interval bounds are raw byte strings and need
/// not be encodings of a key.
pub trait TrieKey: Sized {
    /// The largest encoded length in bytes; at least one.
    const MAX_LEN: usize;

    /// Returns the encoding, at most `MAX_LEN` bytes.
    fn encode(&self) -> Vec<u8>;

    /// Decodes an encoding produced by [`encode`](Self::encode), rejecting
    /// every other byte string.
    fn decode(bytes: &[u8]) -> Result<Self, CodecError>;
}

/// Whether no encoding in `keys` is a strict prefix of another and no
/// encoding repeats: the prefix-free contract of [`TrieKey`], for tests and
/// debug assertions over a key set. Sorts a copy; `O(n log n)`.
pub fn is_prefix_free<B: AsRef<[u8]>>(keys: &[B]) -> bool {
    let mut sorted: Vec<&[u8]> = keys.iter().map(AsRef::as_ref).collect();
    sorted.sort_unstable();
    // In sorted order a key's extensions follow it directly.
    sorted.windows(2).all(|pair| !pair[1].starts_with(pair[0]))
}

impl<const N: usize> TrieKey for [u8; N] {
    const MAX_LEN: usize = N;

    fn encode(&self) -> Vec<u8> {
        self.to_vec()
    }

    fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        bytes
            .try_into()
            .map_err(|_| CodecError::new("key has the wrong length"))
    }
}

impl TrieKey for u64 {
    const MAX_LEN: usize = 8;

    /// Big-endian, so numeric order is byte order.
    fn encode(&self) -> Vec<u8> {
        self.to_be_bytes().to_vec()
    }

    fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let bytes: [u8; 8] = bytes
            .try_into()
            .map_err(|_| CodecError::new("u64 key is not 8 bytes"))?;
        Ok(Self::from_be_bytes(bytes))
    }
}

/// An entry value with a canonical byte encoding.
///
/// `encode` is the value that enters the bucket encoding (or, when longer
/// than [`INLINE_VALUE_MAX`](crate::INLINE_VALUE_MAX) bytes, the value
/// object a bucket references by hash) and therefore the root hash; it must
/// be canonical (equal values encode equally) and deterministic, and
/// `decode` must accept exactly the encodings `encode` produces. A value is
/// never empty: [`MerkleMap::insert`] rejects a value that encodes to
/// nothing with [`TrieError::EmptyValue`](crate::TrieError::EmptyValue), and
/// the decoder rejects stored empty values. (The map panics if an encoding
/// it hashes is empty, or has another length than
/// [`encoded_len`](Self::encoded_len) said, which only an inconsistent
/// implementation can cause.)
///
/// [`MerkleMap::insert`]: crate::MerkleMap::insert
///
/// A value may contain nested maps (for example a chunked posting's
/// directory inside a term entry). Such a value encodes the nested map's root
/// hash (and whatever count it records), which
/// is the hashing hook: hashing the outer map hashes the nested map's dirty
/// nodes on demand. The value type alone says how many nested roots a value
/// names ([`nested_count`](Self::nested_count)): the stored form of the
/// object holding the value carries one locator per non-empty nested map,
/// which the decoder hands to [`locate`](Self::locate), and the staging walk
/// collects them from [`stage_nested`](Self::stage_nested). Bytes are never
/// guessed to be roots.
pub trait TrieValue: Clone {
    /// Returns the canonical, nonempty encoding.
    fn encode(&self) -> Vec<u8>;

    /// Decodes an encoding produced by [`encode`](Self::encode).
    fn decode(bytes: &[u8]) -> Result<Self, CodecError>;

    /// The length of [`encode`](Self::encode)'s output.
    /// [`MerkleMap::insert`](crate::MerkleMap::insert) asks it, before it
    /// does anything else, to reject an empty value, to decide whether the
    /// value is held inside its bucket or as an object of its own, and for
    /// the entry's weight.
    ///
    /// The default encodes the value. A type that knows its length without
    /// encoding overrides this. That matters for values holding nested maps:
    /// encoding one writes the nested root, which hashes the nested map's
    /// nodes built since they were last hashed, so with the default every
    /// insert of such a value would hash eagerly instead of when a root is
    /// requested. An override must agree with `encode`.
    fn encoded_len(&self) -> usize {
        self.encode().len()
    }

    /// The number of nested map roots this value names that are stored
    /// objects: one per non-empty nested map. Each takes a locator in the
    /// stored form of the object holding the value. The default is zero.
    ///
    /// A value decoded by [`decode`](Self::decode) answers from its
    /// canonical bytes alone, so the decoder knows how many locators to
    /// hand to [`locate`](Self::locate) before it has them.
    fn nested_count(&self) -> usize {
        0
    }

    /// Gives the nested roots of a value just decoded with
    /// [`decode`](Self::decode) their locators, in the value's order;
    /// `locators` has [`nested_count`](Self::nested_count) entries. Until
    /// then a decoded value's nested maps are known by their root hash
    /// alone and cannot be read. The default accepts only no locators.
    fn locate(&mut self, locators: &[Locator]) -> Result<(), CodecError> {
        if locators.is_empty() {
            Ok(())
        } else {
            Err(CodecError::new(
                "a value without nested maps given locators",
            ))
        }
    }

    /// Stages the new nodes of maps nested in this value into `sink`, and
    /// appends the locator of every non-empty nested map's root to
    /// `locators`, in the order [`locate`](Self::locate) takes them
    /// ([`nested_count`](Self::nested_count) of them).
    ///
    /// The default has nothing nested. An implementation holding a
    /// [`MerkleMap`](crate::MerkleMap) calls its
    /// [`stage`](crate::MerkleMap::stage) with the same sink and appends the
    /// root's locator. Maps that belong to another object space are staged
    /// by the caller with
    /// [`MerkleMap::stage_with`](crate::MerkleMap::stage_with) instead.
    fn stage_nested(&self, sink: &mut dyn ObjectSink, locators: &mut Vec<Locator>) {
        let _ = (sink, locators);
    }

    /// Approximate heap bytes owned by this value beyond its inline size,
    /// for hosts that bound a cache of decoded nodes by memory.
    ///
    /// The default is zero, right for plain fixed-size values. A value
    /// decoded from the store that holds nested maps holds them only as
    /// stored roots, so their nodes are not counted here.
    fn heap_bytes(&self) -> usize {
        0
    }
}

impl TrieValue for Vec<u8> {
    /// The bytes themselves. An empty vector cannot be stored:
    /// [`MerkleMap::insert`](crate::MerkleMap::insert) rejects it with
    /// [`TrieError::EmptyValue`](crate::TrieError::EmptyValue).
    fn encode(&self) -> Vec<u8> {
        self.clone()
    }

    fn encoded_len(&self) -> usize {
        self.len()
    }

    fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        if bytes.is_empty() {
            return Err(CodecError::new("empty value"));
        }
        Ok(bytes.to_vec())
    }

    fn heap_bytes(&self) -> usize {
        self.capacity()
    }
}
