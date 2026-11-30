//! Read-only diagnostic tree traversal. Never accepts arbitrary object IDs.
use arkiv_db_storage::versioned::StorageError;
use arkiv_db_trie::{ExploreNode, MerkleMap, Probe, TrieKey, TrieValue};

use crate::{
    codec::B256,
    layout::{NamespaceState, Posting, TermKey},
    namespace::{NamespaceDescriptor, NamespaceId},
    nodes::corrupt,
    posting::{Container, id_at},
    record::{Cell, CellName, RecordId},
};

use super::Snapshot;

/// Maximum traversal steps, derived from the selected state layout.
pub const MAX_TREE_PATH: usize = <TermKey as TrieKey>::MAX_LEN * 2;
/// Most record ids a decoded container lists; its `count` says how many it
/// holds.
pub const MAX_EXPLORED_IDS: usize = 256;

#[derive(Clone, Debug)]
pub enum ExploredLeaf {
    Namespace {
        descriptor: NamespaceDescriptor,
        maps: Vec<(&'static str, B256, u64)>,
    },
    /// A term entry: its posting's id count and, for a direct posting, its
    /// ids, or, for a chunked posting, its directory root.
    Term {
        attribute: String,
        tag: crate::TypeTag,
        value: Option<crate::Value>,
        count: u64,
        ids: Vec<u64>,
        directory: Option<B256>,
    },
    RecordId(u64),
    /// A container of a posting directory: its chunk, its form (bitmap or
    /// list), its id count and its first [`MAX_EXPLORED_IDS`] ids.
    Container {
        chunk: u64,
        bitmap: bool,
        count: u64,
        ids: Vec<u64>,
    },
    Row {
        id: u64,
        key: Vec<u8>,
        cells: Vec<(CellName, Cell)>,
    },
}
#[derive(Clone, Debug)]
pub struct ExploredMap {
    pub root: B256,
    /// The map's entry count; for a posting directory, the posting's id
    /// count (its term entry records ids, not chunks).
    pub count: u64,
    pub node: Option<ExploreNode>,
    pub decoded: Option<ExploredLeaf>,
}
impl Snapshot {
    /// Bounded diagnostics for catalog and namespace maps. Host state stays private.
    /// None means namespace/path not found; empty maps have node=None.
    pub fn explore_tree(
        &self,
        kind: &str,
        namespace: Option<NamespaceId>,
        path: &[u8],
        term_path: &[u8],
    ) -> Result<Option<ExploredMap>, StorageError> {
        if path.len() > MAX_TREE_PATH || term_path.len() > MAX_TREE_PATH {
            return Ok(None);
        }
        fn view<K: TrieKey, V: TrieValue + Send + Sync + 'static>(
            m: &MerkleMap<K, V>,
            path: &[u8],
            loader: &crate::nodes::Loader<'_>,
        ) -> Result<Option<ExploredMap>, StorageError> {
            let node = m.explore(path, loader).map_err(|e| e.0)?;
            if node.is_none() && (!m.is_empty() || !path.is_empty()) {
                return Ok(None);
            }
            Ok(Some(ExploredMap {
                root: m.root_hash(),
                count: m.len(),
                node,
                decoded: None,
            }))
        }
        let state = &self.state.state;
        let nodes = &self.state.nodes;
        let mut result = if kind == "catalog" {
            view(&state.catalog, path, &nodes.catalog())?
        } else {
            let Some(ns) = namespace else { return Ok(None) };
            let Some(n) = state.namespace(nodes, ns)? else {
                return Ok(None);
            };
            let l = nodes.namespace(ns);
            match kind {
                "records" => view(&n.records, path, &l.records)?,
                "keys" => view(&n.typed.keys, path, &l.keys)?,
                "rows" => view(&n.typed.rows, path, &l.rows)?,
                "terms" => view(&n.typed.terms, path, &l.terms)?,
                "postings" => {
                    let Some(term) = n
                        .typed
                        .terms
                        .explore(term_path, &l.terms)
                        .map_err(|e| e.0)?
                    else {
                        return Ok(None);
                    };
                    let Some(key) = term.key else { return Ok(None) };
                    let key = TermKey::decode(&key).map_err(|e| corrupt(e.to_string()))?;
                    let posting = n
                        .typed
                        .terms
                        .get(&key, &l.terms, &mut Probe::new())
                        .map_err(|e| e.0)?
                        .ok_or_else(|| corrupt("explored term disappeared"))?;
                    // A direct posting has no directory: its ids are in its
                    // term entry.
                    let Some(directory) = posting.directory() else {
                        return Ok(None);
                    };
                    view(directory, path, &l.postings)?.map(|map| ExploredMap {
                        count: posting.len(),
                        ..map
                    })
                }
                _ => return Ok(None),
            }
        };
        if let Some(map) = &mut result
            && let Some(node) = &map.node
            && let (Some(value), Some(key)) = (&node.value, &node.key)
        {
            map.decoded = match kind {
                "catalog" => {
                    let n = NamespaceState::decode(value).map_err(|e| corrupt(e.to_string()))?;
                    if n.descriptor.id.to_bytes().as_slice() != key {
                        return Err(corrupt("catalog leaf ID mismatch"));
                    }
                    Some(ExploredLeaf::Namespace {
                        descriptor: n.descriptor,
                        maps: vec![
                            ("records", n.records.root_hash(), n.records.len()),
                            ("keys", n.typed.keys.root_hash(), n.typed.keys.len()),
                            ("rows", n.typed.rows.root_hash(), n.typed.rows.len()),
                            ("terms", n.typed.terms.root_hash(), n.typed.terms.len()),
                        ],
                    })
                }
                "terms" => {
                    let t = TermKey::decode(key).map_err(|e| corrupt(e.to_string()))?;
                    let p = Posting::decode(value).map_err(|e| corrupt(e.to_string()))?;
                    Some(ExploredLeaf::Term {
                        attribute: t.name.as_str().into(),
                        tag: t.tag,
                        value: t
                            .value
                            .as_ref()
                            .and_then(|v| crate::Value::from_term_bytes(t.tag, v)),
                        count: p.len(),
                        ids: match &p {
                            Posting::Direct(ids) => ids.iter().map(|id| id.ordinal()).collect(),
                            Posting::Chunked { .. } => Vec::new(),
                        },
                        directory: p.directory_root(),
                    })
                }
                "keys" => Some(ExploredLeaf::RecordId(
                    <RecordId as TrieValue>::decode(value)
                        .map_err(|e| corrupt(e.to_string()))?
                        .ordinal(),
                )),
                "postings" => {
                    let chunk =
                        <u64 as TrieKey>::decode(key).map_err(|e| corrupt(e.to_string()))?;
                    let container =
                        Container::decode_strict(value).map_err(|e| corrupt(e.to_string()))?;
                    let ids = container
                        .lows()
                        .into_iter()
                        .take(MAX_EXPLORED_IDS)
                        .map(|low| {
                            id_at(chunk, low)
                                .map(RecordId::ordinal)
                                .ok_or_else(|| corrupt("a container names no record id"))
                        })
                        .collect::<Result<_, _>>()?;
                    Some(ExploredLeaf::Container {
                        chunk,
                        bitmap: container.is_bitmap(),
                        count: container.len() as u64,
                        ids,
                    })
                }
                "rows" => {
                    let r = crate::layout::StoredRecord::decode(value)
                        .map_err(|e| corrupt(e.to_string()))?;
                    Some(ExploredLeaf::Row {
                        id: <RecordId as TrieKey>::decode(key)
                            .map_err(|e| corrupt(e.to_string()))?
                            .ordinal(),
                        key: r.key.as_bytes().to_vec(),
                        cells: r.cells.to_vec(),
                    })
                }
                _ => None,
            };
        }
        Ok(result)
    }
}
