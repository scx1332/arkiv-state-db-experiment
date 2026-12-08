//! The release walk: what a commit makes unreachable from the head.
//!
//! Objects are not shared: every stored object has exactly one parent in
//! any one state (the staging walk refuses a commit that would reference a
//! stored object twice). So the objects that leave the head in a commit are
//! exactly the stored objects of the old head that no object or root of the
//! new head references:
//!
//! - start at the old head's roots; an object the new state keeps (one the
//!   staging walk reported, [`super::prepare::Staging::kept`]) is live and
//!   the walk stops there, since nothing below it changed;
//! - any other object is dead: it goes on the commit's dead list, and the
//!   walk continues into what it references (children, value objects, the
//!   nested roots its values name). With one parent per object, a child of
//!   a dead object is live only if the new state keeps it.
//!
//! The walk visits the paths the commit replaced, which its updates loaded
//! moments before (cache hits), and the subtrees it dropped. A namespace map
//! whose new counterpart is empty was dropped whole: none of its objects can
//! be kept, so its root goes on the store's release list instead, and later
//! commits walk such subtrees within [`super::Options::gc_release_budget`]
//! objects, listing what they reach on their own dead lists. That only
//! delays deletion. A posting directory a term drops is walked at once: the
//! commit removed every id of it (down to the direct form or to none), so
//! the walk is no larger than the work the commit did.
//!
//! The walk compares two states, not the operations between them, so
//! rollbacks and checkpoints inside a branch do not matter.

use std::collections::HashSet;

use arkiv_db_storage::{
    collect::Collect,
    versioned::{Locator, SpaceId, StorageError, VersionedStore},
};
use arkiv_db_trie::Probe;

use super::walk::{Task, expand};
use crate::{engine::WorkingState, nodes::Nodes, state::MapKind};

/// What one commit's collection lists and walks, before the store adds the
/// horizon and the deletion budget.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Released {
    pub(crate) collect: Collect,
    /// Objects the walk of the replaced paths visited.
    pub(crate) replaced: u64,
    /// Objects the walk of the release list visited.
    pub(crate) released: u64,
}

/// The objects that leave the head when `new` replaces `old` (both read
/// through `nodes`), given the committed objects the new state keeps; and
/// the release list's next `budget` objects.
pub(crate) fn release(
    old: &WorkingState,
    new: &WorkingState,
    nodes: &Nodes,
    kept: &HashSet<(SpaceId, Locator)>,
    store: &dyn VersionedStore,
    budget: u64,
) -> Result<Released, StorageError> {
    let mut out = Released::default();
    let roots = old_roots(old)?;
    let mut stack: Vec<Task> = roots;
    let mut children = Vec::new();
    while let Some(task) = stack.pop() {
        if kept.contains(&task.key()) {
            continue;
        }
        if let Some(namespace) = task.namespace_root
            && dropped(new, nodes, namespace, task.map)?
        {
            out.collect.release_push.push(task.encode());
            continue;
        }
        out.collect.dead.push(task.key());
        out.replaced += 1;
        children.clear();
        expand(nodes, &task, &mut children)?;
        stack.append(&mut children);
    }
    walk_released(store, nodes, budget, &mut out)?;
    Ok(out)
}

/// The tasks of a stored state's roots (the old head's).
fn old_roots(old: &WorkingState) -> Result<Vec<Task>, StorageError> {
    let mut out = Vec::with_capacity(2);
    for (space, map, root) in [
        (
            SpaceId::Catalog,
            MapKind::Catalog,
            old.catalog.stored_root(),
        ),
        (SpaceId::Host, MapKind::Host, old.host.stored_root()),
    ] {
        match root {
            Some(at) if at.is_located() => out.push(Task::node(space, map, at)),
            Some(_) => {
                return Err(StorageError::new(
                    arkiv_db_storage::versioned::StorageErrorKind::Corrupt,
                    "the head's root has no locator",
                ));
            }
            None => {}
        }
    }
    Ok(out)
}

/// Whether the namespace's map `map` is empty in the new state: its old
/// root then names a subtree no new object can reference.
fn dropped(
    new: &WorkingState,
    nodes: &Nodes,
    namespace: crate::namespace::NamespaceId,
    map: MapKind,
) -> Result<bool, StorageError> {
    let leaf = new
        .catalog
        .get(&namespace, &nodes.catalog(), &mut Probe::new())
        .map_err(|error| error.0)?;
    let Some(leaf) = leaf else {
        return Ok(true);
    };
    Ok(match map {
        MapKind::Records => leaf.records.is_empty(),
        MapKind::Keys => leaf.typed.keys.is_empty(),
        MapKind::Rows => leaf.typed.rows.is_empty(),
        MapKind::Terms => leaf.typed.terms.is_empty(),
        _ => false,
    })
}

/// Walks the release list's subtrees, lowest sequence first, listing every
/// object dead, until `budget` objects are listed; a subtree cut short
/// leaves its unwalked part on the list as new entries.
fn walk_released(
    store: &dyn VersionedStore,
    nodes: &Nodes,
    budget: u64,
    out: &mut Released,
) -> Result<(), StorageError> {
    if budget == 0 {
        return Ok(());
    }
    // An entry is one subtree; reading as many entries as objects the
    // budget allows is enough.
    let limit = usize::try_from(budget).unwrap_or(usize::MAX);
    let entries = store.release_entries(limit)?;
    let mut children = Vec::new();
    for (sequence, entry) in entries {
        if out.released >= budget {
            break;
        }
        out.collect.release_pop.push(sequence);
        let mut stack = vec![Task::decode(&entry)?];
        while let Some(task) = stack.pop() {
            if out.released >= budget {
                // The rest waits for later commits.
                stack.push(task);
                out.collect
                    .release_push
                    .extend(stack.drain(..).map(|task| task.encode()));
                break;
            }
            out.collect.dead.push(task.key());
            out.released += 1;
            children.clear();
            expand(nodes, &task, &mut children)?;
            stack.append(&mut children);
        }
    }
    Ok(())
}
