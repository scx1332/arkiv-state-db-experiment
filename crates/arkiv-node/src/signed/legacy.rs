//! The stores of block bodies and light headers up to 0.2.0-alpha.2
//! (`history.redb`, `headers.redb`) and the run directories that have them
//! (docs/proposals/2026-12-08-append-only-history.md).
//!
//! A run directory of this version keeps its history in `history/` (or its
//! headers in `headers/`) and a short text file under the old name, which
//! 0.2.0-alpha.2 refuses to open as a database: the old version cannot start
//! on it and create an empty store beside it. This version refuses a run
//! directory whose `history.redb` or `headers.redb` is a database: such a
//! node is started again on an empty run directory, or installed from a
//! snapshot. A snapshot still carries the bodies as a `history.redb` in the
//! 0.2.0-alpha.2 schema, now in store format 3: [`export_history`] writes
//! one, [`convert_into`] reads one into a new run directory. Its bodies
//! are its only objects, written in entry order, so the body of entry
//! `sequence` (the row's second field) is the object at locator
//! `sequence`; its id is still checked against the row's reference.

use super::{
    Error, ErrorCode, Result,
    appendlog::{AppendLog, DiskMedia, Limits, Media, RowKind},
    history::{self, BODY, CONFLICT, CONFLICT_CAP, History, OBSERVATION, PRUNE},
    light::Light,
    protocol::{SignedGenesis, SignedHeader},
};
use alloy_primitives::{Keccak256, keccak256};
use arkiv_db::{B256, decode_exact, digest, encode};
use arkiv_db_redb::{RedbConfig, RedbStore};
use arkiv_db_storage::versioned::{
    CommitBatch, CommitOutcome, FIRST_LOCATOR, Head, SpaceId, Table, VersionedStore,
};
use serde_json::json;
use std::{io::Write, path::Path, sync::Arc, time::Instant};

pub const HISTORY_DIR: &str = "history";
pub const HEADERS_DIR: &str = "headers";
pub const HISTORY_FILE: &str = "history.redb";
pub const HEADERS_FILE: &str = "headers.redb";
/// What `history.redb` or `headers.redb` begins with in a run directory of
/// this version: a text file that no version opens as a database.
const MARKER: &[u8] = b"arkiv: ";

/// The 0.2.0-alpha.2 schemas.
const HISTORY_PROFILE: &[u8] = b"ARKSIGNEDHISTORY1";
const HISTORY_PROFILE_KEY: &[u8] = b"signed-history/profile";
const HISTORY_ID_KEY: &[u8] = b"signed-history/identity";
const HISTORY_CONFLICT_KEY: &[u8] = b"signed-history/conflict";
const HISTORY_PRUNED_KEY: &[u8] = b"signed-history/pruned";
const FRAME: &[u8] = b"ARKSIGNEDBODY1";
const FRAME_OVERHEAD: usize = FRAME.len() + 32 + 4;
const CERTIFICATE_LEN: usize = history::CERTIFICATE_LEN;
const INDEX_ROW: usize = 36 + 8 + CERTIFICATE_LEN;
const ENTRY_CAP: usize = 1 + 8 + 32;
/// Body bytes per commit of an exported `history.redb`.
const EXPORT_BATCH: usize = 32 << 20;

/// Records are synced in large steps while a store is built: a cut
/// install is thrown away and done again.
fn bulk() -> Limits {
    Limits {
        unsynced_bytes: 32 << 20,
        torn_bytes: 64 << 20,
        checkpoint_records: u64::MAX,
        checkpoint_bytes: u64::MAX,
        ..Limits::default()
    }
}

/// What a conversion carried over. The digest covers every body (height,
/// reference, certificate), observation, the floor and conflict evidence:
/// the conversion computes it from the source, the verification from the
/// converted store read back, and they must be equal.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Converted {
    pub bodies: u64,
    pub observations: u64,
    pub floor: u64,
    pub conflict: bool,
    /// Bodies of the source no height names (replaced candidates); not
    /// carried over.
    pub orphans: u64,
    pub digest: B256,
}

impl Converted {
    fn json(&self) -> serde_json::Value {
        json!({
            "bodies": self.bodies,
            "observations": self.observations,
            "floor": self.floor,
            "conflict": self.conflict,
            "orphans": self.orphans,
            "digest": crate::simulator::wire::hex(self.digest.as_slice()),
        })
    }
}

/// The digest of a conversion, in a fixed order of parts.
struct Tally {
    hasher: Keccak256,
    converted: Converted,
}

impl Tally {
    fn new() -> Self {
        Self {
            hasher: Keccak256::new(),
            converted: Converted::default(),
        }
    }

    fn header(&mut self, height: u64, parts: &[&[u8]]) {
        self.hasher.update(b"header");
        self.hasher.update(height.to_be_bytes());
        for part in parts {
            self.hasher.update(part);
        }
        self.converted.bodies += 1;
    }

    fn observation(&mut self, height: u64, certificate: &[u8]) {
        self.hasher.update(b"seen");
        self.hasher.update(height.to_be_bytes());
        self.hasher.update(certificate);
        self.converted.observations += 1;
    }

    fn end(mut self, floor: u64, tail: &[u8], conflict: Option<&[u8]>) -> Converted {
        self.hasher.update(b"floor");
        self.hasher.update(floor.to_be_bytes());
        self.hasher.update(tail);
        if let Some(evidence) = conflict {
            self.hasher.update(b"conflict");
            self.hasher.update(evidence);
        }
        self.converted.floor = floor;
        self.converted.conflict = conflict.is_some();
        self.converted.digest = self.hasher.finalize();
        self.converted
    }
}

fn corrupt(what: impl std::fmt::Display) -> Error {
    ErrorCode::StorageCorrupt.caused_by(what)
}

fn entry_head(genesis_hash: B256, sequence: u64, entry: &[u8]) -> Head {
    let mut bytes = genesis_hash.to_vec();
    bytes.extend_from_slice(&sequence.to_be_bytes());
    bytes.extend_from_slice(entry);
    Head {
        height: sequence,
        hash: digest("arkiv/signed-history-entry/v1", &bytes).0,
    }
}

fn frame(genesis_hash: B256, body: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(FRAME_OVERHEAD + body.len());
    frame.extend_from_slice(FRAME);
    frame.extend_from_slice(genesis_hash.as_slice());
    frame.extend_from_slice(&(body.len() as u32).to_be_bytes());
    frame.extend_from_slice(body);
    frame
}

fn check_certificate(bytes: &[u8], genesis_hash: B256, height: u64) -> Result<SignedHeader> {
    let certificate: SignedHeader =
        decode_exact(bytes).map_err(|e| corrupt(format_args!("certificate {height}: {e}")))?;
    if certificate.genesis_hash != genesis_hash || certificate.header.height != height {
        return Err(corrupt(format_args!(
            "certificate {height}: another height or chain"
        )));
    }
    Ok(certificate)
}

/// Writes the history in the 0.2.0-alpha.2 `history.redb` at `source` into
/// the empty `target`. Bodies go in height order (the genesis body, then
/// from the floor up), then the observations of heights without a body,
/// then the floor, then conflict evidence.
pub fn convert_history(
    source: &dyn VersionedStore,
    genesis_hash: B256,
    target: Arc<dyn Media>,
) -> Result<Converted> {
    let mut identity = genesis_hash.to_vec();
    identity.extend_from_slice(&source.database_id().0);
    if source
        .read_record_bounded(Table::Meta, HISTORY_PROFILE_KEY, 32)?
        .as_deref()
        != Some(HISTORY_PROFILE)
        || source
            .read_record_bounded(Table::Meta, HISTORY_ID_KEY, 48)?
            .as_deref()
            != Some(identity.as_slice())
    {
        return Err(ErrorCode::IdentityMismatch.caused_by("not this chain's history.redb"));
    }
    let head = source
        .head()?
        .ok_or_else(|| corrupt("history.redb has no head"))?;
    let conflict = source.read_record_bounded(Table::Meta, HISTORY_CONFLICT_KEY, CONFLICT_CAP)?;
    let (floor, first_entry) =
        match source.read_record_bounded(Table::Meta, HISTORY_PRUNED_KEY, 16)? {
            Some(bytes) if bytes.len() == 16 => (
                u64::from_be_bytes(bytes[..8].try_into().expect("8 bytes")),
                u64::from_be_bytes(bytes[8..].try_into().expect("8 bytes")),
            ),
            Some(_) => return Err(corrupt("history.redb pruned marker")),
            None => (0, 0),
        };
    let mut log = AppendLog::create(
        target,
        history::PROFILE,
        genesis_hash,
        history::rows,
        bulk(),
    )?;
    let mut tally = Tally::new();
    let mut entries = std::collections::HashSet::new();
    let mut last = None;
    let heights = std::iter::once(0).chain(floor.max(1)..);
    for height in heights {
        let Some(row) =
            source.read_record_bounded(Table::Blocks, &height.to_be_bytes(), INDEX_ROW)?
        else {
            if height == 0 {
                return Err(corrupt("history.redb has no genesis body"));
            }
            break;
        };
        if row.len() != INDEX_ROW {
            return Err(corrupt(format_args!("history.redb row {height}")));
        }
        let reference: history::BodyRef =
            decode_exact(&row[..36]).map_err(|_| corrupt(format_args!("row {height}")))?;
        let entry = u64::from_be_bytes(row[36..44].try_into().expect("8 bytes"));
        entries.insert(entry);
        let certificate = &row[44..];
        check_certificate(certificate, genesis_hash, height)?;
        // The body of entry `entry` is the object at that locator.
        let framed = source
            .read_object_bounded(
                SpaceId::Host,
                entry,
                reference.len as usize + FRAME_OVERHEAD,
            )?
            .ok_or_else(|| corrupt(format_args!("history.redb has no body for {height}")))?;
        let body = &framed[framed.len().min(FRAME_OVERHEAD)..];
        if keccak256(&framed) != reference.id
            || frame(genesis_hash, body) != framed
            || body.get(4..4 + CERTIFICATE_LEN) != Some(certificate)
        {
            return Err(corrupt(format_args!("history.redb body {height}")));
        }
        let mut payload = height.to_be_bytes().to_vec();
        payload.extend_from_slice(&row[..36]);
        payload.extend_from_slice(body);
        log.append(BODY, &payload, false)?;
        tally.header(height, &[&row[..36], certificate]);
        last = Some(height);
    }
    let last = last.unwrap_or(0);
    // The manifest says which heights were observed; a height with a body
    // has its observation in the body's certificate.
    let mut observed = std::collections::BTreeSet::new();
    let mut body_entries = 0u64;
    for sequence in first_entry.max(1)..=head.height {
        let Some(entry) =
            source.read_record_bounded(Table::Manifests, &sequence.to_be_bytes(), ENTRY_CAP)?
        else {
            continue;
        };
        match entry.first() {
            Some(1) if !entries.contains(&sequence) => body_entries += 1,
            Some(3) => {
                let (height, _hash): (u64, B256) = decode_exact(&entry[1..])
                    .map_err(|_| corrupt(format_args!("history.redb entry {sequence}")))?;
                observed.insert(height);
            }
            _ => {}
        }
    }
    for height in observed {
        let Some(bytes) = source.read_record_bounded(
            Table::Inclusions,
            &height.to_be_bytes(),
            CERTIFICATE_LEN,
        )?
        else {
            continue;
        };
        let certificate = check_certificate(&bytes, genesis_hash, height)?;
        let has_body = height == 0 || (height >= floor.max(1) && height <= last);
        if has_body {
            let row = source
                .read_record_bounded(Table::Blocks, &height.to_be_bytes(), INDEX_ROW)?
                .ok_or_else(|| corrupt(format_args!("row {height}")))?;
            let block: SignedHeader = decode_exact(&row[44..]).map_err(|_| corrupt("row"))?;
            if block.header.hash() != certificate.header.hash() {
                return Err(corrupt(format_args!(
                    "history.redb observed another header at {height} than its block's"
                )));
            }
            continue;
        }
        let mut payload = height.to_be_bytes().to_vec();
        payload.extend_from_slice(&bytes);
        log.append(OBSERVATION, &payload, false)?;
        tally.observation(height, &bytes);
    }
    if floor > 0 {
        log.append(PRUNE, &floor.to_be_bytes(), false)?;
    }
    if let Some(evidence) = &conflict {
        log.append(CONFLICT, evidence, false)?;
    }
    log.close()?;
    let mut converted = tally.end(floor, &[], conflict.as_deref());
    converted.orphans = body_entries;
    Ok(converted)
}

/// Reads a converted history back through its own index and computes what
/// [`convert_history`] computed from the source.
pub fn verify_history(genesis_hash: B256, target: Arc<dyn Media>) -> Result<Converted> {
    let log = AppendLog::open(
        target,
        history::PROFILE,
        genesis_hash,
        history::rows,
        Limits::default(),
    )?;
    let read = |located: Option<_>| -> Result<Option<Vec<u8>>> {
        located.map(|located| log.read_record(&located)).transpose()
    };
    let floor = match read(log.latest(PRUNE))? {
        Some(bytes) => u64::from_be_bytes(bytes.try_into().map_err(|_| corrupt("floor"))?),
        None => 0,
    };
    let conflict = read(log.latest(CONFLICT))?;
    let mut tally = Tally::new();
    let mut records = (0u64, 0u64);
    let mut observations = std::collections::BTreeMap::new();
    log.for_each(|located, payload| {
        match located.kind {
            BODY => records.0 += 1,
            OBSERVATION => {
                let height = u64::from_be_bytes(payload[..8].try_into().expect("8 bytes"));
                observations.insert(height, payload[8..].to_vec());
                records.1 += 1;
            }
            _ => {}
        }
        Ok(())
    })?;
    let heights = std::iter::once(0).chain(floor.max(1)..);
    for height in heights {
        let Some(row) = log.row(height)? else { break };
        if row.kind != RowKind::Block {
            break;
        }
        let payload = log.read_row(&row, usize::MAX)?;
        let parts = history::split_body(&payload).ok_or_else(|| corrupt("body record"))?;
        let parsed: history::BodyRef =
            decode_exact(parts.reference).map_err(|_| corrupt("reference"))?;
        if parts.height != height || keccak256(frame(genesis_hash, parts.body)) != parsed.id {
            return Err(corrupt(format_args!("converted body {height}")));
        }
        check_certificate(parts.certificate, genesis_hash, height)?;
        tally.header(height, &[parts.reference, parts.certificate]);
    }
    for (height, certificate) in &observations {
        let row = log
            .row(*height)?
            .ok_or_else(|| corrupt("observation row"))?;
        if row.kind != RowKind::Observation
            || log.read_row(&row, usize::MAX)?[8..] != certificate[..]
        {
            return Err(corrupt(format_args!("converted observation {height}")));
        }
        tally.observation(*height, certificate);
    }
    let converted = tally.end(floor, &[], conflict.as_deref());
    if records != (converted.bodies, converted.observations) {
        return Err(corrupt(
            "the converted history holds records no height names",
        ));
    }
    Ok(converted)
}

/// What a run directory's `history.redb` or `headers.redb` is.
#[derive(Debug, PartialEq, Eq)]
enum Legacy {
    Absent,
    /// The marker of this version.
    Marker,
    /// Anything else: an earlier version's database.
    Database,
}

fn io(path: &Path) -> impl Fn(std::io::Error) -> Error + '_ {
    move |error| {
        ErrorCode::StorageUnavailable.caused_by(format_args!("{}: {error}", path.display()))
    }
}

fn classify(path: &Path) -> Result<Legacy> {
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Legacy::Absent),
        Err(error) => return Err(io(path)(error)),
    };
    let mut start = vec![0; MARKER.len()];
    let read = std::io::Read::read(&mut file, &mut start).map_err(io(path))?;
    Ok(if read == start.len() && start == MARKER {
        Legacy::Marker
    } else {
        Legacy::Database
    })
}

fn sync_dir(path: &Path) -> Result<()> {
    std::fs::File::open(path)
        .and_then(|dir| dir.sync_all())
        .map_err(io(path))
}

fn remove_dir(path: &Path) -> Result<()> {
    match std::fs::remove_dir_all(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(io(path)(error)),
        _ => Ok(()),
    }
}

/// Opens a store directory as a node opens it: an exclusive lock that a
/// running node holds.
pub fn media(dir: &Path, create: bool) -> Result<Arc<DiskMedia>> {
    DiskMedia::open(dir, create).map(Arc::new).map_err(|error| {
        if error.kind() == std::io::ErrorKind::WouldBlock {
            ErrorCode::StorageUnavailable.caused_by(format_args!(
                "{}: locked: a node is running on this run directory; stop it first",
                dir.display()
            ))
        } else {
            io(dir)(error)
        }
    })
}

/// Reads the 0.2.0-alpha.2 `history.redb` `source` (a snapshot's) into the
/// run directory `run_dir`, which has no history yet: built and verified in
/// `history.converting/`, synced, renamed to `history/`, and the marker
/// written. A cut install leaves `history.converting/`, which the next
/// start of a node removes; a run directory without `history/` has no
/// history.
pub fn convert_into(
    run_dir: &Path,
    genesis_hash: B256,
    source: &dyn VersionedStore,
) -> Result<Converted> {
    let started = Instant::now();
    let target = run_dir.join(HISTORY_DIR);
    let converting = run_dir.join(format!("{HISTORY_DIR}.converting"));
    if target.exists() {
        return Err(ErrorCode::InvalidRequest
            .caused_by(format_args!("{}: exists already", target.display())));
    }
    remove_dir(&converting)?;
    event(json!({"event": "history_convert", "stage": "converting"}));
    let converted = convert_history(source, genesis_hash, media(&converting, true)?)?;
    let verified = verify_history(genesis_hash, media(&converting, false)?)?;
    if verified
        != (Converted {
            orphans: verified.orphans,
            ..converted
        })
    {
        return Err(corrupt(format_args!(
            "{}: the converted history does not read back as the source ({} against {})",
            converting.display(),
            verified.json(),
            converted.json()
        )));
    }
    sync_dir(&converting)?;
    std::fs::rename(&converting, &target).map_err(io(&target))?;
    sync_dir(run_dir)?;
    write_marker(&run_dir.join(HISTORY_FILE), HISTORY_DIR)?;
    event(json!({
        "event": "history_convert", "stage": "converted",
        "converted": converted.json(), "seconds": started.elapsed().as_secs_f64(),
    }));
    Ok(converted)
}

fn event(fields: serde_json::Value) {
    let _ = writeln!(std::io::stderr().lock(), "{fields}");
}

/// Puts at `path` the text file that says where the store is, through a
/// synced temporary file and a rename.
fn write_marker(path: &Path, dir: &str) -> Result<()> {
    let mut text = MARKER.to_vec();
    text.extend_from_slice(
        format!(
            "written by arkiv-proposer {}: this run directory keeps its store in {dir}/. \
             This file is not a database; versions up to 0.2.0-alpha.2 cannot open the \
             directory.\n",
            env!("CARGO_PKG_VERSION")
        )
        .as_bytes(),
    );
    let temporary = path.with_extension("redb.marker");
    std::fs::File::create(&temporary)
        .and_then(|mut file| {
            file.write_all(&text)?;
            file.sync_all()
        })
        .map_err(io(&temporary))?;
    std::fs::rename(&temporary, path).map_err(io(path))?;
    sync_dir(path.parent().unwrap_or(Path::new(".")))
}

/// The refusal of a run directory of an earlier version, whose store is
/// `file`.
fn earlier_version(run_dir: &Path, file: &str, dir: &str) -> Error {
    ErrorCode::IdentityMismatch.caused_by(format_args!(
        "{}: this run directory is of arkiv-proposer 0.2.0-alpha.2 or earlier, which kept its \
         store in {file}; this version keeps it in {dir}/ and does not convert it. Start the \
         node on an empty run directory{}",
        run_dir.join(file).display(),
        if dir == HISTORY_DIR {
            ", or install it from a snapshot (arkiv-proposer snapshot install)"
        } else {
            ""
        }
    ))
}

/// Refuses the run directory of a producer or full node (`light` false)
/// or a light node of 0.2.0-alpha.2 or earlier, before anything in it is
/// opened.
pub fn refuse_earlier_version(run_dir: &Path, light: bool) -> Result<()> {
    let (file, dir) = if light {
        (HEADERS_FILE, HEADERS_DIR)
    } else {
        (HISTORY_FILE, HISTORY_DIR)
    };
    match classify(&run_dir.join(file))? {
        Legacy::Database => Err(earlier_version(run_dir, file, dir)),
        _ => Ok(()),
    }
}

/// Refuses a run directory of an earlier version; marks one of this
/// version. `file` is the earlier version's store, `dir` this version's.
fn claim(run_dir: &Path, file: &str, dir: &str) -> Result<()> {
    let legacy = run_dir.join(file);
    match classify(&legacy)? {
        Legacy::Database => Err(earlier_version(run_dir, file, dir)),
        Legacy::Marker => {
            remove_dir(&run_dir.join(format!("{dir}.converting")))?;
            Ok(())
        }
        // Before anything else is written: from here on no earlier version
        // starts on the directory.
        Legacy::Absent => {
            remove_dir(&run_dir.join(format!("{dir}.converting")))?;
            write_marker(&legacy, dir)
        }
    }
}

/// The history of the run directory `run_dir`; created when it has none
/// and `create` is set. Refuses a run directory of 0.2.0-alpha.2 or earlier.
pub fn history(run_dir: &Path, genesis_hash: B256, create: bool) -> Result<History> {
    let dir = run_dir.join(HISTORY_DIR);
    if !create && !dir.join(super::appendlog::CHECKPOINT_FILE).exists() {
        if classify(&run_dir.join(HISTORY_FILE))? == Legacy::Database {
            claim(run_dir, HISTORY_FILE, HISTORY_DIR)?;
        }
        return Err(ErrorCode::IdentityMismatch
            .caused_by(format_args!("{}: no history store", dir.display())));
    }
    claim(run_dir, HISTORY_FILE, HISTORY_DIR)?;
    let media: Arc<dyn Media> = media(&dir, true)?;
    if AppendLog::exists(media.as_ref())? {
        History::open(media, genesis_hash)
    } else {
        History::create(media, genesis_hash)
    }
}

/// The header catalog of the light node in `run_dir`; created from
/// `certificate` when it has none. Refuses a run directory of 0.2.0-alpha.2
/// or earlier.
pub fn headers(run_dir: &Path, genesis: SignedGenesis, certificate: SignedHeader) -> Result<Light> {
    claim(run_dir, HEADERS_FILE, HEADERS_DIR)?;
    let media: Arc<dyn Media> = media(&run_dir.join(HEADERS_DIR), true)?;
    if AppendLog::exists(media.as_ref())? {
        Light::open(media, &genesis)
    } else {
        Light::create(media, genesis, certificate)
    }
}

/// Writes `history` as a 0.2.0-alpha.2 `history.redb` (store format 3) at
/// the new path `path`, as a snapshot carries it: the genesis body, the
/// bodies from the floor up in height order (the body of entry `sequence`
/// at locator `sequence`), the observations of heights above the last
/// body, the floor. Returns the store head it was written with.
pub fn export_history(history: &History, path: &Path) -> Result<Head> {
    let genesis_hash = history.genesis_hash();
    let store = RedbStore::create(path, RedbConfig::default())?;
    let mut identity = genesis_hash.to_vec();
    identity.extend_from_slice(&store.database_id().0);
    let mut head = entry_head(genesis_hash, 0, &[0]);
    let mut batch = CommitBatch::new(None, head, FIRST_LOCATOR);
    batch
        .put_record(Table::Meta, HISTORY_PROFILE_KEY, HISTORY_PROFILE)
        .put_record(Table::Meta, HISTORY_ID_KEY, identity)
        .put_record(Table::Manifests, 0u64.to_be_bytes(), vec![0]);
    let commit = |store: &RedbStore, batch: &CommitBatch| match store.commit(batch) {
        CommitOutcome::Committed => Ok(()),
        CommitOutcome::NotCommitted(e) | CommitOutcome::Indeterminate(e) => Err(Error::from(e)),
    };
    commit(&store, &batch)?;
    let floor = history.pruned()?.height;
    let mut sequence = 0u64;
    let mut pending = CommitBatch::new(Some(head), head, FIRST_LOCATOR);
    let mut bytes = 0usize;
    let flush = |pending: &mut CommitBatch, head: &mut Head, next: Head| -> Result<()> {
        pending.new_head = next;
        commit(&store, pending)?;
        *head = next;
        *pending = CommitBatch::new(Some(next), next, pending.next_locator());
        Ok(())
    };
    let mut last_entry = vec![0];
    let mut last = 0;
    let heights = std::iter::once(0).chain(floor.max(1)..);
    for height in heights {
        let Some((indexed, body)) = history.read_height(height)? else {
            if height == 0 {
                return Err(corrupt("the history has no genesis body"));
            }
            break;
        };
        sequence += 1;
        let mut entry = vec![1];
        entry.extend_from_slice(&encode(&indexed.body));
        let mut row = encode(&indexed.body);
        row.extend_from_slice(&sequence.to_be_bytes());
        row.extend_from_slice(&encode(&indexed.certificate));
        bytes += body.len();
        let locator = pending.push_object(SpaceId::Host, frame(genesis_hash, &body));
        debug_assert_eq!(locator, sequence);
        pending
            .put_record(Table::Manifests, sequence.to_be_bytes(), entry.clone())
            .put_record(Table::Blocks, height.to_be_bytes(), row);
        last_entry = entry;
        last = height;
        if bytes >= EXPORT_BATCH {
            flush(
                &mut pending,
                &mut head,
                entry_head(genesis_hash, sequence, &last_entry),
            )?;
            bytes = 0;
        }
    }
    let log = history.log();
    let mut observations = Vec::new();
    log.for_each_located(|located| {
        if located.kind == OBSERVATION {
            observations.push(*located);
        }
        Ok(())
    })?;
    for located in observations {
        let payload = log.read_record(&located)?;
        let height = u64::from_be_bytes(payload[..8].try_into().expect("8 bytes"));
        let names = log.row(height)?.is_some_and(|row| {
            row.kind == RowKind::Observation
                && row.segment == located.segment
                && u64::from(row.offset)
                    == u64::from(located.offset) + super::appendlog::RECORD_HEADER
        });
        if !names || height <= last {
            continue;
        }
        let certificate = check_certificate(&payload[8..], genesis_hash, height)?;
        sequence += 1;
        let mut entry = vec![3];
        entry.extend_from_slice(&encode(&(height, certificate.header.hash())));
        pending
            .put_record(
                Table::Inclusions,
                height.to_be_bytes(),
                payload[8..].to_vec(),
            )
            .put_record(Table::Manifests, sequence.to_be_bytes(), entry.clone());
        last_entry = entry;
    }
    if floor > 0 {
        // Entry 1 is the genesis body; the bodies from the floor up follow.
        let mut position = floor.to_be_bytes().to_vec();
        position.extend_from_slice(&2u64.to_be_bytes());
        sequence += 1;
        let mut entry = vec![4];
        entry.extend_from_slice(&encode(&(floor, 2u64)));
        pending
            .put_record(Table::Meta, HISTORY_PRUNED_KEY, position)
            .put_record(Table::Manifests, sequence.to_be_bytes(), entry.clone());
        last_entry = entry;
    }
    if sequence > head.height {
        flush(
            &mut pending,
            &mut head,
            entry_head(genesis_hash, sequence, &last_entry),
        )?;
    }
    store.close()?;
    Ok(head)
}
