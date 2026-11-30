//! Display-only JSON derived from the exact successfully verified witness.
//! These fields never authorize a proof badge; the full engine verifier does.

use super::wire::{hex, pack};
use crate::value_json::to_json;
use arkiv_db::{
    B256, MapKind, NamespaceRoots, StateHeader,
    proof::{
        EqInspection, EqRequest, InspectedContainer, InspectedMapPath, InspectedPostingSet,
        RangeInspection, RangeRequest,
    },
};
use arkiv_db_trie::{IntervalDecision, NodeKind, PathChild, PathSource, PathTerminal};
use serde_json::{Value, json};

/// Inspection additionally copies node RLP into a graph. Keep its witness
/// smaller than the normal proof cap; the final JSON still has the shared
/// hard 8 MiB response cap and uses the shared four-request semaphore.
pub const INSPECT_PROOF_CAP: usize = 1024 * 1024;

fn ordinals(ids: &[arkiv_db::RecordId]) -> Vec<String> {
    ids.iter().map(|id| id.ordinal().to_string()).collect()
}

fn nibbles(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|n| char::from(b"0123456789abcdef"[usize::from(*n)]))
        .collect()
}

fn map_handle(root: B256, entries: u64) -> Value {
    json!({"root":hex(root.as_slice()),"entries":entries.to_string()})
}

fn child(child: &PathChild, slot: Option<usize>) -> Value {
    let slot = slot.map(|n| format!("{n:x}"));
    match child {
        PathChild::Empty => json!({"slot":slot,"kind":"empty"}),
        PathChild::Hash(hash) => json!({"slot":slot,"kind":"hash","hash":hex(hash.as_slice())}),
        PathChild::Inline(bytes) => json!({"slot":slot,"kind":"inline","rlp":hex(bytes)}),
    }
}

pub fn json(request: &EqRequest, inspection: &EqInspection) -> Value {
    common(
        &request.query.namespace.ordinal().to_string(),
        request.query.digest(),
        &inspection.state_header,
        inspection.namespace.as_ref(),
        &inspection.point_paths,
        inspection.posting_set.as_ref(),
        super::profile::PROOF_PROFILE,
    )
}

fn common(
    namespace_id: &str,
    query_digest: B256,
    header: &StateHeader,
    namespace: Option<&NamespaceRoots>,
    point_paths: &[InspectedMapPath],
    posting_set: Option<&InspectedPostingSet>,
    profile: &str,
) -> Value {
    let namespace = namespace.map(|ns| {
        json!({
            "id":namespace_id, "nextRecord":ns.next_record.to_string(),
            "records":map_handle(ns.records.0, ns.records.1),
            "keys":map_handle(ns.keys.0, ns.keys.1),
            "rows":map_handle(ns.rows.0, ns.rows.1),
            "terms":map_handle(ns.terms.0, ns.terms.1),
        })
    });
    let paths = point_paths
        .iter()
        .map(|path| {
            let map = match path.map {
                MapKind::Catalog => "catalog",
                MapKind::Terms => "terms",
                MapKind::Rows => "rows",
                MapKind::Keys => "keys",
                MapKind::Host => "host",
                MapKind::Records => "records",
                MapKind::Postings => "postings",
            };
            let record_id = path.record_id.map(|id| id.ordinal().to_string());
            let id = record_id
                .as_ref()
                .map_or_else(|| map.to_owned(), |id| format!("{map}:{id}"));
            let (kind, reason) = match path.trace.terminal {
                PathTerminal::Inclusion => ("inclusion", "bucket-entry"),
                PathTerminal::EmptyRoot => ("absence", "empty-root"),
                PathTerminal::NotInBucket => ("absence", "not-in-bucket"),
                PathTerminal::DivergentExtension => ("absence", "divergent-extension"),
                PathTerminal::EmptyBranchSlot => ("absence", "empty-branch-slot"),
                PathTerminal::KeyEndsAtBranch => ("absence", "key-ends-at-branch"),
            };
            let nodes = path
                .trace
                .nodes
                .iter()
                .enumerate()
                .map(|(index, node)| {
                    let kind = match node.kind {
                        NodeKind::Branch => "branch",
                        NodeKind::Extension => "extension",
                        NodeKind::Bucket => "bucket",
                    };
                    let source = match node.source {
                        PathSource::Root => "root",
                        PathSource::Hash => "hash",
                        PathSource::Inline => "inline",
                    };
                    let children = node
                        .children
                        .iter()
                        .enumerate()
                        .map(|(slot, c)| child(c, (node.kind == NodeKind::Branch).then_some(slot)))
                        .collect::<Vec<_>>();
                    json!({
                        "index": index,
                        "proofIndex": node.proof_index,
                        "depth": node.depth,
                        "source": source,
                        "hash": hex(node.hash.as_slice()),
                        "rlp": hex(&node.rlp),
                        "kind": kind,
                        "compressedPath": nibbles(&node.compressed_path),
                        "selectedNibble": node.selected_nibble.map(|n| format!("{n:x}")),
                        "children": children,
                        "weight": node.weight.map(|w| w.to_string()),
                        "entryCount": node.entries.len(),
                        "valueBytes": node.value_bytes.to_string(),
                    })
                })
                .collect::<Vec<_>>();
            json!({
                "id": id,
                "map": map,
                "namespaceId": (path.map!=MapKind::Catalog).then_some(&namespace_id),
                "recordId": record_id,
                "root": hex(path.root.as_slice()),
                "key": hex(&path.key),
                "keyNibbles": hex(&path.key)[2..],
                "suppliedNodeCount": path.supplied_nodes,
                "terminal": {"kind": kind, "reason": reason},
                "nodes": nodes,
            })
        })
        .collect::<Vec<_>>();
    // An absent term has no ids.
    let posting = posting_set.map(|posting| posting_json(posting, posting.len > 0));
    json!({
        "version": arkiv_db::LAYOUT_VERSION,
        "proofProfile": profile,
        "queryDigest": hex(query_digest.as_slice()),
        "stateComposition": {
            "stateRoot": hex(header.root().as_slice()),
            "domain": "arkiv/state/v1",
            "headerBytes": pack(header),
            "catalog": map_handle(header.catalog_root, header.catalog_len),
            "host": map_handle(header.host_root, header.host_len),
            "nextNamespace": header.next_namespace.to_string(),
            "pricingBytes": pack(&header.pricing),
            "namespace": namespace,
        },
        "pointPaths": paths,
        "postingSet": posting,
    })
}

/// Every edge, witness position and decoded leaf comes from strict traversal.
/// Outside children expose only their commitment, never invented descendants.
pub fn range_json(request: &RangeRequest, inspection: &RangeInspection) -> Value {
    let namespace_id = request.query.namespace.ordinal().to_string();
    let mut result = common(
        &namespace_id,
        request.query.digest(),
        &inspection.state_header,
        inspection.namespace.as_ref(),
        &inspection.point_paths,
        None,
        arkiv_db::proof::RANGE_PROOF_PROFILE,
    );
    let posting_sets = inspection.posting_sets.iter().map(|term| {
        let mut value = posting_json(&term.posting, true);
        value["termNodeIndex"] = json!(term.term_node_index);
        value["termKey"] = json!(hex(&term.term_key));
        value["termValue"] = to_json(&term.value);
        value["termType"] = json!(term.value.tag().name());
        value
    });
    result["postingSets"] = json!(posting_sets.collect::<Vec<_>>());
    result["interval"] = inspection
        .interval
        .as_ref()
        .map_or(Value::Null, |interval| {
            let nodes = interval_nodes(&interval.trace, &|index, _| {
                interval.leaves[index]
                    .iter()
                    .map(|leaf| {
                        json!({
                            "key": hex(&leaf.key),
                            "attribute": leaf.attribute.as_str(),
                            "valueType": leaf.tag.name(),
                            "value": leaf.value.as_ref().map(to_json),
                            "included": leaf.included,
                            "postingCount": leaf.posting_count,
                            "postingForm": if leaf.directory_root.is_some() { "chunked" } else { "direct" },
                            "postingIds": ordinals(&leaf.direct_ids),
                            "directoryRoot": leaf.directory_root.map(|root| hex(root.as_slice())),
                        })
                    })
                    .collect()
            });
            let empty_reason = if interval.range.is_empty() {
                Some("reversed-bounds")
            } else if interval.root == arkiv_db_trie::EMPTY_ROOT_HASH {
                Some("empty-root")
            } else {
                None
            };
            // Endpoints are raw term-key bytes with their own inclusivity; an
            // unbounded end has no key.
            let endpoint = |bound: &std::ops::Bound<Vec<u8>>| match bound {
                std::ops::Bound::Included(key) => {
                    (Some(hex(key)), Some(hex(key)[2..].to_owned()), Some(true))
                }
                std::ops::Bound::Excluded(key) => {
                    (Some(hex(key)), Some(hex(key)[2..].to_owned()), Some(false))
                }
                std::ops::Bound::Unbounded => (None, None, None),
            };
            let (lower, lower_nibbles, lower_inclusive) = endpoint(&interval.range.lower);
            let (upper, upper_nibbles, upper_inclusive) = endpoint(&interval.range.upper);
            json!({"id":"terms:range", "map":"terms", "namespaceId":namespace_id,
            "root":hex(interval.root.as_slice()), "lowerKey":lower, "upperKey":upper,
            "lowerKeyNibbles":lower_nibbles, "upperKeyNibbles":upper_nibbles,
            "lowerInclusive":lower_inclusive, "upperInclusive":upper_inclusive,
            "suppliedNodeCount":interval.supplied_nodes, "emptyReason":empty_reason, "nodes":nodes})
        });
    result
}

/// A verified posting: an absent term, a direct posting proven by its term
/// entry, or a chunked posting proven by a complete walk of its directory,
/// with the directory's nodes and containers.
fn posting_json(posting: &InspectedPostingSet, term_present: bool) -> Value {
    let (form, method) = match (term_present, posting.directory_root) {
        (false, _) => ("absent", "term-path"),
        (true, None) => ("direct", "term-entry"),
        (true, Some(_)) => ("chunked", "complete-directory-interval"),
    };
    let containers: std::collections::BTreeMap<u64, &InspectedContainer> = posting
        .containers
        .iter()
        .map(|container| (container.chunk, container))
        .collect();
    let directory = posting.directory.as_ref().map(|trace| {
        let nodes = interval_nodes(trace, &|_, node| {
            node.entries
                .iter()
                .map(|entry| {
                    let chunk = <[u8; 8]>::try_from(entry.key.as_slice())
                        .ok()
                        .map(u64::from_be_bytes);
                    let container = chunk.and_then(|chunk| containers.get(&chunk));
                    json!({
                        "key": hex(&entry.key),
                        "chunk": chunk.map(|chunk| chunk.to_string()),
                        "included": entry.included,
                        "containerForm": container.map(|c| if c.bitmap { "bitmap" } else { "list" }),
                        "idCount": container.map(|c| c.count),
                    })
                })
                .collect()
        });
        json!({
            "map": "postings",
            "root": posting.directory_root.map(|root| hex(root.as_slice())),
            "suppliedNodeCount": posting.supplied_nodes,
            "nodes": nodes,
        })
    });
    json!({
        "method": method,
        "termPresent": term_present,
        "form": form,
        "count": posting.ids.len(),
        "directory": directory,
        "containers": posting.containers.iter().map(|c| json!({
            "chunk": c.chunk.to_string(),
            "form": if c.bitmap { "bitmap" } else { "list" },
            "idCount": c.count,
        })).collect::<Vec<_>>(),
        "recordIds": ordinals(&posting.ids),
        "selectedRecordIds": ordinals(&posting.selected_ids),
    })
}

/// The nodes of a verified interval walk, each with the decoded entries
/// `entries` gives for it (none for a branch or extension).
fn interval_nodes(
    trace: &arkiv_db_trie::VerifiedInterval,
    entries: &dyn Fn(usize, &arkiv_db_trie::IntervalNode) -> Vec<Value>,
) -> Vec<Value> {
    // Build child links in one pass. A trace index differs from a supplied
    // witness index when an embedded inline child is visited.
    let mut links = vec![Vec::<(Option<u8>, usize)>::new(); trace.nodes.len()];
    for (index, node) in trace.nodes.iter().enumerate() {
        if let Some(parent) = node.parent_index {
            links[parent].push((node.parent_slot, index));
        }
    }
    trace
        .nodes
        .iter()
        .enumerate()
        .map(|(index, node)| {
            let n = &node.path_node;
            let kind = match n.kind {
                NodeKind::Branch => "branch",
                NodeKind::Extension => "extension",
                NodeKind::Bucket => "bucket",
            };
            let source = match n.source {
                PathSource::Root => "root",
                PathSource::Hash => "hash",
                PathSource::Inline => "inline",
            };
            let children = n
                .children
                .iter()
                .enumerate()
                .map(|(slot, c)| {
                    let edge = (n.kind == NodeKind::Branch).then_some(slot);
                    let mut value = child(c, edge);
                    value["decision"] = json!(match node.child_decisions[slot] {
                        IntervalDecision::Open => "open",
                        IntervalDecision::Outside => "outside",
                        IntervalDecision::Empty => "empty",
                    });
                    value["childIndex"] = json!(
                        links[index]
                            .iter()
                            .find(|(s, _)| *s == edge.map(|n| n as u8))
                            .map(|(_, i)| *i)
                    );
                    value
                })
                .collect::<Vec<_>>();
            let entries = entries(index, node);
            json!({
                "index": index,
                "proofIndex": n.proof_index,
                "depth": n.depth,
                "source": source,
                "hash": hex(n.hash.as_slice()),
                "rlp": hex(&n.rlp),
                "kind": kind,
                "compressedPath": nibbles(&n.compressed_path),
                "selectedNibble": Value::Null,
                "children": children,
                "weight": n.weight.map(|w| w.to_string()),
                "valueBytes": n.value_bytes.to_string(),
                "parentIndex": node.parent_index,
                "parentSlot": node.parent_slot.map(|s| format!("{s:x}")),
                "prefix": nibbles(&node.prefix),
                "entries": entries,
            })
        })
        .collect()
}
