//! Bounded, restartable copying of a private import's current state.
//!
//! The copy reads every object the staged state reaches and writes it to
//! the new store children before parents, under the new store's locators
//! (consecutive from its counter, as every store's objects are), so each
//! stored form is rewritten with its children's new locators. The staged
//! state is first checked whole, by the same parallel verify-only walk an
//! adoption runs ([`super::adopt`]): content hashes, object caps, trie
//! structure, entry counts, namespace association, row admission and host
//! value bounds.
use super::prepare::ObjectBatch;
use super::walk::{self, Task};
use super::*;
use crate::StateHeader;
use arkiv_db_storage::versioned::{ObjectId, SpaceId};
use arkiv_db_trie::TrieError;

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

/// A direct-mapped cache of posting directories an adoption has verified
/// whole, by the directory root's locator (in the key's first eight bytes):
/// a directory is one subtree under one locator, named by one term. A
/// collision only repeats a traversal. The nonzero length marks an occupied
/// slot: decoded term leaves cannot contain empty postings.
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

    /// The cache key of a directory root at `locator`.
    pub(super) fn key(locator: Locator) -> ObjectId {
        let mut key = [0u8; 32];
        key[..8].copy_from_slice(&locator.to_le_bytes());
        key
    }

    fn slot(&self, root: &ObjectId, namespace: u64) -> usize {
        let prefix = u64::from_le_bytes(root[..8].try_into().expect("key prefix"));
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

/// One object being copied: its bytes in the source, what it references
/// (copied first), and the new locators of what is copied already.
struct Frame {
    task: Task,
    bytes: Vec<u8>,
    children: Vec<Task>,
    next: usize,
    relocated: Vec<(Locator, Locator)>,
}

/// Copies objects from a staged store into a new one, children first.
struct Copier<'a> {
    source: &'a dyn VersionedStore,
    target: &'a dyn VersionedStore,
    options: &'a Options,
    object_cap: usize,
    pending: ObjectBatch,
}
impl Copier<'_> {
    fn frame(&self, task: Task) -> Result<Frame, DurableError> {
        let bytes = self.source.load_object_bounded(
            task.space,
            task.at.locator,
            cache::stored_bound(self.object_cap),
        )?;
        check_object_size(bytes.len(), self.options)?;
        let mut children = Vec::new();
        walk::children(&task, &bytes, &mut children)?;
        Ok(Frame {
            task,
            bytes,
            children,
            next: 0,
            relocated: Vec::new(),
        })
    }

    /// Writes an object whose children are all copied: its canonical bytes
    /// and its children's new locators, in the order the old ones were.
    fn write(&mut self, frame: Frame) -> Result<Locator, DurableError> {
        let (canonical, table) = arkiv_db_trie::split_stored(&frame.bytes)
            .map_err(|reason| corrupt(format!("import object: {reason}")))?;
        let mut locators = Vec::with_capacity(table.len() / 8);
        for old in table.chunks_exact(8) {
            let old = u64::from_be_bytes(old.try_into().expect("8 bytes"));
            let new = frame
                .relocated
                .iter()
                .find(|(from, _)| *from == old)
                .map(|(_, to)| *to)
                .ok_or_else(|| corrupt("an import object names a locator it does not reference"))?;
            locators.push(new);
        }
        let mut stored = Vec::with_capacity(frame.bytes.len());
        arkiv_db_trie::encode_stored(canonical, &locators, &mut stored);
        let size = stored.len() + 32;
        if self.pending.is_full(size, self.options) {
            self.pending.flush(self.target)?;
        }
        Ok(self.pending.push(frame.task.space, &stored, size))
    }

    /// Copies the subtree under `root`; returns its new locator. Memory is
    /// one frame per level of the path being copied.
    fn tree(&mut self, root: Task) -> Result<Locator, DurableError> {
        let mut stack = vec![self.frame(root)?];
        loop {
            let top = stack.last_mut().expect("a frame");
            if let Some(child) = top.children.get(top.next).copied() {
                top.next += 1;
                let frame = self.frame(child)?;
                stack.push(frame);
                continue;
            }
            let frame = stack.pop().expect("a frame");
            let old = frame.task.at.locator;
            let new = self.write(frame)?;
            match stack.last_mut() {
                Some(parent) => parent.relocated.push((old, new)),
                None => return Ok(new),
            }
        }
    }

    /// Copies a whole state; returns its roots' new locators.
    fn state(
        &mut self,
        header: &StateHeader,
        roots: RootLocators,
    ) -> Result<RootLocators, DurableError> {
        let mut copied = RootLocators::default();
        for task in walk::roots(header, roots)? {
            let new = Some(self.tree(task)?);
            match task.space {
                SpaceId::Catalog => copied.catalog = new,
                _ => copied.host = new,
            }
        }
        self.pending.flush(self.target)?;
        Ok(copied)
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
impl DurableEngine {
    /// Copy current state in bounded durable batches, then atomically publish
    /// the sole height-zero manifest and simulator packet. Until publication
    /// the destination has no head and cannot be opened as a node. On failure,
    /// discard the destination and restart: a partial copy cannot be
    /// resumed. The caller must keep this destination private until
    /// successful return. The staged state is checked whole first, by
    /// `threads` workers.
    pub fn initialize_simulator_from_staged(
        &self,
        target: Arc<dyn VersionedStore>,
        genesis: EngineGenesis,
        options: Options,
        identity: simulator::SimulatorIdentity,
        packet: simulator::SimulatorPacket,
        threads: usize,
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
        let probe = genesis_batch(
            &manifest,
            RootLocators::default(),
            1,
            &genesis,
            Some(&identity),
            Some(&packet),
        )?;
        if probe.logical_bytes() > options.prepare_bytes as u64 {
            return Err(DurableError::ResourceLimit(
                "genesis metadata exceeds batch cap".into(),
            ));
        }
        super::adopt::verify_staged(
            self.context.store.as_ref(),
            &manifest.state,
            self.roots,
            &genesis,
            &options,
            threads,
        )?;
        let mut copier = Copier {
            source: self.context.store.as_ref(),
            target: target.as_ref(),
            options: &options,
            object_cap: genesis.max_object_bytes as usize,
            pending: ObjectBatch::new(target.next_locator()?),
        };
        let roots = copier.state(&manifest.state, self.roots)?;
        let first = copier.pending.next_locator();
        let mut batch = genesis_batch(
            &manifest,
            roots,
            first,
            &genesis,
            Some(&identity),
            Some(&packet),
        )?;
        if options.retention.window().is_some() {
            batch.put_record(
                Table::Meta,
                collect::COLLECTS_FROM_KEY,
                0u64.to_be_bytes().to_vec(),
            );
        }
        let mut engine =
            Self::from_manifest(target, genesis, options, manifest, roots, Some(identity))?;
        engine.collects_from = engine.collects.then_some(0);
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
