//! Point proofs: generation from a map and the strict verifier walk.
//!
//! A proof for key `k` in one map is the root node followed by every
//! hash-referenced node on `k`'s path, in path order; inline nodes travel
//! inside their parent. The path ends at the bucket `k` belongs to, which
//! shows inclusion (one of its entries is `k`) or absence (none is), at an
//! extension that diverges from `k`, or at a branch whose slot for `k` is
//! empty. When `k` is included and its value is held by hash, the value
//! object follows as one more item.
//!
//! [`walk`] is the verifier. It returns the value the proof establishes and
//! never accepts a claimed value, so a caller compares the result with what
//! it was told. It rejects, rather than reinterprets, every deviation from
//! the honest proof: a missing, extra, duplicated or reordered item, a
//! proof that stops at a hash reference (which a lenient verifier would
//! read as absence), items after the terminal node (or after the value
//! object), a node that is not in canonical form, a bucket whose keys end
//! inside a byte or that weighs more than its form allows, and a node that
//! weighs no less than the branch above it. It decodes adversarial bytes
//! without panicking, and works iteratively, so input size bounds its work
//! and memory.

use std::fmt;

use alloy_primitives::keccak256;
use alloy_trie::EMPTY_ROOT_HASH;

use crate::{
    Link, NodeLoader, ObjectId, TrieError, TrieValue,
    map::{Probe, Role, check_bucket, check_inner_end, resolve},
    nibbles,
    node::{
        Held, Node, RawChild, RawEntry, RawNode, RawValue, check_bucket_at, check_value_object,
        decode_raw, decode_value_object,
    },
};

/// A lazy proof generator, from [`MerkleMap::proof`](crate::MerkleMap::proof).
///
/// Each item is the encoding of one proof node, or, last, the value object
/// of an included value held by hash. Nodes are visited (and loaded) only as
/// items are requested, so a caller can charge for each item before it is
/// produced and stop without further work.
pub struct ProofIter<'l, V, L: ?Sized> {
    loader: &'l L,
    next: Option<(Link<V>, Role)>,
    /// The included value held by hash, emitted after the path.
    value: Option<Held<V>>,
    key: Vec<u8>,
    position: usize,
    max_nibbles: usize,
    probe: Probe,
}

impl<V, L: ?Sized> fmt::Debug for ProofIter<'_, V, L> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProofIter")
            .field("position", &self.position)
            .field("probe", &self.probe)
            .finish_non_exhaustive()
    }
}

impl<'l, V: TrieValue, L: NodeLoader<V> + ?Sized> ProofIter<'l, V, L> {
    pub(crate) fn new(root: Link<V>, key: Vec<u8>, max_nibbles: usize, loader: &'l L) -> Self {
        Self {
            loader,
            next: Some((root, Role::Root)),
            value: None,
            key,
            position: 0,
            max_nibbles,
            probe: Probe::new(),
        }
    }

    /// The nodes (and values) visited and loads made so far.
    pub const fn probe(&self) -> Probe {
        self.probe
    }

    fn step(&mut self) -> Result<Option<Vec<u8>>, L::Error> {
        loop {
            if let Some(value) = self.value.take() {
                return Ok(Some(value_object(&value, self.loader, &mut self.probe)?));
            }
            let Some((link, role)) = self.next.take() else {
                return Ok(None);
            };
            let Some(node) = resolve(&link, role, self.loader, &mut self.probe)? else {
                return Ok(None);
            };
            let rest = &self.key[self.position..];
            match &node.node {
                Node::Bucket { shared, entries } => {
                    check_bucket(self.position, self.max_nibbles, shared, entries)?;
                    if let Some(tail) = rest.strip_prefix(&**shared)
                        && let Ok(index) = entries.binary_search_by(|entry| (*entry.rest).cmp(tail))
                        && !matches!(entries[index].value, Held::Inline { .. })
                    {
                        self.value = Some(entries[index].value.clone());
                    }
                }
                Node::Extension { path, child } => {
                    check_inner_end(self.position + path.len(), self.max_nibbles)?;
                    if rest.starts_with(path) {
                        self.position += path.len();
                        self.next = Some((child.clone(), Role::ExtensionChild));
                    }
                }
                Node::Branch { children, .. } => {
                    check_inner_end(self.position, self.max_nibbles)?;
                    // A key ending at the branch ends the proof (absence).
                    if let Some(&nibble) = rest.first() {
                        let child = &children[usize::from(nibble)];
                        if !child.is_empty() {
                            self.position += 1;
                            self.next = Some((child.clone(), Role::Child));
                        }
                    }
                }
            }
            if role == Role::Root || node.reference().is_hash() {
                let mut encoding = Vec::new();
                node.encode(&mut encoding);
                return Ok(Some(encoding));
            }
        }
    }
}

/// The bytes of the value object an entry references, counting the visit
/// and, for a committed object, the load. A committed object is checked
/// against its id and form.
pub(crate) fn value_object<V, L>(
    held: &Held<V>,
    loader: &L,
    probe: &mut Probe,
) -> Result<Vec<u8>, L::Error>
where
    V: TrieValue,
    L: NodeLoader<V> + ?Sized,
{
    probe.nodes += 1;
    match held {
        Held::Inline { .. } => {
            Err(TrieError::inconsistent("an inline value has no value object").into())
        }
        Held::Object(object) => Ok(object.encoding()),
        Held::Stored(at) => {
            at.located()?;
            probe.loads += 1;
            let bytes = loader.read(at)?.ok_or(TrieError::Missing { id: at.id })?;
            Ok(check_value_object(at, &bytes)?.to_vec())
        }
    }
}

impl<V, L> Iterator for ProofIter<'_, V, L>
where
    V: TrieValue,
    L: NodeLoader<V> + ?Sized,
{
    type Item = Result<Vec<u8>, L::Error>;

    fn next(&mut self) -> Option<Self::Item> {
        match self.step() {
            Ok(node) => node.map(Ok),
            Err(error) => {
                self.next = None;
                self.value = None;
                Some(Err(error))
            }
        }
    }
}

/// Why [`walk`] rejected a proof.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ProofError {
    /// A complete interval contains more entries than the caller permits.
    EntryLimitExceeded,
    /// The trusted root is the empty-map root but the proof has nodes.
    NodesForEmptyRoot,
    /// keccak256 of the first node is not the trusted root.
    RootMismatch,
    /// The item at `index` does not hash to the reference that leads to it.
    HashMismatch {
        /// Position in the proof.
        index: usize,
    },
    /// The walk reached a hash reference (of a node with key nibbles left,
    /// or of an included value) and the proof has no item at `index`. Never
    /// treated as absence.
    Incomplete {
        /// Position in the proof where an item was needed.
        index: usize,
    },
    /// The walk reached its terminal node (or the included value's object)
    /// but the proof continues at `index`.
    TrailingNodes {
        /// Position of the first unused item.
        index: usize,
    },
    /// The item at `index`, or a node inlined in it, is not a canonical trie
    /// node or value object, or contradicts a trie of keys of the given
    /// length.
    InvalidNode {
        /// Position in the proof.
        index: usize,
        /// What was wrong.
        reason: &'static str,
    },
}

impl fmt::Display for ProofError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EntryLimitExceeded => formatter.write_str("interval entry limit exceeded"),
            Self::NodesForEmptyRoot => formatter.write_str("nodes supplied for the empty root"),
            Self::RootMismatch => formatter.write_str("the first node does not hash to the root"),
            Self::HashMismatch { index } => {
                write!(formatter, "proof item {index} does not match its reference")
            }
            Self::Incomplete { index } => {
                write!(
                    formatter,
                    "proof ends before the key's path (item {index} missing)"
                )
            }
            Self::TrailingNodes { index } => {
                write!(
                    formatter,
                    "proof continues after its terminal item (item {index})"
                )
            }
            Self::InvalidNode { index, reason } => {
                write!(formatter, "proof item {index} is invalid: {reason}")
            }
        }
    }
}

impl std::error::Error for ProofError {}

/// How a visited node was referenced by its parent (roots are always hashed).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathSource {
    Root,
    Hash,
    Inline,
}

/// An authenticated child reference. Inline bytes are the exact child RLP.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PathChild {
    Empty,
    Hash(ObjectId),
    Inline(Vec<u8>),
}
impl From<RawChild<'_>> for PathChild {
    fn from(child: RawChild<'_>) -> Self {
        match child {
            RawChild::Empty => Self::Empty,
            RawChild::Hash(hash) => Self::Hash(hash),
            RawChild::Inline(bytes) => Self::Inline(bytes.to_vec()),
        }
    }
}

/// A bucket entry's value as the bucket holds it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EntryValue {
    /// The value's encoding, at most [`INLINE_VALUE_MAX`](crate::INLINE_VALUE_MAX) bytes.
    Inline(Vec<u8>),
    /// The id of the value object holding a longer value.
    Hash(ObjectId),
}

/// One entry of a bucket as the bucket encodes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BucketEntry {
    /// The nibbles of the entry's key below the bucket's shared path.
    pub rest: Vec<u8>,
    pub value: EntryValue,
}

impl From<&RawEntry<'_>> for BucketEntry {
    fn from(entry: &RawEntry<'_>) -> Self {
        Self {
            rest: entry.rest.clone(),
            value: match entry.value {
                RawValue::Inline(bytes) => EntryValue::Inline(bytes.to_vec()),
                RawValue::Hash(hash) => EntryValue::Hash(hash),
            },
        }
    }
}

/// One node actually visited by the strict verifier, including inline nodes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathNode {
    pub proof_index: usize,
    pub depth: usize,
    pub source: PathSource,
    pub hash: ObjectId,
    pub rlp: Vec<u8>,
    pub kind: crate::NodeKind,
    /// An extension's path, or a bucket's shared path.
    pub compressed_path: Vec<u8>,
    pub selected_nibble: Option<u8>,
    /// Sixteen slots for a branch, one child for an extension, none for a bucket.
    pub children: Vec<PathChild>,
    /// A branch's weight.
    pub weight: Option<u64>,
    /// A bucket's entries, in key order.
    pub entries: Vec<BucketEntry>,
    /// The bytes of a bucket's inline values.
    pub value_bytes: usize,
}

impl PathNode {
    /// Describes the decoded node `raw`, whose encoding is `rlp`, with no
    /// nibble selected.
    pub(crate) fn from_raw(
        raw: &RawNode<'_>,
        rlp: &[u8],
        proof_index: usize,
        depth: usize,
        source: PathSource,
    ) -> Self {
        let mut node = Self {
            proof_index,
            depth,
            source,
            hash: keccak256(rlp),
            rlp: rlp.to_vec(),
            kind: crate::NodeKind::Bucket,
            compressed_path: Vec::new(),
            selected_nibble: None,
            children: Vec::new(),
            weight: None,
            entries: Vec::new(),
            value_bytes: 0,
        };
        match raw {
            RawNode::Bucket { shared, entries } => {
                node.compressed_path = shared.clone();
                node.entries = entries.iter().map(BucketEntry::from).collect();
                node.value_bytes = entries
                    .iter()
                    .map(|entry| match entry.value {
                        RawValue::Inline(bytes) => bytes.len(),
                        RawValue::Hash(_) => 0,
                    })
                    .sum();
            }
            RawNode::Extension { path, child } => {
                node.kind = crate::NodeKind::Extension;
                node.compressed_path = path.clone();
                node.children = vec![(*child).into()];
            }
            RawNode::Branch { children, weight } => {
                node.kind = crate::NodeKind::Branch;
                node.children = children.iter().copied().map(PathChild::from).collect();
                node.weight = Some(*weight);
            }
        }
        node
    }
}

/// The reason a successfully verified path terminates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathTerminal {
    Inclusion,
    EmptyRoot,
    /// The path ends at the bucket the key belongs to, and no entry of it
    /// is the key.
    NotInBucket,
    DivergentExtension,
    EmptyBranchSlot,
    /// The key ends at a branch: it is a strict prefix of stored keys, and
    /// branches hold no values.
    KeyEndsAtBranch,
}

/// A successful point proof. No trace is returned on any verification failure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedPath {
    pub nodes: Vec<PathNode>,
    pub terminal: PathTerminal,
}

/// Strictly verify and describe the exact witness using the same walker as
/// [`walk`]. Callers bound key lengths and witness bytes before requesting a
/// trace; each trace node copies one visited node and its child references.
pub fn inspect_path<N: AsRef<[u8]>>(
    root: ObjectId,
    key: &[u8],
    nodes: &[N],
) -> Result<(Option<Vec<u8>>, VerifiedPath), ProofError> {
    let mut trace = VerifiedPath {
        nodes: Vec::new(),
        terminal: PathTerminal::EmptyRoot,
    };
    let value = walk_inner(root, key, nodes, Some(&mut trace))?;
    Ok((value, trace))
}

/// Verifies a point proof for `key` against a trusted `root`.
///
/// Returns `Ok(Some(value))` for inclusion (the value bytes, as
/// [`TrieValue::encode`] produced them) and `Ok(None)` for absence. The
/// rules, all enforced:
///
/// - the empty map: `root == EMPTY_ROOT_HASH` and no items, which proves
///   absence; items with the empty root are [`ProofError::NodesForEmptyRoot`];
/// - `keccak256(nodes[0]) == root`, whatever the node's length;
/// - every later node is at least 32 bytes and hashes to the 33-byte hash
///   reference the walk reached along `key`'s nibbles; inline children are
///   decoded in place and never supplied separately;
/// - the terminal node is a bucket (inclusion when one of its entries is
///   the key, absence otherwise), an extension that diverges from the key,
///   a branch whose slot for the next nibble is empty, or a branch the key
///   ends at (absence); nothing may follow it, except, for an included
///   value held by hash, exactly one item: the value object, which must
///   hash to the bucket's reference and be an RLP string of more than
///   [`INLINE_VALUE_MAX`](crate::INLINE_VALUE_MAX) bytes;
/// - a hash reference reached with key nibbles left, or an included value
///   held by hash, with no next item is [`ProofError::Incomplete`], never
///   absence;
/// - every node decodes strictly (see [`NodeKind`](crate::NodeKind)): no
///   branch with fewer than two children or a weight at or under
///   [`BUCKET_WEIGHT`](crate::BUCKET_WEIGHT), an extension's child a
///   branch, a bucket's entries in ascending, prefix-free order below the
///   longest shared path, every bucket key ending on a byte boundary, a
///   bucket of several entries weighing at most the bound at its depth, and
///   every node weighing less than the branch above it.
///
/// It never panics, whatever the input. Its work is bounded by the key and
/// the proof bytes; the caller bounds both.
///
/// Since branches hold no values, any byte string can be queried: a key
/// that ends inside the trie's paths, or extends a stored key, is proven
/// absent. A verifier composing proofs encodes the key itself (with
/// [`TrieKey::encode`](crate::TrieKey::encode)) before calling `walk`.
pub fn walk<N: AsRef<[u8]>>(
    root: ObjectId,
    key: &[u8],
    nodes: &[N],
) -> Result<Option<Vec<u8>>, ProofError> {
    walk_inner(root, key, nodes, None)
}

fn walk_inner<N: AsRef<[u8]>>(
    root: ObjectId,
    key: &[u8],
    nodes: &[N],
    mut trace: Option<&mut VerifiedPath>,
) -> Result<Option<Vec<u8>>, ProofError> {
    if root == EMPTY_ROOT_HASH {
        return if nodes.is_empty() {
            Ok(None)
        } else {
            Err(ProofError::NodesForEmptyRoot)
        };
    }
    let first = nodes
        .first()
        .ok_or(ProofError::Incomplete { index: 0 })?
        .as_ref();
    if keccak256(first) != root {
        return Err(ProofError::RootMismatch);
    }
    let key = nibbles::unpack(key);
    let finish = |index: usize, value: Option<Vec<u8>>| {
        if index + 1 == nodes.len() {
            Ok(value)
        } else {
            Err(ProofError::TrailingNodes { index: index + 1 })
        }
    };
    let mut index = 0;
    let mut current = first;
    let mut position = 0;
    let mut below_extension = false;
    // The weight of the closest branch above: every node weighs less.
    let mut parent_weight: Option<u64> = None;
    let mut source = PathSource::Root;
    loop {
        let invalid = move |reason| ProofError::InvalidNode { index, reason };
        let rest = &key[position..];
        let raw = decode_raw(current).map_err(invalid)?;
        if let Some(trace) = trace.as_deref_mut() {
            let mut node = PathNode::from_raw(&raw, current, index, position, source);
            if node.kind == crate::NodeKind::Branch {
                node.selected_nibble = rest.first().copied();
            }
            trace.nodes.push(node);
        }
        let child = match raw {
            RawNode::Bucket { shared, entries } => {
                if below_extension {
                    return Err(invalid("extension child is not a branch"));
                }
                // Keys of any length can be queried, so no key bound applies.
                let weight = check_bucket_at(
                    position,
                    usize::MAX,
                    shared.len(),
                    entries
                        .iter()
                        .map(|entry| (entry.rest.len(), entry.value.stored_len())),
                )
                .map_err(invalid)?;
                if parent_weight.is_some_and(|parent| weight >= parent) {
                    return Err(invalid("node weighs no less than its parent branch"));
                }
                let found = rest.strip_prefix(shared.as_slice()).and_then(|tail| {
                    entries
                        .binary_search_by(|entry| entry.rest.as_slice().cmp(tail))
                        .ok()
                });
                let Some(found) = found else {
                    if let Some(trace) = trace.as_deref_mut() {
                        trace.terminal = PathTerminal::NotInBucket;
                    }
                    return finish(index, None);
                };
                if let Some(trace) = trace.as_deref_mut() {
                    trace.terminal = PathTerminal::Inclusion;
                }
                return match entries[found].value {
                    RawValue::Inline(value) => finish(index, Some(value.to_vec())),
                    RawValue::Hash(hash) => {
                        let index = index + 1;
                        let object = nodes
                            .get(index)
                            .ok_or(ProofError::Incomplete { index })?
                            .as_ref();
                        if keccak256(object) != hash {
                            return Err(ProofError::HashMismatch { index });
                        }
                        let value = decode_value_object(object)
                            .map_err(|reason| ProofError::InvalidNode { index, reason })?;
                        finish(index, Some(value.to_vec()))
                    }
                };
            }
            RawNode::Extension { path, child } => {
                if below_extension {
                    return Err(invalid("extension child is not a branch"));
                }
                if !rest.starts_with(&path) {
                    if let Some(trace) = trace.as_deref_mut() {
                        trace.terminal = PathTerminal::DivergentExtension;
                    }
                    return finish(index, None);
                }
                position += path.len();
                below_extension = true;
                child
            }
            RawNode::Branch { children, weight } => {
                below_extension = false;
                if parent_weight.is_some_and(|parent| weight >= parent) {
                    return Err(invalid("node weighs no less than its parent branch"));
                }
                parent_weight = Some(weight);
                let Some(&nibble) = rest.first() else {
                    if let Some(trace) = trace.as_deref_mut() {
                        trace.terminal = PathTerminal::KeyEndsAtBranch;
                    }
                    return finish(index, None);
                };
                let child = children[usize::from(nibble)];
                if child == RawChild::Empty {
                    if let Some(trace) = trace.as_deref_mut() {
                        trace.terminal = PathTerminal::EmptyBranchSlot;
                    }
                    return finish(index, None);
                }
                position += 1;
                child
            }
        };
        current = match child {
            RawChild::Inline(bytes) => {
                source = PathSource::Inline;
                bytes
            }
            RawChild::Hash(hash) => {
                source = PathSource::Hash;
                index += 1;
                let node = nodes
                    .get(index)
                    .ok_or(ProofError::Incomplete { index })?
                    .as_ref();
                if node.len() < 32 {
                    return Err(ProofError::InvalidNode {
                        index,
                        reason: "hash-referenced node shorter than 32 bytes",
                    });
                }
                if keccak256(node) != hash {
                    return Err(ProofError::HashMismatch { index });
                }
                node
            }
            RawChild::Empty => return Err(invalid("extension without a child")),
        };
    }
}
