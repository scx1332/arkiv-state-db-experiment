//! Independent state-format-3 entry construction over the logical block model.
//! No engine codec/layout/digest or trie implementation under test is used.

use super::{CellKind, Model, Value, Weights};
use alloy_primitives::{B256, keccak256};
use std::collections::{BTreeMap, BTreeSet};
#[path = "../../../arkiv-db-trie/tests/support/mod.rs"]
mod trie_support;

fn bytes(b: &[u8]) -> Vec<u8> {
    let mut v = (b.len() as u32).to_be_bytes().to_vec();
    v.extend(b);
    v
}

/// Escaped (`00 → 01 01`, `01 → 01 02`) and `00`-terminated.
fn escaped(b: &[u8]) -> Vec<u8> {
    let mut v = Vec::new();
    for &x in b {
        match x {
            0 => v.extend([1, 1]),
            1 => v.extend([1, 2]),
            x => v.push(x),
        }
    }
    v.push(0);
    v
}

fn tag(v: &Value) -> u8 {
    match v {
        Value::Bool(_) => 1,
        Value::Str(_) => 2,
        Value::Bytes(_) => 3,
        Value::U64(_) => 13,
        Value::I64(_) => 17,
        _ => panic!("scalar outside the root fixture"),
    }
}

fn value(v: &Value) -> Vec<u8> {
    let mut b = vec![tag(v)];
    match v {
        Value::Str(v) => b.extend(bytes(v.as_bytes())),
        Value::Bytes(v) => b.extend(bytes(v)),
        fixed => b.extend(term_value(fixed)),
    };
    b
}

fn term_value(v: &Value) -> Vec<u8> {
    match v {
        Value::Bool(v) => vec![u8::from(*v)],
        Value::I64(v) => ((*v as u64) ^ (1 << 63)).to_be_bytes().to_vec(),
        Value::U64(v) => v.to_be_bytes().to_vec(),
        Value::Str(v) => v.as_bytes().to_vec(),
        Value::Bytes(_) => unreachable!(),
        _ => panic!("scalar outside the root fixture"),
    }
}

/// `escaped(name) ‖ tag ‖ presence ‖ value`; a `Str` value (tag 2) is its
/// bytes plus one and a `00` terminator, a scalar its term bytes.
fn term(name: &str, t: u8, v: Option<Vec<u8>>) -> Vec<u8> {
    let mut b = escaped(name.as_bytes());
    b.push(t);
    b.push(u8::from(v.is_some()));
    match v {
        Some(v) if t == 2 => {
            b.extend(v.iter().map(|x| x + 1));
            b.push(0);
        }
        Some(v) => b.extend(v),
        None => {}
    }
    b
}

fn handle(m: &BTreeMap<Vec<u8>, Vec<u8>>) -> Vec<u8> {
    let mut b = trie_support::reference::root(m).to_vec();
    b.extend((m.len() as u64).to_be_bytes());
    b
}

/// A term's posting, built by hand: `len ‖ ids` (eight bytes each) for at
/// most seven ids, else `len ‖ directory root`, the directory mapping each
/// chunk (`id >> 14`, eight bytes) to its container: the low 14 bits of its
/// ids as `u16` big-endian below 1,024 ids, else a 2,048-byte bitmap (low
/// part `i` is bit `0x80 >> (i & 7)` of byte `i >> 3`).
fn posting(ids: &BTreeSet<u64>) -> Vec<u8> {
    let mut b = (ids.len() as u64).to_be_bytes().to_vec();
    if ids.len() <= 7 {
        for id in ids {
            b.extend(id.to_be_bytes());
        }
        return b;
    }
    let mut chunks: BTreeMap<u64, Vec<u16>> = BTreeMap::new();
    for id in ids {
        chunks
            .entry(id >> 14)
            .or_default()
            .push((id & 0x3fff) as u16);
    }
    let directory: BTreeMap<Vec<u8>, Vec<u8>> = chunks
        .into_iter()
        .map(|(chunk, lows)| {
            let container = if lows.len() < 1_024 {
                lows.iter().flat_map(|low| low.to_be_bytes()).collect()
            } else {
                let mut bitmap = vec![0u8; 2_048];
                for low in &lows {
                    bitmap[usize::from(low >> 3)] |= 0x80 >> (low & 7);
                }
                bitmap
            };
            (chunk.to_be_bytes().to_vec(), container)
        })
        .collect();
    b.extend(trie_support::reference::root(&directory));
    b
}

fn schedule(w: Weights) -> Vec<u8> {
    let mut b = w.id.to_be_bytes().to_vec();
    b.extend(31u32.to_be_bytes());
    for n in [
        w.directory_lookup,
        w.namespace_create,
        w.namespace_transfer,
        w.put_record,
        w.delete_record,
        w.write_key_byte,
        w.write_value_byte,
        w.point_read,
        w.scan_seek,
        w.scan_entry,
        w.read_byte,
        w.record_create,
        w.record_patch,
        w.record_delete,
        w.cell_write,
        w.cell_byte,
        w.cell_remove,
        w.index_insert,
        w.index_term_create,
        w.index_remove,
        w.query_group,
        w.term_seek,
        w.term_visit,
        w.posting_entry,
        w.row_visit,
        w.record_probe,
        w.result_row,
        w.root_update,
        w.row_byte,
        w.proof_node,
        w.proof_byte,
    ] {
        b.extend(n.to_be_bytes());
    }
    b
}

pub(super) fn root(model: &Model) -> B256 {
    let mut catalog = BTreeMap::new();
    for (id, ns) in &model.namespaces {
        let raw = ns.raw.iter().map(|(k, v)| (escaped(k), bytes(v))).collect();
        let mut keys = BTreeMap::new();
        let mut rows = BTreeMap::new();
        let mut posts: BTreeMap<Vec<u8>, BTreeSet<u64>> = BTreeMap::new();
        for (key, row) in &ns.records {
            let mut bound = vec![key.len() as u8];
            bound.extend(key);
            keys.insert(bound, row.id.to_be_bytes().to_vec());
            let mut leaf = vec![key.len() as u8];
            leaf.extend(key);
            leaf.extend((row.cells.len() as u32).to_be_bytes());
            for (name, cell) in &row.cells {
                leaf.extend(bytes(name.as_str().as_bytes()));
                leaf.push(if cell.kind == CellKind::Attribute {
                    1
                } else {
                    2
                });
                leaf.extend(value(&cell.value));
                if cell.kind == CellKind::Attribute {
                    for k in [
                        term(name.as_str(), tag(&cell.value), None),
                        term(
                            name.as_str(),
                            tag(&cell.value),
                            Some(term_value(&cell.value)),
                        ),
                    ] {
                        posts.entry(k).or_default().insert(row.id);
                    }
                }
            }
            rows.insert(row.id.to_be_bytes().to_vec(), leaf);
        }
        let terms = posts
            .into_iter()
            .map(|(k, ids)| (k, posting(&ids)))
            .collect();
        let mut leaf = id.to_be_bytes().to_vec();
        leaf.extend(bytes(ns.name.as_str().as_bytes()));
        leaf.extend(ns.owner.as_bytes());
        leaf.extend(ns.revision.to_be_bytes());
        leaf.extend(ns.next_record.to_be_bytes());
        for map in [&raw, &keys, &rows, &terms] {
            leaf.extend(handle(map));
        }
        catalog.insert(id.to_be_bytes().to_vec(), leaf);
    }
    let mut host = BTreeMap::new();
    for ((height, namespace), count) in &model.due {
        let mut key = vec![0; 32];
        key[0] = b'D';
        key[1..9].copy_from_slice(&height.to_be_bytes());
        key[9..17].copy_from_slice(&namespace.to_be_bytes());
        host.insert(key, bytes(&count.to_be_bytes()));
    }
    for (height, count) in &model.totals {
        let mut key = vec![0; 32];
        key[0] = b'T';
        key[1..9].copy_from_slice(&height.to_be_bytes());
        host.insert(key, bytes(&count.to_be_bytes()));
    }
    let mut header = 3u32.to_be_bytes().to_vec();
    header.extend(handle(&catalog));
    header.extend(model.next_namespace.to_be_bytes());
    header.extend(schedule(model.pending));
    header.extend(handle(&host));
    let domain = b"arkiv/state/v1";
    let mut preimage = vec![domain.len() as u8];
    preimage.extend(domain);
    preimage.extend(header);
    keccak256(preimage)
}
