//! Reading stored nodes: the loader contract and two small loaders.

use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use crate::{
    Locator, MerkleMap, NodeBox, StoredRef, TrieError, TrieKey, TrieValue,
    node::decode_stored_value, stage::Staged,
};

/// Supplies the committed objects (nodes and value objects) of one map's
/// object space, by locator.
///
/// Map handles hold no loader: every operation that may follow a
/// [`Link::Stored`](crate::Link::Stored) link takes one by reference, so a
/// host can pass a short-lived view of its store (for example its store
/// context plus the space and map kind of the map being read) and nothing
/// the map retains points back at the store.
///
/// The error type absorbs [`TrieError`], so a host with its own storage
/// error type returns that type from [`read`](Self::read) and receives it,
/// unchanged, from every map operation; trie integrity failures arrive
/// through its `From<TrieError>` conversion.
///
/// [`load`](Self::load) has a default that reads the stored form and calls
/// [`NodeBox::decode_stored`], which checks the canonical part against the
/// id the parent names. A host with a bounded decoded-node cache overrides
/// it to consult the cache (keyed by object space, map kind and locator,
/// and checked against the id) before reading, and to insert the decoded
/// node after a successful decode, charging [`NodeBox::retained_bytes`].
/// Cache hits and loads are indistinguishable to the map, so canonical
/// costs cannot depend on cache warmth.
///
/// A reference known only by its hash ([`StoredRef::unlocated`]) is never
/// passed to a loader: the map reports [`TrieError::Unlocated`] first.
pub trait NodeLoader<V: TrieValue> {
    /// The loader's failure type.
    type Error: From<TrieError>;

    /// Reads the stored form of the object at `at.locator`, or `None` if
    /// absent. `at.id` is what the bytes must hash to; the decoders check
    /// it.
    ///
    /// Absence of a referenced object is reported by [`load`](Self::load)
    /// as [`TrieError::Missing`]; it never means the key is absent.
    fn read(&self, at: &StoredRef) -> Result<Option<Vec<u8>>, Self::Error>;

    /// Loads, verifies and decodes the node stored at `at`.
    fn load(&self, at: &StoredRef) -> Result<Arc<NodeBox<V>>, Self::Error> {
        let bytes = self.read(at)?.ok_or(TrieError::Missing { id: at.id })?;
        Ok(NodeBox::decode_stored(at, &bytes)?)
    }

    /// Loads, verifies and decodes the value object stored at `at`: a
    /// value of more than [`INLINE_VALUE_MAX`](crate::INLINE_VALUE_MAX)
    /// bytes that a bucket references by hash. The default reads the
    /// stored form and calls
    /// [`decode_stored_value`](crate::decode_stored_value). A host with a
    /// decoded-node cache may override it to cache values too.
    fn load_value(&self, at: &StoredRef) -> Result<V, Self::Error> {
        let bytes = self.read(at)?.ok_or(TrieError::Missing { id: at.id })?;
        Ok(decode_stored_value(at, &bytes)?)
    }
}

/// The loader for maps that live entirely in memory.
///
/// A map built only by updates from [`MerkleMap::new`](crate::MerkleMap::new)
/// never holds a stored link, so this loader is never asked; if it is, it
/// reports the object as [`TrieError::Missing`].
#[derive(Clone, Copy, Debug, Default)]
pub struct MemoryOnly;

impl<V: TrieValue> NodeLoader<V> for MemoryOnly {
    type Error = TrieError;

    fn read(&self, _at: &StoredRef) -> Result<Option<Vec<u8>>, TrieError> {
        Ok(None)
    }
}

/// An object store in a `HashMap` keyed by locator, for tests and examples.
///
/// It exercises stored links, lazy loading and staging without a durable
/// backend: objects are inserted under the locators [`Staged`] gave them,
/// reads are counted, and objects can be removed or overwritten to
/// simulate missing and corrupt data. It is volatile and makes no
/// durability claim.
#[derive(Debug)]
pub struct MemoryNodeStore {
    objects: HashMap<Locator, Vec<u8>>,
    next: Locator,
    reads: AtomicU64,
}

impl Default for MemoryNodeStore {
    fn default() -> Self {
        Self {
            objects: HashMap::new(),
            next: 1,
            reads: AtomicU64::new(0),
        }
    }
}

impl MemoryNodeStore {
    /// Creates an empty store.
    pub fn new() -> Self {
        Self::default()
    }

    /// The locator the next commit's first object gets: one above every
    /// locator committed so far.
    pub const fn next_locator(&self) -> Locator {
        self.next
    }

    /// An empty sink whose objects follow this store's.
    pub fn staging(&self) -> Staged {
        Staged::starting_at(self.next)
    }

    /// Inserts every staged object under its locator; returns how many.
    ///
    /// # Panics
    ///
    /// Panics if a locator is already stored or below the store's next
    /// locator: a locator names one object for the life of a store.
    pub fn commit(&mut self, staged: &Staged) -> usize {
        for object in staged.objects() {
            assert!(
                object.locator >= self.next,
                "locator {} was handed out before",
                object.locator
            );
            let previous = self.objects.insert(object.locator, object.stored.clone());
            assert!(
                previous.is_none(),
                "locator {} stored twice",
                object.locator
            );
        }
        self.next = self.next.max(staged.next_locator());
        staged.len()
    }

    /// Stages `map`'s new objects after this store's, commits them and
    /// returns the stored handle of the same contents.
    pub fn commit_map<K: TrieKey, V: TrieValue>(
        &mut self,
        map: &MerkleMap<K, V>,
    ) -> MerkleMap<K, V> {
        let mut staged = self.staging();
        let root = map.stage(&mut staged);
        self.commit(&staged);
        map.to_stored(root)
    }

    /// Whether an object is stored at `locator`.
    pub fn contains(&self, locator: Locator) -> bool {
        self.objects.contains_key(&locator)
    }

    /// The stored form at `locator`.
    pub fn get(&self, locator: Locator) -> Option<&[u8]> {
        self.objects.get(&locator).map(Vec::as_slice)
    }

    /// Every stored locator.
    pub fn locators(&self) -> impl Iterator<Item = Locator> + '_ {
        self.objects.keys().copied()
    }

    /// The number of stored objects.
    pub fn len(&self) -> usize {
        self.objects.len()
    }

    /// Whether the store is empty.
    pub fn is_empty(&self) -> bool {
        self.objects.is_empty()
    }

    /// The number of reads served so far, found or not.
    pub fn reads(&self) -> u64 {
        self.reads.load(Ordering::Relaxed)
    }

    /// Removes an object, simulating lost data.
    pub fn remove(&mut self, locator: Locator) -> Option<Vec<u8>> {
        self.objects.remove(&locator)
    }

    /// Replaces an object's bytes without any check, simulating corruption.
    pub fn overwrite(&mut self, locator: Locator, bytes: Vec<u8>) {
        self.objects.insert(locator, bytes);
    }
}

impl<V: TrieValue> NodeLoader<V> for MemoryNodeStore {
    type Error = TrieError;

    fn read(&self, at: &StoredRef) -> Result<Option<Vec<u8>>, TrieError> {
        self.reads.fetch_add(1, Ordering::Relaxed);
        Ok(self.objects.get(&at.locator).cloned())
    }
}
