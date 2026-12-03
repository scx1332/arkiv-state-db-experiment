//! Detached reads: heavy full-node reads evaluated outside the node lock.
//!
//! The node lock serializes production, admission and every other request.
//! A read whose cost grows with the state (`arkiv_query`, `arkiv_getEntity`,
//! `arkiv_getEntityCount`, equality and range proofs, the state tree
//! explorer) holds it only to check heights and capture what it needs: a
//! pinned [`arkiv_db::Snapshot`] plus identity and limits. It then
//! evaluates on a blocking thread after releasing the lock, so status,
//! light reads and block production proceed meanwhile.
//!
//! Once admitted, a read waits out a momentary holder of the lock (a block
//! being produced or imported, headers being appended, another request) to
//! capture, for about a second (`Runtime::read_node`), instead of answering
//! `ServerBusy` at once. It polls rather than queueing on the lock, in turn
//! with other reads, and does not try while block production or a
//! follower's sync waits for it (`Runtime::write_node`), so reads never hold
//! up those writers by more than the holder they find.
//!
//! The captured snapshot is a consistent view while blocks are produced:
//! it fixes the state header (every map root) of a published height, and
//! every trie node below those roots is a content-addressed, hash-verified,
//! committed object that later commits never change or delete. The read pins
//! its height against retention for as long as it runs. Its object reads
//! share one redb read transaction, begun by the first of them (a read
//! session, `arkiv_db_storage::session`, open for the job on its blocking
//! thread and ended with it); an object that transaction does not hold is
//! read in a new one, as outside a session. The decoded-node cache is keyed
//! by object id and shared by all snapshots. A detached read therefore
//! returns what the same read would have returned under the lock at the
//! moment it was captured.
//!
//! Reads never open a write transaction. redb itself may write from a read:
//! after each durable commit it frees superseded pages in a non-durable
//! epilogue commit whose few pages stay in its write buffer, and the next
//! page-cache miss under cache pressure writes them to the file (best
//! effort, no sync, no header change). That is why the first heavy read
//! after a commit changes `node.redb`'s mtime; durable state and roots are
//! untouched, and redb runs this concurrently with its writer by design.
//!
//! Detached reads are bounded twice:
//!
//! - **Concurrency.** At most [`ReadLimits::concurrency`] run at once;
//!   another is refused immediately with `ServerBusy` (HTTP 429), before it
//!   touches the node lock. Waiting would only queue work behind reads that
//!   may run until their deadline.
//! - **Deadline and departure.** A read runs at most
//!   [`ReadLimits::deadline`]; then it is answered `ReadDeadlineExceeded`
//!   (HTTP 503). If the caller goes away first, the read is abandoned. In
//!   both cases its [`Interrupt`] is raised; its metered walk (an
//!   interruptible budget) stops at the next charge and releases its
//!   permit.
//!
//! Their units are metered and traced either way, but by default they
//! refuse nothing: the deadline is the one bound of an SDK read's work.
//! With `--read-budget-units N` ([`ReadLimits::budget`]) an SDK read is
//! also refused once it is charged more than `N` units, or before it
//! starts when an estimate shows it would be (see [`super::rpc_reads`]).
//! Proofs keep their own fixed unit bound.
//!
//! With `--read-trace FILE` every admitted detached read also writes one
//! line to that file when its job ends ([`super::read_trace`]): what it
//! asked, how it ended, and what it read. The collectors are armed on the
//! blocking thread that runs the job, which does all of its reading there.
//! A read refused at admission (`ServerBusy`) reads nothing and is not
//! traced.

use super::{
    ErrorCode, Result,
    read_trace::{Ending, ReadTrace, Recording, Traced},
};
use arkiv_db::Interrupt;
use serde_json::Value as Json;
use std::{
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Bounds of detached reads, set by `--read-concurrency`,
/// `--read-deadline-secs`, `--read-budget-units`, `--read-max-groups`,
/// `--read-max-literals` and `--read-max-offset`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadLimits {
    /// Detached reads evaluated at once (1 to [`Self::MAX_CONCURRENCY`]).
    pub concurrency: usize,
    /// Wall-clock limit of one detached read (1 s to [`Self::MAX_DEADLINE`],
    /// [`Self::DEFAULT_DEADLINE`] unless set).
    pub deadline: Duration,
    /// Most units one `arkiv_query`, `arkiv_getEntity` or
    /// `arkiv_getEntityCount` may be charged ([`Self::MIN_BUDGET`] to
    /// [`Self::MAX_BUDGET`]): a read that would be charged more is refused
    /// as `limits`, midway or, from an estimate, before it starts. `None`,
    /// the default, refuses no read for units: they are still charged and
    /// traced, and the deadline alone stops a long read.
    pub budget: Option<u64>,
    /// Most AND-groups `arkiv_query` and `arkiv_getEntityCount` evaluate on
    /// the index (1 to [`Self::MAX_GROUPS`]); `None` keeps the genesis
    /// `max_groups`. A node-local admission bound of reads only: block
    /// execution never runs these queries, so it changes no consensus rule.
    pub max_groups: Option<usize>,
    /// Most literals in one AND-group of those reads (1 to
    /// [`Self::MAX_LITERALS`]); `None` keeps the genesis `max_literals`.
    pub max_literals: Option<usize>,
    /// Most matches an `arkiv_query` `offset` may skip
    /// ([`Self::DEFAULT_MAX_OFFSET`] unless set); a larger one is refused
    /// before the read is planned. `None` (`--read-max-offset 0`) leaves
    /// offsets to the deadline (and the budget, when one is set).
    pub max_offset: Option<u64>,
}

impl Default for ReadLimits {
    fn default() -> Self {
        Self {
            concurrency: 4,
            deadline: Self::DEFAULT_DEADLINE,
            budget: None,
            max_groups: None,
            max_literals: None,
            max_offset: Some(Self::DEFAULT_MAX_OFFSET),
        }
    }
}

impl ReadLimits {
    pub const MAX_CONCURRENCY: usize = 64;
    pub const DEFAULT_DEADLINE: Duration = Duration::from_secs(15);
    pub const MAX_DEADLINE: Duration = Duration::from_secs(3600);
    /// The bounds of a set `budget`. Below a million units ordinary pages
    /// of large entities are refused; a trillion is more than any read
    /// is charged within [`Self::MAX_DEADLINE`].
    pub const MIN_BUDGET: u64 = 1_000_000;
    pub const MAX_BUDGET: u64 = 1_000_000_000_000;
    /// The SDK query parser's own bounds: a query expands to at most 64
    /// groups and 256 literals in all.
    pub const MAX_GROUPS: usize = 64;
    pub const MAX_LITERALS: usize = 256;
    /// The default `max_offset`. An offset walk passes about 15,000 matches
    /// a second on the 16.8-million-entity Sourcify store, so this one
    /// answers in about 7 s, inside the 15-second deadline.
    pub const DEFAULT_MAX_OFFSET: u64 = 100_000;
    /// Most rows of one engine page of an SDK read. An offset or `ORDER BY`
    /// walk reads its matches in pages this large instead of the genesis
    /// `max_page` (64), so a group's plan (a range's terms, in particular)
    /// is made once per 16,384 matches, not once per 64. Rows, order,
    /// cursors and counts are unchanged; only fewer units are charged.
    pub const WALK_PAGE: usize = 16_384;

    pub fn validate(&self) -> Result<()> {
        if !(1..=Self::MAX_CONCURRENCY).contains(&self.concurrency)
            || !(Duration::from_secs(1)..=Self::MAX_DEADLINE).contains(&self.deadline)
            || self
                .budget
                .is_some_and(|units| !(Self::MIN_BUDGET..=Self::MAX_BUDGET).contains(&units))
            || self
                .max_groups
                .is_some_and(|groups| !(1..=Self::MAX_GROUPS).contains(&groups))
            || self
                .max_literals
                .is_some_and(|literals| !(1..=Self::MAX_LITERALS).contains(&literals))
        {
            return Err(ErrorCode::InvalidRequest.into());
        }
        Ok(())
    }

    /// The query bounds an SDK read is admitted against: `genesis` with
    /// `max_groups` and `max_literals` replaced where these limits set them,
    /// and pages of up to [`Self::WALK_PAGE`] rows.
    pub fn query_limits(&self, genesis: &arkiv_db::Limits) -> arkiv_db::QueryLimits {
        arkiv_db::QueryLimits {
            max_groups: self.max_groups.unwrap_or(genesis.max_groups),
            max_literals: self.max_literals.unwrap_or(genesis.max_literals),
            max_page: genesis.max_page.max(Self::WALK_PAGE),
        }
    }
}

/// The admission gate of detached reads.
pub(super) struct Reads {
    limits: ReadLimits,
    permits: Arc<Semaphore>,
    /// Where detached reads are traced (`--read-trace`); set once, at start.
    trace: OnceLock<Arc<ReadTrace>>,
}

impl Reads {
    pub(super) fn new(limits: ReadLimits) -> Result<Self> {
        limits.validate()?;
        Ok(Self {
            limits,
            permits: Arc::new(Semaphore::new(limits.concurrency)),
            trace: OnceLock::new(),
        })
    }

    /// Traces every detached read admitted from now on to `trace`. Refused
    /// if a trace is already set.
    pub(super) fn set_trace(&self, trace: ReadTrace) -> Result<()> {
        self.trace
            .set(Arc::new(trace))
            .map_err(|_| ErrorCode::InvalidRequest.into())
    }

    pub(super) fn trace(&self) -> Option<&ReadTrace> {
        self.trace.get().map(|trace| &**trace)
    }

    pub(super) fn limits(&self) -> ReadLimits {
        self.limits
    }

    /// Detached reads holding a permit, including abandoned ones that have
    /// not reached their next charge yet.
    pub(super) fn in_flight(&self) -> usize {
        self.limits.concurrency - self.permits.available_permits()
    }

    /// Admits one detached read, or refuses it at once with `ServerBusy`.
    pub(super) fn admit(&self) -> Result<Admitted> {
        let permit = self
            .permits
            .clone()
            .try_acquire_owned()
            .map_err(|_| ErrorCode::ServerBusy)?;
        Ok(Admitted {
            permit,
            deadline: self.limits.deadline,
            trace: self.trace.get().cloned(),
            request: Json::Null,
        })
    }
}

/// One admitted detached read.
pub(super) struct Admitted {
    permit: OwnedSemaphorePermit,
    deadline: Duration,
    trace: Option<Arc<ReadTrace>>,
    /// What the read asked, for its trace line.
    request: Json,
}

/// Raises the read's interrupt when the awaiting request goes away: the
/// client disconnected, the deadline passed or the read finished (then the
/// flag is no longer observed).
struct RaiseOnDrop(Interrupt);

impl Drop for RaiseOnDrop {
    fn drop(&mut self) {
        self.0.raise();
    }
}

impl Admitted {
    /// Says what the read asks, for its trace line. `describe` runs only
    /// when the node traces reads.
    pub(super) fn describe(mut self, describe: impl FnOnce() -> Json) -> Self {
        if self.trace.is_some() {
            self.request = describe();
        }
        self
    }

    /// Runs `job` on a blocking thread inside an interrupt scope, holding
    /// the permit until the job returns. `job` captures under the node lock,
    /// releases it and evaluates; its metered reads must use interruptible
    /// budgets. `label` names the read in the log line of an interrupted one
    /// and in its trace line.
    pub(super) async fn run<T: Traced + Send + 'static>(
        self,
        label: &str,
        job: impl FnOnce() -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let interrupt = Interrupt::new();
        let _raise = RaiseOnDrop(interrupt.clone());
        let recording = self
            .trace
            .map(|trace| Recording::new(trace, label, self.request, self.deadline));
        let label = label.to_owned();
        let permit = self.permit;
        let worker = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            // The job reads on this thread only, so the trace is armed here,
            // and its object reads share one store read transaction until
            // the job ends (declared after the permit, so it ends first).
            let _session = arkiv_db_storage::session::begin();
            let running = recording.map(Recording::start);
            let started = Instant::now();
            let result = interrupt.scope(job);
            if interrupt.is_raised() {
                eprintln!(
                    "signed node: {label} read interrupted after {} ms",
                    started.elapsed().as_millis()
                );
                if let Some(running) = running {
                    running.finish::<T>(Ending::Interrupted);
                }
                return Err(ErrorCode::ReadDeadlineExceeded.into());
            }
            if let Some(running) = running {
                running.finish(Ending::Returned(&result));
            }
            result
        });
        match tokio::time::timeout(self.deadline, worker).await {
            Ok(joined) => joined.unwrap_or(Err(ErrorCode::StorageUnavailable.into())),
            // `_raise` stops the abandoned job; its permit returns when it does.
            Err(_) => Err(ErrorCode::ReadDeadlineExceeded.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arkiv_db_storage::session;
    use serde_json::json;
    use std::thread::ThreadId;

    /// Whether a read session was open on the job's thread, and the thread.
    fn probe() -> Result<Json> {
        Ok(json!([
            session::active(),
            format!("{:?}", std::thread::current().id())
        ]))
    }

    /// Whether a read session is open on the blocking pool's thread now
    /// (the pool has one thread, so it is the jobs' thread), and the thread.
    async fn after() -> (bool, String) {
        tokio::task::spawn_blocking(|| {
            (
                session::active(),
                format!("{:?}", std::thread::current().id()),
            )
        })
        .await
        .unwrap()
    }

    #[test]
    fn reads_have_no_unit_budget_and_a_15_second_deadline_by_default() {
        let limits = ReadLimits::default();
        assert_eq!(limits.budget, None);
        assert_eq!(limits.deadline, Duration::from_secs(15));
        assert!(limits.validate().is_ok());
        for (budget, valid) in [
            (ReadLimits::MIN_BUDGET, true),
            (25_000_000, true),
            (ReadLimits::MAX_BUDGET, true),
            (0, false),
            (ReadLimits::MIN_BUDGET - 1, false),
            (ReadLimits::MAX_BUDGET + 1, false),
        ] {
            let limits = ReadLimits {
                budget: Some(budget),
                ..limits
            };
            assert_eq!(limits.validate().is_ok(), valid, "{budget}");
        }
    }

    #[test]
    fn a_read_session_spans_exactly_the_job() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            let reads = Reads::new(ReadLimits {
                deadline: Duration::from_secs(1),
                ..ReadLimits::default()
            })
            .unwrap();
            let thread = |value: &Json| value[1].as_str().unwrap().to_owned();

            // Answered: open inside, closed on the same thread after.
            let inside = reads.admit().unwrap().run("probe", probe).await.unwrap();
            assert_eq!(inside[0], true);
            let (open, on) = after().await;
            assert!(!open);
            assert_eq!(on, thread(&inside));

            // Refused by the job, and panicked.
            let refused: Result<Json> = reads
                .admit()
                .unwrap()
                .run("refused", || Err(ErrorCode::InvalidParams.into()))
                .await;
            assert!(refused.is_err());
            assert!(!after().await.0);
            let panicked: Result<Json> = reads
                .admit()
                .unwrap()
                .run("panicked", || panic!("job failed"))
                .await;
            assert!(panicked.is_err());
            assert!(!after().await.0);

            // Past the deadline: the client is answered at the deadline and
            // the session ends when the job does, before the next job.
            let seen = Arc::new(std::sync::Mutex::new(None::<(bool, ThreadId)>));
            let late = seen.clone();
            let past: Result<Json> = reads
                .admit()
                .unwrap()
                .run("late", move || {
                    std::thread::sleep(Duration::from_millis(1_300));
                    *late.lock().unwrap() = Some((session::active(), std::thread::current().id()));
                    Ok(Json::Null)
                })
                .await;
            assert!(past.is_err());
            let (open, on) = after().await;
            assert!(!open);
            let (was_open, job) = seen.lock().unwrap().expect("the job ran to its end");
            assert!(was_open);
            assert_eq!(format!("{job:?}"), on);
        });
    }
}
