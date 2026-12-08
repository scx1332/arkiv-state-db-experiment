//! Postings: the ordered set of record ids that hold one term (state
//! layout 3).
//!
//! A term entry's value is a [`Posting`]. Its first eight bytes are `len`,
//! the number of record ids (big-endian, never zero); the rest depends on
//! `len` alone:
//!
//! - `len ≤ POSTING_DIRECT_MAX` (7): the ids themselves, eight bytes each,
//!   big-endian, strictly ascending (a *direct* posting, 16 to 64 bytes, so
//!   always inside the term bucket);
//! - otherwise the root hash of the posting's *directory*: 40 bytes in all
//!   (a *chunked* posting).
//!
//! A record id is cut into a chunk number, `id >> POSTING_CHUNK_BITS`, and a
//! low part, its low 14 bits. The directory is an ordinary layout-3 map from
//! the chunk number (a `u64` key, eight bytes big-endian) to a
//! [`Container`] of the low parts of the posting's ids in that chunk; a
//! chunk without ids has no entry. A container of fewer than
//! [`BITMAP_MIN_IDS`] ids is their low parts as `u16` big-endian, strictly
//! ascending (2 to 2,046 bytes); a container of more is a bitmap of
//! [`BITMAP_BYTES`] bytes, where the id with low part `i` is bit
//! `0x80 >> (i & 7)` of byte `i >> 3`. The two forms never have the same
//! length, so the length tells them apart.
//!
//! Every form follows from the id set, so a set of ids has one encoding:
//! the eighth id builds the directory and the seventh last returns to
//! direct ids; the 1,024th id of a chunk turns its list into a bitmap and
//! the 1,023rd last turns it back. The directory lives in the namespace's
//! object space, like the term map; its containers of at most 64 bytes are
//! inside its buckets and longer ones are value objects of their own (the
//! trie crate's rule). Equal postings are stored once.
//!
//! The directory handle a chunked posting decodes to is opened with the
//! posting's id count as its entry count: the term value records ids, not
//! chunks, and the trie needs a nonzero count only to check that a removal
//! empties a map exactly when its count reaches zero. A chunked posting
//! never empties its directory (it returns to direct ids at seven), and the
//! id count is never below the chunk count, so that check never fails; the
//! engine never reads the directory handle's count.

use std::{fmt, sync::Arc};

use arkiv_db_trie::{
    CodecError, EMPTY_ROOT_HASH, Locator, MemoryOnly, MerkleMap, NodeLoader, ObjectSink, Probe,
    Range, SortedTrieBuilder, SortedTrieError, TrieError, TrieKey, TrieValue, TryObjectSink,
};

use crate::{codec::B256, record::RecordId};

/// Most ids a posting holds directly, in its term entry.
pub const POSTING_DIRECT_MAX: u64 = 7;
/// Bits of a record id below its chunk number.
pub const POSTING_CHUNK_BITS: u32 = 14;
/// Ids per chunk: 16,384.
pub const CHUNK_IDS: usize = 1 << POSTING_CHUNK_BITS;
/// The length of a bitmap container: one bit per id of a chunk, 2,048.
pub const BITMAP_BYTES: usize = CHUNK_IDS / 8;
/// The fewest ids a bitmap container holds, 1,024: a list of that many would
/// be as long as a bitmap.
pub const BITMAP_MIN_IDS: usize = BITMAP_BYTES / 2;

const LOW_MASK: u64 = CHUNK_IDS as u64 - 1;

/// A chunked posting's directory: chunk number → container.
pub(crate) type Directory = MerkleMap<u64, Container>;

/// The chunk number of `id`.
pub(crate) const fn chunk_of(id: RecordId) -> u64 {
    id.ordinal() >> POSTING_CHUNK_BITS
}

/// The low part of `id`, its position inside its chunk.
pub(crate) const fn low_of(id: RecordId) -> u16 {
    (id.ordinal() & LOW_MASK) as u16
}

/// The id at `low` of chunk `chunk`; `None` for id zero or a chunk number
/// no id has.
pub(crate) fn id_at(chunk: u64, low: u16) -> Option<RecordId> {
    if chunk >> (u64::BITS - POSTING_CHUNK_BITS) != 0 {
        return None;
    }
    RecordId::from_ordinal((chunk << POSTING_CHUNK_BITS) | u64::from(low))
}

fn inconsistent(reason: &'static str) -> TrieError {
    TrieError::Inconsistent { reason }
}

/// The low parts of one chunk's ids, in their canonical encoding (a list or
/// a bitmap). Cloning is O(1).
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Container {
    bytes: Arc<[u8]>,
    count: u32,
}

impl fmt::Debug for Container {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Container")
            .field("bitmap", &self.is_bitmap())
            .field("count", &self.count)
            .finish()
    }
}

impl Container {
    /// The container of `lows`: strictly ascending, nonempty, each below
    /// [`CHUNK_IDS`].
    pub(crate) fn from_lows(lows: &[u16]) -> Self {
        debug_assert!(!lows.is_empty());
        debug_assert!(lows.windows(2).all(|pair| pair[0] < pair[1]));
        debug_assert!(lows.iter().all(|low| usize::from(*low) < CHUNK_IDS));
        let bytes: Vec<u8> = if lows.len() < BITMAP_MIN_IDS {
            lows.iter().flat_map(|low| low.to_be_bytes()).collect()
        } else {
            let mut bitmap = vec![0u8; BITMAP_BYTES];
            for low in lows {
                bitmap[usize::from(*low >> 3)] |= 0x80 >> (low & 7);
            }
            bitmap
        };
        Self {
            bytes: Arc::from(bytes),
            count: lows.len() as u32,
        }
    }

    /// The number of ids.
    pub(crate) const fn len(&self) -> usize {
        self.count as usize
    }

    /// Whether the container is a bitmap (else a list).
    pub(crate) fn is_bitmap(&self) -> bool {
        self.bytes.len() == BITMAP_BYTES
    }

    /// The encoding.
    pub(crate) fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    fn list_low(&self, index: usize) -> u16 {
        u16::from_be_bytes([self.bytes[2 * index], self.bytes[2 * index + 1]])
    }

    fn bit(&self, low: u16) -> bool {
        self.bytes[usize::from(low >> 3)] & (0x80 >> (low & 7)) != 0
    }

    /// Whether the chunk holds the id with low part `low`.
    pub(crate) fn contains(&self, low: u16) -> bool {
        if self.is_bitmap() {
            usize::from(low) < CHUNK_IDS && self.bit(low)
        } else {
            self.list_position(low).is_ok()
        }
    }

    fn list_position(&self, low: u16) -> Result<usize, usize> {
        let (mut lo, mut hi) = (0, self.len());
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            match self.list_low(mid).cmp(&low) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => return Ok(mid),
            }
        }
        Err(lo)
    }

    /// The smallest low part held that is at least `position`.
    pub(crate) fn next_from(&self, position: u32) -> Option<u16> {
        if position as usize >= CHUNK_IDS {
            return None;
        }
        let position = position as u16;
        if !self.is_bitmap() {
            let index = match self.list_position(position) {
                Ok(index) | Err(index) => index,
            };
            return (index < self.len()).then(|| self.list_low(index));
        }
        let mut byte = usize::from(position >> 3);
        // Bits of the first byte below `position` are masked off.
        let mut bits = self.bytes[byte] & (0xff >> (position & 7));
        loop {
            if bits != 0 {
                return Some((byte as u16) << 3 | bits.leading_zeros() as u16);
            }
            byte += 1;
            bits = *self.bytes.get(byte)?;
        }
    }

    /// Every low part, ascending.
    pub(crate) fn lows(&self) -> Vec<u16> {
        let mut lows = Vec::with_capacity(self.len());
        let mut next = self.next_from(0);
        while let Some(low) = next {
            lows.push(low);
            next = self.next_from(u32::from(low) + 1);
        }
        lows
    }

    /// The container with `low` added; `None` when it is already held.
    pub(crate) fn inserted(&self, low: u16) -> Option<Self> {
        if self.contains(low) {
            return None;
        }
        if self.is_bitmap() {
            let mut bytes = self.bytes.to_vec();
            bytes[usize::from(low >> 3)] |= 0x80 >> (low & 7);
            return Some(Self {
                bytes: Arc::from(bytes),
                count: self.count + 1,
            });
        }
        let mut lows = self.lows();
        let index = lows.partition_point(|held| *held < low);
        lows.insert(index, low);
        Some(Self::from_lows(&lows))
    }

    /// The container with `low` taken out: `None` when it is not held,
    /// `Some(None)` when the container empties.
    pub(crate) fn removed(&self, low: u16) -> Option<Option<Self>> {
        if !self.contains(low) {
            return None;
        }
        if self.count == 1 {
            return Some(None);
        }
        if self.is_bitmap() && self.len() > BITMAP_MIN_IDS {
            let mut bytes = self.bytes.to_vec();
            bytes[usize::from(low >> 3)] &= !(0x80 >> (low & 7));
            return Some(Some(Self {
                bytes: Arc::from(bytes),
                count: self.count - 1,
            }));
        }
        let mut lows = self.lows();
        lows.retain(|held| *held != low);
        Some(Some(Self::from_lows(&lows)))
    }

    /// Decodes a container strictly: a list of 1 to 1,023 strictly
    /// ascending low parts below 16,384, or a bitmap of exactly 2,048 bytes
    /// with at least 1,024 bits set. Every other byte string is refused.
    pub(crate) fn decode_strict(bytes: &[u8]) -> Result<Self, &'static str> {
        match bytes.len() {
            0 => Err("empty container"),
            BITMAP_BYTES => {
                let count: u32 = bytes.iter().map(|byte| byte.count_ones()).sum();
                if (count as usize) < BITMAP_MIN_IDS {
                    return Err("bitmap container of fewer than 1,024 ids");
                }
                Ok(Self {
                    bytes: Arc::from(bytes),
                    count,
                })
            }
            len if len > BITMAP_BYTES => Err("container longer than a bitmap"),
            len if len % 2 == 1 => Err("container of odd length"),
            len => {
                let mut previous: Option<u16> = None;
                for pair in bytes.chunks_exact(2) {
                    let low = u16::from_be_bytes([pair[0], pair[1]]);
                    if usize::from(low) >= CHUNK_IDS {
                        return Err("container id outside its chunk");
                    }
                    if previous.is_some_and(|previous| previous >= low) {
                        return Err("container ids out of order or repeated");
                    }
                    previous = Some(low);
                }
                Ok(Self {
                    bytes: Arc::from(bytes),
                    count: (len / 2) as u32,
                })
            }
        }
    }
}

/// The 64-bit words of a bitmap container: 256.
pub(crate) const BITMAP_WORDS: usize = BITMAP_BYTES / 8;

impl Container {
    /// Word `index` of a bitmap: low parts `64 · index` to `64 · index + 63`,
    /// the lowest at the most significant bit.
    fn word(&self, index: usize) -> u64 {
        let bytes = &self.bytes[8 * index..8 * index + 8];
        u64::from_be_bytes(bytes.try_into().expect("eight bytes"))
    }

    /// The low parts of a list, ascending.
    fn list(&self) -> impl Iterator<Item = u16> + '_ {
        self.bytes
            .chunks_exact(2)
            .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
    }

    /// The low parts as a [`Lows`], a list or a bitmap as stored.
    pub(crate) fn to_lows(&self) -> Lows {
        if self.is_bitmap() {
            Lows::Bits(Box::new(std::array::from_fn(|index| self.word(index))))
        } else {
            Lows::List(self.list().collect())
        }
    }
}

/// The low parts of one chunk's ids as a chunk-wise set operation holds its
/// running result: a strictly ascending list, or a bitmap of
/// [`BITMAP_WORDS`] words (the layout of a bitmap container read as
/// big-endian words). Either form may hold any number of ids, none
/// included.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Lows {
    List(Vec<u16>),
    Bits(Box<[u64; BITMAP_WORDS]>),
}

impl Lows {
    /// The number of ids.
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::List(lows) => lows.len(),
            Self::Bits(words) => words.iter().map(|word| word.count_ones() as usize).sum(),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        match self {
            Self::List(lows) => lows.is_empty(),
            Self::Bits(words) => words.iter().all(|word| *word == 0),
        }
    }

    /// What combining with `container` examines, the unit of its charge:
    /// both bitmaps, their [`BITMAP_WORDS`] words; a list and a bitmap, the
    /// list's entries (each tested against the bitmap); two lists, the
    /// shorter one's entries (each searched in the longer).
    pub(crate) fn examined(&self, container: &Container) -> u64 {
        let examined = match (self, container.is_bitmap()) {
            (Self::Bits(_), true) => BITMAP_WORDS,
            (Self::Bits(_), false) => container.len(),
            (Self::List(lows), true) => lows.len(),
            (Self::List(lows), false) => lows.len().min(container.len()),
        };
        examined as u64
    }

    /// Keeps the ids `container` holds (`keep`) or does not hold.
    pub(crate) fn combine(&mut self, container: &Container, keep: bool) {
        match self {
            Self::List(lows) if container.is_bitmap() || lows.len() <= container.len() => {
                lows.retain(|low| container.contains(*low) == keep);
            }
            Self::List(lows) => {
                // The container's list is the shorter: search each of its
                // entries in ours.
                let found: Vec<usize> = container
                    .list()
                    .filter_map(|low| lows.binary_search(&low).ok())
                    .collect();
                if keep {
                    *lows = found.into_iter().map(|index| lows[index]).collect();
                } else {
                    let mut drop = found.into_iter().peekable();
                    let mut index = 0;
                    lows.retain(|_| {
                        let dropped = drop.next_if_eq(&index).is_some();
                        index += 1;
                        !dropped
                    });
                }
            }
            Self::Bits(words) if container.is_bitmap() => {
                for (index, word) in words.iter_mut().enumerate() {
                    let other = container.word(index);
                    *word &= if keep { other } else { !other };
                }
            }
            Self::Bits(words) => {
                let held = |words: &[u64; BITMAP_WORDS], low: u16| {
                    words[usize::from(low >> 6)] & (1 << (63 - (low & 63))) != 0
                };
                if keep {
                    *self = Self::List(container.list().filter(|low| held(words, *low)).collect());
                } else {
                    for low in container.list() {
                        words[usize::from(low >> 6)] &= !(1 << (63 - (low & 63)));
                    }
                }
            }
        }
    }

    /// Drops the ids below `low`.
    pub(crate) fn drop_below(&mut self, low: u16) {
        match self {
            Self::List(lows) => lows.retain(|held| *held >= low),
            Self::Bits(words) => {
                let word = usize::from(low >> 6);
                words[..word].fill(0);
                if let Some(first) = words.get_mut(word) {
                    *first &= u64::MAX >> (low & 63);
                }
            }
        }
    }

    /// The low parts, ascending.
    pub(crate) fn iter(&self) -> LowsIter<'_> {
        LowsIter {
            lows: self,
            index: 0,
            word: match self {
                Self::List(_) => 0,
                Self::Bits(words) => words[0],
            },
        }
    }
}

/// The low parts of a [`Lows`], ascending.
pub(crate) struct LowsIter<'l> {
    lows: &'l Lows,
    /// The list position, or the bitmap word being read.
    index: usize,
    /// The bitmap word's bits not yet yielded.
    word: u64,
}

impl Iterator for LowsIter<'_> {
    type Item = u16;

    fn next(&mut self) -> Option<u16> {
        match self.lows {
            Lows::List(lows) => {
                let low = lows.get(self.index).copied();
                self.index += 1;
                low
            }
            Lows::Bits(words) => loop {
                if self.word != 0 {
                    let bit = self.word.leading_zeros();
                    self.word &= !(1 << (63 - bit));
                    return Some((self.index as u16) << 6 | bit as u16);
                }
                self.index += 1;
                self.word = *words.get(self.index)?;
            },
        }
    }
}

impl TrieValue for Container {
    fn encode(&self) -> Vec<u8> {
        self.bytes.to_vec()
    }

    fn encoded_len(&self) -> usize {
        self.bytes.len()
    }

    fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        Self::decode_strict(bytes).map_err(CodecError::new)
    }

    fn heap_bytes(&self) -> usize {
        2 * std::mem::size_of::<usize>() + self.bytes.len()
    }
}

/// The record ids holding one term: held directly, or chunked under a
/// directory (see the [module](self) documentation). Cloning is O(1).
#[derive(Clone, Debug)]
pub(crate) enum Posting {
    /// One to [`POSTING_DIRECT_MAX`] ids, strictly ascending.
    Direct(Arc<[RecordId]>),
    /// More ids: their count and the directory of their chunks.
    Chunked { len: u64, directory: Directory },
}

/// The directory handle of a chunked posting with `len` ids and root
/// `root`; see the [module](self) documentation for its entry count.
fn directory_handle(root: B256, len: u64) -> Result<Directory, TrieError> {
    Directory::from_root(root, len)
}

impl Posting {
    /// The posting of one id.
    pub(crate) fn single(id: RecordId) -> Self {
        Self::Direct(Arc::from([id]))
    }

    /// The number of ids (never zero).
    pub(crate) fn len(&self) -> u64 {
        match self {
            Self::Direct(ids) => ids.len() as u64,
            Self::Chunked { len, .. } => *len,
        }
    }

    /// The directory of a chunked posting.
    pub(crate) const fn directory(&self) -> Option<&Directory> {
        match self {
            Self::Direct(_) => None,
            Self::Chunked { directory, .. } => Some(directory),
        }
    }

    /// The directory root of a chunked posting.
    pub(crate) fn directory_root(&self) -> Option<B256> {
        self.directory().map(Directory::root_hash)
    }

    /// The posting of `ids` (strictly ascending, nonempty), built in memory.
    pub(crate) fn from_sorted(ids: &[RecordId]) -> Option<Self> {
        if ids.is_empty() {
            return None;
        }
        debug_assert!(ids.windows(2).all(|pair| pair[0] < pair[1]));
        if ids.len() as u64 <= POSTING_DIRECT_MAX {
            return Some(Self::Direct(Arc::from(ids)));
        }
        let mut directory = Directory::new();
        let mut start = 0;
        while start < ids.len() {
            let chunk = chunk_of(ids[start]);
            let end = start + ids[start..].partition_point(|id| chunk_of(*id) == chunk);
            let lows: Vec<u16> = ids[start..end].iter().map(|id| low_of(*id)).collect();
            directory = directory
                .put(
                    &chunk,
                    Container::from_lows(&lows),
                    &MemoryOnly,
                    &mut Probe::new(),
                )
                .expect("a map built in memory reads nothing")
                .0;
            start = end;
        }
        Some(Self::Chunked {
            len: ids.len() as u64,
            directory,
        })
    }

    /// The posting with `id` added. `id` must not be held.
    pub(crate) fn insert<L>(
        &self,
        id: RecordId,
        loader: &L,
        probe: &mut Probe,
    ) -> Result<Self, L::Error>
    where
        L: NodeLoader<Container> + ?Sized,
    {
        match self {
            Self::Direct(ids) => {
                let index = match ids.binary_search(&id) {
                    Ok(_) => return Err(inconsistent("an id is already in its posting").into()),
                    Err(index) => index,
                };
                let mut ids = ids.to_vec();
                ids.insert(index, id);
                Ok(Self::from_sorted(&ids).expect("nonempty"))
            }
            Self::Chunked { len, directory } => {
                let chunk = chunk_of(id);
                let container = match directory.get(&chunk, loader, probe)? {
                    Some(container) => container
                        .inserted(low_of(id))
                        .ok_or(inconsistent("an id is already in its posting"))?,
                    None => Container::from_lows(&[low_of(id)]),
                };
                let (directory, _) = directory.put(&chunk, container, loader, probe)?;
                Ok(Self::Chunked {
                    len: len + 1,
                    directory,
                })
            }
        }
    }

    /// The posting with `id` taken out, `None` when it empties. `id` must be
    /// held.
    pub(crate) fn remove<L>(
        &self,
        id: RecordId,
        loader: &L,
        probe: &mut Probe,
    ) -> Result<Option<Self>, L::Error>
    where
        L: NodeLoader<Container> + ?Sized,
    {
        let absent = || inconsistent("an id is missing from its posting");
        match self {
            Self::Direct(ids) => {
                let index = ids.binary_search(&id).map_err(|_| absent())?;
                let mut ids = ids.to_vec();
                ids.remove(index);
                Ok(Self::from_sorted(&ids))
            }
            Self::Chunked { len, .. } if *len == POSTING_DIRECT_MAX + 1 => {
                // Back to direct ids: read the eight, drop one.
                let mut ids = Vec::with_capacity(*len as usize);
                let mut range = self.range_from(RecordId::MIN, loader);
                for next in range.by_ref() {
                    ids.push(next?);
                }
                let visits = range.probe();
                probe.nodes += visits.nodes;
                probe.loads += visits.loads;
                if ids.len() as u64 != *len {
                    return Err(inconsistent("a posting's count disagrees with its ids").into());
                }
                let index = ids.binary_search(&id).map_err(|_| absent())?;
                ids.remove(index);
                Ok(Self::from_sorted(&ids))
            }
            Self::Chunked { len, directory } => {
                let chunk = chunk_of(id);
                let container = directory.get(&chunk, loader, probe)?.ok_or_else(absent)?;
                let directory = match container.removed(low_of(id)).ok_or_else(absent)? {
                    None => directory.delete(&chunk, loader, probe)?.0,
                    Some(container) => directory.put(&chunk, container, loader, probe)?.0,
                };
                Ok(Some(Self::Chunked {
                    len: len - 1,
                    directory,
                }))
            }
        }
    }

    /// Whether `id` is held: a directory lookup (and a container read) for
    /// a chunked posting.
    pub(crate) fn contains<L>(
        &self,
        id: RecordId,
        loader: &L,
        probe: &mut Probe,
    ) -> Result<bool, L::Error>
    where
        L: NodeLoader<Container> + ?Sized,
    {
        match self {
            Self::Direct(ids) => Ok(ids.binary_search(&id).is_ok()),
            Self::Chunked { directory, .. } => Ok(directory
                .get(&chunk_of(id), loader, probe)?
                .is_some_and(|container| container.contains(low_of(id)))),
        }
    }

    /// Iterates lazily, ascending, over the ids at or after `from`: a
    /// directory seek to `from`'s chunk, then the containers in order.
    pub(crate) fn range_from<'l, L>(&self, from: RecordId, loader: &'l L) -> PostingRange<'l, L>
    where
        L: NodeLoader<Container> + ?Sized,
    {
        let state = match self {
            Self::Direct(ids) => RangeState::Direct {
                next: ids.partition_point(|id| *id < from),
                ids: Arc::clone(ids),
            },
            Self::Chunked { directory, .. } => RangeState::Chunked {
                chunks: Box::new(directory.range_from(&chunk_of(from), loader)),
                current: None,
                start: Some((chunk_of(from), low_of(from))),
            },
        };
        PostingRange { state, done: false }
    }

    /// Iterates lazily over every id, ascending.
    pub(crate) fn iter<'l, L>(&self, loader: &'l L) -> PostingRange<'l, L>
    where
        L: NodeLoader<Container> + ?Sized,
    {
        self.range_from(RecordId::MIN, loader)
    }
}

impl TrieValue for Posting {
    /// `len ‖ ids` or `len ‖ directory root`.
    fn encode(&self) -> Vec<u8> {
        let mut out = self.len().to_be_bytes().to_vec();
        match self {
            Self::Direct(ids) => {
                for id in ids.iter() {
                    out.extend_from_slice(&id.ordinal().to_be_bytes());
                }
            }
            Self::Chunked { directory, .. } => {
                out.extend_from_slice(directory.root_hash().as_slice())
            }
        }
        out
    }

    /// Known without hashing the directory.
    fn encoded_len(&self) -> usize {
        match self {
            Self::Direct(ids) => 8 + 8 * ids.len(),
            Self::Chunked { .. } => 40,
        }
    }

    /// Reads `len` first and requires exactly the form and length it
    /// implies: `len ≥ 1`; for `len ≤ 7`, `len` nonzero ids strictly
    /// ascending; otherwise a directory root other than the empty root.
    fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let (head, rest) = bytes
            .split_first_chunk::<8>()
            .ok_or_else(|| CodecError::new("a posting shorter than its count"))?;
        let len = u64::from_be_bytes(*head);
        if len == 0 {
            return Err(CodecError::new("an empty posting"));
        }
        if len <= POSTING_DIRECT_MAX {
            if rest.len() as u64 != 8 * len {
                return Err(CodecError::new("a direct posting of the wrong length"));
            }
            let mut ids = Vec::with_capacity(len as usize);
            for raw in rest.chunks_exact(8) {
                let ordinal = u64::from_be_bytes(raw.try_into().expect("8 bytes"));
                let id = RecordId::from_ordinal(ordinal)
                    .ok_or_else(|| CodecError::new("a posting holds id zero"))?;
                if ids.last().is_some_and(|last| *last >= id) {
                    return Err(CodecError::new("posting ids out of order or repeated"));
                }
                ids.push(id);
            }
            return Ok(Self::Direct(Arc::from(ids)));
        }
        if rest.len() != 32 {
            return Err(CodecError::new("a chunked posting of the wrong length"));
        }
        let root = B256::from_slice(rest);
        if root == EMPTY_ROOT_HASH {
            return Err(CodecError::new("a chunked posting with an empty directory"));
        }
        let directory =
            directory_handle(root, len).map_err(|error| CodecError::new(error.to_string()))?;
        Ok(Self::Chunked { len, directory })
    }

    /// A chunked posting names its directory's root; a direct one nothing.
    fn nested_count(&self) -> usize {
        usize::from(matches!(self, Self::Chunked { .. }))
    }

    fn locate(&mut self, locators: &[Locator]) -> Result<(), CodecError> {
        match (self, locators) {
            (Self::Direct(_), []) => Ok(()),
            (Self::Chunked { directory, .. }, [locator]) => {
                *directory = directory
                    .clone()
                    .with_locator(*locator)
                    .map_err(|error| CodecError::new(error.to_string()))?;
                Ok(())
            }
            _ => Err(CodecError::new(
                "a posting given the wrong number of locators",
            )),
        }
    }

    /// The directory lives in the namespace's space, like the term map.
    fn stage_nested(&self, sink: &mut dyn ObjectSink, locators: &mut Vec<Locator>) {
        if let Self::Chunked { directory, .. } = self {
            locators.extend(directory.stage(sink));
        }
    }

    fn heap_bytes(&self) -> usize {
        match self {
            Self::Direct(ids) => 2 * std::mem::size_of::<usize>() + 8 * ids.len(),
            Self::Chunked { .. } => 0,
        }
    }
}

/// A lazy, ascending iterator over a posting's ids, from
/// [`Posting::range_from`]. It owns what it walks and borrows only the
/// loader; each item is a `Result`, and after an error it ends.
pub(crate) struct PostingRange<'l, L: ?Sized> {
    state: RangeState<'l, L>,
    done: bool,
}

enum RangeState<'l, L: ?Sized> {
    Direct {
        ids: Arc<[RecordId]>,
        next: usize,
    },
    Chunked {
        /// The directory's range (boxed: a trie range is far larger than a
        /// direct posting's state).
        chunks: Box<Range<'l, u64, Container, L>>,
        /// The container being read: its chunk, the container and the
        /// position to read from.
        current: Option<(u64, Container, u32)>,
        /// The chunk and low part the range starts at, until the first
        /// container is read.
        start: Option<(u64, u16)>,
    },
}

impl<L: ?Sized> PostingRange<'_, L> {
    /// A range over `ids`, strictly ascending, read from memory like a
    /// direct posting's: the merged direct postings of a run.
    pub(crate) fn sorted(ids: Arc<[RecordId]>) -> Self {
        Self {
            state: RangeState::Direct { ids, next: 0 },
            done: false,
        }
    }
}

impl<L: NodeLoader<Container> + ?Sized> PostingRange<'_, L> {
    /// The directory's node visits and loads so far (none for a direct
    /// posting, whose ids are in its term entry).
    pub(crate) fn probe(&self) -> Probe {
        match &self.state {
            RangeState::Direct { .. } => Probe::new(),
            RangeState::Chunked { chunks, .. } => chunks.probe(),
        }
    }

    fn step(&mut self) -> Result<Option<RecordId>, L::Error> {
        match &mut self.state {
            RangeState::Direct { ids, next } => {
                let id = ids.get(*next).copied();
                *next += 1;
                Ok(id)
            }
            RangeState::Chunked {
                chunks,
                current,
                start,
            } => loop {
                if let Some((chunk, container, position)) = current {
                    if let Some(low) = container.next_from(*position) {
                        *position = u32::from(low) + 1;
                        let id = id_at(*chunk, low)
                            .ok_or(inconsistent("a container names no record id"))?;
                        return Ok(Some(id));
                    }
                    *current = None;
                }
                let Some(entry) = chunks.next() else {
                    return Ok(None);
                };
                let (chunk, container) = entry?;
                let from = match start.take() {
                    Some((first, low)) if first == chunk => u32::from(low),
                    _ => 0,
                };
                *current = Some((chunk, container, from));
            },
        }
    }
}

impl<L: NodeLoader<Container> + ?Sized> Iterator for PostingRange<'_, L> {
    type Item = Result<RecordId, L::Error>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        match self.step() {
            Ok(Some(id)) => Some(Ok(id)),
            Ok(None) => {
                self.done = true;
                None
            }
            Err(error) => {
                self.done = true;
                Some(Err(error))
            }
        }
    }
}

/// Reads every container of a posting's directory through `loader` (none
/// for a direct posting), calling `each` once per container, checks that
/// every chunk number names record ids, and returns the number of ids the
/// containers hold (the posting's own count for a direct posting). Walkers
/// that copy or verify a whole state compare it with the term entry's `len`
/// in place of a directory's entry count, which a chunked posting does not
/// record.
pub(crate) fn walk_directory<L, E>(
    posting: &Posting,
    loader: &L,
    mut each: impl FnMut(u64, &Container) -> Result<(), E>,
) -> Result<u64, E>
where
    L: NodeLoader<Container> + ?Sized,
    E: From<L::Error> + From<TrieError>,
{
    let Posting::Chunked { directory, .. } = posting else {
        return Ok(posting.len());
    };
    let mut ids = 0u64;
    for entry in directory.iter(loader) {
        let (chunk, container) = entry?;
        let first = container.next_from(0).unwrap_or(0);
        if id_at(chunk, first).is_none() {
            return Err(inconsistent("a container names no record id").into());
        }
        ids = ids
            .checked_add(container.len() as u64)
            .ok_or(inconsistent("a posting's ids overflow"))?;
        each(chunk, &container)?;
    }
    Ok(ids)
}

/// Builds a posting's term-entry value from ascending ids, emitting its
/// directory's objects (nodes and value objects) through the sink as they
/// complete, with memory bounded by one chunk (a [`SortedTrieBuilder`] for
/// the directory, the low parts of the current chunk, and the first ids).
/// Produces exactly the bytes [`Posting::encode`] gives for the same ids.
#[derive(Debug, Default)]
pub(crate) struct PostingBuilder {
    len: u64,
    /// The first ids, until the eighth decides the form.
    first: Vec<RecordId>,
    directory: Option<SortedTrieBuilder<u64>>,
    /// The chunk being collected and its low parts.
    chunk: Option<(u64, Vec<u16>)>,
}

/// A finished posting: its term-entry value and, for a chunked one, its
/// directory root's locator.
pub(crate) type FinishedPosting = (Vec<u8>, Option<Locator>);

impl PostingBuilder {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Adds the next id; ids must increase strictly.
    pub(crate) fn push<S: TryObjectSink + ?Sized>(
        &mut self,
        id: RecordId,
        sink: &mut S,
    ) -> Result<(), SortedTrieError<S::Error>> {
        let last = self
            .chunk
            .as_ref()
            .and_then(|(chunk, lows)| id_at(*chunk, *lows.last()?))
            .or_else(|| self.first.last().copied());
        if last.is_some_and(|last| last >= id) {
            return Err(SortedTrieError::OutOfOrder);
        }
        self.len += 1;
        if self.directory.is_none() {
            self.first.push(id);
            if self.len <= POSTING_DIRECT_MAX {
                return Ok(());
            }
            self.directory = Some(SortedTrieBuilder::new());
            for id in std::mem::take(&mut self.first) {
                self.collect(id, sink)?;
            }
            return Ok(());
        }
        self.collect(id, sink)
    }

    fn collect<S: TryObjectSink + ?Sized>(
        &mut self,
        id: RecordId,
        sink: &mut S,
    ) -> Result<(), SortedTrieError<S::Error>> {
        let chunk = chunk_of(id);
        if self.chunk.as_ref().is_some_and(|(held, _)| *held != chunk) {
            self.seal(sink)?;
        }
        self.chunk
            .get_or_insert_with(|| (chunk, Vec::new()))
            .1
            .push(low_of(id));
        Ok(())
    }

    fn seal<S: TryObjectSink + ?Sized>(
        &mut self,
        sink: &mut S,
    ) -> Result<(), SortedTrieError<S::Error>> {
        if let Some((chunk, lows)) = self.chunk.take() {
            let container = Container::from_lows(&lows);
            self.directory
                .as_mut()
                .expect("chunks are collected for a directory")
                .push(&TrieKey::encode(&chunk), container.bytes(), &[], sink)?;
        }
        Ok(())
    }

    /// The term-entry value of the ids pushed (`None` for none) and the
    /// locator of its directory's root (`None` for a direct posting), after
    /// emitting the directory's last objects.
    pub(crate) fn finish<S: TryObjectSink + ?Sized>(
        mut self,
        sink: &mut S,
    ) -> Result<Option<FinishedPosting>, SortedTrieError<S::Error>> {
        if self.len == 0 {
            return Ok(None);
        }
        let mut out = self.len.to_be_bytes().to_vec();
        if self.directory.is_none() {
            for id in &self.first {
                out.extend_from_slice(&id.ordinal().to_be_bytes());
            }
            return Ok(Some((out, None)));
        }
        self.seal(sink)?;
        let directory = self.directory.take().expect("a directory");
        let (root, locator, _) = directory.finish(sink)?;
        out.extend_from_slice(root.as_slice());
        Ok(Some((out, locator)))
    }
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod vectors;
