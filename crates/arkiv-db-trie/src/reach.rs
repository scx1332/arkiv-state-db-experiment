//! Read-only reachability walks over committed maps, for storage reports
//! and garbage-collection checks.
use crate::{
    Link, MerkleMap, NodeBox, NodeLoader, ObjectKind, StoredRef, TrieError, TrieKey, TrieValue,
    node::{Held, Node, decode_stored_value},
};

impl<K: TrieKey, V: TrieValue> MerkleMap<K, V> {
    /// Visits every stored object reachable from this map's root, nodes and
    /// value objects, depth first, without decoding a subtree twice when the
    /// caller says so.
    ///
    /// For each stored object `object(at, stored_len, kind)` is called
    /// first; if it returns `false` the object is skipped: for a node, its
    /// subtree (and the values in it), which is how a caller that walks
    /// several roots visits shared subtrees once (a locator names one
    /// immutable subtree); for a value object, the value. Otherwise a node
    /// is verified and decoded and every value it holds inline (including
    /// values of inline children) is passed to `leaf`, and a value object
    /// is verified, decoded and passed to `leaf`, so the caller can walk
    /// nested maps. Inline nodes are part of their parent's object and are
    /// not reported separately. Nodes and value objects still in memory
    /// (never committed) are walked but not reported.
    pub fn walk_stored<L, E>(
        &self,
        loader: &L,
        object: &mut dyn FnMut(&StoredRef, usize, ObjectKind) -> bool,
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
                Link::Stored(at) => {
                    at.located()?;
                    let bytes = loader.read(&at)?.ok_or(TrieError::Missing { id: at.id })?;
                    if !object(&at, bytes.len(), ObjectKind::Node) {
                        continue;
                    }
                    NodeBox::decode_stored(&at, &bytes)?
                }
            };
            match &node.node {
                Node::Bucket { entries, .. } => {
                    for entry in entries.iter() {
                        match &entry.value {
                            Held::Inline { value, .. } => leaf(value)?,
                            Held::Object(value) => leaf(&value.value)?,
                            Held::Stored(at) => {
                                at.located()?;
                                let bytes =
                                    loader.read(at)?.ok_or(TrieError::Missing { id: at.id })?;
                                if object(at, bytes.len(), ObjectKind::Value) {
                                    leaf(&decode_stored_value(at, &bytes)?)?;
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
    use crate::{Locator, MemoryNodeStore, MerkleMap, ObjectKind, Probe, Staged, StoredRef};
    use std::collections::{BTreeMap, BTreeSet};

    type Map = MerkleMap<[u8; 4], Vec<u8>>;

    /// A committed map of `count` keys whose values alternate between inline
    /// (3 bytes) and held by hash (70 bytes).
    fn committed(count: u32) -> (MemoryNodeStore, Map, Staged) {
        let mut store = MemoryNodeStore::new();
        let mut map = Map::new();
        for i in 0..count {
            let mut value = i.to_be_bytes().to_vec();
            value.resize(if i % 2 == 0 { 4 } else { 70 }, 0xee);
            map = map
                .insert(&i.to_be_bytes(), value, &store, &mut Probe::new())
                .unwrap()
                .0;
        }
        let mut staged = Staged::new();
        let root = map.stage(&mut staged);
        store.commit(&staged);
        (store, map.to_stored(root), staged)
    }

    #[test]
    fn walk_reports_each_stored_object_once_with_its_kind_and_every_value() {
        let (store, stored, staged) = committed(400);
        let mut seen = BTreeMap::new();
        let mut values = 0;
        stored
            .walk_stored::<_, crate::TrieError>(
                &store,
                &mut |at: &StoredRef, _, kind| seen.insert(at.locator, kind).is_none(),
                &mut |_| {
                    values += 1;
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(values, 400);
        // Exactly the objects staged: nodes and value objects, each once.
        let staged: BTreeSet<Locator> = staged.objects().iter().map(|o| o.locator).collect();
        assert_eq!(seen.keys().copied().collect::<BTreeSet<_>>(), staged);
        let value_objects = seen
            .values()
            .filter(|kind| **kind == ObjectKind::Value)
            .count();
        assert_eq!(value_objects, 200, "one object per 70-byte value");
        assert!(seen.values().any(|kind| *kind == ObjectKind::Node));
        // A second walk with the same seen-set skips everything.
        let mut again = 0;
        stored
            .walk_stored::<_, crate::TrieError>(
                &store,
                &mut |at: &StoredRef, _, kind| seen.insert(at.locator, kind).is_none(),
                &mut |_| {
                    again += 1;
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(again, 0);
    }

    /// Following the locators at the end of every stored form from the
    /// root, without decoding a node, reaches every staged object exactly
    /// once: one parent per object.
    #[test]
    fn stored_locators_follow_the_graph_from_the_root() {
        let (store, stored, staged) = committed(300);
        let root = stored.stored_root().unwrap().locator;
        let mut seen = BTreeSet::new();
        let mut pending = vec![root];
        while let Some(locator) = pending.pop() {
            assert!(seen.insert(locator), "locator {locator} reached twice");
            pending.extend(crate::stored_locators(store.get(locator).unwrap()).unwrap());
        }
        let staged: BTreeSet<Locator> = staged.objects().iter().map(|o| o.locator).collect();
        assert_eq!(seen, staged);
    }
}
