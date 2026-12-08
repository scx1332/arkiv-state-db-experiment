//! The persistent Merkle Patricia map with leaf buckets.

use std::{fmt, marker::PhantomData, sync::Arc};

use alloy_primitives::keccak256;
use alloy_trie::EMPTY_ROOT_HASH;

use crate::{
    KeyRange, Link, Locator, NodeBox, NodeKind, NodeLoader, ObjectId, StoredRef, TrieError,
    TrieKey, TrieValue,
    nibbles::{self, common_prefix, join},
    node::{BUCKET_WEIGHT, Entry, Held, Node, check_bucket_at, entry_weight},
    proof::ProofIter,
    range::{Range, RevRange},
    stage::{
        NestedStageVisitor, ObjectSink, StageBudget, StageError, TryObjectSink, preflight_link,
        stage_link, try_stage_link,
    },
};

/// Node visits of one or more map operations.
///
/// `nodes` follows the engine's visit semantics: every node an operation
/// examines counts once per operation, whether it was already in memory or
/// had to be loaded, and inline children count like any other node; so
/// does every value held by hash that the operation reads. A lookup counts
/// the nodes on the key's path down to its bucket (and the value, when held
/// by hash); an insert counts the same path, the branch below an extension
/// the new key leaves (whose weight the new branch needs) and the replaced
/// value when held by hash; a removal counts the path, the removed value
/// when held by hash, and the siblings it examines when a branch collapses
/// or merges; an iterator counts its seek path, every node it steps into
/// and every value held by hash it yields. Nodes an update creates are not
/// visits. `nodes` therefore depends only on the map's contents and the
/// operation, never on cache warmth or on which nodes a handle holds in
/// memory.
///
/// `loads` counts the stored links and value objects an operation followed
/// through its loader (cache hits in the loader included). It depends on
/// what the handle already holds in memory and is physical instrumentation
/// only.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Probe {
    /// Nodes (and values held by hash) examined.
    pub nodes: u64,
    /// Stored links and value objects followed through the loader.
    pub loads: u64,
}

impl Probe {
    /// Creates a zeroed probe.
    pub const fn new() -> Self {
        Self { nodes: 0, loads: 0 }
    }
}

/// How the node behind a link is reached; decides the shape checks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Role {
    /// A map root: stored by hash whatever its size.
    Root,
    /// A branch child: any node type.
    Child,
    /// An extension's child: always a branch.
    ExtensionChild,
}

/// Returns the node behind `link`, counting the visit; `None` if empty.
///
/// A stored node is loaded (and verified) through `loader`. A stored node
/// that is not a root must be at least 32 bytes, since a shorter one would
/// have been inlined into its parent, and an extension's child must be a
/// branch; either violation is [`TrieError::Inconsistent`].
pub(crate) fn resolve<V, L>(
    link: &Link<V>,
    role: Role,
    loader: &L,
    probe: &mut Probe,
) -> Result<Option<Arc<NodeBox<V>>>, L::Error>
where
    V: TrieValue,
    L: NodeLoader<V> + ?Sized,
{
    let node = match link {
        Link::Empty => return Ok(None),
        Link::Mem(node) => Arc::clone(node),
        Link::Stored(at) => {
            at.located()?;
            probe.loads += 1;
            let node = loader.load(at)?;
            if role != Role::Root && !node.reference().is_hash() {
                return Err(
                    TrieError::inconsistent("hash-referenced node shorter than 32 bytes").into(),
                );
            }
            node
        }
    };
    probe.nodes += 1;
    if role == Role::ExtensionChild && node.kind() != NodeKind::Branch {
        return Err(TrieError::inconsistent("extension child is not a branch").into());
    }
    Ok(Some(node))
}

/// Returns the value an entry holds, counting a value held by hash as a
/// visit and loading it when it is a committed object.
pub(crate) fn read_value<V, L>(held: &Held<V>, loader: &L, probe: &mut Probe) -> Result<V, L::Error>
where
    V: TrieValue,
    L: NodeLoader<V> + ?Sized,
{
    match held {
        Held::Inline { value, .. } => Ok(value.clone()),
        Held::Object(object) => {
            probe.nodes += 1;
            Ok(object.value.clone())
        }
        Held::Stored(at) => {
            probe.nodes += 1;
            at.located()?;
            probe.loads += 1;
            loader.load_value(at)
        }
    }
}

/// Checks a bucket whose position is `depth` nibbles below the root: every
/// key ends on a byte boundary within `max` nibbles (twice the key type's
/// [`TrieKey::MAX_LEN`]) and a bucket of several entries weighs at most
/// [`BUCKET_WEIGHT`]. Returns its weight. The bound comes from the key type,
/// never from a requested key, so an unrelated bucket is not judged by a
/// query's length.
pub(crate) fn check_bucket<V: TrieValue>(
    depth: usize,
    max: usize,
    shared: &[u8],
    entries: &[Entry<V>],
) -> Result<u64, TrieError> {
    check_bucket_at(
        depth,
        max,
        shared.len(),
        entries
            .iter()
            .map(|entry| (entry.rest.len(), entry.value.stored_len())),
    )
    .map_err(TrieError::inconsistent)
}

/// Checks that an inner node (a branch at `end`, or an extension ending at
/// `end`) leaves room for at least one more nibble below the key bound.
pub(crate) fn check_inner_end(end: usize, max: usize) -> Result<(), TrieError> {
    if end < max {
        Ok(())
    } else {
        Err(TrieError::inconsistent(
            "inner node reaches the key length bound",
        ))
    }
}

/// The nibble bound of a key type: `2 · K::MAX_LEN`.
pub(crate) const fn max_nibbles<K: TrieKey>() -> usize {
    2 * K::MAX_LEN
}

/// Returns the key's encoding as nibbles.
///
/// # Panics
///
/// Panics if the key type's encoding is longer than `K::MAX_LEN` bytes.
pub(crate) fn key_nibbles<K: TrieKey>(key: &K) -> Vec<u8> {
    let bytes = key.encode();
    assert!(
        bytes.len() <= K::MAX_LEN,
        "TrieKey::encode returned more than MAX_LEN bytes"
    );
    nibbles::unpack(&bytes)
}

/// A persistent hexary Merkle Patricia map with leaf buckets, over bounded,
/// prefix-free, variable-length keys.
///
/// The shape is canonical: the node at a position is decided by the entries
/// below it alone (a bucket when they are one entry or weigh at most
/// [`BUCKET_WEIGHT`], otherwise a branch with an extension above it when the
/// keys share more nibbles), and every update restores that form: a bucket
/// over the weight splits, and a branch at or under it merges its children
/// into one bucket, loading them. The root hash therefore depends only on
/// the key/value set. Since branches hold no values, the key set must be
/// prefix-free (see [`TrieKey`]); keys may otherwise have any length up to
/// `K::MAX_LEN`, and a key path visits at most `2·K::MAX_LEN + 1` nodes.
///
/// A handle is a root [`Link`] and the entry count. Cloning is O(1); an
/// update returns a new handle and shares every node off the updated path
/// with the old one, which stays valid. Operations that may follow a stored
/// link take a [`NodeLoader`] by reference and return its error type.
/// Iteration is in encoded key order, or descending within one prefix
/// ([`MerkleMap::prefix_rev`], [`MerkleMap::range_rev`]).
pub struct MerkleMap<K, V> {
    pub(crate) root: Link<V>,
    len: u64,
    key: PhantomData<fn() -> K>,
}

impl<K, V> Clone for MerkleMap<K, V> {
    fn clone(&self) -> Self {
        Self {
            root: self.root.clone(),
            len: self.len,
            key: PhantomData,
        }
    }
}

impl<K, V> fmt::Debug for MerkleMap<K, V> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MerkleMap")
            .field("root", &self.root)
            .field("len", &self.len)
            .finish()
    }
}

impl<K: TrieKey, V: TrieValue> Default for MerkleMap<K, V> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K: TrieKey, V: TrieValue> MerkleMap<K, V> {
    /// Creates an empty map.
    pub const fn new() -> Self {
        const { assert!(K::MAX_LEN > 0, "TrieKey::MAX_LEN must be at least one byte") };
        Self {
            root: Link::Empty,
            len: 0,
            key: PhantomData,
        }
    }

    /// A handle known by its root hash and entry count alone, as a value's
    /// canonical bytes name a nested map.
    ///
    /// `(EMPTY_ROOT_HASH, 0)` is the empty map; any other pair involving the
    /// empty root or a zero length is [`TrieError::InvalidHandle`]. The root
    /// of a non-empty map has no locator, so the handle cannot be read until
    /// it gets one ([`with_locator`](Self::with_locator)); its root hash and
    /// length are known.
    pub fn from_root(root: ObjectId, len: u64) -> Result<Self, TrieError> {
        Self::from_stored(StoredRef::unlocated(root), len)
    }

    /// Opens a committed map from its root's reference and entry count.
    ///
    /// `(EMPTY_ROOT_HASH, 0)` is the empty map (the locator is then
    /// ignored); any other pair involving the empty root or a zero length
    /// is [`TrieError::InvalidHandle`]. Nothing is read: the root is a
    /// [`Link::Stored`] loaded on first use.
    pub fn from_stored(root: StoredRef, len: u64) -> Result<Self, TrieError> {
        const { assert!(K::MAX_LEN > 0, "TrieKey::MAX_LEN must be at least one byte") };
        match (root.id == EMPTY_ROOT_HASH, len == 0) {
            (true, true) => Ok(Self::new()),
            (false, false) => Ok(Self {
                root: Link::Stored(root),
                len,
                key: PhantomData,
            }),
            _ => Err(TrieError::InvalidHandle { root: root.id, len }),
        }
    }

    /// Gives a handle known by its root hash alone
    /// ([`from_root`](Self::from_root)) the root's locator. An empty map is
    /// returned as it is; a handle whose root is located already, or in
    /// memory, is [`TrieError::Inconsistent`].
    pub fn with_locator(self, locator: Locator) -> Result<Self, TrieError> {
        match self.root {
            Link::Stored(at) if !at.is_located() && locator != crate::UNLOCATED => Ok(Self {
                root: Link::Stored(StoredRef::new(at.id, locator)),
                ..self
            }),
            _ => Err(TrieError::inconsistent(
                "a locator for a map whose root is not known by hash alone",
            )),
        }
    }

    /// The root's reference when it is a committed node not loaded into
    /// this handle; `None` for an empty map and a root in memory.
    pub const fn stored_root(&self) -> Option<StoredRef> {
        match &self.root {
            Link::Stored(at) => Some(*at),
            _ => None,
        }
    }

    /// The number of entries, tracked in the handle.
    pub const fn len(&self) -> u64 {
        self.len
    }

    /// Whether the map has no entries.
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The root link, for inspection.
    pub const fn root_link(&self) -> &Link<V> {
        &self.root
    }

    /// The root hash: keccak256 of the root node's encoding, or
    /// `EMPTY_ROOT_HASH` for the empty map.
    ///
    /// Only nodes and value objects built in memory since the last
    /// computation are encoded and hashed; the result is cached in them. It
    /// never reads the store, because a stored link's hash is its id, so it
    /// cannot fail.
    pub fn root_hash(&self) -> ObjectId {
        match &self.root {
            Link::Empty => EMPTY_ROOT_HASH,
            Link::Stored(at) => at.id,
            Link::Mem(node) => {
                let reference = node.reference();
                reference
                    .as_hash()
                    .unwrap_or_else(|| keccak256(reference.as_slice()))
            }
        }
    }

    /// Whether both handles have the same root hash, hence the same contents.
    ///
    /// A shared root or equal stored ids answer without hashing.
    pub fn same_root(&self, other: &Self) -> bool {
        match (&self.root, &other.root) {
            (Link::Empty, Link::Empty) => true,
            (Link::Mem(left), Link::Mem(right)) if Arc::ptr_eq(left, right) => true,
            (Link::Stored(left), Link::Stored(right)) if left.id == right.id => true,
            _ => self.root_hash() == other.root_hash(),
        }
    }

    /// A handle to the same contents whose root is the [`Link::Stored`]
    /// link at `locator`, which [`stage`](Self::stage) returned for this
    /// map (ignored for an empty map).
    ///
    /// Use it once every object the walk emitted is committed: the new
    /// handle drops this handle's in-memory nodes and loads lazily.
    pub fn to_stored(&self, locator: Option<Locator>) -> Self {
        Self {
            root: match (&self.root, locator) {
                (Link::Empty, _) => Link::Empty,
                (_, Some(locator)) => Link::Stored(StoredRef::new(self.root_hash(), locator)),
                (_, None) => Link::Stored(StoredRef::unlocated(self.root_hash())),
            },
            len: self.len,
            key: PhantomData,
        }
    }

    /// Returns the value stored under `key`.
    pub fn get<L>(&self, key: &K, loader: &L, probe: &mut Probe) -> Result<Option<V>, L::Error>
    where
        L: NodeLoader<V> + ?Sized,
    {
        let key = key_nibbles(key);
        let max = max_nibbles::<K>();
        let mut link = self.root.clone();
        let mut role = Role::Root;
        let mut position = 0;
        loop {
            let Some(node) = resolve(&link, role, loader, probe)? else {
                return Ok(None);
            };
            let rest = &key[position..];
            match &node.node {
                Node::Bucket { shared, entries } => {
                    check_bucket(position, max, shared, entries)?;
                    let Some(tail) = rest.strip_prefix(&**shared) else {
                        return Ok(None);
                    };
                    return match entries.binary_search_by(|entry| (*entry.rest).cmp(tail)) {
                        Ok(index) => Ok(Some(read_value(&entries[index].value, loader, probe)?)),
                        Err(_) => Ok(None),
                    };
                }
                Node::Extension { path, child } => {
                    check_inner_end(position + path.len(), max)?;
                    if !rest.starts_with(path) {
                        return Ok(None);
                    }
                    position += path.len();
                    link = child.clone();
                    role = Role::ExtensionChild;
                }
                Node::Branch { children, .. } => {
                    check_inner_end(position, max)?;
                    // A key ending at a branch is a strict prefix of stored
                    // keys; branches hold no values, so it is absent.
                    let Some(&nibble) = rest.first() else {
                        return Ok(None);
                    };
                    link = children[usize::from(nibble)].clone();
                    position += 1;
                    role = Role::Child;
                }
            }
        }
    }

    /// Returns a new version with `key` bound to `value`, plus the value it
    /// replaced. This handle is unchanged.
    ///
    /// A value whose encoding is empty is rejected with
    /// [`TrieError::EmptyValue`] before anything is visited or read; the
    /// check is [`TrieValue::encoded_len`], which by default encodes the
    /// value once. A replaced value held by hash is read (one more visit).
    pub fn insert<L>(
        &self,
        key: &K,
        value: V,
        loader: &L,
        probe: &mut Probe,
    ) -> Result<(Self, Option<V>), L::Error>
    where
        L: NodeLoader<V> + ?Sized,
    {
        let value = Held::new(value)?;
        let (map, _, previous) = self.inserted(key, value, true, loader, probe)?;
        Ok((map, previous))
    }

    /// Returns a new version with `key` bound to `value`, and whether `key`
    /// was bound before. Like [`insert`](Self::insert), except that the
    /// value it replaces is not read: a replaced value held by hash costs no
    /// visit and no load.
    pub fn put<L>(
        &self,
        key: &K,
        value: V,
        loader: &L,
        probe: &mut Probe,
    ) -> Result<(Self, bool), L::Error>
    where
        L: NodeLoader<V> + ?Sized,
    {
        let value = Held::new(value)?;
        let (map, found, _) = self.inserted(key, value, false, loader, probe)?;
        Ok((map, found))
    }

    fn inserted<L>(
        &self,
        key: &K,
        value: Held<V>,
        read: bool,
        loader: &L,
        probe: &mut Probe,
    ) -> Result<(Self, bool, Option<V>), L::Error>
    where
        L: NodeLoader<V> + ?Sized,
    {
        let key = key_nibbles(key);
        let at = At {
            depth: 0,
            max: max_nibbles::<K>(),
        };
        let change = update_at(
            &self.root,
            at,
            &key,
            &Op::Insert { value, read },
            loader,
            probe,
        )?
        .ok_or(TrieError::inconsistent("an insert changed nothing"))?;
        let root = change
            .node
            .ok_or(TrieError::inconsistent("an insert emptied the map"))?;
        let len = if change.found {
            self.len
        } else {
            self.len
                .checked_add(1)
                .ok_or(TrieError::inconsistent("entry count overflow"))?
        };
        Ok((
            Self {
                root: Link::Mem(root),
                len,
                key: PhantomData,
            },
            change.found,
            change.previous,
        ))
    }

    /// Returns a new version without `key`, plus the value it held.
    ///
    /// Removing an absent key returns a handle sharing this root. A branch
    /// left with a single child collapses into its parent's path, and a
    /// branch left at or under [`BUCKET_WEIGHT`] merges its children into
    /// one bucket; the siblings either needs are loaded when stored. A
    /// removed value held by hash is read (one more visit).
    pub fn remove<L>(
        &self,
        key: &K,
        loader: &L,
        probe: &mut Probe,
    ) -> Result<(Self, Option<V>), L::Error>
    where
        L: NodeLoader<V> + ?Sized,
    {
        let (map, _, previous) = self.removed(key, true, loader, probe)?;
        Ok((map, previous))
    }

    /// Returns a new version without `key`, and whether `key` was bound.
    /// Like [`remove`](Self::remove), except that the removed value is not
    /// read: a removed value held by hash costs no visit and no load.
    pub fn delete<L>(
        &self,
        key: &K,
        loader: &L,
        probe: &mut Probe,
    ) -> Result<(Self, bool), L::Error>
    where
        L: NodeLoader<V> + ?Sized,
    {
        let (map, found, _) = self.removed(key, false, loader, probe)?;
        Ok((map, found))
    }

    fn removed<L>(
        &self,
        key: &K,
        read: bool,
        loader: &L,
        probe: &mut Probe,
    ) -> Result<(Self, bool, Option<V>), L::Error>
    where
        L: NodeLoader<V> + ?Sized,
    {
        let key = key_nibbles(key);
        let at = At {
            depth: 0,
            max: max_nibbles::<K>(),
        };
        let Some(change) = update_at(&self.root, at, &key, &Op::Remove { read }, loader, probe)?
        else {
            return Ok((self.clone(), false, None));
        };
        if read && change.previous.is_none() {
            return Err(TrieError::inconsistent("a removal found no value").into());
        }
        let len = self
            .len
            .checked_sub(1)
            .ok_or(TrieError::inconsistent("entry count below the entries"))?;
        let root = change.node.map_or(Link::Empty, Link::Mem);
        if root.is_empty() != (len == 0) {
            return Err(TrieError::inconsistent("entry count disagrees with the trie").into());
        }
        Ok((
            Self {
                root,
                len,
                key: PhantomData,
            },
            true,
            change.previous,
        ))
    }

    /// Iterates lazily, in encoded key order, over entries with keys at
    /// least `lower`.
    ///
    /// Nothing is visited until the first call to `next`. Each item is a
    /// `Result`; after an error the iterator ends.
    pub fn range_from<'l, L>(&self, lower: &K, loader: &'l L) -> Range<'l, K, V, L>
    where
        L: NodeLoader<V> + ?Sized,
    {
        Range::new(self.root.clone(), Some(key_nibbles(lower)), loader)
    }

    /// Iterates lazily, in encoded key order, over entries whose encoded
    /// keys are at least the raw byte string `lower`, which need not be the
    /// encoding of a key (any seek position works).
    pub fn range_from_encoded<'l, L>(&self, lower: &[u8], loader: &'l L) -> Range<'l, K, V, L>
    where
        L: NodeLoader<V> + ?Sized,
    {
        Range::new(self.root.clone(), Some(nibbles::unpack(lower)), loader)
    }

    /// Iterates lazily, in descending encoded key order, over the entries
    /// whose encoded keys start with the raw byte string `prefix` (every
    /// entry for an empty one), which need not be the encoding of a key.
    ///
    /// Nothing is visited until the first call to `next`, which descends
    /// along the prefix. Each item is a `Result`; after an error the
    /// iterator ends.
    pub fn prefix_rev<'l, L>(&self, prefix: &[u8], loader: &'l L) -> RevRange<'l, K, V, L>
    where
        L: NodeLoader<V> + ?Sized,
    {
        RevRange::new(self.root.clone(), nibbles::unpack(prefix), None, loader)
    }

    /// Iterates lazily, in descending encoded key order, over the entries
    /// whose encoded keys start with the raw byte string `prefix` and are
    /// at most the raw byte string `upper`; neither need be the encoding of
    /// a key. The walk starts at the last such key, so the entries above
    /// `upper` are never visited.
    ///
    /// Nothing is visited until the first call to `next`, which descends
    /// along `upper` when it starts with `prefix`, along `prefix` (as
    /// [`prefix_rev`](Self::prefix_rev)) when `upper` is above every key
    /// that starts with it, and not at all when it is below them. Each item
    /// is a `Result`; after an error the iterator ends.
    pub fn range_rev<'l, L>(
        &self,
        prefix: &[u8],
        upper: &[u8],
        loader: &'l L,
    ) -> RevRange<'l, K, V, L>
    where
        L: NodeLoader<V> + ?Sized,
    {
        let prefix_nibbles = nibbles::unpack(prefix);
        if upper.starts_with(prefix) {
            let upper = Some(nibbles::unpack(upper));
            RevRange::new(self.root.clone(), prefix_nibbles, upper, loader)
        } else if upper > prefix {
            RevRange::new(self.root.clone(), prefix_nibbles, None, loader)
        } else {
            RevRange::new(Link::Empty, prefix_nibbles, None, loader)
        }
    }

    /// Iterates lazily over all entries in encoded key order.
    pub fn iter<'l, L>(&self, loader: &'l L) -> Range<'l, K, V, L>
    where
        L: NodeLoader<V> + ?Sized,
    {
        Range::new(self.root.clone(), None, loader)
    }

    /// Emits, lazily, the proof items for `key`: the root node, then every
    /// hash-referenced node on the key's path, in path order, and, when the
    /// key is present and its value is held by hash, the value object.
    ///
    /// Inline nodes are part of their parent's bytes and are never emitted
    /// on their own. The path is the same for a present and an absent key:
    /// it ends at the bucket the key belongs to (which holds it or not), at
    /// the extension that diverges from the key, or at the branch whose slot
    /// for the key is empty. The empty map has an empty proof. Verify with
    /// [`walk`](crate::walk).
    pub fn proof<'l, L>(&self, key: &K, loader: &'l L) -> ProofIter<'l, V, L>
    where
        L: NodeLoader<V> + ?Sized,
    {
        ProofIter::new(
            self.root.clone(),
            key_nibbles(key),
            max_nibbles::<K>(),
            loader,
        )
    }

    /// Emits a complete interval witness, opening only the subtrees whose
    /// key prefix can intersect `range`: every node that can hold a key of
    /// the interval, buckets whole, each followed by the value objects of
    /// its entries in the interval whose values are held by hash. Bounds are
    /// raw encoded byte strings (inclusive, exclusive or unbounded) and need
    /// not be encodings of keys. Verify with
    /// [`walk_interval`](crate::walk_interval), passing `K::MAX_LEN` as the
    /// key bound.
    pub fn interval_proof<'l, L>(
        &self,
        range: &KeyRange,
        loader: &'l L,
    ) -> crate::IntervalProofIter<'l, V, L>
    where
        L: NodeLoader<V> + ?Sized,
    {
        crate::IntervalProofIter::new(self.root.clone(), range, K::MAX_LEN, loader)
    }

    /// Collects [`proof`](Self::proof) into a vector, adding its visits to `probe`.
    pub fn prove<L>(&self, key: &K, loader: &L, probe: &mut Probe) -> Result<Vec<Vec<u8>>, L::Error>
    where
        L: NodeLoader<V> + ?Sized,
    {
        let mut proof = self.proof(key, loader);
        let nodes = proof.by_ref().collect::<Result<Vec<_>, _>>();
        let visits = proof.probe();
        probe.nodes += visits.nodes;
        probe.loads += visits.loads;
        nodes
    }

    /// Stages this map's new objects into `sink`, children before parents,
    /// and, through [`TrieValue::stage_nested`], the new nodes of maps
    /// nested in the values of new buckets. Returns the root's locator
    /// (`None` for an empty map).
    ///
    /// Emits the root (whatever its size), every other node of 32 bytes or
    /// more that an update built in memory, and every value object an update
    /// built, each with the locators of what it references; stops at stored
    /// links and at nodes decoded from the store (`from_store`), reporting
    /// them to the sink as kept; never emits an inline node. A node held in
    /// two places is emitted twice. Hashes whatever is not hashed yet; reads
    /// nothing.
    ///
    /// # Panics
    ///
    /// If a new object references a value decoded from canonical bytes
    /// alone (no locators), or a value's staging hook disagrees with its
    /// nested-root count; [`try_stage_with`](Self::try_stage_with) reports
    /// both as errors.
    pub fn stage(&self, sink: &mut dyn ObjectSink) -> Option<Locator> {
        stage_link(&self.root, sink, &mut |value, sink, locators| {
            value.stage_nested(sink, locators)
        })
    }

    /// Stages like [`stage`](Self::stage), but hands every value of a new
    /// bucket to `nested` instead of [`TrieValue::stage_nested`]; `nested`
    /// appends the locators of the value's nested roots.
    ///
    /// For values whose nested maps belong to another object space: the
    /// caller stages them into that space's sink.
    pub fn stage_with(
        &self,
        sink: &mut dyn ObjectSink,
        nested: &mut dyn FnMut(&V, &mut Vec<Locator>),
    ) -> Option<Locator> {
        stage_link(&self.root, sink, &mut |value, _, locators| {
            nested(value, locators)
        })
    }

    /// Checks new nodes' and new value objects' full encoded-size bounds
    /// without encoding, hashing or reading storage. Even a new node with an
    /// already cached hash is checked.
    ///
    /// `value_size` must return a checked upper bound on `TrieValue::encode`'s
    /// output length without calling that encoder. It must also synchronously
    /// preflight every nested map using this same `budget`. This walk adds
    /// compact-path, RLP-list/string and child-reference framing. Bounds can
    /// conservatively reject a fitting node (notably one-byte values); accepted
    /// objects cannot exceed the ceiling when the callback's bounds are correct.
    ///
    /// Preflight all maps before calling any root/hash/staging method: encoding
    /// a parent bucket can indirectly hash its nested maps. A fresh budget with
    /// the same limit is then used for [`try_stage_with`](Self::try_stage_with).
    pub fn preflight_with<E: From<StageError>>(
        &self,
        max_object_bytes: usize,
        budget: &mut StageBudget,
        value_size: &mut dyn FnMut(&V, &mut StageBudget) -> Result<usize, E>,
    ) -> Result<(), E> {
        preflight_link(&self.root, max_object_bytes, budget, value_size).map(|_| ())
    }

    /// Stages preflighted new objects with immediate error propagation, and
    /// returns the root's locator (`None` for an empty map).
    ///
    /// Run [`preflight_with`](Self::preflight_with) for the complete reachable
    /// graph first: computing a parent reference hashes its new descendants
    /// before this walk visits them. The sink bounds retained objects/bytes
    /// and hands out locators; `budget` bounds visits, shared with
    /// synchronous nested-map callbacks, which stage a value's nested maps
    /// and append their roots' locators. Neither the sink nor callback is
    /// called after an error. This does not use the infallible
    /// [`TrieValue::stage_nested`] hook; the callback routes every nested map.
    pub fn try_stage_with<S: TryObjectSink + ?Sized>(
        &self,
        sink: &mut S,
        budget: &mut StageBudget,
        nested: &mut NestedStageVisitor<'_, V, S>,
    ) -> Result<Option<Locator>, S::Error> {
        try_stage_link(&self.root, true, sink, budget, nested)
    }
}

/// Where an update stands: the depth of the node in nibbles and the key
/// type's nibble bound.
#[derive(Clone, Copy)]
struct At {
    depth: usize,
    max: usize,
}

impl At {
    const fn below(self, nibbles: usize) -> Self {
        Self {
            depth: self.depth + nibbles,
            max: self.max,
        }
    }
}

/// What an update does at the bottom of its path, and whether it reads the
/// value it replaces or removes.
enum Op<V> {
    Insert { value: Held<V>, read: bool },
    Remove { read: bool },
}

/// The new node at a position after an update below it.
struct Change<V> {
    /// The canonical node for the new entries; `None` if none are left.
    node: Option<Arc<NodeBox<V>>>,
    /// The weight of the entries below the position before the update.
    before: u64,
    /// The weight after.
    after: u64,
    /// Whether the key was present (replaced or removed).
    found: bool,
    /// The value the update replaced or removed, when the operation reads it.
    previous: Option<V>,
}

/// An entry being rearranged: its key below the position the rearrangement
/// started at, its value and its weight.
pub(crate) struct Item<V> {
    pub(crate) rest: Vec<u8>,
    pub(crate) value: Held<V>,
    pub(crate) weight: u64,
}

impl<V: TrieValue> Item<V> {
    fn new(depth: usize, rest: Vec<u8>, value: Held<V>) -> Self {
        let weight = entry_weight(depth + rest.len(), value.stored_len());
        Self {
            rest,
            value,
            weight,
        }
    }
}

/// The canonical node of sorted, prefix-free `items` whose keys share their
/// first `offset` nibbles below the items' common position, with its
/// weight; `None` for no items. This is the shape rule: one entry, or
/// entries weighing at most [`BUCKET_WEIGHT`], are a bucket over their
/// longest common prefix; otherwise the node is a branch at the first
/// nibble where the keys differ, below an extension over the nibbles they
/// share, and each child is decided the same way.
pub(crate) fn build<V: TrieValue>(
    items: &[Item<V>],
    offset: usize,
) -> Option<(Arc<NodeBox<V>>, u64)> {
    let (first, last) = (items.first()?, items.last()?);
    let weight: u64 = items.iter().map(|item| item.weight).sum();
    let shared = common_prefix(&first.rest[offset..], &last.rest[offset..]);
    let at = offset + shared;
    let path = &first.rest[offset..at];
    if items.len() == 1 || weight <= BUCKET_WEIGHT {
        let entries = items
            .iter()
            .map(|item| Entry {
                rest: item.rest[at..].into(),
                value: item.value.clone(),
            })
            .collect();
        return Some((
            NodeBox::new(Node::Bucket {
                shared: path.into(),
                entries,
            }),
            weight,
        ));
    }
    let mut children: [Link<V>; 16] = std::array::from_fn(|_| Link::Empty);
    let mut start = 0;
    while let Some(item) = items.get(start) {
        // Prefix-free keys that differ at `at` all have a nibble there.
        let nibble = item.rest[at];
        let end = start + items[start..].partition_point(|item| item.rest[at] == nibble);
        let (child, _) = build(&items[start..end], at + 1)?;
        children[usize::from(nibble)] = Link::Mem(child);
        start = end;
    }
    let branch = NodeBox::new(Node::Branch {
        children: Box::new(children),
        weight,
    });
    Some((above(path, branch), weight))
}

/// A bucket of one entry: its whole remaining key is the shared path.
fn single<V>(rest: &[u8], value: Held<V>) -> Arc<NodeBox<V>> {
    NodeBox::new(Node::Bucket {
        shared: rest.into(),
        entries: Box::new([Entry {
            rest: Box::new([]),
            value,
        }]),
    })
}

/// A branch holding exactly two children in distinct slots.
fn branch_of_two<V>(first: (u8, Link<V>), second: (u8, Link<V>), weight: u64) -> Arc<NodeBox<V>> {
    let mut children: [Link<V>; 16] = std::array::from_fn(|_| Link::Empty);
    children[usize::from(first.0)] = first.1;
    children[usize::from(second.0)] = second.1;
    NodeBox::new(Node::Branch {
        children: Box::new(children),
        weight,
    })
}

/// `branch`, preceded by an extension over `prefix` when that is nonempty.
fn above<V>(prefix: &[u8], branch: Arc<NodeBox<V>>) -> Arc<NodeBox<V>> {
    if prefix.is_empty() {
        branch
    } else {
        NodeBox::new(Node::Extension {
            path: prefix.into(),
            child: Link::Mem(branch),
        })
    }
}

/// Puts `prefix` in front of `node`, reached through `link`: a bucket or an
/// extension absorbs the prefix into its path; a branch gets an extension
/// over `prefix` that keeps `link` as it was (stored or in memory).
fn prefixed<V: Clone>(prefix: &[u8], link: &Link<V>, node: &NodeBox<V>) -> Arc<NodeBox<V>> {
    match &node.node {
        Node::Bucket { shared, entries } => NodeBox::new(Node::Bucket {
            shared: join(prefix, shared),
            entries: entries.clone(),
        }),
        Node::Extension { path, child } => NodeBox::new(Node::Extension {
            path: join(prefix, path),
            child: child.clone(),
        }),
        Node::Branch { .. } => NodeBox::new(Node::Extension {
            path: prefix.into(),
            child: link.clone(),
        }),
    }
}

/// A node the update descended through, rebuilt on the way back up.
enum Step<V> {
    /// An extension over `path`; the update continued below it.
    Extension { path: Box<[u8]> },
    /// A branch at `at` of weight `weight`; the update continued in `slot`.
    Branch {
        node: Arc<NodeBox<V>>,
        at: At,
        slot: usize,
        weight: u64,
    },
}

/// Applies `op` to the key whose nibbles are `key`, in the map behind
/// `root`. Returns the canonical root node of the map's new entries, or
/// `None` when nothing changed (a removal of an absent key).
///
/// The walk descends iteratively to the bucket the key belongs to (or to
/// where it leaves the trie), decides the new node there, then rebuilds the
/// path bottom-up: an extension puts its path in front of the node below,
/// a branch takes the new child and weight and collapses or merges where
/// the shape rule says so. Its stack is the path, not the call stack.
fn update_at<V, L>(
    root: &Link<V>,
    at: At,
    key: &[u8],
    op: &Op<V>,
    loader: &L,
    probe: &mut Probe,
) -> Result<Option<Change<V>>, L::Error>
where
    V: TrieValue,
    L: NodeLoader<V> + ?Sized,
{
    let mut steps: Vec<Step<V>> = Vec::new();
    let mut link = root.clone();
    let mut role = Role::Root;
    let mut at = at;
    let bottom = loop {
        let rest = &key[at.depth..];
        let Some(node) = resolve(&link, role, loader, probe)? else {
            break match op {
                Op::Remove { .. } => None,
                Op::Insert { value, .. } => Some(Change {
                    node: Some(single(rest, value.clone())),
                    before: 0,
                    after: entry_weight(at.depth + rest.len(), value.stored_len()),
                    found: false,
                    previous: None,
                }),
            };
        };
        match &node.node {
            Node::Bucket { shared, entries } => {
                break update_bucket(at, shared, entries, rest, op, loader, probe)?;
            }
            Node::Extension { path, child } => {
                check_inner_end(at.depth + path.len(), at.max)?;
                if rest.starts_with(path) {
                    steps.push(Step::Extension { path: path.clone() });
                    at = at.below(path.len());
                    link = child.clone();
                    role = Role::ExtensionChild;
                    continue;
                }
                break leave_extension(at, path, child, rest, op, loader, probe)?;
            }
            Node::Branch { children, weight } => {
                check_inner_end(at.depth, at.max)?;
                // A key ending at a branch is a prefix of the keys below it:
                // never stored, and not insertable.
                let Some(&nibble) = rest.first() else {
                    break match op {
                        Op::Remove { .. } => None,
                        Op::Insert { .. } => return Err(TrieError::KeyNotPrefixFree.into()),
                    };
                };
                let slot = usize::from(nibble);
                link = children[slot].clone();
                steps.push(Step::Branch {
                    node: Arc::clone(&node),
                    at,
                    slot,
                    weight: *weight,
                });
                at = at.below(1);
                role = Role::Child;
            }
        }
    };
    let Some(mut change) = bottom else {
        return Ok(None);
    };
    while let Some(step) = steps.pop() {
        change = match step {
            Step::Extension { path } => {
                let child = change
                    .node
                    .ok_or(TrieError::inconsistent("extension over an emptied branch"))?;
                Change {
                    node: Some(prefixed(&path, &Link::Mem(Arc::clone(&child)), &child)),
                    ..change
                }
            }
            Step::Branch {
                node,
                at,
                slot,
                weight,
            } => {
                let Node::Branch { children, .. } = &node.node else {
                    return Err(TrieError::inconsistent("a branch step is not a branch").into());
                };
                // The other children keep their weight; a branch has at
                // least two, so the updated one weighed less than the branch.
                let after = weight
                    .checked_sub(change.before)
                    .filter(|others| *others > 0)
                    .and_then(|others| others.checked_add(change.after))
                    .ok_or(TrieError::inconsistent(
                        "branch weight not above its child's",
                    ))?;
                let mut children = children.clone();
                children[slot] = change.node.map_or(Link::Empty, Link::Mem);
                Change {
                    node: Some(normalize_branch(at, children, slot, after, loader, probe)?),
                    before: weight,
                    after,
                    found: change.found,
                    previous: change.previous,
                }
            }
        };
    }
    Ok(Some(change))
}

/// The bottom of an update in a bucket at `at`: the canonical node of the
/// bucket's entries with the key inserted, replaced or removed (a bucket,
/// or the subtree a split makes), or `None` for a removal of an absent key.
fn update_bucket<V, L>(
    at: At,
    shared: &[u8],
    entries: &[Entry<V>],
    rest: &[u8],
    op: &Op<V>,
    loader: &L,
    probe: &mut Probe,
) -> Result<Option<Change<V>>, L::Error>
where
    V: TrieValue,
    L: NodeLoader<V> + ?Sized,
{
    let before = check_bucket(at.depth, at.max, shared, entries)?;
    let mut items: Vec<Item<V>> = entries
        .iter()
        .map(|entry| {
            Item::new(
                at.depth,
                join(shared, &entry.rest).into_vec(),
                entry.value.clone(),
            )
        })
        .collect();
    let found = items.binary_search_by(|item| item.rest.as_slice().cmp(rest));
    let previous = match (op, found) {
        (Op::Remove { .. }, Err(_)) => return Ok(None),
        (Op::Remove { read }, Ok(index)) => {
            let removed = items.remove(index);
            Some(
                read.then(|| read_value(&removed.value, loader, probe))
                    .transpose()?,
            )
        }
        (Op::Insert { value, read }, Ok(index)) => {
            let replaced = std::mem::replace(
                &mut items[index],
                Item::new(at.depth, rest.to_vec(), value.clone()),
            );
            Some(
                read.then(|| read_value(&replaced.value, loader, probe))
                    .transpose()?,
            )
        }
        (Op::Insert { value, .. }, Err(index)) => {
            // In sorted order a key's extensions follow it directly, and the
            // key it extends precedes it directly.
            let extends = index
                .checked_sub(1)
                .is_some_and(|before| rest.starts_with(&items[before].rest));
            let extended = items
                .get(index)
                .is_some_and(|after| after.rest.starts_with(rest));
            if extends || extended {
                return Err(TrieError::KeyNotPrefixFree.into());
            }
            items.insert(index, Item::new(at.depth, rest.to_vec(), value.clone()));
            None
        }
    };
    Ok(Some(Change {
        after: items.iter().map(|item| item.weight).sum(),
        node: build(&items, 0).map(|(node, _)| node),
        before,
        found: previous.is_some(),
        previous: previous.flatten(),
    }))
}

/// The bottom of an update whose key leaves the extension `path` (over the
/// branch `child`) at `at`: absent for a removal; for an insert, a new branch
/// where the key leaves, holding the rest of the extension and the new
/// entry. Its weight needs the old branch's weight, so the branch is
/// examined (loaded if stored).
fn leave_extension<V, L>(
    at: At,
    path: &[u8],
    child: &Link<V>,
    rest: &[u8],
    op: &Op<V>,
    loader: &L,
    probe: &mut Probe,
) -> Result<Option<Change<V>>, L::Error>
where
    V: TrieValue,
    L: NodeLoader<V> + ?Sized,
{
    let Op::Insert { value, .. } = op else {
        return Ok(None);
    };
    let common = common_prefix(path, rest);
    if common == rest.len() {
        // The key ends inside the extension: a prefix of the keys below.
        return Err(TrieError::KeyNotPrefixFree.into());
    }
    let branch = resolve(child, Role::ExtensionChild, loader, probe)?
        .ok_or(TrieError::inconsistent("extension without a child"))?;
    let Node::Branch { weight: below, .. } = &branch.node else {
        return Err(TrieError::inconsistent("extension child is not a branch").into());
    };
    // The old branch keeps its stored link; only the part of the extension
    // below the new branch is rebuilt.
    let old = if common + 1 == path.len() {
        child.clone()
    } else {
        Link::Mem(NodeBox::new(Node::Extension {
            path: path[common + 1..].into(),
            child: child.clone(),
        }))
    };
    let after = below
        .checked_add(entry_weight(at.depth + rest.len(), value.stored_len()))
        .ok_or(TrieError::inconsistent("weight overflow"))?;
    let new = Link::Mem(single(&rest[common + 1..], value.clone()));
    let branch = branch_of_two((path[common], old), (rest[common], new), after);
    Ok(Some(Change {
        node: Some(above(&rest[..common], branch)),
        before: *below,
        after,
        found: false,
        previous: None,
    }))
}

/// The node at a branch's position after the child in `updated` changed and
/// the entries below now weigh `weight`: the branch itself; its only child
/// with the slot's nibble in front (a collapse); or, at or under
/// [`BUCKET_WEIGHT`], one bucket of every entry below (a merge). The
/// siblings a collapse or a merge needs are examined (loaded if stored);
/// the updated child was built by this update and is not a visit.
fn normalize_branch<V, L>(
    at: At,
    children: Box<[Link<V>; 16]>,
    updated: usize,
    weight: u64,
    loader: &L,
    probe: &mut Probe,
) -> Result<Arc<NodeBox<V>>, L::Error>
where
    V: TrieValue,
    L: NodeLoader<V> + ?Sized,
{
    let occupied = children.iter().filter(|child| !child.is_empty()).count();
    let child = |slot: usize, probe: &mut Probe| -> Result<Arc<NodeBox<V>>, L::Error> {
        let found = match &children[slot] {
            Link::Mem(node) if slot == updated => Some(Arc::clone(node)),
            link => resolve(link, Role::Child, loader, probe)?,
        };
        Ok(found.ok_or(TrieError::inconsistent("empty link counted as a child"))?)
    };
    if occupied == 0 {
        return Err(TrieError::inconsistent("branch left without children").into());
    }
    if occupied == 1 {
        let slot = (0..16)
            .find(|slot| !children[*slot].is_empty())
            .expect("one child");
        let only = child(slot, probe)?;
        // The child weighs what the branch does, where that is visible.
        let own = match &only.node {
            Node::Bucket { shared, entries } => {
                Some(check_bucket(at.depth + 1, at.max, shared, entries)?)
            }
            Node::Branch { weight, .. } => Some(*weight),
            Node::Extension { .. } => None,
        };
        if own.is_some_and(|own| own != weight) {
            return Err(TrieError::inconsistent("branch weight disagrees with its child").into());
        }
        return Ok(prefixed(&[slot as u8], &children[slot], &only));
    }
    if weight > BUCKET_WEIGHT {
        return Ok(NodeBox::new(Node::Branch { children, weight }));
    }
    let mut items = Vec::new();
    let mut total = 0u64;
    for slot in (0..16).filter(|slot| !children[*slot].is_empty()) {
        let node = child(slot, probe)?;
        let Node::Bucket { shared, entries } = &node.node else {
            return Err(TrieError::inconsistent(
                "a subtree at or under the bucket weight is not a bucket",
            )
            .into());
        };
        total += check_bucket(at.depth + 1, at.max, shared, entries)?;
        for entry in entries.iter() {
            let mut rest = Vec::with_capacity(1 + shared.len() + entry.rest.len());
            rest.push(slot as u8);
            rest.extend_from_slice(shared);
            rest.extend_from_slice(&entry.rest);
            items.push(Item::new(at.depth, rest, entry.value.clone()));
        }
    }
    if total != weight {
        return Err(TrieError::inconsistent("branch weight disagrees with its children").into());
    }
    Ok(build(&items, 0)
        .ok_or(TrieError::inconsistent("a merge found no entries"))?
        .0)
}

#[cfg(test)]
mod staging_ownership_tests {
    use std::{cell::RefCell, sync::Weak};

    use super::*;
    use crate::{MemoryNodeStore, MemoryOnly, Staged};

    fn track(link: &Link<Vec<u8>>, weak: &mut Vec<Weak<NodeBox<Vec<u8>>>>) {
        let Link::Mem(node) = link else {
            return;
        };
        weak.push(Arc::downgrade(node));
        match &node.node {
            Node::Bucket { .. } => (),
            Node::Extension { child, .. } => track(child, weak),
            Node::Branch { children, .. } => {
                for child in children.iter() {
                    track(child, weak);
                }
            }
        }
    }

    struct TrackingLoader {
        store: MemoryNodeStore,
        weak: RefCell<Vec<Weak<NodeBox<Vec<u8>>>>>,
    }

    impl NodeLoader<Vec<u8>> for TrackingLoader {
        type Error = TrieError;

        fn read(&self, at: &StoredRef) -> Result<Option<Vec<u8>>, TrieError> {
            <MemoryNodeStore as NodeLoader<Vec<u8>>>::read(&self.store, at)
        }

        fn load(&self, at: &StoredRef) -> Result<Arc<NodeBox<Vec<u8>>>, TrieError> {
            let node = <MemoryNodeStore as NodeLoader<Vec<u8>>>::load(&self.store, at)?;
            track(&Link::Mem(Arc::clone(&node)), &mut self.weak.borrow_mut());
            Ok(node)
        }
    }

    /// A node decoded from the store and held in memory unchanged keeps
    /// its locator: staging references it there (kept) and writes nothing
    /// for it, whether it is a root or a child of a new node.
    #[test]
    fn loaded_unchanged_nodes_keep_their_locators_and_are_not_written_again() {
        let mut map: MerkleMap<[u8; 2], Vec<u8>> = MerkleMap::new();
        for i in 0_u16..400 {
            map = map
                .insert(
                    &[i as u8, (i >> 8) as u8],
                    vec![7; 30],
                    &MemoryOnly,
                    &mut Probe::new(),
                )
                .unwrap()
                .0;
        }
        let mut store = MemoryNodeStore::new();
        let stored = store.commit_map(&map);
        let root_at = stored.stored_root().unwrap();
        // The root, loaded and placed in memory as it is.
        let loaded = NodeLoader::<Vec<u8>>::load(&store, &root_at).unwrap();
        assert_eq!(loaded.locator(), Some(root_at.locator));
        let in_memory = MerkleMap::<[u8; 2], Vec<u8>> {
            root: Link::Mem(Arc::clone(&loaded)),
            len: stored.len(),
            key: PhantomData,
        };
        let mut staged = store.staging();
        assert_eq!(in_memory.stage(&mut staged), Some(root_at.locator));
        assert!(staged.is_empty(), "nothing written again");
        assert_eq!(staged.kept(), &[root_at]);
        // A loaded child placed in a new branch in place of its stored
        // link: the branch is new, the child is kept under its locator.
        let Node::Branch { children, weight } = &loaded.node else {
            panic!("400 entries are a branch");
        };
        let slot = children
            .iter()
            .position(|child| matches!(child, Link::Stored(_)))
            .unwrap();
        let Link::Stored(child_at) = children[slot] else {
            unreachable!()
        };
        let child = NodeLoader::<Vec<u8>>::load(&store, &child_at).unwrap();
        let mut replaced = children.clone();
        replaced[slot] = Link::Mem(child);
        let branch = MerkleMap::<[u8; 2], Vec<u8>> {
            root: Link::Mem(NodeBox::new(Node::Branch {
                children: replaced,
                weight: *weight,
            })),
            len: stored.len(),
            key: PhantomData,
        };
        assert_eq!(branch.root_hash(), stored.root_hash());
        let mut staged = store.staging();
        branch.stage(&mut staged);
        assert_eq!(staged.len(), 1, "only the new branch");
        let locators = staged.objects()[0].locators();
        assert!(locators.contains(&child_at.locator));
        assert!(staged.kept().contains(&child_at));
    }

    #[test]
    fn stored_handles_release_dirty_nodes_and_do_not_retain_read_nodes() {
        let mut map: MerkleMap<[u8; 2], Vec<u8>> = MerkleMap::new();
        for i in 0_u16..512 {
            map = map
                .insert(
                    &i.to_be_bytes(),
                    vec![1; 1 + usize::from(i % 80)],
                    &MemoryOnly,
                    &mut Probe::new(),
                )
                .unwrap()
                .0;
        }
        let mut weak = Vec::new();
        track(&map.root, &mut weak);
        // 512 entries of about 43 bytes on average fill a few dozen buckets.
        assert!(weak.len() > 8, "{}", weak.len());
        let caller_clone = map.clone();
        let mut staged = Staged::new();
        let root = map.stage(&mut staged);
        let mut store = MemoryNodeStore::new();
        store.commit(&staged);
        let stored = map.to_stored(root);
        assert!(matches!(stored.root, Link::Stored(_)));
        drop(map);
        assert!(weak.iter().all(|node| node.strong_count() > 0));
        drop(caller_clone);
        assert!(weak.iter().all(|node| node.upgrade().is_none()));

        let loader = TrackingLoader {
            store,
            weak: RefCell::new(Vec::new()),
        };
        let retained: Vec<_> = (0..128).map(|_| stored.clone()).collect();
        for (i, handle) in retained.iter().enumerate() {
            let key = u16::try_from(i).unwrap().to_be_bytes();
            assert!(
                handle
                    .get(&key, &loader, &mut Probe::new())
                    .unwrap()
                    .is_some()
            );
            assert!(
                !handle
                    .prove(&key, &loader, &mut Probe::new())
                    .unwrap()
                    .is_empty()
            );
            assert!(matches!(handle.root, Link::Stored(_)));
            assert!(
                loader
                    .weak
                    .borrow()
                    .iter()
                    .all(|node| node.upgrade().is_none())
            );
        }
        assert!(!loader.weak.borrow().is_empty());
    }
}
