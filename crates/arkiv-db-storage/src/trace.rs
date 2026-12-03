//! Per-request read traces: what one request read through the decoded-node
//! cache, the store and the file below it.
//!
//! A host arms a collector on the thread that serves a request ([`arm`])
//! and takes it back when the request ends ([`Armed::finish`]). While it is
//! armed, the hooks that the engine's node cache (`arkiv-db`) and the redb
//! store and backend (`arkiv-db-redb`) call add to it:
//!
//! - [`cache_hit`]: a node or value load answered by the decoded-node cache;
//! - [`object_read`]: an object the engine read from the store for a map,
//!   on a cache miss or as a raw read that bypasses the cache;
//! - [`store_read`]: an object or record read answered by the store;
//! - [`object_transaction`]: a read transaction the store began for object
//!   reads;
//! - [`backend_read`] and [`backend_write`]: a read or write of the file
//!   below redb's page cache, with its offset and length.
//!
//! Only the arming thread records: work handed to another thread is not
//! attributed to the request, and a collector never sees what other threads
//! do to the shared caches meanwhile.
//!
//! With no collector armed on the thread, a hook costs one read of a
//! thread-local flag ([`active`], or [`start`] returning `None`), and the
//! callers measure nothing before checking it, so block import and
//! production pay nothing else. Nothing a collector records changes a read.

use std::{
    cell::{Cell, RefCell},
    fmt::Write as _,
    time::{Duration, Instant},
};

/// Map slots a collector keeps counters for. A [`Map`] slot at or above it
/// shares the last one.
pub const MAPS: usize = 8;

thread_local! {
    static ARMED: Cell<bool> = const { Cell::new(false) };
    static COLLECTOR: RefCell<Option<Box<Trace>>> = const { RefCell::new(None) };
}

/// Whether a collector is armed on this thread.
#[inline]
pub fn active() -> bool {
    ARMED.get()
}

fn with(record: impl FnOnce(&mut Trace)) {
    COLLECTOR.with(|slot| {
        if let Ok(mut slot) = slot.try_borrow_mut()
            && let Some(trace) = slot.as_mut()
        {
            record(trace);
        }
    });
}

/// What a load or an object read produced.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Object {
    /// A trie branch node.
    Branch,
    /// A trie extension node.
    Extension,
    /// A trie bucket (leaf) node.
    Bucket,
    /// A value object: a value too large to sit in its node.
    Value,
    /// Object bytes read without the cache (a proof's value objects).
    Raw,
}

impl Object {
    /// The name traces use.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Branch => "branch",
            Self::Extension => "extension",
            Self::Bucket => "bucket",
            Self::Value => "value",
            Self::Raw => "raw",
        }
    }

    /// The node kind's position in [`MapCounts::kind_hits`] and
    /// [`MapCounts::kind_misses`].
    const fn node_kind(self) -> Option<usize> {
        match self {
            Self::Branch => Some(0),
            Self::Extension => Some(1),
            Self::Bucket => Some(2),
            Self::Value | Self::Raw => None,
        }
    }
}

/// The map a load belongs to: its counter slot (below [`MAPS`]) and name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Map {
    pub slot: usize,
    pub name: &'static str,
}

/// Which store read [`store_read`] reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StoreRead {
    Object,
    Record,
}

/// The start of a measured operation, from [`start`].
#[derive(Clone, Copy, Debug)]
pub struct Started {
    at: Instant,
    /// The collector's backend reads at the start, so an object read
    /// knows how many backend reads it caused.
    backend_reads: u64,
}

/// Starts measuring an operation: `None`, at the cost of one flag check,
/// unless a collector is armed on this thread.
#[inline]
pub fn start() -> Option<Started> {
    if active() { start_armed() } else { None }
}

// The armed paths stay out of line, so a call site that is not traced
// carries only the flag check.
#[cold]
#[inline(never)]
fn start_armed() -> Option<Started> {
    let mut backend_reads = 0;
    with(|trace| backend_reads = trace.backend.reads);
    Some(Started {
        at: Instant::now(),
        backend_reads,
    })
}

/// A load of `map` answered by the decoded-node cache.
#[inline]
pub fn cache_hit(map: Map, object: Object) {
    if active() {
        cache_hit_armed(map, object);
    }
}

#[cold]
#[inline(never)]
fn cache_hit_armed(map: Map, object: Object) {
    with(|trace| trace.hit(map, object));
}

/// An object of `map` the engine read from the store since `started`: a
/// cache miss of a node or value, or a raw read. `id` is the object id and
/// `bytes` its encoded length.
#[cold]
#[inline(never)]
pub fn object_read(started: Started, map: Map, object: Object, id: &[u8; 32], bytes: usize) {
    let elapsed = started.at.elapsed();
    with(|trace| trace.object_read(started, elapsed, map, object, id, bytes as u64));
}

/// An object or record read the store answered since `started`, with the
/// bytes it returned.
#[cold]
#[inline(never)]
pub fn store_read(started: Started, read: StoreRead, bytes: usize) {
    let elapsed = nanos(started.at.elapsed());
    with(|trace| {
        let store = &mut trace.store;
        let (reads, total, ns) = match read {
            StoreRead::Object => (
                &mut store.object_reads,
                &mut store.object_bytes,
                &mut store.object_ns,
            ),
            StoreRead::Record => (
                &mut store.record_reads,
                &mut store.record_bytes,
                &mut store.record_ns,
            ),
        };
        *reads += 1;
        *total += bytes as u64;
        *ns += elapsed;
    });
}

/// A store read transaction begun to answer object reads: one per object
/// read outside a read session ([`crate::session`]), one per session (plus
/// one per object its transaction did not hold) inside one.
#[inline]
pub fn object_transaction() {
    if active() {
        object_transaction_armed();
    }
}

#[cold]
#[inline(never)]
fn object_transaction_armed() {
    with(|trace| trace.store.object_transactions += 1);
}

/// A read of `len` bytes at `offset` of `file` since `started`, below the
/// store's page cache.
#[cold]
#[inline(never)]
pub fn backend_read(started: Started, file: &str, offset: u64, len: usize) {
    let elapsed = nanos(started.at.elapsed());
    with(|trace| {
        let backend = &mut trace.backend;
        backend.reads += 1;
        backend.bytes += len as u64;
        backend.ns += elapsed;
        if trace.io.len() < trace.cap {
            let file = trace.file(file);
            trace.io.push(Io {
                file,
                offset,
                len: len as u64,
            });
        } else {
            trace.io_dropped += 1;
        }
    });
}

/// A backend write of `len` bytes since `started`. A read can write: redb
/// writes out pages a non-durable commit left in its write buffer when a
/// page-cache miss needs their room.
#[cold]
#[inline(never)]
pub fn backend_write(started: Started, len: usize) {
    let elapsed = nanos(started.at.elapsed());
    with(|trace| {
        let backend = &mut trace.backend;
        backend.writes += 1;
        backend.write_bytes += len as u64;
        backend.write_ns += elapsed;
    });
}

fn nanos(elapsed: Duration) -> u64 {
    u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX)
}

/// Loads of one map.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MapCounts {
    /// Node loads answered by the cache.
    pub node_hits: u64,
    /// Node loads that read the store, their encoded bytes and wall time
    /// (store read, verification, decoding and caching).
    pub node_misses: u64,
    pub node_miss_bytes: u64,
    pub node_miss_ns: u64,
    /// The same for value objects.
    pub value_hits: u64,
    pub value_misses: u64,
    pub value_miss_bytes: u64,
    pub value_miss_ns: u64,
    /// Object reads without the cache.
    pub raw_reads: u64,
    pub raw_bytes: u64,
    pub raw_ns: u64,
    /// Node hits and misses by kind: branch, extension, bucket.
    pub kind_hits: [u64; 3],
    pub kind_misses: [u64; 3],
}

/// Store reads.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StoreCounts {
    pub object_reads: u64,
    pub object_bytes: u64,
    pub object_ns: u64,
    /// Read transactions the store began for object reads.
    pub object_transactions: u64,
    pub record_reads: u64,
    pub record_bytes: u64,
    pub record_ns: u64,
}

/// Backend operations.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BackendCounts {
    pub reads: u64,
    pub bytes: u64,
    pub ns: u64,
    pub writes: u64,
    pub write_bytes: u64,
    pub write_ns: u64,
}

/// One object read from the store, in order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Event {
    pub map: &'static str,
    pub object: Object,
    /// The first 8 bytes of the object id.
    pub id: [u8; 8],
    /// The object's encoded bytes.
    pub bytes: u64,
    /// Backend reads made while it was read.
    pub backend_reads: u64,
    /// Wall time of the load.
    pub ns: u64,
}

/// One backend read, in order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Io {
    /// Position in [`Trace::files`].
    pub file: usize,
    pub offset: u64,
    pub len: u64,
}

/// What one request read: totals, and the first object reads and backend
/// reads in order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Trace {
    /// The most events and the most backend reads kept in order.
    cap: usize,
    names: [&'static str; MAPS],
    maps: [MapCounts; MAPS],
    store: StoreCounts,
    backend: BackendCounts,
    files: Vec<Box<str>>,
    events: Vec<Event>,
    events_dropped: u64,
    io: Vec<Io>,
    io_dropped: u64,
}

impl Trace {
    /// An empty trace keeping at most `cap` events and `cap` backend reads.
    pub fn new(cap: usize) -> Self {
        Self {
            cap,
            names: [""; MAPS],
            maps: [MapCounts::default(); MAPS],
            store: StoreCounts::default(),
            backend: BackendCounts::default(),
            files: Vec::new(),
            events: Vec::new(),
            events_dropped: 0,
            io: Vec::new(),
            io_dropped: 0,
        }
    }

    fn counts(&mut self, map: Map) -> &mut MapCounts {
        let slot = map.slot.min(MAPS - 1);
        self.names[slot] = map.name;
        &mut self.maps[slot]
    }

    fn hit(&mut self, map: Map, object: Object) {
        let counts = self.counts(map);
        match object {
            Object::Value => counts.value_hits += 1,
            // A raw read never hits.
            Object::Raw => {}
            _ => counts.node_hits += 1,
        }
        if let Some(kind) = object.node_kind() {
            counts.kind_hits[kind] += 1;
        }
    }

    fn object_read(
        &mut self,
        started: Started,
        elapsed: Duration,
        map: Map,
        object: Object,
        id: &[u8; 32],
        bytes: u64,
    ) {
        let ns = nanos(elapsed);
        let counts = self.counts(map);
        let (reads, total, time) = match object {
            Object::Value => (
                &mut counts.value_misses,
                &mut counts.value_miss_bytes,
                &mut counts.value_miss_ns,
            ),
            Object::Raw => (
                &mut counts.raw_reads,
                &mut counts.raw_bytes,
                &mut counts.raw_ns,
            ),
            _ => (
                &mut counts.node_misses,
                &mut counts.node_miss_bytes,
                &mut counts.node_miss_ns,
            ),
        };
        *reads += 1;
        *total += bytes;
        *time += ns;
        if let Some(kind) = object.node_kind() {
            counts.kind_misses[kind] += 1;
        }
        if self.events.len() < self.cap {
            let mut prefix = [0; 8];
            prefix.copy_from_slice(&id[..8]);
            self.events.push(Event {
                map: map.name,
                object,
                id: prefix,
                bytes,
                backend_reads: self.backend.reads.saturating_sub(started.backend_reads),
                ns,
            });
        } else {
            self.events_dropped += 1;
        }
    }

    fn file(&mut self, name: &str) -> usize {
        match self.files.iter().position(|file| **file == *name) {
            Some(index) => index,
            None => {
                self.files.push(name.into());
                self.files.len() - 1
            }
        }
    }

    /// The maps that were touched, in slot order, with their counts.
    pub fn maps(&self) -> impl Iterator<Item = (&'static str, &MapCounts)> {
        self.names
            .iter()
            .zip(&self.maps)
            .filter(|(name, _)| !name.is_empty())
            .map(|(name, counts)| (*name, counts))
    }

    /// The counts of the map named `name`, if it was touched.
    pub fn map(&self, name: &str) -> Option<&MapCounts> {
        self.maps()
            .find(|(touched, _)| *touched == name)
            .map(|(_, counts)| counts)
    }

    pub fn store(&self) -> &StoreCounts {
        &self.store
    }

    pub fn backend(&self) -> &BackendCounts {
        &self.backend
    }

    /// The files backend reads went to, in order of first read.
    pub fn files(&self) -> &[Box<str>] {
        &self.files
    }

    /// The first object reads, at most the cap.
    pub fn events(&self) -> &[Event] {
        &self.events
    }

    /// Object reads beyond the cap: counted in the totals, not listed.
    pub fn events_dropped(&self) -> u64 {
        self.events_dropped
    }

    /// The first backend reads, at most the cap.
    pub fn io(&self) -> &[Io] {
        &self.io
    }

    /// Backend reads beyond the cap.
    pub fn io_dropped(&self) -> u64 {
        self.io_dropped
    }

    /// Appends the trace as the members of a JSON object, without braces:
    /// `"maps":{…},"store":{…},"backend":{…},"files":[…],"events":[…],`
    /// `"io":[…],"eventsDropped":n,"ioDropped":n`. Times are whole
    /// microseconds; `docs/read-trace.md` describes every member.
    pub fn write_json(&self, out: &mut String) {
        let us = |ns: u64| ns / 1000;
        out.push_str("\"maps\":{");
        for (i, (name, c)) in self.maps().enumerate() {
            if i > 0 {
                out.push(',');
            }
            push_json_string(out, name);
            let [branch_hits, extension_hits, bucket_hits] = c.kind_hits;
            let [branch_misses, extension_misses, bucket_misses] = c.kind_misses;
            let _ = write!(
                out,
                ":{{\"nodeHits\":{},\"nodeMisses\":{},\"nodeMissBytes\":{},\"nodeMissUs\":{},\
                 \"valueHits\":{},\"valueMisses\":{},\"valueMissBytes\":{},\"valueMissUs\":{},\
                 \"rawReads\":{},\"rawBytes\":{},\"rawUs\":{},\
                 \"branchHits\":{branch_hits},\"branchMisses\":{branch_misses},\
                 \"extensionHits\":{extension_hits},\"extensionMisses\":{extension_misses},\
                 \"bucketHits\":{bucket_hits},\"bucketMisses\":{bucket_misses}}}",
                c.node_hits,
                c.node_misses,
                c.node_miss_bytes,
                us(c.node_miss_ns),
                c.value_hits,
                c.value_misses,
                c.value_miss_bytes,
                us(c.value_miss_ns),
                c.raw_reads,
                c.raw_bytes,
                us(c.raw_ns),
            );
        }
        let s = &self.store;
        let _ = write!(
            out,
            "}},\"store\":{{\"objectReads\":{},\"objectBytes\":{},\"objectUs\":{},\
             \"objectTransactions\":{},\"recordReads\":{},\"recordBytes\":{},\"recordUs\":{}}}",
            s.object_reads,
            s.object_bytes,
            us(s.object_ns),
            s.object_transactions,
            s.record_reads,
            s.record_bytes,
            us(s.record_ns),
        );
        let b = &self.backend;
        let _ = write!(
            out,
            ",\"backend\":{{\"reads\":{},\"bytes\":{},\"us\":{},\
             \"writes\":{},\"writeBytes\":{},\"writeUs\":{}}},\"files\":[",
            b.reads,
            b.bytes,
            us(b.ns),
            b.writes,
            b.write_bytes,
            us(b.write_ns),
        );
        for (i, file) in self.files.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            push_json_string(out, file);
        }
        out.push_str("],\"events\":[");
        for (i, e) in self.events.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push('[');
            push_json_string(out, e.map);
            let _ = write!(out, ",\"{}\",\"", e.object.name());
            for byte in e.id {
                let _ = write!(out, "{byte:02x}");
            }
            let _ = write!(out, "\",{},{},{}]", e.bytes, e.backend_reads, us(e.ns));
        }
        out.push_str("],\"io\":[");
        for (i, io) in self.io.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            let _ = write!(out, "[{},{},{}]", io.offset, io.len, io.file);
        }
        let _ = write!(
            out,
            "],\"eventsDropped\":{},\"ioDropped\":{}",
            self.events_dropped, self.io_dropped
        );
    }
}

/// Appends `text` as a JSON string.
fn push_json_string(out: &mut String, text: &str) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if u32::from(c) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// A collector armed on this thread by [`arm`]; [`finish`](Self::finish)
/// takes what it recorded. Dropping it unfinished discards the trace.
///
/// Arming again on the same thread suspends this collector until the newer
/// one is finished or dropped, so guards end in reverse order of arming. A
/// guard that ends out of that order disarms the thread altogether and
/// returns an empty trace; nothing panics. A guard stays on its thread (it
/// is neither `Send` nor `Sync`).
#[must_use = "dropping the guard discards the trace"]
#[derive(Debug)]
pub struct Armed {
    /// The collector this guard installed (compared, never dereferenced),
    /// and the one it suspended; `None` once disarmed.
    state: Option<(*const Trace, Option<Box<Trace>>)>,
}

/// Arms a fresh collector on this thread, keeping at most `cap` events and
/// `cap` backend reads in order (totals count everything).
pub fn arm(cap: usize) -> Armed {
    let trace = Box::new(Trace::new(cap));
    let mine: *const Trace = &*trace;
    let state = COLLECTOR.with(|slot| {
        let mut slot = slot.try_borrow_mut().ok()?;
        Some((mine, slot.replace(trace)))
    });
    if state.is_some() {
        ARMED.set(true);
    }
    Armed { state }
}

impl Armed {
    /// Disarms the collector and returns what it recorded, restoring a
    /// collector this one suspended.
    pub fn finish(mut self) -> Trace {
        self.disarm().unwrap_or_else(|| Trace::new(0))
    }

    fn disarm(&mut self) -> Option<Trace> {
        let (mine, previous) = self.state.take()?;
        COLLECTOR.with(|slot| {
            let mut slot = slot.try_borrow_mut().ok()?;
            let current = slot.take()?;
            if std::ptr::eq(&*current, mine) {
                ARMED.set(previous.is_some());
                *slot = previous;
                Some(*current)
            } else {
                // Out of order: leave nothing armed.
                ARMED.set(false);
                None
            }
        })
    }
}

impl Drop for Armed {
    fn drop(&mut self) {
        self.disarm();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TERMS: Map = Map {
        slot: 5,
        name: "terms",
    };
    const ROWS: Map = Map {
        slot: 4,
        name: "rows",
    };

    /// What the hooks of one cache miss with `reads` backend reads record.
    fn miss(map: Map, object: Object, id: u8, reads: u64) {
        let started = start().expect("armed");
        for i in 0..reads {
            let io = start().unwrap();
            backend_read(io, "node.redb", 4096 * (u64::from(id) + i), 4096);
        }
        let store = start().unwrap();
        object_transaction();
        store_read(store, StoreRead::Object, 100);
        object_read(started, map, object, &[id; 32], 100);
    }

    #[test]
    fn nothing_is_recorded_unless_armed() {
        assert!(!active());
        assert!(start().is_none());
        cache_hit(TERMS, Object::Branch);
        object_transaction();
        let armed = arm(16);
        assert!(active());
        cache_hit(ROWS, Object::Bucket);
        let trace = armed.finish();
        assert!(!active());
        assert!(start().is_none());
        cache_hit(TERMS, Object::Branch);
        assert!(trace.map("terms").is_none());
        assert_eq!(trace.map("rows").unwrap().node_hits, 1);
        assert_eq!(trace.maps().count(), 1);
        // A new collector starts empty.
        let trace = arm(16).finish();
        assert_eq!(trace, Trace::new(16));
    }

    #[test]
    fn loads_are_counted_per_map_and_kind_and_listed_in_order() {
        let armed = arm(16);
        cache_hit(TERMS, Object::Branch);
        cache_hit(TERMS, Object::Value);
        miss(TERMS, Object::Extension, 1, 2);
        miss(ROWS, Object::Bucket, 2, 0);
        miss(ROWS, Object::Value, 3, 1);
        miss(ROWS, Object::Raw, 4, 1);
        let started = start().unwrap();
        store_read(started, StoreRead::Record, 7);
        backend_write(start().unwrap(), 4096);
        let trace = armed.finish();
        let terms = trace.map("terms").unwrap();
        assert_eq!((terms.node_hits, terms.value_hits), (1, 1));
        assert_eq!((terms.node_misses, terms.node_miss_bytes), (1, 100));
        assert_eq!((terms.kind_hits, terms.kind_misses), ([1, 0, 0], [0, 1, 0]));
        let rows = trace.map("rows").unwrap();
        assert_eq!((rows.node_misses, rows.kind_misses), (1, [0, 0, 1]));
        assert_eq!((rows.value_misses, rows.value_miss_bytes), (1, 100));
        assert_eq!((rows.raw_reads, rows.raw_bytes), (1, 100));
        // Slot order, not order of first use.
        let names: Vec<_> = trace.maps().map(|(name, _)| name).collect();
        assert_eq!(names, ["rows", "terms"]);
        let store = trace.store();
        assert_eq!((store.object_reads, store.object_bytes), (4, 400));
        assert_eq!(store.object_transactions, 4);
        assert_eq!((store.record_reads, store.record_bytes), (1, 7));
        let backend = trace.backend();
        assert_eq!((backend.reads, backend.bytes), (4, 4 * 4096));
        assert_eq!((backend.writes, backend.write_bytes), (1, 4096));
        let events: Vec<_> = trace
            .events()
            .iter()
            .map(|e| (e.map, e.object, e.id[0], e.backend_reads))
            .collect();
        assert_eq!(
            events,
            [
                ("terms", Object::Extension, 1, 2),
                ("rows", Object::Bucket, 2, 0),
                ("rows", Object::Value, 3, 1),
                ("rows", Object::Raw, 4, 1),
            ]
        );
        let offsets: Vec<_> = trace.io().iter().map(|io| io.offset / 4096).collect();
        assert_eq!(offsets, [1, 2, 3, 4]);
        assert_eq!(trace.files(), [Box::from("node.redb")]);
    }

    #[test]
    fn lists_stop_at_the_cap_and_totals_stay_exact() {
        for cap in [0, 2] {
            let armed = arm(cap);
            for id in 0..5 {
                miss(TERMS, Object::Branch, id, 1);
            }
            let trace = armed.finish();
            assert_eq!(trace.events().len(), cap);
            assert_eq!(trace.io().len(), cap);
            assert_eq!(trace.events_dropped(), 5 - cap as u64);
            assert_eq!(trace.io_dropped(), 5 - cap as u64);
            assert_eq!(trace.map("terms").unwrap().node_misses, 5);
            assert_eq!(trace.backend().reads, 5);
            assert_eq!(trace.store().object_reads, 5);
        }
    }

    #[test]
    fn backend_reads_name_their_file() {
        let armed = arm(8);
        for file in ["node.redb", "history.redb", "node.redb"] {
            backend_read(start().unwrap(), file, 0, 512);
        }
        let trace = armed.finish();
        assert_eq!(
            trace.files(),
            [Box::from("node.redb"), Box::from("history.redb")]
        );
        let files: Vec<_> = trace.io().iter().map(|io| io.file).collect();
        assert_eq!(files, [0, 1, 0]);
    }

    #[test]
    fn nested_arming_suspends_the_outer_collector() {
        let outer = arm(8);
        cache_hit(TERMS, Object::Branch);
        let inner = arm(8);
        cache_hit(ROWS, Object::Branch);
        let inner = inner.finish();
        assert!(active(), "the outer collector is armed again");
        cache_hit(TERMS, Object::Branch);
        let outer = outer.finish();
        assert!(!active());
        assert_eq!(inner.map("rows").unwrap().node_hits, 1);
        assert!(inner.map("terms").is_none());
        assert_eq!(outer.map("terms").unwrap().node_hits, 2);
        assert!(outer.map("rows").is_none());
        // An unfinished guard restores the outer collector when dropped.
        let outer = arm(8);
        drop(arm(8));
        cache_hit(TERMS, Object::Branch);
        assert_eq!(outer.finish().map("terms").unwrap().node_hits, 1);
        assert!(!active());
    }

    #[test]
    fn guards_ending_out_of_order_disarm_the_thread_without_panicking() {
        let outer = arm(8);
        let inner = arm(8);
        let outer = outer.finish();
        assert_eq!(outer, Trace::new(0));
        assert!(!active());
        cache_hit(TERMS, Object::Branch);
        assert_eq!(inner.finish(), Trace::new(0));
        assert!(!active());
        // The thread arms normally afterwards.
        let armed = arm(8);
        cache_hit(TERMS, Object::Branch);
        assert_eq!(armed.finish().map("terms").unwrap().node_hits, 1);
    }

    #[test]
    fn a_collector_is_per_thread() {
        let armed = arm(8);
        std::thread::spawn(|| {
            assert!(!active());
            cache_hit(TERMS, Object::Branch);
        })
        .join()
        .unwrap();
        assert!(armed.finish().map("terms").is_none());
    }

    #[test]
    fn json_members() {
        let armed = arm(1);
        cache_hit(TERMS, Object::Branch);
        miss(TERMS, Object::Bucket, 0xab, 1);
        miss(TERMS, Object::Bucket, 0xcd, 1);
        let mut trace = armed.finish();
        // Times vary: zero them for the comparison.
        trace.maps[TERMS.slot].node_miss_ns = 2_999;
        trace.store.object_ns = 0;
        trace.backend.ns = 0;
        trace.events[0].ns = 1_500;
        trace.files[0] = "a\"b".into();
        let mut out = String::new();
        trace.write_json(&mut out);
        assert_eq!(
            out,
            concat!(
                r#""maps":{"terms":{"nodeHits":1,"nodeMisses":2,"nodeMissBytes":200,"#,
                r#""nodeMissUs":2,"valueHits":0,"valueMisses":0,"valueMissBytes":0,"#,
                r#""valueMissUs":0,"rawReads":0,"rawBytes":0,"rawUs":0,"branchHits":1,"#,
                r#""branchMisses":0,"extensionHits":0,"extensionMisses":0,"bucketHits":0,"#,
                r#""bucketMisses":2}},"store":{"objectReads":2,"objectBytes":200,"#,
                r#""objectUs":0,"objectTransactions":2,"recordReads":0,"recordBytes":0,"#,
                r#""recordUs":0},"#,
                r#""backend":{"reads":2,"bytes":8192,"us":0,"writes":0,"writeBytes":0,"#,
                r#""writeUs":0},"files":["a\"b"],"#,
                r#""events":[["terms","bucket","abababababababab",100,1,1]],"#,
                r#""io":[[700416,4096,0]],"eventsDropped":1,"ioDropped":1"#,
            )
        );
        let mut empty = String::new();
        Trace::new(4).write_json(&mut empty);
        assert_eq!(
            empty,
            concat!(
                r#""maps":{},"store":{"objectReads":0,"objectBytes":0,"objectUs":0,"#,
                r#""objectTransactions":0,"recordReads":0,"recordBytes":0,"recordUs":0},"#,
                r#""backend":{"reads":0,"#,
                r#""bytes":0,"us":0,"writes":0,"writeBytes":0,"writeUs":0},"files":[],"#,
                r#""events":[],"io":[],"eventsDropped":0,"ioDropped":0"#,
            )
        );
    }
}
