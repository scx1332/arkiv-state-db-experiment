//! The evidence of one posting in a proof.
//!
//! The term path proves the term entry, which holds the posting's `len`.
//! A direct posting (`len ≤ 7`) is its own evidence: its ids are in the
//! proven entry, and the witness that follows is empty. A chunked posting is
//! proven by a complete interval witness of its directory over every chunk
//! number, which the verifier walks with [`arkiv_db_trie::walk_interval`];
//! every container is decoded strictly and their ids, in chunk order, must
//! add up to `len`.
//!
//! Caps, from the layout:
//!
//! - A directory node is at most [`DIRECTORY_NODE_BYTES`]: a bucket holds at
//!   most `W` bytes of entries with eight-byte keys
//!   (`max_node_len(8)` = 8,280 bytes), and a container's value object is at
//!   most a bitmap of 2,048 bytes and its three-byte header.
//! - A directory of `c` chunks has at most `c` buckets, `c − 1` branches
//!   (each has two children or more) and as many extensions, and at most `c`
//!   value objects; every chunk holds an id, so `c ≤ len`. A complete
//!   witness therefore supplies, and the producer visits, at most
//!   [`directory_items`]`(len)` = `4 · len` items and nodes.

use std::ops::Bound;

use arkiv_db_trie::{IntervalLimits, KeyRange, TrieKey, VerifiedInterval, max_node_len};

use super::{ProofError, Serving, VerifyMeter, write_path};
use crate::{
    B256, Decoder, OperationClass as Op, RecordId,
    layout::Posting,
    nodes::Loader,
    posting::{BITMAP_BYTES, Container, id_at},
};

/// The largest directory node or container object a witness may supply.
pub(super) const DIRECTORY_NODE_BYTES: usize = {
    let node = max_node_len(8);
    let container = BITMAP_BYTES + 3;
    if node > container { node } else { container }
};

/// Most items (and node visits) a complete witness of the directory of a
/// posting of `len` ids needs: `4 · len` (see the module documentation).
pub(super) fn directory_items(len: u64) -> usize {
    usize::try_from(len).map_or(usize::MAX, |len| len.saturating_mul(4))
}

/// Every chunk number.
fn every_chunk() -> KeyRange {
    KeyRange::new(Bound::Unbounded, Bound::Unbounded)
}

/// One container of a verified directory, for inspection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InspectedContainer {
    pub chunk: u64,
    pub bitmap: bool,
    pub count: usize,
}

/// A verified posting: its count and, for a chunked posting, the directory
/// root, the walk's trace and its containers. The ids are the posting's,
/// ascending; `selected_ids` are the ones a page proves rows for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InspectedPostingSet {
    pub len: u64,
    /// `None` for a direct posting, whose ids are in its term entry.
    pub directory_root: Option<B256>,
    pub directory: Option<VerifiedInterval>,
    /// The witness items supplied for the directory (nodes and container
    /// objects).
    pub supplied_nodes: usize,
    pub containers: Vec<InspectedContainer>,
    pub ids: Vec<RecordId>,
    pub selected_ids: Vec<RecordId>,
}

impl Serving<'_> {
    /// Writes a posting's evidence: an empty witness for a direct posting,
    /// else the complete interval witness of its directory, charged like a
    /// path (`ProofNode` per visit, `ProofByte` per byte).
    pub(super) fn directory_witness(
        &mut self,
        posting: Option<&Posting>,
        loader: &Loader<'_>,
    ) -> Result<Vec<Vec<u8>>, ProofError> {
        self.append(4)?;
        let Some(Posting::Chunked { len, directory }) = posting else {
            return Ok(Vec::new());
        };
        let structural = directory_items(*len);
        let mut witness = Vec::new();
        let mut iter = directory.interval_proof(&every_chunk(), loader);
        loop {
            self.append_capacity(DIRECTORY_NODE_BYTES + 4)?;
            self.meter.check_capacity(&[
                (Op::ProofNode, structural as u64),
                (Op::ProofByte, (DIRECTORY_NODE_BYTES + 4) as u64),
            ])?;
            if self.nodes >= self.caps.max_nodes {
                return Err(ProofError::ProofLimitExceeded);
            }
            let before = iter.probe().nodes;
            let next = iter.next();
            self.meter
                .charge(Op::ProofNode, iter.probe().nodes - before)?;
            if iter.probe().nodes > structural as u64 {
                return Err(ProofError::InvalidProof);
            }
            let Some(node) = next else {
                break;
            };
            let node = node.map_err(|_| ProofError::StorageUnavailable)?;
            if node.len() > DIRECTORY_NODE_BYTES {
                return Err(ProofError::ProofLimitExceeded);
            }
            self.append(node.len() + 4)?;
            self.nodes += 1;
            witness.push(node);
        }
        Ok(witness)
    }

    /// A posting's ids, in order, charging `PostingEntry` 1 each.
    pub(super) fn posting_ids(
        &mut self,
        posting: Option<&Posting>,
        loader: &Loader<'_>,
    ) -> Result<Vec<RecordId>, ProofError> {
        let Some(posting) = posting else {
            return Ok(Vec::new());
        };
        let mut ids = Vec::new();
        for id in posting.iter(loader) {
            self.meter.charge(Op::PostingEntry, 1)?;
            ids.push(id.map_err(|_| ProofError::StorageUnavailable)?);
        }
        if ids.len() as u64 != posting.len() {
            return Err(ProofError::InvalidProof);
        }
        Ok(ids)
    }
}

pub(super) fn write_witness(e: &mut crate::Encoder, witness: &[Vec<u8>]) {
    write_path(e, witness);
}

/// Reads and verifies the evidence of the proven term entry `posting`
/// (`None`: the term is absent, so the evidence is empty). Returns the
/// posting's ids, ascending, and, when `inspect`, what was verified.
pub(super) fn proven_posting(
    d: &mut Decoder<'_>,
    posting: Option<&Posting>,
    meter: &mut VerifyMeter,
    inspect: bool,
) -> Result<(Vec<RecordId>, Option<InspectedPostingSet>), ProofError> {
    let Some(Posting::Chunked { len, directory }) = posting else {
        // A direct posting is proven by its term entry.
        if d.length()? != 0 {
            return Err(ProofError::InvalidProof);
        }
        let ids = match posting {
            Some(Posting::Direct(ids)) => ids.to_vec(),
            _ => Vec::new(),
        };
        let set = inspect.then(|| InspectedPostingSet {
            len: ids.len() as u64,
            directory_root: None,
            directory: None,
            supplied_nodes: 0,
            containers: Vec::new(),
            ids: ids.clone(),
            selected_ids: Vec::new(),
        });
        return Ok((ids, set));
    };
    let len = *len;
    let witness = super::read_path(d, directory_items(len), DIRECTORY_NODE_BYTES, meter)?;
    let wire_bytes = witness
        .iter()
        .try_fold(0usize, |n, node| n.checked_add(node.len()))
        .ok_or(ProofError::ProofLimitExceeded)?;
    super::range::interval_reservation(wire_bytes, 8, meter)?;
    let root = directory.root_hash();
    let limits = IntervalLimits {
        // Every chunk holds an id.
        max_entries: usize::try_from(len).map_err(|_| ProofError::ProofLimitExceeded)?,
        max_key_len: u64::MAX_LEN,
    };
    let (entries, trace) = if inspect {
        // Reserve the trace like the term interval's (see `range::terms`).
        let visits = (wire_bytes / 3 + witness.len()).min(arkiv_db_trie::MAX_INTERVAL_TRACE_NODES);
        let reserve = wire_bytes
            .checked_mul(16)
            .and_then(|n| n.checked_add(visits.checked_mul(2 * 8 + 2048)?))
            .ok_or(ProofError::ProofLimitExceeded)?;
        meter.allocate(reserve)?;
        meter.work(reserve)?;
        let (entries, trace) =
            arkiv_db_trie::inspect_interval(root, &every_chunk(), &witness, limits)
                .map_err(|_| ProofError::InvalidProof)?;
        (entries, Some(trace))
    } else {
        let entries = arkiv_db_trie::walk_interval(root, &every_chunk(), &witness, limits)
            .map_err(|_| ProofError::InvalidProof)?;
        (entries, None)
    };
    meter.allocate(usize::try_from(len).map_err(|_| ProofError::ProofLimitExceeded)? * 8)?;
    let mut ids = Vec::new();
    let mut containers = Vec::new();
    for (key, bytes) in &entries {
        let chunk = <u64 as TrieKey>::decode(key).map_err(|_| ProofError::InvalidProof)?;
        let container = Container::decode_strict(bytes).map_err(|_| ProofError::InvalidProof)?;
        if (ids.len() as u64).saturating_add(container.len() as u64) > len {
            return Err(ProofError::InvalidProof);
        }
        for low in container.lows() {
            ids.push(id_at(chunk, low).ok_or(ProofError::InvalidProof)?);
        }
        if inspect {
            containers.push(InspectedContainer {
                chunk,
                bitmap: container.is_bitmap(),
                count: container.len(),
            });
        }
    }
    if ids.len() as u64 != len {
        return Err(ProofError::InvalidProof);
    }
    let set = inspect.then(|| InspectedPostingSet {
        len,
        directory_root: Some(root),
        directory: trace,
        supplied_nodes: witness.len(),
        containers,
        ids: ids.clone(),
        selected_ids: Vec::new(),
    });
    Ok((ids, set))
}
