//! Collection of the engine's trie objects by dead lists (see
//! [`arkiv_db_storage::collect`] for the store's side).
//!
//! A durable engine with a retention window collects: every commit lists
//! the objects that left the head (the [release walk](super::release)), and
//! the store deletes a list, objects and all, once the horizon passes its
//! height. The horizon is `min(durable floor, lowest pinned snapshot)`:
//! nothing a retained snapshot or an open handle can read is ever deleted.
//! None of this enters a state root, a receipt or a charge: those are
//! computed before the store sees the batch, and execution reads only the
//! head, which is always whole. An archive engine collects nothing and
//! writes no dead list.
//!
//! A file records the height its collection started at
//! ([`COLLECTS_FROM_KEY`]). An archive opened with a window starts then;
//! what left the head before stays stored, which `arkiv-proposer state
//! copy-retained` removes by copying the retained states into a new file.
//! A file that collects is never opened as an archive again.
//!
//! [`verify`] checks the whole store against its retained states: the check
//! every collecting test runs after every commit
//! ([`Options::verify_collection`](super::Options)).

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::Arc,
};

use super::{
    DurableEngine, DurableError, EngineManifest, corrupt,
    format::MANIFEST_MAX_BYTES,
    read_floor, read_roots,
    walk::{self, Task},
};
use crate::{
    nodes::Nodes,
    state::{RootLocators, StateHeader},
};
use arkiv_db_storage::{
    collect::CollectorState,
    versioned::{Locator, ObjectReader, SpaceId, StorageError, Table, VersionedStore},
};

/// Metadata name of the height from which every object that left the head
/// is on a dead list (u64 big-endian): written by the first commit that
/// collects, or with the genesis of a file that collects from the start
/// (zero).
pub const COLLECTS_FROM_KEY: &str = "engine/collects-from";

/// The height from which the store collects, if it does.
pub fn collects_from(store: &dyn VersionedStore) -> Result<Option<u64>, DurableError> {
    let Some(bytes) = store.read_record_bounded(Table::Meta, COLLECTS_FROM_KEY.as_bytes(), 8)?
    else {
        return Ok(None);
    };
    let height = <[u8; 8]>::try_from(bytes.as_slice())
        .map(u64::from_be_bytes)
        .map_err(|_| corrupt("malformed collection record"))?;
    Ok(Some(height))
}

fn manifest_at(store: &dyn VersionedStore, sequence: u64) -> Result<EngineManifest, DurableError> {
    let bytes = store
        .read_record_bounded(
            Table::Manifests,
            &sequence.to_be_bytes(),
            MANIFEST_MAX_BYTES,
        )?
        .ok_or_else(|| corrupt(format!("manifest {sequence} missing")))?;
    let manifest = EngineManifest::from_envelope(&bytes)?;
    if manifest.sequence != sequence {
        return Err(corrupt("manifest sequence association"));
    }
    Ok(manifest)
}

/// The state header and root locators of height `sequence`.
pub fn state_at(
    store: &dyn VersionedStore,
    sequence: u64,
) -> Result<(StateHeader, RootLocators), DurableError> {
    let manifest = manifest_at(store, sequence)?;
    let roots = read_roots(store, sequence)?;
    Ok((manifest.state, roots))
}

/// The state floor recorded with the store's head (zero for an archive or
/// a store without a head).
pub fn durable_floor(store: &dyn VersionedStore) -> Result<u64, DurableError> {
    match store.head()? {
        Some(head) => read_floor(store, head.height),
        None => Ok(0),
    }
}

/// What a copy to a window of `window` snapshots keeps: the head, the new
/// floor `max(durable floor, head - window)`, the states from the floor to
/// the head, and the floor record the copy must carry so that it is never
/// opened as an archive again.
#[derive(Clone, Debug)]
pub struct Retained {
    pub head: u64,
    pub floor: u64,
    /// `(height, header, roots)`, the head first.
    pub states: Vec<(u64, StateHeader, RootLocators)>,
    pub floor_record: Option<(String, Vec<u8>)>,
}

impl Retained {
    /// The metadata a copy of these states carries beyond the source's:
    /// the floor record and the collection record (the copy lists
    /// everything the head does not reach, so it collects from the start).
    pub fn meta_overrides(&self) -> Vec<(String, Vec<u8>)> {
        let mut out: Vec<_> = self.floor_record.iter().cloned().collect();
        out.push((COLLECTS_FROM_KEY.to_owned(), 0u64.to_be_bytes().to_vec()));
        out
    }
}

/// [`Retained`] for a store no engine has open.
pub fn retained(store: &dyn VersionedStore, window: u64) -> Result<Retained, DurableError> {
    let head = store
        .head()?
        .ok_or_else(|| corrupt("store has no head"))?
        .height;
    let durable = read_floor(store, head)?;
    let floor = durable.max(head.saturating_sub(window));
    let mut states = Vec::new();
    for sequence in (floor..=head).rev() {
        let (header, roots) = state_at(store, sequence)?;
        states.push((sequence, header, roots));
    }
    let floor_record = (floor > 0).then(|| {
        (
            super::retention::floor_key(head),
            floor.to_be_bytes().to_vec(),
        )
    });
    Ok(Retained {
        head,
        floor,
        states,
        floor_record,
    })
}

/// What [`walk_retained`] hands each object to: its space, locator and
/// stored form; returns whether the object is new to it.
pub type CopyObject<'a> = dyn FnMut(SpaceId, Locator, &[u8]) -> Result<bool, StorageError> + 'a;

/// Walks `retained`'s states through `reader`, head first, handing every
/// object's stored form to `copy`, which returns whether the object is new
/// to it (a locator names one immutable subtree, so an object copied
/// already is not walked again); `head_done` is called once every object
/// of the head was handed over.
pub fn walk_retained(
    reader: Arc<dyn ObjectReader>,
    retained: &Retained,
    copy: &mut CopyObject<'_>,
    head_done: &mut dyn FnMut(),
) -> Result<(), StorageError> {
    let nodes = Nodes::stored(reader.clone());
    for (index, (_, header, roots)) in retained.states.iter().enumerate() {
        walk::walk(&nodes, walk::roots(header, *roots)?, &mut |task| {
            let bytes = reader.load_object(task.space, task.at.locator)?;
            copy(task.space, task.at.locator, &bytes)
        })?;
        if index == 0 {
            head_done();
        }
    }
    Ok(())
}

/// Reads every object snapshot `sequence` reaches, through its typed maps,
/// and returns how many it read. Fails on the first missing or damaged
/// object, and on an object reached twice: the check that collection never
/// deletes what a retained snapshot needs and that no stored object has two
/// parents.
pub fn check_snapshot(store: Arc<dyn VersionedStore>, sequence: u64) -> Result<u64, String> {
    let (header, roots) = state_at(store.as_ref(), sequence).map_err(|e| e.to_string())?;
    let nodes = Nodes::stored(store);
    let seen = reach(&nodes, &header, roots, sequence)?;
    Ok(seen.len() as u64)
}

/// Every object snapshot `sequence` reaches, by space and locator (test
/// aid: a full walk); an object reached twice is an error.
pub fn reachable(
    store: Arc<dyn VersionedStore>,
    sequence: u64,
) -> Result<HashSet<(SpaceId, Locator)>, String> {
    let (header, roots) = state_at(store.as_ref(), sequence).map_err(|e| e.to_string())?;
    reach(&Nodes::stored(store), &header, roots, sequence)
}

/// Every object of the subtrees release-list entries name (test aid).
pub fn released(
    store: Arc<dyn VersionedStore>,
    entries: &[Vec<u8>],
) -> Result<HashSet<(SpaceId, Locator)>, String> {
    let nodes = Nodes::stored(store);
    let mut seen = HashSet::new();
    for entry in entries {
        let task = Task::decode(entry).map_err(|e| e.to_string())?;
        walk::walk(&nodes, vec![task], &mut |task| Ok(seen.insert(task.key())))
            .map_err(|e| e.to_string())?;
    }
    Ok(seen)
}

/// Every object a state reaches; an object reached twice is an error.
fn reach(
    nodes: &Nodes,
    header: &StateHeader,
    roots: RootLocators,
    sequence: u64,
) -> Result<HashSet<(SpaceId, Locator)>, String> {
    let mut seen = HashSet::new();
    let mut twice = None;
    walk::walk(
        nodes,
        walk::roots(header, roots).map_err(|e| e.to_string())?,
        &mut |task| {
            if !seen.insert(task.key()) {
                twice.get_or_insert(*task);
                return Ok(false);
            }
            Ok(true)
        },
    )
    .map_err(|error| format!("state {sequence}: {error}"))?;
    if let Some(task) = twice {
        return Err(format!(
            "state {sequence} references the {:?} object at locator {} in {:?} twice",
            task.map, task.at.locator, task.space
        ));
    }
    Ok(seen)
}

/// What [`verify`] found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Verified {
    /// The states walked: from the durable floor to the head.
    pub states: u64,
    /// Objects the retained states reach (their union).
    pub reachable: u64,
    /// Objects on dead lists, and in released subtrees, not yet deleted.
    pub dead: u64,
    pub released: u64,
}

/// Checks a store's objects against its retained states, reading the whole
/// store: tests and small stores only.
///
/// - no retained state reaches an object twice, and every object it reaches
///   is stored and sound;
/// - every dead-listed object is stored, listed once, and reached by no
///   retained state at or above its list's height; the release list's
///   subtrees are stored and the head reaches none of them;
/// - the store holds exactly the retained states' objects, the listed ones
///   and the released subtrees, all below the counter;
/// - the collector's counters agree with what is stored.
pub fn verify(store: Arc<dyn VersionedStore>) -> Result<Verified, String> {
    let fail = |e: DurableError| e.to_string();
    let head = store
        .head()
        .map_err(|e| e.to_string())?
        .ok_or("store has no head")?
        .height;
    let floor = read_floor(store.as_ref(), head).map_err(fail)?;
    let dump = store.dump().map_err(|e| e.to_string())?;
    let nodes = Nodes::stored(store.clone());
    let mut states = BTreeMap::new();
    for sequence in floor..=head {
        let (header, roots) = state_at(store.as_ref(), sequence).map_err(fail)?;
        states.insert(sequence, reach(&nodes, &header, roots, sequence)?);
    }
    let mut expected: HashSet<(SpaceId, Locator)> = states.values().flatten().copied().collect();
    let reachable = expected.len() as u64;
    let mut listed = HashMap::new();
    for (height, list) in &dump.dead {
        for key in list {
            if listed.insert(*key, *height).is_some() {
                return Err(format!("object {key:?} is listed dead twice"));
            }
            if !dump.objects.contains_key(key) {
                return Err(format!(
                    "dead-listed object {key:?} of {height} is not stored"
                ));
            }
            if let Some((at, _)) = states
                .range(height..)
                .find(|(_, state)| state.contains(key))
            {
                return Err(format!(
                    "object {key:?} is listed dead at {height} but state {at} reaches it"
                ));
            }
            expected.insert(*key);
        }
    }
    let mut released = HashSet::new();
    for entry in dump.release.values() {
        let task = Task::decode(entry).map_err(|e| e.to_string())?;
        walk::walk(&nodes, vec![task], &mut |task| {
            Ok(released.insert(task.key()))
        })
        .map_err(|error| format!("released subtree: {error}"))?;
    }
    if let Some(key) = released.iter().find(|key| states[&head].contains(key)) {
        return Err(format!("the head reaches the released object {key:?}"));
    }
    let released_count = released
        .iter()
        .filter(|key| !expected.contains(key))
        .count() as u64;
    expected.extend(released);
    let stored: HashSet<(SpaceId, Locator)> = dump.objects.keys().copied().collect();
    if let Some(key) = stored.difference(&expected).next() {
        return Err(format!(
            "object {key:?} is stored, but no retained state reaches it and no list names it \
             ({} stored, {} expected)",
            stored.len(),
            expected.len()
        ));
    }
    if let Some(key) = expected.difference(&stored).next() {
        return Err(format!("object {key:?} is expected but not stored"));
    }
    if let Some((key, _)) = dump
        .objects
        .iter()
        .find(|((_, locator), _)| *locator >= dump.next_locator)
    {
        return Err(format!("object {key:?} is at or above the counter"));
    }
    let collector = dump.collector;
    let bytes: u64 = dump.objects.values().map(|bytes| bytes.len() as u64).sum();
    let dead: u64 = dump.dead.values().map(|list| list.len() as u64).sum();
    let counted = CollectorState {
        stored_objects: stored.len() as u64,
        stored_bytes: bytes,
        dead_objects: dead,
        dead_lists: dump.dead.len() as u64,
        release_entries: dump.release.len() as u64,
        ..collector
    };
    if counted != collector {
        return Err(format!(
            "collector counters {collector:?} disagree with the store ({counted:?})"
        ));
    }
    Ok(Verified {
        states: states.len() as u64,
        reachable,
        dead,
        released: released_count,
    })
}

impl DurableEngine {
    /// Whether this engine's commits collect: a retention window.
    pub fn collects_garbage(&self) -> bool {
        self.collects
    }

    /// The store's object and collection counters, kept by the commits
    /// themselves: reading them walks nothing.
    pub fn collector(&self) -> Result<CollectorState, DurableError> {
        Ok(self.context.store.collector()?)
    }

    /// The release walks of this engine's prepared commits (no store read).
    pub fn release_walks(&self) -> super::ReleaseWalks {
        self.release
    }

    /// The height from which the store's commits list everything that
    /// leaves the head; `None` if it never collected.
    pub fn collects_from(&self) -> Option<u64> {
        self.collects_from
    }

    /// The deletion horizon the next commit would use:
    /// `min(durable floor, lowest pinned snapshot)`.
    pub fn gc_horizon(&self) -> u64 {
        let durable = self.retention.durable();
        self.retention
            .lowest_pinned()
            .map_or(durable, |pin| pin.min(durable))
    }
}
