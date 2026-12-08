//! Collecting the new objects of a map for an atomic commit.
//!
//! The staging walk ([`MerkleMap::stage`](crate::MerkleMap::stage)) starts
//! at a map's root and emits, children before parents, the stored form of
//! every node built in memory (`from_store == false`) that must be an
//! object of its own (the root, whatever its size, and every node of 32
//! bytes or more) and of every value object built in memory (a value of
//! more than [`INLINE_VALUE_MAX`](crate::INLINE_VALUE_MAX) bytes that a new
//! bucket references by hash). The sink answers each object with its
//! [`Locator`], so a parent's stored form carries its children's locators
//! when it is emitted. Inline nodes live inside their parent's encoding and
//! are never emitted separately. The walk stops at
//! [`Link::Stored`](crate::Link::Stored) links and at `from_store` nodes,
//! because everything below them is already committed; every such
//! reference a new object makes is reported to the sink as kept
//! ([`TryObjectSink::keep`]). Values of new buckets get the chance to stage
//! their nested maps and name their roots' locators. Its work is bounded by
//! the objects the updates since the last commit created. The caller
//! decides the object space: it hands each space its own sink.
//!
//! Nothing is shared: an object is emitted once per reference. A node held
//! in two places of the new state is written twice, under two locators,
//! and a stored object may be kept by only one new reference (a sink that
//! collects garbage by walking what left the head refuses the second).

use std::fmt;

use alloy_primitives::keccak256;

use crate::{
    Link, Locator, ObjectId, StoredRef, TrieValue, nibbles,
    node::{Held, INLINE_VALUE_MAX, Node, encode_stored},
};

/// A preparation failure, independent of the durable sink's own errors.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StageError {
    /// The next new node would exceed this phase's visit allowance.
    VisitLimit,
    /// A node's conservative encoded size exceeds the object ceiling.
    ObjectTooLarge { size: usize, limit: usize },
    /// An encoded-size calculation cannot be represented by `usize`.
    SizeOverflow,
    /// A new object references an object known only by its hash: a value
    /// decoded from canonical bytes was placed in a map without its nested
    /// roots' locators.
    Unlocated,
    /// A value's staging hook named another number of nested roots than
    /// [`TrieValue::nested_count`](crate::TrieValue::nested_count) says, or
    /// an inline node would have to carry locators.
    NestedCount,
}

impl fmt::Display for StageError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::VisitLimit => formatter.write_str("new-node visit allowance exhausted"),
            Self::ObjectTooLarge { size, limit } => {
                write!(
                    formatter,
                    "node size bound {size} exceeds object limit {limit}"
                )
            }
            Self::SizeOverflow => formatter.write_str("encoded node size overflow"),
            Self::Unlocated => {
                formatter.write_str("a new object references an object without a locator")
            }
            Self::NestedCount => {
                formatter.write_str("a value's nested roots disagree with its nested-root count")
            }
        }
    }
}

impl std::error::Error for StageError {}

/// A finite new-object allowance (nodes and value objects) shared across all
/// maps of one preparation phase.
///
/// Use a fresh budget with the same limit for preflight and staging, and pass
/// each phase's budget through every nested-map callback. Empty/stored links
/// and nodes decoded from storage do not spend this allowance. This physical
/// instrumentation does not change logical [`crate::Probe`] counts.
#[derive(Debug)]
pub struct StageBudget {
    limit: u64,
    visited: u64,
}

impl StageBudget {
    /// Creates a new allowance; zero permits only already committed/empty maps.
    pub const fn new(max_new_nodes: u64) -> Self {
        Self {
            limit: max_new_nodes,
            visited: 0,
        }
    }

    /// New nodes visited so far, including visits in nested maps.
    pub const fn visited(&self) -> u64 {
        self.visited
    }

    /// Visits still available.
    pub const fn remaining(&self) -> u64 {
        self.limit - self.visited
    }

    fn visit(&mut self) -> Result<(), StageError> {
        if self.visited == self.limit {
            return Err(StageError::VisitLimit);
        }
        self.visited += 1;
        Ok(())
    }
}

/// A fallible destination for a preflighted staging walk.
///
/// The sink checks its object/byte capacities before retaining a stored
/// form and hands out locators. Returning an error immediately stops the
/// walk, including nested callbacks; entries accepted earlier remain in the
/// sink.
pub trait TryObjectSink {
    /// Sink/resource errors, including traversal failures.
    type Error: From<StageError>;

    /// Records a new object, `id` being keccak256 of its canonical part and
    /// `stored` its stored form (the canonical encoding followed by the
    /// locators of what it references), and returns the locator it is
    /// stored under. Called once per reference: the same node in two
    /// places is recorded twice and gets two locators.
    fn record(&mut self, id: ObjectId, stored: &[u8]) -> Result<Locator, Self::Error>;

    /// A new object (or a new root) references the committed object `at`.
    /// The default ignores it; a sink that collects by walking what left
    /// the head keeps the set and refuses a stored object kept twice.
    fn keep(&mut self, at: StoredRef) -> Result<(), Self::Error> {
        let _ = at;
        Ok(())
    }
}

/// Synchronous nested-map staging callback with the shared sink and
/// allowance: stages the value's nested maps and appends their roots'
/// locators, as [`TrieValue::stage_nested`] does.
pub type NestedStageVisitor<'a, V, S> = dyn FnMut(
        &V,
        &mut S,
        &mut StageBudget,
        &mut Vec<Locator>,
    ) -> Result<(), <S as TryObjectSink>::Error>
    + 'a;

fn add(left: usize, right: usize) -> Result<usize, StageError> {
    left.checked_add(right).ok_or(StageError::SizeOverflow)
}

/// RLP list size, also a conservative byte-string size. A one-byte string
/// below 0x80 actually omits its prefix; its length alone cannot prove that.
fn framed_size(payload: usize) -> Result<usize, StageError> {
    let length_bytes = if payload < 56 {
        0
    } else {
        (usize::BITS - payload.leading_zeros()).div_ceil(8) as usize
    };
    add(add(payload, 1)?, length_bytes)
}

fn path_size(nibble_count: usize) -> Result<usize, StageError> {
    let bytes = nibbles::encoded_path_len(nibble_count);
    // A one-byte compact path always has its flag nibble below 0x80.
    if bytes == 1 {
        Ok(1)
    } else {
        framed_size(bytes)
    }
}

/// The RLP framing of a branch weight: at most a one-byte header and eight
/// bytes.
fn weight_size(weight: u64) -> usize {
    1 + (u64::BITS - weight.leading_zeros()).div_ceil(8) as usize
}

pub(crate) fn preflight_link<V: TrieValue, E: From<StageError>>(
    link: &Link<V>,
    max_object_bytes: usize,
    budget: &mut StageBudget,
    value_size: &mut dyn FnMut(&V, &mut StageBudget) -> Result<usize, E>,
) -> Result<usize, E> {
    let node = match link {
        Link::Empty => return Ok(1),
        Link::Stored(_) => return Ok(33),
        Link::Mem(node) => node,
    };
    if let Some(length) = node.stored_reference_len() {
        return Ok(length);
    }
    budget.visit()?;
    let payload = match &node.node {
        Node::Bucket { shared, entries } => {
            let mut list = 0;
            for entry in entries.iter() {
                let value = match &entry.value {
                    Held::Inline { value, .. } => {
                        // At most `INLINE_VALUE_MAX` bytes, by construction.
                        framed_size(value_size(value, budget)?.min(INLINE_VALUE_MAX))?
                    }
                    Held::Object(object) => {
                        budget.visit()?;
                        let size = framed_size(value_size(&object.value, budget)?)?;
                        if size > max_object_bytes {
                            return Err(StageError::ObjectTooLarge {
                                size,
                                limit: max_object_bytes,
                            }
                            .into());
                        }
                        33
                    }
                    Held::Stored(_) => 33,
                };
                list = add(list, add(path_size(entry.rest.len())?, value)?)?;
            }
            add(path_size(shared.len())?, framed_size(list)?)?
        }
        Node::Extension { path, child } => {
            let reference = preflight_link(child, max_object_bytes, budget, value_size)?;
            add(path_size(path.len())?, reference)?
        }
        Node::Branch { children, weight } => {
            let mut payload = weight_size(*weight);
            for child in children.iter() {
                payload = add(
                    payload,
                    preflight_link(child, max_object_bytes, budget, value_size)?,
                )?;
            }
            payload
        }
    };
    let size = framed_size(payload)?;
    if size > max_object_bytes {
        return Err(StageError::ObjectTooLarge {
            size,
            limit: max_object_bytes,
        }
        .into());
    }
    Ok(if size < 32 { size } else { 33 })
}

/// A committed reference a new object makes: reported as kept, its
/// locator returned.
fn keep<S: TryObjectSink + ?Sized>(sink: &mut S, at: StoredRef) -> Result<Locator, S::Error> {
    if !at.is_located() {
        return Err(StageError::Unlocated.into());
    }
    sink.keep(at)?;
    Ok(at.locator)
}

/// Stages one value's nested maps and checks that it named as many roots
/// as [`TrieValue::nested_count`] says.
fn stage_value<V: TrieValue, S: TryObjectSink + ?Sized>(
    value: &V,
    sink: &mut S,
    budget: &mut StageBudget,
    nested: &mut NestedStageVisitor<'_, V, S>,
    locators: &mut Vec<Locator>,
) -> Result<(), S::Error> {
    let before = locators.len();
    nested(value, sink, budget, locators)?;
    if locators.len() - before != value.nested_count() {
        return Err(StageError::NestedCount.into());
    }
    Ok(())
}

/// Stages the subtree behind `link` children first and returns the
/// locator a parent's stored form names for it: `None` for an empty link
/// and for an inline node, which its parent's bytes hold.
pub(crate) fn try_stage_link<V: TrieValue, S: TryObjectSink + ?Sized>(
    link: &Link<V>,
    root: bool,
    sink: &mut S,
    budget: &mut StageBudget,
    nested: &mut NestedStageVisitor<'_, V, S>,
) -> Result<Option<Locator>, S::Error> {
    let node = match link {
        Link::Empty => return Ok(None),
        Link::Stored(at) => return keep(sink, *at).map(Some),
        Link::Mem(node) => node,
    };
    if node.from_store() {
        // Committed already: an object of its own keeps its locator, an
        // inline child is part of the parent's bytes (and holds no
        // reference of its own).
        return match node.locator() {
            Some(locator) => {
                let id = node
                    .reference()
                    .as_hash()
                    .unwrap_or_else(|| keccak256(node.reference().as_slice()));
                keep(sink, StoredRef::new(id, locator)).map(Some)
            }
            None if root => Err(StageError::Unlocated.into()),
            None => Ok(None),
        };
    }
    budget.visit()?;
    let mut locators = Vec::new();
    match &node.node {
        Node::Bucket { entries, .. } => {
            let mut nested_roots = Vec::new();
            for entry in entries.iter() {
                match &entry.value {
                    Held::Inline { value, .. } => {
                        stage_value(value, sink, budget, nested, &mut nested_roots)?;
                    }
                    Held::Object(object) => {
                        budget.visit()?;
                        let mut inner = Vec::new();
                        stage_value(&object.value, sink, budget, nested, &mut inner)?;
                        let mut stored = Vec::new();
                        encode_stored(&object.encoding(), &inner, &mut stored);
                        locators.push(sink.record(object.id(), &stored)?);
                    }
                    Held::Stored(at) => locators.push(keep(sink, *at)?),
                }
            }
            locators.extend(nested_roots);
        }
        Node::Extension { child, .. } => {
            locators.extend(try_stage_link(child, false, sink, budget, nested)?);
        }
        Node::Branch { children, .. } => {
            for child in children.iter() {
                locators.extend(try_stage_link(child, false, sink, budget, nested)?);
            }
        }
    }
    let reference = node.reference();
    if !(root || reference.is_hash()) {
        // An inline node is shorter than a hash reference, so it holds
        // none; a value naming a nested root never fits in one either.
        if !locators.is_empty() {
            return Err(StageError::NestedCount.into());
        }
        return Ok(None);
    }
    let mut canonical = Vec::new();
    node.encode(&mut canonical);
    let id = reference
        .as_hash()
        .unwrap_or_else(|| keccak256(canonical.as_slice()));
    let mut stored = canonical;
    let canonical_len = stored.len();
    stored.reserve(8 * locators.len());
    for locator in &locators {
        stored.extend_from_slice(&locator.to_be_bytes());
    }
    debug_assert_eq!(keccak256(&stored[..canonical_len]), id);
    sink.record(id, &stored).map(Some)
}

/// The infallible walk's nested-map hook: stages a value's nested maps and
/// appends their roots' locators.
pub(crate) type NestedStage<'a, V> = dyn FnMut(&V, &mut dyn ObjectSink, &mut Vec<Locator>) + 'a;

/// An [`ObjectSink`] as the sink of the fallible walk.
struct Infallible<'a>(&'a mut dyn ObjectSink);

impl TryObjectSink for Infallible<'_> {
    type Error = StageError;

    fn record(&mut self, id: ObjectId, stored: &[u8]) -> Result<Locator, StageError> {
        Ok(self.0.record(id, stored))
    }

    fn keep(&mut self, at: StoredRef) -> Result<(), StageError> {
        self.0.keep(at);
        Ok(())
    }
}

/// The staging walk without a visit allowance; see
/// [`MerkleMap::stage`](crate::MerkleMap::stage). Returns the root's
/// locator.
///
/// # Panics
///
/// If a new object references an object known only by its hash, or a
/// value's staging hook disagrees with its nested-root count: both are
/// errors of the caller's values, which the fallible walk reports.
pub(crate) fn stage_link<V: TrieValue>(
    root: &Link<V>,
    sink: &mut dyn ObjectSink,
    nested: &mut NestedStage<'_, V>,
) -> Option<Locator> {
    try_stage_link(
        root,
        true,
        &mut Infallible(sink),
        &mut StageBudget::new(u64::MAX),
        &mut |value, sink: &mut Infallible<'_>, _, locators| {
            nested(value, sink.0, locators);
            Ok(())
        },
    )
    .unwrap_or_else(|error| panic!("staging failed: {error}"))
}

/// The destination of a staging walk, one per object space.
pub trait ObjectSink {
    /// Records the new object `id` (keccak256 of its canonical part) with
    /// its stored form, and returns the locator it is stored under. Called
    /// once per reference.
    fn record(&mut self, id: ObjectId, stored: &[u8]) -> Locator;

    /// A new object (or a new root) references the committed object `at`.
    /// The default ignores it.
    fn keep(&mut self, at: StoredRef) {
        let _ = at;
    }
}

/// One object a staging walk emitted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StagedObject {
    /// The locator [`Staged`] gave it.
    pub locator: Locator,
    /// keccak256 of its canonical part.
    pub id: ObjectId,
    /// Its stored form: canonical bytes, then locators.
    pub stored: Vec<u8>,
}

impl StagedObject {
    /// The canonical part: the bytes the id hashes, a proof carries and a
    /// parent's hash names.
    pub fn canonical(&self) -> &[u8] {
        crate::node::split_stored(&self.stored)
            .expect("a staged object has a stored form")
            .0
    }

    /// The locators of what it references, in stored-form order.
    pub fn locators(&self) -> Vec<Locator> {
        crate::node::stored_locators(&self.stored).expect("a staged object has a stored form")
    }
}

/// A simple sink for tests and examples: the staged objects of one space,
/// in emission order (children before parents), under consecutive
/// locators from the first one given; and the committed objects the new
/// ones keep.
///
/// # Panics
///
/// [`keep`](ObjectSink::keep) panics if a stored object is kept twice in
/// one walk (two references to one stored object in one state).
#[derive(Clone, Debug)]
pub struct Staged {
    objects: Vec<StagedObject>,
    next: Locator,
    kept: Vec<StoredRef>,
    seen: std::collections::HashSet<Locator>,
}

impl Default for Staged {
    fn default() -> Self {
        Self::new()
    }
}

impl Staged {
    /// An empty collection whose first object gets locator 1.
    pub fn new() -> Self {
        Self::starting_at(1)
    }

    /// An empty collection whose first object gets `first`.
    ///
    /// # Panics
    ///
    /// If `first` is zero, which is not a locator.
    pub fn starting_at(first: Locator) -> Self {
        assert_ne!(first, crate::UNLOCATED, "locator zero is not a locator");
        Self {
            objects: Vec::new(),
            next: first,
            kept: Vec::new(),
            seen: std::collections::HashSet::new(),
        }
    }

    /// The staged objects in emission order.
    pub fn objects(&self) -> &[StagedObject] {
        &self.objects
    }

    /// Consumes the collection, returning the objects.
    pub fn into_objects(self) -> Vec<StagedObject> {
        self.objects
    }

    /// The locator the next object gets.
    pub const fn next_locator(&self) -> Locator {
        self.next
    }

    /// The committed objects the new ones reference, in walk order.
    pub fn kept(&self) -> &[StoredRef] {
        &self.kept
    }

    /// The number of objects staged.
    pub fn len(&self) -> usize {
        self.objects.len()
    }

    /// Whether nothing was staged.
    pub fn is_empty(&self) -> bool {
        self.objects.is_empty()
    }
}

impl ObjectSink for Staged {
    fn record(&mut self, id: ObjectId, stored: &[u8]) -> Locator {
        let locator = self.next;
        self.next += 1;
        self.objects.push(StagedObject {
            locator,
            id,
            stored: stored.to_vec(),
        });
        locator
    }

    fn keep(&mut self, at: StoredRef) {
        assert!(
            self.seen.insert(at.locator),
            "stored object {} at locator {} is referenced twice",
            at.id,
            at.locator
        );
        self.kept.push(at);
    }
}
