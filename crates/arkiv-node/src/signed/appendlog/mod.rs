//! An append-only store of framed records in segment files, with a height
//! index persisted beside them: the storage of `history/` and `headers/`
//! (docs/proposals/2026-12-08-append-only-history.md).
//!
//! The owner (the history, the light catalog) decides what a record means.
//! This log frames, checksums and orders records, makes them durable when
//! asked, and keeps for each height the place of the bytes its owner's
//! [`RowsFn`] says hold that height. The index files are derived from the
//! records: a row is written only once its record is durable, and the
//! [`checkpoint`](AppendLog::checkpoint) names the last record whose rows
//! are synced, so an open re-derives the rows of the records after it and
//! never scans the whole log.

mod media;

pub use media::{DiskMedia, LOCK_FILE, Media, MemoryMedia};

use super::{Error, ErrorCode, Result};
use arkiv_db::B256;
use arkiv_db_redb::{OperationTiming, OperationTimingSnapshot};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

pub const SEGMENT_HEADER: u64 = 64;
pub const RECORD_HEADER: u64 = 24;
const ROW_BYTES: u64 = 16;
/// Heights per index file.
pub const CHUNK_HEIGHTS: u64 = 1 << 20;
const MAGIC: &[u8; 8] = b"ARKLOG1\0";
const CHECKPOINT_MAGIC: &[u8; 8] = b"ARKLOGCP";
const CHECKPOINT_VERSION: u32 = 1;
pub const CHECKPOINT_FILE: &str = "checkpoint";
const CHECKPOINT_TEMP: &str = "checkpoint.tmp";

/// Sizes and intervals; [`Limits::default`] is what a node uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// A segment is not extended past this many bytes.
    pub segment_bytes: u64,
    /// Zeros written ahead of the tail when it reaches the end of the file.
    pub runway_bytes: u64,
    /// A checkpoint after this many records or bytes of records.
    pub checkpoint_records: u64,
    pub checkpoint_bytes: u64,
    /// At most this many bytes of records are ever unsynced.
    pub unsynced_bytes: u64,
    /// A valid record further than this after the end of the log means
    /// synced data was damaged: at least the unsynced bytes and the largest
    /// record.
    pub torn_bytes: u64,
    pub max_payload: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            segment_bytes: 64 << 20,
            runway_bytes: 1 << 20,
            checkpoint_records: 4096,
            checkpoint_bytes: 16 << 20,
            unsynced_bytes: 64 << 10,
            torn_bytes: 2 << 20,
            max_payload: (1 << 20) + (64 << 10),
        }
    }
}

/// What an index row names: the block of a height, or only the first
/// certificate seen there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowKind {
    Block = 1,
    Observation = 2,
}

/// A row a record gives a height: `len` bytes from `start` in its payload.
/// A block row replaces any row; an observation row is written only where
/// the height has none.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RowUpdate {
    pub height: u64,
    pub start: u32,
    pub len: u32,
    pub kind: RowKind,
}

/// The rows of a record of `kind`, or `None` for a payload its owner does
/// not accept (refused on append, corrupt on open).
pub type RowsFn = fn(kind: u8, payload: &[u8]) -> Option<Vec<RowUpdate>>;

/// An index row: `len` bytes at `offset` in segment `segment`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Row {
    pub segment: u32,
    pub offset: u32,
    pub len: u32,
    pub kind: RowKind,
}

impl Row {
    fn encode(&self) -> [u8; ROW_BYTES as usize] {
        let mut bytes = [0; ROW_BYTES as usize];
        bytes[..4].copy_from_slice(&self.segment.to_be_bytes());
        bytes[4..8].copy_from_slice(&self.offset.to_be_bytes());
        bytes[8..12].copy_from_slice(&self.len.to_be_bytes());
        bytes[12] = self.kind as u8;
        bytes
    }

    fn decode(bytes: &[u8; ROW_BYTES as usize]) -> Result<Option<Self>> {
        if bytes.iter().all(|b| *b == 0) {
            return Ok(None);
        }
        let kind = match bytes[12] {
            1 => RowKind::Block,
            2 => RowKind::Observation,
            _ => return Err(corrupt("index row kind")),
        };
        if bytes[13..] != [0; 3] {
            return Err(corrupt("index row"));
        }
        Ok(Some(Self {
            segment: u32::from_be_bytes(bytes[..4].try_into().expect("4 bytes")),
            offset: u32::from_be_bytes(bytes[4..8].try_into().expect("4 bytes")),
            len: u32::from_be_bytes(bytes[8..12].try_into().expect("4 bytes")),
            kind,
        }))
    }
}

/// Where a record is: its payload is `len` bytes at `offset + RECORD_HEADER`
/// in segment `segment`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Located {
    pub segment: u32,
    pub offset: u32,
    pub len: u32,
    pub seq: u64,
    pub kind: u8,
}

impl Located {
    /// Bytes of the record on disk, header and padding included.
    pub fn record_bytes(&self) -> u64 {
        record_len(self.len as u64)
    }
}

fn record_len(payload: u64) -> u64 {
    RECORD_HEADER + payload.div_ceil(8) * 8
}

/// What one segment holds, as far as pruning needs to know.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SegmentInfo {
    /// The highest height a block row of a record in it names.
    pub max_block: Option<u64>,
    pub records: u64,
}

/// Counters of one log since it was opened, for the metrics exporter.
#[derive(Debug, Default)]
pub struct LogStats {
    pub records: AtomicU64,
    pub record_bytes: AtomicU64,
    pub not_written: AtomicU64,
    pub uncertain: AtomicU64,
    /// Bodies and their bytes, counted by the history.
    pub bodies: AtomicU64,
    pub body_bytes: AtomicU64,
    pub reads: AtomicU64,
    pub read_bytes: AtomicU64,
    pub writes: AtomicU64,
    pub write_bytes: AtomicU64,
    pub syncs: AtomicU64,
    pub checkpoints: AtomicU64,
    pub removed_records: AtomicU64,
    store: [OperationTiming; 4],
    backend: [OperationTiming; 3],
}

const STORE_OPERATIONS: [&str; 4] = ["append", "read", "checkpoint", "open"];
const BACKEND_OPERATIONS: [&str; 3] = ["read", "write", "sync_data"];

impl LogStats {
    pub fn store_timings(&self) -> [OperationTimingSnapshot; 4] {
        std::array::from_fn(|i| self.store[i].snapshot(STORE_OPERATIONS[i]))
    }

    pub fn backend_timings(&self) -> [OperationTimingSnapshot; 3] {
        std::array::from_fn(|i| self.backend[i].snapshot(BACKEND_OPERATIONS[i]))
    }

    fn add(counter: &AtomicU64, value: u64) {
        counter.fetch_add(value, Ordering::Relaxed);
    }
}

/// How an open ended: records read after the checkpoint and what was cut.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OpenReport {
    pub replayed: u64,
    /// Bytes cut from the end of the last segment (a torn tail).
    pub cut_bytes: u64,
}

/// Classification of a record read at a position during a scan.
enum Scanned {
    Record(Located, Vec<u8>),
    /// A zero header: nothing was written here.
    End,
    /// Something was written here that is not a complete record.
    Torn,
}

fn corrupt(what: impl std::fmt::Display) -> Error {
    ErrorCode::StorageCorrupt.caused_by(what)
}

fn unavailable(what: impl std::fmt::Display) -> Error {
    ErrorCode::StorageUnavailable.caused_by(what)
}

fn segment_name(id: u32) -> String {
    format!("{id:08}.seg")
}

fn chunk_name(chunk: u64) -> String {
    format!("{chunk:04}.idx")
}

fn parse_segment_name(name: &str) -> Option<u32> {
    let digits = name.strip_suffix(".seg")?;
    (digits.len() == 8 && digits.bytes().all(|b| b.is_ascii_digit()))
        .then(|| digits.parse().ok())
        .flatten()
}

fn parse_chunk_name(name: &str) -> Option<u64> {
    let digits = name.strip_suffix(".idx")?;
    (digits.len() >= 4 && digits.bytes().all(|b| b.is_ascii_digit()))
        .then(|| digits.parse().ok())
        .flatten()
}

/// The append-only log of one store.
pub struct AppendLog {
    media: Arc<dyn Media>,
    profile: [u8; 16],
    identity: B256,
    rows_of: RowsFn,
    limits: Limits,
    first_segment: u32,
    /// Retained segments; the last one is the one appended to.
    segments: BTreeMap<u32, SegmentInfo>,
    /// Where the next record goes in the last segment.
    tail: u64,
    /// Length of the last segment's file (zeros from the tail on).
    zeroed: u64,
    next_seq: u64,
    /// The tail and sequence at the last sync of the last segment.
    synced_tail: u64,
    synced_seq: u64,
    /// Rows of records written since the last sync.
    overlay: BTreeMap<u64, Row>,
    /// The latest record of each kind.
    latest: BTreeMap<u8, Located>,
    dirty_chunks: BTreeSet<u64>,
    since_checkpoint: (u64, u64),
    /// Something changed since the last checkpoint.
    changed: bool,
    /// A write or sync failed: nothing is appended until [`Self::recover`].
    fenced: bool,
    /// Rows in segments below this one are replaced by observation rows
    /// too: they are being copied out of a segment that is to be deleted.
    superseded: u32,
    stats: Arc<LogStats>,
    report: OpenReport,
}

impl AppendLog {
    /// Whether `media` holds a log (its checkpoint exists).
    pub fn exists(media: &dyn Media) -> Result<bool> {
        Ok(media
            .len(CHECKPOINT_FILE)
            .map_err(|e| unavailable(format_args!("{CHECKPOINT_FILE}: {e}")))?
            .is_some())
    }

    /// Creates an empty log of `profile` and `identity` in `media`, which
    /// holds no log: at most the first segment of a creation that was cut
    /// before its checkpoint, which is discarded.
    pub fn create(
        media: Arc<dyn Media>,
        profile: [u8; 16],
        identity: B256,
        rows_of: RowsFn,
        limits: Limits,
    ) -> Result<Self> {
        if Self::exists(media.as_ref())? {
            return Err(ErrorCode::InvalidRequest.caused_by("the store exists already"));
        }
        let names = media.list().map_err(unavailable)?;
        for name in &names {
            if let Some(id) = parse_segment_name(name) {
                let len = media.len(name).map_err(unavailable)?.unwrap_or(0);
                let mut first = [0; RECORD_HEADER as usize];
                if id != 1
                    || (len >= SEGMENT_HEADER + RECORD_HEADER
                        && media.read_at(name, SEGMENT_HEADER, &mut first).is_ok()
                        && first != [0; RECORD_HEADER as usize])
                {
                    return Err(corrupt(format_args!(
                        "{name}: records without a checkpoint; not a store this build created"
                    )));
                }
            }
        }
        for name in names {
            if parse_segment_name(&name).is_some()
                || parse_chunk_name(&name).is_some()
                || name == CHECKPOINT_TEMP
            {
                media.remove(&name).map_err(unavailable)?;
            }
        }
        let mut log = Self::empty(media, profile, identity, rows_of, limits);
        log.start_segment(1)?;
        log.changed = true;
        log.checkpoint()?;
        Ok(log)
    }

    fn empty(
        media: Arc<dyn Media>,
        profile: [u8; 16],
        identity: B256,
        rows_of: RowsFn,
        limits: Limits,
    ) -> Self {
        Self {
            media,
            profile,
            identity,
            rows_of,
            limits,
            first_segment: 1,
            segments: BTreeMap::new(),
            tail: SEGMENT_HEADER,
            zeroed: SEGMENT_HEADER,
            next_seq: 1,
            synced_tail: SEGMENT_HEADER,
            synced_seq: 1,
            overlay: BTreeMap::new(),
            latest: BTreeMap::new(),
            dirty_chunks: BTreeSet::new(),
            since_checkpoint: (0, 0),
            changed: false,
            fenced: false,
            superseded: 0,
            stats: Arc::default(),
            report: OpenReport::default(),
        }
    }

    /// Opens the log in `media`: reads the checkpoint, then the records
    /// after it (re-deriving their rows), cuts a torn tail, syncs, and
    /// writes a new checkpoint if anything was read.
    pub fn open(
        media: Arc<dyn Media>,
        profile: [u8; 16],
        identity: B256,
        rows_of: RowsFn,
        limits: Limits,
    ) -> Result<Self> {
        let mut log = Self::empty(media, profile, identity, rows_of, limits);
        let stats = log.stats.clone();
        let mut timing = stats.store[3].start();
        log.load()?;
        timing.success();
        Ok(log)
    }

    fn load(&mut self) -> Result<()> {
        let bytes = self.read_file(CHECKPOINT_FILE)?.ok_or_else(|| {
            ErrorCode::StorageCorrupt.caused_by("no checkpoint: the store was never completed")
        })?;
        let (tail_segment, tail) = self.decode_checkpoint(&bytes)?;
        let mut ids = BTreeSet::new();
        for name in self.media.list().map_err(unavailable)? {
            if let Some(id) = parse_segment_name(&name) {
                if id < self.first_segment {
                    // Deleted after a checkpoint that a crash kept from
                    // being followed by the removal.
                    self.media.remove(&name).map_err(unavailable)?;
                } else {
                    ids.insert(id);
                }
            }
        }
        let mut last = *ids.last().ok_or_else(|| corrupt("no segment"))?;
        if last > tail_segment
            && self.check_segment_header(last).is_err()
            && self.file_len(&segment_name(last))? <= SEGMENT_HEADER
        {
            // A rotation cut before the new segment's header was synced:
            // nothing was ever appended to it.
            self.media
                .remove(&segment_name(last))
                .map_err(unavailable)?;
            ids.remove(&last);
            last -= 1;
        }
        if ids.len() as u64 != u64::from(last - self.first_segment) + 1
            || tail_segment < self.first_segment
            || tail_segment > last
        {
            return Err(corrupt("the segments do not follow each other"));
        }
        for id in &ids {
            self.check_segment_header(*id)?;
            self.segments.entry(*id).or_default();
        }
        self.segments.retain(|id, _| ids.contains(id));
        self.synced_seq = self.next_seq;
        self.replay(tail_segment, tail)?;
        if self.report.replayed > 0 || self.report.cut_bytes > 0 {
            self.changed = true;
            self.checkpoint()?;
        }
        Ok(())
    }

    /// Reads records from `offset` in segment `id` on, applying them, into
    /// every later segment; cuts the last segment after its last complete
    /// record. A record that is not complete anywhere else is corruption.
    fn replay(&mut self, mut id: u32, mut offset: u64) -> Result<()> {
        let last = *self.segments.keys().last().expect("segments");
        loop {
            match self.scan(id, offset, self.next_seq)? {
                Scanned::Record(located, payload) => {
                    self.apply(&located, &payload)?;
                    offset += located.record_bytes();
                    self.next_seq += 1;
                    self.report.replayed += 1;
                }
                Scanned::End if id < last => {
                    self.check_rest_zero(id, offset)?;
                    id += 1;
                    offset = SEGMENT_HEADER;
                }
                Scanned::Torn if id < last => {
                    return Err(corrupt(format_args!(
                        "{}: incomplete record at {offset} before a later segment",
                        segment_name(id)
                    )));
                }
                Scanned::End | Scanned::Torn => break,
            }
        }
        let name = segment_name(id);
        let len = self.file_len(&name)?;
        if !self.zero_from(&name, offset, len)? {
            self.refuse_damage(id, offset, len)?;
            self.media.set_len(&name, offset).map_err(unavailable)?;
            self.report.cut_bytes += len - offset;
            self.zeroed = offset;
        } else {
            self.zeroed = len;
        }
        self.tail = offset;
        // What was read may be in the page cache only: make it durable
        // before its rows go into the index.
        if self.report.replayed > 0 || self.report.cut_bytes > 0 {
            self.backend_sync(&name)?;
        }
        self.synced_tail = self.tail;
        self.synced_seq = self.next_seq;
        self.flush_overlay()
    }

    /// Whether `name` holds only zeros from `from` to `to`.
    fn zero_from(&self, name: &str, from: u64, to: u64) -> Result<bool> {
        let mut offset = from;
        let mut buf = vec![0; 1 << 20];
        while offset < to {
            let n = (to - offset).min(buf.len() as u64) as usize;
            self.backend_read(name, offset, &mut buf[..n])?;
            if buf[..n].iter().any(|b| *b != 0) {
                return Ok(false);
            }
            offset += n as u64;
        }
        Ok(true)
    }

    fn check_rest_zero(&self, id: u32, offset: u64) -> Result<()> {
        let name = segment_name(id);
        let len = self.file_len(&name)?;
        if !self.zero_from(&name, offset, len)? {
            return Err(corrupt(format_args!(
                "{name}: data after the last record of a full segment"
            )));
        }
        Ok(())
    }

    /// Refuses when a valid record with a higher sequence number lies more
    /// than [`Limits::torn_bytes`] after the end found at `end`: synced data
    /// was damaged, and cutting there would drop it.
    fn refuse_damage(&self, id: u32, end: u64, len: u64) -> Result<()> {
        let name = segment_name(id);
        let mut start = (end + self.limits.torn_bytes).div_ceil(8) * 8;
        let mut buf = vec![0; (1 << 20) + RECORD_HEADER as usize];
        while start + RECORD_HEADER <= len {
            let n = (len - start).min(buf.len() as u64) as usize;
            self.backend_read(&name, start, &mut buf[..n])?;
            let mut at = 0;
            while at + RECORD_HEADER as usize <= n && at < 1 << 20 {
                let header = &buf[at..at + RECORD_HEADER as usize];
                let seq = u64::from_be_bytes(header[8..16].try_into().expect("8 bytes"));
                let payload = u64::from(u32::from_be_bytes(header[..4].try_into().expect("4")));
                let offset = start + at as u64;
                if header[16] != 0
                    && header[17..] == [0; 7]
                    && payload <= self.limits.max_payload
                    && seq > self.next_seq
                    && seq - self.next_seq < 1 << 40
                    && let Ok(Scanned::Record(..)) = self.scan(id, offset, seq)
                {
                    return Err(corrupt(format_args!(
                        "{name}: record {seq} at {offset} after an incomplete one at {end}: \
                         synced records are damaged"
                    )));
                }
                at += 8;
            }
            start += 1 << 20;
        }
        Ok(())
    }

    /// The record at `offset` in segment `id`, if it is complete and has
    /// sequence number `seq`.
    fn scan(&self, id: u32, offset: u64, seq: u64) -> Result<Scanned> {
        let name = segment_name(id);
        let len = self.file_len(&name)?;
        if offset + RECORD_HEADER > len {
            return Ok(if self.zero_from(&name, offset, len)? {
                Scanned::End
            } else {
                Scanned::Torn
            });
        }
        let mut header = [0; RECORD_HEADER as usize];
        self.backend_read(&name, offset, &mut header)?;
        if header == [0; RECORD_HEADER as usize] {
            return Ok(Scanned::End);
        }
        let payload_len = u64::from(u32::from_be_bytes(header[..4].try_into().expect("4")));
        let stored_seq = u64::from_be_bytes(header[8..16].try_into().expect("8 bytes"));
        let kind = header[16];
        let end = offset + record_len(payload_len);
        if payload_len > self.limits.max_payload
            || end > len
            || stored_seq != seq
            || kind == 0
            || header[17..] != [0; 7]
        {
            return Ok(Scanned::Torn);
        }
        let mut body = vec![0; (end - offset - RECORD_HEADER) as usize];
        self.backend_read(&name, offset + RECORD_HEADER, &mut body)?;
        let (payload, padding) = body.split_at(payload_len as usize);
        if padding.iter().any(|b| *b != 0) || checksum(&header, payload) != header_crc(&header) {
            return Ok(Scanned::Torn);
        }
        let payload = payload.to_vec();
        if (self.rows_of)(kind, &payload).is_none() {
            return Err(corrupt(format_args!(
                "{name}: record {seq} of kind {kind} at {offset} has a valid checksum and \
                 an invalid payload"
            )));
        }
        Ok(Scanned::Record(
            Located {
                segment: id,
                offset: offset as u32,
                len: payload_len as u32,
                seq,
                kind,
            },
            payload,
        ))
    }

    /// Takes a record into the in-memory state: its rows (into the
    /// overlay), the latest record of its kind and its segment's summary.
    fn apply(&mut self, located: &Located, payload: &[u8]) -> Result<()> {
        let rows =
            (self.rows_of)(located.kind, payload).ok_or_else(|| corrupt("record payload"))?;
        self.apply_rows(located, rows)
    }

    fn apply_rows(&mut self, located: &Located, rows: Vec<RowUpdate>) -> Result<()> {
        let segment = self.segments.entry(located.segment).or_default();
        segment.records += 1;
        for update in &rows {
            if update.kind == RowKind::Block {
                segment.max_block = Some(
                    segment
                        .max_block
                        .map_or(update.height, |h| h.max(update.height)),
                );
            }
        }
        for update in rows {
            let row = Row {
                segment: located.segment,
                offset: located.offset + RECORD_HEADER as u32 + update.start,
                len: update.len,
                kind: update.kind,
            };
            let current = self.row(update.height)?;
            if update.kind == RowKind::Block
                || current.is_none_or(|row| row.segment < self.superseded)
            {
                self.overlay.insert(update.height, row);
            }
        }
        self.latest.insert(located.kind, *located);
        self.changed = true;
        Ok(())
    }

    /// Appends a record. Durable records are synced before this returns,
    /// with every record before them; others are synced with the next
    /// durable one, or when [`Limits::unsynced_bytes`] would be exceeded.
    ///
    /// Errors: `StorageUnavailable` when nothing of the record was written
    /// (the log stays usable), `CommitUncertain` when it may have been
    /// (the log is fenced until [`Self::recover`]).
    pub fn append(&mut self, kind: u8, payload: &[u8], durable: bool) -> Result<Located> {
        let stats = self.stats.clone();
        let mut timing = stats.store[0].start();
        let result = self.append_inner(kind, payload, durable);
        match &result {
            Ok(_) => timing.success(),
            Err(e) if e.code == ErrorCode::StorageUnavailable => {
                LogStats::add(&stats.not_written, 1)
            }
            Err(e) if e.code == ErrorCode::CommitUncertain => LogStats::add(&stats.uncertain, 1),
            Err(_) => {}
        }
        result
    }

    fn append_inner(&mut self, kind: u8, payload: &[u8], durable: bool) -> Result<Located> {
        if self.fenced {
            return Err(ErrorCode::CommitUncertain.caused_by("the store is fenced after a failure"));
        }
        if payload.len() as u64 > self.limits.max_payload || kind == 0 {
            return Err(ErrorCode::CapacityReached.into());
        }
        let rows = (self.rows_of)(kind, payload)
            .ok_or_else(|| ErrorCode::InvalidRequest.caused_by("record payload"))?;
        let bytes = record_len(payload.len() as u64);
        if self.tail + bytes > self.limits.segment_bytes && self.tail > SEGMENT_HEADER {
            self.rotate()?;
        }
        let id = self.active();
        let name = segment_name(id);
        if self.tail + bytes > self.zeroed {
            let end = (self.tail + bytes).max(self.zeroed + self.limits.runway_bytes);
            let end = end.min(self.limits.segment_bytes.max(self.tail + bytes));
            let zeros = vec![0; (end - self.zeroed) as usize];
            self.backend_write(&name, self.zeroed, &zeros)
                .map_err(|e| unavailable(format_args!("{name}: {}", e.diagnostic())))?;
            self.zeroed = end;
        }
        let mut record = Vec::with_capacity(bytes as usize);
        record.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        record.extend_from_slice(&[0; 4]);
        record.extend_from_slice(&self.next_seq.to_be_bytes());
        record.push(kind);
        record.extend_from_slice(&[0; 7]);
        let crc = checksum(&record, payload);
        record[4..8].copy_from_slice(&crc.to_be_bytes());
        record.extend_from_slice(payload);
        record.resize(bytes as usize, 0);
        if let Err(error) = self.backend_write(&name, self.tail, &record) {
            self.fenced = true;
            return Err(ErrorCode::CommitUncertain.caused_by(error.diagnostic()));
        }
        let located = Located {
            segment: id,
            offset: self.tail as u32,
            len: payload.len() as u32,
            seq: self.next_seq,
            kind,
        };
        let unsynced = self.tail + bytes - self.synced_tail;
        if (durable || unsynced > self.limits.unsynced_bytes)
            && let Err(error) = self.backend_sync(&name)
        {
            self.fenced = true;
            return Err(ErrorCode::CommitUncertain.caused_by(error.diagnostic()));
        }
        // The record is in place: account for it.
        self.tail += bytes;
        self.next_seq += 1;
        self.apply_rows(&located, rows)?;
        LogStats::add(&self.stats.records, 1);
        LogStats::add(&self.stats.record_bytes, bytes);
        self.since_checkpoint.0 += 1;
        self.since_checkpoint.1 += bytes;
        if durable || unsynced > self.limits.unsynced_bytes {
            self.synced_tail = self.tail;
            self.synced_seq = self.next_seq;
            if let Err(error) = self.flush_overlay() {
                self.fenced = true;
                return Err(ErrorCode::CommitUncertain.caused_by(error.diagnostic()));
            }
            if self.since_checkpoint.0 >= self.limits.checkpoint_records
                || self.since_checkpoint.1 >= self.limits.checkpoint_bytes
            {
                self.checkpoint_quietly();
            }
        }
        Ok(located)
    }

    /// Syncs records written without a sync. `CommitUncertain` (and fenced)
    /// on failure.
    pub fn sync(&mut self) -> Result<()> {
        if self.fenced {
            return Err(ErrorCode::CommitUncertain.caused_by("the store is fenced after a failure"));
        }
        if self.synced_tail == self.tail {
            return Ok(());
        }
        let name = segment_name(self.active());
        if let Err(error) = self.backend_sync(&name).and_then(|()| {
            self.synced_tail = self.tail;
            self.synced_seq = self.next_seq;
            self.flush_overlay()
        }) {
            self.fenced = true;
            return Err(ErrorCode::CommitUncertain.caused_by(error.diagnostic()));
        }
        Ok(())
    }

    /// Whether records were written that are not synced.
    pub fn unsynced(&self) -> bool {
        self.synced_tail != self.tail
    }

    /// Settles a fenced log after a failed write or sync: the records after
    /// the last sync are read again, complete ones kept, the rest cut, and
    /// what is kept synced. Returns the last record kept that was not
    /// known before the failure (the one whose append failed), if any.
    pub fn recover(&mut self) -> Result<Option<Located>> {
        let id = self.active();
        let known = self.next_seq;
        self.overlay.clear();
        let synced_seq = self.synced_seq;
        self.latest.retain(|_, located| located.seq < synced_seq);
        if let Some(segment) = self.segments.get_mut(&id) {
            segment.records = segment.records.saturating_sub(known - synced_seq);
        }
        self.next_seq = self.synced_seq;
        self.tail = self.synced_tail;
        let mut found = None;
        while let Scanned::Record(located, payload) = self.scan(id, self.tail, self.next_seq)? {
            self.apply(&located, &payload)?;
            self.tail += located.record_bytes();
            self.next_seq += 1;
            if located.seq >= known {
                found = Some(located);
            }
        }
        let name = segment_name(id);
        let len = self.file_len(&name)?;
        if !self.zero_from(&name, self.tail, len)? {
            self.media.set_len(&name, self.tail).map_err(unavailable)?;
            self.zeroed = self.tail;
        } else {
            self.zeroed = len;
        }
        self.backend_sync(&name)?;
        self.synced_tail = self.tail;
        self.synced_seq = self.next_seq;
        self.flush_overlay()?;
        self.fenced = false;
        Ok(found)
    }

    pub fn fenced(&self) -> bool {
        self.fenced
    }

    fn active(&self) -> u32 {
        *self.segments.keys().last().expect("a log has a segment")
    }

    /// Starts segment `id` after the last one: its header, synced, and the
    /// directory synced.
    fn start_segment(&mut self, id: u32) -> Result<()> {
        let name = segment_name(id);
        let mut header = [0; SEGMENT_HEADER as usize];
        header[..8].copy_from_slice(MAGIC);
        header[8..24].copy_from_slice(&self.profile);
        header[24..56].copy_from_slice(self.identity.as_slice());
        header[56..60].copy_from_slice(&id.to_be_bytes());
        let crc = crc32c(0, &header[..60]);
        header[60..].copy_from_slice(&crc.to_be_bytes());
        self.media.set_len(&name, 0).map_err(unavailable)?;
        self.backend_write(&name, 0, &header)?;
        self.backend_sync(&name)?;
        self.media.sync_dir().map_err(unavailable)?;
        self.segments.insert(id, SegmentInfo::default());
        self.tail = SEGMENT_HEADER;
        self.zeroed = SEGMENT_HEADER;
        self.synced_tail = SEGMENT_HEADER;
        self.synced_seq = self.next_seq;
        Ok(())
    }

    /// Ends the last segment (synced, its zeros cut) and starts the next.
    /// Fails without writing the record that asked for it.
    fn rotate(&mut self) -> Result<()> {
        let id = self.active();
        let name = segment_name(id);
        if self.unsynced() {
            // A failed sync fences the log.
            self.sync()?;
        }
        if self.zeroed > self.tail {
            self.media.set_len(&name, self.tail).map_err(unavailable)?;
            self.zeroed = self.tail;
            self.backend_sync(&name)?;
        }
        self.start_segment(id + 1)?;
        self.changed = true;
        self.checkpoint_quietly();
        Ok(())
    }

    fn check_segment_header(&self, id: u32) -> Result<()> {
        let name = segment_name(id);
        let mut header = [0; SEGMENT_HEADER as usize];
        self.backend_read(&name, 0, &mut header)
            .map_err(|_| corrupt(format_args!("{name}: no segment header")))?;
        if &header[..8] != MAGIC
            || crc32c(0, &header[..60]).to_be_bytes() != header[60..]
            || header[56..60] != id.to_be_bytes()
        {
            return Err(corrupt(format_args!("{name}: not a segment of this store")));
        }
        if header[8..24] != self.profile || header[24..56] != *self.identity.as_slice() {
            return Err(ErrorCode::IdentityMismatch
                .caused_by(format_args!("{name}: another chain's or role's store")));
        }
        Ok(())
    }

    fn file_len(&self, name: &str) -> Result<u64> {
        self.media
            .len(name)
            .map_err(|e| unavailable(format_args!("{name}: {e}")))?
            .ok_or_else(|| corrupt(format_args!("{name}: missing")))
    }

    fn read_file(&self, name: &str) -> Result<Option<Vec<u8>>> {
        let Some(len) = self
            .media
            .len(name)
            .map_err(|e| unavailable(format_args!("{name}: {e}")))?
        else {
            return Ok(None);
        };
        let mut bytes = vec![0; len as usize];
        self.backend_read(name, 0, &mut bytes)?;
        Ok(Some(bytes))
    }

    fn backend_read(&self, name: &str, offset: u64, buf: &mut [u8]) -> Result<()> {
        let mut timing = self.stats.backend[0].start();
        self.media
            .read_at(name, offset, buf)
            .map_err(|e| unavailable(format_args!("{name} at {offset}: {e}")))?;
        timing.success();
        LogStats::add(&self.stats.reads, 1);
        LogStats::add(&self.stats.read_bytes, buf.len() as u64);
        Ok(())
    }

    fn backend_write(&self, name: &str, offset: u64, bytes: &[u8]) -> Result<()> {
        let mut timing = self.stats.backend[1].start();
        self.media
            .write_at(name, offset, bytes)
            .map_err(|e| unavailable(format_args!("{name} at {offset}: {e}")))?;
        timing.success();
        LogStats::add(&self.stats.writes, 1);
        LogStats::add(&self.stats.write_bytes, bytes.len() as u64);
        Ok(())
    }

    fn backend_sync(&self, name: &str) -> Result<()> {
        let mut timing = self.stats.backend[2].start();
        self.media
            .sync(name)
            .map_err(|e| unavailable(format_args!("{name}: sync: {e}")))?;
        timing.success();
        LogStats::add(&self.stats.syncs, 1);
        Ok(())
    }

    /// The row of `height` in the index file, unless it names a deleted
    /// segment.
    fn file_row(&self, height: u64) -> Result<Option<Row>> {
        let name = chunk_name(height / CHUNK_HEIGHTS);
        let offset = height % CHUNK_HEIGHTS * ROW_BYTES;
        let len = self
            .media
            .len(&name)
            .map_err(|e| unavailable(format_args!("{name}: {e}")))?;
        if len.is_none_or(|len| len < offset + ROW_BYTES) {
            return Ok(None);
        }
        let mut bytes = [0; ROW_BYTES as usize];
        self.backend_read(&name, offset, &mut bytes)?;
        Ok(Row::decode(&bytes)?.filter(|row| row.segment >= self.first_segment))
    }

    /// The row of `height`: the place of the bytes that hold it, `None` if
    /// none or if they were in a deleted segment.
    pub fn row(&self, height: u64) -> Result<Option<Row>> {
        if let Some(row) = self.overlay.get(&height) {
            return Ok(Some(*row));
        }
        self.file_row(height)
    }

    /// The first `max` bytes (all, if fewer) that `row` names.
    pub fn read_row(&self, row: &Row, max: usize) -> Result<Vec<u8>> {
        let stats = self.stats.clone();
        let mut timing = stats.store[1].start();
        let mut bytes = vec![0; (row.len as usize).min(max)];
        self.backend_read(
            &segment_name(row.segment),
            u64::from(row.offset),
            &mut bytes,
        )?;
        timing.success();
        Ok(bytes)
    }

    /// The payload of the record at `located`, its checksum verified.
    pub fn read_record(&self, located: &Located) -> Result<Vec<u8>> {
        let stats = self.stats.clone();
        let mut timing = stats.store[1].start();
        match self.scan(located.segment, u64::from(located.offset), located.seq)? {
            Scanned::Record(found, payload) if found == *located => {
                timing.success();
                Ok(payload)
            }
            _ => Err(corrupt(format_args!(
                "record {} in {}",
                located.seq,
                segment_name(located.segment)
            ))),
        }
    }

    /// The latest record of `kind`.
    pub fn latest(&self, kind: u8) -> Option<Located> {
        self.latest.get(&kind).copied()
    }

    /// The latest record of any kind.
    pub fn last(&self) -> Option<Located> {
        self.latest
            .values()
            .max_by_key(|located| located.seq)
            .copied()
    }

    /// The sequence number the next record gets.
    pub fn next_seq(&self) -> u64 {
        self.next_seq
    }

    pub fn stats(&self) -> Arc<LogStats> {
        self.stats.clone()
    }

    pub fn media(&self) -> &Arc<dyn Media> {
        &self.media
    }

    pub fn report(&self) -> OpenReport {
        self.report
    }

    /// Retained segments, oldest first; the last one is appended to.
    pub fn segments(&self) -> Vec<(u32, SegmentInfo)> {
        self.segments
            .iter()
            .map(|(id, info)| (*id, *info))
            .collect()
    }

    /// Calls `f` with every record of segment `id` in order, checksums
    /// verified.
    pub fn for_each_in(
        &self,
        id: u32,
        mut f: impl FnMut(&Located, &[u8]) -> Result<()>,
    ) -> Result<()> {
        if !self.segments.contains_key(&id) {
            return Err(ErrorCode::InvalidRequest.caused_by("no such segment"));
        }
        let end = if id == self.active() {
            self.tail
        } else {
            u64::MAX
        };
        let mut offset = SEGMENT_HEADER;
        let mut seq = None;
        while offset < end {
            let expected = match seq {
                Some(seq) => seq,
                None => {
                    let mut header = [0; RECORD_HEADER as usize];
                    let len = self.file_len(&segment_name(id))?;
                    if offset + RECORD_HEADER > len {
                        break;
                    }
                    self.backend_read(&segment_name(id), offset, &mut header)?;
                    if header == [0; RECORD_HEADER as usize] {
                        break;
                    }
                    u64::from_be_bytes(header[8..16].try_into().expect("8 bytes"))
                }
            };
            match self.scan(id, offset, expected)? {
                Scanned::Record(located, payload) => {
                    f(&located, &payload)?;
                    offset += located.record_bytes();
                    seq = Some(expected + 1);
                }
                Scanned::End if end == u64::MAX => break,
                _ => {
                    return Err(corrupt(format_args!(
                        "{}: record at {offset}",
                        segment_name(id)
                    )));
                }
            }
        }
        Ok(())
    }

    /// Calls `f` with the place of every retained record in order, reading
    /// only record headers (no checksums): for finding the few records of
    /// a kind without reading the others.
    pub fn for_each_located(&self, mut f: impl FnMut(&Located) -> Result<()>) -> Result<()> {
        for id in self.segments.keys().copied().collect::<Vec<_>>() {
            self.for_each_located_in(id, &mut f)?;
        }
        Ok(())
    }

    /// [`Self::for_each_located`] for segment `id` only.
    pub fn for_each_located_in(
        &self,
        id: u32,
        mut f: impl FnMut(&Located) -> Result<()>,
    ) -> Result<()> {
        let name = segment_name(id);
        let end = if id == self.active() {
            self.tail
        } else {
            self.file_len(&name)?
        };
        let mut offset = SEGMENT_HEADER;
        while offset + RECORD_HEADER <= end {
            let mut header = [0; RECORD_HEADER as usize];
            self.backend_read(&name, offset, &mut header)?;
            if header == [0; RECORD_HEADER as usize] {
                break;
            }
            let located = Located {
                segment: id,
                offset: offset as u32,
                len: u32::from_be_bytes(header[..4].try_into().expect("4 bytes")),
                seq: u64::from_be_bytes(header[8..16].try_into().expect("8 bytes")),
                kind: header[16],
            };
            if u64::from(located.len) > self.limits.max_payload {
                return Err(corrupt(format_args!("{name}: record at {offset}")));
            }
            f(&located)?;
            offset += located.record_bytes();
        }
        Ok(())
    }

    /// The first `len` bytes (all, if fewer) of the payload of the record
    /// at `located`, its checksum not verified.
    pub fn read_prefix(&self, located: &Located, len: usize) -> Result<Vec<u8>> {
        let mut bytes = vec![0; (located.len as usize).min(len)];
        self.backend_read(
            &segment_name(located.segment),
            u64::from(located.offset) + RECORD_HEADER,
            &mut bytes,
        )?;
        Ok(bytes)
    }

    /// Calls `f` with every retained record in order.
    pub fn for_each(&self, mut f: impl FnMut(&Located, &[u8]) -> Result<()>) -> Result<()> {
        for id in self.segments.keys().copied().collect::<Vec<_>>() {
            self.for_each_in(id, &mut f)?;
        }
        Ok(())
    }

    /// From now on records appended take over the rows that name segment
    /// `id` or an older one, observation rows included: the owner is about
    /// to copy what must stay out of the oldest segment.
    pub fn supersede(&mut self, id: u32) {
        self.superseded = self.superseded.max(id + 1);
    }

    /// Deletes the oldest segment, which is not the last one. The caller
    /// has appended again whatever in it must stay. Rows that name it read
    /// as absent from now on; index files of heights all below `floor`
    /// (other than the first) are deleted with it.
    pub fn drop_oldest(&mut self, floor: u64) -> Result<()> {
        let id = self.first_segment;
        if id == self.active() {
            return Err(ErrorCode::InvalidRequest.caused_by("the last segment stays"));
        }
        self.sync()?;
        let records = self.segments.get(&id).map_or(0, |s| s.records);
        self.first_segment = id + 1;
        self.segments.remove(&id);
        self.overlay.retain(|_, row| row.segment > id);
        self.latest.retain(|_, located| located.segment > id);
        self.changed = true;
        self.checkpoint()?;
        self.media.remove(&segment_name(id)).map_err(unavailable)?;
        for name in self.media.list().map_err(unavailable)? {
            if let Some(chunk) = parse_chunk_name(&name)
                && chunk > 0
                && (chunk + 1) * CHUNK_HEIGHTS <= floor
            {
                self.dirty_chunks.remove(&chunk);
                self.media.remove(&name).map_err(unavailable)?;
            }
        }
        self.media.sync_dir().map_err(unavailable)?;
        LogStats::add(&self.stats.removed_records, records);
        Ok(())
    }

    /// Writes the rows of synced records into the index files.
    fn flush_overlay(&mut self) -> Result<()> {
        let rows = std::mem::take(&mut self.overlay);
        for (height, row) in &rows {
            let chunk = height / CHUNK_HEIGHTS;
            let name = chunk_name(chunk);
            if let Err(error) =
                self.backend_write(&name, height % CHUNK_HEIGHTS * ROW_BYTES, &row.encode())
            {
                self.overlay = rows;
                return Err(error);
            }
            self.dirty_chunks.insert(chunk);
        }
        Ok(())
    }

    /// Syncs what is unsynced and the index files, then replaces the
    /// checkpoint with one at the tail: an open reads nothing before it.
    pub fn checkpoint(&mut self) -> Result<()> {
        if self.fenced {
            return Err(ErrorCode::CommitUncertain.caused_by("the store is fenced after a failure"));
        }
        if !self.changed {
            return Ok(());
        }
        let stats = self.stats.clone();
        let mut timing = stats.store[2].start();
        self.sync()?;
        for chunk in std::mem::take(&mut self.dirty_chunks) {
            if let Err(error) = self.backend_sync(&chunk_name(chunk)) {
                self.dirty_chunks.insert(chunk);
                return Err(error);
            }
        }
        let bytes = self.encode_checkpoint();
        let _ = self.media.remove(CHECKPOINT_TEMP);
        self.backend_write(CHECKPOINT_TEMP, 0, &bytes)?;
        self.backend_sync(CHECKPOINT_TEMP)?;
        self.media
            .rename(CHECKPOINT_TEMP, CHECKPOINT_FILE)
            .map_err(unavailable)?;
        self.media.sync_dir().map_err(unavailable)?;
        self.since_checkpoint = (0, 0);
        self.changed = false;
        LogStats::add(&self.stats.checkpoints, 1);
        timing.success();
        Ok(())
    }

    /// A checkpoint whose failure only delays the next one: the previous
    /// checkpoint stays valid, and every record is durable already.
    fn checkpoint_quietly(&mut self) {
        if let Err(error) = self.checkpoint() {
            eprintln!(
                "{}",
                serde_json::json!({"event": "store_checkpoint_failed", "error": error.diagnostic()})
            );
        }
    }

    /// Ends this handle cleanly: a checkpoint, so that the next open reads
    /// nothing again. Also done on drop, quietly.
    pub fn close(mut self) -> Result<()> {
        let result = if self.fenced {
            Ok(())
        } else {
            self.checkpoint()
        };
        self.fenced = true;
        result
    }

    /// Drops this handle as a killed process would: without a checkpoint.
    pub fn abandon(mut self) {
        self.abandon_in_place();
    }

    /// From now on nothing is written, a checkpoint on drop included.
    pub fn abandon_in_place(&mut self) {
        self.fenced = true;
    }

    fn encode_checkpoint(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(256);
        out.extend_from_slice(CHECKPOINT_MAGIC);
        out.extend_from_slice(&CHECKPOINT_VERSION.to_be_bytes());
        out.extend_from_slice(&self.profile);
        out.extend_from_slice(self.identity.as_slice());
        out.extend_from_slice(&self.first_segment.to_be_bytes());
        out.extend_from_slice(&self.active().to_be_bytes());
        out.extend_from_slice(&self.tail.to_be_bytes());
        out.extend_from_slice(&self.next_seq.to_be_bytes());
        out.extend_from_slice(&(self.segments.len() as u32).to_be_bytes());
        for (id, info) in &self.segments {
            out.extend_from_slice(&id.to_be_bytes());
            out.extend_from_slice(&info.max_block.unwrap_or(u64::MAX).to_be_bytes());
            out.extend_from_slice(&info.records.to_be_bytes());
        }
        out.extend_from_slice(&(self.latest.len() as u32).to_be_bytes());
        for located in self.latest.values() {
            out.push(located.kind);
            out.extend_from_slice(&located.segment.to_be_bytes());
            out.extend_from_slice(&located.offset.to_be_bytes());
            out.extend_from_slice(&located.len.to_be_bytes());
            out.extend_from_slice(&located.seq.to_be_bytes());
        }
        let crc = crc32c(0, &out);
        out.extend_from_slice(&crc.to_be_bytes());
        out
    }

    /// Reads a checkpoint into this log; returns its tail.
    fn decode_checkpoint(&mut self, bytes: &[u8]) -> Result<(u32, u64)> {
        let bad = || corrupt(CHECKPOINT_FILE);
        if bytes.len() < 4 {
            return Err(bad());
        }
        let (body, crc) = bytes.split_at(bytes.len() - 4);
        if crc32c(0, body).to_be_bytes() != crc {
            return Err(bad());
        }
        let mut cursor = Cursor { bytes: body };
        if cursor.take(8)? != &CHECKPOINT_MAGIC[..] || cursor.u32()? != CHECKPOINT_VERSION {
            return Err(bad());
        }
        if cursor.take(16)? != &self.profile[..] || cursor.take(32)? != self.identity.as_slice() {
            return Err(
                ErrorCode::IdentityMismatch.caused_by("the store belongs to another chain or role")
            );
        }
        self.first_segment = cursor.u32()?;
        let tail_segment = cursor.u32()?;
        let tail = cursor.u64()?;
        self.next_seq = cursor.u64()?;
        for _ in 0..cursor.u32()? {
            let id = cursor.u32()?;
            let max_block = cursor.u64()?;
            let records = cursor.u64()?;
            self.segments.insert(
                id,
                SegmentInfo {
                    max_block: (max_block != u64::MAX).then_some(max_block),
                    records,
                },
            );
        }
        for _ in 0..cursor.u32()? {
            let kind = cursor.take(1)?[0];
            let located = Located {
                kind,
                segment: cursor.u32()?,
                offset: cursor.u32()?,
                len: cursor.u32()?,
                seq: cursor.u64()?,
            };
            self.latest.insert(kind, located);
        }
        if !cursor.bytes.is_empty() || tail < SEGMENT_HEADER || self.first_segment == 0 {
            return Err(bad());
        }
        Ok((tail_segment, tail))
    }
}

impl Drop for AppendLog {
    fn drop(&mut self) {
        if !self.fenced {
            self.checkpoint_quietly();
        }
    }
}

struct Cursor<'a> {
    bytes: &'a [u8],
}

impl<'a> Cursor<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.bytes.len() < n {
            return Err(corrupt(CHECKPOINT_FILE));
        }
        let (head, rest) = self.bytes.split_at(n);
        self.bytes = rest;
        Ok(head)
    }

    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_be_bytes(self.take(4)?.try_into().expect("4")))
    }

    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_be_bytes(self.take(8)?.try_into().expect("8")))
    }
}

fn header_crc(header: &[u8; RECORD_HEADER as usize]) -> u32 {
    u32::from_be_bytes(header[4..8].try_into().expect("4 bytes"))
}

/// The CRC of a record: its header without the CRC field, then the payload.
fn checksum(header: &[u8], payload: &[u8]) -> u32 {
    let crc = crc32c(0, &header[..4]);
    let crc = crc32c(crc, &header[8..RECORD_HEADER as usize]);
    crc32c(crc, payload)
}

const fn crc_tables() -> [[u32; 256]; 8] {
    let mut tables = [[0u32; 256]; 8];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                0x82F6_3B78 ^ (c >> 1)
            } else {
                c >> 1
            };
            k += 1;
        }
        tables[0][i] = c;
        i += 1;
    }
    let mut t = 1;
    while t < 8 {
        let mut i = 0;
        while i < 256 {
            let c = tables[t - 1][i];
            tables[t][i] = tables[0][(c & 0xff) as usize] ^ (c >> 8);
            i += 1;
        }
        t += 1;
    }
    tables
}

static CRC_TABLES: [[u32; 256]; 8] = crc_tables();

/// CRC32C (Castagnoli), continued from `crc` (0 to start), eight bytes a
/// step.
pub fn crc32c(crc: u32, bytes: &[u8]) -> u32 {
    let t = &CRC_TABLES;
    let mut c = !crc;
    let mut chunks = bytes.chunks_exact(8);
    for chunk in &mut chunks {
        let low = c ^ u32::from_le_bytes(chunk[..4].try_into().expect("4 bytes"));
        let high = u32::from_le_bytes(chunk[4..].try_into().expect("4 bytes"));
        c = t[7][(low & 0xff) as usize]
            ^ t[6][((low >> 8) & 0xff) as usize]
            ^ t[5][((low >> 16) & 0xff) as usize]
            ^ t[4][(low >> 24) as usize]
            ^ t[3][(high & 0xff) as usize]
            ^ t[2][((high >> 8) & 0xff) as usize]
            ^ t[1][((high >> 16) & 0xff) as usize]
            ^ t[0][(high >> 24) as usize];
    }
    for b in chunks.remainder() {
        c = t[0][((c ^ u32::from(*b)) & 0xff) as usize] ^ (c >> 8);
    }
    !c
}

#[cfg(test)]
mod tests;
