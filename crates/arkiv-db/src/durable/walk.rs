//! Walking a committed state's stored objects by locator, with the maps'
//! types.
//!
//! Every stored object belongs to one map of one space, and the map's kind
//! says what its values are: catalog values ([`NamespaceState`]) name the
//! roots of four maps in their namespace's space, term values ([`Posting`])
//! may name a posting directory's root, and no other value names anything.
//! So a walk carries, for each object, its space, its map kind and whether
//! it is a node or a value object ([`Task`]), and [`expand`] lists what it
//! references from the typed decoding, never by guessing from bytes. The
//! release walk, the collection verifier, the snapshot check and the copy
//! of the retained states all walk this way.

use std::sync::Arc;

use arkiv_db_storage::versioned::{Locator, SpaceId, StorageError, StorageErrorKind};
use arkiv_db_trie::{NodeBox, NodeLoader, Reference, StoredRef, TrieValue};

use crate::{
    layout::{Blob, NamespaceState, Posting, StoredRecord},
    namespace::NamespaceId,
    nodes::{LoadError, Nodes},
    posting::Container,
    record::RecordId,
    state::{MapKind, RootLocators, StateHeader},
};

/// One stored object of a state, as a walk meets it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Task {
    pub(crate) space: SpaceId,
    pub(crate) map: MapKind,
    pub(crate) at: StoredRef,
    /// A value object (else a node).
    pub(crate) value: bool,
    /// The root of a namespace's map, named by the catalog value of that
    /// namespace.
    pub(crate) namespace_root: Option<NamespaceId>,
}

impl Task {
    /// The node at `at` of map `map` in `space`.
    pub(crate) const fn node(space: SpaceId, map: MapKind, at: StoredRef) -> Self {
        Self {
            space,
            map,
            at,
            value: false,
            namespace_root: None,
        }
    }

    /// The `(space, locator)` the store keys this object by.
    pub(crate) const fn key(&self) -> (SpaceId, Locator) {
        (self.space, self.at.locator)
    }

    /// The release-list entry naming this object's subtree:
    /// `space (9 bytes) ‖ map (1) ‖ locator (8) ‖ id (32)`, a node only.
    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(ENTRY_LEN);
        out.extend_from_slice(&arkiv_db_storage::collect::space_key(self.space));
        out.push(self.map.index() as u8 | if self.value { 0x80 } else { 0 });
        out.extend_from_slice(&self.at.locator.to_be_bytes());
        out.extend_from_slice(self.at.id.as_slice());
        out
    }

    /// Decodes [`Self::encode`].
    pub(crate) fn decode(bytes: &[u8]) -> Result<Self, StorageError> {
        let corrupt = || StorageError::new(StorageErrorKind::Corrupt, "malformed release entry");
        if bytes.len() != ENTRY_LEN {
            return Err(corrupt());
        }
        let space = arkiv_db_storage::collect::split_space_key(&bytes[..9])?;
        let map = *MapKind::ALL
            .get(usize::from(bytes[9] & 0x7f))
            .ok_or_else(corrupt)?;
        let locator = u64::from_be_bytes(bytes[10..18].try_into().expect("8 bytes"));
        if locator == 0 {
            return Err(corrupt());
        }
        Ok(Self {
            space,
            map,
            at: StoredRef::new(crate::B256::from_slice(&bytes[18..]), locator),
            value: bytes[9] & 0x80 != 0,
            namespace_root: None,
        })
    }
}

/// Length of a release-list entry ([`Task::encode`]).
const ENTRY_LEN: usize = 9 + 1 + 8 + 32;

/// The tasks of a committed state's two roots.
pub(crate) fn roots(header: &StateHeader, roots: RootLocators) -> Result<Vec<Task>, StorageError> {
    let corrupt = |what: &str| {
        StorageError::new(
            StorageErrorKind::Corrupt,
            format!("the state's {what} root has no locator"),
        )
    };
    let mut out = Vec::with_capacity(2);
    if header.catalog_len > 0 {
        let locator = roots.catalog.ok_or_else(|| corrupt("catalog"))?;
        out.push(Task::node(
            SpaceId::Catalog,
            MapKind::Catalog,
            StoredRef::new(header.catalog_root, locator),
        ));
    }
    if header.host_len > 0 {
        let locator = roots.host.ok_or_else(|| corrupt("host map"))?;
        out.push(Task::node(
            SpaceId::Host,
            MapKind::Host,
            StoredRef::new(header.host_root, locator),
        ));
    }
    Ok(out)
}

/// The roots of a namespace's non-empty maps, as its catalog value names
/// them.
pub(crate) fn namespace_roots(leaf: &NamespaceState) -> Result<Vec<Task>, StorageError> {
    let space = SpaceId::Namespace(leaf.descriptor.id.ordinal());
    let mut out = Vec::with_capacity(4);
    for (map, root) in [
        (MapKind::Records, leaf.records.stored_root()),
        (MapKind::Keys, leaf.typed.keys.stored_root()),
        (MapKind::Rows, leaf.typed.rows.stored_root()),
        (MapKind::Terms, leaf.typed.terms.stored_root()),
    ] {
        let Some(at) = root else {
            continue;
        };
        if !at.is_located() {
            return Err(StorageError::new(
                StorageErrorKind::Corrupt,
                "a stored namespace map without a locator",
            ));
        }
        out.push(Task {
            namespace_root: Some(leaf.descriptor.id),
            ..Task::node(space, map, at)
        });
    }
    Ok(out)
}

/// The directory root a chunked posting names.
fn posting_root(posting: &Posting, space: SpaceId) -> Option<Task> {
    let at = posting.directory()?.stored_root()?;
    Some(Task::node(space, MapKind::Postings, at))
}

fn storage(error: LoadError) -> StorageError {
    error.0
}

/// Loads the node `task` names and pushes a task for everything it
/// references: child nodes, value objects, and the nested roots of the
/// values it holds.
fn node<V: TrieValue + Send + Sync + 'static>(
    nodes: &Nodes,
    task: &Task,
    out: &mut Vec<Task>,
    inline: &mut dyn FnMut(&V, &mut Vec<Task>),
) -> Result<(), StorageError> {
    let loader = nodes.loader(task.space, task.map);
    let node: Arc<NodeBox<V>> = NodeLoader::<V>::load(&loader, &task.at).map_err(storage)?;
    node.references(&mut |reference| match reference {
        Reference::Node(at) => out.push(Task::node(task.space, task.map, at)),
        Reference::Value(at) => out.push(Task {
            value: true,
            ..Task::node(task.space, task.map, at)
        }),
        Reference::Inline(value) => inline(value, out),
    });
    Ok(())
}

/// Pushes a task for everything the object of `task` references. A node is
/// loaded (and checked against its id); a value object is loaded only when
/// its map's values name nested roots (catalog values), and otherwise
/// references nothing.
pub(crate) fn expand(nodes: &Nodes, task: &Task, out: &mut Vec<Task>) -> Result<(), StorageError> {
    let space = task.space;
    match (task.map, task.value) {
        (MapKind::Catalog, true) => {
            let loader = nodes.loader(space, task.map);
            let leaf: NamespaceState =
                NodeLoader::<NamespaceState>::load_value(&loader, &task.at).map_err(storage)?;
            out.extend(namespace_roots(&leaf)?);
            Ok(())
        }
        (_, true) => Ok(()),
        (MapKind::Catalog, false) => node::<NamespaceState>(nodes, task, out, &mut |_, _| {}),
        (MapKind::Host, false) | (MapKind::Records, false) => {
            node::<Blob>(nodes, task, out, &mut |_, _| {})
        }
        (MapKind::Keys, false) => node::<RecordId>(nodes, task, out, &mut |_, _| {}),
        (MapKind::Rows, false) => node::<StoredRecord>(nodes, task, out, &mut |_, _| {}),
        (MapKind::Terms, false) => node::<Posting>(nodes, task, out, &mut |posting, out| {
            out.extend(posting_root(posting, space));
        }),
        (MapKind::Postings, false) => node::<Container>(nodes, task, out, &mut |_, _| {}),
    }
}

/// Pushes a task for everything the object of `task` references, decoding
/// its stored form `bytes` (checked against the id) instead of loading it;
/// for walks that read every object's bytes anyway (a copy).
pub(crate) fn children(task: &Task, bytes: &[u8], out: &mut Vec<Task>) -> Result<(), StorageError> {
    fn decoded<V: TrieValue>(
        task: &Task,
        bytes: &[u8],
        out: &mut Vec<Task>,
        inline: &mut dyn FnMut(&V, &mut Vec<Task>),
    ) -> Result<(), StorageError> {
        let node = NodeBox::<V>::decode_stored(&task.at, bytes).map_err(corrupt)?;
        node.references(&mut |reference| match reference {
            Reference::Node(at) => out.push(Task::node(task.space, task.map, at)),
            Reference::Value(at) => out.push(Task {
                value: true,
                ..Task::node(task.space, task.map, at)
            }),
            Reference::Inline(value) => inline(value, out),
        });
        Ok(())
    }
    let space = task.space;
    match (task.map, task.value) {
        (MapKind::Catalog, true) => {
            let leaf: NamespaceState =
                arkiv_db_trie::decode_stored_value(&task.at, bytes).map_err(corrupt)?;
            out.extend(namespace_roots(&leaf)?);
            Ok(())
        }
        (_, true) => {
            // A value that names no nested root: its stored form is its
            // canonical part alone, which must hash to the id.
            let (canonical, table) = arkiv_db_trie::split_stored(bytes).map_err(|reason| {
                corrupt(arkiv_db_trie::TrieError::Malformed {
                    id: task.at.id,
                    reason,
                })
            })?;
            if !table.is_empty() || alloy_primitives::keccak256(canonical) != task.at.id {
                return Err(corrupt(arkiv_db_trie::TrieError::HashMismatch {
                    id: task.at.id,
                }));
            }
            Ok(())
        }
        (MapKind::Catalog, false) => decoded::<NamespaceState>(task, bytes, out, &mut |_, _| {}),
        (MapKind::Host, false) | (MapKind::Records, false) => {
            decoded::<Blob>(task, bytes, out, &mut |_, _| {})
        }
        (MapKind::Keys, false) => decoded::<RecordId>(task, bytes, out, &mut |_, _| {}),
        (MapKind::Rows, false) => decoded::<StoredRecord>(task, bytes, out, &mut |_, _| {}),
        (MapKind::Terms, false) => decoded::<Posting>(task, bytes, out, &mut |posting, out| {
            out.extend(posting_root(posting, space));
        }),
        (MapKind::Postings, false) => decoded::<Container>(task, bytes, out, &mut |_, _| {}),
    }
}

fn corrupt(error: arkiv_db_trie::TrieError) -> StorageError {
    StorageError::new(StorageErrorKind::Corrupt, error.to_string())
}

/// Walks every object a state reaches from `start`, depth first, calling
/// `visit` before expanding each; `visit` returning `false` skips the
/// object's subtree (and, for a value object, its value).
pub(crate) fn walk(
    nodes: &Nodes,
    start: Vec<Task>,
    visit: &mut dyn FnMut(&Task) -> Result<bool, StorageError>,
) -> Result<(), StorageError> {
    let mut stack = start;
    stack.reverse();
    let mut children = Vec::new();
    while let Some(task) = stack.pop() {
        if !visit(&task)? {
            continue;
        }
        children.clear();
        expand(nodes, &task, &mut children)?;
        stack.extend(children.drain(..).rev());
    }
    Ok(())
}
