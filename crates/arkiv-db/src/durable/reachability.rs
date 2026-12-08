//! Read-only reachability report: which stored trie objects the head and
//! the most recent snapshots still reach, per object space.
//!
//! The report is the mark phase of a future pruning pass run without a
//! sweep. It reads the head and `Manifests` records and walks the typed
//! maps of each snapshot (catalog → each namespace's records, keys, rows
//! and terms → each chunked posting's directory; host), so it works on every file
//! with engine manifests: the engine-only, simulator and signed-node
//! profiles alike. Subtrees shared between snapshots are walked once.
//! Store totals per space are backend-specific and come from the caller
//! (for redb, `RedbStore::layout`).

use super::{DurableEngine, DurableError, collect::state_at, corrupt, read_floor, walk};
use crate::nodes::Nodes;
use arkiv_db_storage::versioned::{Locator, SpaceId, VersionedStore};
use std::{
    collections::{BTreeMap, HashSet},
    sync::Arc,
};

/// Distinct objects and their stored bytes (values only, no keys).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Reach {
    pub objects: u64,
    pub bytes: u64,
}

/// The objects reachable from the union of the `recent` newest snapshots.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReachLevel {
    /// Requested snapshot count (the head counts as one).
    pub recent: u64,
    /// The oldest snapshot walked for this level: never below the state
    /// floor, so a level may cover fewer snapshots than requested.
    pub oldest: u64,
    pub per_space: BTreeMap<SpaceId, Reach>,
}

impl ReachLevel {
    /// The sum over all spaces.
    pub fn total(&self) -> Reach {
        self.per_space
            .values()
            .fold(Reach::default(), |a, r| Reach {
                objects: a.objects + r.objects,
                bytes: a.bytes + r.bytes,
            })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReachabilityReport {
    pub head: u64,
    /// The state floor the walk was clamped to.
    pub floor: u64,
    /// The head's namespace allocator: spaces `Namespace(0..next_namespace)`
    /// are the only namespace spaces any snapshot up to the head can use.
    pub next_namespace: u64,
    /// One level per requested count, in ascending order.
    pub levels: Vec<ReachLevel>,
}

impl ReachabilityReport {
    /// Every object space a level reports or a store may hold.
    pub fn spaces(&self) -> Vec<SpaceId> {
        [SpaceId::Catalog, SpaceId::Host]
            .into_iter()
            .chain((0..self.next_namespace).map(SpaceId::Namespace))
            .collect()
    }
}

/// The objects walked so far: a locator names one immutable subtree, so a
/// subtree walked for one snapshot is not walked again for another.
#[derive(Default)]
struct Marks {
    walked: HashSet<(SpaceId, Locator)>,
    per_space: BTreeMap<SpaceId, Reach>,
}

fn snapshot(
    store: &Arc<dyn VersionedStore>,
    nodes: &Nodes,
    sequence: u64,
    marks: &mut Marks,
) -> Result<(), DurableError> {
    let (header, roots) = state_at(store.as_ref(), sequence)?;
    walk::walk(nodes, walk::roots(&header, roots)?, &mut |task| {
        if !marks.walked.insert(task.key()) {
            return Ok(false);
        }
        let bytes = store.load_object(task.space, task.at.locator)?;
        let reach = marks.per_space.entry(task.space).or_default();
        reach.objects += 1;
        reach.bytes += bytes.len() as u64;
        Ok(true)
    })?;
    Ok(())
}

/// Offline report on a store no engine has open: walks the head and then
/// ever older snapshots and reports, for each count in `recent` (each at
/// least one; the head counts as one), the distinct objects reachable from
/// the union of that many newest snapshots. Levels are clamped to the
/// durable state floor recorded with the head (no snapshot below it is
/// walked). Read-only; it never consults the decoded cache. While an engine
/// is open on the store use [`DurableEngine::reachability`], which pins the
/// oldest walked snapshot.
pub fn reachability(
    store: Arc<dyn VersionedStore>,
    recent: &[u64],
) -> Result<ReachabilityReport, DurableError> {
    let head = store
        .head()?
        .ok_or_else(|| corrupt("store has no head"))?
        .height;
    let floor = read_floor(store.as_ref(), head)?;
    walk_levels(store, head, floor, recent)
}

impl DurableEngine {
    /// [`reachability`] over this engine's store, clamped to the live state
    /// floor. The oldest snapshot walked is pinned (through an open handle)
    /// for the whole walk, so later physical deletion cannot remove what the
    /// walk still reads.
    pub fn reachability(&self, recent: &[u64]) -> Result<ReachabilityReport, DurableError> {
        let head = self.head().sequence();
        let floor = self.state_floor().sequence();
        let deepest = recent.iter().map(|n| (*n).max(1)).max().unwrap_or(1);
        let oldest = head.saturating_sub(deepest - 1).max(floor);
        let _pin = self.snapshot(crate::SnapshotId::from_sequence(oldest))?;
        walk_levels(self.context.store.clone(), head, floor, recent)
    }
}

fn walk_levels(
    store: Arc<dyn VersionedStore>,
    head: u64,
    floor: u64,
    recent: &[u64],
) -> Result<ReachabilityReport, DurableError> {
    let mut counts: Vec<u64> = recent.iter().map(|n| (*n).max(1)).collect();
    counts.sort_unstable();
    counts.dedup();
    let (head_state, _) = state_at(store.as_ref(), head)?;
    let nodes = Nodes::stored(store.clone());
    let mut marks = Marks::default();
    let mut levels = Vec::new();
    let mut walked = 0u64;
    for count in counts {
        let oldest = head.saturating_sub(count - 1).max(floor);
        while walked < count && walked <= head - oldest {
            snapshot(&store, &nodes, head - walked, &mut marks)?;
            walked += 1;
        }
        levels.push(ReachLevel {
            recent: count,
            oldest,
            per_space: marks.per_space.clone(),
        });
    }
    Ok(ReachabilityReport {
        head,
        floor,
        next_namespace: head_state.next_namespace,
        levels,
    })
}
