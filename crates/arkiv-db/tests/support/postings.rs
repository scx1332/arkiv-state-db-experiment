//! Postings built by hand from their id sets, without engine code: the
//! term-entry value, the directory of containers, and a strict container
//! decoder, all from the layout-3 rules written out here.
//!
//! A posting of at most seven ids is `len ‖ ids` (eight bytes each,
//! big-endian); a larger one is `len ‖ directory root`. The directory maps
//! each chunk number (`id >> 14`, eight bytes big-endian) to a container of
//! the low 14 bits of its ids: `u16` big-endian ascending below 1,024 ids,
//! else a 2,048-byte bitmap where low part `i` is bit `0x80 >> (i & 7)` of
//! byte `i >> 3`.

use std::collections::BTreeMap;

use crate::trie_support::reference;

/// Bits of an id below its chunk number.
pub const CHUNK_BITS: u32 = 14;
/// The most ids a posting holds in its term entry.
pub const DIRECT_MAX: usize = 7;

/// The container of one chunk's low parts (ascending).
pub fn container(lows: &[u16]) -> Vec<u8> {
    if lows.len() < 1_024 {
        return lows.iter().flat_map(|low| low.to_be_bytes()).collect();
    }
    let mut bitmap = vec![0u8; 2_048];
    for low in lows {
        bitmap[usize::from(low >> 3)] |= 0x80 >> (low & 7);
    }
    bitmap
}

/// The directory of `ids` (ascending ordinals): chunk → container.
pub fn directory(ids: &[u64]) -> BTreeMap<Vec<u8>, Vec<u8>> {
    let mut chunks: BTreeMap<u64, Vec<u16>> = BTreeMap::new();
    for id in ids {
        chunks
            .entry(id >> CHUNK_BITS)
            .or_default()
            .push((id & ((1 << CHUNK_BITS) - 1)) as u16);
    }
    chunks
        .into_iter()
        .map(|(chunk, lows)| (chunk.to_be_bytes().to_vec(), container(&lows)))
        .collect()
}

/// The term-entry value of `ids` (ascending ordinals, at least one).
pub fn term_value(ids: &[u64]) -> Vec<u8> {
    let mut value = (ids.len() as u64).to_be_bytes().to_vec();
    if ids.len() <= DIRECT_MAX {
        for id in ids {
            value.extend(id.to_be_bytes());
        }
    } else {
        value.extend(reference::root(&directory(ids)).as_slice());
    }
    value
}

/// The ids of one container of chunk `chunk`, or `None` for bytes that are
/// no canonical container.
pub fn container_ids(chunk: u64, bytes: &[u8]) -> Option<Vec<u64>> {
    let lows: Vec<u64> = if bytes.len() == 2_048 {
        (0..16_384u64)
            .filter(|low| bytes[(low >> 3) as usize] & (0x80 >> (low & 7)) != 0)
            .collect()
    } else if !bytes.is_empty() && bytes.len().is_multiple_of(2) && bytes.len() < 2_048 {
        bytes
            .chunks(2)
            .map(|pair| u64::from(u16::from_be_bytes([pair[0], pair[1]])))
            .collect()
    } else {
        return None;
    };
    let list = bytes.len() < 2_048;
    if (list && lows.len() >= 1_024) || (!list && lows.len() < 1_024) {
        return None;
    }
    if lows.windows(2).any(|pair| pair[0] >= pair[1]) || lows.iter().any(|low| *low >= 16_384) {
        return None;
    }
    lows.into_iter()
        .map(|low| {
            chunk
                .checked_mul(1 << CHUNK_BITS)
                .map(|base| base | low)
                .filter(|id| *id != 0)
        })
        .collect()
}
