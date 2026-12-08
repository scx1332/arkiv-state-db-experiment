//! Streaming construction from an already sorted sequence of encoded entries.

use std::{fmt, marker::PhantomData};

use alloy_primitives::{B256, keccak256};
use alloy_trie::nodes::RlpNode;

use crate::{
    EMPTY_ROOT_HASH, Locator, ObjectId, TrieKey, TryObjectSink, nibbles,
    node::{
        BUCKET_WEIGHT, INLINE_VALUE_MAX, RawValue, encode_branch, encode_bucket, encode_entry,
        encode_extension, encode_stored, encode_value_object, entry_weight, stored_len,
    },
};

/// An invalid sorted input, or a failure while emitting a completed object.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SortedTrieError<E> {
    /// The supplied key exceeds the key type's encoded-length bound.
    KeyTooLong { len: usize, max: usize },
    /// Values must have nonempty encodings.
    EmptyValue,
    /// Keys must increase strictly; duplicates are rejected as well.
    OutOfOrder,
    /// One key is a strict prefix of another.
    KeyNotPrefixFree,
    /// The entry count cannot be represented by `u64`.
    LengthOverflow,
    /// The sink stopped construction. Earlier objects remain in the sink.
    Sink(E),
    /// A previous sink failure makes this builder unusable.
    Failed,
    /// A value naming nested roots would sit in a node shorter than a hash
    /// reference, which cannot carry locators.
    InlineNested,
}

impl<E: fmt::Display> fmt::Display for SortedTrieError<E> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::KeyTooLong { len, max } => {
                write!(formatter, "encoded key length {len} exceeds maximum {max}")
            }
            Self::EmptyValue => formatter.write_str("a trie value cannot have an empty encoding"),
            Self::OutOfOrder => formatter.write_str("sorted trie keys must increase strictly"),
            Self::KeyNotPrefixFree => formatter.write_str("sorted trie keys must be prefix-free"),
            Self::LengthOverflow => formatter.write_str("sorted trie entry count overflow"),
            Self::Sink(error) => write!(formatter, "sorted trie sink failed: {error}"),
            Self::Failed => formatter.write_str("sorted trie construction already failed"),
            Self::InlineNested => {
                formatter.write_str("a value naming nested roots in an inline node")
            }
        }
    }
}

impl<E: std::error::Error + 'static> std::error::Error for SortedTrieError<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Sink(error) => Some(error),
            _ => None,
        }
    }
}

/// An entry the builder still holds: its whole key in nibbles, its value
/// (inline with the locators of its nested roots, or the id and locator of
/// its value object, already emitted) and its weight.
#[derive(Debug)]
struct Held {
    key: Vec<u8>,
    value: Value,
    weight: u64,
}

#[derive(Debug)]
enum Value {
    Inline(Vec<u8>, Vec<Locator>),
    Hash(B256, Locator),
}

impl Value {
    fn raw(&self) -> RawValue<'_> {
        match self {
            Self::Inline(bytes, _) => RawValue::Inline(bytes),
            Self::Hash(id, _) => RawValue::Hash(*id),
        }
    }
}

/// A complete subtree: its entries, while they may still end up in a bucket
/// (the subtree weighs at most `W` or is one entry), or the reference to the
/// node it was sealed into, with its locator when it is an object of its
/// own.
#[derive(Debug)]
enum Sealed {
    Entries(Vec<Held>),
    Node(RlpNode, Option<Locator>),
}

#[derive(Debug)]
struct Child {
    sealed: Sealed,
    weight: u64,
}

/// A partially completed branch on the rightmost key's path: the depth of
/// its nibble, its completed children, their weight, and whether its whole
/// subtree (the open part included) is known to weigh more than `W`, which
/// makes it a branch for good.
#[derive(Debug)]
struct Branch {
    depth: usize,
    children: [Option<Child>; 16],
    weight: u64,
    heavy: bool,
}

/// Builds the same canonical trie as [`crate::MerkleMap`] from sorted entries.
///
/// Input consists of encoded, strictly increasing, prefix-free keys of at most
/// `K::MAX_LEN` bytes and nonempty encoded values, each with the locators of
/// the nested roots it names. This builder does not invoke either codec's
/// decoder or stage maps referenced by encoded values: callers validate
/// their encodings, emit nested maps first and pass their roots' locators.
///
/// Completed objects are emitted through a [`TryObjectSink`] as soon as their
/// shape is decided: a value of more than
/// [`INLINE_VALUE_MAX`](crate::INLINE_VALUE_MAX) bytes when it is pushed (as
/// its value object), and a node once the entries below its position are
/// complete, or, for a bucket below a branch, once that branch is known to
/// weigh more than [`BUCKET_WEIGHT`](crate::BUCKET_WEIGHT). Until then the
/// builder holds the entries of subtrees that may still become one bucket;
/// they weigh at most `W` in all, plus the last entry. Beyond them only the
/// previous key, a reusable encoding buffer, and the branches on the
/// rightmost path (sixteen child references or held subtrees each) remain in
/// memory. Memory therefore depends on `W`, the longest allowed key and the
/// largest value, not the number of entries. No recursion or whole-trie node
/// set is used. The sink hands out locators and owns any storage buffering.
///
/// All objects of at least 32 bytes and all value objects are emitted, and
/// [`finish`](Self::finish) also emits an inline root as its own object.
/// Invalid input is rejected before changing the builder or sink. A sink
/// failure stops immediately and poisons the builder; previously emitted
/// objects may remain unreferenced. Publishing the returned root belongs to
/// the caller's atomic storage protocol, after `finish` succeeds.
#[derive(Debug)]
pub struct SortedTrieBuilder<K> {
    /// The nibbles of the last accepted key.
    previous: Vec<u8>,
    /// The last accepted entry, not yet in a branch.
    pending: Option<Held>,
    branches: Vec<Branch>,
    encoding: Vec<u8>,
    len: u64,
    failed: bool,
    key: PhantomData<fn() -> K>,
}

impl<K: TrieKey> Default for SortedTrieBuilder<K> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K: TrieKey> SortedTrieBuilder<K> {
    /// Starts an empty stream without preallocating from `K::MAX_LEN`.
    pub const fn new() -> Self {
        Self {
            previous: Vec::new(),
            pending: None,
            branches: Vec::new(),
            encoding: Vec::new(),
            len: 0,
            failed: false,
            key: PhantomData,
        }
    }

    /// Number of successfully accepted entries.
    pub const fn len(&self) -> u64 {
        self.len
    }

    /// Whether no entries have been accepted.
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Accepts the next encoded entry, emitting its value object (when the
    /// value is held by hash) and the objects it completes. `nested` are
    /// the locators of the nested map roots the value names, in the value's
    /// order (empty for a value without nested maps); they follow the value
    /// object, or the bucket that holds the value inline.
    ///
    /// The sink must address the same object space on every call, including
    /// `finish`. Changing a sink's transaction/buffer is fine provided earlier
    /// accepted objects remain available when the completed root is published.
    pub fn push<S: TryObjectSink + ?Sized>(
        &mut self,
        encoded_key: &[u8],
        encoded_value: &[u8],
        nested: &[Locator],
        sink: &mut S,
    ) -> Result<(), SortedTrieError<S::Error>> {
        if self.failed {
            return Err(SortedTrieError::Failed);
        }
        if encoded_key.len() > K::MAX_LEN {
            return Err(SortedTrieError::KeyTooLong {
                len: encoded_key.len(),
                max: K::MAX_LEN,
            });
        }
        if encoded_value.is_empty() {
            return Err(SortedTrieError::EmptyValue);
        }
        let len = self
            .len
            .checked_add(1)
            .ok_or(SortedTrieError::LengthOverflow)?;
        let next = nibbles::unpack(encoded_key);
        let mut common = None;
        if self.len != 0 {
            let shared = nibbles::common_prefix(&self.previous, &next);
            if shared == self.previous.len().min(next.len()) {
                return Err(if self.previous.len() == next.len() {
                    SortedTrieError::OutOfOrder
                } else {
                    SortedTrieError::KeyNotPrefixFree
                });
            }
            if next[shared] < self.previous[shared] {
                return Err(SortedTrieError::OutOfOrder);
            }
            common = Some(shared);
        }

        // Set the poison flag before mutating the frontier or sink.
        self.failed = true;
        if let Some(common) = common {
            // The next key completes the previous entry's subtree below the
            // nibble where the two keys part.
            let child = self.seal_down_to(common + 1, sink)?;
            if self.branches.last().is_none_or(|b| b.depth < common) {
                self.branches.push(Branch {
                    depth: common,
                    children: std::array::from_fn(|_| None),
                    weight: 0,
                    heavy: false,
                });
            }
            let slot = usize::from(self.previous[common]);
            self.attach(slot, child, sink)?;
        }
        let value = if encoded_value.len() > INLINE_VALUE_MAX {
            self.encoding.clear();
            encode_value_object(encoded_value, &mut self.encoding);
            let id = keccak256(&self.encoding);
            let mut stored = Vec::new();
            encode_stored(&self.encoding, nested, &mut stored);
            let locator = sink.record(id, &stored).map_err(SortedTrieError::Sink)?;
            Value::Hash(id, locator)
        } else {
            Value::Inline(encoded_value.to_vec(), nested.to_vec())
        };
        let weight = entry_weight(next.len(), stored_len(encoded_value.len()));
        self.pending = Some(Held {
            key: next.clone(),
            value,
            weight,
        });
        self.previous = next;
        self.mark_heavy(sink)?;
        self.len = len;
        self.failed = false;
        Ok(())
    }

    /// Emits the remaining frontier and returns `(root_hash,
    /// root_locator, entry_count)`. Empty input returns [`EMPTY_ROOT_HASH`]
    /// and no locator without emitting an object.
    pub fn finish<S: TryObjectSink + ?Sized>(
        mut self,
        sink: &mut S,
    ) -> Result<(ObjectId, Option<Locator>, u64), SortedTrieError<S::Error>> {
        if self.failed {
            return Err(SortedTrieError::Failed);
        }
        if self.len == 0 {
            return Ok((EMPTY_ROOT_HASH, None, 0));
        }
        let child = self.seal_down_to(0, sink)?;
        let (root, locator) = self.seal(child, 0, sink)?;
        let (root, locator) = match (root.as_hash(), locator) {
            (Some(id), Some(locator)) => (id, locator), // Already emitted by `emit`.
            _ => {
                // An inline root holds no reference: its stored form is its
                // canonical encoding alone.
                let id = keccak256(root.as_ref());
                let locator = sink
                    .record(id, root.as_ref())
                    .map_err(SortedTrieError::Sink)?;
                (id, locator)
            }
        };
        Ok((root, Some(locator), self.len))
    }

    /// Completes the subtree of the pending entry and of every branch at
    /// depth `floor` or below, returning the topmost of them, positioned at
    /// `floor` or at the depth below the branch that will hold it.
    fn seal_down_to<S: TryObjectSink + ?Sized>(
        &mut self,
        floor: usize,
        sink: &mut S,
    ) -> Result<Child, SortedTrieError<S::Error>> {
        let pending = self
            .pending
            .take()
            .expect("an entry is pending after the first push");
        let mut child = Child {
            weight: pending.weight,
            sealed: Sealed::Entries(vec![pending]),
        };
        while let Some(mut branch) = self.branches.pop_if(|branch| branch.depth >= floor) {
            let start = self
                .branches
                .last()
                .map_or(floor, |above| (above.depth + 1).max(floor));
            let slot = usize::from(self.previous[branch.depth]);
            debug_assert!(branch.children[slot].is_none());
            branch.weight += child.weight;
            branch.children[slot] = Some(child);
            child = self.seal_branch(branch, start, sink)?;
        }
        Ok(child)
    }

    /// Adds a completed child to the deepest branch, sealing it into a node
    /// at once when that branch is known to be a branch for good.
    fn attach<S: TryObjectSink + ?Sized>(
        &mut self,
        slot: usize,
        child: Child,
        sink: &mut S,
    ) -> Result<(), SortedTrieError<S::Error>> {
        let (depth, heavy) = {
            let branch = self.branches.last_mut().expect("the common branch exists");
            debug_assert!(branch.children[slot].is_none());
            branch.weight += child.weight;
            (branch.depth, branch.heavy)
        };
        let child = if heavy {
            self.sealed(child, depth + 1, sink)?
        } else {
            child
        };
        self.branches
            .last_mut()
            .expect("the common branch exists")
            .children[slot] = Some(child);
        Ok(())
    }

    /// Marks every branch whose subtree, its open part counted, now weighs
    /// more than `W` (a branch for good), and seals the subtrees it holds as
    /// entries into buckets. Such branches form the top of the stack, so the
    /// walk up stops at the first branch already marked.
    fn mark_heavy<S: TryObjectSink + ?Sized>(
        &mut self,
        sink: &mut S,
    ) -> Result<(), SortedTrieError<S::Error>> {
        let mut weight = self.pending.as_ref().map_or(0, |pending| pending.weight);
        for index in (0..self.branches.len()).rev() {
            weight += self.branches[index].weight;
            if weight <= BUCKET_WEIGHT {
                continue;
            }
            if self.branches[index].heavy {
                break;
            }
            self.branches[index].heavy = true;
            let depth = self.branches[index].depth;
            for slot in 0..16 {
                if let Some(child) = self.branches[index].children[slot].take() {
                    let child = self.sealed(child, depth + 1, sink)?;
                    self.branches[index].children[slot] = Some(child);
                }
            }
        }
        Ok(())
    }

    /// Seals a completed branch whose subtree starts at nibble `start`: one
    /// bucket of all its entries when they weigh at most `W` (its children
    /// then weigh less and are all still held); otherwise the branch, its
    /// children sealed into nodes, below an extension over the nibbles from
    /// `start` to the branch's own.
    fn seal_branch<S: TryObjectSink + ?Sized>(
        &mut self,
        branch: Branch,
        start: usize,
        sink: &mut S,
    ) -> Result<Child, SortedTrieError<S::Error>> {
        let Branch {
            depth,
            children,
            weight,
            ..
        } = branch;
        let held = children.iter().flatten().all(|child| match child.sealed {
            Sealed::Entries(_) => true,
            Sealed::Node(..) => false,
        });
        debug_assert!(weight > BUCKET_WEIGHT || held);
        if weight <= BUCKET_WEIGHT && held {
            let mut entries = Vec::new();
            for child in children.into_iter().flatten() {
                if let Sealed::Entries(child) = child.sealed {
                    entries.extend(child);
                }
            }
            return Ok(Child {
                sealed: Sealed::Entries(entries),
                weight,
            });
        }
        let mut references: [Option<RlpNode>; 16] = std::array::from_fn(|_| None);
        let mut locators = Vec::new();
        for (slot, child) in children.into_iter().enumerate() {
            if let Some(child) = child {
                let (reference, locator) = self.seal(child, depth + 1, sink)?;
                references[slot] = Some(reference);
                locators.extend(locator);
            }
        }
        debug_assert!(references.iter().flatten().count() >= 2);
        self.encoding.clear();
        encode_branch(&references, weight, &mut self.encoding);
        let (mut reference, mut locator) = self.emit(&locators, sink)?;
        if start < depth {
            self.encoding.clear();
            encode_extension(&self.previous[start..depth], &reference, &mut self.encoding);
            (reference, locator) = self.emit(&Vec::from_iter(locator), sink)?;
        }
        Ok(Child {
            sealed: Sealed::Node(reference, locator),
            weight,
        })
    }

    /// `child`, with held entries sealed into a bucket at nibble `depth`.
    fn sealed<S: TryObjectSink + ?Sized>(
        &mut self,
        child: Child,
        depth: usize,
        sink: &mut S,
    ) -> Result<Child, SortedTrieError<S::Error>> {
        let weight = child.weight;
        let (reference, locator) = self.seal(child, depth, sink)?;
        Ok(Child {
            sealed: Sealed::Node(reference, locator),
            weight,
        })
    }

    /// Seals a completed subtree positioned at nibble `depth` into a node:
    /// held entries become one bucket over their longest common prefix; a
    /// sealed node is returned as is. Returns the node's reference and, for
    /// an object of its own, its locator.
    fn seal<S: TryObjectSink + ?Sized>(
        &mut self,
        child: Child,
        depth: usize,
        sink: &mut S,
    ) -> Result<(RlpNode, Option<Locator>), SortedTrieError<S::Error>> {
        let entries = match child.sealed {
            Sealed::Node(reference, locator) => return Ok((reference, locator)),
            Sealed::Entries(entries) => entries,
        };
        let (first, last) = (&entries[0].key, &entries[entries.len() - 1].key);
        let at = depth + nibbles::common_prefix(&first[depth..], &last[depth..]);
        let mut payload = Vec::new();
        for entry in &entries {
            encode_entry(&entry.key[at..], entry.value.raw(), &mut payload);
        }
        // Values held by hash first, then the nested roots of inline values.
        let mut locators: Vec<Locator> = entries
            .iter()
            .filter_map(|entry| match &entry.value {
                Value::Hash(_, locator) => Some(*locator),
                Value::Inline(..) => None,
            })
            .collect();
        for entry in &entries {
            if let Value::Inline(_, nested) = &entry.value {
                locators.extend_from_slice(nested);
            }
        }
        self.encoding.clear();
        encode_bucket(&first[depth..at], &payload, &mut self.encoding);
        self.emit(&locators, sink)
    }

    /// Emits the encoding in `self.encoding` with `locators` when it is an
    /// object of its own (32 bytes or more); an inline node must hold none.
    fn emit<S: TryObjectSink + ?Sized>(
        &self,
        locators: &[Locator],
        sink: &mut S,
    ) -> Result<(RlpNode, Option<Locator>), SortedTrieError<S::Error>> {
        let reference = RlpNode::from_rlp(&self.encoding);
        match reference.as_hash() {
            Some(id) => {
                let mut stored = Vec::new();
                encode_stored(&self.encoding, locators, &mut stored);
                let locator = sink.record(id, &stored).map_err(SortedTrieError::Sink)?;
                Ok((reference, Some(locator)))
            }
            None if locators.is_empty() => Ok((reference, None)),
            None => Err(SortedTrieError::InlineNested),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Branch, Held, Sealed, SortedTrieBuilder, SortedTrieError, Value};
    use crate::{BUCKET_WEIGHT, ObjectId, StageError, TryObjectSink};

    #[derive(Default)]
    struct Discard {
        calls: u64,
    }

    impl TryObjectSink for Discard {
        type Error = StageError;

        fn record(&mut self, _: ObjectId, _: &[u8]) -> Result<u64, StageError> {
            self.calls += 1;
            Ok(self.calls)
        }
    }

    fn held_bytes(held: &Held) -> usize {
        std::mem::size_of::<Held>()
            + held.key.capacity()
            + match &held.value {
                Value::Inline(bytes, nested) => bytes.capacity() + 8 * nested.capacity(),
                Value::Hash(..) => 0,
            }
    }

    /// Heap and frame bytes the builder retains, held entries included, and
    /// the weight of the entries it holds.
    fn retained<K>(builder: &SortedTrieBuilder<K>) -> (usize, u64) {
        let mut bytes = builder.previous.capacity()
            + builder.encoding.capacity()
            + builder.branches.capacity() * std::mem::size_of::<Branch>();
        let mut weight = 0;
        let mut held: Vec<&Held> = builder.pending.iter().collect();
        for branch in &builder.branches {
            for child in branch.children.iter().flatten() {
                if let Sealed::Entries(entries) = &child.sealed {
                    bytes += entries.capacity() * std::mem::size_of::<Held>();
                    held.extend(entries);
                }
            }
        }
        for entry in held {
            bytes += held_bytes(entry);
            weight += entry.weight;
        }
        (bytes, weight)
    }

    #[test]
    fn long_stream_retains_only_a_key_and_weight_bounded_frontier() {
        let mut builder = SortedTrieBuilder::<u64>::new();
        let mut sink = Discard::default();
        let mut maximum = 0;
        for index in 0_u64..100_000 {
            builder
                .push(&index.to_be_bytes(), &[0x55; 64], &[], &mut sink)
                .unwrap();
            assert!(builder.branches.len() <= 16);
            let (bytes, weight) = retained(&builder);
            // The held entries weigh at most `W` plus the pending entry.
            assert!(weight <= BUCKET_WEIGHT + 74, "holds {weight}");
            maximum = maximum.max(bytes);
        }
        // Independent of the 100,000 entries already emitted: the held
        // entries (at most 56 of 74 bytes of weight), sixteen frames, and
        // a bucket's encoding buffer.
        assert!(maximum < 48 * 1024, "retained {maximum} bytes");
        assert!(
            sink.calls >= 100_000 / 56,
            "completed buckets must stream before finish"
        );
        assert_eq!(builder.finish(&mut sink).unwrap().2, 100_000);
    }

    #[test]
    fn every_key_nibble_can_have_a_branch_without_retaining_subtrees() {
        let mut builder = SortedTrieBuilder::<[u8; 128]>::new();
        let mut sink = Discard::default();
        let mut key = [0; 128];
        builder.push(&key, &[0x55; 64], &[], &mut sink).unwrap();
        for depth in 0..256 {
            key[depth / 2] |= if depth % 2 == 0 { 0x10 } else { 0x01 };
            builder.push(&key, &[0x55; 64], &[], &mut sink).unwrap();
            assert_eq!(builder.branches.len(), depth + 1);
            let (_, weight) = retained(&builder);
            // An entry weighs 128 + 64 + 2 = 194 bytes.
            assert!(weight <= BUCKET_WEIGHT + 194, "holds {weight}");
        }
        let (bytes, _) = retained(&builder);
        assert!(bytes < 256 * std::mem::size_of::<Branch>() + 24 * 1024);
        assert_eq!(builder.finish(&mut sink).unwrap().2, 257);
    }

    #[test]
    fn count_overflow_does_not_emit_or_mutate() {
        let mut builder = SortedTrieBuilder::<u64>::new();
        let mut sink = Discard::default();
        builder
            .push(&0_u64.to_be_bytes(), &[1], &[], &mut sink)
            .unwrap();
        builder.len = u64::MAX;
        assert_eq!(
            builder.push(&1_u64.to_be_bytes(), &[1], &[], &mut sink),
            Err(SortedTrieError::LengthOverflow)
        );
        assert_eq!(builder.len(), u64::MAX);
        assert_eq!(builder.previous, vec![0; 16]);
        assert_eq!(sink.calls, 0);
    }
}
