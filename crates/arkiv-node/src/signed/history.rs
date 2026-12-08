//! Retained block bodies in an append-only log (`history/`,
//! docs/proposals/2026-12-08-append-only-history.md). Presence is never
//! inclusion: the node's own records name the bodies it published.
//!
//! A body is stored with its height ([`History::persist_block`]); the
//! block's certificate is the start of its body. A block can be served by
//! height after the node's own per-height records expired, and bodies can
//! be pruned by height ([`History::prune_below`]). The first authenticated
//! certificate seen at a height is kept too ([`History::remember_header`]),
//! also ahead of the executed head; a block's certificate is the first one
//! of its height, so an observation is written only if its block is not.

use super::{
    ErrorCode, Result,
    appendlog::{AppendLog, Limits, LogStats, Media, RowKind, RowUpdate},
    protocol::SignedHeader,
};
use alloy_primitives::keccak256;
use arkiv_db::{B256, Decode, DecodeError, Decoder, Encode, Encoder, decode_exact, encode};
use std::{collections::BTreeMap, sync::Arc};

pub const BODY_CAP: usize = 1024 * 1024;
pub const PROFILE: [u8; 16] = *b"signed-history\0\0";
const FRAME: &[u8] = b"ARKSIGNEDBODY1";
const FRAME_OVERHEAD: usize = FRAME.len() + 32 + 4;
pub const CERTIFICATE_LEN: usize = 4 + 32 + 156 + 65;
pub const CONFLICT_CAP: usize = 1024;
/// Record kinds.
pub const BODY: u8 = 1;
pub const CONFLICT: u8 = 2;
pub const OBSERVATION: u8 = 3;
pub const PRUNE: u8 = 4;
/// A body record: height ‖ body reference ‖ body, and the body of a block
/// is its format version ‖ certificate ‖ the rest.
const BODY_PREFIX: usize = 8 + 36;
const CERTIFICATE_AT: usize = BODY_PREFIX + 4;
/// What a body record holds up to the end of its certificate.
const BODY_HEAD: usize = CERTIFICATE_AT + CERTIFICATE_LEN;
const OBSERVATION_LEN: usize = 8 + CERTIFICATE_LEN;

/// What the height index holds for one block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexedBlock {
    pub body: BodyRef,
    pub certificate: SignedHeader,
}

/// How far [`History::prune_below`] has deleted: the bodies of heights
/// `1..height`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HistoryPruned {
    pub height: u64,
}

/// Hash of the complete framed body and length of the unframed body.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BodyRef {
    pub id: B256,
    pub len: u32,
}

impl Encode for BodyRef {
    fn encode_to(&self, e: &mut Encoder) {
        e.put(&self.id);
        e.u32(self.len);
    }
}

impl Decode for BodyRef {
    const MIN_ENCODED_LEN: usize = 36;
    fn decode_from(d: &mut Decoder<'_>) -> std::result::Result<Self, DecodeError> {
        let value = Self {
            id: d.get()?,
            len: d.u32()?,
        };
        if value.len as usize > BODY_CAP {
            return Err(DecodeError::OutOfRange {
                kind: "signed body length",
            });
        }
        Ok(value)
    }
}

/// The rows of a history record: a body names its height's block, an
/// observation its height's first certificate.
pub(crate) fn rows(kind: u8, payload: &[u8]) -> Option<Vec<RowUpdate>> {
    let height = || Some(u64::from_be_bytes(payload.get(..8)?.try_into().ok()?));
    let row = |kind| {
        Some(vec![RowUpdate {
            height: height()?,
            start: 0,
            len: payload.len() as u32,
            kind,
        }])
    };
    match kind {
        BODY if (BODY_HEAD..=BODY_PREFIX + BODY_CAP).contains(&payload.len()) => {
            row(RowKind::Block)
        }
        OBSERVATION if payload.len() == OBSERVATION_LEN => row(RowKind::Observation),
        CONFLICT if (1..=CONFLICT_CAP).contains(&payload.len()) => Some(vec![]),
        PRUNE if payload.len() == 8 => Some(vec![]),
        _ => None,
    }
}

/// The parts of a body record, undecoded.
pub(crate) struct BodyParts<'a> {
    pub height: u64,
    pub reference: &'a [u8],
    /// Inside the body.
    pub certificate: &'a [u8],
    pub body: &'a [u8],
}

/// A body record's parts; also of a record's first [`BODY_HEAD`] bytes,
/// with the body cut there.
pub(crate) fn split_body(payload: &[u8]) -> Option<BodyParts<'_>> {
    if payload.len() < BODY_HEAD {
        return None;
    }
    Some(BodyParts {
        height: u64::from_be_bytes(payload[..8].try_into().ok()?),
        reference: &payload[8..BODY_PREFIX],
        certificate: &payload[CERTIFICATE_AT..BODY_HEAD],
        body: &payload[BODY_PREFIX..],
    })
}

/// A body that could not be acknowledged, kept for an exact retry.
struct Pending {
    certificate: SignedHeader,
    bytes: Vec<u8>,
    reference: BodyRef,
    /// Its record was found after the failure: written, not acknowledged.
    observed: bool,
}

pub struct History {
    log: AppendLog,
    genesis_hash: B256,
    pending: Option<Pending>,
    frozen: bool,
    observation_failed: bool,
    /// Bodies of heights `1..pruned` are no longer served.
    pruned: u64,
    /// First certificates seen at heights without a block, not written
    /// yet: the block of the height usually follows in the same poll and
    /// makes them redundant. Written before the next record, or by
    /// [`Self::sync`].
    deferred: BTreeMap<u64, SignedHeader>,
}

impl History {
    /// An empty history of the chain `genesis_hash` in `media`.
    pub fn create(media: Arc<dyn Media>, genesis_hash: B256) -> Result<Self> {
        Self::create_with(media, genesis_hash, Limits::default())
    }

    /// [`Self::create`] with other sizes than a node's: for tests and
    /// measurements.
    pub fn create_with(media: Arc<dyn Media>, genesis_hash: B256, limits: Limits) -> Result<Self> {
        let log = AppendLog::create(media, PROFILE, genesis_hash, rows, limits)?;
        Ok(Self::with(log, genesis_hash, 0))
    }

    fn with(log: AppendLog, genesis_hash: B256, pruned: u64) -> Self {
        Self {
            log,
            genesis_hash,
            pending: None,
            frozen: false,
            observation_failed: false,
            pruned,
            deferred: BTreeMap::new(),
        }
    }

    /// Opens the history of `genesis_hash` in `media`. Reads what the log
    /// reads at open (the records after its checkpoint) and the newest body,
    /// whose frame is checked; older bodies are checked when read.
    pub fn open(media: Arc<dyn Media>, genesis_hash: B256) -> Result<Self> {
        Self::open_with(media, genesis_hash, Limits::default())
    }

    /// [`Self::open`] with other sizes than a node's.
    pub fn open_with(media: Arc<dyn Media>, genesis_hash: B256, limits: Limits) -> Result<Self> {
        if !AppendLog::exists(media.as_ref())? {
            return Err(ErrorCode::IdentityMismatch.caused_by("no history store"));
        }
        let log = AppendLog::open(media, PROFILE, genesis_hash, rows, limits)?;
        if log.latest(CONFLICT).is_some() {
            return Err(ErrorCode::ChainConflict.into());
        }
        let pruned = match log.latest(PRUNE) {
            Some(located) => {
                let bytes = log.read_record(&located)?;
                u64::from_be_bytes(bytes.try_into().map_err(|_| ErrorCode::StorageCorrupt)?)
            }
            None => 0,
        };
        let history = Self::with(log, genesis_hash, pruned);
        if let Some(located) = history.log.latest(BODY) {
            let payload = history.log.read_record(&located)?;
            history.parse_body(&payload, None)?;
        }
        Ok(history)
    }

    /// The reference [`Self::persist_block`] would return for `bytes`,
    /// without writing.
    pub fn reference(&self, bytes: &[u8]) -> Result<BodyRef> {
        self.ready()?;
        self.frame(bytes)
    }

    /// Persists the body of the block `certificate` names, with its height
    /// and certificate, durably: synced before this returns. Idempotent for
    /// the same body at the same height; a later candidate at a height
    /// replaces the earlier one (which never published).
    pub fn persist_block(&mut self, certificate: &SignedHeader, bytes: &[u8]) -> Result<BodyRef> {
        self.ready()?;
        let reference = self.frame(bytes)?;
        self.persist_inner(certificate, bytes, reference)
    }

    fn persist_inner(
        &mut self,
        certificate: &SignedHeader,
        bytes: &[u8],
        reference: BodyRef,
    ) -> Result<BodyRef> {
        if certificate.genesis_hash != self.genesis_hash {
            return Err(ErrorCode::IdentityMismatch.into());
        }
        // The certificate is stored once, inside the body.
        if bytes.get(4..4 + CERTIFICATE_LEN) != Some(encode(certificate).as_slice()) {
            return Err(
                ErrorCode::InvalidRequest.caused_by("the body is not the certificate's block")
            );
        }
        let height = certificate.header.height;
        if let Some(existing) = self.block_row(height)?
            && existing.body == reference
            && existing.certificate == *certificate
        {
            return Ok(reference);
        }
        self.pending = Some(Pending {
            certificate: certificate.clone(),
            bytes: bytes.to_vec(),
            reference,
            observed: false,
        });
        self.append_pending()
    }

    fn append_pending(&mut self) -> Result<BodyRef> {
        let pending = self.pending.as_ref().ok_or(ErrorCode::NoPendingHistory)?;
        let height = pending.certificate.header.height;
        let mut payload = Vec::with_capacity(BODY_PREFIX + pending.bytes.len());
        payload.extend_from_slice(&height.to_be_bytes());
        payload.extend_from_slice(&encode(&pending.reference));
        payload.extend_from_slice(&pending.bytes);
        // The block's certificate is the first one of its height.
        let hash = pending.certificate.header.hash();
        if self
            .deferred
            .get(&height)
            .is_some_and(|seen| seen.header.hash() == hash)
        {
            self.deferred.remove(&height);
        }
        self.write_deferred()?;
        self.log.append(BODY, &payload, true)?;
        let pending = self.pending.take().expect("pending checked");
        let stats = self.log.stats();
        stats
            .bodies
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        stats.body_bytes.fetch_add(
            pending.bytes.len() as u64,
            std::sync::atomic::Ordering::Relaxed,
        );
        Ok(pending.reference)
    }

    /// Settles the store after the failure of the pending body and writes
    /// it again, without accepting replacement bytes. A body record found
    /// after a failed write or sync is not acknowledged: it stays
    /// `CommitUncertain` until a restart, where it is an orphan unless the
    /// state names it.
    pub fn retry_pending(&mut self) -> Result<BodyRef> {
        if self.frozen {
            return Err(ErrorCode::ChainConflict.into());
        }
        if self.observation_failed {
            return Err(ErrorCode::CommitUncertain.into());
        }
        let pending = self.pending.as_ref().ok_or(ErrorCode::NoPendingHistory)?;
        if pending.observed {
            return Err(ErrorCode::CommitUncertain.into());
        }
        if self.log.fenced()
            && let Some(found) = self.log.recover()?
        {
            let payload = self.log.read_record(&found)?;
            let pending = self.pending.as_mut().expect("pending checked");
            match split_body(&payload) {
                Some(parts)
                    if found.kind == BODY
                        && parts.reference == encode(&pending.reference)
                        && parts.certificate == encode(&pending.certificate)
                        && parts.body == pending.bytes =>
                {
                    pending.observed = true;
                    return Err(ErrorCode::CommitUncertain.into());
                }
                _ => {
                    self.frozen = true;
                    return Err(ErrorCode::StorageCorrupt.into());
                }
            }
        }
        self.append_pending()
    }

    /// [`Self::retry_pending`] for the caller's retained candidate, also
    /// when the failure came before this store took it as pending.
    pub fn retry_exact_block(
        &mut self,
        certificate: &SignedHeader,
        bytes: &[u8],
    ) -> Result<BodyRef> {
        if self.frozen {
            return Err(ErrorCode::ChainConflict.into());
        }
        if self.observation_failed {
            return Err(ErrorCode::CommitUncertain.into());
        }
        let reference = self.frame(bytes)?;
        if let Some(pending) = &self.pending {
            if pending.reference != reference
                || pending.bytes != bytes
                || pending.certificate != *certificate
            {
                return Err(ErrorCode::PendingHistoryMismatch.into());
            }
            return self.retry_pending();
        }
        if self.log.fenced() {
            self.log.recover()?;
        }
        self.persist_inner(certificate, bytes, reference)
    }

    /// Retains the first authenticated certificate seen at a chain height,
    /// including samples ahead of executed state. The caller authenticates
    /// it before this call and authenticates any returned conflicting
    /// certificate before recording equivocation. Matching native headers
    /// are idempotent. Kept in memory until the block of its height is
    /// written (which makes it redundant), until the next record is
    /// written, or until [`Self::sync`]: a process that dies before loses
    /// it, as one that stopped before seeing it.
    pub fn remember_header(&mut self, certificate: &SignedHeader) -> Result<Option<SignedHeader>> {
        self.ready()?;
        if certificate.genesis_hash != self.genesis_hash {
            return Err(ErrorCode::IdentityMismatch.into());
        }
        let height = certificate.header.height;
        if let Some(prior) = self.observation(height)? {
            return Ok((prior.header.hash() != certificate.header.hash()).then_some(prior));
        }
        self.deferred.insert(height, certificate.clone());
        Ok(None)
    }

    /// Writes the deferred observations, without a sync.
    fn write_deferred(&mut self) -> Result<()> {
        while let Some((height, certificate)) = self.deferred.pop_first() {
            let mut payload = height.to_be_bytes().to_vec();
            payload.extend_from_slice(&encode(&certificate));
            if let Err(error) = self.log.append(OBSERVATION, &payload, false) {
                self.deferred.insert(height, certificate);
                if error.code == ErrorCode::CommitUncertain {
                    self.observation_failed = true;
                }
                return Err(error);
            }
        }
        Ok(())
    }

    /// Writes the observations [`Self::remember_header`] kept and makes
    /// them durable.
    pub fn sync(&mut self) -> Result<()> {
        if self.frozen || (self.deferred.is_empty() && !self.log.unsynced()) {
            return Ok(());
        }
        self.write_deferred()?;
        self.log
            .sync()
            .inspect_err(|_| self.observation_failed = true)
    }

    /// The certificate this store holds for `height`: of its block, or the
    /// first one seen there.
    fn observation(&self, height: u64) -> Result<Option<SignedHeader>> {
        if let Some(certificate) = self.deferred.get(&height) {
            return Ok(Some(certificate.clone()));
        }
        let Some(row) = self.log.row(height)? else {
            return Ok(None);
        };
        let bytes = self.log.read_row(&row, BODY_HEAD)?;
        let start = match row.kind {
            RowKind::Block => CERTIFICATE_AT,
            RowKind::Observation => 8,
        };
        let certificate = bytes
            .get(start..start + CERTIFICATE_LEN)
            .filter(|_| bytes[..8] == height.to_be_bytes())
            .ok_or_else(|| ErrorCode::StorageCorrupt.caused_by(format_args!("height {height}")))?;
        self.certificate(height, certificate).map(Some)
    }

    fn certificate(&self, height: u64, bytes: &[u8]) -> Result<SignedHeader> {
        let certificate: SignedHeader = decode_exact(bytes).map_err(|e| {
            ErrorCode::StorageCorrupt.caused_by(format_args!("certificate {height}: {e}"))
        })?;
        if certificate.genesis_hash != self.genesis_hash || certificate.header.height != height {
            return Err(ErrorCode::StorageCorrupt.caused_by(format_args!(
                "certificate {height}: another height or chain"
            )));
        }
        Ok(certificate)
    }

    /// The block row of `height` whatever the prune floor says.
    fn block_row(&self, height: u64) -> Result<Option<IndexedBlock>> {
        let Some(row) = self.log.row(height)? else {
            return Ok(None);
        };
        if row.kind != RowKind::Block {
            return Ok(None);
        }
        let bytes = self.log.read_row(&row, BODY_HEAD)?;
        let corrupt = || ErrorCode::StorageCorrupt.caused_by(format_args!("history {height}"));
        let parts = split_body(&bytes).ok_or_else(corrupt)?;
        if parts.height != height {
            return Err(corrupt());
        }
        Ok(Some(IndexedBlock {
            body: decode_exact(parts.reference).map_err(|_| corrupt())?,
            certificate: self.certificate(height, parts.certificate)?,
        }))
    }

    /// The block of `height`, if its body was persisted with
    /// [`Self::persist_block`] and not pruned.
    pub fn indexed(&self, height: u64) -> Result<Option<IndexedBlock>> {
        if height != 0 && height < self.pruned {
            return Ok(None);
        }
        self.block_row(height)
    }

    /// How far bodies are pruned (see [`Self::prune_below`]).
    pub fn pruned(&self) -> Result<HistoryPruned> {
        Ok(HistoryPruned {
            height: self.pruned,
        })
    }

    /// Stops serving the bodies and the certificates of heights below
    /// `floor` (height zero is kept), at least `budget` heights and a
    /// sixteenth of the backlog per call. The caller passes a floor the
    /// node's own durable records already expired: nothing published still
    /// names these bodies. Space comes back a segment at a time, once every
    /// block in the oldest segment is below the floor. Returns the new
    /// position.
    pub fn prune_below(&mut self, floor: u64, budget: u64) -> Result<HistoryPruned> {
        self.ready()?;
        let start = self.pruned.max(1);
        if floor <= start {
            return Ok(HistoryPruned {
                height: self.pruned,
            });
        }
        let count = arkiv_db::durable::records::deletion_count(floor - start, budget);
        let next = start + count;
        if let Err(error) = self.log.append(PRUNE, &next.to_be_bytes(), false) {
            if error.code == ErrorCode::CommitUncertain {
                // Settle which tail is durable so later bodies can persist.
                match self.log.recover() {
                    Ok(Some(found)) if found.kind == PRUNE => {}
                    Ok(_) => return Err(ErrorCode::StorageUnavailable.into()),
                    Err(error) => {
                        self.observation_failed = true;
                        return Err(error);
                    }
                }
            } else {
                return Err(error);
            }
        }
        self.pruned = next;
        self.drop_segments()?;
        Ok(HistoryPruned { height: next })
    }

    /// Deletes the oldest segments whose blocks are all below the floor,
    /// after appending again what in them must stay: the genesis body and
    /// the observations at or above the floor.
    fn drop_segments(&mut self) -> Result<()> {
        loop {
            let segments = self.log.segments();
            let Some(&(id, info)) = segments.first() else {
                return Ok(());
            };
            if segments.len() < 2 || info.max_block.is_some_and(|h| h != 0 && h >= self.pruned) {
                return Ok(());
            }
            // Record headers and heights only: the bodies are not read.
            let mut keep = Vec::new();
            let floor = self.pruned;
            self.log.for_each_located_in(id, |located| {
                if matches!(located.kind, BODY | OBSERVATION) {
                    let prefix = self.log.read_prefix(located, 8)?;
                    let height = u64::from_be_bytes(
                        prefix
                            .try_into()
                            .map_err(|_| ErrorCode::StorageCorrupt.caused_by("history record"))?,
                    );
                    let names = self.log.row(height)?.is_some_and(|row| {
                        row.segment == id
                            && u64::from(row.offset)
                                == u64::from(located.offset) + super::appendlog::RECORD_HEADER
                    });
                    if names && (height == 0 || (located.kind == OBSERVATION && height >= floor)) {
                        keep.push(*located);
                    }
                }
                Ok(())
            })?;
            self.log.supersede(id);
            for located in keep {
                let payload = self.log.read_record(&located)?;
                self.log.append(located.kind, &payload, false)?;
            }
            self.log.append(PRUNE, &floor.to_be_bytes(), true)?;
            self.log.drop_oldest(floor)?;
        }
    }

    /// The body of the block at `height`, read through the height index;
    /// its frame hash checked against the stored reference.
    pub fn read_height(&self, height: u64) -> Result<Option<(IndexedBlock, Vec<u8>)>> {
        if height != 0 && height < self.pruned {
            return Ok(None);
        }
        let Some(row) = self.log.row(height)? else {
            return Ok(None);
        };
        if row.kind != RowKind::Block {
            return Ok(None);
        }
        let payload = self.log.read_row(&row, usize::MAX)?;
        let (indexed, body) = self.parse_body(&payload, Some(height))?;
        Ok(Some((indexed, body.to_vec())))
    }

    /// The body of block `height` that `reference` names: what the node's
    /// own record of that height says it published.
    pub fn read_body(&self, height: u64, reference: &BodyRef) -> Result<Vec<u8>> {
        self.ready()?;
        if reference.len as usize > BODY_CAP {
            return Err(ErrorCode::StorageCorrupt.into());
        }
        match self.read_height(height)? {
            Some((indexed, bytes)) if indexed.body == *reference => Ok(bytes),
            _ => Err(ErrorCode::HistoryUnavailable.into()),
        }
    }

    /// A body record's block and body, the frame hash checked.
    fn parse_body<'a>(
        &self,
        payload: &'a [u8],
        height: Option<u64>,
    ) -> Result<(IndexedBlock, &'a [u8])> {
        let corrupt = || ErrorCode::StorageCorrupt.caused_by("history body record");
        let parts = split_body(payload).ok_or_else(corrupt)?;
        let (stored, body) = (parts.height, parts.body);
        if height.is_some_and(|h| h != stored) {
            return Err(corrupt());
        }
        let reference: BodyRef = decode_exact(parts.reference).map_err(|_| corrupt())?;
        if self.frame(body)? != reference {
            return Err(ErrorCode::StorageCorrupt.caused_by(format_args!(
                "body {stored}: does not hash to its reference"
            )));
        }
        let certificate = self.certificate(stored, parts.certificate)?;
        Ok((
            IndexedBlock {
                body: reference,
                certificate,
            },
            body,
        ))
    }

    /// The caller must authenticate both conflicting certificates first.
    /// A failure still fences this handle; the durable record fences
    /// every later open.
    pub fn freeze_conflict(&mut self, evidence: &[u8]) -> Result<()> {
        if evidence.is_empty() || evidence.len() > CONFLICT_CAP {
            return Err(ErrorCode::InvalidRequest.into());
        }
        if self.frozen {
            return Err(ErrorCode::ChainConflict.into());
        }
        self.frozen = true;
        // The pending body may already have been written. Never publish
        // another one or resume its publication after authentic
        // equivocation.
        if self.pending.is_some() {
            return Err(ErrorCode::CommitUncertain.into());
        }
        self.write_deferred()?;
        self.log.append(CONFLICT, evidence, true)?;
        Ok(())
    }

    fn ready(&self) -> Result<()> {
        if self.frozen {
            Err(ErrorCode::ChainConflict.into())
        } else if self.pending.is_some() || self.observation_failed {
            Err(ErrorCode::CommitUncertain.into())
        } else {
            Ok(())
        }
    }

    fn frame(&self, bytes: &[u8]) -> Result<BodyRef> {
        if bytes.len() > BODY_CAP {
            return Err(ErrorCode::CapacityReached.into());
        }
        let len = bytes.len() as u32;
        let mut frame = Vec::with_capacity(FRAME_OVERHEAD + bytes.len());
        frame.extend_from_slice(FRAME);
        frame.extend_from_slice(self.genesis_hash.as_slice());
        frame.extend_from_slice(&len.to_be_bytes());
        frame.extend_from_slice(bytes);
        Ok(BodyRef {
            id: keccak256(&frame),
            len,
        })
    }

    /// Ends this handle: the kept observations written, and a checkpoint,
    /// so that the next open reads nothing again. Also done on drop,
    /// quietly.
    pub fn close(mut self) -> Result<()> {
        self.checkpoint()
    }

    /// What [`Self::close`] does, for a process that exits without dropping
    /// this handle.
    pub fn checkpoint(&mut self) -> Result<()> {
        if self.frozen || self.pending.is_some() || self.observation_failed {
            return Ok(());
        }
        self.write_deferred()?;
        self.log.checkpoint()
    }

    /// Drops this handle as a killed process would: kept observations and
    /// the checkpoint are not written.
    pub fn abandon(mut self) {
        self.deferred.clear();
        self.frozen = true;
        self.log.abandon_in_place();
    }

    pub fn stats(&self) -> Arc<LogStats> {
        self.log.stats()
    }

    pub fn genesis_hash(&self) -> B256 {
        self.genesis_hash
    }

    pub(crate) fn log(&self) -> &AppendLog {
        &self.log
    }

    /// Records appended so far (the next record's sequence number less one).
    pub fn records(&self) -> u64 {
        self.log.next_seq() - 1
    }

    /// The segments of the store and the highest block in each.
    pub fn segments(&self) -> Vec<(u32, super::appendlog::SegmentInfo)> {
        self.log.segments()
    }
}

impl Drop for History {
    fn drop(&mut self) {
        let _ = self.checkpoint();
    }
}
