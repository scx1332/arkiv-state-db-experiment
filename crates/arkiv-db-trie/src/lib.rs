//! A persistent Merkle Patricia map with leaf buckets, for authenticated,
//! lazily loaded state (state layout 3).
//!
//! [`MerkleMap`] is a hexary Patricia trie over bounded, prefix-free,
//! variable-length keys. The bottom of every map is a **bucket**: the node
//! at a position is one bucket holding every entry below it when those
//! entries are one entry or weigh at most [`BUCKET_WEIGHT`] bytes (an
//! entry weighs its key, its stored value and two bytes), and otherwise a
//! branch (carrying the subtree's weight) at the first nibble where the keys
//! differ, below an extension when they share more. A value of more than
//! [`INLINE_VALUE_MAX`] bytes is an object of its own that the bucket
//! references by keccak256. Since the shape follows from the entries alone,
//! the root hash is a function of the key/value set. Nodes are RLP with
//! hex-prefix paths and children referenced inline below 32 bytes and by
//! keccak256 otherwise; `docs/state-trie.md` gives every encoding. It is the
//! one structure the engine's state is built from.
//!
//! - **Persistence and sharing.** A handle is a root [`Link`] plus the
//!   entry count. Updates copy the nodes on one key path and share the
//!   rest, so earlier handles stay valid and cheap. A bucket over the weight
//!   splits; a branch at or under it merges its children into one bucket.
//! - **Stored and in-memory nodes.** A link is [`Link::Empty`],
//!   [`Link::Mem`] (a node in memory) or [`Link::Stored`] (the id of a
//!   committed node). Handles and nodes hold no store; operations take a
//!   [`NodeLoader`] by reference, load stored nodes and value objects on
//!   demand, verify `keccak256(bytes) == id`, and are fallible: a failed
//!   read is an error, never an absent key. [`MerkleMap::from_root`] opens a
//!   committed map without reading anything.
//! - **Staging.** [`MerkleMap::stage`] emits the objects to commit: the
//!   root (stored by hash even when shorter than 32 bytes), every other
//!   new node of at least 32 bytes and every new value object, stopping at
//!   stored and already committed nodes, deduplicated per sink. Nested maps
//!   inside values are staged through [`TrieValue::stage_nested`] or
//!   [`MerkleMap::stage_with`]. For bounded durable preparation,
//!   [`MerkleMap::preflight_with`] checks new objects before encoding/hashing,
//!   then [`MerkleMap::try_stage_with`] stops on sink or traversal failures.
//!   A [`StageBudget`] is shared across nested maps in each phase.
//! - **Sorted bulk construction.** [`SortedTrieBuilder`] emits the same
//!   canonical objects directly from sorted encoded entries while retaining
//!   only the current key's branch frontier and the entries that may still
//!   form one bucket (at most `W` bytes of them).
//! - **Proofs.** [`MerkleMap::proof`] yields the root node, every
//!   hash-referenced node on a key's path and, for a value held by hash,
//!   the value object; [`walk`] is the strict verifier that returns the
//!   proven value or rejects the proof. [`MerkleMap::interval_proof`] and
//!   [`walk_interval`] do the same for every entry of a key interval.
//! - **Visit counting.** Every operation reports a [`Probe`]: nodes
//!   examined (independent of what was cached or loaded) and loads made.
//! - **Key encodings.** [`TrieKey`] bounds a key's length and fixes its
//!   order; encodings must be prefix-free, because branches hold no values.
//!   [`order`] has order-preserving, prefix-free encoders for composite
//!   keys with variable-length parts.
//!
//! What this crate does not do: it has no durable store (the
//! [`MemoryNodeStore`] is a test double), assigns no object spaces, keeps
//! no cache, and meters nothing. The engine supplies those. See
//! `docs/state-trie.md` for the design and its evidence.
//!
//! ```
//! use arkiv_db_trie::{EMPTY_ROOT_HASH, MemoryNodeStore, MerkleMap, Probe, Staged, walk};
//!
//! let mut store = MemoryNodeStore::new();
//! let mut probe = Probe::new();
//! let empty: MerkleMap<[u8; 4], Vec<u8>> = MerkleMap::new();
//! assert_eq!(empty.root_hash(), EMPTY_ROOT_HASH);
//! let (map, _) = empty.insert(&*b"key1", b"one".to_vec(), &store, &mut probe)?;
//! let (map, _) = map.insert(&*b"key2", b"two".to_vec(), &store, &mut probe)?;
//!
//! // Commit the new nodes and reopen the map from its root alone.
//! let mut staged = Staged::new();
//! map.stage(&mut staged);
//! store.commit(&staged);
//! let reopened: MerkleMap<[u8; 4], Vec<u8>> = MerkleMap::from_root(map.root_hash(), 2)?;
//! assert_eq!(reopened.get(b"key2", &store, &mut probe)?, Some(b"two".to_vec()));
//!
//! // Prove the entry and verify the proof against the root alone.
//! let proof = reopened.prove(b"key1", &store, &mut probe)?;
//! assert_eq!(walk(map.root_hash(), b"key1", &proof), Ok(Some(b"one".to_vec())));
//! # Ok::<(), arkiv_db_trie::TrieError>(())
//! ```

mod codec;
mod error;
mod explore;
mod interval;
mod loader;
mod map;
mod nibbles;
mod node;
pub mod order;
mod proof;
mod range;
mod reach;
mod sorted;
mod stage;

pub use alloy_trie::EMPTY_ROOT_HASH;
pub use codec::{CodecError, TrieKey, TrieValue, is_prefix_free};
pub use error::TrieError;
pub use explore::{ExploreChild, ExploreEntry, ExploreNode};
pub use interval::{
    IntervalDecision, IntervalEntries, IntervalEntry, IntervalLimits, IntervalNode,
    IntervalProofIter, KeyRange, MAX_INTERVAL_TRACE_NODES, VerifiedInterval, inspect_interval,
    walk_interval,
};
pub use loader::{MemoryNodeStore, MemoryOnly, NodeLoader};
pub use map::{MerkleMap, Probe};
pub use node::{
    BUCKET_WEIGHT, INLINE_VALUE_MAX, Link, NodeBox, NodeKind, ObjectId, ObjectKind,
    decode_stored_value, decode_verified_value, max_node_len, object_references,
};
pub use proof::{
    BucketEntry, EntryValue, PathChild, PathNode, PathSource, PathTerminal, ProofError, ProofIter,
    VerifiedPath, inspect_path, walk,
};
pub use range::{Range, RevRange};
pub use sorted::{SortedTrieBuilder, SortedTrieError};
pub use stage::{NestedStageVisitor, ObjectSink, StageBudget, StageError, Staged, TryObjectSink};
