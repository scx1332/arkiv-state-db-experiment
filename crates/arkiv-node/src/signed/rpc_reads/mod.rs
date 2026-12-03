//! Unverified SDK JSON-RPC reads, with bounded native index execution.
//!
//! Cursors retain native snapshot cursors in a bounded process-local cache. They
//! are not proofs and expire after restart or eviction; callers can restart a
//! query at its explicitly retained block height.
//!
//! `arkiv_query`, `arkiv_getEntity` and `arkiv_getEntityCount` are [planned](plan) under the node
//! lock, which checks heights and pins the snapshot, and [run](Planned::run)
//! after it is released (see [`super::reads`]). [`dispatch`] does both.
//!
//! `arkiv_query` and `arkiv_getEntityCount` evaluate with planned budgets
//! ([`Budget::planned`]): each AND-group is driven by its cheapest index
//! source and counts use stored posting sizes, so the clause order of a
//! query does not decide its cost, and the rows, cursors and counts are
//! exactly the written evaluation's. Their group and literal bounds are the
//! genesis limits unless the node's [`ReadLimits`] (`--read-max-groups`,
//! `--read-max-literals`) raise them; a query beyond them still takes the
//! bounded scan fallback (pages) or is refused (counts). Block execution
//! evaluates no SDK query, so neither choice reaches consensus. A page's
//! read also lets a group whose range or prefix run was stopped at its cap
//! re-plan once, after 2,048 candidates failed its row probes, walking up
//! to [`arkiv_db::LONG_RUN_TERMS`] terms as far as its remaining budget
//! allows beside a full page ([`long_run_terms`]), so that the run can
//! drive the rest of the page instead of a scan of rows. `arkiv_getEntity`
//! reads the record by its key (the key map, then the row) and answers what
//! the one-row `$key` query answered.
//!
//! # Units and the read budget
//!
//! Every read of a request is metered and its units traced. Only a node
//! that sets a read budget ([`ReadLimits::budget`],
//! `--read-budget-units`) refuses a read for its units: one charged more
//! than the budget, or one whose walk an estimate shows the budget cannot
//! finish, before it starts. By default there is none, and the read's
//! deadline ([`super::reads`]) is the one bound of its work. Its plans are
//! then sized as under a budget of [`READ_BUDGET`] units, the "budget" of
//! the rest of these notes, so a read that budget would serve gets the
//! same answer by the same sort path, and a read it would refuse runs on
//! with the same plan less the refusal ([`Units`]). One plan differs: a
//! page after a count or an offset walk keeps the whole long-run allowance
//! instead of what the walk left of the budget ([`Units::plan`]), since
//! nothing has to be left for its rows.
//!
//! Entities follow the user-defined-columns model: every user attribute is
//! returned, indexed or not, but a predicate on a user name only ever
//! matches an indexed one ([`arkiv_db::CellKind::Attribute`]). Refused
//! queries answer with the SDK's code table ([`QueryErrorKind`]).
//!
//! # Order, offset and count
//!
//! Without `ORDER BY` a page lists its matches in record-id order, which is
//! creation order: by block, then transaction, then operation. An `offset`
//! first walks past that many matches reading ids only, then reads on from
//! the last of them ([`Snapshot::cursor_after`]); it costs the walk, metered
//! like any other read. An offset above the node's
//! [`ReadLimits::max_offset`] (`--read-max-offset`) is refused when the read
//! is planned, before any snapshot is pinned; one beside a cursor is ignored.
//!
//! Offset and sort walks read engine pages of up to
//! [`ReadLimits::WALK_PAGE`] rows, so a group is planned once per such page
//! rather than once per genesis page. With a budget set, a walk it cannot
//! finish is refused up front, before any of it runs (`unaffordable`): an
//! offset past more matches, or a sort of more matches, than the budget
//! pays for at the least a match can be charged. The match count comes from
//! a small probe (posting sizes usually decide it); when the probe cannot,
//! the walk runs under the budget as before. Only reads that the budget
//! would have ended anyway are refused, and sooner.
//!
//! `ORDER BY name:type [ASC|DESC]` sorts by one attribute, read as one type
//! whether or not it is indexed; an entity without it, or holding another
//! type there, sorts below every value, and ties come in record-id order in
//! either direction. A sorted page is read one of two ways, with the same
//! rows ([`plan_sort`] chooses):
//!
//! - *Fetch-and-sort*, as upstream's ([`sorted_page`]): it reads the sort
//!   cell (and the key) of every match at the pinned snapshot, keeps the
//!   first `offset + limit` in order in a bounded heap, then reads the
//!   `[offset, offset + limit)` window's rows in full. Its cost grows with
//!   the match set.
//! - *From the index* ([`indexed_page`], [`Snapshot::try_sorted`]): the
//!   matches without the attribute are enumerated first (from sizes alone
//!   when every entity holds it), then the attribute's value terms are
//!   walked in the sort's direction, each record tested against the query
//!   by posting membership, until `offset + limit` matches are in order;
//!   the window's rows are then read in full by key. Its cost grows with
//!   the records the walk passes, about `(offset + limit)` times the
//!   records holding the attribute over the matches holding it. An
//!   unindexed value is a field the index does not hold, so the walk reads
//!   the row of every match outside the index and sorts those holding the
//!   attribute as a field among the rest: the index walk is exact for any
//!   attribute, and cheap when (nearly) every match holds it indexed. A
//!   range on the sort attribute in every group (the page after a value
//!   seen) starts and ends the walk at its bounds.
//!
//! The index walk is taken when its estimate (from the match count behind
//! `unaffordable`, or the bound of the smallest posting of each group when
//! that count runs out of its probe, the attribute's existence posting size
//! and the live count) is lower than fetch-and-sort's, and is allowed a few
//! times its estimated units (at most the budget) before it gives up and
//! fetch-and-sort answers with the rest. A query beyond the read bounds
//! keeps the scan fallback's fetch-and-sort. With a budget set every walk
//! is charged to it, so a sort neither path can finish within it is refused
//! as `limits`; when fetch-and-sort would be refused up front, the index
//! walk is tried first, with the whole budget, if its estimate is within
//! reach. Without one no sort is refused for its size: it is planned as one
//! the budget sorts, and fetch-and-sort, after a walk that gave up, runs to
//! its end or the read's deadline. Sorted pages have no cursor: they page
//! by `offset`, pinned with `atBlock` for a consistent order, and a
//! `cursor` beside `ORDER BY` is refused. `select.count` adds the match
//! set's size from the planned count path.

mod error;
mod syntax;
#[cfg(test)]
mod tests;

pub use error::{QueryError, QueryErrorKind, ReadError};

use super::{Error, ErrorCode, Result, host::Host, reads::ReadLimits};
use crate::{arkiv, entity_json::scalar, text::hex};
use alloy_primitives::keccak256;
use arkiv_db::{
    Budget, CellName, Cursor, Limits, OperationClass, PriceSchedule, Projection, Query,
    QueryLimits, QueryPage, RecordId, RecordKey, Row, Snapshot, SortKey, Term, TypeTag, Value,
};
use error::{Read, cursor_mismatch, limits, unknown_block};
use serde_json::{Value as Json, json};
use std::{
    cmp::Ordering,
    collections::{BTreeMap, BinaryHeap},
    ops::Bound,
    sync::{Mutex, OnceLock},
};
use syntax::parse_query;

/// The units a read is planned with when the node sets no budget
/// ([`ReadLimits::budget`]), and the budget it refused reads at before
/// (`--read-budget-units 25000000`). Unlimited reads size their plans from
/// it as a read with this budget does: the allowance of an index walk
/// before fetch-and-sort, the matches a sort takes as counted, the long
/// runs a page may walk (a fresh read's, whatever the request has spent:
/// [`Units::plan`]). A read such a budget would serve therefore gets the
/// same answer by the same sort path; a read it would have refused runs
/// on, until it answers or its deadline stops it.
pub(super) const READ_BUDGET: u64 = 25_000_000;
const RESPONSE_CAP: usize = 8 * 1024 * 1024;
/// The bytes a page's entities may take: the response cap less room for the
/// page envelope, its cursor and the JSON-RPC envelope around it.
const PAGE_BYTES: usize = RESPONSE_CAP - 4096;
const CURSOR_CAP: usize = 1024;
const GROUP_CAP: usize = 64;
const LITERAL_CAP: usize = 256;
/// The most rows the scan fallback examines for one request.
const SCAN_ROWS: usize = 4096;
/// The budget of the count that decides whether a walk is affordable
/// (`unaffordable`): enough for a count answered from posting sizes, far
/// below the read budget.
const COUNT_PROBE: u64 = 20_000;
/// The bytes of an entity key, which a sort walk reads for every match.
const KEY_BYTES: u64 = 32;
/// The `select` keys, in response order. Matches the SDK's `RpcSelect`.
const FIELDS: &[&str] = &[
    "key",
    "owner",
    "creator",
    "createdAt",
    "updatedAt",
    "expiresAt",
    "creationFlags",
    "attributeSchema",
    "attributes",
];

/// A query's `ORDER BY`: one attribute, read as one type.
#[derive(Clone, Debug, PartialEq)]
struct Order {
    name: CellName,
    tag: TypeTag,
    descending: bool,
}

impl Order {
    /// The value `row` sorts by: its cell of that name, indexed or not, when
    /// it holds the sort's type.
    fn value(&self, row: &Row) -> Option<Value> {
        row.cells
            .iter()
            .find(|(name, _)| name == &self.name)
            .map(|(_, cell)| &cell.value)
            .filter(|value| value.tag() == self.tag)
            .cloned()
    }

    /// The order of two matches: by value, a missing one below every value
    /// and the whole comparison reversed by `DESC`, then by record id
    /// ascending in either direction, which makes the order total.
    fn cmp(&self, a: (Option<&Value>, RecordId), b: (Option<&Value>, RecordId)) -> Ordering {
        let by_value = match (a.0, b.0) {
            (None, None) => Ordering::Equal,
            (None, Some(_)) => Ordering::Less,
            (Some(_), None) => Ordering::Greater,
            (Some(x), Some(y)) => x.cmp_ordered(y).unwrap_or(Ordering::Equal),
        };
        let by_value = if self.descending {
            by_value.reverse()
        } else {
            by_value
        };
        by_value.then(a.1.cmp(&b.1))
    }
}

/// A parsed `arkiv_query` string: the filter and its optional order.
#[derive(Clone, Debug, PartialEq)]
struct Statement {
    query: Query,
    order: Option<Order>,
}

#[derive(Clone)]
struct CachedCursor {
    binding: [u8; 32],
    cursor: Cursor,
}

#[derive(Default)]
struct Cursors {
    serial: u64,
    entries: BTreeMap<String, CachedCursor>,
    order: std::collections::VecDeque<String>,
}

static CURSORS: OnceLock<Mutex<Cursors>> = OnceLock::new();

/// Plans and runs an SDK read under the default read limits and a budget of
/// [`READ_BUDGET`] units, or `None` for another method. It runs where it is
/// called (under the node lock, in the JSON-RPC dispatch), with no deadline
/// to stop it, so it keeps that budget; the node serves the reads that can
/// run long detached instead ([`detached`]).
pub fn dispatch(host: &Host, method: &str, params: &Json) -> Option<Read<Json>> {
    let limits = ReadLimits {
        budget: Some(READ_BUDGET),
        ..ReadLimits::default()
    };
    plan(host, method, params, limits).map(|planned| planned.and_then(Planned::run))
}

/// The methods whose evaluation runs after the node lock is released.
pub(super) fn detached(method: &str) -> bool {
    matches!(
        method,
        "arkiv_query" | "arkiv_getEntity" | "arkiv_getEntityCount"
    )
}

/// An SDK read with every check against the node done: what is left needs
/// only the pinned snapshot it holds.
pub enum Planned {
    Ready(Json),
    Count {
        snapshot: Snapshot,
        query: Query,
        bounds: QueryLimits,
        /// The node's read budget ([`ReadLimits::budget`]).
        budget: Option<u64>,
    },
    Page(Box<PageRead>),
    /// `arkiv_getEntity`: the entity bound to a key, or `null`.
    Entity(EntityRead),
}

/// `arkiv_getEntity` with every check against the node done: the key and
/// the pinned snapshot it is read at.
pub struct EntityRead {
    snapshot: Snapshot,
    key: RecordKey,
    bounds: QueryLimits,
    /// The node's read budget ([`ReadLimits::budget`]).
    budget: Option<u64>,
}

pub struct PageRead {
    snapshot: Snapshot,
    query: Query,
    order: Option<Order>,
    limits: Limits,
    bounds: QueryLimits,
    limit: usize,
    /// Matches to skip before the page; zero on a cursor page.
    offset: u64,
    cursor: Option<Cursor>,
    selection: Selection,
    binding: [u8; 32],
    height: u64,
    /// The node's read budget ([`ReadLimits::budget`]); `None` as planned
    /// by [`plan_query`].
    budget: Option<u64>,
}

/// Validates an SDK read and pins its snapshot, or `None` for another method.
/// `reads` supplies the node's query bounds and read budget.
pub fn plan(host: &Host, method: &str, params: &Json, reads: ReadLimits) -> Option<Read<Planned>> {
    let bounds = reads.query_limits(&host.genesis.genesis.limits);
    Some(match method {
        "arkiv_query" => plan_query(host, params, bounds, reads.max_offset).map(|page| {
            Planned::Page(Box::new(PageRead {
                budget: reads.budget,
                ..page
            }))
        }),
        "arkiv_getEntity" => plan_entity(host, params, bounds, reads.budget).map(Planned::Entity),
        "arkiv_getEntityCount" => plan_count(host, params, bounds, reads.budget),
        "arkiv_getBlockTiming" => empty_params(params)
            .and_then(|()| {
                let current_block_time = host.head.timestamp_ms / 1000;
                let duration = if host.head.height == 0 {
                    0
                } else {
                    let previous = host.certificate(host.head.height - 1)?.header;
                    current_block_time.saturating_sub(previous.timestamp_ms / 1000)
                };
                Ok(Planned::Ready(json!({
                    "current_block": host.head.height,
                    "current_block_time": current_block_time,
                    "duration": duration,
                })))
            })
            .map_err(ReadError::from),
        _ => return None,
    })
}

impl Planned {
    /// Evaluates the read against its pinned snapshot. Its metered reads stop
    /// early when an enclosing [`arkiv_db::Interrupt`] is raised.
    pub fn run(self) -> Read<Json> {
        match self {
            Self::Ready(value) => Ok(value),
            Self::Count {
                snapshot,
                query,
                bounds,
                budget,
            } => {
                let n = count_matches(&snapshot, &query, bounds, &mut Units::new(budget))?;
                if n > 9_007_199_254_740_991 {
                    return Err(limits("the count exceeds the JSON safe-integer range").into());
                }
                Ok(json!(n))
            }
            Self::Page(page) => page.run(),
            Self::Entity(entity) => entity.run(),
        }
    }
}

/// The budget of one native read: `units`, interruptible, planned, admitted
/// against `bounds`.
fn read_budget(units: u64, bounds: QueryLimits) -> Budget {
    Budget::limit(units)
        .interruptible()
        .planned()
        .with_query_limits(bounds)
}

fn exhausted() -> ReadError {
    limits("the read budget is exhausted").into()
}

/// What a request may still spend, its every read charged here. With a
/// budget (`limited`) `left` is what remains of it, and a read that would
/// spend more is refused. Without one `left` counts down from
/// [`READ_BUDGET`] (never below zero) and refuses nothing: the reads run
/// unlimited and are stopped by the read's interrupt alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Units {
    left: u64,
    limited: bool,
}

impl Units {
    /// A request under the node's `budget`, or unlimited with `None`.
    fn new(budget: Option<u64>) -> Self {
        Self {
            left: budget.unwrap_or(READ_BUDGET),
            limited: budget.is_some(),
        }
    }

    /// A budget of exactly `units`, as of a probe.
    const fn limit(units: u64) -> Self {
        Self {
            left: units,
            limited: true,
        }
    }

    /// The budget, `None` when there is none.
    fn budget(self) -> Option<u64> {
        self.limited.then_some(self.left)
    }

    /// The units the next page's plan is sized with ([`long_run_terms`]):
    /// what is left of a budget, so that a walk leaves room for the page's
    /// rows; all of [`READ_BUDGET`] without one, where nothing has to be
    /// left. A read that has spent more than [`READ_BUDGET`] on its count
    /// or offset walk therefore still plans its page by the range's
    /// postings instead of testing the range row by row.
    fn plan(self) -> u64 {
        if self.limited { self.left } else { READ_BUDGET }
    }

    /// The engine budget of the next native read: what is left, or no
    /// limit; interruptible, planned, admitted against `bounds`.
    fn read(self, bounds: QueryLimits) -> Budget {
        if self.limited {
            read_budget(self.left, bounds)
        } else {
            Budget::unlimited()
                .interruptible()
                .planned()
                .with_query_limits(bounds)
        }
    }

    /// Charges a read's spent units.
    fn charge(&mut self, receipt: &arkiv_db::Receipt) -> Read<()> {
        super::read_trace::note_units(receipt.spent.units());
        self.spend(receipt.spent.units())
    }

    /// Takes `units` from what is left: refused past a budget, and down to
    /// zero at most without one.
    fn spend(&mut self, units: u64) -> Read<()> {
        self.left = if self.limited {
            self.left.checked_sub(units).ok_or_else(exhausted)?
        } else {
            self.left.saturating_sub(units)
        };
        Ok(())
    }
}

/// How many live entities match `query`, by the planned count (posting
/// sizes where they decide it), charged to `units`.
fn count_matches(
    snapshot: &Snapshot,
    query: &Query,
    bounds: QueryLimits,
    units: &mut Units,
) -> Read<u64> {
    match snapshot
        .try_count(arkiv::entity_namespace(), query, units.read(bounds))
        .map_err(Error::from)?
    {
        Ok(count) => {
            units.charge(&count.receipt)?;
            Ok(count.value)
        }
        // Before the entity namespace exists there are no entities.
        Err(r) if r.reason == arkiv_db::Rejection::UnknownNamespace => Ok(0),
        Err(r) => Err(read_error(r)),
    }
}

/// One native page of entities, charged to `units`, or `None` before the
/// entity namespace exists. `long_runs`: the value terms its re-planned
/// groups may walk ([`long_run_terms`]).
#[allow(clippy::too_many_arguments)]
fn native_page(
    snapshot: &Snapshot,
    query: &Query,
    projection: &Projection,
    limit: usize,
    cursor: Option<&Cursor>,
    bounds: QueryLimits,
    long_runs: u64,
    units: &mut Units,
) -> Read<Option<QueryPage>> {
    match snapshot
        .try_query(
            arkiv::entity_namespace(),
            query,
            projection,
            limit,
            cursor,
            units.read(bounds).walk_long_runs(long_runs),
        )
        .map_err(Error::from)?
    {
        Ok(metered) => {
            units.charge(&metered.receipt)?;
            Ok(Some(metered.value))
        }
        Err(r) if r.reason == arkiv_db::Rejection::UnknownNamespace => Ok(None),
        Err(r) => Err(read_error(r)),
    }
}

fn plan_count(
    host: &Host,
    params: &Json,
    bounds: QueryLimits,
    budget: Option<u64>,
) -> Read<Planned> {
    let empty = json!({});
    let options = if params.is_null() {
        &empty
    } else {
        let args = params
            .as_array()
            .filter(|args| args.len() <= 1)
            .ok_or(ErrorCode::InvalidParams)?;
        args.first().filter(|v| !v.is_null()).unwrap_or(&empty)
    };
    let options = options.as_object().ok_or(ErrorCode::InvalidParams)?;
    let height = match options.get("block").filter(|v| !v.is_null()) {
        Some(value) => value.as_u64().ok_or(ErrorCode::InvalidParams)?,
        None => host.head.height,
    };
    if height > host.head.height {
        return Err(unknown_block(height, host.head.height));
    }
    // A count has no order: an `ORDER BY` is read and set aside, so the
    // query string of a page counts as it is.
    let query = match options.get("query").filter(|v| !v.is_null()) {
        Some(value) => parse_query(value.as_str().ok_or(ErrorCode::InvalidParams)?)?.query,
        None => Query::match_all(),
    };
    Ok(Planned::Count {
        snapshot: host.state(height)?,
        query,
        bounds,
        budget,
    })
}

fn empty_params(params: &Json) -> Result<()> {
    if params.is_null() || params.as_array().is_some_and(Vec::is_empty) {
        Ok(())
    } else {
        Err(ErrorCode::InvalidParams.into())
    }
}

fn quantity(value: &Json) -> Result<u64> {
    if let Some(n) = value.as_u64() {
        return Ok(n);
    }
    value
        .as_str()
        .and_then(crate::text::quantity)
        .ok_or(ErrorCode::InvalidParams.into())
}

fn read_error(error: arkiv_db::Rejected) -> ReadError {
    // A rejected read is still charged what it spent before it stopped.
    super::read_trace::note_units(error.receipt.spent.units());
    rejection(&error.reason)
}

/// An engine read rejection in the SDK's table. The callers answer a missing
/// entity namespace (a chain before its first entity) as no entities, so it
/// does not reach here; anything that is no fault of the query is `-32000`.
fn rejection(reason: &arkiv_db::Rejection) -> ReadError {
    use arkiv_db::{QueryFault as F, Rejection as R};
    match reason {
        R::CursorMismatch => cursor_mismatch(),
        R::OutOfBudget => limits("the read budget is exhausted").into(),
        R::InvalidQuery(F::TooManyGroups | F::TooManyLiterals) => {
            limits("the query exceeds the node's query bounds").into()
        }
        R::InvalidQuery(F::ValueTooLarge) => QueryError::new(
            QueryErrorKind::Literal,
            "a str value or prefix exceeds the indexed-string limit",
        )
        .into(),
        R::InvalidQuery(
            fault @ (F::NotIndexable | F::NotOrdered | F::MixedBounds | F::UnboundedRange),
        ) => QueryError::new(QueryErrorKind::Type, fault.to_string()).into(),
        _ => Error::from(ErrorCode::ReadRejected).into(),
    }
}

/// A validated `select`.
#[derive(Clone, Debug, PartialEq)]
struct Selection {
    /// The object as resolved: the request's keys, plus `key: true` unless
    /// it says otherwise or selects nothing but `count`. It binds cursors.
    fields: Json,
    /// `count: true`: the size of the match set rides on every page.
    count: bool,
    /// Whether the request reads a page. `count` with no entity field
    /// selected reads none: `data` is empty and there is no cursor.
    rows: bool,
}

/// The `select` object: every key one of [`FIELDS`] or `count` with a
/// boolean, except `attributes`, which may also map attribute names to
/// booleans. Any other key is refused. `key` defaults to selected unless
/// `count` is the only field selected.
fn selection(value: Option<&Json>) -> Result<Selection> {
    let selected = value.cloned().unwrap_or_else(|| json!({}));
    let object = selected.as_object().ok_or(ErrorCode::InvalidParams)?;
    for (name, v) in object {
        if name == "count" {
            if !v.is_boolean() {
                return Err(ErrorCode::InvalidParams.into());
            }
            continue;
        }
        if !FIELDS.contains(&name.as_str()) {
            return Err(ErrorCode::InvalidParams.into());
        }
        if name == "attributes" && v.is_object() {
            if v.as_object().unwrap().len() > 256
                || !v
                    .as_object()
                    .unwrap()
                    .iter()
                    .all(|(n, v)| arkiv::protocol_name(n) && v.is_boolean())
            {
                return Err(ErrorCode::InvalidParams.into());
            }
        } else if !v.is_boolean() {
            return Err(ErrorCode::InvalidParams.into());
        }
    }
    let count = object.get("count") == Some(&Json::Bool(true));
    let any_field = FIELDS.iter().any(|field| {
        object
            .get(*field)
            .is_some_and(|v| v == true || v.is_object())
    });
    let count_only = count && !any_field;
    let mut fields = selected;
    if !count_only {
        fields
            .as_object_mut()
            .unwrap()
            .entry("key")
            .or_insert(Json::Bool(true));
    }
    Ok(Selection {
        fields,
        count,
        rows: !count_only,
    })
}

/// The fields `arkiv_getEntity` returns: every `select` key but
/// `attributeSchema`.
fn entity_fields() -> Json {
    json!({
        "key": true, "owner": true, "creator": true, "createdAt": true,
        "updatedAt": true, "expiresAt": true, "creationFlags": true,
        "attributes": true,
    })
}

/// The `0x` hex entity key of `arkiv_getEntity`, in either case.
fn entity_key(arg: &Json) -> Result<&str> {
    Ok(arg
        .as_str()
        .and_then(|s| s.strip_prefix("0x"))
        .filter(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or(ErrorCode::InvalidParams)?)
}

/// `arkiv_getEntity`: `[key]` at the head, or `[key, block]` as of a retained
/// block (a hex quantity or a number). The SDK's single-entity read: every
/// field except `attributeSchema`, or `null` when no live entity has the key.
/// Expired entities are purged when their block is built, so a snapshot holds
/// only live ones. Read by the key (the key map, then the row), with the
/// checks, the answer and the errors of the one-row `$key` query it is
/// equivalent to ([`plan_entity_query`]).
fn plan_entity(
    host: &Host,
    params: &Json,
    bounds: QueryLimits,
    budget: Option<u64>,
) -> Read<EntityRead> {
    let args = params
        .as_array()
        .filter(|p| !p.is_empty() && p.len() <= 2)
        .ok_or(ErrorCode::InvalidParams)?;
    let key = entity_key(&args[0])?;
    let height = match args.get(1).filter(|b| !b.is_null()) {
        Some(block) => quantity(block)?,
        None => host.head.height,
    };
    if height > host.head.height {
        return Err(unknown_block(height, host.head.height));
    }
    host.require_state(height)?;
    let key = alloy_primitives::hex::decode(key).map_err(|_| ErrorCode::InvalidParams)?;
    let key = RecordKey::new(&key).ok_or(ErrorCode::InvalidParams)?;
    Ok(EntityRead {
        snapshot: host.state(height)?,
        key,
        bounds,
        budget,
    })
}

/// `arkiv_getEntity` as the one-row `$key` query, as it was served before
/// it read by key: the oracle of its tests.
#[cfg(test)]
fn plan_entity_query(host: &Host, params: &Json, bounds: QueryLimits) -> Read<PageRead> {
    let args = params
        .as_array()
        .filter(|p| !p.is_empty() && p.len() <= 2)
        .ok_or(ErrorCode::InvalidParams)?;
    let key = entity_key(&args[0])?;
    let mut options = json!({"select": entity_fields(), "limit": 1});
    if let Some(block) = args.get(1).filter(|b| !b.is_null()) {
        options["atBlock"] = json!(quantity(block)?);
    }
    plan_query(
        host,
        &json!([
            format!("$key = key(0x{})", key.to_ascii_lowercase()),
            options
        ]),
        bounds,
        None,
    )
}

impl EntityRead {
    /// The entity, or `null`: a record read by key, charged to the read
    /// budget, if any. Its row is projected and size-checked as the one-row
    /// page of the `$key` query was: an entity alone above the page's share
    /// of the 8 MiB response cap is refused with the same message. (The
    /// page around it added under 4 KiB, so the cap of the whole response
    /// never decided.)
    fn run(self) -> Read<Json> {
        let mut units = Units::new(self.budget);
        let read = self
            .snapshot
            .try_get_record(
                arkiv::entity_namespace(),
                &self.key,
                &Projection::ALL,
                units.read(self.bounds),
            )
            .map_err(Error::from)?;
        let row = match read {
            Ok(read) => {
                units.charge(&read.receipt)?;
                read.value
            }
            // Before the entity namespace exists there are no entities.
            Err(r) if r.reason == arkiv_db::Rejection::UnknownNamespace => None,
            Err(r) => return Err(read_error(r)),
        };
        let Some(row) = row else {
            return Ok(Json::Null);
        };
        let entity = project(&row, &entity_fields())?;
        if rows_within(std::slice::from_ref(&entity), PAGE_BYTES)? == 0 {
            return Err(limits("one entity alone exceeds the 8 MiB response cap").into());
        }
        Ok(entity)
    }
}

/// `arkiv_query`: `[query, options?]`. Options: `atBlock`, `select`, `limit`,
/// `offset` and `cursor`. A cursor carries its own position, so it continues
/// past the offset of the first page and an `offset` beside it is ignored; it
/// needs the explicit `atBlock` of the page that issued it. An offset above
/// `max_offset` is refused before anything is read.
fn plan_query(
    host: &Host,
    params: &Json,
    bounds: QueryLimits,
    max_offset: Option<u64>,
) -> Read<PageRead> {
    let args = params
        .as_array()
        .filter(|p| !p.is_empty() && p.len() <= 2)
        .ok_or(ErrorCode::InvalidParams)?;
    let source = args[0].as_str().ok_or(ErrorCode::InvalidParams)?;
    let Statement { query, order } = parse_query(source)?;
    let empty = json!({});
    let options = args
        .get(1)
        .unwrap_or(&empty)
        .as_object()
        .ok_or(ErrorCode::InvalidParams)?;
    if options
        .keys()
        .any(|k| !["atBlock", "select", "limit", "offset", "cursor"].contains(&k.as_str()))
    {
        return Err(Error::from(ErrorCode::InvalidParams).into());
    }
    let height = options
        .get("atBlock")
        .map(quantity)
        .transpose()?
        .unwrap_or(host.head.height);
    if height > host.head.height {
        return Err(unknown_block(height, host.head.height));
    }
    // Checked on every page: a cursor is not a lease on its snapshot.
    host.require_state(height)?;
    let selection = selection(options.get("select"))?;
    let limit = options
        .get("limit")
        .map(quantity)
        .transpose()?
        .unwrap_or(100);
    if !(1..=200).contains(&limit) {
        return Err(Error::from(ErrorCode::InvalidParams).into());
    }
    let offset = options
        .get("offset")
        .map(quantity)
        .transpose()?
        .unwrap_or(0);
    if let Some(max) = max_offset
        && offset > max
        && !options.contains_key("cursor")
    {
        return Err(limits(&format!(
            "offset {offset} exceeds this node's limit of {max} (--read-max-offset): page with \
             the cursor of the previous page and its blockNumber as atBlock, or narrow the query"
        ))
        .into());
    }
    let binding: [u8; 32] = keccak256(
        serde_json::to_vec(&json!([
            host.identity.genesis_hash,
            host.identity.run_id,
            height,
            source,
            selection.fields
        ]))
        .map_err(|_| ErrorCode::InvalidParams)?,
    )
    .into();
    let cursor = if let Some(token) = options.get("cursor") {
        // A sorted page is an offset window and never issues a cursor.
        if order.is_some() {
            return Err(QueryError::new(
                QueryErrorKind::Cursor,
                "ORDER BY pages have no cursor: page them with offset, pinned to one block \
                 with atBlock",
            )
            .into());
        }
        if !options.contains_key("atBlock") {
            return Err(cursor_mismatch());
        }
        let token = token
            .as_str()
            .filter(|s| s.len() == 66)
            .ok_or_else(cursor_mismatch)?;
        let cache = CURSORS
            .get_or_init(Default::default)
            .lock()
            .map_err(|_| ErrorCode::ReadUnavailable)?;
        let entry = cache
            .entries
            .get(token)
            .filter(|e| e.binding == binding)
            .ok_or_else(cursor_mismatch)?;
        Some(entry.cursor.clone())
    } else {
        None
    };
    Ok(PageRead {
        snapshot: host.state(height)?,
        query,
        order,
        limits: host.genesis.genesis.limits,
        bounds,
        limit: limit as usize,
        offset: if cursor.is_some() { 0 } else { offset },
        cursor,
        selection,
        binding,
        height,
        budget: None,
    })
}

impl PageRead {
    fn run(self) -> Read<Json> {
        let budget = self.budget;
        self.run_within(budget)
    }

    /// The page, every read of the request (count, offset or sort walk,
    /// rows) charged to one `budget`, or to none.
    fn run_within(self, budget: Option<u64>) -> Read<Json> {
        let Self {
            snapshot,
            query,
            order,
            limits,
            bounds,
            limit,
            offset,
            cursor,
            selection,
            binding,
            height,
            budget: _,
        } = self;
        let mut units = Units::new(budget);
        // A sorted page chooses its path first: the up-front refusal of a
        // sort applies to fetch-and-sort, and only when the index walk
        // cannot take the sort instead.
        let sort_path = match &order {
            Some(order) if selection.rows && !scans(&query, bounds) => Some(plan_sort(
                &snapshot, &query, order, offset, limit, bounds, budget,
            )?),
            _ => None,
        };
        // Only a budget refuses a walk up front.
        if let Some(budget) = budget
            && selection.rows
            && sort_path.is_none()
            && let Some(refusal) =
                unaffordable(&snapshot, &query, order.as_ref(), offset, bounds, budget)
        {
            return Err(refusal.into());
        }
        let count = if !selection.count {
            None
        } else if scans(&query, bounds) {
            // Beyond the bounds the count scans, as its page does.
            Some(scan_count(&snapshot, &query, &limits, bounds, &mut units)?)
        } else {
            Some(count_matches(&snapshot, &query, bounds, &mut units)?)
        };
        if !selection.rows {
            return page_result(Vec::new(), None, binding, height, count);
        }
        let window = Window {
            snapshot: &snapshot,
            query: &query,
            limits: &limits,
            bounds,
            limit,
            offset,
        };
        // `next`: where the page after this one starts, present only when
        // a further match exists. A sorted page has none.
        let (rows, mut next) = match &order {
            None => {
                let page = read_page(&window, cursor, &mut units)?;
                (page.rows, page.next)
            }
            Some(order) => (
                sort(
                    &window,
                    order,
                    sort_path.unwrap_or(SortPath::Fetch),
                    &mut units,
                )?,
                None,
            ),
        };
        let mut data = rows
            .iter()
            .map(|row| project(row, &selection.fields))
            .collect::<Result<Vec<_>>>()?;
        let fit = rows_within(&data, PAGE_BYTES)?;
        if fit < data.len() {
            if fit == 0 {
                return Err(self::limits("one entity alone exceeds the 8 MiB response cap").into());
            }
            // A sorted page has no cursor to carry the cut rows: its
            // window must fit whole.
            if order.is_some() {
                return Err(self::limits(
                    "the sorted page exceeds the 8 MiB response cap; lower the limit",
                )
                .into());
            }
            // A shorter page, whose cut rows are still to come: the next
            // page starts after its last row.
            data.truncate(fit);
            next = Some(snapshot.cursor_after(
                arkiv::entity_namespace(),
                &native_query(&query, bounds),
                &Projection::ALL,
                rows[fit - 1].id,
            ));
        }
        page_result(data, next, binding, height, count)
    }
}

/// The value terms the re-planned groups of a page read with `budget` units
/// left may walk ([`arkiv_db::Budget::walk_long_runs`]): what is left
/// beyond the row bytes of a full page ([`PAGE_BYTES`] of `ReadByte`), at
/// the price of a `TermVisit`. A fresh read gets the engine's whole
/// [`arkiv_db::LONG_RUN_TERMS`] (10.5 million units on the GLM schedule); one
/// whose count or offset walk spent most of its budget gets less or none, so
/// a walk never takes the room its page's rows need. Only a page read opts
/// in: an offset or sort walk plans its groups again every
/// [`ReadLimits::WALK_PAGE`] matches and could walk a long run each time.
fn long_run_terms(pricing: &PriceSchedule, budget: u64) -> u64 {
    let rows = (PAGE_BYTES as u64).saturating_mul(pricing.price(OperationClass::ReadByte));
    budget.saturating_sub(rows) / pricing.price(OperationClass::TermVisit).max(1)
}

/// The least units a walk charges for each match it passes: `ResultRow` 1
/// with `bytes` of the projection, and the step of the source that found
/// the match (a posting entry, a row visit or a repositioning).
fn least_per_match(pricing: &PriceSchedule, bytes: u64) -> u64 {
    let found = [
        OperationClass::PostingEntry,
        OperationClass::RowVisit,
        OperationClass::RecordProbe,
    ]
    .map(|class| pricing.price(class))
    .into_iter()
    .min()
    .unwrap_or(0);
    pricing
        .price(OperationClass::ResultRow)
        .saturating_add(bytes.saturating_mul(pricing.price(OperationClass::ReadByte)))
        .saturating_add(found)
        .max(1)
}

/// Why a page's walk cannot finish within `budget`, decided before it
/// starts: an `offset` skips `min(offset, matches)` matches reading ids,
/// and an `ORDER BY` reads the key and sort cell of every match, each at
/// least [`least_per_match`]. `None` when the walk may fit, when there is no
/// walk, or when a [`COUNT_PROBE`] count cannot size the match set (the
/// walk then runs under the budget as before). The scan fallback has its own
/// row bound and is never refused here. Only a node's budget refuses a walk
/// up front: without one this is not asked.
fn unaffordable(
    snapshot: &Snapshot,
    query: &Query,
    order: Option<&Order>,
    offset: u64,
    bounds: QueryLimits,
    budget: u64,
) -> Option<QueryError> {
    if scans(query, bounds) {
        return None;
    }
    let pricing = snapshot.pricing();
    let per_match = least_per_match(pricing, if order.is_some() { KEY_BYTES } else { 0 });
    let most = budget / per_match;
    // Without a sort only the skipped matches are walked: an offset the
    // budget covers needs no count.
    if order.is_none() && offset <= most {
        return None;
    }
    let matches = count_matches(snapshot, query, bounds, &mut Units::limit(COUNT_PROBE)).ok()?;
    match order {
        None => {
            let skipped = offset.min(matches);
            (skipped > most).then(|| {
                limits(&format!(
                    "offset {offset} passes {skipped} matches; the read budget walks at most \
                     {most}: continue from an earlier page's cursor (with its atBlock) or \
                     narrow the query"
                ))
            })
        }
        Some(_) => (matches > most).then(|| sort_refusal(matches, most)),
    }
}

/// The refusal of a fetch-and-sort of `matches` when the budget sorts at
/// most `most`.
fn sort_refusal(matches: u64, most: u64) -> QueryError {
    limits(&format!(
        "ORDER BY sorts all {matches} matches; the read budget sorts at most {most}: \
         narrow the query, or drop ORDER BY and page with the cursor"
    ))
}

/// A row load, in index steps: what one match costs fetch-and-sort beside
/// its posting entry, for the cost choice of [`plan_sort`]. A fetched match
/// loads its row object, about nine node loads on the 16.8-million-entity
/// follower, nearly all of them cold; an index step (a term, a posting
/// entry, an id checked against a posting) is at most one node load, and
/// the walk's are mostly the hot top of the index.
const ROW_LOAD: u64 = 16;

/// How many times its estimate an index walk may spend before it gives up
/// for fetch-and-sort, plus [`COUNT_PROBE`].
const WALK_SLACK: u64 = 4;

/// How a sorted page is read.
#[derive(Clone, Debug, PartialEq)]
enum SortPath {
    /// Fetch-and-sort ([`sorted_page`]).
    Fetch,
    /// From the sort attribute's index ([`indexed_page`]), allowed `cap`
    /// units. When `refusal` is set fetch-and-sort was refused up front and
    /// an exhausted walk is refused with it; otherwise a walk that spends
    /// its cap below the read budget, or with none, gives up for
    /// fetch-and-sort.
    Index {
        cap: u64,
        matches: Option<u64>,
        refusal: Option<QueryError>,
    },
}

/// What the index walk of a sorted page is estimated to cost: `work` in
/// index steps (a row load is [`ROW_LOAD`] of them) and `units` charged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct WalkEstimate {
    work: u64,
    units: u64,
}

/// The postings the engine combines chunk by chunk to find a query's
/// matches outside the sort's index: per group, one per `Eq`/`Exists`
/// literal of either polarity and two per positive `NotEq` (its existence
/// and value terms), plus the sort's existence posting. `None` when some
/// group has another literal (a range, a prefix, a negated `NotEq`) or no
/// positive literal: those groups are enumerated id by id.
fn set_postings(query: &Query) -> Option<u64> {
    let mut postings = 0u64;
    for group in &query.groups {
        let mut positive = false;
        for literal in group {
            postings += match (&literal.term, literal.negated) {
                (Term::Eq { .. } | Term::Exists { .. }, negated) => {
                    positive |= !negated;
                    1
                }
                (Term::NotEq { .. }, false) => {
                    positive = true;
                    2
                }
                _ => return None,
            };
        }
        if !positive {
            return None;
        }
        postings += 1;
    }
    Some(postings)
}

/// The estimated cost of an index walk for `want` ordered matches of a
/// query with `matches` matches, of which `held` records (the sort's
/// existence posting) of `live` hold the sort attribute, assuming the
/// matches are spread over the attribute's values like any other record.
/// The records outside the index are enumerated first: from sizes when
/// `held` is every live record; by chunk-wise set operations with the
/// existence posting when postings decide every group ([`set_postings`]):
/// per posting and chunk of ids (`live / 16,384`, or per match when fewer)
/// a directory lookup, and at most a bitmap's 256 words examined; otherwise
/// by checking every match against the existence posting (reading every
/// row when a group has no positive literal, which the row map drives).
/// Each match outside the index then has its row read. The walk
/// then passes about `want · held / min(matches, held)` records of the
/// index, each a posting entry and a share of a term, checked against the
/// query's postings (read once when smaller than the walk) and, when a
/// literal needs it, its row. Range literals on the sort attribute, which
/// start and end the engine's walk at their bounds when every group has
/// one, are not reflected: the estimate is pessimistic for them.
fn walk_estimate(
    query: &Query,
    order: &Order,
    matches: u64,
    held: u64,
    live: u64,
    want: u64,
) -> WalkEstimate {
    let wide = |x: u64| u128::from(x);
    let narrow = |x: u128| u64::try_from(x).unwrap_or(u64::MAX);
    let (outside_work, outside_units) = if held >= live {
        (0, 0)
    } else {
        // Matches outside the index, were they spread evenly.
        let outside = narrow(wide(matches) * wide(live - held) / wide(live.max(1)));
        // Finding them: by set operations, or a check per match.
        let (find_work, find_units) = match set_postings(query) {
            Some(postings) => {
                let chunks = live.div_ceil(arkiv_db::CHUNK_IDS as u64).min(matches);
                let words = (arkiv_db::BITMAP_BYTES / 8) as u64;
                // Per posting, a chunk examines at most a bitmap's words,
                // and the driver's lists at most its ids.
                let examined = chunks
                    .saturating_mul(words)
                    .min(matches.saturating_add(chunks));
                (
                    postings.saturating_mul(chunks),
                    postings
                        .saturating_mul(examined.saturating_add(chunks))
                        .saturating_mul(10),
                )
            }
            None => {
                // A group without a positive literal is driven by the row
                // map, whose walk reads every row.
                let by_rows = query
                    .groups
                    .iter()
                    .any(|group| group.iter().all(|literal| literal.negated));
                let per_match = if by_rows { 1 + ROW_LOAD } else { 2 };
                (
                    matches.saturating_mul(per_match),
                    matches.saturating_mul(20),
                )
            }
        };
        (
            find_work.saturating_add(outside.saturating_mul(ROW_LOAD)),
            find_units.saturating_add(outside.saturating_mul(10)),
        )
    };
    let present = matches.min(held);
    let passed = if present == 0 {
        held
    } else {
        narrow((wide(want) * wide(held)).div_ceil(wide(present))).min(held)
    };
    let rows = query.groups.iter().flatten().any(|literal| {
        *literal.term.name() != order.name
            && match &literal.term {
                Term::Range { .. } | Term::StartsWith { .. } => true,
                Term::NotEq { .. } => literal.negated,
                Term::Eq { .. } | Term::Exists { .. } => false,
            }
    });
    let checks = passed.min(matches);
    let walk_work = passed
        .saturating_mul(if rows { 2 + ROW_LOAD } else { 2 })
        .saturating_add(checks);
    // The window's keys: `ResultRow` 1 and 32 bytes each.
    let walk_units = passed
        .saturating_mul(if rows { 40 } else { 20 })
        .saturating_add(checks.saturating_mul(10))
        .saturating_add(want.saturating_mul(42));
    WalkEstimate {
        work: outside_work.saturating_add(walk_work),
        units: outside_units
            .saturating_add(walk_units)
            .saturating_add(COUNT_PROBE / 20),
    }
}

/// How the sorted page of `query` is read, decided before the count and the
/// walk, from three [`COUNT_PROBE`] counts that are not charged to the
/// read (as [`unaffordable`]'s is not): the matches, the records holding
/// the sort attribute (its existence posting's size) and the live records.
/// Without a `budget` the plan is sized by [`READ_BUDGET`] and nothing is
/// refused: the plan is the one that budget gives, and a sort it would
/// refuse is planned as one it sorts.
///
/// Fetch-and-sort reads every match's row: about `matches · (1 +
/// ROW_LOAD)` steps. The index walk is taken when its [`walk_estimate`] is
/// lower, allowed [`WALK_SLACK`] times its estimated units (plus
/// [`COUNT_PROBE`]), at most the budget, before it gives up for
/// fetch-and-sort. When fetch-and-sort would be refused up front (a budget
/// is set, and the matches are more than it sorts at [`least_per_match`])
/// the walk takes the whole budget if its estimate is within
/// [`WALK_SLACK`] times it, and the sort is refused only otherwise, or when
/// the walk runs out.
///
/// When the matches cannot be counted within the probe, they are bounded
/// from above by the sizes of the query's positive `Eq` and `Exists`
/// literals ([`match_bound`]): further uncharged [`COUNT_PROBE`] counts, one
/// per distinct such term and at most [`SIZE_PROBES`], each answered from
/// the term's posting size (a term lookup: 300 units on the GLM schedule,
/// at most 19,200 for all of them). A bound the budget sorts is used as
/// the count ([`bounded_path`]); an unknown size of the attribute or of
/// the live set takes fetch-and-sort, which the budget pays for. Without a
/// bound, or with one above what the budget sorts, the walk is tried with a
/// quarter of the budget first. A bound never refuses a sort up front: the
/// refusal states the count.
fn plan_sort(
    snapshot: &Snapshot,
    query: &Query,
    order: &Order,
    offset: u64,
    limit: usize,
    bounds: QueryLimits,
    budget: Option<u64>,
) -> std::result::Result<SortPath, QueryError> {
    let limited = budget.is_some();
    let budget = budget.unwrap_or(READ_BUDGET);
    let most = budget / least_per_match(snapshot.pricing(), KEY_BYTES);
    let probe =
        |query: &Query| count_matches(snapshot, query, bounds, &mut Units::limit(COUNT_PROBE)).ok();
    let matches = probe(query);
    let refusal = matches
        .filter(|&matches| limited && matches > most)
        .map(|matches| sort_refusal(matches, most));
    #[cfg(test)]
    if let Some(forced) = paths::forced() {
        return match (forced, refusal) {
            (paths::Path::Fetch, Some(refusal)) => Err(refusal),
            (paths::Path::Fetch, None) => Ok(SortPath::Fetch),
            (_, refusal) => Ok(SortPath::Index {
                cap: budget,
                matches,
                refusal,
            }),
        };
    }
    let held = || probe(&Query::term(Term::exists(order.name.clone(), order.tag)));
    let live = || probe(&Query::match_all());
    let want = offset.saturating_add(limit as u64);
    let Some(matches) = matches else {
        let size = |term: &Term| probe(&Query::term(term.clone()));
        let Some(bound) = match_bound(query, size).filter(|&bound| bound <= most) else {
            return Ok(SortPath::Index {
                cap: budget / 4,
                matches: None,
                refusal: None,
            });
        };
        let (Some(held), Some(live)) = (held(), live()) else {
            return Ok(SortPath::Fetch);
        };
        return Ok(bounded_path(query, order, bound, held, live, want, budget));
    };
    let (Some(held), Some(live)) = (held(), live()) else {
        return refusal.map_or(Ok(SortPath::Fetch), Err);
    };
    let estimate = walk_estimate(query, order, matches, held, live, want);
    match refusal {
        Some(refusal) if estimate.units <= budget.saturating_mul(WALK_SLACK) => {
            Ok(SortPath::Index {
                cap: budget,
                matches: Some(matches),
                refusal: Some(refusal),
            })
        }
        Some(refusal) => Err(refusal),
        None if estimate.work < matches.saturating_mul(1 + ROW_LOAD) => Ok(SortPath::Index {
            cap: estimate
                .units
                .saturating_mul(WALK_SLACK)
                .saturating_add(COUNT_PROBE)
                .min(budget),
            matches: Some(matches),
            refusal: None,
        }),
        None => Ok(SortPath::Fetch),
    }
}

/// The most single-term counts [`match_bound`] makes for one sorted page:
/// every positive literal of a query within the genesis bounds (8 groups of
/// 8 literals).
const SIZE_PROBES: usize = 64;

/// An upper bound on the matches of `query`: per group the smallest size
/// among its positive `Eq` and `Exists` literals (each match of the group
/// is in each of their postings), summed over the groups. `size` sizes a
/// term, once per distinct term and at most [`SIZE_PROBES`] terms in
/// written order; a term it cannot size, or beyond that, is left out.
/// `None` when some group has no positive `Eq` or `Exists` literal sized.
fn match_bound(query: &Query, mut size: impl FnMut(&Term) -> Option<u64>) -> Option<u64> {
    let mut sized: Vec<(&Term, Option<u64>)> = Vec::new();
    let mut bound = 0u64;
    for group in &query.groups {
        let mut least: Option<u64> = None;
        for literal in group {
            if literal.negated || !matches!(literal.term, Term::Eq { .. } | Term::Exists { .. }) {
                continue;
            }
            let known = match sized.iter().find(|(term, _)| **term == literal.term) {
                Some(&(_, known)) => known,
                None if sized.len() < SIZE_PROBES => {
                    let known = size(&literal.term);
                    sized.push((&literal.term, known));
                    known
                }
                None => None,
            };
            least = match (least, known) {
                (Some(least), Some(known)) => Some(least.min(known)),
                (least, known) => least.or(known),
            };
        }
        bound = bound.saturating_add(least?);
    }
    Some(bound)
}

/// The path of a sorted page whose matches are at most `bound`, a bound
/// the budget sorts, when the count itself is unknown. The choice is
/// [`plan_sort`]'s with the bound for the count, which puts fetch-and-sort
/// at its most and the records the walk passes at their fewest (the more
/// matches, the sooner the window fills), so fetch-and-sort is not taken
/// for a walk that would pass few records. The walk is allowed
/// [`WALK_SLACK`] times its estimated units (plus [`COUNT_PROBE`]), as with
/// a count, and its fallback fetches at most `bound` matches. Without the
/// count there is no `matches` for a refusal to state.
fn bounded_path(
    query: &Query,
    order: &Order,
    bound: u64,
    held: u64,
    live: u64,
    want: u64,
    budget: u64,
) -> SortPath {
    let estimate = walk_estimate(query, order, bound, held, live, want);
    if estimate.work >= bound.saturating_mul(1 + ROW_LOAD) {
        return SortPath::Fetch;
    }
    SortPath::Index {
        cap: estimate
            .units
            .saturating_mul(WALK_SLACK)
            .saturating_add(COUNT_PROBE)
            .min(budget),
        matches: None,
        refusal: None,
    }
}

/// A sorted page by `path` (see [`plan_sort`]), charged to `units`.
fn sort(window: &Window<'_>, order: &Order, path: SortPath, units: &mut Units) -> Read<Vec<Row>> {
    let SortPath::Index {
        cap,
        matches,
        refusal,
    } = path
    else {
        super::read_trace::note_sort("fetch");
        #[cfg(test)]
        paths::taken(paths::Path::Fetch);
        return sorted_page(window, order, units);
    };
    // A budget's remainder bounds the walk; without one its allowance does.
    let cap = match units.budget() {
        Some(left) => cap.min(left),
        None => cap,
    };
    super::read_trace::note_sort("index");
    if let Some(rows) = indexed_page(window, order, cap, units)? {
        #[cfg(test)]
        paths::taken(paths::Path::Index);
        return Ok(rows);
    }
    // The walk spent its allowance without filling the window.
    if let Some(refusal) = refusal {
        return Err(refusal.into());
    }
    // A walk that had the whole budget leaves none.
    if units.budget() == Some(0) {
        return Err(exhausted());
    }
    super::read_trace::note_sort("fallback");
    #[cfg(test)]
    paths::taken(paths::Path::Fallback);
    if let Some(left) = units.budget() {
        let most = left / least_per_match(window.snapshot.pricing(), KEY_BYTES);
        if let Some(matches) = matches.filter(|&matches| matches > most) {
            return Err(sort_refusal(matches, most).into());
        }
    }
    sorted_page(window, order, units)
}

/// An `ORDER BY` page read from the sort attribute's index, charged to
/// `units`: the keys of the `[offset, offset + limit)` window from
/// [`Snapshot::try_sorted`] with at most `cap` units, then their rows, read
/// in full by key as [`sorted_page`] reads its window's. The rows are
/// exactly those [`sorted_page`] reads. `None` when the walk ran out of
/// `cap` (its units are charged; the caller falls back or refuses).
fn indexed_page(
    window: &Window<'_>,
    order: &Order,
    cap: u64,
    units: &mut Units,
) -> Read<Option<Vec<Row>>> {
    let &Window {
        snapshot,
        query,
        limits: _,
        bounds,
        limit,
        offset,
    } = window;
    let sort = SortKey {
        name: order.name.clone(),
        tag: order.tag,
        descending: order.descending,
    };
    match snapshot
        .try_sorted(
            arkiv::entity_namespace(),
            query,
            &sort,
            &Projection::KEY_ONLY,
            usize::try_from(offset).unwrap_or(usize::MAX),
            limit,
            read_budget(cap, bounds),
        )
        .map_err(Error::from)?
    {
        Ok(read) => {
            units.charge(&read.receipt)?;
            let keys = read
                .value
                .into_iter()
                .map(|row| row.key.ok_or(ErrorCode::StorageCorrupt))
                .collect::<std::result::Result<Vec<_>, _>>()?;
            read_rows(snapshot, &keys, bounds, units).map(Some)
        }
        // Before the entity namespace exists there are no entities.
        Err(r) if r.reason == arkiv_db::Rejection::UnknownNamespace => Ok(Some(Vec::new())),
        // A walk with its own allowance leaves the rest for fetch-and-sort;
        // one that had all of a budget leaves none.
        Err(r)
            if r.reason == arkiv_db::Rejection::OutOfBudget
                && units.budget().is_none_or(|left| cap < left) =>
        {
            super::read_trace::note_units(r.receipt.spent.units());
            let spent = r.receipt.spent.units().min(units.left);
            units.spend(spent)?;
            Ok(None)
        }
        Err(r) if r.reason == arkiv_db::Rejection::OutOfBudget => {
            super::read_trace::note_units(r.receipt.spent.units());
            units.left = 0;
            Ok(None)
        }
        Err(r) => Err(read_error(r)),
    }
}

/// How many of `rows`, in order, fit in `budget` bytes of a JSON array.
fn rows_within(rows: &[Json], budget: usize) -> Result<usize> {
    let mut used = 2;
    for (i, row) in rows.iter().enumerate() {
        let bytes = serde_json::to_vec(row).map_err(|_| ErrorCode::ResourceLimit)?;
        used += bytes.len() + usize::from(i > 0);
        if used > budget {
            return Ok(i);
        }
    }
    Ok(rows.len())
}

fn page_result(
    data: Vec<Json>,
    next: Option<Cursor>,
    binding: [u8; 32],
    height: u64,
    count: Option<u64>,
) -> Read<Json> {
    let mut result = json!({"data":data,"blockNumber":format!("0x{height:x}")});
    if let Some(count) = count {
        result["count"] = json!(format!("0x{count:x}"));
    }
    if serde_json::to_vec(&result)
        .map_err(|_| ErrorCode::ResourceLimit)?
        .len()
        > RESPONSE_CAP
    {
        return Err(limits("the response exceeds 8 MiB; lower the limit or select less").into());
    }
    if let Some(cursor) = next {
        let mut cache = CURSORS
            .get_or_init(Default::default)
            .lock()
            .map_err(|_| ErrorCode::ReadUnavailable)?;
        cache.serial = cache
            .serial
            .checked_add(1)
            .ok_or_else(|| limits("cursor serials are exhausted"))?;
        let token =
            hex(keccak256([binding.as_slice(), &cache.serial.to_be_bytes()].concat()).as_slice());
        while cache.entries.len() >= CURSOR_CAP {
            if let Some(old) = cache.order.pop_front() {
                cache.entries.remove(&old);
            }
        }
        cache.order.push_back(token.clone());
        cache
            .entries
            .insert(token.clone(), CachedCursor { binding, cursor });
        result["cursor"] = json!(token);
    }
    Ok(result)
}

/// The page a request asks for, before its starting position.
struct Window<'a> {
    snapshot: &'a Snapshot,
    query: &'a Query,
    limits: &'a Limits,
    bounds: QueryLimits,
    limit: usize,
    /// Matches to skip first.
    offset: u64,
}

/// Whether `query` exceeds the read's group or literal `bounds`, so that it
/// takes the bounded scan fallback instead of the index.
fn scans(query: &Query, bounds: QueryLimits) -> bool {
    query.groups.len() > bounds.max_groups
        || query.groups.iter().any(|g| g.len() > bounds.max_literals)
}

/// The query the engine evaluates for `query`: itself, or every entity for
/// the scan fallback, which filters the rows itself.
fn native_query(query: &Query, bounds: QueryLimits) -> Query {
    if scans(query, bounds) {
        Query::match_all()
    } else {
        query.clone()
    }
}

/// A record-id page: combine native pages within the read's group, literal
/// and page `bounds` (the chain's committed group and literal limits unless
/// the node raised them). Larger Boolean trees use a bounded scan fallback of
/// at most [`SCAN_ROWS`] rows; other queries take the engine's indexed path.
/// Without a cursor, the first `offset` matches are skipped: by id alone on
/// the indexed path, then the page reads on after the last of them. An
/// offset at or past the end gives an empty page without a continuation.
fn read_page(
    window: &Window<'_>,
    mut cursor: Option<Cursor>,
    units: &mut Units,
) -> Read<QueryPage> {
    let &Window {
        snapshot,
        query,
        limits: _,
        bounds,
        limit,
        offset,
    } = window;
    let scan = scans(query, bounds);
    let native = native_query(query, bounds);
    let end = |rows| Ok(QueryPage { rows, next: None });
    let mut skip = offset;
    if !scan {
        while skip > 0 {
            let size = usize::try_from(skip)
                .unwrap_or(usize::MAX)
                .min(bounds.max_page);
            let Some(page) = native_page(
                snapshot,
                &native,
                &Projection::ID_ONLY,
                size,
                cursor.as_ref(),
                bounds,
                0,
                units,
            )?
            else {
                return end(Vec::new());
            };
            skip -= page.rows.len() as u64;
            cursor = match page.next {
                // Read on after the last skipped match with the page's
                // projection: a cursor is a position, not a count.
                Some(next) if skip == 0 => Some(snapshot.cursor_after(
                    arkiv::entity_namespace(),
                    &native,
                    &Projection::ALL,
                    next.after(),
                )),
                Some(next) => Some(next),
                None => return end(Vec::new()),
            };
        }
    }
    let mut rows = Vec::new();
    let mut resume = None;
    for _ in 0..SCAN_ROWS {
        let page_size = if scan {
            1
        } else {
            (limit - rows.len()).min(bounds.max_page)
        };
        if page_size == 0 {
            return Err(exhausted());
        }
        let Some(page) = native_page(
            snapshot,
            &native,
            &Projection::ALL,
            page_size,
            cursor.as_ref(),
            bounds,
            long_run_terms(snapshot.pricing(), units.plan()),
            units,
        )?
        else {
            // Before the entity namespace exists there are no entities.
            return end(rows);
        };
        for row in page.rows {
            if !scan || matches_query(query, &row) {
                if skip > 0 {
                    skip -= 1;
                    continue;
                }
                if rows.len() == limit {
                    return Ok(QueryPage { rows, next: resume });
                }
                rows.push(row);
                resume = page.next.clone();
            }
        }
        cursor = page.next;
        if cursor.is_none() || (!scan && rows.len() == limit) {
            return Ok(QueryPage { rows, next: cursor });
        }
    }
    Err(exhausted())
}

/// What the scan fallback reads of each row to evaluate `query`: the cells
/// its literals name, plus `extra`, and the key when `key`; every cell when
/// they are more than a projection may name.
fn scan_projection(
    query: &Query,
    limits: &Limits,
    key: bool,
    extra: Option<&CellName>,
) -> Projection {
    let names: std::collections::BTreeSet<CellName> = query
        .groups
        .iter()
        .flatten()
        .map(|literal| literal.term.name().clone())
        .chain(extra.cloned())
        .collect();
    if names.len() > limits.max_cells {
        Projection::ALL
    } else {
        Projection::named(key, names)
    }
}

/// `select.count` for a query beyond the read bounds: the matches among at
/// most [`SCAN_ROWS`] rows, reading only the cells the query names.
fn scan_count(
    snapshot: &Snapshot,
    query: &Query,
    limits: &Limits,
    bounds: QueryLimits,
    units: &mut Units,
) -> Read<u64> {
    let all = Query::match_all();
    let projection = scan_projection(query, limits, false, None);
    let (mut count, mut scanned, mut cursor) = (0u64, 0usize, None);
    loop {
        let Some(page) = native_page(
            snapshot,
            &all,
            &projection,
            limits.max_page,
            cursor.as_ref(),
            bounds,
            0,
            units,
        )?
        else {
            return Ok(0);
        };
        scanned += page.rows.len();
        if scanned > SCAN_ROWS {
            return Err(exhausted());
        }
        count += page
            .rows
            .iter()
            .filter(|row| matches_query(query, row))
            .count() as u64;
        cursor = page.next;
        if cursor.is_none() {
            return Ok(count);
        }
    }
}

/// One match of a sorted walk: its sort value, id and key.
struct Ranked<'o> {
    order: &'o Order,
    value: Option<Value>,
    id: RecordId,
    key: RecordKey,
}

impl PartialEq for Ranked<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Ranked<'_> {}
impl PartialOrd for Ranked<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Ranked<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.order.cmp(
            (self.value.as_ref(), self.id),
            (other.value.as_ref(), other.id),
        )
    }
}

/// An `ORDER BY` page: the `[offset, offset + limit)` window of the matches
/// in `order`, upstream's fetch-and-sort. The index walk
/// ([`indexed_page`]) answers the same rows; this is its fallback, the path
/// of small match sets and of the scan fallback, and its test oracle.
///
/// Every match is visited, reading only its key and sort cell (whatever its
/// kind: the sort reads unindexed attributes too), and the first
/// `offset + limit` in order are kept in a bounded heap; then the window's
/// rows are read in full by key. The walk is charged to `units`, so with a
/// budget a match set too large to sort within it is refused as `limits`.
/// The scan fallback reads only the cells it needs and stops at
/// [`SCAN_ROWS`] like a page.
fn sorted_page(window: &Window<'_>, order: &Order, units: &mut Units) -> Read<Vec<Row>> {
    let &Window {
        snapshot,
        query,
        limits,
        bounds,
        limit,
        offset,
    } = window;
    let scan = scans(query, bounds);
    let native = native_query(query, bounds);
    let projection = if scan {
        scan_projection(query, limits, true, Some(&order.name))
    } else {
        Projection::named(true, [order.name.clone()])
    };
    // The scan fallback keeps its genesis pages: it stops past SCAN_ROWS.
    let page_size = if scan {
        limits.max_page
    } else {
        bounds.max_page
    };
    let start = usize::try_from(offset).unwrap_or(usize::MAX);
    let keep = start.saturating_add(limit);
    let mut kept: BinaryHeap<Ranked<'_>> = BinaryHeap::new();
    let mut cursor: Option<Cursor> = None;
    let mut scanned = 0usize;
    loop {
        let Some(page) = native_page(
            snapshot,
            &native,
            &projection,
            page_size,
            cursor.as_ref(),
            bounds,
            0,
            units,
        )?
        else {
            return Ok(Vec::new());
        };
        for row in page.rows {
            if scan {
                scanned += 1;
                if scanned > SCAN_ROWS {
                    return Err(exhausted());
                }
                if !matches_query(query, &row) {
                    continue;
                }
            }
            let ranked = Ranked {
                order,
                value: order.value(&row),
                id: row.id,
                key: row.key.clone().ok_or(ErrorCode::StorageCorrupt)?,
            };
            kept.push(ranked);
            if kept.len() > keep {
                kept.pop();
            }
        }
        cursor = page.next;
        if cursor.is_none() {
            break;
        }
    }
    let sorted = kept.into_sorted_vec();
    let window = sorted
        .iter()
        .skip(start)
        .take(limit)
        .map(|ranked| &ranked.key);
    read_rows(snapshot, window, bounds, units)
}

/// The rows of a sorted page's window, in full, read by key and charged to
/// `units`: the last step of either path.
fn read_rows<'k>(
    snapshot: &Snapshot,
    keys: impl IntoIterator<Item = &'k RecordKey>,
    bounds: QueryLimits,
    units: &mut Units,
) -> Read<Vec<Row>> {
    let mut rows = Vec::new();
    for key in keys {
        let read = snapshot
            .try_get_record(
                arkiv::entity_namespace(),
                key,
                &Projection::ALL,
                units.read(bounds),
            )
            .map_err(Error::from)?
            .map_err(read_error)?;
        units.charge(&read.receipt)?;
        rows.push(read.value.ok_or(ErrorCode::StorageCorrupt)?);
    }
    Ok(rows)
}

/// The scan fallback's evaluation of `query` on one row. Like the index, it
/// only sees indexed cells: an unindexed field never matches a predicate.
fn matches_query(query: &Query, row: &Row) -> bool {
    query.groups.iter().any(|group| {
        group.iter().all(|literal| {
            let value = row
                .cells
                .iter()
                .find(|(name, cell)| name == literal.term.name() && cell.is_attribute())
                .map(|(_, c)| &c.value);
            let matches = value.is_some_and(|value| match &literal.term {
                Term::Eq {
                    value: expected, ..
                } => value == expected,
                Term::NotEq {
                    value: expected, ..
                } => value.tag() == expected.tag() && value != expected,
                Term::Exists { tag, .. } => value.tag() == *tag,
                Term::StartsWith { prefix, .. } => {
                    matches!(value, Value::Str(s) if s.starts_with(prefix.as_ref()))
                }
                Term::Range { lower, upper, .. } => {
                    let lower_ok = match lower {
                        Bound::Unbounded => true,
                        Bound::Included(v) => value.cmp_ordered(v).is_some_and(|c| c.is_ge()),
                        Bound::Excluded(v) => value.cmp_ordered(v).is_some_and(|c| c.is_gt()),
                    };
                    let upper_ok = match upper {
                        Bound::Unbounded => true,
                        Bound::Included(v) => value.cmp_ordered(v).is_some_and(|c| c.is_le()),
                        Bound::Excluded(v) => value.cmp_ordered(v).is_some_and(|c| c.is_lt()),
                    };
                    lower_ok && upper_ok
                }
            });
            matches != literal.negated
        })
    })
}

/// One entity in the SDK's `RpcEntity` shape, with only the selected keys.
/// `attributeSchema` entries are `{name, type, indexed}`; `attributes`
/// carries every user attribute, indexed or not, `bytes` values included.
fn project(row: &Row, selected: &Json) -> Result<Json> {
    let e = arkiv::project(row).map_err(|_| ErrorCode::InvalidEntity)?;
    let mut result = serde_json::Map::new();
    for field in FIELDS {
        let choice = &selected[*field];
        if choice != true && !(*field == "attributes" && choice.is_object()) {
            continue;
        }
        let value = match *field {
            "key" => json!(hex(&e.key)),
            "owner" => json!(hex(&e.owner)),
            "creator" => json!(hex(&e.creator)),
            "createdAt" => json!(format!("0x{:x}", e.created_at)),
            "updatedAt" => json!(format!("0x{:x}", e.updated_at)),
            "expiresAt" => json!(format!("0x{:x}", e.expires_at)),
            "creationFlags" => {
                json!({
                    "raw": e.creation_flags,
                    "readonly": e.creation_flags&1!=0,
                    "permissionlessExtension": e.creation_flags&2!=0,
                })
            }
            "attributeSchema" => Json::Array(
                e.attributes
                    .iter()
                    .map(|(n, c)| {
                        scalar(&c.value).map(
                            |(t, _)| json!({"name":n.as_str(),"type":t,"indexed":c.is_attribute()}),
                        )
                    })
                    .collect::<Result<_>>()?,
            ),
            "attributes" => Json::Array(
                e.attributes
                    .iter()
                    .filter(|(n, _)| choice == true || choice[n.as_str()] == true)
                    .map(|(n, c)| {
                        scalar(&c.value).map(|(t, v)| json!({"name":n.as_str(),"type":t,"value":v}))
                    })
                    .collect::<Result<_>>()?,
            ),
            _ => unreachable!(),
        };
        result.insert((*field).into(), value);
    }
    Ok(Json::Object(result))
}

/// Tests: which path each sorted page of this thread took, and a path to
/// force instead of the cost choice.
#[cfg(test)]
mod paths {
    use std::cell::Cell;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum Path {
        /// From the index.
        Index,
        /// Fetch-and-sort, chosen.
        Fetch,
        /// Fetch-and-sort after an index walk gave up.
        Fallback,
    }

    thread_local! {
        static FORCED: Cell<Option<Path>> = const { Cell::new(None) };
        static TAKEN: Cell<[u32; 3]> = const { Cell::new([0; 3]) };
    }

    pub(super) fn forced() -> Option<Path> {
        FORCED.get()
    }

    /// Forces `path` (`Index` or `Fetch`) on this thread's sorted pages,
    /// or the cost choice with `None`.
    pub(super) fn force(path: Option<Path>) {
        FORCED.set(path);
    }

    pub(super) fn taken(path: Path) {
        let mut taken = TAKEN.get();
        taken[path as usize] += 1;
        TAKEN.set(taken);
    }

    /// How many sorted pages each path answered since the last call:
    /// `[index, fetch, fallback]`.
    pub(super) fn take() -> [u32; 3] {
        TAKEN.replace([0; 3])
    }
}
