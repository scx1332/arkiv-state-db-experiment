//! Namespace-local typed records, their term indexes and query evaluation.
//!
//! Everything here belongs to exactly one namespace: the key bindings, the
//! rows (the all-live-records domain), and the term map that holds one
//! posting per `(name, type, value)` and one existence posting per
//! `(name, type)`. All of them are Merkle Patricia maps (see
//! [`crate::layout`] for their key and leaf encodings), so a namespace state
//! clones in O(1), a transfer shares them unchanged, and their roots enter
//! the namespace's catalog leaf.
//!
//! Every map operation takes the namespace's loaders and may fail with a
//! storage error ([`Fault::Storage`]); a failed read is never an absent key.
//! Queries evaluate over owned trie iterators whose items are `Result`s.
//!
//! Invariant: the term map is exactly derived from the attribute cells of
//! the live rows. Every write maintains it in the same operation, and every
//! charge is taken before the bounded step it covers.

use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet, BinaryHeap},
    ops::Bound,
    sync::Arc,
};

use arkiv_db_storage::versioned::StorageError;
use arkiv_db_trie::{Probe, Range, TrieValue};

use crate::{
    layout::{Keys, Posting, Rows, StoredRecord, TermKey, Terms},
    meter::{Budget, Meter, OperationClass, Rejection},
    nodes::{Fault, Loader, NamespaceLoaders, corrupt},
    query::{CellSelect, Literal, Projection, Query, QueryFault, Term},
    record::{ArgumentFault, Cell, CellName, Limits, RecordId, RecordKey, Row, TypeTag, Value},
};

mod planner;
mod sets;
mod sorted;

pub(crate) use sorted::sorted;

use planner::PostingCursor;

/// How a query or count read evaluates its AND-groups.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Evaluation {
    /// As written: each group is driven by its first literal and probes the
    /// rest on rows in order. These are the canonical counting rules of the
    /// plan (`docs/metering.md`); every read that does not opt in
    /// uses them, block execution's expiry sweep included.
    Written,
    /// By estimated cost (see [`planner`]): the same rows, order, cursors
    /// and counts under different charges. Local reads only.
    Planned,
    /// Planned, with every group whose postings decide it enumerated chunk
    /// by chunk ([`sets`]): the matches of a sorted read outside the sort's
    /// index. Never chosen by a budget.
    PlannedSets,
}

impl Evaluation {
    /// The evaluation a read's budget asks for ([`Budget::planned`]).
    pub(crate) const fn of(budget: Budget) -> Self {
        if budget.is_planned() {
            Self::Planned
        } else {
            Self::Written
        }
    }
}

/// The typed state of one namespace.
#[derive(Clone, Debug)]
pub(crate) struct TypedState {
    /// The ordinal the next record creation receives.
    pub(crate) next_record: u64,
    pub(crate) keys: Keys,
    pub(crate) rows: Rows,
    pub(crate) terms: Terms,
}

impl TypedState {
    pub(crate) const fn new() -> Self {
        Self {
            next_record: 1,
            keys: Keys::new(),
            rows: Rows::new(),
            terms: Terms::new(),
        }
    }

    /// Number of live records: an unmetered statistic.
    pub(crate) const fn record_count(&self) -> u64 {
        self.rows.len()
    }

    /// Number of index terms (value and existence): an unmetered statistic.
    pub(crate) const fn term_count(&self) -> u64 {
        self.terms.len()
    }

    /// Whether the rows, keys and terms of both states have the same roots,
    /// hence the same contents. Compares stored ids or shared nodes first;
    /// may hash nodes built since their last hashing, never reads storage.
    pub(crate) fn shares_with(&self, other: &Self) -> bool {
        self.rows.same_root(&other.rows)
            && self.keys.same_root(&other.keys)
            && self.terms.same_root(&other.terms)
    }

    /// Test aid: whether the key bindings and the term map are exactly what
    /// the live rows imply. O(rows × cells); unmetered.
    pub(crate) fn is_consistent(&self, loaders: &NamespaceLoaders<'_>) -> Result<bool, Fault> {
        let mut probe = Probe::new();
        let mut expected: BTreeMap<TermKey, BTreeSet<RecordId>> = BTreeMap::new();
        for entry in self.rows.iter(&loaders.rows) {
            let (id, row) = entry?;
            if self.keys.get(&row.key, &loaders.keys, &mut probe)? != Some(id) {
                return Ok(false);
            }
            for (name, cell) in row.cells.iter() {
                for term in terms_of(name, cell) {
                    expected.entry(term).or_default().insert(id);
                }
            }
        }
        if self.keys.len() != self.rows.len() || self.terms.len() != units(expected.len()) {
            return Ok(false);
        }
        let mut wanted = expected.iter();
        for entry in self.terms.iter(&loaders.terms) {
            let (term, posting) = entry?;
            let Some((want_term, want_ids)) = wanted.next() else {
                return Ok(false);
            };
            if term != *want_term || posting.len() != units(want_ids.len()) {
                return Ok(false);
            }
            // The posting's form must be the one its ids imply.
            let ids: Vec<RecordId> = want_ids.iter().copied().collect();
            if Posting::from_sorted(&ids).map(|p| p.encode()) != Some(posting.encode()) {
                return Ok(false);
            }
            let mut ids = want_ids.iter();
            for member in posting.iter(&loaders.postings) {
                let id = member?;
                if ids.next() != Some(&id) {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }
}

fn units(length: usize) -> u64 {
    u64::try_from(length).expect("lengths fit in 64 bits")
}

fn cell_bytes(name: &CellName, cell: &Cell) -> u64 {
    units(name.len() + cell.value.encoded_len())
}

/// The logical size of a stored row: key bytes plus name and encoded value
/// bytes of every cell, the `RowByte` count of a write that leaves it behind.
fn row_bytes(key: &RecordKey, cells: &[(CellName, Cell)]) -> u64 {
    cells
        .iter()
        .map(|(name, cell)| cell_bytes(name, cell))
        .sum::<u64>()
        + units(key.as_bytes().len())
}

fn find<'c>(cells: &'c [(CellName, Cell)], name: &CellName) -> Option<&'c Cell> {
    cells
        .binary_search_by(|(candidate, _)| candidate.cmp(name))
        .ok()
        .map(|index| &cells[index].1)
}

fn validate_cells(limits: &Limits, cells: &[(CellName, Cell)]) -> Result<(), ArgumentFault> {
    if cells.len() > limits.max_cells {
        return Err(ArgumentFault::TooManyCells);
    }
    let mut names = BTreeSet::new();
    for (name, cell) in cells {
        if !names.insert(name) {
            return Err(ArgumentFault::DuplicateCell);
        }
        if name.len() > limits.max_cell_name_len {
            return Err(ArgumentFault::NameTooLong);
        }
        if !limits.admits_value(&cell.value, cell.is_attribute()) {
            return Err(ArgumentFault::ValueTooLarge);
        }
        if cell.is_attribute() && !cell.value.tag().is_indexable() {
            return Err(ArgumentFault::BytesNotIndexable);
        }
    }
    Ok(())
}

pub(crate) fn validate_create(
    limits: &Limits,
    cells: &[(CellName, Cell)],
) -> Result<(), ArgumentFault> {
    validate_cells(limits, cells)
}

pub(crate) fn validate_patch(
    limits: &Limits,
    set: &[(CellName, Cell)],
    remove: &[CellName],
) -> Result<(), ArgumentFault> {
    if set.len() + remove.len() > limits.max_cells {
        return Err(ArgumentFault::TooManyCells);
    }
    validate_cells(limits, set)?;
    let mut removed = BTreeSet::new();
    for name in remove {
        if !removed.insert(name) {
            return Err(ArgumentFault::DuplicateCell);
        }
        if name.len() > limits.max_cell_name_len {
            return Err(ArgumentFault::NameTooLong);
        }
    }
    if set.iter().any(|(name, _)| removed.contains(name)) {
        return Err(ArgumentFault::SetAndRemoveOverlap);
    }
    Ok(())
}

fn validate_value(limits: &Limits, value: &Value) -> Result<(), QueryFault> {
    if !value.tag().is_indexable() {
        return Err(QueryFault::NotIndexable);
    }
    if matches!(value, Value::Str(_)) && value.encoded_len() > limits.indexed_value_len() {
        return Err(QueryFault::ValueTooLarge);
    }
    Ok(())
}

fn bound_value(bound: &Bound<Value>) -> Option<&Value> {
    match bound {
        Bound::Included(value) | Bound::Excluded(value) => Some(value),
        Bound::Unbounded => None,
    }
}

/// The ordered type a validated range predicate reads.
fn range_tag(lower: &Bound<Value>, upper: &Bound<Value>) -> TypeTag {
    bound_value(lower)
        .or(bound_value(upper))
        .expect("validated ranges have a bound")
        .tag()
}

/// Validates a projection: a named selection may not exceed the cell cap.
pub(crate) fn validate_projection(
    limits: &Limits,
    projection: &Projection,
) -> Result<(), QueryFault> {
    match &projection.cells {
        CellSelect::Named(names) if names.len() > limits.max_cells => {
            Err(QueryFault::ProjectionTooLarge)
        }
        _ => Ok(()),
    }
}

/// Validates a query and page limit against the instance limits.
pub(crate) fn validate_query(
    limits: &Limits,
    query: &Query,
    limit: usize,
) -> Result<(), QueryFault> {
    if query.groups.is_empty() {
        return Err(QueryFault::NoGroups);
    }
    if query.groups.len() > limits.max_groups {
        return Err(QueryFault::TooManyGroups);
    }
    if query
        .groups
        .iter()
        .any(|group| group.len() > limits.max_literals)
    {
        return Err(QueryFault::TooManyLiterals);
    }
    if limit == 0 {
        return Err(QueryFault::ZeroLimit);
    }
    if limit > limits.max_page {
        return Err(QueryFault::LimitTooLarge);
    }
    for literal in query.groups.iter().flatten() {
        match &literal.term {
            Term::Eq { value, .. } | Term::NotEq { value, .. } => validate_value(limits, value)?,
            Term::Range { lower, upper, .. } => {
                let (Some(first), second) = (
                    bound_value(lower).or(bound_value(upper)),
                    bound_value(lower).and(bound_value(upper)),
                ) else {
                    return Err(QueryFault::UnboundedRange);
                };
                if second.is_some_and(|other| other.tag() != first.tag()) {
                    return Err(QueryFault::MixedBounds);
                }
                if !first.tag().is_ordered() {
                    return Err(QueryFault::NotOrdered);
                }
                // A `Str` bound obeys the indexed-string limit, as an
                // equality value does: the seek key holds its bytes.
                for bound in [bound_value(lower), bound_value(upper)]
                    .into_iter()
                    .flatten()
                {
                    validate_value(limits, bound)?;
                }
            }
            Term::StartsWith { prefix, .. } => {
                if prefix.len() > limits.indexed_value_len() {
                    return Err(QueryFault::ValueTooLarge);
                }
            }
            Term::Exists { tag, .. } => {
                if !tag.is_indexable() {
                    return Err(QueryFault::NotIndexable);
                }
            }
        }
    }
    Ok(())
}

/// The terms an attribute cell holds: its value term, then its existence
/// term. A field holds none.
fn terms_of(name: &CellName, cell: &Cell) -> Vec<TermKey> {
    if cell.is_attribute() {
        vec![
            TermKey::value(name, &cell.value),
            TermKey::existence(name, cell.value.tag()),
        ]
    } else {
        Vec::new()
    }
}

/// Adds `id` to `term`'s posting, creating the term when it did not exist.
/// The lookup precedes the charge because it decides whether creation is
/// charged; the insert follows the charge. `RootUpdate` 2 covers the two
/// logical entry writes: the posting entry (an id in the term entry, or a
/// container of the posting's directory) and the term entry.
fn insert_membership(
    terms: &mut Terms,
    loaders: &NamespaceLoaders<'_>,
    term: TermKey,
    id: RecordId,
    meter: &mut Meter<'_>,
) -> Result<(), Fault> {
    let mut probe = Probe::new();
    let existing = terms.get(&term, &loaders.terms, &mut probe);
    meter.note_index_nodes(probe.nodes);
    let existing = existing?;
    let created = existing.is_none();
    meter.charge_group(&[
        (OperationClass::IndexInsert, 1),
        (OperationClass::IndexTermCreate, u64::from(created)),
        (OperationClass::RootUpdate, 2),
    ])?;
    let mut probe = Probe::new();
    let inserted = match existing {
        None => Ok(Posting::single(id)),
        Some(posting) => posting.insert(id, &loaders.postings, &mut probe),
    }
    .and_then(|posting| terms.put(&term, posting, &loaders.terms, &mut probe));
    meter.note_index_nodes(probe.nodes);
    let (updated, _) = inserted?;
    *terms = updated;
    Ok(())
}

/// Removes `id` from `term`'s posting, dropping the term when it empties.
/// `RootUpdate` 2 covers the posting entry and the term entry.
fn remove_membership(
    terms: &mut Terms,
    loaders: &NamespaceLoaders<'_>,
    term: &TermKey,
    id: RecordId,
    meter: &mut Meter<'_>,
) -> Result<(), Fault> {
    meter.charge_group(&[
        (OperationClass::IndexRemove, 1),
        (OperationClass::RootUpdate, 2),
    ])?;
    let mut probe = Probe::new();
    let removed = remove_member(terms, loaders, term, id, &mut probe);
    meter.note_index_nodes(probe.nodes);
    *terms = removed?;
    Ok(())
}

fn remove_member(
    terms: &Terms,
    loaders: &NamespaceLoaders<'_>,
    term: &TermKey,
    id: RecordId,
    probe: &mut Probe,
) -> Result<Terms, Fault> {
    let posting = terms
        .get(term, &loaders.terms, probe)?
        .ok_or_else(|| corrupt(format!("a held term is missing from the index: {term:?}")))?;
    // An id missing from the posting is corrupt: `remove` refuses it.
    let (updated, _) = match posting.remove(id, &loaders.postings, probe)? {
        None => terms.delete(term, &loaders.terms, probe)?,
        Some(posting) => terms.put(term, posting, &loaders.terms, probe)?,
    };
    Ok(updated)
}

/// Looks up the live binding of `key`, charging the point read.
fn lookup_key(
    state: &TypedState,
    loaders: &NamespaceLoaders<'_>,
    key: &RecordKey,
    meter: &mut Meter<'_>,
) -> Result<Option<RecordId>, Fault> {
    meter.charge(OperationClass::PointRead, 1)?;
    let mut probe = Probe::new();
    let found = state.keys.get(key, &loaders.keys, &mut probe);
    meter.note_record_nodes(probe.nodes);
    Ok(found?)
}

/// Loads the row of a live id. A missing row, or one bound to another key
/// than `key` when the caller looked it up by key, is corrupt state.
fn load_row(
    state: &TypedState,
    loaders: &NamespaceLoaders<'_>,
    id: RecordId,
    key: Option<&RecordKey>,
    meter: &mut Meter<'_>,
) -> Result<StoredRecord, Fault> {
    let mut probe = Probe::new();
    let row = state.rows.get(&id, &loaders.rows, &mut probe);
    meter.note_record_nodes(probe.nodes);
    let row = row?.ok_or_else(|| corrupt(format!("{id} is live but has no row")))?;
    if key.is_some_and(|key| *key != row.key) {
        return Err(corrupt(format!("the row of {id} holds another key")).into());
    }
    Ok(row)
}

/// Creates a record; the caller has validated the cells.
pub(crate) fn create(
    state: &TypedState,
    loaders: &NamespaceLoaders<'_>,
    key: RecordKey,
    mut cells: Vec<(CellName, Cell)>,
    meter: &mut Meter<'_>,
) -> Result<(TypedState, RecordId), Fault> {
    if lookup_key(state, loaders, &key, meter)?.is_some() {
        return Err(Rejection::AlreadyExists.into());
    }
    let id = RecordId::from_ordinal(state.next_record).ok_or(Rejection::CounterExhausted)?;
    let next_record = state
        .next_record
        .checked_add(1)
        .ok_or(Rejection::CounterExhausted)?;
    cells.sort_by(|(left, _), (right, _)| left.cmp(right));
    let bytes: u64 = cells
        .iter()
        .map(|(name, cell)| cell_bytes(name, cell))
        .sum();
    // Three logical entry writes: the key binding, the row and the
    // namespace's catalog leaf.
    meter.charge_group(&[
        (OperationClass::RecordCreate, 1),
        (OperationClass::CellWrite, units(cells.len())),
        (OperationClass::CellByte, bytes),
        (OperationClass::RowByte, row_bytes(&key, &cells)),
        (OperationClass::RootUpdate, 3),
    ])?;
    let mut terms = state.terms.clone();
    for (name, cell) in &cells {
        for term in terms_of(name, cell) {
            insert_membership(&mut terms, loaders, term, id, meter)?;
        }
    }
    let mut probe = Probe::new();
    let row = StoredRecord {
        key: key.clone(),
        cells: Arc::from(cells),
    };
    let inserted = state
        .keys
        .insert(&key, id, &loaders.keys, &mut probe)
        .and_then(|(keys, _)| {
            let (rows, _) = state.rows.insert(&id, row, &loaders.rows, &mut probe)?;
            Ok((keys, rows))
        });
    meter.note_record_nodes(probe.nodes);
    let (keys, rows) = inserted?;
    Ok((
        TypedState {
            next_record,
            keys,
            rows,
            terms,
        },
        id,
    ))
}

/// Patches a record; the caller has validated the lists.
pub(crate) fn patch(
    state: &TypedState,
    loaders: &NamespaceLoaders<'_>,
    limits: &Limits,
    key: &RecordKey,
    set: Vec<(CellName, Cell)>,
    remove: Vec<CellName>,
    meter: &mut Meter<'_>,
) -> Result<(TypedState, RecordId), Fault> {
    let id = lookup_key(state, loaders, key, meter)?.ok_or(Rejection::NotFound)?;
    if set.is_empty() && remove.is_empty() {
        // golem-db semantics: an empty patch of an existing record is a
        // successful no-op. It pays the key lookup and the patch base
        // charge, loads and writes nothing, and leaves every root unchanged.
        meter.charge(OperationClass::RecordPatch, 1)?;
        return Ok((state.clone(), id));
    }
    let row = load_row(state, loaders, id, Some(key), meter)?;
    // The resulting cell list: old cells, replaced or extended by `set`,
    // minus `remove`, kept sorted by name. One linear merge of the sorted
    // lists: O(cells + set + remove) moves.
    let mut set = set;
    set.sort_by(|(left, _), (right, _)| left.cmp(right));
    let removed: BTreeSet<&CellName> = remove.iter().collect();
    let mut cells: Vec<(CellName, Cell)> = Vec::with_capacity(row.cells.len() + set.len());
    let mut old = row.cells.iter().peekable();
    let mut new = set.iter().peekable();
    loop {
        let take_new = match (old.peek(), new.peek()) {
            (None, None) => break,
            (Some(_), None) => false,
            (None, Some(_)) => true,
            (Some((left, _)), Some((right, _))) => {
                if left == right {
                    old.next();
                }
                left >= right
            }
        };
        let (name, cell) = if take_new {
            new.next().expect("peeked")
        } else {
            old.next().expect("peeked")
        };
        if !removed.contains(name) {
            cells.push((name.clone(), cell.clone()));
        }
    }
    if cells.len() > limits.max_cells {
        return Err(Rejection::RecordFull.into());
    }
    let bytes: u64 = set.iter().map(|(name, cell)| cell_bytes(name, cell)).sum();
    // Two logical entry writes: the rewritten row and the namespace's
    // catalog leaf; the key binding is unchanged.
    meter.charge_group(&[
        (OperationClass::RecordPatch, 1),
        (OperationClass::CellWrite, units(set.len())),
        (OperationClass::CellByte, bytes),
        (OperationClass::CellRemove, units(remove.len())),
        (OperationClass::RowByte, row_bytes(&row.key, &cells)),
        (OperationClass::RootUpdate, 2),
    ])?;
    let mut changed: BTreeSet<&CellName> = set.iter().map(|(name, _)| name).collect();
    changed.extend(remove.iter());
    let mut terms = state.terms.clone();
    for name in changed {
        let old = find(&row.cells, name).map_or_else(Vec::new, |cell| terms_of(name, cell));
        let new = find(&cells, name).map_or_else(Vec::new, |cell| terms_of(name, cell));
        for term in old.iter().filter(|term| !new.contains(term)) {
            remove_membership(&mut terms, loaders, term, id, meter)?;
        }
        for term in new.into_iter().filter(|term| !old.contains(term)) {
            insert_membership(&mut terms, loaders, term, id, meter)?;
        }
    }
    let mut probe = Probe::new();
    let patched = StoredRecord {
        key: row.key.clone(),
        cells: Arc::from(cells),
    };
    let inserted = state.rows.put(&id, patched, &loaders.rows, &mut probe);
    meter.note_record_nodes(probe.nodes);
    let (rows, _) = inserted?;
    Ok((
        TypedState {
            next_record: state.next_record,
            keys: state.keys.clone(),
            rows,
            terms,
        },
        id,
    ))
}

/// Deletes a record and every index membership it held.
pub(crate) fn delete(
    state: &TypedState,
    loaders: &NamespaceLoaders<'_>,
    key: &RecordKey,
    meter: &mut Meter<'_>,
) -> Result<(TypedState, RecordId), Fault> {
    let id = lookup_key(state, loaders, key, meter)?.ok_or(Rejection::NotFound)?;
    let row = load_row(state, loaders, id, Some(key), meter)?;
    // Three logical entry writes: the key binding, the row and the
    // namespace's catalog leaf.
    meter.charge_group(&[
        (OperationClass::RecordDelete, 1),
        (OperationClass::CellRemove, units(row.cells.len())),
        (OperationClass::RootUpdate, 3),
    ])?;
    let mut terms = state.terms.clone();
    for (name, cell) in row.cells.iter() {
        for term in terms_of(name, cell) {
            remove_membership(&mut terms, loaders, &term, id, meter)?;
        }
    }
    let mut probe = Probe::new();
    let removed = state
        .keys
        .remove(key, &loaders.keys, &mut probe)
        .and_then(|(keys, _)| {
            let (rows, _) = state.rows.delete(&id, &loaders.rows, &mut probe)?;
            Ok((keys, rows))
        });
    meter.note_record_nodes(probe.nodes);
    let (keys, rows) = removed?;
    Ok((
        TypedState {
            next_record: state.next_record,
            keys,
            rows,
            terms,
        },
        id,
    ))
}

/// The cells a projection selects, walking the record's own (bounded) cell
/// list.
fn projected<'r>(
    row: &'r StoredRecord,
    projection: &'r Projection,
) -> impl Iterator<Item = &'r (CellName, Cell)> {
    row.cells
        .iter()
        .filter(move |(name, _)| match &projection.cells {
            CellSelect::None => false,
            CellSelect::All => true,
            CellSelect::Named(names) => names.contains(name),
        })
}

/// Charges `{ResultRow 1, ReadByte p}` for one row and then materializes it.
fn emit(
    id: RecordId,
    row: &StoredRecord,
    projection: &Projection,
    meter: &mut Meter<'_>,
) -> Result<Row, Rejection> {
    let mut bytes: u64 = projected(row, projection)
        .map(|(name, cell)| cell_bytes(name, cell))
        .sum();
    if projection.key {
        bytes += units(row.key.as_bytes().len());
    }
    meter.charge_group(&[
        (OperationClass::ResultRow, 1),
        (OperationClass::ReadByte, bytes),
    ])?;
    Ok(Row {
        id,
        key: projection.key.then(|| row.key.clone()),
        cells: projected(row, projection).cloned().collect(),
    })
}

/// Validates a `terms` read against the instance limits.
pub(crate) fn validate_terms(
    limits: &Limits,
    tag: TypeTag,
    lower: &Bound<Value>,
    limit: usize,
) -> Result<(), QueryFault> {
    if !tag.is_indexable() {
        return Err(QueryFault::NotIndexable);
    }
    if let Some(bound) = bound_value(lower) {
        if bound.tag() != tag {
            return Err(QueryFault::MixedBounds);
        }
        if matches!(bound, Value::Str(_)) && bound.encoded_len() > limits.indexed_value_len() {
            return Err(QueryFault::ValueTooLarge);
        }
    }
    if limit == 0 {
        return Err(QueryFault::ZeroLimit);
    }
    if limit > limits.max_page {
        return Err(QueryFault::LimitTooLarge);
    }
    Ok(())
}

/// The distinct indexed values of attribute `name` with type `tag`, in
/// value order from `lower`, at most `limit` of them.
///
/// Positional and lazy: the seek is charged once, then each returned term
/// is charged `{TermVisit 1, ReadByte value bytes}` after the step that
/// reveals it and before it is decoded; an `Excluded` lower bound equal to
/// an existing term is stepped over without charge, as is the key that ends
/// the run.
pub(crate) fn terms(
    state: &TypedState,
    loaders: &NamespaceLoaders<'_>,
    name: &CellName,
    tag: TypeTag,
    lower: &Bound<Value>,
    limit: usize,
    meter: &mut Meter<'_>,
) -> Result<Vec<Value>, Fault> {
    let mut run = ValueRun::range(state, loaders, name, tag, lower, &Bound::Unbounded, meter)?;
    let mut values = Vec::new();
    let mut collect = || -> Result<(), Fault> {
        while values.len() < limit {
            let Some((bytes, _)) = run.next()? else {
                break;
            };
            meter.charge_group(&[
                (OperationClass::TermVisit, 1),
                (OperationClass::ReadByte, units(bytes.len())),
            ])?;
            values.push(
                Value::from_term_bytes(tag, &bytes).expect("decoded term keys hold term bytes"),
            );
        }
        Ok(())
    };
    let outcome = collect();
    meter.note_index_nodes(run.nodes());
    outcome.map(|()| values)
}

pub(crate) fn get_record(
    state: &TypedState,
    loaders: &NamespaceLoaders<'_>,
    key: &RecordKey,
    projection: &Projection,
    meter: &mut Meter<'_>,
) -> Result<Option<Row>, Fault> {
    let Some(id) = lookup_key(state, loaders, key, meter)? else {
        return Ok(None);
    };
    let row = load_row(state, loaders, id, Some(key), meter)?;
    Ok(emit(id, &row, projection, meter).map(Some)?)
}

/// Whether `term` holds for the cells of one record.
fn term_matches(term: &Term, cells: &[(CellName, Cell)]) -> bool {
    let Some(cell) = find(cells, term.name()) else {
        return false;
    };
    if !cell.is_attribute() {
        return false;
    }
    let held = &cell.value;
    match term {
        Term::Eq { value, .. } => held.tag() == value.tag() && held == value,
        Term::NotEq { value, .. } => held.tag() == value.tag() && held != value,
        Term::Range { lower, upper, .. } => {
            let tag = range_tag(lower, upper);
            held.tag() == tag && within(held, lower, upper)
        }
        Term::StartsWith { prefix, .. } => match held {
            Value::Str(text) => text.as_bytes().starts_with(prefix.as_bytes()),
            _ => false,
        },
        Term::Exists { tag, .. } => held.tag() == *tag,
    }
}

fn within(value: &Value, lower: &Bound<Value>, upper: &Bound<Value>) -> bool {
    use std::cmp::Ordering::{Equal, Greater, Less};
    let above_lower = match lower {
        Bound::Unbounded => true,
        Bound::Included(bound) => matches!(value.cmp_ordered(bound), Some(Greater | Equal)),
        Bound::Excluded(bound) => matches!(value.cmp_ordered(bound), Some(Greater)),
    };
    let below_upper = match upper {
        Bound::Unbounded => true,
        Bound::Included(bound) => matches!(value.cmp_ordered(bound), Some(Less | Equal)),
        Bound::Excluded(bound) => matches!(value.cmp_ordered(bound), Some(Less)),
    };
    above_lower && below_upper
}

fn literal_matches(literal: &Literal, cells: &[(CellName, Cell)]) -> bool {
    term_matches(&literal.term, cells) != literal.negated
}

/// A candidate yielded by a [`Source`]: its id and, when the source walked
/// the rows, the row itself.
type Candidate = (RecordId, Option<StoredRecord>);

/// An owned, lazy iterator over one posting.
type PostingRange<'a> = crate::posting::PostingRange<'a, Loader<'a>>;

/// A lazy, id-ordered candidate source of one AND-group's first literal,
/// positioned after the cursor. Every entry is charged after the node step
/// that reveals it and before it is used; entries that a merge has looked
/// at but not yet yielded are not charged. The iterators own the nodes they
/// walk and borrow only the namespace's loaders.
enum Source<'a> {
    /// One posting (Eq, Exists, or the existence posting of NotEq).
    Posting(PostingRange<'a>),
    /// The postings of a Range/StartsWith run, merged by id.
    Run {
        heads: BinaryHeap<Reverse<(RecordId, usize)>>,
        postings: Vec<PostingRange<'a>>,
    },
    /// Every live row (match-all, or the domain of a negated literal).
    Rows(Range<'a, RecordId, StoredRecord, Loader<'a>>),
    /// A planned group's driving posting, which its leapfrog may move
    /// forward (see [`planner`]).
    Cursor(PostingCursor<'a>),
    /// A planned group's matches by chunk-wise set operations over its
    /// postings ([`sets`]), charged per chunk.
    Sets(sets::SetIds<'a>),
    /// Nothing to yield.
    Empty,
}

impl Source<'_> {
    fn next(&mut self, meter: &mut Meter<'_>) -> Result<Option<Candidate>, Fault> {
        match self {
            Self::Posting(range) => {
                let Some(entry) = range.next() else {
                    return Ok(None);
                };
                let id = entry?;
                meter.charge(OperationClass::PostingEntry, 1)?;
                Ok(Some((id, None)))
            }
            Self::Run { heads, postings } => {
                let Some(Reverse((id, index))) = heads.pop() else {
                    return Ok(None);
                };
                meter.charge(OperationClass::PostingEntry, 1)?;
                if let Some(entry) = postings[index].next() {
                    let next = entry?;
                    heads.push(Reverse((next, index)));
                }
                Ok(Some((id, None)))
            }
            Self::Rows(range) => {
                let Some(entry) = range.next() else {
                    return Ok(None);
                };
                let (id, row) = entry?;
                meter.charge(OperationClass::RowVisit, 1)?;
                Ok(Some((id, Some(row))))
            }
            Self::Cursor(cursor) => Ok(cursor.step(meter)?.map(|id| (id, None))),
            Self::Sets(ids) => Ok(ids.next(meter)?.map(|id| (id, None))),
            Self::Empty => Ok(None),
        }
    }

    /// The first candidate at or after `floor`, for a planned group whose
    /// follower showed that nothing below `floor` matches. A driving posting
    /// gallops (see [`PostingCursor::seek`]); every other source steps,
    /// charging each candidate it passes as [`Self::next`] does.
    fn seek(&mut self, floor: RecordId, meter: &mut Meter<'_>) -> Result<Option<Candidate>, Fault> {
        if let Self::Cursor(cursor) = self {
            return Ok(cursor.seek(floor, meter)?.map(|id| (id, None)));
        }
        loop {
            match self.next(meter)? {
                Some((id, _)) if id < floor => {}
                other => return Ok(other),
            }
        }
    }

    /// Physical node visits of the source's traversals so far.
    fn note_physical(&self, meter: &mut Meter<'_>) {
        match self {
            Self::Posting(range) => meter.note_index_nodes(range.probe().nodes),
            Self::Run { postings, .. } => {
                meter.note_index_nodes(postings.iter().map(|range| range.probe().nodes).sum());
            }
            Self::Rows(range) => meter.note_record_nodes(range.probe().nodes),
            Self::Cursor(cursor) => cursor.note_physical(meter),
            Self::Sets(ids) => ids.note_physical(meter),
            Self::Empty => {}
        }
    }
}

/// Where a run of value terms stops.
enum RunEnd {
    Upper(Bound<Vec<u8>>),
    Prefix(Arc<str>),
}

fn term_bound(bound: &Bound<Value>) -> Bound<Vec<u8>> {
    let bytes = |value: &Value| value.term_bytes().expect("validated bounds are indexable");
    match bound {
        Bound::Unbounded => Bound::Unbounded,
        Bound::Included(value) => Bound::Included(bytes(value)),
        Bound::Excluded(value) => Bound::Excluded(bytes(value)),
    }
}

/// One term of a run: its value bytes and posting.
type RunTerm = (Arc<[u8]>, Posting);

/// The contiguous run of value terms of one `(name, tag)` that satisfy a
/// range or prefix predicate, in key order. Opening it charges the seek;
/// the caller charges each term it takes. The existence term, a
/// stepped-over `Excluded` lower bound and the key that ends the run are
/// never yielded, so never charged.
struct ValueRun<'a> {
    entries: Range<'a, TermKey, Posting, Loader<'a>>,
    start: TermKey,
    skip_start: bool,
    end: RunEnd,
}

impl<'a> ValueRun<'a> {
    fn range(
        state: &TypedState,
        loaders: &'a NamespaceLoaders<'a>,
        name: &CellName,
        tag: TypeTag,
        lower: &Bound<Value>,
        upper: &Bound<Value>,
        meter: &mut Meter<'_>,
    ) -> Result<Self, Fault> {
        let (lower, upper) = (term_bound(lower), term_bound(upper));
        Self::between(state, loaders, name, tag, lower, upper, meter)
    }

    /// The run of the values of `(name, tag)` whose term bytes are within
    /// `lower` and `upper`.
    fn between(
        state: &TypedState,
        loaders: &'a NamespaceLoaders<'a>,
        name: &CellName,
        tag: TypeTag,
        lower: Bound<Vec<u8>>,
        upper: Bound<Vec<u8>>,
        meter: &mut Meter<'_>,
    ) -> Result<Self, Fault> {
        let (bytes, skip_start) = match lower {
            Bound::Unbounded => (Vec::new(), false),
            Bound::Included(bytes) => (bytes, false),
            Bound::Excluded(bytes) => (bytes, true),
        };
        let start = TermKey::run_start(name, tag, &bytes);
        let end = RunEnd::Upper(upper);
        Self::open(state, loaders, start, skip_start, end, meter)
    }

    fn prefix(
        state: &TypedState,
        loaders: &'a NamespaceLoaders<'a>,
        name: &CellName,
        prefix: &Arc<str>,
        meter: &mut Meter<'_>,
    ) -> Result<Self, Fault> {
        let start = TermKey::run_start(name, TypeTag::Str, prefix.as_bytes());
        let end = RunEnd::Prefix(Arc::clone(prefix));
        Self::open(state, loaders, start, false, end, meter)
    }

    fn open(
        state: &TypedState,
        loaders: &'a NamespaceLoaders<'a>,
        start: TermKey,
        skip_start: bool,
        end: RunEnd,
        meter: &mut Meter<'_>,
    ) -> Result<Self, Fault> {
        meter.charge(OperationClass::TermSeek, 1)?;
        Ok(Self {
            entries: state.terms.range_from(&start, &loaders.terms),
            start,
            skip_start,
            end,
        })
    }

    fn next(&mut self) -> Result<Option<RunTerm>, Fault> {
        loop {
            let Some(entry) = self.entries.next() else {
                return Ok(None);
            };
            let (term, posting) = entry?;
            if term.name != self.start.name || term.tag != self.start.tag {
                return Ok(None);
            }
            if self.skip_start && term == self.start {
                continue;
            }
            let Some(value) = term.value else {
                return Ok(None);
            };
            let inside = match &self.end {
                RunEnd::Upper(Bound::Unbounded) => true,
                RunEnd::Upper(Bound::Included(bound)) => value.as_ref() <= bound.as_slice(),
                RunEnd::Upper(Bound::Excluded(bound)) => value.as_ref() < bound.as_slice(),
                RunEnd::Prefix(prefix) => value.starts_with(prefix.as_bytes()),
            };
            return Ok(inside.then_some((value, posting)));
        }
    }

    /// Physical node visits of the term-map traversal so far.
    fn nodes(&self) -> u64 {
        self.entries.probe().nodes
    }
}

/// Adds a posting already positioned by `range_from` to a merge by id: its
/// seek and first entry are stepped at once.
fn prime<'a>(
    heads: &mut BinaryHeap<Reverse<(RecordId, usize)>>,
    postings: &mut Vec<PostingRange<'a>>,
    mut entries: PostingRange<'a>,
) -> Result<(), Fault> {
    let first = entries.next();
    let index = postings.len();
    postings.push(entries);
    if let Some(entry) = first {
        let id = entry?;
        heads.push(Reverse((id, index)));
    }
    Ok(())
}

/// Opens every posting of `run` in key order, each positioned at `from`,
/// charging each term as it is visited.
///
/// The term-map traversal is noted here on every path. The postings are
/// noted by the returned source's owner, or here when a `TermVisit` rejects:
/// no group will own the partial run, but the postings it had already
/// positioned were visited.
fn open_run<'a>(
    mut run: ValueRun<'a>,
    loaders: &'a NamespaceLoaders<'a>,
    from: RecordId,
    meter: &mut Meter<'_>,
) -> Result<Source<'a>, Fault> {
    let mut postings = Vec::new();
    let mut heads = BinaryHeap::new();
    let mut open = || -> Result<(), Fault> {
        while let Some((_, posting)) = run.next()? {
            meter.charge(OperationClass::TermVisit, 1)?;
            let entries = posting.range_from(from, &loaders.postings);
            prime(&mut heads, &mut postings, entries)?;
        }
        Ok(())
    };
    let outcome = open();
    meter.note_index_nodes(run.nodes());
    let source = Source::Run { heads, postings };
    if outcome.is_err() {
        source.note_physical(meter);
    }
    outcome.map(|()| source)
}

/// Reads one term entry (`TermSeek` 1): its posting, if the term exists.
fn lookup(
    state: &TypedState,
    loaders: &NamespaceLoaders<'_>,
    term: &TermKey,
    meter: &mut Meter<'_>,
) -> Result<Option<Posting>, Fault> {
    meter.charge(OperationClass::TermSeek, 1)?;
    let mut probe = Probe::new();
    let posting = state.terms.get(term, &loaders.terms, &mut probe);
    meter.note_index_nodes(probe.nodes);
    Ok(posting?)
}

/// Opens one posting positioned at `from`; a missing term is an empty
/// source. The posting's seek happens at its first step.
fn open_posting<'a>(
    state: &TypedState,
    loaders: &'a NamespaceLoaders<'a>,
    term: &TermKey,
    from: RecordId,
    meter: &mut Meter<'_>,
) -> Result<Source<'a>, Fault> {
    Ok(
        lookup(state, loaders, term, meter)?.map_or(Source::Empty, |posting| {
            Source::Posting(posting.range_from(from, &loaders.postings))
        }),
    )
}

/// One AND-group as a lazy stream of its matches in id order.
struct GroupStream<'a, 'q> {
    source: Source<'a>,
    /// Planned groups only: the postings of further positive literals, each
    /// moved to every candidate in turn (a leapfrog intersection with the
    /// source), smallest first. Written groups have none.
    followers: Vec<PostingCursor<'a>>,
    /// Planned groups only: postings a match must not be in (negated
    /// `Eq`/`Exists`, the value term of a `NotEq`), probed by id. Written
    /// groups have none.
    absent: Vec<Posting>,
    /// Literals probed against every candidate's row, in order. Written: the
    /// first literal itself when its source is only a domain (NotEq,
    /// negation), then the rest of the group. Planned: only the literals no
    /// posting decides.
    probes: Vec<&'q Literal>,
    head: Option<RecordId>,
    /// The head's row when a probe or a row-map source already loaded it.
    head_row: Option<StoredRecord>,
    /// Planned page groups whose first plan stopped a run at its cap, in a
    /// read that allows longer walks: what re-planning it once takes (see
    /// [`planner::missed`]).
    replan: Option<planner::Replan<'a, 'q>>,
}

impl<'a, 'q> GroupStream<'a, 'q> {
    /// Opens the group's source after the cursor, charging the group, the
    /// seek and the run terms.
    fn open(
        state: &TypedState,
        loaders: &'a NamespaceLoaders<'a>,
        group: &'q [Literal],
        from: Option<RecordId>,
        meter: &mut Meter<'_>,
    ) -> Result<Self, Fault> {
        meter.charge(OperationClass::QueryGroup, 1)?;
        let mut probes: Vec<&'q Literal> = Vec::new();
        let source = match (group.first(), from) {
            (_, None) => Source::Empty,
            (None, Some(from)) => Source::Rows(state.rows.range_from(&from, &loaders.rows)),
            (Some(first), Some(from)) if first.negated => {
                probes.push(first);
                Source::Rows(state.rows.range_from(&from, &loaders.rows))
            }
            (Some(first), Some(from)) => match &first.term {
                Term::Eq { name, value } => {
                    open_posting(state, loaders, &TermKey::value(name, value), from, meter)?
                }
                Term::Exists { name, tag } => {
                    open_posting(state, loaders, &TermKey::existence(name, *tag), from, meter)?
                }
                Term::NotEq { name, value } => {
                    probes.push(first);
                    let existence = TermKey::existence(name, value.tag());
                    open_posting(state, loaders, &existence, from, meter)?
                }
                Term::Range { name, lower, upper } => {
                    let tag = range_tag(lower, upper);
                    let run = ValueRun::range(state, loaders, name, tag, lower, upper, meter)?;
                    open_run(run, loaders, from, meter)?
                }
                Term::StartsWith { name, prefix } => {
                    let run = ValueRun::prefix(state, loaders, name, prefix, meter)?;
                    open_run(run, loaders, from, meter)?
                }
            },
        };
        probes.extend(group.iter().skip(1));
        Ok(Self::written(source, probes))
    }

    /// A stream with neither followers nor absent postings.
    fn written(source: Source<'a>, probes: Vec<&'q Literal>) -> Self {
        Self {
            source,
            followers: Vec::new(),
            absent: Vec::new(),
            probes,
            head: None,
            head_row: None,
            replan: None,
        }
    }

    fn open_as(
        evaluation: Evaluation,
        state: &TypedState,
        loaders: &'a NamespaceLoaders<'a>,
        group: &'q [Literal],
        from: Option<RecordId>,
        meter: &mut Meter<'_>,
    ) -> Result<Self, Fault> {
        match evaluation {
            Evaluation::Written => Self::open(state, loaders, group, from, meter),
            Evaluation::Planned => planner::open_group(state, loaders, group, from, false, meter),
            Evaluation::PlannedSets => {
                planner::open_group(state, loaders, group, from, true, meter)
            }
        }
    }

    /// Advances to the group's next match: candidates come from the source
    /// in id order and each is probed by the group's literals in order until
    /// one fails (candidate-major).
    ///
    /// A planned group first moves each follower to the candidate: one with
    /// no entry left ends the group, and one whose next entry lies beyond
    /// the candidate moves the source to that entry (no id in between is in
    /// that posting). The candidate is then probed against the absent
    /// postings and last against the remaining literals on its row. A
    /// written group has neither, so its candidates come from
    /// [`Source::next`] alone and its charges are exactly the written rules.
    /// A planned page group may replace its source, followers and probes
    /// once, after enough candidates failed its probes
    /// ([`planner::missed`]): the new stream starts after the last
    /// candidate, so it yields exactly the matches still to come.
    fn pull(
        &mut self,
        state: &TypedState,
        loaders: &NamespaceLoaders<'_>,
        meter: &mut Meter<'_>,
    ) -> Result<(), Fault> {
        self.head = None;
        self.head_row = None;
        let mut floor = None;
        'candidates: loop {
            let next = match floor.take() {
                None => self.source.next(meter)?,
                Some(floor) => self.source.seek(floor, meter)?,
            };
            let Some((id, row)) = next else {
                return Ok(());
            };
            for follower in &mut self.followers {
                match follower.seek(id, meter)? {
                    None => return Ok(()),
                    Some(at) if at > id => {
                        floor = Some(at);
                        continue 'candidates;
                    }
                    Some(_) => {}
                }
            }
            for posting in &self.absent {
                meter.charge(OperationClass::RecordProbe, 1)?;
                if planner::holds(posting, loaders, id, meter)? {
                    continue 'candidates;
                }
            }
            let mut loaded = row;
            let mut matched = true;
            for literal in &self.probes {
                meter.charge(OperationClass::RecordProbe, 1)?;
                let record = match &mut loaded {
                    Some(record) => record,
                    empty => empty.insert(load_row(state, loaders, id, None, meter)?),
                };
                if !literal_matches(literal, &record.cells) {
                    matched = false;
                    break;
                }
            }
            if matched {
                self.head = Some(id);
                self.head_row = loaded;
                return Ok(());
            }
            // A loaded row failed a literal: a probe miss, which may
            // re-plan the group from the next id on.
            planner::missed(self, state, id, meter)?;
        }
    }

    /// Physical node visits of the group's traversals so far.
    fn note_physical(&self, meter: &mut Meter<'_>) {
        self.source.note_physical(meter);
        for follower in &self.followers {
            follower.note_physical(meter);
        }
    }
}

/// The merged, deduplicated stream of every group's matches.
///
/// The evaluator owns every group from the moment its source is open, also
/// when a later charge rejects, so [`Evaluator::note_physical`] sees every
/// opened source's traversal; see [`evaluate`].
struct Evaluator<'a, 'q> {
    groups: Vec<GroupStream<'a, 'q>>,
}

impl<'a, 'q> Evaluator<'a, 'q> {
    /// Opens every group in order, then pulls every group's first head in
    /// order. A group is kept as soon as it is open, so a rejection while
    /// opening a later group or pulling a head leaves the sources opened so
    /// far in the evaluator.
    fn open(
        &mut self,
        state: &TypedState,
        loaders: &'a NamespaceLoaders<'a>,
        query: &'q Query,
        after: Option<RecordId>,
        evaluation: Evaluation,
        meter: &mut Meter<'_>,
    ) -> Result<(), Fault> {
        // The first id a source may yield; `None` when the cursor is past
        // every id (the sources are then empty).
        let from = match after {
            None => RecordId::from_ordinal(1),
            Some(after) => after
                .ordinal()
                .checked_add(1)
                .and_then(RecordId::from_ordinal),
        };
        for group in &query.groups {
            self.groups.push(GroupStream::open_as(
                evaluation, state, loaders, group, from, meter,
            )?);
        }
        for group in &mut self.groups {
            group.pull(state, loaders, meter)?;
        }
        Ok(())
    }

    /// The smallest head: the next match, if any.
    fn peek(&self) -> Option<RecordId> {
        self.groups.iter().filter_map(|group| group.head).min()
    }

    /// The row of head `id`, when some group already loaded it.
    fn head_row(&self, id: RecordId) -> Option<StoredRecord> {
        self.groups
            .iter()
            .filter(|group| group.head == Some(id))
            .find_map(|group| group.head_row.clone())
    }

    /// Advances every group whose head is `id`, in group order.
    fn advance_past(
        &mut self,
        state: &TypedState,
        loaders: &NamespaceLoaders<'_>,
        id: RecordId,
        meter: &mut Meter<'_>,
    ) -> Result<(), Fault> {
        for group in &mut self.groups {
            if group.head == Some(id) {
                group.pull(state, loaders, meter)?;
            }
        }
        Ok(())
    }

    /// Physical node visits of every opened source's traversal. Called once,
    /// after the last traversal step.
    fn note_physical(&self, meter: &mut Meter<'_>) {
        for group in &self.groups {
            group.note_physical(meter);
        }
    }
}

/// Opens the groups of `query` after `after`, runs `walk` over them and then
/// notes the physical visits of every source that was opened.
///
/// The note follows the walk on every path: success, and a rejection at any
/// charge point (a group's opening, a head pull, an advance or a row
/// emission). Each source the evaluator holds is noted here and nowhere
/// else. A group whose opening rejects never joins the evaluator; the only
/// partial source it can leave, a run stopped at a `TermVisit`, is noted by
/// [`open_run`]. Every visited node is therefore noted exactly once. Noting
/// is not metered, so charges are untouched. (A storage failure discards
/// the trace with the rest of the read.)
fn evaluate<'a, 'q, 'm, T>(
    state: &TypedState,
    loaders: &'a NamespaceLoaders<'a>,
    query: &'q Query,
    after: Option<RecordId>,
    evaluation: Evaluation,
    meter: &mut Meter<'m>,
    walk: impl FnOnce(&mut Evaluator<'a, 'q>, &mut Meter<'m>) -> Result<T, Fault>,
) -> Result<T, Fault> {
    let mut evaluator = Evaluator {
        groups: Vec::with_capacity(query.groups.len()),
    };
    let outcome = evaluator
        .open(state, loaders, query, after, evaluation, meter)
        .and_then(|()| walk(&mut evaluator, meter));
    evaluator.note_physical(meter);
    outcome
}

/// Evaluates `query` lazily after `after` and emits up to `limit` rows.
///
/// Returns the page rows and the id of the last row when a further match
/// exists. Every group is positioned at its first match beyond the page
/// when the page is full, so the terminal claim (`None`) is exact. Both
/// evaluations return the same page; they differ only in charges. A planned
/// page that projects ids only does not read the rows it emits (an offset
/// walk): the charges are the same, `ResultRow` 1 and no bytes per row.
#[allow(clippy::too_many_arguments)]
pub(crate) fn query<'a>(
    state: &TypedState,
    loaders: &'a NamespaceLoaders<'a>,
    query: &Query,
    projection: &Projection,
    limit: usize,
    after: Option<RecordId>,
    evaluation: Evaluation,
    meter: &mut Meter<'_>,
) -> Result<(Vec<Row>, Option<RecordId>), Fault> {
    evaluate(
        state,
        loaders,
        query,
        after,
        evaluation,
        meter,
        |evaluator, meter| {
            let ids_only = evaluation == Evaluation::Planned
                && !projection.key
                && matches!(projection.cells, CellSelect::None);
            page(
                state, loaders, evaluator, projection, limit, ids_only, meter,
            )
        },
    )
}

fn page(
    state: &TypedState,
    loaders: &NamespaceLoaders<'_>,
    evaluator: &mut Evaluator<'_, '_>,
    projection: &Projection,
    limit: usize,
    ids_only: bool,
    meter: &mut Meter<'_>,
) -> Result<(Vec<Row>, Option<RecordId>), Fault> {
    let mut rows: Vec<Row> = Vec::new();
    while let Some(id) = evaluator.peek() {
        if rows.len() == limit {
            let last = rows.last().map(|row| row.id);
            return Ok((rows, last));
        }
        if ids_only {
            // What `emit` charges and returns for an id-only projection.
            meter.charge_group(&[
                (OperationClass::ResultRow, 1),
                (OperationClass::ReadByte, 0),
            ])?;
            rows.push(Row {
                id,
                key: None,
                cells: Vec::new(),
            });
        } else {
            let row = match evaluator.head_row(id) {
                Some(row) => row,
                None => load_row(state, loaders, id, None, meter)?,
            };
            rows.push(emit(id, &row, projection, meter)?);
        }
        evaluator.advance_past(state, loaders, id, meter)?;
    }
    Ok((rows, None))
}

/// Counts every match of `query`. Written: the same enumeration as a page
/// walk with no row emitted. Planned: see [`planner::count`].
pub(crate) fn count<'a>(
    state: &TypedState,
    loaders: &'a NamespaceLoaders<'a>,
    query: &Query,
    evaluation: Evaluation,
    meter: &mut Meter<'_>,
) -> Result<u64, Fault> {
    match evaluation {
        Evaluation::Written => enumerate(state, loaders, query, evaluation, meter),
        Evaluation::Planned | Evaluation::PlannedSets => {
            planner::count(state, loaders, query, meter)
        }
    }
}

/// Counts the distinct ids every group yields, merged as a page walk.
fn enumerate<'a>(
    state: &TypedState,
    loaders: &'a NamespaceLoaders<'a>,
    query: &Query,
    evaluation: Evaluation,
    meter: &mut Meter<'_>,
) -> Result<u64, Fault> {
    evaluate(
        state,
        loaders,
        query,
        None,
        evaluation,
        meter,
        |evaluator, meter| {
            let mut total = 0u64;
            while let Some(id) = evaluator.peek() {
                total += 1;
                evaluator.advance_past(state, loaders, id, meter)?;
            }
            Ok(total)
        },
    )
}

/// A storage failure of a namespace-local walk outside metered execution.
pub(crate) fn storage(fault: Fault) -> StorageError {
    match fault {
        Fault::Storage(error) => error,
        Fault::Reject(reason) => unreachable!("an unmetered walk was rejected: {reason}"),
    }
}
