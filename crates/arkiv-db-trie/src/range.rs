//! Lazy iteration in encoded key order.

use std::{cmp::Ordering, fmt, marker::PhantomData, sync::Arc};

use crate::{
    Link, NodeBox, NodeLoader, TrieError, TrieKey, TrieValue,
    map::{Probe, Role, check_bucket, check_inner_end, max_nibbles, read_value, resolve},
    nibbles,
    node::Node,
};

/// A lazy iterator over a [`MerkleMap`](crate::MerkleMap) in encoded key
/// order, from [`range_from`](crate::MerkleMap::range_from) or
/// [`iter`](crate::MerkleMap::iter).
///
/// It owns the nodes it walks (the map handle may be dropped) and borrows
/// only the loader. Nodes are visited, and stored ones and value objects
/// loaded, only as entries are requested, so a caller can stop early
/// without paying for the rest of the range. Each item is a `Result`; after
/// an error the iterator ends. [`probe`](Self::probe) reports the visits so
/// far.
pub struct Range<'l, K, V, L: ?Sized> {
    loader: &'l L,
    /// The root and the lower bound's nibbles, until the first step.
    start: Option<(Link<V>, Option<Vec<u8>>)>,
    /// Branches whose later children are still to be visited.
    frames: Vec<Frame<V>>,
    /// The nibble path to the node being visited.
    path: Vec<u8>,
    /// The next node to visit and its depth in nibbles.
    pending: Option<(Pending<V>, usize)>,
    /// The bucket whose entries are being yielded.
    bucket: Option<Cursor<V>>,
    /// The key length bound in nibbles.
    max_nibbles: usize,
    probe: Probe,
    done: bool,
    key: PhantomData<fn() -> K>,
}

struct Frame<V> {
    branch: Arc<NodeBox<V>>,
    depth: usize,
    next_slot: usize,
}

/// A bucket being read: its depth and the next entry to yield.
struct Cursor<V> {
    bucket: Arc<NodeBox<V>>,
    depth: usize,
    next: usize,
}

enum Pending<V> {
    /// Not visited yet.
    Link(Link<V>, Role),
    /// Already visited (and counted) by the seek.
    Node(Arc<NodeBox<V>>),
}

impl<K, V, L: ?Sized> fmt::Debug for Range<'_, K, V, L> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Range")
            .field("probe", &self.probe)
            .field("done", &self.done)
            .finish_non_exhaustive()
    }
}

impl<'l, K: TrieKey, V: TrieValue, L: NodeLoader<V> + ?Sized> Range<'l, K, V, L> {
    pub(crate) fn new(root: Link<V>, lower: Option<Vec<u8>>, loader: &'l L) -> Self {
        Self {
            loader,
            start: Some((root, lower)),
            frames: Vec::new(),
            path: Vec::new(),
            pending: None,
            bucket: None,
            max_nibbles: max_nibbles::<K>(),
            probe: Probe::new(),
            done: false,
            key: PhantomData,
        }
    }

    /// The nodes visited and loads made so far, the seek included.
    pub const fn probe(&self) -> Probe {
        self.probe
    }

    /// Descends along the lower bound, leaving the first entry at or above
    /// it next (in a bucket cursor or as a pending node) and every later
    /// sibling on the frame stack.
    fn seek(&mut self, root: Link<V>, lower: Option<Vec<u8>>) -> Result<(), L::Error> {
        let Some(lower) = lower else {
            self.pending = Some((Pending::Link(root, Role::Root), 0));
            return Ok(());
        };
        let mut link = root;
        let mut role = Role::Root;
        let mut depth = 0;
        loop {
            let Some(node) = resolve(&link, role, self.loader, &mut self.probe)? else {
                return Ok(());
            };
            let rest = &lower[depth..];
            match &node.node {
                Node::Bucket { shared, entries } => {
                    check_bucket(depth, self.max_nibbles, shared, entries)?;
                    // Slice order is the order of whole keys sharing the
                    // visited prefix, a proper prefix first.
                    let common = shared.len().min(rest.len());
                    let next = match shared[..common].cmp(&rest[..common]) {
                        // Every key below is above the bound.
                        Ordering::Greater => 0,
                        // Every key below is under the bound.
                        Ordering::Less => entries.len(),
                        // The bound ends within the shared path: every key
                        // below extends it, so none is under it.
                        Ordering::Equal if rest.len() <= shared.len() => 0,
                        Ordering::Equal => {
                            let tail = &rest[shared.len()..];
                            entries.partition_point(|entry| *entry.rest < *tail)
                        }
                    };
                    self.bucket = Some(Cursor {
                        bucket: Arc::clone(&node),
                        depth,
                        next,
                    });
                    return Ok(());
                }
                Node::Extension { path, child } => {
                    check_inner_end(depth + path.len(), self.max_nibbles)?;
                    let shared = path.len().min(rest.len());
                    match path[..shared].cmp(&rest[..shared]) {
                        // Every key below is above the bound.
                        Ordering::Greater => {
                            self.pending = Some((Pending::Node(Arc::clone(&node)), depth));
                            return Ok(());
                        }
                        // Every key below is under the bound.
                        Ordering::Less => return Ok(()),
                        // The bound ends within the path: every key below
                        // extends the bound, so none is under it.
                        Ordering::Equal if rest.len() <= path.len() => {
                            self.pending = Some((Pending::Node(Arc::clone(&node)), depth));
                            return Ok(());
                        }
                        Ordering::Equal => {
                            self.path.extend_from_slice(path);
                            depth += path.len();
                            link = child.clone();
                            role = Role::ExtensionChild;
                        }
                    }
                }
                Node::Branch { children, .. } => {
                    check_inner_end(depth, self.max_nibbles)?;
                    // The bound ends at the branch: every key below extends it.
                    let Some(&nibble) = rest.first() else {
                        self.frames.push(Frame {
                            branch: Arc::clone(&node),
                            depth,
                            next_slot: 0,
                        });
                        return Ok(());
                    };
                    let slot = usize::from(nibble);
                    self.frames.push(Frame {
                        branch: Arc::clone(&node),
                        depth,
                        next_slot: slot + 1,
                    });
                    self.path.push(nibble);
                    depth += 1;
                    link = children[slot].clone();
                    role = Role::Child;
                }
            }
        }
    }

    fn step(&mut self) -> Result<Option<(K, V)>, L::Error> {
        if let Some((root, lower)) = self.start.take() {
            self.seek(root, lower)?;
        }
        loop {
            if let Some(cursor) = &mut self.bucket {
                let Node::Bucket { shared, entries } = &cursor.bucket.node else {
                    return Err(TrieError::inconsistent("iterator cursor is not a bucket").into());
                };
                if let Some(entry) = entries.get(cursor.next) {
                    cursor.next += 1;
                    self.path.truncate(cursor.depth);
                    self.path.extend_from_slice(shared);
                    self.path.extend_from_slice(&entry.rest);
                    let key = K::decode(&nibbles::pack(&self.path))
                        .map_err(|error| TrieError::Key { error })?;
                    let value = read_value(&entry.value, self.loader, &mut self.probe)?;
                    return Ok(Some((key, value)));
                }
                self.bucket = None;
                continue;
            }
            if let Some((pending, depth)) = self.pending.take() {
                let node = match pending {
                    Pending::Node(node) => node,
                    Pending::Link(link, role) => {
                        match resolve(&link, role, self.loader, &mut self.probe)? {
                            Some(node) => node,
                            None => continue,
                        }
                    }
                };
                self.path.truncate(depth);
                match &node.node {
                    Node::Bucket { shared, entries } => {
                        check_bucket(depth, self.max_nibbles, shared, entries)?;
                        self.bucket = Some(Cursor {
                            bucket: node,
                            depth,
                            next: 0,
                        });
                    }
                    Node::Extension { path, child } => {
                        check_inner_end(depth + path.len(), self.max_nibbles)?;
                        self.path.extend_from_slice(path);
                        let child = Pending::Link(child.clone(), Role::ExtensionChild);
                        self.pending = Some((child, depth + path.len()));
                    }
                    Node::Branch { .. } => {
                        check_inner_end(depth, self.max_nibbles)?;
                        self.frames.push(Frame {
                            branch: node,
                            depth,
                            next_slot: 0,
                        });
                    }
                }
                continue;
            }
            let Some(frame) = self.frames.last_mut() else {
                return Ok(None);
            };
            let Node::Branch { children, .. } = &frame.branch.node else {
                return Err(TrieError::inconsistent("iterator frame is not a branch").into());
            };
            match (frame.next_slot..16).find(|slot| !children[*slot].is_empty()) {
                Some(slot) => {
                    frame.next_slot = slot + 1;
                    let depth = frame.depth;
                    let child = Pending::Link(children[slot].clone(), Role::Child);
                    self.path.truncate(depth);
                    self.path.push(slot as u8);
                    self.pending = Some((child, depth + 1));
                }
                None => {
                    self.frames.pop();
                }
            }
        }
    }
}

impl<K, V, L> Iterator for Range<'_, K, V, L>
where
    K: TrieKey,
    V: TrieValue,
    L: NodeLoader<V> + ?Sized,
{
    type Item = Result<(K, V), L::Error>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        match self.step() {
            Ok(Some(entry)) => Some(Ok(entry)),
            Ok(None) => {
                self.done = true;
                None
            }
            Err(error) => {
                self.done = true;
                self.frames.clear();
                self.pending = None;
                self.bucket = None;
                Some(Err(error))
            }
        }
    }
}

/// A lazy iterator over the entries of a [`MerkleMap`](crate::MerkleMap)
/// whose encoded keys start with one byte string, in *descending* encoded
/// key order, from [`prefix_rev`](crate::MerkleMap::prefix_rev), or from
/// an upper bound down with [`range_rev`](crate::MerkleMap::range_rev).
///
/// Like [`Range`] it owns the nodes it walks, borrows only the loader,
/// visits nodes (and loads stored ones and value objects) only as entries
/// are requested, and ends after an error. The first step descends along
/// the prefix to the subtree that holds it, or along the upper bound,
/// keeping the subtrees left of its path that are inside the prefix; every
/// later step walks what it kept right to left: a branch's children from
/// the last slot down, a bucket's entries from the last down.
/// [`probe`](Self::probe) counts the visits as [`Range`] does: each node
/// once as the walk reaches it, and each value held by hash that it
/// yields.
pub struct RevRange<'l, K, V, L: ?Sized> {
    loader: &'l L,
    /// The root, until the first step.
    start: Option<Link<V>>,
    /// The prefix, in nibbles.
    prefix: Vec<u8>,
    /// The upper bound, in nibbles, until the first step: present when it
    /// starts with the prefix (any other bound is above or below every key
    /// that does, which [`range_rev`](crate::MerkleMap::range_rev) decides).
    upper: Option<Vec<u8>>,
    /// What is left to walk, the next item on top.
    stack: Vec<Back<V>>,
    /// The key length bound in nibbles.
    max_nibbles: usize,
    probe: Probe,
    done: bool,
    key: PhantomData<fn() -> K>,
}

/// One pending part of a reverse walk.
enum Back<V> {
    /// A node not visited yet, its role and the nibble path to it.
    Link(Link<V>, Role, Vec<u8>),
    /// A visited branch, its path and the slots below `next` still to
    /// visit, the last first.
    Branch(Arc<NodeBox<V>>, Vec<u8>, usize),
    /// A visited bucket, the path to its entries (its shared part
    /// included) and the entries below `next` still to yield, the last
    /// first.
    Bucket(Arc<NodeBox<V>>, Vec<u8>, usize),
}

impl<K, V, L: ?Sized> fmt::Debug for RevRange<'_, K, V, L> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RevRange")
            .field("probe", &self.probe)
            .field("done", &self.done)
            .finish_non_exhaustive()
    }
}

impl<'l, K: TrieKey, V: TrieValue, L: NodeLoader<V> + ?Sized> RevRange<'l, K, V, L> {
    pub(crate) fn new(
        root: Link<V>,
        prefix: Vec<u8>,
        upper: Option<Vec<u8>>,
        loader: &'l L,
    ) -> Self {
        Self {
            loader,
            start: Some(root),
            prefix,
            upper,
            stack: Vec::new(),
            max_nibbles: max_nibbles::<K>(),
            probe: Probe::new(),
            done: false,
            key: PhantomData,
        }
    }

    /// The nodes visited and loads made so far, the descent included.
    pub const fn probe(&self) -> Probe {
        self.probe
    }

    /// Descends along the prefix to the highest node whose subtree holds
    /// every key that starts with it (a bucket may hold others too, which
    /// the walk skips), leaving it on the stack; nothing when no key can.
    /// With an upper bound, descends along the bound instead
    /// ([`Self::seek_upper`]).
    fn seek(&mut self, root: Link<V>) -> Result<(), L::Error> {
        if let Some(upper) = self.upper.take() {
            return self.seek_upper(root, &upper);
        }
        let mut link = root;
        let mut role = Role::Root;
        let mut path = Vec::new();
        loop {
            let Some(node) = resolve(&link, role, self.loader, &mut self.probe)? else {
                return Ok(());
            };
            let depth = path.len();
            let rest = &self.prefix[depth.min(self.prefix.len())..];
            match &node.node {
                Node::Bucket { shared, entries } => {
                    check_bucket(depth, self.max_nibbles, shared, entries)?;
                    let count = entries.len();
                    path.extend_from_slice(shared);
                    self.stack.push(Back::Bucket(node, path, count));
                    return Ok(());
                }
                Node::Extension {
                    path: segment,
                    child,
                } => {
                    check_inner_end(depth + segment.len(), self.max_nibbles)?;
                    let common = segment.len().min(rest.len());
                    if segment[..common] != rest[..common] {
                        return Ok(());
                    }
                    path.extend_from_slice(segment);
                    link = child.clone();
                    role = Role::ExtensionChild;
                }
                Node::Branch { children, .. } => {
                    check_inner_end(depth, self.max_nibbles)?;
                    let Some(&nibble) = rest.first() else {
                        self.stack.push(Back::Branch(node, path, 16));
                        return Ok(());
                    };
                    path.push(nibble);
                    link = children[usize::from(nibble)].clone();
                    role = Role::Child;
                }
            }
        }
    }

    /// Descends along `upper`, which starts with the prefix, to the node
    /// where it leaves the trie, leaving on the stack every part of the
    /// path's left side inside the prefix, the nearest on top: a branch's
    /// slots below the bound's nibble, once the path is past the prefix; an
    /// extension whose path is below the bound's, when it leaves the bound
    /// past the prefix; the bucket the bound ends in, with its entries at
    /// or below the bound (those beside the prefix are skipped as they are
    /// reached). Nothing above the bound is visited beyond that path.
    fn seek_upper(&mut self, root: Link<V>, upper: &[u8]) -> Result<(), L::Error> {
        let floor = self.prefix.len();
        let mut link = root;
        let mut role = Role::Root;
        // The bound's first nibbles, as deep as the descent.
        let mut path = Vec::new();
        loop {
            let Some(node) = resolve(&link, role, self.loader, &mut self.probe)? else {
                return Ok(());
            };
            let depth = path.len();
            let rest = &upper[depth..];
            match &node.node {
                Node::Bucket { shared, entries } => {
                    check_bucket(depth, self.max_nibbles, shared, entries)?;
                    let common = shared.len().min(rest.len());
                    let count = match shared[..common].cmp(&rest[..common]) {
                        // Every key below is under the bound.
                        Ordering::Less => entries.len(),
                        // Every key below is above the bound.
                        Ordering::Greater => 0,
                        // The bound ends within the shared path: every key
                        // below extends it.
                        Ordering::Equal if rest.len() < shared.len() => 0,
                        Ordering::Equal => {
                            let tail = &rest[shared.len()..];
                            entries.partition_point(|entry| *entry.rest <= *tail)
                        }
                    };
                    path.extend_from_slice(shared);
                    self.stack.push(Back::Bucket(node, path, count));
                    return Ok(());
                }
                Node::Extension {
                    path: segment,
                    child,
                } => {
                    check_inner_end(depth + segment.len(), self.max_nibbles)?;
                    let common = segment.len().min(rest.len());
                    match segment[..common].cmp(&rest[..common]) {
                        // Every key below is above the bound.
                        Ordering::Greater => return Ok(()),
                        // The bound ends within the path: every key below
                        // extends it.
                        Ordering::Equal if rest.len() <= segment.len() => return Ok(()),
                        Ordering::Equal => {
                            path.extend_from_slice(segment);
                            link = child.clone();
                            role = Role::ExtensionChild;
                        }
                        // Every key below is under the bound, and inside
                        // the prefix when the path leaves the bound past it.
                        Ordering::Less => {
                            if depth + nibbles::common_prefix(segment, rest) >= floor {
                                path.extend_from_slice(segment);
                                let child = child.clone();
                                self.stack
                                    .push(Back::Link(child, Role::ExtensionChild, path));
                            }
                            return Ok(());
                        }
                    }
                }
                Node::Branch { children, .. } => {
                    check_inner_end(depth, self.max_nibbles)?;
                    // The bound ends at the branch: every key below extends
                    // it.
                    let Some(&nibble) = rest.first() else {
                        return Ok(());
                    };
                    let slot = usize::from(nibble);
                    // The slots below the bound's hold keys under it, inside
                    // the prefix once the path is past it.
                    if depth >= floor {
                        let below = Back::Branch(Arc::clone(&node), path.clone(), slot);
                        self.stack.push(below);
                    }
                    path.push(nibble);
                    link = children[slot].clone();
                    role = Role::Child;
                }
            }
        }
    }

    fn step(&mut self) -> Result<Option<(K, V)>, L::Error> {
        if let Some(root) = self.start.take() {
            self.seek(root)?;
        }
        loop {
            let Some(top) = self.stack.last_mut() else {
                return Ok(None);
            };
            match top {
                Back::Bucket(bucket, path, next) => {
                    let Node::Bucket { entries, .. } = &bucket.node else {
                        return Err(
                            TrieError::inconsistent("iterator cursor is not a bucket").into()
                        );
                    };
                    if *next == 0 {
                        self.stack.pop();
                        continue;
                    }
                    *next -= 1;
                    let entry = &entries[*next];
                    let full = path.len() + entry.rest.len();
                    // A bucket reached by the descent may hold keys beside
                    // the prefix; they are skipped without reading values.
                    let starts = self.prefix.iter().enumerate().all(|(at, nibble)| {
                        at < full
                            && *nibble
                                == if at < path.len() {
                                    path[at]
                                } else {
                                    entry.rest[at - path.len()]
                                }
                    });
                    if !starts {
                        continue;
                    }
                    let mut nibbles = Vec::with_capacity(full);
                    nibbles.extend_from_slice(path);
                    nibbles.extend_from_slice(&entry.rest);
                    let key = K::decode(&nibbles::pack(&nibbles))
                        .map_err(|error| TrieError::Key { error })?;
                    let value = read_value(&entry.value, self.loader, &mut self.probe)?;
                    return Ok(Some((key, value)));
                }
                Back::Branch(branch, path, next) => {
                    let Node::Branch { children, .. } = &branch.node else {
                        return Err(
                            TrieError::inconsistent("iterator frame is not a branch").into()
                        );
                    };
                    match (0..*next).rev().find(|slot| !children[*slot].is_empty()) {
                        Some(slot) => {
                            *next = slot;
                            let mut child_path = path.clone();
                            child_path.push(slot as u8);
                            let child = children[slot].clone();
                            self.stack.push(Back::Link(child, Role::Child, child_path));
                        }
                        None => {
                            self.stack.pop();
                        }
                    }
                }
                Back::Link(..) => {
                    let Some(Back::Link(link, role, mut path)) = self.stack.pop() else {
                        unreachable!("the top is a link");
                    };
                    let Some(node) = resolve(&link, role, self.loader, &mut self.probe)? else {
                        continue;
                    };
                    let depth = path.len();
                    match &node.node {
                        Node::Bucket { shared, entries } => {
                            check_bucket(depth, self.max_nibbles, shared, entries)?;
                            let count = entries.len();
                            path.extend_from_slice(shared);
                            self.stack.push(Back::Bucket(node, path, count));
                        }
                        Node::Extension {
                            path: segment,
                            child,
                        } => {
                            check_inner_end(depth + segment.len(), self.max_nibbles)?;
                            path.extend_from_slice(segment);
                            let child = child.clone();
                            self.stack
                                .push(Back::Link(child, Role::ExtensionChild, path));
                        }
                        Node::Branch { .. } => {
                            check_inner_end(depth, self.max_nibbles)?;
                            self.stack.push(Back::Branch(node, path, 16));
                        }
                    }
                }
            }
        }
    }
}

impl<K, V, L> Iterator for RevRange<'_, K, V, L>
where
    K: TrieKey,
    V: TrieValue,
    L: NodeLoader<V> + ?Sized,
{
    type Item = Result<(K, V), L::Error>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        match self.step() {
            Ok(Some(entry)) => Some(Ok(entry)),
            Ok(None) => {
                self.done = true;
                None
            }
            Err(error) => {
                self.done = true;
                self.stack.clear();
                Some(Err(error))
            }
        }
    }
}
