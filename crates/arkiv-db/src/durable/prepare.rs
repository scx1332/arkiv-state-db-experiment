use super::{DurableError, Options};
use crate::state::RootLocators;
use crate::{
    Value,
    engine::WorkingState,
    layout::{Blob, NamespaceState, Posting, StoredRecord},
};
use arkiv_db_storage::versioned::{CommitOutcome, Locator, VersionedStore};
use arkiv_db_storage::versioned::{ObjectId, SpaceId};
use arkiv_db_trie::{
    MerkleMap, StageBudget, StageError, StoredRef, TrieKey, TrieValue, TryObjectSink,
};
use std::collections::{HashMap, HashSet};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PreparationStats {
    pub preflight_visits: u64,
    pub staging_visits: u64,
    /// Objects staged: one per reference, nothing shared.
    pub objects: usize,
    pub payload_bytes: usize,
    pub batch_container_bytes: usize,
    /// Committed objects the new ones reference (kept), and the bytes of
    /// the set that holds them.
    pub kept_objects: usize,
    pub kept_entry_bytes: usize,
    /// Staged objects whose canonical bytes another object of the same
    /// commit and space has too (equal nodes in several places of the new
    /// state, each stored under its own locator), and their bytes: what
    /// sharing would have saved.
    pub repeated_objects: usize,
    pub repeated_bytes: usize,
}

impl From<StageError> for DurableError {
    fn from(error: StageError) -> Self {
        Self::ResourceLimit(error.to_string())
    }
}

fn add(a: usize, b: usize) -> Result<usize, DurableError> {
    a.checked_add(b)
        .ok_or_else(|| DurableError::ResourceLimit("encoded size overflow".into()))
}
fn blob_size(blob: &Blob) -> Result<usize, DurableError> {
    u32::try_from(blob.0.len())
        .map_err(|_| DurableError::ResourceLimit("blob exceeds canonical u32 length".into()))?;
    add(4, blob.0.len())
}
fn row_size(row: &StoredRecord) -> Result<usize, DurableError> {
    let mut bytes = add(5, row.key.as_bytes().len())?;
    u32::try_from(row.cells.len())
        .map_err(|_| DurableError::ResourceLimit("cell count width".into()))?;
    for (name, cell) in row.cells.iter() {
        bytes = add(bytes, 4 + name.as_str().len() + 2)?;
        bytes = add(
            bytes,
            match &cell.value {
                Value::Str(value) => {
                    u32::try_from(value.len())
                        .map_err(|_| DurableError::ResourceLimit("string width".into()))?;
                    add(4, value.len())?
                }
                Value::Bytes(value) => {
                    u32::try_from(value.len())
                        .map_err(|_| DurableError::ResourceLimit("value width".into()))?;
                    add(4, value.len())?
                }
                fixed => fixed.encoded_len(),
            },
        )?;
    }
    Ok(bytes)
}

fn namespace_preflight(
    leaf: &NamespaceState,
    cap: usize,
    budget: &mut StageBudget,
) -> Result<usize, DurableError> {
    leaf.records
        .preflight_with(cap, budget, &mut |blob, _| blob_size(blob))?;
    leaf.typed
        .keys
        .preflight_with(cap, budget, &mut |_, _| Ok::<_, DurableError>(8))?;
    leaf.typed
        .rows
        .preflight_with(cap, budget, &mut |row, _| row_size(row))?;
    leaf.typed
        .terms
        .preflight_with(cap, budget, &mut |posting: &Posting, budget| {
            if let Some(directory) = posting.directory() {
                directory.preflight_with(cap, budget, &mut |container, _| {
                    Ok::<_, DurableError>(container.bytes().len())
                })?;
            }
            Ok::<_, DurableError>(posting.encoded_len())
        })?;
    Ok(208 + leaf.descriptor.name.as_str().len())
}

pub(crate) fn preflight(
    state: &WorkingState,
    cap: usize,
    max_visits: u64,
) -> Result<u64, DurableError> {
    let mut budget = StageBudget::new(max_visits);
    state
        .catalog
        .preflight_with(cap, &mut budget, &mut |leaf, budget| {
            namespace_preflight(leaf, cap, budget)
        })?;
    state
        .host
        .preflight_with(cap, &mut budget, &mut |blob, _| blob_size(blob))?;
    Ok(budget.visited())
}

/// The objects of one preparation, under consecutive locators from the
/// store's counter, children before parents; the committed objects the new
/// ones keep; and the new state's root locators.
pub(crate) struct Staging {
    pub(crate) objects: Vec<(SpaceId, Locator, Vec<u8>)>,
    pub(crate) stats: PreparationStats,
    /// Every committed object a new object or root references, by space and
    /// locator. Each may be referenced once: a second reference is refused,
    /// because collection lists an object dead when the one parent it had
    /// left the head.
    pub(crate) kept: HashSet<(SpaceId, Locator)>,
    pub(crate) roots: RootLocators,
    /// Equal canonical objects of one space seen so far (for the repeat
    /// figures only): id to count.
    seen: HashMap<(SpaceId, ObjectId), u32>,
    space: SpaceId,
    next: Locator,
    options: Options,
}

impl Staging {
    pub(crate) fn collect(
        state: &WorkingState,
        options: &Options,
        reserved_bytes: usize,
        preflight_visits: u64,
        first_locator: Locator,
    ) -> Result<Self, DurableError> {
        if reserved_bytes > options.prepare_bytes {
            return Err(DurableError::ResourceLimit(
                "manifest/record bytes exceed preparation cap".into(),
            ));
        }
        let mut sink = Self {
            objects: Vec::new(),
            stats: PreparationStats {
                payload_bytes: reserved_bytes,
                preflight_visits,
                ..PreparationStats::default()
            },
            kept: HashSet::new(),
            roots: RootLocators::default(),
            seen: HashMap::new(),
            space: SpaceId::Catalog,
            next: first_locator,
            options: options.clone(),
        };
        let mut budget = StageBudget::new(options.prepare_visits);
        let catalog = state.catalog.try_stage_with(
            &mut sink,
            &mut budget,
            &mut |leaf: &NamespaceState, sink, budget, locators| {
                let space = SpaceId::Namespace(leaf.descriptor.id.ordinal());
                locators.extend(sink.simple(&leaf.records, space, budget)?);
                locators.extend(sink.simple(&leaf.typed.keys, space, budget)?);
                locators.extend(sink.simple(&leaf.typed.rows, space, budget)?);
                sink.space = space;
                locators.extend(leaf.typed.terms.try_stage_with(
                    sink,
                    budget,
                    &mut |posting: &Posting, sink, budget, locators| {
                        if let Some(directory) = posting.directory() {
                            locators.extend(sink.simple(directory, space, budget)?);
                            sink.space = space;
                        }
                        Ok(())
                    },
                )?);
                sink.space = SpaceId::Catalog;
                Ok(())
            },
        )?;
        let host = sink.simple(&state.host, SpaceId::Host, &mut budget)?;
        sink.roots = RootLocators { catalog, host };
        sink.stats.staging_visits = budget.visited();
        sink.stats.objects = sink.objects.len();
        sink.stats.kept_objects = sink.kept.len();
        sink.stats.batch_container_bytes =
            sink.objects.capacity() * std::mem::size_of::<(SpaceId, Locator, Vec<u8>)>();
        // The sets have allocator overhead in addition to these payloads;
        // they are temporary and bounded by prepare_objects, never by
        // history.
        sink.stats.kept_entry_bytes =
            sink.kept.capacity() * std::mem::size_of::<(SpaceId, Locator)>();
        sink.seen = HashMap::new();
        Ok(sink)
    }

    fn simple<K: TrieKey, V: TrieValue>(
        &mut self,
        map: &MerkleMap<K, V>,
        space: SpaceId,
        budget: &mut StageBudget,
    ) -> Result<Option<Locator>, DurableError> {
        self.space = space;
        map.try_stage_with(self, budget, &mut |_, _, _, _| Ok(()))
    }
}

impl TryObjectSink for Staging {
    type Error = DurableError;

    fn record(&mut self, id: crate::B256, stored: &[u8]) -> Result<Locator, DurableError> {
        if self.objects.len() >= self.options.prepare_objects {
            return Err(DurableError::ResourceLimit("staged object cap".into()));
        }
        let payload = add(self.stats.payload_bytes, add(8, stored.len())?)?;
        if payload > self.options.prepare_bytes {
            return Err(DurableError::ResourceLimit("staged byte cap".into()));
        }
        let seen = self.seen.entry((self.space, id.0)).or_default();
        *seen += 1;
        if *seen > 1 {
            self.stats.repeated_objects += 1;
            self.stats.repeated_bytes += stored.len();
        }
        // Grow geometrically, never past the object cap: amortized O(1)
        // pushes and a container bounded by `prepare_objects` slots.
        if self.objects.len() == self.objects.capacity() {
            let grow = self
                .objects
                .len()
                .max(16)
                .min(self.options.prepare_objects - self.objects.len());
            self.objects.reserve_exact(grow);
        }
        let locator = self.next;
        self.next += 1;
        self.objects.push((self.space, locator, stored.to_vec()));
        self.stats.payload_bytes = payload;
        Ok(locator)
    }

    /// Refuses a committed object referenced twice in the new state: two
    /// positions holding one stored link.
    fn keep(&mut self, at: StoredRef) -> Result<(), DurableError> {
        if !self.kept.insert((self.space, at.locator)) {
            return Err(super::corrupt(format!(
                "the new state references the stored object {} at locator {} in {:?} twice",
                at.id, at.locator, self.space
            )));
        }
        Ok(())
    }
}

/// Objects waiting for one `stage_objects` call, under consecutive
/// locators from the store's counter. The caller chooses what an object is
/// charged against `prepare_bytes` and refuses one that cannot fit an empty
/// batch.
pub(super) struct ObjectBatch {
    pub(super) objects: Vec<(SpaceId, Locator, Vec<u8>)>,
    /// The locator of the batch's first object.
    first: Locator,
    bytes: usize,
}

impl ObjectBatch {
    /// An empty batch whose first object gets `first`.
    pub(super) const fn new(first: Locator) -> Self {
        Self {
            objects: Vec::new(),
            first,
            bytes: 0,
        }
    }

    /// Whether the batch must be flushed before an object charged `size`
    /// (at most `prepare_bytes`) is pushed.
    pub(super) fn is_full(&self, size: usize, options: &Options) -> bool {
        self.objects.len() >= options.prepare_objects || self.bytes > options.prepare_bytes - size
    }

    /// Adds an object; returns its locator.
    pub(super) fn push(&mut self, space: SpaceId, stored: &[u8], size: usize) -> Locator {
        let locator = self.next_locator();
        self.objects.push((space, locator, stored.to_vec()));
        self.bytes += size;
        locator
    }

    /// The locator the next object gets.
    pub(super) fn next_locator(&self) -> Locator {
        self.first + self.objects.len() as u64
    }

    pub(super) fn flush(&mut self, store: &dyn VersionedStore) -> Result<(), DurableError> {
        if self.objects.is_empty() {
            return Ok(());
        }
        match store.stage_objects(self.first, &self.objects) {
            CommitOutcome::Committed => {
                self.first = self.next_locator();
                self.objects.clear();
                self.bytes = 0;
                Ok(())
            }
            CommitOutcome::NotCommitted(e) | CommitOutcome::Indeterminate(e) => Err(e.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Budget, Cell, CellName, NamespaceId, NamespaceName, OwnerId, PriceSchedule, RecordKey,
        WriteOp,
        durable::{DurableEngine, EngineGenesis, Initialization},
    };
    use arkiv_db_memory::MemoryVersionedStore;
    use arkiv_db_trie::Probe;
    use std::sync::Arc;

    /// A state that holds one stored object in two places (a chunked
    /// posting's directory under two terms) is refused by the staging walk:
    /// collection would list the directory dead when either term leaves.
    #[test]
    fn a_stored_object_referenced_twice_is_refused() {
        let store = Arc::new(MemoryVersionedStore::new());
        let Initialization::Committed(mut engine) = DurableEngine::initialize(
            store.clone(),
            EngineGenesis::new([1; 32], PriceSchedule::FIXTURE),
            Options::default(),
        )
        .unwrap() else {
            panic!("memory initialization commits")
        };
        let owner = OwnerId::new([1; 20]);
        let namespace = NamespaceId::from_ordinal(1).unwrap();
        let mut branch = engine.begin(engine.head(), None).unwrap();
        let create = WriteOp::CreateNamespace {
            name: NamespaceName::new("dup").unwrap(),
        };
        branch.execute(owner, create, Budget::unlimited()).unwrap();
        for n in 0..10u8 {
            let op = WriteOp::CreateRecord {
                namespace,
                key: RecordKey::new(&[n]).unwrap(),
                cells: vec![
                    (CellName::new("a").unwrap(), Cell::attribute(Value::U64(1))),
                    (
                        CellName::new("b").unwrap(),
                        Cell::attribute(Value::U64(u64::from(n))),
                    ),
                ],
            };
            branch.execute(owner, op, Budget::unlimited()).unwrap();
        }
        engine.prepare(branch.seal()).unwrap();
        engine.commit().unwrap();

        let state = engine.head.working().clone();
        let nodes = engine.head.nodes().clone();
        let mut probe = Probe::new();
        let leaf = state
            .catalog
            .get(&namespace, &nodes.catalog(), &mut probe)
            .unwrap()
            .unwrap();
        let terms = nodes.namespace(namespace).terms;
        let entries: Vec<_> = leaf
            .typed
            .terms
            .iter(&terms)
            .collect::<Result<_, _>>()
            .unwrap();
        let (_, chunked) = entries
            .iter()
            .find(|(_, posting)| posting.directory().is_some())
            .unwrap();
        let (other, _) = entries
            .iter()
            .find(|(_, posting)| posting.directory().is_none())
            .unwrap();
        let mut leaf = leaf.clone();
        leaf.typed.terms = leaf
            .typed
            .terms
            .insert(other, chunked.clone(), &terms, &mut probe)
            .unwrap()
            .0;
        let catalog = state
            .catalog
            .insert(&namespace, leaf, &nodes.catalog(), &mut probe)
            .unwrap()
            .0;
        let duplicated = WorkingState { catalog, ..state };
        let error = Staging::collect(
            &duplicated,
            &Options::default(),
            0,
            0,
            store.next_locator().unwrap(),
        )
        .err()
        .unwrap();
        assert!(error.to_string().contains("twice"), "{error}");
    }
}
