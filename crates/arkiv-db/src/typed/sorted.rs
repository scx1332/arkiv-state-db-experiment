//! Sorted reads from the sort attribute's index: the matches of a query in
//! the order of one cell, without loading the row of every match.
//!
//! The order ([`SortKey`]) is that of the cell `name` read as `tag`,
//! whether it is an attribute or a field; a record without one sorts below
//! every value, `descending` reverses the value comparison, and ties come
//! in record-id order in either direction. The term map holds the value
//! terms of `(name, tag)` in value order, each with its posting in id
//! order, so walking them (upwards, or downwards with
//! [`MerkleMap::prefix_rev`](arkiv_db_trie::MerkleMap::prefix_rev)) yields
//! every record that holds an *attribute* `name` of type `tag` in exactly
//! that order. The read is the merge of three parts:
//!
//! 1. *Outside the index*: the matches of the query that do not hold that
//!    attribute, the matches of each group with `NOT Exists(name, tag)`
//!    added, enumerated in id order. A group that postings decide (every
//!    literal `Eq` or `Exists` of either polarity or a positive `NotEq`,
//!    its smallest positive posting more than seven ids) is the chunk-wise
//!    difference of its postings' intersection and the existence posting
//!    ([`super::sets`], charged per chunk and container); any other group
//!    is enumerated by planned evaluation, which checks each candidate
//!    against the existence posting. Each match's row is read
//!    (`RecordProbe` 1): one holding a *field* `name` of type `tag` sorts
//!    by its value like any other; the rest have no value. When the
//!    existence posting holds every live record the planner empties every
//!    group from that size (its `QueryGroup` and term lookups only), so no
//!    record is read.
//! 2. *The walk*: the value terms in the requested direction (`TermSeek` 1,
//!    then `TermVisit` 1 per term), each posting's ids in order
//!    (`PostingEntry` 1 per id), each candidate tested against the query's
//!    groups in order until one admits it: a literal on the sort name
//!    against the term's value (free: the candidate's only cell of that
//!    name is this attribute), `Eq` and `Exists` and a positive `NotEq` by
//!    posting membership (smallest positive posting first, then the largest
//!    absent one; see [`Member`]: `RecordProbe` 1 per lookup by id, until a
//!    posting has been probed for an eighth of its size and is read into
//!    memory, `PostingEntry` 1 per id), every other literal on the
//!    candidate's row, read once (`RecordProbe` 1 per literal, as row
//!    probes are). Each posting a group tests is looked up once
//!    (`TermSeek` 1); a positive one that is missing rules the group out.
//! 3. The valued records from outside the index are merged into the walk
//!    by value and id; those without a value come first ascending and last
//!    descending, in id order.
//!
//! The walk stops as soon as `offset + limit` matches are ordered; then the
//! rows of the last `limit` of them are read and emitted with the
//! projection (`ResultRow` 1 and `ReadByte` per projected byte, as a page
//! emits). The
//! answer is the `[offset, offset + limit)` window of the order, exactly
//! what reading every match and sorting it gives.

use std::{cmp::Ordering, ops::Bound};

use arkiv_db_trie::RevRange;

use super::{
    Evaluation, RunTerm, TypedState, ValueRun, emit, evaluate, find, literal_matches, load_row,
    lookup, planner::holds,
};
use crate::{
    layout::{Posting, StoredRecord, TermKey},
    meter::{Meter, OperationClass},
    nodes::{Fault, Loader, NamespaceLoaders, corrupt},
    query::{Literal, Projection, Query, SortKey, Term},
    record::{Cell, RecordId, Row, Value},
};

/// The order of two records that both hold a value, in `sort`'s order.
fn order(sort: &SortKey, a: (&Value, RecordId), b: (&Value, RecordId)) -> Ordering {
    let by_value = a.0.cmp_ordered(b.0).unwrap_or(Ordering::Equal);
    let by_value = if sort.descending {
        by_value.reverse()
    } else {
        by_value
    };
    by_value.then(a.1.cmp(&b.1))
}

/// Most ids a membership check reads into memory ([`Member`]): 8 MiB.
const LOADED_IDS: u64 = 1 << 20;

/// The probes after which a membership check reads its posting into
/// memory: one per [`PROBES_PER_LOAD`] of its ids.
const PROBES_PER_LOAD: u64 = 8;

/// A posting a candidate's membership is checked against. Each check is a
/// lookup by id (`RecordProbe` 1) until the checks reach an eighth of the
/// posting's size; then, if it holds at most [`LOADED_IDS`], the posting is
/// read once in id order (`PostingEntry` 1 per id, as a source walks it)
/// and every later check is a search of those ids in memory, which reads
/// nothing and is not charged again. A posting much smaller than the walk
/// (the filter of a large index) is so read once instead of probed per
/// candidate.
struct Member {
    posting: Posting,
    probes: u64,
    loaded: Option<Vec<RecordId>>,
}

impl Member {
    fn new(posting: Posting) -> Self {
        Self {
            posting,
            probes: 0,
            loaded: None,
        }
    }

    fn holds(
        &mut self,
        loaders: &NamespaceLoaders<'_>,
        id: RecordId,
        meter: &mut Meter<'_>,
    ) -> Result<bool, Fault> {
        if let Some(ids) = &self.loaded {
            return Ok(ids.binary_search(&id).is_ok());
        }
        let size = self.posting.len();
        if size <= LOADED_IDS && self.probes >= size / PROBES_PER_LOAD {
            let mut ids = Vec::with_capacity(usize::try_from(size).unwrap_or(0));
            let mut entries = self.posting.iter(&loaders.postings);
            let mut read = || -> Result<(), Fault> {
                for entry in entries.by_ref() {
                    let member = entry?;
                    meter.charge(OperationClass::PostingEntry, 1)?;
                    ids.push(member);
                }
                Ok(())
            };
            let outcome = read();
            meter.note_index_nodes(entries.probe().nodes);
            outcome?;
            let found = ids.binary_search(&id).is_ok();
            self.loaded = Some(ids);
            return Ok(found);
        }
        self.probes += 1;
        meter.charge(OperationClass::RecordProbe, 1)?;
        holds(&self.posting, loaders, id, meter)
    }
}

/// One check of a candidate against a literal of a group.
enum Check<'q> {
    /// A literal on the sort name, decided by the term's value.
    Sorted(&'q Literal),
    /// The candidate must be in the posting.
    Holds(Member),
    /// The candidate must not be in the posting.
    Lacks(Member),
    /// A literal decided on the candidate's row.
    Row(&'q Literal),
}

/// The checks of one group that some indexed record may pass, in the order
/// they run.
struct GroupTest<'q> {
    checks: Vec<Check<'q>>,
}

/// The tests of `query`'s groups, each posting looked up once (`TermSeek`
/// 1). A group that needs a missing term is left out: no record passes it.
fn tests<'q>(
    state: &TypedState,
    loaders: &NamespaceLoaders<'_>,
    query: &'q Query,
    sort: &SortKey,
    meter: &mut Meter<'_>,
) -> Result<Vec<GroupTest<'q>>, Fault> {
    let mut groups = Vec::with_capacity(query.groups.len());
    'groups: for group in &query.groups {
        let mut sorted = Vec::new();
        let mut positive: Vec<Posting> = Vec::new();
        let mut absent: Vec<Posting> = Vec::new();
        let mut rows = Vec::new();
        for literal in group {
            if *literal.term.name() == sort.name {
                sorted.push(Check::Sorted(literal));
                continue;
            }
            match (&literal.term, literal.negated) {
                (Term::Eq { name, value }, negated) => {
                    match (
                        lookup(state, loaders, &TermKey::value(name, value), meter)?,
                        negated,
                    ) {
                        (None, false) => continue 'groups,
                        (None, true) => {}
                        (Some(posting), false) => positive.push(posting),
                        (Some(posting), true) => absent.push(posting),
                    }
                }
                (Term::Exists { name, tag }, negated) => {
                    let term = TermKey::existence(name, *tag);
                    match (lookup(state, loaders, &term, meter)?, negated) {
                        (None, false) => continue 'groups,
                        (None, true) => {}
                        (Some(posting), false) => positive.push(posting),
                        (Some(posting), true) => absent.push(posting),
                    }
                }
                (Term::NotEq { name, value }, false) => {
                    let existence = TermKey::existence(name, value.tag());
                    let Some(domain) = lookup(state, loaders, &existence, meter)? else {
                        continue 'groups;
                    };
                    positive.push(domain);
                    absent.extend(lookup(state, loaders, &TermKey::value(name, value), meter)?);
                }
                _ => rows.push(Check::Row(literal)),
            }
        }
        positive.sort_by_key(Posting::len);
        absent.sort_by_key(|posting| std::cmp::Reverse(posting.len()));
        let mut checks = sorted;
        checks.extend(positive.into_iter().map(|p| Check::Holds(Member::new(p))));
        checks.extend(absent.into_iter().map(|p| Check::Lacks(Member::new(p))));
        checks.extend(rows);
        groups.push(GroupTest { checks });
    }
    Ok(groups)
}

/// Whether some group admits candidate `id`, which holds the attribute
/// `sort.name` with `value`.
fn admits(
    state: &TypedState,
    loaders: &NamespaceLoaders<'_>,
    groups: &mut [GroupTest<'_>],
    cell: &[(crate::record::CellName, Cell)],
    id: RecordId,
    meter: &mut Meter<'_>,
) -> Result<bool, Fault> {
    let mut row: Option<StoredRecord> = None;
    'groups: for group in groups {
        for check in &mut group.checks {
            let pass = match check {
                Check::Sorted(literal) => literal_matches(literal, cell),
                Check::Holds(member) => member.holds(loaders, id, meter)?,
                Check::Lacks(member) => !member.holds(loaders, id, meter)?,
                Check::Row(literal) => {
                    meter.charge(OperationClass::RecordProbe, 1)?;
                    let record = match &mut row {
                        Some(record) => record,
                        empty => empty.insert(load_row(state, loaders, id, None, meter)?),
                    };
                    literal_matches(literal, &record.cells)
                }
            };
            if !pass {
                continue 'groups;
            }
        }
        return Ok(true);
    }
    Ok(false)
}

/// The value terms of the sort, in its direction.
enum Walk<'a> {
    Up(ValueRun<'a>),
    Down(RevRange<'a, TermKey, Posting, Loader<'a>>),
}

impl Walk<'_> {
    fn next(&mut self) -> Result<Option<RunTerm>, Fault> {
        match self {
            Self::Up(run) => run.next(),
            Self::Down(range) => match range.next() {
                None => Ok(None),
                Some(entry) => {
                    let (term, posting) = entry?;
                    let value = term
                        .value
                        .ok_or_else(|| corrupt("an existence term inside a value run"))?;
                    Ok(Some((value, posting)))
                }
            },
        }
    }

    fn nodes(&self) -> u64 {
        match self {
            Self::Up(run) => run.nodes(),
            Self::Down(range) => range.probe().nodes,
        }
    }
}

/// The `[offset, offset + limit)` window of `query`'s matches in `sort`'s
/// order, projected (see the module docs).
#[allow(clippy::too_many_arguments)]
pub(crate) fn sorted<'a>(
    state: &TypedState,
    loaders: &'a NamespaceLoaders<'a>,
    query: &Query,
    sort: &SortKey,
    projection: &Projection,
    offset: usize,
    limit: usize,
    meter: &mut Meter<'_>,
) -> Result<Vec<Row>, Fault> {
    let want = offset.saturating_add(limit);
    // 1. The matches outside the index, in id order.
    let outside = Query {
        groups: query
            .groups
            .iter()
            .map(|group| {
                let mut group = group.clone();
                group.push(Literal::not(Term::exists(sort.name.clone(), sort.tag)));
                group
            })
            .collect(),
    };
    let mut missing: Vec<RecordId> = Vec::new();
    let mut valued: Vec<(Value, RecordId)> = Vec::new();
    evaluate(
        state,
        loaders,
        &outside,
        None,
        Evaluation::PlannedSets,
        meter,
        |evaluator, meter| {
            while let Some(id) = evaluator.peek() {
                meter.charge(OperationClass::RecordProbe, 1)?;
                let row = match evaluator.head_row(id) {
                    Some(row) => row,
                    None => load_row(state, loaders, id, None, meter)?,
                };
                match find(&row.cells, &sort.name) {
                    // A field: the added literal excludes an attribute of
                    // the type.
                    Some(cell) if cell.value.tag() == sort.tag => {
                        valued.push((cell.value.clone(), id));
                    }
                    // Only the first `want` can reach the window.
                    _ if missing.len() < want => missing.push(id),
                    _ => {}
                }
                evaluator.advance_past(state, loaders, id, meter)?;
            }
            Ok(())
        },
    )?;
    valued.sort_by(|a, b| order(sort, (&a.0, a.1), (&b.0, b.1)));
    valued.truncate(want);
    let mut ordered: Vec<RecordId> = Vec::new();
    if !sort.descending {
        ordered.extend(missing.iter().take(want));
    }
    // 2 and 3. The walk, merged with the valued records outside it.
    let mut valued = valued.into_iter().peekable();
    if ordered.len() < want {
        let mut groups = tests(state, loaders, query, sort, meter)?;
        if !groups.is_empty() {
            let mut walk = if sort.descending {
                meter.charge(OperationClass::TermSeek, 1)?;
                let prefix = TermKey::value_run(&sort.name, sort.tag);
                Walk::Down(state.terms.prefix_rev(&prefix, &loaders.terms))
            } else {
                let all = Bound::Unbounded;
                Walk::Up(ValueRun::range(
                    state, loaders, &sort.name, sort.tag, &all, &all, meter,
                )?)
            };
            let mut run = || -> Result<(), Fault> {
                while let Some((bytes, posting)) = walk.next()? {
                    meter.charge(OperationClass::TermVisit, 1)?;
                    let value = Value::from_term_bytes(sort.tag, &bytes)
                        .ok_or_else(|| corrupt("a term key that is not a value of its type"))?;
                    let cell = [(sort.name.clone(), Cell::attribute(value))];
                    let value = &cell[0].1.value;
                    let mut ids = posting.iter(&loaders.postings);
                    let mut step = || -> Result<bool, Fault> {
                        for entry in ids.by_ref() {
                            let id = entry?;
                            meter.charge(OperationClass::PostingEntry, 1)?;
                            while let Some((first, at)) = valued.peek()
                                && order(sort, (first, *at), (value, id)) == Ordering::Less
                            {
                                ordered.push(*at);
                                valued.next();
                                if ordered.len() == want {
                                    return Ok(true);
                                }
                            }
                            if admits(state, loaders, &mut groups, &cell, id, meter)? {
                                ordered.push(id);
                                if ordered.len() == want {
                                    return Ok(true);
                                }
                            }
                        }
                        Ok(false)
                    };
                    let full = step();
                    meter.note_index_nodes(ids.probe().nodes);
                    if full? {
                        return Ok(());
                    }
                }
                Ok(())
            };
            let outcome = run();
            meter.note_index_nodes(walk.nodes());
            outcome?;
        }
    }
    let room = want.saturating_sub(ordered.len());
    ordered.extend(valued.take(room).map(|(_, id)| id));
    if sort.descending {
        ordered.extend(missing.iter().take(want.saturating_sub(ordered.len())));
    }
    let mut rows = Vec::with_capacity(limit);
    for &id in ordered.iter().skip(offset) {
        let row = load_row(state, loaders, id, None, meter)?;
        rows.push(emit(id, &row, projection, meter)?);
    }
    Ok(rows)
}
