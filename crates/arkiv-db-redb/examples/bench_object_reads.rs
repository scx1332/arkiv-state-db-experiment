//! Object-read benchmark for the redb store: what one
//! [`ObjectReader::read_object_bounded`] call costs, and where the time goes.
//!
//! Three subcommands, all on one store file in `--dir`:
//!
//! - `generate`: builds `objects.redb` through the store API
//!   ([`VersionedStore::stage_objects`]) with `--gib` GiB of objects in one
//!   namespace table under consecutive locators, with a size mix like the
//!   node's (about 20% 40-byte extension nodes, 55% 300-600-byte branches
//!   and buckets, 20% 1-4 KB rows, 4.5% 4-16 KB and 0.5% 16-100 KB), and
//!   writes their locators, keccak ids and sizes to `ids.bin` (the id is
//!   what a reader checks the bytes against); it stops early once the file
//!   reaches
//!   `--max-file-gib`. It ends with one empty block commit, so the file has
//!   a head the writer of `read` can build on.
//! - `read`: opens the store with `--cache-mib` MiB of page cache and reads
//!   random generated objects through `read_object_bounded` from
//!   `--threads` threads for `--seconds` (after `--warmup`), optionally
//!   beside a writer (`--writer`) that commits a block of `--block-objects`
//!   new objects every `--block-ms` milliseconds, non-durably like the node
//!   (`durable_every` 64). With `--session N` each reader begins a read
//!   session ([`arkiv_db_storage::session`]) every `N` object reads, as a
//!   detached read of `N` object loads would. `--trace` arms a read trace
//!   on each reader to count what redb writes on reader threads.
//! - `steps`: opens the same file as a plain redb database (same cache size,
//!   same counting backend) and times each step of one object read the way
//!   the store makes it: `begin_read`, the table name, `open_table`, the
//!   B-tree lookup (`get`), the value copy, the keccak (the reader's check
//!   of the bytes against the id its parent names), dropping the table
//!   and the transaction. `--reuse N` keeps one transaction and table for
//!   `N` reads instead.
//!
//! - `engine-build` and `engine-read`: the same through the engine. The first
//!   builds `engine.redb`, a durable engine state of `--records` records
//!   (four attributes and a 200-3,000-byte field each, 1,000 creates per
//!   block); the second opens it with `--cache-mib` MiB of page cache and
//!   `--node-cache-mib` MiB of decoded-node cache and runs `try_get_record`
//!   of random records on the head snapshot from `--threads` threads, a read
//!   session around every `--session` of them, and reports time per record
//!   read and the object reads (decoded-node cache misses) per record read.
//!
//! Per thread, `/proc/thread-self/schedstat` splits wall time into CPU time,
//! run-queue wait and the rest (blocked: lock waits and I/O).
//!
//! The last line is machine-readable:
//!
//! ```text
//! RESULT cmd=read threads=8 cache_mib=8 writer=1 session=0 reads=... ns_per_read=... ...
//! ```
//!
//! ```sh
//! cargo run --release -p arkiv-db-redb --example bench_object_reads -- \
//!     generate --dir /path/to/bench --gib 8
//! cargo run --release -p arkiv-db-redb --example bench_object_reads -- \
//!     read --dir /path/to/bench --threads 8 --cache-mib 8 --writer --seconds 20
//! ```

use std::{
    fs::{File, OpenOptions},
    io::{BufReader, BufWriter, Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Barrier,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use alloy_primitives::keccak256;
use arkiv_db::durable::{DurableEngine, EngineGenesis, Initialization, Options, Publication};
use arkiv_db::{
    Budget, Cell, CellName, Effect, NamespaceId, NamespaceName, OwnerId, PriceSchedule, Projection,
    RecordKey, Value, WriteOp,
};
use arkiv_db_redb::{CountingBackend, IoProbe, RedbConfig, RedbStore};
use arkiv_db_storage::versioned::{
    CommitBatch, CommitOutcome, Head, Locator, ObjectId, ObjectReader, SpaceId, StatsRecorder,
    VersionedStore,
};
use redb::{Builder, ReadableDatabase, TableDefinition, backends::FileBackend};

type Res<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const SPACE: SpaceId = SpaceId::Namespace(1);
const STORE: &str = "objects.redb";
const IDS: &str = "ids.bin";
/// Size classes reported separately: upper bounds in bytes.
const CLASSES: [(&str, usize); 5] = [
    ("ext<=64", 64),
    ("node<=600", 600),
    ("row<=4K", 4096),
    ("big<=16K", 16384),
    ("huge", usize::MAX),
];

#[derive(Clone, Debug)]
struct Args {
    cmd: String,
    dir: PathBuf,
    gib: f64,
    max_file_gib: f64,
    seed: u64,
    batch_mib: usize,
    threads: usize,
    seconds: f64,
    warmup: f64,
    cache_mib: usize,
    writer: bool,
    block_objects: usize,
    block_ms: u64,
    session: usize,
    reuse: usize,
    reads: u64,
    trace: bool,
    records: u64,
    node_cache_mib: usize,
}

fn parse_args() -> Res<Args> {
    let mut it = std::env::args().skip(1);
    let cmd = it
        .next()
        .ok_or("usage: bench_object_reads generate|read|steps [options]")?;
    let mut args = Args {
        cmd,
        dir: PathBuf::from("bench-store"),
        gib: 8.0,
        max_file_gib: 10.5,
        seed: 1,
        batch_mib: 256,
        threads: 1,
        seconds: 20.0,
        warmup: 5.0,
        cache_mib: 8,
        writer: false,
        block_objects: 300,
        block_ms: 250,
        session: 0,
        reuse: 1,
        reads: 200_000,
        trace: false,
        records: 300_000,
        node_cache_mib: 8,
    };
    while let Some(flag) = it.next() {
        let mut value = || it.next().ok_or_else(|| format!("{flag} needs a value"));
        match flag.as_str() {
            "--dir" => args.dir = PathBuf::from(value()?),
            "--gib" => args.gib = value()?.parse()?,
            "--max-file-gib" => args.max_file_gib = value()?.parse()?,
            "--seed" => args.seed = value()?.parse()?,
            "--batch-mib" => args.batch_mib = value()?.parse()?,
            "--threads" => args.threads = value()?.parse()?,
            "--seconds" => args.seconds = value()?.parse()?,
            "--warmup" => args.warmup = value()?.parse()?,
            "--cache-mib" => args.cache_mib = value()?.parse()?,
            "--writer" => args.writer = true,
            "--block-objects" => args.block_objects = value()?.parse()?,
            "--block-ms" => args.block_ms = value()?.parse()?,
            "--session" => args.session = value()?.parse()?,
            "--reuse" => args.reuse = value()?.parse::<usize>()?.max(1),
            "--reads" => args.reads = value()?.parse()?,
            "--trace" => args.trace = true,
            "--records" => args.records = value()?.parse()?,
            "--node-cache-mib" => args.node_cache_mib = value()?.parse()?,
            other => return Err(format!("unknown argument {other}").into()),
        }
    }
    if args.threads == 0 {
        return Err("--threads must be > 0".into());
    }
    Ok(args)
}

/// xorshift64*: deterministic, dependency-free.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
    }

    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, n: u64) -> u64 {
        if n == 0 { 0 } else { self.next() % n }
    }

    fn between(&mut self, low: usize, high: usize) -> usize {
        low + self.below((high - low + 1) as u64) as usize
    }

    fn fill(&mut self, bytes: &mut [u8]) {
        for chunk in bytes.chunks_mut(8) {
            let word = self.next().to_le_bytes();
            chunk.copy_from_slice(&word[..chunk.len()]);
        }
    }
}

/// One object size from the mix described in the module documentation.
fn object_size(rng: &mut Rng) -> usize {
    match rng.below(1000) {
        0..200 => rng.between(36, 44),
        200..750 => rng.between(300, 600),
        750..950 => rng.between(1000, 4000),
        950..995 => rng.between(4001, 16_000),
        _ => rng.between(16_001, 100_000),
    }
}

fn object(rng: &mut Rng) -> (ObjectId, Vec<u8>) {
    let mut bytes = vec![0; object_size(rng)];
    rng.fill(&mut bytes);
    (keccak256(&bytes).0, bytes)
}

fn class(len: usize) -> usize {
    CLASSES
        .iter()
        .position(|(_, bound)| len <= *bound)
        .unwrap_or(CLASSES.len() - 1)
}

fn generate(args: &Args) -> Res<()> {
    std::fs::create_dir_all(&args.dir)?;
    let path = args.dir.join(STORE);
    if path.exists() {
        return Err(format!("{} exists", path.display()).into());
    }
    let config = RedbConfig {
        cache_size: 2 << 30,
        ..RedbConfig::default()
    };
    let store = RedbStore::create(&path, config)?;
    // Every id in `ids.bin` is committed, also when generation stops early.
    let mut ids = BufWriter::new(File::create(args.dir.join(IDS))?);
    let max_file = (args.max_file_gib * f64::from(1u32 << 30)) as u64;
    let target = (args.gib * f64::from(1u32 << 30)) as u64;
    let batch_bytes = (args.batch_mib as u64) << 20;
    let mut rng = Rng::new(args.seed);
    let (mut total, mut count) = (0u64, 0u64);
    let started = Instant::now();
    while total < target && std::fs::metadata(&path)?.len() < max_file {
        let first = store.next_locator()?;
        let mut batch = Vec::new();
        let mut hashes = Vec::new();
        let mut bytes = 0u64;
        while bytes < batch_bytes && total + bytes < target {
            let (id, value) = object(&mut rng);
            bytes += value.len() as u64;
            batch.push((SPACE, first + batch.len() as u64, value));
            hashes.push(id);
        }
        match store.stage_objects(first, &batch) {
            CommitOutcome::Committed => {}
            other => return Err(format!("staging failed: {other:?}").into()),
        }
        for ((_, locator, value), id) in batch.iter().zip(&hashes) {
            ids.write_all(&locator.to_le_bytes())?;
            ids.write_all(id)?;
            ids.write_all(&(value.len() as u32).to_le_bytes())?;
        }
        ids.flush()?;
        total += bytes;
        count += batch.len() as u64;
        eprintln!(
            "generated {count} objects, {:.2} GiB, {:.0} s",
            total as f64 / f64::from(1u32 << 30),
            started.elapsed().as_secs_f64()
        );
    }
    first_head(&store)?;
    report_layout(&store, &path)?;
    store.close()?;
    println!(
        "RESULT cmd=generate objects={count} logical_bytes={total} seconds={:.0}",
        started.elapsed().as_secs_f64()
    );
    Ok(())
}

/// Commits the empty first block (height 0) unless the store has a head:
/// staging needs a store without one, the writer of `read` one to build on.
fn first_head(store: &RedbStore) -> Res<Head> {
    if let Some(head) = store.head()? {
        return Ok(head);
    }
    let head = Head {
        height: 0,
        hash: [0x11; 32],
    };
    match store.commit(&CommitBatch::new(None, head, store.next_locator()?)) {
        CommitOutcome::Committed => Ok(head),
        other => Err(format!("head commit failed: {other:?}").into()),
    }
}

fn report_layout(store: &RedbStore, path: &Path) -> Res<()> {
    let layout = store.layout(&[SPACE])?;
    let table = layout.spaces.get(&SPACE).copied().unwrap_or_default();
    println!(
        "layout: file_bytes={} directory_height={} tables={} table_height={} leaf_pages={} \
         branch_pages={} entries={} stored_bytes={}",
        std::fs::metadata(path)?.len(),
        layout.directory_height,
        layout.tables,
        table.height,
        table.leaf_pages,
        table.branch_pages,
        table.entries,
        table.stored_bytes
    );
    Ok(())
}

/// One generated object: its locator, id and length.
type Generated = (Locator, ObjectId, u32);

fn load_ids(dir: &Path) -> Res<Vec<Generated>> {
    let mut input = BufReader::new(File::open(dir.join(IDS))?);
    let mut ids = Vec::new();
    let mut record = [0u8; 44];
    loop {
        match input.read_exact(&mut record) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(error) => return Err(error.into()),
        }
        let locator = u64::from_le_bytes(record[..8].try_into()?);
        let mut id = [0u8; 32];
        id.copy_from_slice(&record[8..40]);
        let len = u32::from_le_bytes(record[40..].try_into()?);
        ids.push((locator, id, len));
    }
    if ids.is_empty() {
        return Err("no ids".into());
    }
    Ok(ids)
}

/// This thread's `/proc/thread-self/schedstat`: time on the CPU and time
/// waiting on a run queue, nanoseconds.
fn schedstat() -> (u64, u64) {
    let text = std::fs::read_to_string("/proc/thread-self/schedstat").unwrap_or_default();
    let mut fields = text
        .split_whitespace()
        .map(|f| f.parse::<u64>().unwrap_or(0));
    (fields.next().unwrap_or(0), fields.next().unwrap_or(0))
}

/// Latency histogram: power-of-two buckets of nanoseconds, 1/4 steps.
#[derive(Clone)]
struct Histogram([u64; 160]);

impl Histogram {
    fn new() -> Self {
        Self([0; 160])
    }

    fn bucket(ns: u64) -> usize {
        let ns = ns.max(1);
        let log = 63 - u64::from(ns.leading_zeros());
        let frac = if log >= 2 { (ns >> (log - 2)) & 3 } else { 0 };
        ((log * 4 + frac) as usize).min(159)
    }

    fn lower(bucket: usize) -> u64 {
        let log = (bucket / 4) as u32;
        let frac = (bucket % 4) as u64;
        if log >= 2 {
            (1u64 << log) + (frac << (log - 2))
        } else {
            1u64 << log
        }
    }

    fn add(&mut self, ns: u64) {
        self.0[Self::bucket(ns)] += 1;
    }

    fn merge(&mut self, other: &Self) {
        for (a, b) in self.0.iter_mut().zip(other.0.iter()) {
            *a += b;
        }
    }

    fn quantile(&self, q: f64) -> u64 {
        let total: u64 = self.0.iter().sum();
        let target = (total as f64 * q).ceil() as u64;
        let mut seen = 0;
        for (bucket, count) in self.0.iter().enumerate() {
            seen += count;
            if seen >= target.max(1) {
                return Self::lower(bucket);
            }
        }
        0
    }
}

#[derive(Clone)]
struct ThreadResult {
    reads: u64,
    ns: u64,
    by_class: [(u64, u64); CLASSES.len()],
    histogram: Histogram,
    cpu_ns: u64,
    queue_ns: u64,
    wall_ns: u64,
    missing: u64,
    /// With `--trace`: backend writes made on this thread (redb writing out
    /// pages a non-durable commit left buffered, on a page-cache miss),
    /// their time, and the read transactions its object reads began.
    writes: u64,
    write_ns: u64,
    transactions: u64,
}

fn read(args: &Args) -> Res<()> {
    let ids = Arc::new(load_ids(&args.dir)?);
    let path = args.dir.join(STORE);
    let config = RedbConfig {
        cache_size: args.cache_mib << 20,
        durable_every: 64,
        ..RedbConfig::default()
    };
    let store = Arc::new(RedbStore::open(&path, config)?);
    let stop = Arc::new(AtomicBool::new(false));
    let measuring = Arc::new(AtomicBool::new(false));
    let blocks = Arc::new(AtomicU64::new(0));
    let writer = args.writer.then(|| {
        let (store, stop, blocks, args) =
            (store.clone(), stop.clone(), blocks.clone(), args.clone());
        std::thread::spawn(move || write_blocks(&store, &stop, &blocks, &args))
    });
    let barrier = Arc::new(Barrier::new(args.threads + 1));
    let mut readers = Vec::new();
    for t in 0..args.threads {
        let (store, ids, stop, measuring, barrier) = (
            store.clone(),
            ids.clone(),
            stop.clone(),
            measuring.clone(),
            barrier.clone(),
        );
        let (session, traced) = (args.session, args.trace);
        let seed = args.seed ^ (0x5151 * (t as u64 + 1));
        readers.push(std::thread::spawn(move || {
            read_loop(
                &store, &ids, &stop, &measuring, &barrier, session, traced, seed,
            )
        }));
    }
    barrier.wait();
    std::thread::sleep(Duration::from_secs_f64(args.warmup));
    let backend_before = store.probe().stats();
    let pread_before = store.probe().operation_timings()[0];
    let blocks_before = blocks.load(Ordering::Relaxed);
    measuring.store(true, Ordering::Release);
    let started = Instant::now();
    std::thread::sleep(Duration::from_secs_f64(args.seconds));
    measuring.store(false, Ordering::Release);
    let elapsed = started.elapsed();
    let backend = store.probe().stats().since(&backend_before);
    let blocks_done = blocks.load(Ordering::Relaxed) - blocks_before;
    stop.store(true, Ordering::Release);
    let mut results = Vec::new();
    for reader in readers {
        results.push(reader.join().map_err(|_| "reader panicked")??);
    }
    if let Some(writer) = writer {
        writer.join().map_err(|_| "writer panicked")??;
    }
    let mut total = ThreadResult {
        reads: 0,
        ns: 0,
        by_class: [(0, 0); CLASSES.len()],
        histogram: Histogram::new(),
        cpu_ns: 0,
        queue_ns: 0,
        wall_ns: 0,
        missing: 0,
        writes: 0,
        write_ns: 0,
        transactions: 0,
    };
    for r in &results {
        total.reads += r.reads;
        total.ns += r.ns;
        total.cpu_ns += r.cpu_ns;
        total.queue_ns += r.queue_ns;
        total.wall_ns += r.wall_ns;
        total.missing += r.missing;
        total.writes += r.writes;
        total.write_ns += r.write_ns;
        total.transactions += r.transactions;
        total.histogram.merge(&r.histogram);
        for (a, b) in total.by_class.iter_mut().zip(r.by_class.iter()) {
            a.0 += b.0;
            a.1 += b.1;
        }
    }
    let reads = total.reads.max(1);
    let per = |ns: u64| ns as f64 / reads as f64;
    println!(
        "threads={} cache_mib={} writer={} session={} seconds={:.1} reads={} reads_per_s={:.0} \
         blocks={}",
        args.threads,
        args.cache_mib,
        u8::from(args.writer),
        args.session,
        elapsed.as_secs_f64(),
        total.reads,
        total.reads as f64 / elapsed.as_secs_f64(),
        blocks_done
    );
    println!(
        "  per read: wall {:.0} ns (in-call {:.0} ns, p50 {} p90 {} p99 {}), cpu {:.0} ns, \
         run-queue {:.0} ns, other (blocked) {:.0} ns",
        per(total.wall_ns),
        per(total.ns),
        total.histogram.quantile(0.5),
        total.histogram.quantile(0.9),
        total.histogram.quantile(0.99),
        per(total.cpu_ns),
        per(total.queue_ns),
        per(total.wall_ns.saturating_sub(total.cpu_ns + total.queue_ns))
    );
    let pread = store.probe().operation_timings()[0];
    let pread_ns = pread.total_nanoseconds - pread_before.total_nanoseconds;
    let preads = (pread.count - pread_before.count).max(1);
    println!(
        "  backend: {:.2} file reads/read, {:.0} bytes/read, {:.0} ns pread/read ({:.0} ns each); \
         {} writes ({} bytes)",
        backend.reads as f64 / reads as f64,
        backend.read_bytes as f64 / reads as f64,
        pread_ns as f64 / reads as f64,
        pread_ns as f64 / preads as f64,
        backend.writes,
        backend.write_bytes
    );
    if args.trace {
        println!(
            "  reader threads: {:.3} backend writes/read ({:.0} ns/read), {:.3} read transactions/read",
            total.writes as f64 / reads as f64,
            per(total.write_ns),
            total.transactions as f64 / reads as f64
        );
    }
    for (i, (name, _)) in CLASSES.iter().enumerate() {
        let (n, ns) = total.by_class[i];
        if n > 0 {
            println!(
                "  {name:>10}: {n:>9} reads, {:>8.0} ns/read",
                ns as f64 / n as f64
            );
        }
    }
    let class_ns: Vec<String> = total
        .by_class
        .iter()
        .map(|(n, ns)| format!("{:.0}", *ns as f64 / (*n).max(1) as f64))
        .collect();
    println!(
        "RESULT cmd=read threads={} cache_mib={} writer={} session={} reads={} ns_per_read={:.0} \
         wall_ns={:.0} cpu_ns={:.0} queue_ns={:.0} p50={} p99={} file_reads={:.2} pread_ns={:.0} \
         class_ns={} missing={}",
        args.threads,
        args.cache_mib,
        u8::from(args.writer),
        args.session,
        total.reads,
        per(total.ns),
        per(total.wall_ns),
        per(total.cpu_ns),
        per(total.queue_ns),
        total.histogram.quantile(0.5),
        total.histogram.quantile(0.99),
        backend.reads as f64 / reads as f64,
        pread_ns as f64 / reads as f64,
        class_ns.join(","),
        total.missing
    );
    store.close()?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn read_loop(
    store: &RedbStore,
    ids: &[Generated],
    stop: &AtomicBool,
    measuring: &AtomicBool,
    barrier: &Barrier,
    session: usize,
    traced: bool,
    seed: u64,
) -> Res<ThreadResult> {
    let mut rng = Rng::new(seed);
    let mut result = ThreadResult {
        reads: 0,
        ns: 0,
        by_class: [(0, 0); CLASSES.len()],
        histogram: Histogram::new(),
        cpu_ns: 0,
        queue_ns: 0,
        wall_ns: 0,
        missing: 0,
        writes: 0,
        write_ns: 0,
        transactions: 0,
    };
    // The open session and the reads it made (`--session N`).
    let mut open: Option<(arkiv_db_storage::session::Session, usize)> = None;
    barrier.wait();
    let mut was_measuring = false;
    let mut measured_since: Option<(Instant, (u64, u64))> = None;
    let mut armed: Option<arkiv_db_storage::trace::Armed> = None;
    loop {
        let stopping = stop.load(Ordering::Acquire);
        let now_measuring = measuring.load(Ordering::Acquire) && !stopping;
        if now_measuring != was_measuring {
            if now_measuring {
                measured_since = Some((Instant::now(), schedstat()));
                armed = traced.then(|| arkiv_db_storage::trace::arm(0));
            } else if let Some((at, (cpu, queue))) = measured_since.take() {
                let (cpu_now, queue_now) = schedstat();
                result.wall_ns = at.elapsed().as_nanos() as u64;
                result.cpu_ns = cpu_now - cpu;
                result.queue_ns = queue_now - queue;
                if let Some(trace) = armed.take().map(arkiv_db_storage::trace::Armed::finish) {
                    result.writes = trace.backend().writes;
                    result.write_ns = trace.backend().write_ns;
                    result.transactions = trace.store().object_transactions;
                }
            }
            was_measuring = now_measuring;
        }
        if stopping {
            break;
        }
        if session > 0 {
            match &mut open {
                Some((_, reads)) if *reads < session => *reads += 1,
                _ => {
                    // The old session ends before the new one begins.
                    drop(open.take());
                    open = Some((arkiv_db_storage::session::begin(), 1));
                }
            }
        }
        let (locator, _, len) = ids[rng.below(ids.len() as u64) as usize];
        let started = Instant::now();
        let found = store.read_object_bounded(SPACE, locator, usize::MAX)?;
        let ns = started.elapsed().as_nanos() as u64;
        if now_measuring {
            result.reads += 1;
            result.ns += ns;
            result.histogram.add(ns);
            let c = class(len as usize);
            result.by_class[c].0 += 1;
            result.by_class[c].1 += ns;
            if found.is_none() {
                result.missing += 1;
            }
        }
    }
    Ok(result)
}

/// Commits a block of new objects every `block_ms`, as the node's import
/// does: a head that advances, objects put if absent, non-durably except
/// every 64th commit (the store's `durable_every`).
fn write_blocks(store: &RedbStore, stop: &AtomicBool, blocks: &AtomicU64, args: &Args) -> Res<()> {
    let mut head = first_head(store)?;
    let mut rng = Rng::new(args.seed ^ 0xb10c ^ head.height);
    while !stop.load(Ordering::Acquire) {
        let next = Head {
            height: head.height + 1,
            hash: keccak256(head.hash).0,
        };
        let mut batch = CommitBatch::new(Some(head), next, store.next_locator()?);
        for _ in 0..args.block_objects {
            let (_, value) = object(&mut rng);
            batch.push_object(SPACE, value);
        }
        match store.commit(&batch) {
            CommitOutcome::Committed => {}
            other => return Err(format!("block commit failed: {other:?}").into()),
        }
        head = next;
        blocks.fetch_add(1, Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(args.block_ms));
    }
    store.checkpoint()?;
    Ok(())
}

/// Step names of `steps`, in order.
const STEPS: [&str; 9] = [
    "begin_read",
    "table name",
    "open_table",
    "get (B-tree descent, page loads)",
    "value copy",
    "keccak",
    "drop value guard + table",
    "drop transaction",
    "stats (StatsRecorder::object_read)",
];

fn steps(args: &Args) -> Res<()> {
    let ids = Arc::new(load_ids(&args.dir)?);
    let path = args.dir.join(STORE);
    let file = OpenOptions::new().read(true).write(true).open(&path)?;
    let probe = IoProbe::named(STORE);
    let mut builder = Builder::new();
    builder.set_cache_size(args.cache_mib << 20);
    let db = Arc::new(builder.create_with_backend(CountingBackend::with_probe(
        FileBackend::new(file)?,
        probe.clone(),
    ))?);
    let stats = Arc::new(StatsRecorder::new());
    // Twice: after the untimed warm-up and before the timed reads.
    let barrier = Arc::new(Barrier::new(args.threads + 1));
    let mut handles = Vec::new();
    for t in 0..args.threads {
        let (db, ids, stats, barrier) = (db.clone(), ids.clone(), stats.clone(), barrier.clone());
        let (reads, reuse, seed) = (args.reads, args.reuse, args.seed ^ (0x77 * (t as u64 + 1)));
        handles.push(std::thread::spawn(move || {
            let mut rng = Rng::new(seed);
            let mut scratch = [0u64; STEPS.len()];
            step_reads(&db, &ids, &stats, &mut rng, reads / 10, reuse, &mut scratch)?;
            barrier.wait();
            barrier.wait();
            let mut ns = [0u64; STEPS.len()];
            let (cpu, queue) = schedstat();
            let wall = Instant::now();
            step_reads(&db, &ids, &stats, &mut rng, reads, reuse, &mut ns)?;
            let wall = wall.elapsed().as_nanos() as u64;
            let (cpu_end, queue_end) = schedstat();
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>((
                ns,
                wall,
                cpu_end - cpu,
                queue_end - queue,
            ))
        }));
    }
    barrier.wait();
    let backend_before = probe.stats();
    let pread_before = probe.operation_timings()[0];
    barrier.wait();
    let mut total = [0u64; STEPS.len()];
    let (mut wall, mut cpu, mut queue) = (0u64, 0u64, 0u64);
    for handle in handles {
        let (ns, w, c, q) = handle.join().map_err(|_| "step thread panicked")??;
        for (a, b) in total.iter_mut().zip(ns.iter()) {
            *a += b;
        }
        wall += w;
        cpu += c;
        queue += q;
    }
    let backend = probe.stats().since(&backend_before);
    let pread = probe.operation_timings()[0];
    let pread_ns = pread.total_nanoseconds - pread_before.total_nanoseconds;
    let preads = (pread.count - pread_before.count).max(1);
    let reads = args.reads * args.threads as u64;
    let per = |ns: u64| ns as f64 / reads as f64;
    println!(
        "steps: threads={} cache_mib={} reuse={} reads={}",
        args.threads, args.cache_mib, args.reuse, reads
    );
    let mut sum = 0.0;
    for (i, name) in STEPS.iter().enumerate() {
        sum += per(total[i]);
        println!("  {name:<36} {:>9.0} ns", per(total[i]));
    }
    println!("  {:<36} {sum:>9.0} ns", "sum of steps");
    println!(
        "  wall {:.0} ns/read, cpu {:.0} ns/read, run-queue {:.0} ns/read",
        per(wall),
        per(cpu),
        per(queue)
    );
    println!(
        "  backend: {:.2} file reads/read, {:.0} ns pread/read ({:.0} ns each), {} writes",
        backend.reads as f64 / reads as f64,
        per(pread_ns),
        pread_ns as f64 / preads as f64,
        backend.writes
    );
    let fields: Vec<String> = total.iter().map(|ns| format!("{:.0}", per(*ns))).collect();
    println!(
        "RESULT cmd=steps threads={} cache_mib={} reuse={} steps_ns={} sum_ns={sum:.0} \
         wall_ns={:.0} cpu_ns={:.0} file_reads={:.2} pread_ns={:.0}",
        args.threads,
        args.cache_mib,
        args.reuse,
        fields.join(","),
        per(wall),
        per(cpu),
        backend.reads as f64 / reads as f64,
        per(pread_ns)
    );
    Ok(())
}

/// `reads` object reads timed step by step into `ns` (see [`STEPS`]), one
/// read transaction and table per `reuse` reads.
fn step_reads(
    db: &redb::Database,
    ids: &[Generated],
    stats: &StatsRecorder,
    rng: &mut Rng,
    reads: u64,
    reuse: usize,
    ns: &mut [u64; STEPS.len()],
) -> Res<()> {
    let elapsed = |from: Instant, to: Instant| (to - from).as_nanos() as u64;
    let mut done = 0;
    while done < reads {
        let t0 = Instant::now();
        let txn = db.begin_read()?;
        let t1 = Instant::now();
        // As the store names a namespace table: one `String` per read.
        let name = format!("objects_ns_{:016x}", 1u64);
        let t2 = Instant::now();
        let table = txn.open_table(TableDefinition::<u64, &[u8]>::new(&name))?;
        let t3 = Instant::now();
        ns[0] += elapsed(t0, t1);
        ns[1] += elapsed(t1, t2);
        ns[2] += elapsed(t2, t3);
        for _ in 0..reuse {
            let (locator, id, _) = ids[rng.below(ids.len() as u64) as usize];
            let t3 = Instant::now();
            let guard = table.get(locator)?;
            let t4 = Instant::now();
            let bytes = guard.as_ref().map(|value| value.value().to_vec());
            let t5 = Instant::now();
            if let Some(bytes) = &bytes
                && keccak256(bytes).0 != id
            {
                return Err("hash mismatch".into());
            }
            let t6 = Instant::now();
            drop(guard);
            let t7 = Instant::now();
            stats.object_read(SPACE, bytes.as_ref().map(Vec::len));
            let t8 = Instant::now();
            ns[3] += elapsed(t3, t4);
            ns[4] += elapsed(t4, t5);
            ns[5] += elapsed(t5, t6);
            ns[6] += elapsed(t6, t7);
            ns[8] += elapsed(t7, t8);
            done += 1;
        }
        let t8 = Instant::now();
        drop(table);
        let t9 = Instant::now();
        drop(txn);
        let t10 = Instant::now();
        ns[6] += elapsed(t8, t9);
        ns[7] += elapsed(t9, t10);
    }
    Ok(())
}

const ENGINE: &str = "engine.redb";
const OWNER: OwnerId = OwnerId::new([0xb5; 20]);

fn genesis() -> EngineGenesis {
    EngineGenesis::new([0x42; 32], PriceSchedule::FIXTURE)
}

fn record_key(i: u64) -> Res<RecordKey> {
    RecordKey::new(format!("rec/{i:012}").as_bytes()).ok_or_else(|| "record key".into())
}

/// Executes `ops` in one block and commits it.
fn commit_block(engine: &mut DurableEngine, ops: Vec<WriteOp>) -> Res<()> {
    let mut branch = engine
        .begin(engine.head(), None)
        .map_err(|e| format!("begin: {e:?}"))?;
    for op in ops {
        branch
            .try_execute(OWNER, op, Budget::unlimited())
            .map_err(|e| format!("storage: {e:?}"))?
            .map_err(|e| format!("rejected: {e:?}"))?;
    }
    let sealed = branch.try_seal().map_err(|e| format!("seal: {e:?}"))?;
    engine
        .prepare(sealed)
        .map_err(|e| format!("prepare: {e:?}"))?;
    match engine.commit().map_err(|e| format!("commit: {e:?}"))? {
        Publication::Committed(_) => Ok(()),
        other => Err(format!("commit not committed: {other:?}").into()),
    }
}

fn engine_build(args: &Args) -> Res<()> {
    std::fs::create_dir_all(&args.dir)?;
    let path = args.dir.join(ENGINE);
    if path.exists() {
        return Err(format!("{} exists", path.display()).into());
    }
    let store: Arc<dyn VersionedStore> = Arc::new(RedbStore::create(
        &path,
        RedbConfig::with_cache_size(1 << 30),
    )?);
    let mut engine = match DurableEngine::initialize(store, genesis(), Options::default())
        .map_err(|e| format!("initialize: {e:?}"))?
    {
        Initialization::Committed(engine) => engine,
        _ => return Err("initialization not committed".into()),
    };
    let mut branch = engine
        .begin(engine.head(), None)
        .map_err(|e| format!("begin: {e:?}"))?;
    let created = branch
        .try_execute(
            OWNER,
            WriteOp::CreateNamespace {
                name: NamespaceName::new("bench")?,
            },
            Budget::unlimited(),
        )
        .map_err(|e| format!("storage: {e:?}"))?
        .map_err(|e| format!("rejected: {e:?}"))?;
    let Effect::NamespaceCreated(namespace) = created.effect else {
        return Err("namespace not created".into());
    };
    let sealed = branch.try_seal().map_err(|e| format!("seal: {e:?}"))?;
    engine
        .prepare(sealed)
        .map_err(|e| format!("prepare: {e:?}"))?;
    engine.commit().map_err(|e| format!("commit: {e:?}"))?;
    let (kind, owner, created, payload) = (
        CellName::new("type")?,
        CellName::new("owner")?,
        CellName::new("created")?,
        CellName::new("payload")?,
    );
    let mut rng = Rng::new(args.seed);
    let started = Instant::now();
    let mut next = 0;
    while next < args.records {
        let mut ops = Vec::new();
        for i in next..(next + 1000).min(args.records) {
            let mut bytes = vec![0u8; rng.between(200, 3000)];
            rng.fill(&mut bytes);
            ops.push(WriteOp::CreateRecord {
                namespace,
                key: record_key(i)?,
                cells: vec![
                    (
                        kind.clone(),
                        Cell::attribute(Value::str(&format!("type-{:02}", rng.below(20)))),
                    ),
                    (
                        owner.clone(),
                        Cell::attribute(Value::U64(rng.below(10_000))),
                    ),
                    (created.clone(), Cell::attribute(Value::U64(i))),
                    (payload.clone(), Cell::field(Value::bytes(&bytes))),
                ],
            });
        }
        next += ops.len() as u64;
        commit_block(&mut engine, ops)?;
        if next % 50_000 == 0 {
            eprintln!("{next} records, {:.0} s", started.elapsed().as_secs_f64());
        }
    }
    std::fs::write(
        args.dir.join("engine.txt"),
        format!("{} {}", namespace.ordinal(), args.records),
    )?;
    println!(
        "RESULT cmd=engine-build records={} seconds={:.0} file_bytes={}",
        args.records,
        started.elapsed().as_secs_f64(),
        std::fs::metadata(&path)?.len()
    );
    Ok(())
}

fn engine_read(args: &Args) -> Res<()> {
    let meta = std::fs::read_to_string(args.dir.join("engine.txt"))?;
    let mut fields = meta.split_whitespace().map(str::parse::<u64>);
    let namespace = NamespaceId::from_ordinal(fields.next().ok_or("engine.txt")??)
        .ok_or("namespace ordinal")?;
    let records = fields.next().ok_or("engine.txt")??;
    let store = Arc::new(RedbStore::open(
        args.dir.join(ENGINE),
        RedbConfig {
            cache_size: args.cache_mib << 20,
            durable_every: 64,
            ..RedbConfig::default()
        },
    )?);
    let versioned: Arc<dyn VersionedStore> = store.clone();
    let options = Options {
        cache_bytes: args.node_cache_mib << 20,
        cache_entries: (args.node_cache_mib << 20) / 512,
        ..Options::default()
    };
    let engine =
        DurableEngine::open(versioned, genesis(), options).map_err(|e| format!("open: {e:?}"))?;
    let snapshot = engine.head_snapshot();
    let stop = Arc::new(AtomicBool::new(false));
    let measuring = Arc::new(AtomicBool::new(false));
    let barrier = Arc::new(Barrier::new(args.threads + 1));
    let mut readers = Vec::new();
    for t in 0..args.threads {
        let (snapshot, stop, measuring, barrier) = (
            snapshot.clone(),
            stop.clone(),
            measuring.clone(),
            barrier.clone(),
        );
        let (session, seed) = (args.session, args.seed ^ (0x99 * (t as u64 + 1)));
        readers.push(std::thread::spawn(
            move || -> Res<(u64, u64, u64, u64, u64)> {
                let mut rng = Rng::new(seed);
                let (mut reads, mut ns, mut cpu, mut queue, mut wall) =
                    (0u64, 0u64, 0u64, 0u64, 0u64);
                barrier.wait();
                let mut since: Option<(Instant, (u64, u64))> = None;
                let mut open: Option<(arkiv_db_storage::session::Session, usize)> = None;
                loop {
                    let stopping = stop.load(Ordering::Acquire);
                    let now = measuring.load(Ordering::Acquire) && !stopping;
                    match (now, since.is_some()) {
                        (true, false) => since = Some((Instant::now(), schedstat())),
                        (false, true) => {
                            let (at, (c, q)) = since.take().ok_or("measurement")?;
                            let (c1, q1) = schedstat();
                            (wall, cpu, queue) = (at.elapsed().as_nanos() as u64, c1 - c, q1 - q);
                        }
                        _ => {}
                    }
                    if stopping {
                        break;
                    }
                    if session > 0 {
                        match &mut open {
                            Some((_, n)) if *n < session => *n += 1,
                            _ => {
                                drop(open.take());
                                open = Some((arkiv_db_storage::session::begin(), 1));
                            }
                        }
                    }
                    let key = record_key(rng.below(records))?;
                    let started = Instant::now();
                    let row = snapshot
                        .try_get_record(namespace, &key, &Projection::ALL, Budget::unlimited())
                        .map_err(|e| format!("read storage: {e:?}"))?
                        .map_err(|e| format!("read rejected: {e:?}"))?;
                    if row.value.is_none() {
                        return Err("record missing".into());
                    }
                    if now {
                        reads += 1;
                        ns += started.elapsed().as_nanos() as u64;
                    }
                }
                Ok((reads, ns, cpu, queue, wall))
            },
        ));
    }
    barrier.wait();
    std::thread::sleep(Duration::from_secs_f64(args.warmup));
    let before = (store.stats(), engine.cache_stats(), store.probe().stats());
    measuring.store(true, Ordering::Release);
    let started = Instant::now();
    std::thread::sleep(Duration::from_secs_f64(args.seconds));
    measuring.store(false, Ordering::Release);
    let elapsed = started.elapsed();
    let after = (store.stats(), engine.cache_stats(), store.probe().stats());
    stop.store(true, Ordering::Release);
    let (mut reads, mut ns, mut cpu, mut queue, mut wall) = (0u64, 0u64, 0u64, 0u64, 0u64);
    for reader in readers {
        let (r, n, c, q, w) = reader.join().map_err(|_| "reader panicked")??;
        (reads, ns, cpu, queue, wall) = (reads + r, ns + n, cpu + c, queue + q, wall + w);
    }
    let per = |x: u64| x as f64 / reads.max(1) as f64;
    let objects = after.0.object_reads() - before.0.object_reads();
    let misses = after.1.misses - before.1.misses;
    let hits = after.1.hits - before.1.hits;
    let file_reads = after.2.reads - before.2.reads;
    println!(
        "engine: threads={} cache_mib={} node_cache_mib={} session={} records/s={:.0}",
        args.threads,
        args.cache_mib,
        args.node_cache_mib,
        args.session,
        reads as f64 / elapsed.as_secs_f64()
    );
    println!(
        "  per record read: {:.0} ns in-call, cpu {:.0} ns, run-queue {:.0} ns, wall {:.0} ns; \
         {:.2} node loads ({:.2} misses), {:.2} object reads, {:.2} file reads",
        per(ns),
        per(cpu),
        per(queue),
        per(wall),
        per(hits + misses),
        per(misses),
        per(objects),
        per(file_reads)
    );
    println!(
        "RESULT cmd=engine-read threads={} cache_mib={} node_cache_mib={} session={} reads={} \
         ns_per_record={:.0} cpu_ns={:.0} queue_ns={:.0} misses={:.2} object_reads={:.2} \
         file_reads={:.2} ns_per_object={:.0}",
        args.threads,
        args.cache_mib,
        args.node_cache_mib,
        args.session,
        reads,
        per(ns),
        per(cpu),
        per(queue),
        per(misses),
        per(objects),
        per(file_reads),
        cpu as f64 / objects.max(1) as f64
    );
    drop(snapshot);
    drop(engine);
    store.close()?;
    Ok(())
}

/// keccak256 time by size, and what allocating and zeroing a page costs
/// (redb's page-cache miss does that before its `pread`).
fn hash_rates() {
    let mut rng = Rng::new(3);
    for size in [40usize, 500, 1500, 4096, 100_000] {
        let mut bytes = vec![0u8; size];
        rng.fill(&mut bytes);
        let rounds = (20_000_000 / size).max(100);
        let started = Instant::now();
        let mut acc = 0u8;
        for _ in 0..rounds {
            acc ^= keccak256(&bytes).0[0];
            bytes[0] = acc;
        }
        let ns = started.elapsed().as_nanos() as f64 / rounds as f64;
        println!(
            "keccak256 {size:>6} B: {ns:>9.0} ns ({:.2} ns/byte)",
            ns / size as f64
        );
    }
    for size in [4096usize, 131_072] {
        let rounds = 100_000;
        let started = Instant::now();
        for _ in 0..rounds {
            let page: Arc<[u8]> = std::iter::repeat_n(0u8, size).collect();
            std::hint::black_box(&page);
        }
        let ns = started.elapsed().as_nanos() as f64 / f64::from(rounds);
        println!("zero-filled Arc<[u8]> of {size:>6} B, allocate and free: {ns:>7.0} ns");
    }
}

fn main() -> Res<()> {
    let args = parse_args()?;
    match args.cmd.as_str() {
        "generate" => generate(&args),
        "read" => read(&args),
        "steps" => steps(&args),
        "engine-build" => engine_build(&args),
        "engine-read" => engine_read(&args),
        "keccak" => {
            hash_rates();
            Ok(())
        }
        "layout" => {
            let path = args.dir.join(STORE);
            let store = RedbStore::open(&path, RedbConfig::default())?;
            report_layout(&store, &path)?;
            store.close()?;
            Ok(())
        }
        other => Err(format!("unknown command {other}").into()),
    }
}
