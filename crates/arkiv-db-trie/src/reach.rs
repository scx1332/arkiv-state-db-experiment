//! Read-only reachability walks over committed maps, for storage reports
//! and garbage-collection checks.
use crate::{
    Link, MerkleMap, NodeBox, NodeLoader, ObjectId, ObjectKind, TrieError, TrieKey, TrieValue,
    node::{Held, Node, decode_stored_value},
};

impl<K: TrieKey, V: TrieValue> MerkleMap<K, V> {
    /// Visits every stored object reachable from this map's root, nodes and
    /// value objects, depth first, without decoding a subtree twice when the
    /// caller says so.
    ///
    /// For each stored object `object(id, encoded_len, kind)` is called
    /// first; if it returns `false` the object is skipped: for a node, its
    /// subtree (and the values in it), which is how a caller that walks
    /// several roots visits shared subtrees once; for a value object, the
    /// value. Otherwise a node is verified and decoded and every value it
    /// holds inline (including values of inline children) is passed to
    /// `leaf`, and a value object is verified, decoded and passed to `leaf`,
    /// so the caller can walk nested maps. Inline nodes are part of their
    /// parent's object and are not reported separately. Nodes and value
    /// objects still in memory (never committed) are walked but not
    /// reported.
    ///
    /// Skipping by id alone is only sound per value type: the same bytes can
    /// be a plain value in one map and a nested-root holder in another, so a
    /// caller keys its "seen" set by the map kind as well as the id.
    pub fn walk_stored<L, E>(
        &self,
        loader: &L,
        object: &mut dyn FnMut(&ObjectId, usize, ObjectKind) -> bool,
        leaf: &mut dyn FnMut(&V) -> Result<(), E>,
    ) -> Result<(), E>
    where
        L: NodeLoader<V> + ?Sized,
        E: From<L::Error> + From<TrieError>,
    {
        let mut stack = vec![self.root.clone()];
        while let Some(link) = stack.pop() {
            let node = match link {
                Link::Empty => continue,
                Link::Mem(node) => node,
                Link::Stored(id) => {
                    let bytes = loader.read(&id)?.ok_or(TrieError::Missing { id })?;
                    if !object(&id, bytes.len(), ObjectKind::Node) {
                        continue;
                    }
                    NodeBox::decode_stored(&id, &bytes)?
                }
            };
            match &node.node {
                Node::Bucket { entries, .. } => {
                    for entry in entries.iter() {
                        match &entry.value {
                            Held::Inline { value, .. } => leaf(value)?,
                            Held::Object(value) => leaf(&value.value)?,
                            Held::Stored(id) => {
                                let bytes =
                                    loader.read(id)?.ok_or(TrieError::Missing { id: *id })?;
                                if object(id, bytes.len(), ObjectKind::Value) {
                                    leaf(&decode_stored_value(id, &bytes)?)?;
                                }
                            }
                        }
                    }
                }
                Node::Extension { child, .. } => stack.push(child.clone()),
                Node::Branch { children, .. } => {
                    stack.extend(children.iter().rev().cloned());
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::{MemoryNodeStore, MerkleMap, ObjectId, ObjectKind, Probe, Staged};
    use std::collections::{BTreeMap, BTreeSet};

    type Map = MerkleMap<[u8; 4], Vec<u8>>;

    /// A committed map of `count` keys whose values alternate between inline
    /// (3 bytes) and held by hash (70 bytes).
    fn committed(count: u32) -> (MemoryNodeStore, Map, Staged) {
        let mut store = MemoryNodeStore::new();
        let mut map = Map::new();
        for i in 0..count {
            // Distinct values: equal value objects would be one object.
            let mut value = i.to_be_bytes().to_vec();
            value.resize(if i % 2 == 0 { 4 } else { 70 }, 0xee);
            map = map
                .insert(&i.to_be_bytes(), value, &store, &mut Probe::new())
                .unwrap()
                .0;
        }
        let mut staged = Staged::new();
        map.stage(&mut staged);
        store.commit(&staged);
        (store, map.to_stored(), staged)
    }

    #[test]
    fn walk_reports_each_stored_object_once_with_its_kind_and_every_value() {
        let (store, stored, staged) = committed(400);
        let mut ids = BTreeMap::new();
        let mut values = 0;
        stored
            .walk_stored::<_, crate::TrieError>(
                &store,
                &mut |id: &ObjectId, _, kind| ids.insert(*id, kind).is_none(),
                &mut |_| {
                    values += 1;
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(values, 400);
        // Exactly the objects staged: nodes and value objects, each once.
        let staged: BTreeSet<ObjectId> = staged.objects().iter().map(|(id, _)| *id).collect();
        assert_eq!(ids.keys().copied().collect::<BTreeSet<_>>(), staged);
        let value_objects = ids
            .values()
            .filter(|kind| **kind == ObjectKind::Value)
            .count();
        assert_eq!(value_objects, 200, "one object per 70-byte value");
        assert!(ids.values().any(|kind| *kind == ObjectKind::Node));
        // A second walk with the same seen-set skips everything.
        let mut again = 0;
        stored
            .walk_stored::<_, crate::TrieError>(
                &store,
                &mut |id: &ObjectId, _, kind| ids.insert(*id, kind).is_none(),
                &mut |_| {
                    again += 1;
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(again, 0);
    }

    #[test]
    fn object_references_follow_the_graph_from_the_root() {
        let (store, stored, staged) = committed(300);
        let root = stored.root_hash();
        let read = |id: &ObjectId| {
            crate::NodeLoader::<Vec<u8>>::read(&store, id)
                .unwrap()
                .unwrap()
        };
        // Following node and value-object references from the root with
        // multiplicity finds every value exactly once per key, and every
        // staged object.
        let mut seen = BTreeSet::new();
        let mut pending = vec![root];
        let mut values = 0;
        while let Some(id) = pending.pop() {
            seen.insert(id);
            let (mut nodes, mut objects, mut inline) = (Vec::new(), Vec::new(), Vec::new());
            match crate::object_references(&read(&id), &mut nodes, &mut objects, &mut inline)
                .unwrap()
            {
                ObjectKind::Node => values += inline.len(),
                ObjectKind::Value => {
                    assert_eq!(inline.len(), 1);
                    assert_eq!(inline[0].len(), 70);
                    values += 1;
                }
            }
            pending.extend(nodes);
            pending.extend(objects);
        }
        assert_eq!(values, 300);
        let staged: BTreeSet<ObjectId> = staged.objects().iter().map(|(id, _)| *id).collect();
        assert_eq!(seen, staged);
    }
}
