//! Bounded, root-reachable structural inspection for diagnostic tools.
use crate::{
    Link, MerkleMap, NodeKind, NodeLoader, ObjectId, Probe, TrieKey, TrieValue,
    map::{Role, check_bucket, resolve},
    nibbles,
    node::{Held, Node, decode_value_object},
    proof::value_object,
};
use alloy_primitives::keccak256;

/// A child reference. Inline bytes are the bytes embedded in the parent.
#[derive(Clone, Debug)]
pub struct ExploreChild {
    pub slot: u8,
    pub hash: Option<ObjectId>,
    pub inline: Option<Vec<u8>>,
}

/// One entry of an explored bucket.
#[derive(Clone, Debug)]
pub struct ExploreEntry {
    /// The complete encoded key.
    pub key: Vec<u8>,
    /// The route that selects this entry: the bucket's route followed by
    /// the nibbles of the key below the bucket.
    pub route: Vec<u8>,
    /// The value, when the bucket holds it inline.
    pub value: Option<Vec<u8>>,
    /// The id of the value object, when the value is held by hash.
    pub value_hash: Option<ObjectId>,
}

/// One actual node reached by branch slots (0..15), extension steps (16)
/// and, inside a bucket, the nibbles of an entry's key below it.
#[derive(Clone, Debug)]
pub struct ExploreNode {
    pub prefix: Vec<u8>,
    pub hash: ObjectId,
    pub rlp: Vec<u8>,
    pub kind: NodeKind,
    /// An extension's path, or a bucket's shared path.
    pub compressed_path: Vec<u8>,
    /// A branch's weight.
    pub weight: Option<u64>,
    /// A bucket's entries, in key order.
    pub entries: Vec<ExploreEntry>,
    /// The selected entry of a bucket: its index, its complete key and its
    /// value (read from its value object when held by hash).
    pub selected: Option<usize>,
    pub key: Option<Vec<u8>>,
    pub value: Option<Vec<u8>>,
    pub children: Vec<ExploreChild>,
}

impl<K: TrieKey, V: TrieValue> MerkleMap<K, V> {
    /// Follows only the supplied root-relative route: a slot (0..15) per
    /// branch, 16 per extension, and at a bucket the nibbles of one entry's
    /// key below the bucket, which select that entry. A route that ends at a
    /// bucket of one entry selects it. Invalid routes return None; a
    /// loader/integrity failure remains an error. A route is at most twice
    /// the key bound long, since every step consumes a nibble.
    pub fn explore<L: NodeLoader<V>>(
        &self,
        path: &[u8],
        loader: &L,
    ) -> Result<Option<ExploreNode>, L::Error> {
        let max = K::MAX_LEN * 2;
        if path.len() > max || path.iter().any(|s| *s > 16) {
            return Ok(None);
        }
        let mut link = self.root.clone();
        let mut role = Role::Root;
        let mut prefix = Vec::new();
        let mut probe = Probe::new();
        let mut step = 0;
        loop {
            let Some(node) = resolve(&link, role, loader, &mut probe)? else {
                return Ok(None);
            };
            let route = &path[step..];
            let mut rlp = Vec::new();
            match &node.node {
                Node::Bucket { shared, entries } => {
                    check_bucket(prefix.len(), max, shared, entries)?;
                    let selected = if route.is_empty() {
                        (entries.len() == 1).then_some(0)
                    } else {
                        let found = route.strip_prefix(&**shared).and_then(|tail| {
                            entries
                                .binary_search_by(|entry| (*entry.rest).cmp(tail))
                                .ok()
                        });
                        if found.is_none() {
                            return Ok(None);
                        }
                        found
                    };
                    let mut described = Vec::with_capacity(entries.len());
                    for entry in entries.iter() {
                        let mut nibbles = prefix.clone();
                        nibbles.extend_from_slice(shared);
                        nibbles.extend_from_slice(&entry.rest);
                        let mut entry_route = path[..step].to_vec();
                        entry_route.extend_from_slice(shared);
                        entry_route.extend_from_slice(&entry.rest);
                        let (value, value_hash) = match &entry.value {
                            Held::Inline { value, .. } => (Some(value.encode()), None),
                            Held::Object(object) => (None, Some(object.id())),
                            Held::Stored(at) => (None, Some(at.id)),
                        };
                        described.push(ExploreEntry {
                            key: nibbles::pack(&nibbles),
                            route: entry_route,
                            value,
                            value_hash,
                        });
                    }
                    let (key, value) = match selected {
                        None => (None, None),
                        Some(index) => {
                            let value = match &entries[index].value {
                                Held::Inline { value, .. } => value.encode(),
                                held => {
                                    let object = value_object(held, loader, &mut probe)?;
                                    decode_value_object(&object)
                                        .map_err(crate::TrieError::inconsistent)?
                                        .to_vec()
                                }
                            };
                            (Some(described[index].key.clone()), Some(value))
                        }
                    };
                    node.encode(&mut rlp);
                    return Ok(Some(ExploreNode {
                        prefix,
                        hash: keccak256(&rlp),
                        rlp,
                        kind: NodeKind::Bucket,
                        compressed_path: shared.to_vec(),
                        weight: None,
                        entries: described,
                        selected,
                        key,
                        value,
                        children: Vec::new(),
                    }));
                }
                _ if route.is_empty() => {
                    node.encode(&mut rlp);
                    let child = |slot, link: &Link<V>| {
                        let (hash, inline) = match link {
                            Link::Empty => (None, None),
                            Link::Stored(at) => (Some(at.id), None),
                            Link::Mem(n) => {
                                let mut b = Vec::new();
                                n.encode(&mut b);
                                (Some(keccak256(&b)), (b.len() < 32).then_some(b))
                            }
                        };
                        ExploreChild { slot, hash, inline }
                    };
                    let (compressed_path, weight, children) = match &node.node {
                        Node::Extension { path, child: c } => {
                            (path.to_vec(), None, vec![child(16, c)])
                        }
                        Node::Branch { children, weight } => (
                            vec![],
                            Some(*weight),
                            children
                                .iter()
                                .enumerate()
                                .map(|(i, c)| child(i as u8, c))
                                .collect(),
                        ),
                        Node::Bucket { .. } => (Vec::new(), None, Vec::new()),
                    };
                    return Ok(Some(ExploreNode {
                        prefix,
                        hash: keccak256(&rlp),
                        rlp,
                        kind: node.kind(),
                        compressed_path,
                        weight,
                        entries: Vec::new(),
                        selected: None,
                        key: None,
                        value: None,
                        children,
                    }));
                }
                Node::Branch { children, .. } if route[0] < 16 => {
                    prefix.push(route[0]);
                    link = children[usize::from(route[0])].clone();
                    role = Role::Child;
                }
                Node::Extension { path: p, child } if route[0] == 16 => {
                    prefix.extend_from_slice(p);
                    link = child.clone();
                    role = Role::ExtensionChild;
                }
                _ => return Ok(None),
            }
            step += 1;
            if prefix.len() > max {
                return Err(
                    crate::TrieError::inconsistent("explored path exceeds key length").into(),
                );
            }
        }
    }
}
