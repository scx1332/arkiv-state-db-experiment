//! Diagnostic full-node tree reads; these responses are not light-node proofs.

use super::{Node, Shared, snapshot};
use crate::http::json_body;
use crate::{
    signed::{Error, ErrorCode, Result},
    simulator::wire::{REQUEST_CAP, hex, number, pack},
    value_json::to_json,
};
use arkiv_db::{
    NamespaceId,
    engine::explore::{ExploredLeaf, MAX_TREE_PATH},
};
use arkiv_db_trie::NodeKind;
use axum::body::Body;
use serde::Deserialize;
use serde_json::{Value as Json, json};
use tokio::sync::OwnedSemaphorePermit;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Request {
    height: String,
    #[serde(default = "catalog")]
    map: String,
    namespace: Option<String>,
    #[serde(default)]
    path: Vec<u8>,
    #[serde(default)]
    term_path: Vec<u8>,
}

fn catalog() -> String {
    "catalog".into()
}

fn nibbles(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|n| char::from(b"0123456789abcdef"[usize::from(*n)]))
        .collect()
}

/// A detached read (see [`super::super::reads`]): the request's admission
/// permit is released once a read permit is held, and the tree is walked
/// after the node lock is released.
pub(super) async fn handle(
    rt: Shared,
    body: Body,
    admission: OwnedSemaphorePermit,
) -> Result<Json> {
    let q: Request = json_body(body, REQUEST_CAP).await?;
    if !matches!(
        q.map.as_str(),
        "catalog" | "records" | "keys" | "rows" | "terms" | "postings"
    ) || q.path.len() > MAX_TREE_PATH
        || q.term_path.len() > MAX_TREE_PATH
        || q.path.iter().chain(&q.term_path).any(|n| *n > 16)
        || (q.map != "postings" && !q.term_path.is_empty())
        || (q.map == "catalog" && q.namespace.is_some())
    {
        return Err(ErrorCode::InvalidRequest.into());
    }
    let ns = q
        .namespace
        .as_deref()
        .map(number)
        .transpose()?
        .map(|n| NamespaceId::from_ordinal(n).ok_or(Error::from(ErrorCode::InvalidRequest)))
        .transpose()?;
    if q.map != "catalog" && ns.is_none() {
        return Err(ErrorCode::InvalidRequest.into());
    }
    let height = number(&q.height)?;
    let admitted = rt.reads.admit()?.describe(|| {
        json!({
            "height": height,
            "map": q.map,
            "namespace": ns.map(NamespaceId::ordinal),
            "path": &q.path,
            "termPath": &q.term_path,
        })
    });
    drop(admission);
    admitted
        .run("state/explore", move || {
            let (certificate, s, identity) = {
                let node = rt.read_node()?;
                let Node::Full(host) = &*node else {
                    return Err(ErrorCode::UnsupportedNodeRole.into());
                };
                (
                    host.certificate(height)?,
                    host.state(height)?,
                    host.identity.clone(),
                )
            };
            let h = s.state_header();
            if h.root() != certificate.header.state_root {
                return Err(ErrorCode::InvalidProof.into());
            }
            let m = s
                .explore_tree(&q.map, ns, &q.path, &q.term_path)?
                .ok_or(ErrorCode::TreePathNotFound)?;
            // Values can carry payloads. Bound bytes before hexadecimal/JSON amplification.
            let node_bytes = m
                .node
                .as_ref()
                .map_or(0, |n| n.rlp.len() + n.value.as_ref().map_or(0, Vec::len));
            if node_bytes > 384 * 1024 {
                return Err(ErrorCode::ResponseTooLarge.into());
            }
            let decoded = match m.decoded {
                None => Json::Null,
                Some(ExploredLeaf::Namespace { descriptor, maps }) => {
                    let maps = maps
                        .into_iter()
                        .map(|(kind, root, count)| {
                            json!({
                                "kind": kind,
                                "root": hex(root.as_slice()),
                                "count": count.to_string(),
                            })
                        })
                        .collect::<Vec<_>>();
                    json!({
                        "namespace": descriptor.id.ordinal().to_string(),
                        "name": descriptor.name.as_str(),
                        "owner": hex(descriptor.owner.as_bytes()),
                        "maps": maps,
                    })
                }
                Some(ExploredLeaf::Term {
                    attribute,
                    tag,
                    value,
                    count,
                    ids,
                    directory,
                }) => json!({
                    "attribute": attribute,
                    "valueType": tag.name(),
                    "value": value.as_ref().map(to_json),
                    "existence": value.is_none(),
                    "postingCount": count.to_string(),
                    "postingForm": if directory.is_some() { "chunked" } else { "direct" },
                    "postingIds": ids.iter().map(u64::to_string).collect::<Vec<_>>(),
                    "directoryRoot": directory.map(|root| hex(root.as_slice())),
                    "termPath": q.path,
                }),
                Some(ExploredLeaf::RecordId(id)) => json!({"recordId":id.to_string()}),
                Some(ExploredLeaf::Container {
                    chunk,
                    bitmap,
                    count,
                    ids,
                }) => json!({
                    "chunk": chunk.to_string(),
                    "containerForm": if bitmap { "bitmap" } else { "list" },
                    "idCount": count.to_string(),
                    "recordIds": ids.iter().map(u64::to_string).collect::<Vec<_>>(),
                    "idsTruncated": count > ids.len() as u64,
                }),
                Some(ExploredLeaf::Row { id, key, cells }) => {
                    let cell_count = cells.len();
                    let cells = cells
                        .into_iter()
                        .map(|(name, cell)| {
                            let (value, truncated, byte_length) = match &cell.value {
                                arkiv_db::Value::Bytes(b) => (
                                    json!(hex(&b[..b.len().min(32)])),
                                    b.len() > 32,
                                    Some(b.len()),
                                ),
                                arkiv_db::Value::Str(s) => {
                                    let preview: String = s.chars().take(256).collect();
                                    let truncated = preview.len() != s.len();
                                    (json!(preview), truncated, Some(s.len()))
                                }
                                value => (to_json(value), false, None),
                            };
                            let kind = if cell.is_attribute() {
                                "attribute"
                            } else {
                                "field"
                            };
                            json!({
                                "name": name.as_str(),
                                "kind": kind,
                                "valueType": cell.value.tag().name(),
                                "value": value,
                                "valueTruncated": truncated,
                                "byteLength": byte_length,
                            })
                        })
                        .collect::<Vec<_>>();
                    json!({
                        "recordId": id.to_string(),
                        "recordKey": hex(&key),
                        "cellCount": cell_count,
                        "cells": cells,
                    })
                }
            };
            let tree_node = m.node.map(|n| {
                let kind = match n.kind {
                    NodeKind::Bucket => "bucket",
                    NodeKind::Extension => "extension",
                    NodeKind::Branch => "branch",
                };
                let entries = n
                    .entries
                    .iter()
                    .map(|entry| {
                        json!({
                            "key": hex(&entry.key),
                            "path": entry.route,
                            "valueBytes": entry.value.as_ref().map(|v| hex(v)),
                            "valueHash": entry.value_hash.map(|h| hex(h.as_slice())),
                        })
                    })
                    .collect::<Vec<_>>();
                let children = n
                    .children
                    .into_iter()
                    .map(|c| {
                        let mut path = q.path.clone();
                        path.push(c.slot);
                        let kind = if c.hash.is_none() {
                            "empty"
                        } else if c.inline.is_some() {
                            "inline"
                        } else {
                            "hash"
                        };
                        json!({
                            "slot": c.slot,
                            "kind": kind,
                            "hash": c.hash.map(|h| hex(h.as_slice())),
                            "rlp": c.inline.map(|b| hex(&b)),
                            "path": path,
                        })
                    })
                    .collect::<Vec<_>>();
                json!({
                    "path": q.path,
                    "prefix": nibbles(&n.prefix),
                    "hash": hex(n.hash.as_slice()),
                    "rlp": hex(&n.rlp),
                    "kind": kind,
                    "compressedPath": nibbles(&n.compressed_path),
                    "key": n.key.as_ref().map(|k| hex(k)),
                    "valueBytes": n.value.as_ref().map(|v| hex(v)),
                    "decoded": decoded,
                    "children": children,
                    "weight": n.weight.map(|w| w.to_string()),
                    "entries": entries,
                })
            });
            let result = json!({
                "apiVersion": 1,
                "identity": identity,
                "snapshot": snapshot(&certificate.header),
                "certificateBytes": pack(&certificate),
                "verification": {"status": "exploratory", "source": "full-node"},
                "stateComposition": {
                    "domain": "arkiv/state/v1",
                    "encodedHeader": pack(&h),
                    "stateRoot": hex(h.root().as_slice()),
                    "catalogRoot": hex(h.catalog_root.as_slice()),
                    "catalogCount": h.catalog_len.to_string(),
                    "hostRoot": hex(h.host_root.as_slice()),
                    "hostCount": h.host_len.to_string(),
                },
                "map": {
                    "kind": q.map,
                    "namespace": q.namespace,
                    "root": hex(m.root.as_slice()),
                    "count": m.count.to_string(),
                    "termPath": q.term_path,
                },
                "node": tree_node,
            });
            crate::simulator::wire::json_bytes(&result, 1024 * 1024)?;
            Ok(result)
        })
        .await
}
