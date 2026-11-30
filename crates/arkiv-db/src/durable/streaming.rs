//! Bounded, restartable copying of a private import's current state.
use super::prepare::ObjectBatch;
use super::*;
use crate::{
    StateHeader,
    layout::{Catalog, HostMap, Posting},
    posting::walk_directory,
};
use arkiv_db_storage::versioned::{ObjectId, SpaceId};
use arkiv_db_trie::{MerkleMap, NodeLoader, TrieError, TrieKey, TrieValue};
use std::cell::RefCell;

/// A failed walk of a staged state, by the copy or by an adoption.
pub(super) struct WalkError(pub(super) DurableError);
impl From<TrieError> for WalkError {
    fn from(e: TrieError) -> Self {
        Self(corrupt(format!("import traversal: {e}")))
    }
}

/// At 48 bytes per slot the production cache retains exactly 768 KiB.
pub(super) const POSTING_CACHE_SLOTS: usize = 16_384;
const _: () = assert!(size_of::<CopiedPosting>() * POSTING_CACHE_SLOTS == 768 * 1024);

#[derive(Clone, Copy, Default)]
struct CopiedPosting {
    root: ObjectId,
    namespace: u64,
    len: u64,
}

/// A direct-mapped cache bounds duplicate posting work independently of the
/// number of terms. A collision only repeats a traversal. The nonzero length
/// marks an occupied slot: decoded term leaves cannot contain empty postings.
pub(super) struct PostingCache {
    slots: Box<[CopiedPosting]>,
}
impl PostingCache {
    pub(super) fn new(slots: usize) -> Self {
        assert!(slots.is_power_of_two());
        Self {
            slots: vec![CopiedPosting::default(); slots].into_boxed_slice(),
        }
    }

    fn slot(&self, root: &ObjectId, namespace: u64) -> usize {
        let prefix = u64::from_le_bytes(root[..8].try_into().expect("hash prefix"));
        (prefix ^ namespace) as usize & (self.slots.len() - 1)
    }

    pub(super) fn contains(
        &self,
        root: &ObjectId,
        namespace: u64,
        len: u64,
    ) -> Result<bool, DurableError> {
        let cached = &self.slots[self.slot(root, namespace)];
        if cached.len == 0 || cached.root != *root || cached.namespace != namespace {
            return Ok(false);
        }
        if cached.len != len {
            return Err(corrupt("import map entry count mismatch"));
        }
        Ok(true)
    }

    pub(super) fn insert(&mut self, root: ObjectId, namespace: u64, len: u64) {
        let slot = self.slot(&root, namespace);
        self.slots[slot] = CopiedPosting {
            root,
            namespace,
            len,
        };
    }
}

struct Copier<'a> {
    source: &'a dyn VersionedStore,
    target: &'a dyn VersionedStore,
    options: &'a Options,
    object_cap: usize,
    pending: RefCell<ObjectBatch>,
    postings: RefCell<PostingCache>,
}
impl Copier<'_> {
    fn flush(&self) -> Result<(), DurableError> {
        self.pending.borrow_mut().flush(self.target)
    }
    fn push(&self, space: SpaceId, id: ObjectId, bytes: &[u8]) -> Result<(), DurableError> {
        check_object_size(bytes.len(), self.options)?;
        let size = bytes.len() + 32;
        let mut pending = self.pending.borrow_mut();
        if pending.is_full(size, self.options) {
            pending.flush(self.target)?;
        }
        pending.push(space, id, bytes, size);
        Ok(())
    }
    fn map<K: TrieKey, V: TrieValue>(
        &self,
        map: &MerkleMap<K, V>,
        space: SpaceId,
        mut leaf: impl FnMut(K, V) -> Result<(), DurableError>,
    ) -> Result<(), DurableError> {
        let loader = CopyLoader {
            copier: self,
            space,
        };
        let mut count = 0u64;
        for entry in map.iter(&loader) {
            let (key, value) = entry.map_err(|e| e.0)?;
            leaf(key, value)?;
            count = count
                .checked_add(1)
                .ok_or_else(|| corrupt("map count overflow"))?;
        }
        if count != map.len() {
            return Err(corrupt("import map entry count mismatch"));
        }
        Ok(())
    }
    fn posting(&self, posting: &Posting, namespace: u64) -> Result<(), DurableError> {
        let Some(root) = posting.directory_root() else {
            // A direct posting's ids are in its term entry.
            return Ok(());
        };
        let root = root.0;
        if self
            .postings
            .borrow()
            .contains(&root, namespace, posting.len())?
        {
            return Ok(());
        }
        let loader = CopyLoader {
            copier: self,
            space: SpaceId::Namespace(namespace),
        };
        let ids =
            walk_directory(posting, &loader, |_, _| Ok::<_, WalkError>(())).map_err(|e| e.0)?;
        if ids != posting.len() {
            return Err(corrupt("import map entry count mismatch"));
        }
        // Only a full successful traversal proves the count and every object.
        // Its bytes are either staged or retained in pending; state() still
        // flushes the final batch before publishing any destination metadata.
        self.postings
            .borrow_mut()
            .insert(root, namespace, posting.len());
        Ok(())
    }
    fn state(&self, state: &StateHeader, genesis: &EngineGenesis) -> Result<(), DurableError> {
        let catalog = Catalog::from_root(state.catalog_root, state.catalog_len)
            .map_err(|e| WalkError::from(e).0)?;
        self.map(&catalog, SpaceId::Catalog, |id, ns| {
            check_namespace(state, id, &ns)?;
            let space = SpaceId::Namespace(id.ordinal());
            self.map(&ns.records, space, |_, _| Ok(()))?;
            self.map(&ns.typed.keys, space, |_, _| Ok(()))?;
            self.map(&ns.typed.rows, space, |_, row| check_row(genesis, &row))?;
            self.map(&ns.typed.terms, space, |_, posting| {
                self.posting(&posting, id.ordinal())
            })
        })?;
        let host = HostMap::from_root(state.host_root, state.host_len)
            .map_err(|e| WalkError::from(e).0)?;
        self.map(&host, SpaceId::Host, |_, blob| check_host(&blob))?;
        self.flush()
    }
}

// The leaf checks of a staged state, shared by the copy and the verify-only
// walk of an adoption (`adopt.rs`) so both accept exactly the same states.
pub(super) fn check_namespace(
    state: &StateHeader,
    id: crate::NamespaceId,
    ns: &crate::layout::NamespaceState,
) -> Result<(), DurableError> {
    if ns.descriptor.id != id || id.ordinal() >= state.next_namespace {
        return Err(corrupt("import namespace association/allocator"));
    }
    Ok(())
}
pub(super) fn check_row(
    genesis: &EngineGenesis,
    row: &crate::layout::StoredRecord,
) -> Result<(), DurableError> {
    crate::typed::validate_create(&genesis.limits, &row.cells)
        .map_err(|fault| incompatible(format!("import row fails admission: {fault:?}")))
}
pub(super) fn check_host(blob: &crate::layout::Blob) -> Result<(), DurableError> {
    if blob.0.len() > crate::HOST_VALUE_MAX {
        return Err(corrupt("import host value exceeds limit"));
    }
    Ok(())
}
/// The copy's per-object bound: one object must fit an empty object batch.
pub(super) fn check_object_size(len: usize, options: &Options) -> Result<(), DurableError> {
    let size = len
        .checked_add(32)
        .ok_or_else(|| incompatible("object size overflow"))?;
    if size > options.prepare_bytes || options.prepare_objects == 0 {
        return Err(DurableError::ResourceLimit(
            "copy object exceeds batch cap".into(),
        ));
    }
    Ok(())
}
struct CopyLoader<'a, 'b> {
    copier: &'a Copier<'b>,
    space: SpaceId,
}
impl<V: TrieValue> NodeLoader<V> for CopyLoader<'_, '_> {
    type Error = WalkError;
    fn read(&self, id: &crate::B256) -> Result<Option<Vec<u8>>, WalkError> {
        let bytes = self
            .copier
            .source
            .read_object_bounded(self.space, &id.0, self.copier.object_cap)
            .map_err(|e| WalkError(e.into()))?;
        if let Some(bytes) = &bytes {
            self.copier
                .push(self.space, id.0, bytes)
                .map_err(WalkError)?;
        }
        Ok(bytes)
    }
}

impl DurableEngine {
    /// Copy current state in bounded durable batches, then atomically publish
    /// the sole height-zero manifest and simulator packet. Until publication
    /// the destination has no head and cannot be opened as a node. On failure,
    /// reopen/recover the destination and restart: object copies are idempotent.
    /// The caller must keep this destination private until successful return.
    pub fn initialize_simulator_from_staged(
        &self,
        target: Arc<dyn VersionedStore>,
        genesis: EngineGenesis,
        options: Options,
        identity: simulator::SimulatorIdentity,
        packet: simulator::SimulatorPacket,
    ) -> Result<Initialization, DurableError> {
        self.check_staging_source(&genesis, &options, "copy")?;
        if target.head()?.is_some() || target.database_id() == self.context.store.database_id() {
            return Err(incompatible(
                "copy destination must be a separate headless store",
            ));
        }
        if has_engine_metadata(target.as_ref())? {
            return Err(incompatible("copy destination already has engine metadata"));
        }
        identity.validate(&genesis)?;
        packet.check_fits(&options)?;
        let manifest = EngineManifest::genesis(&genesis, self.manifest.state.clone());
        let batch = genesis_batch(&manifest, &genesis, Some(&identity), Some(&packet))?;
        if batch.logical_bytes() > options.prepare_bytes as u64 {
            return Err(DurableError::ResourceLimit(
                "genesis metadata exceeds batch cap".into(),
            ));
        }
        Copier {
            source: self.context.store.as_ref(),
            target: target.as_ref(),
            options: &options,
            object_cap: genesis.max_object_bytes as usize,
            pending: RefCell::default(),
            postings: RefCell::new(PostingCache::new(POSTING_CACHE_SLOTS)),
        }
        .state(&manifest.state, &genesis)?;
        let engine = Self::from_manifest(target, genesis, options, manifest, Some(identity))?;
        InitializationPending::first_commit(engine, batch)
    }
    /// What both the staged copy and the in-place adoption require of their
    /// source: a ready engine-only store whose head state is `genesis`'s.
    pub(super) fn check_staging_source(
        &self,
        genesis: &EngineGenesis,
        options: &Options,
        action: &str,
    ) -> Result<(), DurableError> {
        genesis.validate()?;
        options.validate()?;
        self.context.generation()?;
        if self.state != WriterState::Ready || self.simulator.is_some() {
            return Err(incompatible(format!(
                "{action} requires a ready engine-only staging source"
            )));
        }
        if genesis.initial_state.as_ref() != Some(&self.manifest.state)
            || genesis.limits != self.genesis.limits
            || genesis.pricing != self.genesis.pricing
        {
            return Err(incompatible("staged source/genesis association"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::B256;
    use crate::{
        CHUNK_IDS, RecordId,
        posting::{Directory, Posting},
    };
    use arkiv_db_memory::MemoryVersionedStore;
    use arkiv_db_storage::versioned::ObjectReader;
    use arkiv_db_trie::Staged;

    /// A chunked posting of `count` ids, one per chunk from `first`'s chunk
    /// on (a directory of `count` two-byte containers), as decoded from its
    /// term entry, and its directory's objects.
    fn posting(first: u64, count: u64) -> (Posting, Vec<(ObjectId, Vec<u8>)>) {
        let ids: Vec<RecordId> = (0..count)
            .map(|k| RecordId::from_ordinal(first + k * CHUNK_IDS as u64).unwrap())
            .collect();
        let built = Posting::from_sorted(&ids).unwrap();
        let mut staged = Staged::new();
        built.directory().unwrap().stage(&mut staged);
        (
            chunked(built.directory_root().unwrap(), count),
            staged
                .into_objects()
                .into_iter()
                .map(|(id, bytes)| (id.0, bytes))
                .collect(),
        )
    }

    /// The chunked posting a term entry `len ‖ root` decodes to.
    fn chunked(root: B256, len: u64) -> Posting {
        Posting::Chunked {
            len,
            directory: Directory::from_root(root, len).unwrap(),
        }
    }

    fn stage(store: &MemoryVersionedStore, namespace: u64, objects: &[(ObjectId, Vec<u8>)]) {
        let objects: Vec<_> = objects
            .iter()
            .map(|(id, bytes)| (SpaceId::Namespace(namespace), *id, bytes.clone()))
            .collect();
        assert_eq!(store.stage_objects(&objects), CommitOutcome::Committed);
    }

    fn copier<'a>(
        source: &'a MemoryVersionedStore,
        target: &'a MemoryVersionedStore,
        options: &'a Options,
        slots: usize,
    ) -> Copier<'a> {
        Copier {
            source,
            target,
            options,
            object_cap: usize::MAX,
            pending: RefCell::default(),
            postings: RefCell::new(PostingCache::new(slots)),
        }
    }

    #[test]
    fn posting_cache_skips_completed_trees_and_collisions_only_repeat_work() {
        let source = MemoryVersionedStore::new();
        let target = MemoryVersionedStore::new();
        let options = Options {
            prepare_objects: 2,
            ..Options::default()
        };
        // 1,024 two-byte containers weigh 12 bytes each, more than one
        // bucket holds.
        let (first, first_objects) = posting(1, 1024);
        let (second, second_objects) = posting(1025, 1024);
        stage(&source, 1, &first_objects);
        stage(&source, 1, &second_objects);
        // One slot forces distinct roots to evict each other.
        let copy = copier(&source, &target, &options, 1);
        copy.posting(&first, 1).unwrap();
        let first_reads = source.stats().object_reads();
        assert!(first_reads > 1);
        let pending = copy.pending.borrow().objects.len();
        copy.posting(&first, 1).unwrap();
        assert_eq!(source.stats().object_reads(), first_reads);
        assert_eq!(copy.pending.borrow().objects.len(), pending);
        copy.posting(&second, 1).unwrap();
        let both_reads = source.stats().object_reads();
        assert!(both_reads > first_reads);
        copy.posting(&first, 1).unwrap();
        assert_eq!(source.stats().object_reads(), both_reads + first_reads);
        assert_eq!(copy.postings.borrow().slots.len(), 1);
        copy.flush().unwrap();
        for (id, bytes) in first_objects.iter().chain(&second_objects) {
            assert_eq!(
                target.read_object(SpaceId::Namespace(1), id).unwrap(),
                Some(bytes.clone())
            );
        }
    }

    #[test]
    fn posting_cache_is_namespace_scoped_and_final_pending_bytes_are_flushed() {
        let source = MemoryVersionedStore::new();
        let target = MemoryVersionedStore::new();
        let options = Options::default();
        let (map, objects) = posting(1, 32);
        stage(&source, 1, &objects);
        let copy = copier(&source, &target, &options, 2);
        copy.posting(&map, 1).unwrap();
        assert!(
            copy.posting(&map, 2).is_err(),
            "another namespace is absent"
        );
        stage(&source, 2, &objects);
        copy.posting(&map, 2).unwrap();
        let reads = source.stats().object_reads();
        for namespace in [1, 2] {
            copy.posting(&map, namespace).unwrap();
        }
        assert_eq!(source.stats().object_reads(), reads);
        assert_eq!(
            target
                .stats()
                .spaces
                .values()
                .map(|s| s.objects_written)
                .sum::<u64>(),
            0
        );
        copy.flush().unwrap();
        for namespace in [1, 2] {
            for (id, bytes) in &objects {
                assert_eq!(
                    target
                        .read_object(SpaceId::Namespace(namespace), id)
                        .unwrap(),
                    Some(bytes.clone())
                );
            }
        }
    }

    #[test]
    fn posting_cache_never_accepts_a_mismatched_count() {
        let source = MemoryVersionedStore::new();
        let target = MemoryVersionedStore::new();
        let options = Options::default();
        let (map, objects) = posting(1, 32);
        stage(&source, 1, &objects);
        let copy = copier(&source, &target, &options, 1);
        let root = map.directory_root().unwrap();
        for len in [map.len() - 1, map.len() + 1] {
            let invalid = chunked(root, len);
            for _ in 0..2 {
                let reads = source.stats().object_reads();
                let error = copy.posting(&invalid, 1).unwrap_err();
                assert!(error.to_string().contains("entry count mismatch"));
                assert!(source.stats().object_reads() > reads);
            }
        }
        copy.posting(&map, 1).unwrap();
        let reads = source.stats().object_reads();
        for len in [map.len() - 1, map.len() + 1] {
            let invalid = chunked(root, len);
            let error = copy.posting(&invalid, 1).unwrap_err();
            assert!(error.to_string().contains("entry count mismatch"));
        }
        assert_eq!(source.stats().object_reads(), reads);
        copy.posting(&map, 1).unwrap();
    }

    #[test]
    fn posting_cache_does_not_remember_partial_or_corrupt_traversals() {
        let source = MemoryVersionedStore::new();
        let target = MemoryVersionedStore::new();
        let options = Options::default();
        // 1,024 two-byte containers weigh 12 bytes each: a branch over
        // buckets.
        let (map, mut objects) = posting(1, 1024);
        let root = map.directory_root().unwrap();
        let missing = objects.iter().position(|(id, _)| *id != root.0).unwrap();
        let missing = objects.remove(missing);
        stage(&source, 1, &objects);
        let copy = copier(&source, &target, &options, 1);
        for _ in 0..2 {
            let reads = source.stats().object_reads();
            assert!(copy.posting(&map, 1).is_err());
            assert!(source.stats().object_reads() > reads);
            assert!(
                !copy
                    .postings
                    .borrow()
                    .contains(&root.0, 1, map.len())
                    .unwrap()
            );
        }
        stage(&source, 1, &[missing]);
        copy.posting(&map, 1).unwrap();
        let reads = source.stats().object_reads();
        copy.posting(&map, 1).unwrap();
        assert_eq!(source.stats().object_reads(), reads);

        // Hash-valid malformed RLP still must fail trie validation on each try.
        let bytes = vec![0x42; 40];
        let root = alloy_primitives::keccak256(&bytes);
        stage(&source, 1, &[(root.0, bytes)]);
        let corrupt = chunked(root, 8);
        for _ in 0..2 {
            let reads = source.stats().object_reads();
            assert!(copy.posting(&corrupt, 1).is_err());
            assert_eq!(source.stats().object_reads(), reads + 1);
            assert!(!copy.postings.borrow().contains(&root.0, 1, 8).unwrap());
        }
    }
}
