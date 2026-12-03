//! The read trace (`--read-trace FILE`): one JSON line per detached read
//! (see [`super::reads`]), saying what it asked, how it ended, and what it
//! read from the decoded-node cache, the state store and the file below
//! it. `docs/read-trace.md` describes the line.
//!
//! A traced read arms two thread-local collectors on the blocking thread
//! that runs it: the storage collector of [`arkiv_db_storage::trace`],
//! which the cache, store and backend hooks fill, and this module's request
//! notes (pinned height, metered units, node-lock wait, refusal), which
//! the node's own read path fills. Both are taken when the read ends,
//! whether it answered, was refused, ran past its deadline, lost its client
//! or panicked, and the line is appended to the file under one mutex. A
//! write error never fails a read: it is counted, and the first one is
//! logged.
//!
//! Without `--read-trace` nothing is armed, and every hook is one
//! thread-local flag check.

use super::{ErrorCode, Result, rpc_reads::ReadError};
use arkiv_db_storage::trace::{self, Armed, Trace};
use serde_json::{Value as Json, json};
use std::{
    cell::RefCell,
    fmt::Write as _,
    fs::{File, OpenOptions},
    io::Write as _,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// The longest text a line keeps of a query, value or message, in
/// characters.
const TEXT_CAP: usize = 512;

/// The trace file and the per-read list cap (`--read-trace-events`).
pub struct ReadTrace {
    path: PathBuf,
    file: Mutex<File>,
    events: usize,
    failures: AtomicU64,
}

impl std::fmt::Debug for ReadTrace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReadTrace")
            .field("path", &self.path)
            .field("events", &self.events)
            .finish_non_exhaustive()
    }
}

impl ReadTrace {
    /// Events and backend reads listed per read unless set.
    pub const DEFAULT_EVENTS: usize = 4096;
    /// The largest `--read-trace-events`: about 16 MiB of lists held by
    /// one running read.
    pub const MAX_EVENTS: usize = 262_144;

    /// Opens `path` for appending, creating it, with `events` (at most
    /// [`Self::MAX_EVENTS`]; 0 lists nothing) events and backend reads
    /// listed per read.
    pub fn open(path: &Path, events: usize) -> Result<Self> {
        if events > Self::MAX_EVENTS {
            return Err(ErrorCode::InvalidRequest.into());
        }
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map_err(|error| {
                ErrorCode::StorageUnavailable
                    .caused_by(format_args!("read trace {}: {error}", path.display()))
            })?;
        Ok(Self {
            path: path.to_owned(),
            file: Mutex::new(file),
            events,
            failures: AtomicU64::new(0),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Lines that could not be written.
    pub fn failures(&self) -> u64 {
        self.failures.load(Relaxed)
    }

    /// Appends one line. A failure is counted and the first one logged.
    fn append(&self, line: &str) {
        let mut file = self.file.lock().unwrap_or_else(|e| e.into_inner());
        if let Err(error) = file.write_all(line.as_bytes())
            && self.failures.fetch_add(1, Relaxed) == 0
        {
            eprintln!(
                "signed node: read trace {}: {error}; reads go on untraced where writing fails, \
                 and later failures are not logged",
                self.path.display()
            );
        }
    }
}

/// What the node's own read path notes about the traced read on this
/// thread.
#[derive(Default)]
struct Notes {
    height: Option<u64>,
    units: Option<u64>,
    lock_wait: Option<Duration>,
    /// The code and message of a refusal answered inside a JSON-RPC
    /// response.
    refusal: Option<(String, Option<String>)>,
    /// How an `ORDER BY` page was read: the last walk it started.
    sort: Option<&'static str>,
}

thread_local! {
    // Boxed: every thread of the process carries this slot.
    static NOTES: RefCell<Option<Box<Notes>>> = const { RefCell::new(None) };
}

fn note(write: impl FnOnce(&mut Notes)) {
    if !trace::active() {
        return;
    }
    NOTES.with(|notes| {
        if let Ok(mut notes) = notes.try_borrow_mut()
            && let Some(notes) = notes.as_mut()
        {
            write(notes);
        }
    });
}

/// The height of the snapshot a traced read pinned (the last one, if it
/// pins several).
pub(crate) fn note_height(height: u64) {
    note(|notes| notes.height = Some(height));
}

/// Metered read units a traced read was charged by one receipt.
pub(crate) fn note_units(units: u64) {
    note(|notes| *notes.units.get_or_insert(0) += units);
}

/// The walk a traced `ORDER BY` page starts: `fetch` (fetch-and-sort),
/// `index` (the sort attribute's index) or `fallback` (fetch-and-sort after
/// an index walk spent its allowance). The last one noted is written.
pub(crate) fn note_sort(path: &'static str) {
    note(|notes| notes.sort = Some(path));
}

/// The node lock wait of a traced read, measured from `started` (which the
/// caller takes only while [`trace::active`]).
pub(crate) fn note_lock_wait(started: Instant) {
    let waited = started.elapsed();
    note(|notes| *notes.lock_wait.get_or_insert(Duration::ZERO) += waited);
}

/// A refusal a traced JSON-RPC read answers inside its response.
pub(crate) fn note_refusal(error: &ReadError) {
    note(|notes| {
        notes.refusal = Some(match error {
            ReadError::Node(error) => (error.code.as_str().to_owned(), None),
            ReadError::Query(error) => (
                format!("query:{}", error.kind.name()),
                Some(clip(&error.message)),
            ),
        });
    });
}

/// `text`, cut to [`TEXT_CAP`] characters.
pub(crate) fn clip(text: &str) -> String {
    match text.char_indices().nth(TEXT_CAP) {
        Some((end, _)) => text[..end].to_owned(),
        None => text.to_owned(),
    }
}

/// `value` with every string cut to [`TEXT_CAP`] characters.
fn clip_json(value: &Json) -> Json {
    match value {
        Json::String(text) => Json::String(clip(text)),
        Json::Array(items) => Json::Array(items.iter().map(clip_json).collect()),
        Json::Object(members) => Json::Object(
            members
                .iter()
                .map(|(name, value)| (clip(name), clip_json(value)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// What a JSON-RPC detached read asked: its query (cut to [`TEXT_CAP`]
/// characters, with its full length), options and key; a cursor only as
/// `true`.
pub(crate) fn rpc_request(method: &str, params: &Json) -> Json {
    let args = params.as_array();
    let arg = |i: usize| args.and_then(|args| args.get(i)).unwrap_or(&Json::Null);
    let option = |options: &Json, name: &str| options.get(name).map_or(Json::Null, clip_json);
    let query = |text: &Json| match text.as_str() {
        Some(text) => (json!(clip(text)), json!(text.len())),
        None => (clip_json(text), Json::Null),
    };
    match method {
        "arkiv_query" => {
            let (text, length) = query(arg(0));
            let options = arg(1);
            json!({
                "query": text,
                "queryLength": length,
                "atBlock": option(options, "atBlock"),
                "limit": option(options, "limit"),
                "offset": option(options, "offset"),
                "cursor": options.get("cursor").is_some(),
                "select": option(options, "select"),
            })
        }
        "arkiv_getEntity" => json!({"key": clip_json(arg(0)), "block": clip_json(arg(1))}),
        "arkiv_getEntityCount" => {
            let options = arg(0);
            let (text, length) = query(options.get("query").unwrap_or(&Json::Null));
            json!({"query": text, "queryLength": length, "block": option(options, "block")})
        }
        _ => clip_json(params),
    }
}

/// A detached read's output, as a trace line summarizes it.
pub(crate) trait Traced {
    /// The refusal the output answers with, if any, and a summary of what
    /// it returned.
    fn summary(&self, label: &str) -> (Option<String>, Json);
}

/// The bytes of `value` as JSON.
fn json_len(value: &Json) -> usize {
    struct Count(usize);
    impl std::io::Write for Count {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 += bytes.len();
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count(0);
    let _ = serde_json::to_writer(&mut count, value);
    count.0
}

/// A REST read's body.
impl Traced for Json {
    fn summary(&self, _label: &str) -> (Option<String>, Json) {
        (None, json!({"bytes": json_len(self)}))
    }
}

/// A JSON-RPC response, or `None` to forward the request.
impl Traced for Option<Json> {
    fn summary(&self, label: &str) -> (Option<String>, Json) {
        let Some(response) = self else {
            return (Some("Forwarded".into()), Json::Null);
        };
        if let Some(error) = response.get("error") {
            return (Some(format!("rpc:{}", error["code"])), Json::Null);
        }
        let bytes = json_len(response);
        let result = &response["result"];
        let count = |value: &Json| {
            value
                .as_u64()
                .or_else(|| value.as_str().and_then(crate::text::quantity))
        };
        let summary = match label {
            "arkiv_getEntity" => json!({"entities": u8::from(!result.is_null()), "bytes": bytes}),
            "arkiv_getEntityCount" => json!({"count": count(result), "bytes": bytes}),
            _ => json!({
                "entities": result["data"].as_array().map(Vec::len),
                "count": result.get("count").and_then(count),
                "cursor": result.get("cursor").is_some(),
                "bytes": bytes,
            }),
        };
        (None, summary)
    }
}

/// A detached read to trace, set up when it is admitted.
pub(crate) struct Recording {
    trace: Arc<ReadTrace>,
    label: String,
    request: Json,
    admitted: Instant,
    deadline: Duration,
}

impl Recording {
    pub(crate) fn new(
        trace: Arc<ReadTrace>,
        label: &str,
        request: Json,
        deadline: Duration,
    ) -> Self {
        Self {
            trace,
            label: label.to_owned(),
            request,
            admitted: Instant::now(),
            deadline,
        }
    }

    /// Arms the collectors on this thread, the one that runs the read.
    pub(crate) fn start(self) -> Running {
        let queued = self.admitted.elapsed();
        let notes = NOTES.with(|notes| notes.replace(Some(Box::default())));
        let armed = trace::arm(self.trace.events);
        Running {
            recording: self,
            queued,
            started: Instant::now(),
            cpu: thread_cpu(),
            armed: Some(armed),
            suspended: notes,
        }
    }
}

/// A traced read running on this thread. It writes its line when
/// [`finish`](Self::finish)ed, or, as `Panicked`, when dropped unfinished.
pub(crate) struct Running {
    recording: Recording,
    queued: Duration,
    started: Instant,
    cpu: Option<Duration>,
    /// `None` once the line is written.
    armed: Option<Armed>,
    /// Notes of a read this one interrupted on the thread (none in practice).
    suspended: Option<Box<Notes>>,
}

/// How a traced read ended.
pub(crate) enum Ending<'a, T> {
    /// The job returned this.
    Returned(&'a Result<T>),
    /// Its interrupt was raised: the deadline passed or the client left.
    Interrupted,
}

impl Running {
    pub(crate) fn finish<T: Traced>(mut self, ending: Ending<'_, T>) {
        let (ok, result) = match ending {
            Ending::Returned(Ok(output)) => output.summary(&self.recording.label),
            Ending::Returned(Err(error)) => (Some(error.code.as_str().to_owned()), Json::Null),
            Ending::Interrupted => {
                let code = if self.recording.admitted.elapsed() >= self.recording.deadline {
                    ErrorCode::ReadDeadlineExceeded.as_str()
                } else {
                    "Abandoned"
                };
                (Some(code.to_owned()), Json::Null)
            }
        };
        self.write(ok, result);
    }

    fn write(&mut self, ok: Option<String>, result: Json) {
        let Some(armed) = self.armed.take() else {
            return;
        };
        let trace = armed.finish();
        let notes = NOTES
            .with(|notes| notes.replace(self.suspended.take()))
            .unwrap_or_default();
        let elapsed = self.started.elapsed();
        let cpu = self
            .cpu
            .zip(thread_cpu())
            .map(|(start, end)| end.saturating_sub(start));
        // A refusal noted inside a JSON-RPC response names it better than
        // the response's numeric code.
        let (ok, error) = match (ok, notes.refusal) {
            (Some(code), Some((noted, message))) if code.starts_with("rpc:") => {
                (Some(noted), message)
            }
            (ok, _) => (ok, None),
        };
        let line = render(&Line {
            label: &self.recording.label,
            request: &self.recording.request,
            ok: ok.as_deref(),
            error: error.as_deref(),
            elapsed,
            queued: self.queued,
            lock: notes.lock_wait,
            cpu,
            height: notes.height,
            result: &result,
            units: notes.units,
            sort: notes.sort,
            trace: &trace,
        });
        self.recording.trace.append(&line);
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.write(Some("Panicked".into()), Json::Null);
    }
}

/// Everything one line says.
struct Line<'a> {
    label: &'a str,
    request: &'a Json,
    ok: Option<&'a str>,
    error: Option<&'a str>,
    elapsed: Duration,
    queued: Duration,
    lock: Option<Duration>,
    cpu: Option<Duration>,
    height: Option<u64>,
    result: &'a Json,
    units: Option<u64>,
    sort: Option<&'a str>,
    trace: &'a Trace,
}

fn ms(duration: Duration) -> String {
    format!("{:.3}", duration.as_secs_f64() * 1000.0)
}

fn or_null<T: ToString>(value: Option<T>) -> String {
    value.map_or_else(|| "null".to_owned(), |value| value.to_string())
}

/// The line, newline included.
fn render(line: &Line<'_>) -> String {
    let trace = line.trace;
    let mut out = String::with_capacity(2048 + 48 * trace.events().len() + 24 * trace.io().len());
    let text = |value: &str| Json::from(value).to_string();
    let t = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis());
    let _ = write!(
        out,
        "{{\"t\":{t},\"label\":{},\"request\":{},\"ok\":{},\"error\":{},\"ms\":{},\
         \"queueMs\":{},\"lockMs\":{},\"cpuMs\":{},\"height\":{},\"result\":{},\"units\":{},\
         \"sort\":{},",
        text(line.label),
        line.request,
        line.ok.map_or_else(|| "true".to_owned(), text),
        line.error.map_or_else(|| "null".to_owned(), text),
        ms(line.elapsed),
        ms(line.queued),
        or_null(line.lock.map(ms)),
        or_null(line.cpu.map(ms)),
        or_null(line.height),
        line.result,
        or_null(line.units),
        line.sort.map_or_else(|| "null".to_owned(), text),
    );
    trace.write_json(&mut out);
    out.push_str("}\n");
    out
}

/// CPU time of this thread so far.
#[cfg(unix)]
fn thread_cpu() -> Option<Duration> {
    let now = rustix::time::clock_gettime(rustix::time::ClockId::ThreadCPUTime);
    Some(Duration::new(
        u64::try_from(now.tv_sec).ok()?,
        u32::try_from(now.tv_nsec).ok()?,
    ))
}

#[cfg(not(unix))]
fn thread_cpu() -> Option<Duration> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::signed::rpc_reads::{QueryError, QueryErrorKind};

    /// A fresh directory, removed when dropped.
    struct Temp(PathBuf);

    impl Temp {
        fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("read-trace-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn file(&self) -> PathBuf {
            self.0.join("trace.jsonl")
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn lines(path: &Path) -> Vec<Json> {
        std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn recording(trace: &Arc<ReadTrace>, label: &str) -> Recording {
        Recording::new(
            trace.clone(),
            label,
            json!({"query": "n = 1"}),
            Duration::from_secs(30),
        )
    }

    #[test]
    fn a_finished_read_writes_one_line_with_its_notes_and_storage_counts() {
        let dir = Temp::new("finished");
        let path = dir.file();
        let trace = Arc::new(ReadTrace::open(&path, 2).unwrap());
        let running = recording(&trace, "arkiv_query").start();
        assert!(trace::active());
        note_height(7);
        note_units(5);
        note_units(6);
        note_lock_wait(Instant::now());
        trace::cache_hit(
            trace::Map {
                slot: 5,
                name: "terms",
            },
            trace::Object::Branch,
        );
        let output: Result<Option<Json>> = Ok(Some(json!({
            "jsonrpc": "2.0", "id": 1,
            "result": {"data": [{"key": "0x01"}, {"key": "0x02"}], "blockNumber": "0x7",
                       "count": "0x2a", "cursor": "0xab"},
        })));
        running.finish(Ending::Returned(&output));
        assert!(!trace::active());
        // Notes outside a traced read go nowhere.
        note_height(9);
        let [line] = &lines(&path)[..] else {
            panic!("one line")
        };
        assert_eq!(line["label"], "arkiv_query");
        assert_eq!(line["request"], json!({"query": "n = 1"}));
        assert_eq!(line["ok"], true);
        assert_eq!(line["error"], Json::Null);
        assert_eq!(line["height"], 7);
        assert_eq!(line["units"], 11);
        assert!(line["lockMs"].as_f64().unwrap() >= 0.0);
        assert!(line["ms"].as_f64().unwrap() >= 0.0);
        assert!(line["t"].as_u64().unwrap() > 1_700_000_000_000);
        assert_eq!(line["result"]["entities"], 2);
        assert_eq!(line["result"]["count"], 42);
        assert_eq!(line["result"]["cursor"], true);
        assert!(line["result"]["bytes"].as_u64().unwrap() > 50);
        assert_eq!(line["maps"]["terms"]["nodeHits"], 1);
        assert_eq!(line["maps"]["terms"]["branchHits"], 1);
        assert_eq!(line["eventsDropped"], 0);
        #[cfg(unix)]
        assert!(line["cpuMs"].as_f64().is_some());
        assert_eq!(trace.failures(), 0);
    }

    #[test]
    fn refusals_interrupts_and_panics_are_traced_with_their_code() {
        let dir = Temp::new("refused");
        let path = dir.file();
        let trace = Arc::new(ReadTrace::open(&path, 2).unwrap());
        // A query refusal answered inside the JSON-RPC response.
        let running = recording(&trace, "arkiv_query").start();
        note_refusal(&ReadError::Query(QueryError::new(
            QueryErrorKind::Limits,
            "the read budget is exhausted",
        )));
        let refused: Result<Option<Json>> = Ok(Some(
            json!({"jsonrpc": "2.0", "id": 1, "error": {"code": -32004}}),
        ));
        running.finish(Ending::Returned(&refused));
        // A node error returned by the job.
        let failed: Result<Json> = Err(ErrorCode::HistoryPruned.into());
        recording(&trace, "query/eq")
            .start()
            .finish(Ending::Returned(&failed));
        // An interrupt before the deadline: the client left.
        recording(&trace, "state/explore")
            .start()
            .finish::<Json>(Ending::Interrupted);
        // An interrupt after it.
        let mut late = recording(&trace, "query/range");
        late.deadline = Duration::ZERO;
        late.start().finish::<Json>(Ending::Interrupted);
        // A job that panics.
        let unwound = std::panic::catch_unwind(|| {
            let _running = recording(&trace, "arkiv_getEntity").start();
            panic!("read failed");
        });
        assert!(unwound.is_err());
        assert!(!trace::active());
        let lines = lines(&path);
        let ends: Vec<_> = lines
            .iter()
            .map(|line| {
                (
                    line["label"].clone(),
                    line["ok"].clone(),
                    line["error"].clone(),
                )
            })
            .collect();
        assert_eq!(
            ends,
            [
                (
                    json!("arkiv_query"),
                    json!("query:limits"),
                    json!("the read budget is exhausted")
                ),
                (json!("query/eq"), json!("HistoryPruned"), Json::Null),
                (json!("state/explore"), json!("Abandoned"), Json::Null),
                (
                    json!("query/range"),
                    json!("ReadDeadlineExceeded"),
                    Json::Null
                ),
                (json!("arkiv_getEntity"), json!("Panicked"), Json::Null),
            ]
        );
    }

    #[test]
    fn rpc_requests_are_described_without_cursors_and_with_clipped_text() {
        let long = "a".repeat(600);
        let described = rpc_request(
            "arkiv_query",
            &json!([long, {"limit": 5, "cursor": "0xsecret", "atBlock": "0x10"}]),
        );
        assert_eq!(described["query"].as_str().unwrap().len(), TEXT_CAP);
        assert_eq!(described["queryLength"], 600);
        assert_eq!(described["cursor"], true);
        assert_eq!(described["limit"], 5);
        assert_eq!(described["atBlock"], "0x10");
        assert_eq!(described["offset"], Json::Null);
        assert!(!described.to_string().contains("secret"));
        assert_eq!(
            rpc_request("arkiv_getEntity", &json!(["0xab"])),
            json!({"key": "0xab", "block": null})
        );
        assert_eq!(
            rpc_request(
                "arkiv_getEntityCount",
                &json!([{"query": "n = 1", "block": 3}])
            ),
            json!({"query": "n = 1", "queryLength": 5, "block": 3})
        );
        // Multi-byte text is cut on a character boundary.
        assert_eq!(clip(&"é".repeat(600)).chars().count(), TEXT_CAP);
    }

    #[test]
    fn caps_above_the_maximum_and_unwritable_paths_are_refused() {
        let dir = Temp::new("refusals");
        let path = dir.file();
        assert!(ReadTrace::open(&path, ReadTrace::MAX_EVENTS + 1).is_err());
        assert!(ReadTrace::open(&path, 0).is_ok());
        let error = ReadTrace::open(&path.join("below-a-file"), 1).unwrap_err();
        assert_eq!(error.code, ErrorCode::StorageUnavailable);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_write_failure_is_counted_and_never_fails_the_read() {
        let trace = Arc::new(ReadTrace::open(Path::new("/dev/full"), 1).unwrap());
        for _ in 0..2 {
            let ok: Result<Json> = Ok(json!({}));
            recording(&trace, "query/eq")
                .start()
                .finish(Ending::Returned(&ok));
        }
        assert_eq!(trace.failures(), 2);
    }
}
