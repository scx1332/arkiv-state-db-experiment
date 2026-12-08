use super::*;
use std::path::{Path, PathBuf};

const PROFILE: [u8; 16] = *b"test-log\0\0\0\0\0\0\0\0";

fn identity() -> B256 {
    B256::repeat_byte(7)
}

/// Kind 1: a block row for the height in the first 8 bytes; kind 2: an
/// observation row; kind 3: no row.
fn rows(kind: u8, payload: &[u8]) -> Option<Vec<RowUpdate>> {
    let height = u64::from_be_bytes(payload.get(..8)?.try_into().ok()?);
    let row = |kind| {
        Some(vec![RowUpdate {
            height,
            start: 0,
            len: payload.len() as u32,
            kind,
        }])
    };
    match kind {
        1 => row(RowKind::Block),
        2 => row(RowKind::Observation),
        3 => Some(vec![]),
        _ => None,
    }
}

fn payload(height: u64, fill: u8, len: usize) -> Vec<u8> {
    let mut bytes = height.to_be_bytes().to_vec();
    bytes.resize(8 + len, fill);
    bytes
}

fn small() -> Limits {
    Limits {
        segment_bytes: 4096,
        runway_bytes: 1024,
        checkpoint_records: 8,
        checkpoint_bytes: 1 << 20,
        unsynced_bytes: 512,
        torn_bytes: 2048,
        max_payload: 1024,
    }
}

fn create(media: &Arc<dyn Media>, limits: Limits) -> AppendLog {
    AppendLog::create(media.clone(), PROFILE, identity(), rows, limits).unwrap()
}

fn open(media: &Arc<dyn Media>, limits: Limits) -> Result<AppendLog> {
    AppendLog::open(media.clone(), PROFILE, identity(), rows, limits)
}

fn read(log: &AppendLog, height: u64) -> Option<(RowKind, Vec<u8>)> {
    let row = log.row(height).unwrap()?;
    Some((row.kind, log.read_row(&row, usize::MAX).unwrap()))
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "arkiv-appendlog-{name}-{}-{}",
            std::process::id(),
            arkiv_db_storage::versioned::DatabaseId::random()
        ));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn disk(path: &Path) -> Arc<dyn Media> {
    Arc::new(DiskMedia::open(path, true).unwrap())
}

#[test]
fn crc32c_matches_the_standard_check_values() {
    assert_eq!(crc32c(0, b""), 0);
    assert_eq!(crc32c(0, b"123456789"), 0xE306_9283);
    let long: Vec<u8> = (0..1000u32).map(|i| (i * 7) as u8).collect();
    let (a, b) = long.split_at(333);
    assert_eq!(crc32c(crc32c(0, a), b), crc32c(0, &long));
    let bytewise = long.iter().fold(!0u32, |c, b| {
        CRC_TABLES[0][((c ^ u32::from(*b)) & 0xff) as usize] ^ (c >> 8)
    });
    assert_eq!(!bytewise, crc32c(0, &long));
}

#[test]
fn records_rows_and_segments_survive_reopen() {
    let media: Arc<dyn Media> = MemoryMedia::new();
    let mut log = create(&media, small());
    for height in 0..40 {
        log.append(1, &payload(height, height as u8, 100), true)
            .unwrap();
    }
    assert!(log.segments().len() > 1, "{:?}", log.segments());
    // Observations: only where a height has no row; a block replaces one.
    log.append(2, &payload(5, 0xee, 10), false).unwrap();
    log.append(2, &payload(50, 0xaa, 10), false).unwrap();
    log.append(2, &payload(50, 0xbb, 10), false).unwrap();
    assert_eq!(read(&log, 5).unwrap(), (RowKind::Block, payload(5, 5, 100)));
    assert_eq!(
        read(&log, 50).unwrap(),
        (RowKind::Observation, payload(50, 0xaa, 10))
    );
    log.append(1, &payload(50, 0xcc, 20), true).unwrap();
    assert_eq!(
        read(&log, 50).unwrap(),
        (RowKind::Block, payload(50, 0xcc, 20))
    );
    log.append(3, b"no rows: a prune floor", true).unwrap();
    let next = log.next_seq();
    let segments = log.segments();
    drop(log);
    let log = open(&media, small()).unwrap();
    assert_eq!(
        log.report().replayed,
        0,
        "a clean close leaves nothing to replay"
    );
    assert_eq!(log.next_seq(), next);
    assert_eq!(log.segments(), segments);
    for height in (0..40).filter(|h| *h != 50) {
        assert_eq!(
            read(&log, height).unwrap(),
            (RowKind::Block, payload(height, height as u8, 100))
        );
    }
    assert_eq!(
        read(&log, 50).unwrap(),
        (RowKind::Block, payload(50, 0xcc, 20))
    );
    assert!(read(&log, 41).is_none());
    let latest = log.latest(3).unwrap();
    assert_eq!(log.read_record(&latest).unwrap(), b"no rows: a prune floor");
    assert_eq!(log.last().unwrap().seq, next - 1);
}

#[test]
fn an_open_replays_only_the_records_after_the_checkpoint() {
    let media: Arc<dyn Media> = MemoryMedia::new();
    let mut limits = small();
    limits.segment_bytes = 1 << 20;
    limits.checkpoint_records = 1000;
    let mut log = create(&media, limits);
    for height in 0..20 {
        log.append(1, &payload(height, 1, 10), true).unwrap();
    }
    log.checkpoint().unwrap();
    for height in 20..25 {
        log.append(1, &payload(height, 2, 10), true).unwrap();
    }
    log.abandon();
    let log = open(&media, limits).unwrap();
    assert_eq!(
        log.report(),
        OpenReport {
            replayed: 5,
            cut_bytes: 0
        }
    );
    assert_eq!(read(&log, 24).unwrap().1, payload(24, 2, 10));
    drop(log);
    assert_eq!(open(&media, limits).unwrap().report().replayed, 0);
}

#[test]
fn unsynced_records_are_lost_by_a_power_cut_and_synced_ones_are_not() {
    let memory = MemoryMedia::new();
    let media: Arc<dyn Media> = memory.clone();
    let mut log = create(&media, small());
    log.append(1, &payload(1, 1, 10), true).unwrap();
    log.append(2, &payload(9, 9, 10), false).unwrap();
    assert!(log.unsynced());
    assert_eq!(read(&log, 9).unwrap().0, RowKind::Observation);
    log.abandon();
    memory.power_cut();
    let log = open(&media, small()).unwrap();
    assert!(read(&log, 1).is_some());
    assert!(read(&log, 9).is_none());
    // A later durable append makes an earlier unsynced one durable.
    let mut log = log;
    log.append(2, &payload(9, 9, 10), false).unwrap();
    log.append(1, &payload(2, 2, 10), true).unwrap();
    log.abandon();
    memory.power_cut();
    let log = open(&media, small()).unwrap();
    assert!(read(&log, 9).is_some() && read(&log, 2).is_some());
}

#[test]
fn failed_writes_and_syncs_fence_until_recovery_settles_the_tail() {
    let memory = MemoryMedia::new();
    let media: Arc<dyn Media> = memory.clone();
    let mut log = create(&media, small());
    log.append(1, &payload(1, 1, 10), true).unwrap();
    // The record write fails: maybe written, so uncertain.
    memory.fail_writes(1);
    assert_eq!(
        log.append(1, &payload(2, 2, 10), true).unwrap_err().code,
        ErrorCode::CommitUncertain
    );
    assert!(log.fenced());
    assert_eq!(
        log.append(1, &payload(2, 2, 10), true).unwrap_err().code,
        ErrorCode::CommitUncertain
    );
    assert_eq!(log.recover().unwrap(), None);
    log.append(1, &payload(2, 2, 10), true).unwrap();
    // The sync fails and the written bytes are gone.
    memory.fail_syncs(1, true);
    assert!(log.append(1, &payload(3, 3, 10), true).is_err());
    assert_eq!(log.recover().unwrap(), None);
    assert!(read(&log, 3).is_none());
    // The sync fails and the bytes stay readable: found, kept.
    memory.fail_syncs(1, false);
    assert!(log.append(1, &payload(3, 3, 10), true).is_err());
    let found = log.recover().unwrap().unwrap();
    assert_eq!(log.read_record(&found).unwrap(), payload(3, 3, 10));
    assert!(read(&log, 3).is_some());
    // A failed runway write writes nothing of the record.
    let mut runway = small();
    runway.runway_bytes = 64;
    drop(log);
    let mut log = open(&media, runway).unwrap();
    let mut height = 10;
    while log.tail + record_len(48) <= log.zeroed {
        log.append(1, &payload(height, 1, 40), true).unwrap();
        height += 1;
    }
    memory.fail_writes(1);
    assert_eq!(
        log.append(1, &payload(height, 1, 40), true)
            .unwrap_err()
            .code,
        ErrorCode::StorageUnavailable
    );
    assert!(!log.fenced());
    log.append(1, &payload(height, 1, 40), true).unwrap();
    drop(log);
    open(&media, small()).unwrap();
}

#[test]
fn another_profile_or_chain_is_refused_and_create_refuses_records_without_a_checkpoint() {
    let media: Arc<dyn Media> = MemoryMedia::new();
    let mut log = create(&media, small());
    log.append(1, &payload(1, 1, 10), true).unwrap();
    drop(log);
    for (profile, id) in [
        (*b"other-log\0\0\0\0\0\0\0", identity()),
        (PROFILE, B256::repeat_byte(8)),
    ] {
        let refused = AppendLog::open(media.clone(), profile, id, rows, small());
        assert_eq!(refused.err().unwrap().code, ErrorCode::IdentityMismatch);
    }
    assert_eq!(
        AppendLog::create(media.clone(), PROFILE, identity(), rows, small())
            .err()
            .unwrap()
            .code,
        ErrorCode::InvalidRequest
    );
    media.remove(CHECKPOINT_FILE).unwrap();
    assert!(!AppendLog::exists(media.as_ref()).unwrap());
    assert_eq!(
        AppendLog::create(media.clone(), PROFILE, identity(), rows, small())
            .err()
            .unwrap()
            .code,
        ErrorCode::StorageCorrupt
    );
}

#[test]
fn the_oldest_segment_is_deleted_and_its_rows_read_as_absent() {
    let media: Arc<dyn Media> = MemoryMedia::new();
    let mut log = create(&media, small());
    for height in 0..60 {
        log.append(1, &payload(height, 1, 100), true).unwrap();
    }
    let (first, info) = log.segments()[0];
    let max = info.max_block.unwrap();
    assert!(read(&log, max).is_some());
    log.drop_oldest(max + 1).unwrap();
    assert!(read(&log, max).is_none() && read(&log, 0).is_none());
    assert!(read(&log, max + 1).is_some());
    assert!(media.len(&segment_name(first)).unwrap().is_none());
    drop(log);
    let log = open(&media, small()).unwrap();
    assert_eq!(log.segments()[0].0, first + 1);
    assert!(read(&log, max).is_none() && read(&log, 59).is_some());
    // A crash between the checkpoint and the removal leaves the file: the
    // next open removes it.
    drop(log);
    media
        .write_at(&segment_name(first), 0, b"left over")
        .unwrap();
    open(&media, small()).unwrap();
    assert!(media.len(&segment_name(first)).unwrap().is_none());
}

#[test]
fn an_interrupted_rotation_leaves_a_segment_without_header_that_open_removes() {
    let media: Arc<dyn Media> = MemoryMedia::new();
    let mut log = create(&media, small());
    for height in 0..10 {
        log.append(1, &payload(height, 1, 100), true).unwrap();
    }
    let last = log.segments().last().unwrap().0;
    log.abandon();
    media
        .write_at(&segment_name(last + 1), 0, &[0; 30])
        .unwrap();
    let log = open(&media, small()).unwrap();
    assert_eq!(log.segments().last().unwrap().0, last);
    assert!(media.len(&segment_name(last + 1)).unwrap().is_none());
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        if entry.file_name() != LOCK_FILE {
            std::fs::copy(entry.path(), to.join(entry.file_name())).unwrap();
        }
    }
}

/// Every byte offset of the last records: the segment cut there (a process
/// killed in a write), or zeroed from there (a power cut that kept the
/// file's length). Each reopens with every record before the cut, none
/// from it on, and takes new records.
#[test]
fn a_log_cut_at_every_byte_of_its_last_records_reopens_at_the_record_before() {
    let dir = TempDir::new("cut");
    let source = dir.0.join("source");
    let limits = Limits {
        segment_bytes: 1 << 20,
        ..small()
    };
    let mut ends = vec![];
    {
        let media = disk(&source);
        let mut log = create(&media, limits);
        // Three synced records, then three that a crash can leave torn:
        // written, not synced, their rows not in the index files.
        for height in 0..6 {
            let located = log
                .append(
                    1,
                    &payload(height, height as u8, 50 + height as usize * 7),
                    height < 3,
                )
                .unwrap();
            let start = u64::from(located.offset);
            // Zeros after the payload leave a record whole (its padding is
            // zero); a cut must keep the padding too.
            ends.push((
                start + RECORD_HEADER + u64::from(located.len),
                start + located.record_bytes(),
            ));
        }
        assert!(log.unsynced());
        log.abandon();
    }
    let segment = segment_name(1);
    let full = std::fs::read(source.join(&segment)).unwrap();
    let first_cut = ends[3].1 as usize;
    for cut in first_cut..=ends[5].1 as usize {
        for zeroed in [false, true] {
            let case = dir.0.join(format!("case-{cut}-{zeroed}"));
            copy_dir(&source, &case);
            let mut bytes = full.clone();
            if zeroed {
                bytes[cut..].fill(0);
            } else {
                bytes.truncate(cut);
            }
            std::fs::write(case.join(&segment), &bytes).unwrap();
            let complete = ends
                .iter()
                .filter(|(data, padded)| (if zeroed { *data } else { *padded }) as usize <= cut)
                .count() as u64;
            let media = disk(&case);
            let mut log = open(&media, limits).unwrap();
            assert_eq!(log.next_seq(), complete + 1, "cut at {cut}");
            for height in 0..6 {
                assert_eq!(
                    read(&log, height).is_some(),
                    height < complete,
                    "cut at {cut}"
                );
            }
            log.append(1, &payload(9, 9, 33), true).unwrap();
            drop(log);
            let log = open(&media, limits).unwrap();
            assert_eq!(read(&log, 9).unwrap().1, payload(9, 9, 33));
            assert_eq!(log.report().replayed, 0);
            drop(log);
            drop(media);
            std::fs::remove_dir_all(&case).unwrap();
        }
    }
}

/// A damaged record followed, further than any torn tail reaches, by valid
/// ones is synced data: the open refuses and cuts nothing.
#[test]
fn damage_before_later_synced_records_refuses_the_open() {
    let memory = MemoryMedia::new();
    let media: Arc<dyn Media> = memory.clone();
    let limits = Limits {
        segment_bytes: 1 << 20,
        checkpoint_records: 1000,
        torn_bytes: 512,
        ..small()
    };
    let mut log = create(&media, limits);
    let mut located = vec![];
    for height in 0..40 {
        located.push(log.append(1, &payload(height, 1, 100), true).unwrap());
    }
    log.abandon();
    let name = segment_name(1);
    let mut bytes = memory.contents(&name).unwrap();
    // Near the end: a torn tail, cut.
    let near = located[38].offset as usize + 30;
    let mut cut = bytes.clone();
    cut[near] ^= 1;
    memory.replace(&name, cut);
    let log = open(&media, limits).unwrap();
    assert_eq!(log.next_seq(), 39);
    drop(log);
    // Far from the end: refused, and nothing changed.
    let log = create_again(&memory, limits, &mut bytes);
    log.abandon();
    let far = located[3].offset as usize + 30;
    bytes[far] ^= 1;
    memory.replace(&name, bytes.clone());
    assert_eq!(
        open(&media, limits).err().unwrap().code,
        ErrorCode::StorageCorrupt
    );
    assert_eq!(memory.contents(&name).unwrap(), bytes);
}

/// The original 40 records again, as a fresh log abandoned before its
/// checkpoint covers them.
fn create_again(memory: &Arc<MemoryMedia>, limits: Limits, bytes: &mut Vec<u8>) -> AppendLog {
    let media: Arc<dyn Media> = memory.clone();
    for name in media.list().unwrap() {
        media.remove(&name).unwrap();
    }
    let mut log = create(&media, limits);
    for height in 0..40 {
        log.append(1, &payload(height, 1, 100), true).unwrap();
    }
    *bytes = memory.contents(&segment_name(1)).unwrap();
    log
}

#[test]
fn a_second_handle_on_a_directory_is_refused() {
    let dir = TempDir::new("lock");
    let first = DiskMedia::open(&dir.0, true).unwrap();
    assert_eq!(
        DiskMedia::open(&dir.0, true).err().unwrap().kind(),
        std::io::ErrorKind::WouldBlock
    );
    drop(first);
    DiskMedia::open(&dir.0, true).unwrap();
}

/// Open time does not depend on the number of records: millions of them,
/// then an open after a clean close and after a kill. `cargo test
/// --release -p arkiv-node --lib -- --ignored open_time --nocapture`.
#[test]
#[ignore = "writes a few hundred MiB; a measurement"]
fn open_time_of_millions_of_records() {
    let count: u64 = std::env::var("ARKIV_LOG_RECORDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(5_000_000);
    let dir = TempDir::new("open-time");
    let media = disk(&dir.0);
    let limits = Limits::default();
    let started = std::time::Instant::now();
    let mut log = create(&media, limits);
    for height in 0..count {
        // A header-sized record, as a light node's.
        log.append(
            1,
            &payload(height, height as u8, 257),
            height % 4096 == 4095,
        )
        .unwrap();
    }
    log.sync().unwrap();
    let written = started.elapsed();
    let checkpoints = log.stats().checkpoints.load(Ordering::Relaxed);
    let (apparent, _) = media.usage().unwrap();
    drop(log);
    drop(media);
    let reopen = |kill_after: Option<u64>| {
        let media = disk(&dir.0);
        let started = std::time::Instant::now();
        let mut log = open(&media, limits).unwrap();
        let opened = started.elapsed();
        let replayed = log.report().replayed;
        for height in [0, count / 2, count - 1] {
            assert_eq!(
                read(&log, height).unwrap().1,
                payload(height, height as u8, 257)
            );
        }
        if let Some(extra) = kill_after {
            for height in count..count + extra {
                log.append(1, &payload(height, 1, 257), true).unwrap();
            }
            log.abandon();
        }
        (opened, replayed)
    };
    let clean = reopen(Some(4000));
    let killed = reopen(None);
    eprintln!(
        "{count} records, {:.1} MiB in {:.1} s ({checkpoints} checkpoints); open after a \
         clean close {:.1} ms ({} replayed), after a kill {:.1} ms ({} replayed)",
        apparent as f64 / (1 << 20) as f64,
        written.as_secs_f64(),
        clean.0.as_secs_f64() * 1000.0,
        clean.1,
        killed.0.as_secs_f64() * 1000.0,
        killed.1,
    );
    assert_eq!(clean.1, 0);
    assert_eq!(killed.1, 4000 % limits.checkpoint_records);
}
