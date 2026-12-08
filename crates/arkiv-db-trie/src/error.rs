//! Errors of map operations over stored nodes.

use std::fmt;

use crate::{ObjectId, codec::CodecError};

/// A failure to read or trust the nodes of a map, or a value no map can
/// hold.
///
/// No variant is an answer about the map's contents: a lookup that fails
/// with a `TrieError` has **not** established that a key is absent. Every
/// variant except [`EmptyValue`](Self::EmptyValue) and
/// [`KeyNotPrefixFree`](Self::KeyNotPrefixFree) is an availability or
/// integrity failure of the node store. A host maps
/// [`Missing`](Self::Missing) to its own "object missing" error,
/// `EmptyValue` and `KeyNotPrefixFree` to caller errors and every other
/// variant to "corrupt";
/// loaders with their own error type absorb these through
/// `From<TrieError>` (see [`NodeLoader`](crate::NodeLoader)).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum TrieError {
    /// A referenced object is not in the store.
    Missing {
        /// The object that was requested.
        id: ObjectId,
    },
    /// A reference known only by its hash (decoded from canonical bytes,
    /// such as a value read from a proof) was followed or committed: it
    /// does not say where the object is stored.
    Unlocated {
        /// The object referenced.
        id: ObjectId,
    },
    /// The store returned bytes whose canonical part does not hash to the
    /// requested id.
    HashMismatch {
        /// The object that was requested.
        id: ObjectId,
    },
    /// The object's bytes are not a canonical trie node.
    Malformed {
        /// The object whose bytes (or inline children) failed to decode.
        id: ObjectId,
        /// What was wrong.
        reason: &'static str,
    },
    /// A value inside the object, or the value object itself, failed
    /// [`TrieValue::decode`](crate::TrieValue::decode).
    Value {
        /// The object holding the value.
        id: ObjectId,
        /// The value decoder's error.
        error: CodecError,
    },
    /// A key assembled from a bucket entry's path failed [`TrieKey::decode`](crate::TrieKey::decode).
    Key {
        /// The key decoder's error.
        error: CodecError,
    },
    /// Individually valid nodes contradict the map's shape, for example a
    /// stored key ending inside a byte or beyond the key type's
    /// [`TrieKey::MAX_LEN`](crate::TrieKey::MAX_LEN), a bucket of several
    /// entries over [`BUCKET_WEIGHT`](crate::BUCKET_WEIGHT) at its depth,
    /// branch weights that disagree with their children, an extension whose
    /// child is not a branch, or a hash-referenced node shorter than 32
    /// bytes.
    Inconsistent {
        /// What was wrong.
        reason: &'static str,
    },
    /// A `(root, len)` pair that cannot describe a map: the empty root with
    /// a nonzero length, or a zero length with another root.
    InvalidHandle {
        /// The root hash given.
        root: ObjectId,
        /// The length given.
        len: u64,
    },
    /// [`MerkleMap::insert`](crate::MerkleMap::insert) was given a value
    /// whose [`TrieValue::encode`](crate::TrieValue::encode) is empty,
    /// which no entry can hold. A caller error, raised before anything is
    /// read or changed.
    EmptyValue,
    /// [`MerkleMap::insert`](crate::MerkleMap::insert) was given a key that
    /// is a strict prefix of a stored key, or that a stored key is a strict
    /// prefix of. The [`TrieKey`](crate::TrieKey) contract requires
    /// prefix-free encodings, so this is a caller (key codec) error, raised
    /// before anything changes.
    KeyNotPrefixFree,
}

impl TrieError {
    pub(crate) const fn inconsistent(reason: &'static str) -> Self {
        Self::Inconsistent { reason }
    }
}

impl fmt::Display for TrieError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing { id } => write!(formatter, "trie node {id} is missing"),
            Self::Unlocated { id } => write!(
                formatter,
                "trie object {id} is referenced by hash alone, without a locator"
            ),
            Self::HashMismatch { id } => {
                write!(
                    formatter,
                    "stored bytes of trie node {id} do not hash to its id"
                )
            }
            Self::Malformed { id, reason } => {
                write!(formatter, "trie node {id} is malformed: {reason}")
            }
            Self::Value { id, error } => {
                write!(formatter, "a value in trie object {id} is invalid: {error}")
            }
            Self::Key { error } => write!(formatter, "a trie key is invalid: {error}"),
            Self::Inconsistent { reason } => write!(formatter, "inconsistent trie: {reason}"),
            Self::InvalidHandle { root, len } => {
                write!(
                    formatter,
                    "invalid map handle: root {root} with length {len}"
                )
            }
            Self::EmptyValue => formatter.write_str("a trie value cannot have an empty encoding"),
            Self::KeyNotPrefixFree => {
                formatter.write_str("a trie key is a strict prefix of, or extends, a stored key")
            }
        }
    }
}

impl std::error::Error for TrieError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Value { error, .. } | Self::Key { error } => Some(error),
            _ => None,
        }
    }
}
