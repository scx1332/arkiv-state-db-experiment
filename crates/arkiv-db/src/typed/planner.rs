//! Planned evaluation of query and count reads: each AND-group is driven by
//! its cheapest index source instead of its first literal.
//!
//! A local read opts in with [`Budget::planned`](crate::Budget::planned);
//! every other read, block execution's expiry sweep included, keeps the
//! written evaluation and its canonical charges. A planned read returns
//! exactly what the written evaluation returns: the same rows in the same
//! id order, the same `next` (an exact claim) and the same counts. Every
//! source still yields ids in ascending order after the cursor, and a match
//! is still an id every literal of its group holds for, so only the work,
//! hence the charges and the point where a budget ends the read, differ.
//! The charges are a pure function of the state and the query: sizes come
//! from the posting entry counts stored in the term leaves, never from
//! timing, caches or storage layout.
//!
//! # Planning one group
//!
//! `QueryGroup` 1, then, before any term is read, a group that no record can
//! satisfy by the one-cell-per-name rule (two positive literals that need
//! different types of one name, two different `Eq` values of one name, `Eq`
//! with `NotEq` of the same value, a literal with its own negation, a
//! positive literal with `NOT Exists` of its name and type) is empty and
//! costs nothing more. Then each literal in written order:
//!
//! - positive `Eq`/`Exists`: `TermSeek` 1 reads its term leaf; a missing
//!   term empties the group (planning stops there). Its posting is a
//!   *positive posting* of known size.
//! - positive `NotEq`: `TermSeek` 1 for the existence term of its type (a
//!   positive posting, the literal's *domain*; missing empties the group),
//!   then `TermSeek` 1 for its value term, an *absent posting* when present.
//! - negated `Eq`/`Exists`: `TermSeek` 1; the term, when present, is an
//!   absent posting. One that holds every live record empties the group.
//! - positive `Range`/`StartsWith`: a *run*. `Range` literals on one
//!   `(name, type)` are one run over the intersection of their bounds.
//! - anything else (negated `NotEq`, `Range`, `StartsWith`) is a *row
//!   probe*.
//!
//! Each run is then walked as `open_run` walks it, `TermSeek` 1 and
//! `TermVisit` 1 per qualifying term, summing its postings' sizes (postings
//! of distinct values of one name are disjoint, so the sum is the run's
//! exact match count). A walk stops, abandoning the run to a row probe,
//! once its cost (matches plus terms) reaches the cheapest source found so
//! far, or after [`RUN_WALK_CAP`] terms while another source competes (a
//! page group may later re-plan with longer walks; see below). A page read
//! with no positive posting compares runs with the smallest domain, or the
//! live row count when there is none; a count with no positive posting
//! walks its first run completely. A completed empty run empties the group.
//!
//! A walk keeps the ids of its direct postings (at or after the read's
//! first id) and the handles of its chunked ones; a completed run merges
//! the direct ids, sorted, as one more posting.
//!
//! The driver is the cheapest of the positive postings (by size) and the
//! completed runs (by matches plus terms, since a run is re-walked on every
//! page); ties go to a posting, then to the earlier literal. A group with
//! neither is driven by its smallest `NotEq` domain, else by the row map.
//! `NotEq` and negated literals therefore never drive while a positive
//! literal can. Every other positive posting (each term once) becomes a
//! *follower*, smallest first, except one holding every live record, which
//! every candidate passes. Absent postings are probed largest first, then
//! the row probes in written order. Other completed runs become row probes.
//!
//! # Evaluation
//!
//! The driver yields candidates in id order as before (`PostingEntry` 1 per
//! posting or run entry, `RowVisit` 1 per row). Each follower is moved to
//! the candidate: a follower at most [`DENSE_RATIO`] times the driver's
//! size first steps one entry forward (`PostingEntry` 1), and otherwise, or
//! when that falls short, it repositions from its root (`RecordProbe` 1, a
//! membership seek, which covers the descent and the first entry at or
//! after the candidate). A follower with no entry left ends the group; one
//! whose next entry lies beyond the candidate moves the driver to that
//! entry (a leapfrog): a driving posting steps [`DRIVER_GALLOP`] entry and
//! then repositions, any other driver steps. An absent posting is probed
//! by id (`RecordProbe` 1). A row probe loads the candidate's row once and
//! charges `RecordProbe` 1 per literal, as written probes do. A candidate
//! passing everything is the group's head; pages and the union over groups
//! are unchanged.
//!
//! # Re-planning a page group
//!
//! A run stopped by [`RUN_WALK_CAP`] leaves its literals to row probes: the
//! group's candidates come from another source, or from the row map, and
//! each one's row is loaded to test them. When the run's matches lie far
//! from the cursor in id order, nearly every candidate fails. So a page
//! group whose first plan stopped a run at its cap counts its *probe
//! misses*, candidates whose loaded row failed a literal. At the
//! [`REPLAN_MISSES`]th, if the read allows longer walks
//! ([`Budget::walk_long_runs`](crate::Budget::walk_long_runs)) and has more
//! terms left than [`RUN_WALK_CAP`], the group is planned again, once, from
//! the id after that candidate: the same rules, with every run walked up to
//! what the read has left of its allowance (at most
//! [`LONG_RUN_TERMS`](crate::LONG_RUN_TERMS) over the read, never below
//! [`RUN_WALK_CAP`]) but at most [`RUN_WALK_CAP`] chunked postings, each of
//! which the merge positions in its directory without a charge. The terms a
//! re-plan walks come off the allowance whether or not its runs complete.
//! The cost comparison is unchanged: a run is still abandoned once its
//! matches plus terms reach the cheapest other source (or the live row
//! count), so the re-plan makes the run the driver, with a posting as its
//! follower, only when it is cheaper. The new plan's stream replaces the
//! group's source, followers, absent postings and probes; whatever it is,
//! the group never re-plans again. A stream planned from an id yields
//! exactly the matches from that id on, so the page is the one the first
//! plan would have read. The re-plan is charged as a plan is (`TermSeek` 1
//! per lookup, `TermVisit` 1 per term), without a second `QueryGroup`.
//! Counts never re-plan.
//!
//! # Counts
//!
//! A count whose groups are pairwise disjoint (by the rule above applied to
//! the union of two groups) is the sum of its groups' counts, so a union of
//! distinct values of one name never deduplicates; otherwise the planned
//! groups are merged and every distinct id is counted once, as written.
//! A group whose plan leaves only its driver is answered from sizes: the
//! posting's entry count, the run's summed matches, or the live row count,
//! less the sizes of its absent postings when they are pairwise disjoint and
//! each inside the driver (the row map, or a value term of the driver's
//! existence term). A group that postings decide, its driver a posting of
//! more than seven ids and no literal left to a row probe, is counted by
//! chunk-wise set operations ([`super::sets`]): the driver's containers
//! intersected with its followers' and less its absent postings', chunk by
//! chunk, without materializing ids. Every other group, and overlapping
//! groups, are enumerated with no row loaded unless a row probe needs it.

use std::{
    cmp::{Ordering, Reverse},
    collections::BinaryHeap,
    ops::Bound,
    sync::Arc,
};

use arkiv_db_trie::Probe;

use super::{
    Evaluation, GroupStream, PostingRange, Source, TypedState, ValueRun, enumerate, lookup, prime,
    range_tag,
    sets::{SetIds, Sets},
};
use crate::{
    layout::{Posting, TermKey},
    meter::{Meter, OperationClass},
    nodes::{Fault, Loader, NamespaceLoaders},
    query::{Literal, Query, Term},
    record::{CellName, RecordId, TypeTag, Value},
};

/// Most value terms one run's estimate visits while another source
/// competes with it, the row map included, in a page's first plan, and most
/// chunked postings a re-plan's walk takes. Bounds the planning work of a
/// wide `Range` or a short prefix to a constant per page until the group
/// re-plans ([`REPLAN_MISSES`]).
pub(crate) const RUN_WALK_CAP: u64 = 65_536;

/// Probe misses (candidates whose loaded row failed a literal) after which
/// a planned page group whose first plan stopped a run at its cap re-plans
/// once with raised caps, if the read allows it
/// ([`crate::Budget::walk_long_runs`]). Under half a second of cold row
/// loads; a page of 100 over matches at least 5% dense among the
/// candidates never reaches it.
pub(crate) const REPLAN_MISSES: u64 = 2_048;

/// Entries a driving posting steps forward, when a follower moved the
/// floor, before it repositions from its root instead. A step and a
/// repositioning cost one unit each under the live schedule, so one step
/// first only pays when the floor is the next entry, and is physically
/// cheaper then.
const DRIVER_GALLOP: usize = 1;

/// A follower is dense when it holds at most this many times the driver's
/// matches: it then steps one entry forward before it repositions, since
/// its next entry is often the candidate. A sparser one repositions at
/// once.
const DENSE_RATIO: u64 = 2;

/// Entries a follower of `size` steps before it repositions, under a driver
/// of `matches`.
fn follower_gallop(size: u64, matches: u64) -> usize {
    usize::from(matches != 0 && size <= matches.saturating_mul(DENSE_RATIO))
}

/// A forward-only position in one posting: a planned group's driver or one
/// of its followers.
pub(crate) struct PostingCursor<'a> {
    posting: Posting,
    loader: &'a Loader<'a>,
    /// `None` until a follower's first seek positions it.
    range: Option<PostingRange<'a>>,
    /// The entry the cursor stands on.
    head: Option<RecordId>,
    /// No entry is left at or after the last position.
    ended: bool,
    /// Entries [`Self::seek`] steps before it repositions.
    gallop: usize,
    /// Node visits of the ranges a repositioning replaced.
    retired: u64,
}

impl<'a> PostingCursor<'a> {
    /// A driving posting positioned at `from`; its first step reads the
    /// first entry at or after it.
    fn driving(posting: Posting, loader: &'a Loader<'a>, from: RecordId) -> Self {
        let range = posting.range_from(from, loader);
        Self {
            posting,
            loader,
            range: Some(range),
            head: None,
            ended: false,
            gallop: DRIVER_GALLOP,
            retired: 0,
        }
    }

    /// A follower, positioned by its first seek.
    fn following(posting: Posting, loader: &'a Loader<'a>, gallop: usize) -> Self {
        Self {
            posting,
            loader,
            range: None,
            head: None,
            ended: false,
            gallop,
            retired: 0,
        }
    }

    /// Steps to the next entry, charging `PostingEntry` 1 after the node
    /// step that reveals it.
    pub(crate) fn step(&mut self, meter: &mut Meter<'_>) -> Result<Option<RecordId>, Fault> {
        if self.ended {
            return Ok(None);
        }
        let range = self
            .range
            .as_mut()
            .expect("only a positioned cursor steps: a follower is sought first");
        match range.next() {
            None => {
                self.ended = true;
                self.head = None;
                Ok(None)
            }
            Some(entry) => {
                let id = entry?;
                meter.charge(OperationClass::PostingEntry, 1)?;
                self.head = Some(id);
                Ok(Some(id))
            }
        }
    }

    /// The first entry at or after `target`, moving forward only: the
    /// current entry when it already is, else up to the gallop's steps,
    /// else one repositioning from the posting's root (`RecordProbe` 1,
    /// covering the descent and the entry it lands on). Targets of one
    /// cursor never decrease.
    pub(crate) fn seek(
        &mut self,
        target: RecordId,
        meter: &mut Meter<'_>,
    ) -> Result<Option<RecordId>, Fault> {
        if self.ended {
            return Ok(None);
        }
        if let Some(head) = self.head
            && head >= target
        {
            return Ok(Some(head));
        }
        if self.range.is_some() {
            for _ in 0..self.gallop {
                match self.step(meter)? {
                    None => return Ok(None),
                    Some(id) if id >= target => return Ok(Some(id)),
                    Some(_) => {}
                }
            }
        }
        self.reposition(target, meter)
    }

    /// Repositions at `target` from the posting's root: `RecordProbe` 1,
    /// charged first, covers the descent and the entry it lands on.
    fn reposition(
        &mut self,
        target: RecordId,
        meter: &mut Meter<'_>,
    ) -> Result<Option<RecordId>, Fault> {
        meter.charge(OperationClass::RecordProbe, 1)?;
        if let Some(range) = self.range.take() {
            self.retired += range.probe().nodes;
        }
        let mut range = self.posting.range_from(target, self.loader);
        let first = range.next();
        self.range = Some(range);
        match first {
            None => {
                self.ended = true;
                self.head = None;
                Ok(None)
            }
            Some(entry) => {
                let id = entry?;
                self.head = Some(id);
                Ok(Some(id))
            }
        }
    }

    /// Physical node visits of the cursor's traversals so far.
    pub(crate) fn note_physical(&self, meter: &mut Meter<'_>) {
        let current = self.range.as_ref().map_or(0, |range| range.probe().nodes);
        meter.note_index_nodes(self.retired + current);
    }
}

/// Whether `id` is in `posting`: one membership lookup, whose charge the
/// caller takes first.
pub(crate) fn holds(
    posting: &Posting,
    loaders: &NamespaceLoaders<'_>,
    id: RecordId,
    meter: &mut Meter<'_>,
) -> Result<bool, Fault> {
    let mut probe = Probe::new();
    let found = posting.contains(id, &loaders.postings, &mut probe);
    meter.note_index_nodes(probe.nodes);
    Ok(found?)
}

/// What a positive literal needs of its name: an attribute of `tag`, with
/// `value` for `Eq`.
struct Need<'q> {
    name: &'q CellName,
    tag: TypeTag,
    value: Option<&'q Value>,
    /// The value a positive `NotEq` excludes.
    excluded: Option<&'q Value>,
}

fn need(literal: &Literal) -> Option<Need<'_>> {
    if literal.negated {
        return None;
    }
    let (name, tag, value, excluded) = match &literal.term {
        Term::Eq { name, value } => (name, value.tag(), Some(value), None),
        Term::NotEq { name, value } => (name, value.tag(), None, Some(value)),
        Term::Exists { name, tag } => (name, *tag, None, None),
        Term::Range { name, lower, upper } => (name, range_tag(lower, upper), None, None),
        Term::StartsWith { name, .. } => (name, TypeTag::Str, None, None),
    };
    Some(Need {
        name,
        tag,
        value,
        excluded,
    })
}

/// Whether no record can hold every literal at once. Sound, not complete:
/// a record has at most one cell per name, so positive literals needing
/// different types of one name, two different `Eq` values of one name, or
/// `Eq` and `NotEq` of one value cannot all hold, and neither can a literal
/// and its negation, nor a positive literal and `NOT Exists` of its name and
/// type.
fn contradicts(literals: &[&Literal]) -> bool {
    let needs: Vec<Need<'_>> = literals
        .iter()
        .filter_map(|literal| need(literal))
        .collect();
    for (index, left) in needs.iter().enumerate() {
        for right in &needs[index + 1..] {
            if left.name != right.name {
                continue;
            }
            if left.tag != right.tag {
                return true;
            }
            if let (Some(a), Some(b)) = (left.value, right.value)
                && a != b
            {
                return true;
            }
            let excludes = |value: Option<&Value>, excluded: Option<&Value>| {
                value.is_some() && value == excluded
            };
            if excludes(left.value, right.excluded) || excludes(right.value, left.excluded) {
                return true;
            }
        }
    }
    literals
        .iter()
        .filter(|literal| literal.negated)
        .any(|negated| {
            literals
                .iter()
                .any(|other| !other.negated && other.term == negated.term)
                || match &negated.term {
                    Term::Exists { name, tag } => needs
                        .iter()
                        .any(|need| need.name == name && need.tag == *tag),
                    _ => false,
                }
        })
}

/// Whether no record matches two of the groups at once.
fn pairwise_disjoint(groups: &[Vec<Literal>]) -> bool {
    groups.iter().enumerate().all(|(index, left)| {
        groups[index + 1..].iter().all(|right| {
            let both: Vec<&Literal> = left.iter().chain(right).collect();
            contradicts(&both)
        })
    })
}

/// What a plan is for: a run competes with the row map on a page, but a
/// count walks a lone run completely (its matches are the count).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Purpose {
    Page,
    Count,
}

/// A posting found by a term lookup, with its written position.
struct Found {
    term: TermKey,
    posting: Posting,
    order: usize,
}

impl Found {
    fn len(&self) -> u64 {
        self.posting.len()
    }
}

/// The run of one or more positive `Range`/`StartsWith` literals.
struct RunSpec<'q> {
    name: CellName,
    tag: TypeTag,
    shape: Shape,
    literals: Vec<(usize, &'q Literal)>,
}

enum Shape {
    Range {
        lower: Bound<Value>,
        upper: Bound<Value>,
    },
    Prefix(Arc<str>),
}

/// A walked run: its postings, the direct ones as their ids, and its sizes.
struct Walked {
    /// The ids at or after the read's first id of the run's direct postings,
    /// in walk order. A record holds one cell of a name, so the postings of
    /// a run, distinct values of one name, never share an id.
    direct: Vec<RecordId>,
    /// The run's chunked postings.
    chunked: Vec<Posting>,
    /// The ids of every posting of the run.
    matches: u64,
    terms: u64,
}

/// Where a run's walk gives up: after `terms` value terms or `chunked`
/// chunked postings.
#[derive(Clone, Copy)]
struct WalkCaps {
    terms: u64,
    chunked: u64,
}

/// How a run's walk ended.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Stop {
    /// Every qualifying term was visited.
    Complete,
    /// Its matches plus terms reached the cost of another source.
    Cost,
    /// Its caps stopped it.
    Cap,
}

impl WalkCaps {
    const UNLIMITED: Self = Self {
        terms: u64::MAX,
        chunked: u64::MAX,
    };

    /// A page's first plan: [`RUN_WALK_CAP`] terms.
    fn first() -> Self {
        Self {
            terms: walk_cap(),
            chunked: u64::MAX,
        }
    }

    /// A re-plan: what the read still allows its re-plans to walk, never
    /// less than the first plan, but at most [`RUN_WALK_CAP`] chunked
    /// postings.
    fn raised(meter: &Meter<'_>) -> Self {
        Self {
            terms: walk_cap().max(meter.long_run_terms()),
            chunked: walk_cap(),
        }
    }
}

/// [`RUN_WALK_CAP`].
#[cfg(not(test))]
const fn walk_cap() -> u64 {
    RUN_WALK_CAP
}

/// [`RUN_WALK_CAP`], or what the tests of this module set on their thread.
#[cfg(test)]
fn walk_cap() -> u64 {
    tests::WALK_CAP.get()
}

/// [`REPLAN_MISSES`].
#[cfg(not(test))]
const fn replan_misses() -> u64 {
    REPLAN_MISSES
}

/// [`REPLAN_MISSES`], or what the tests of this module set on their thread.
#[cfg(test)]
fn replan_misses() -> u64 {
    tests::REPLAN_MISSES.get()
}

enum Driver {
    /// No live record matches.
    Empty,
    Posting(Found),
    Run(Walked),
    Rows,
}

struct Plan<'q> {
    driver: Driver,
    followers: Vec<Found>,
    absent: Vec<Found>,
    probes: Vec<&'q Literal>,
    /// A run's walk was stopped by its caps.
    capped: bool,
}

impl Plan<'_> {
    const fn empty() -> Self {
        Self {
            driver: Driver::Empty,
            followers: Vec::new(),
            absent: Vec::new(),
            probes: Vec::new(),
            capped: false,
        }
    }
}

/// What a planned page group needs to re-plan itself once (see the module
/// docs): its literals, the loaders its sources borrow and its probe misses
/// so far.
pub(super) struct Replan<'a, 'q> {
    group: &'q [Literal],
    loaders: &'a NamespaceLoaders<'a>,
    misses: u64,
}

/// The tighter of two bounds of one ordered type: the one whose value
/// compares `tighter` to the other's (`Greater` for lower bounds, `Less`
/// for upper), and the excluded one of two equal values.
fn tighter(left: Bound<Value>, right: Bound<Value>, tighter: Ordering) -> Bound<Value> {
    match (&left, &right) {
        (Bound::Unbounded, _) => right,
        (_, Bound::Unbounded) => left,
        (Bound::Included(a) | Bound::Excluded(a), Bound::Included(b) | Bound::Excluded(b)) => {
            match a.cmp_ordered(b) {
                Some(order) if order == tighter => left,
                Some(order) if order == tighter.reverse() => right,
                _ if matches!(left, Bound::Excluded(_)) => left,
                _ => right,
            }
        }
    }
}

/// Adds a positive `Range` or `StartsWith` literal to the group's runs:
/// a `Range` joins an earlier `Range` run of its `(name, type)`.
fn add_run<'q>(runs: &mut Vec<RunSpec<'q>>, order: usize, literal: &'q Literal) {
    match &literal.term {
        Term::Range { name, lower, upper } => {
            let tag = range_tag(lower, upper);
            let joined = runs.iter_mut().find(|run| {
                run.name == *name && run.tag == tag && matches!(run.shape, Shape::Range { .. })
            });
            match joined {
                Some(run) => {
                    if let Shape::Range {
                        lower: run_lower,
                        upper: run_upper,
                    } = &mut run.shape
                    {
                        *run_lower = tighter(run_lower.clone(), lower.clone(), Ordering::Greater);
                        *run_upper = tighter(run_upper.clone(), upper.clone(), Ordering::Less);
                    }
                    run.literals.push((order, literal));
                }
                None => runs.push(RunSpec {
                    name: name.clone(),
                    tag,
                    shape: Shape::Range {
                        lower: lower.clone(),
                        upper: upper.clone(),
                    },
                    literals: vec![(order, literal)],
                }),
            }
        }
        Term::StartsWith { name, prefix } => runs.push(RunSpec {
            name: name.clone(),
            tag: TypeTag::Str,
            shape: Shape::Prefix(Arc::clone(prefix)),
            literals: vec![(order, literal)],
        }),
        _ => unreachable!("only ranges and prefixes are runs"),
    }
}

/// Walks a run's qualifying value terms in key order as `open_run` does
/// (`TermSeek` 1, then `TermVisit` 1 per qualifying term), collecting
/// their postings, of the direct ones only the ids at or after `from`.
/// Returns what it visited and how it ended: early once `caps` would be
/// passed, or once the matches plus terms reach `limit`.
fn walk_run(
    state: &TypedState,
    loaders: &NamespaceLoaders<'_>,
    run: &RunSpec<'_>,
    limit: u64,
    caps: WalkCaps,
    from: RecordId,
    meter: &mut Meter<'_>,
) -> Result<(Walked, Stop), Fault> {
    let name = &run.name;
    let mut terms = match &run.shape {
        Shape::Range { lower, upper } => {
            ValueRun::range(state, loaders, name, run.tag, lower, upper, meter)?
        }
        Shape::Prefix(prefix) => ValueRun::prefix(state, loaders, name, prefix, meter)?,
    };
    let mut walked = Walked {
        direct: Vec::new(),
        chunked: Vec::new(),
        matches: 0,
        terms: 0,
    };
    let mut walk = || -> Result<Stop, Fault> {
        while let Some((_, posting)) = terms.next()? {
            let chunked = posting.directory().is_some();
            if walked.terms == caps.terms
                || (chunked && walked.chunked.len() as u64 == caps.chunked)
            {
                return Ok(Stop::Cap);
            }
            meter.charge(OperationClass::TermVisit, 1)?;
            walked.terms += 1;
            walked.matches += posting.len();
            match posting {
                Posting::Direct(ids) => walked
                    .direct
                    .extend(ids.iter().copied().filter(|id| *id >= from)),
                chunked => walked.chunked.push(chunked),
            }
            if walked.matches.saturating_add(walked.terms) >= limit {
                return Ok(Stop::Cost);
            }
        }
        Ok(Stop::Complete)
    };
    let stop = walk();
    meter.note_index_nodes(terms.nodes());
    Ok((walked, stop?))
}

/// Keeps the first posting of each term not already in `seen`.
fn dedup_terms(found: &mut Vec<Found>, seen: &mut Vec<TermKey>) {
    found.retain(|found| {
        let fresh = !seen.contains(&found.term);
        seen.push(found.term.clone());
        fresh
    });
}

/// Plans one group (after its `QueryGroup` charge) for a read from `from`:
/// a page's first plan, or with `raised` caps its re-plan; see the module
/// docs.
fn plan<'q>(
    state: &TypedState,
    loaders: &NamespaceLoaders<'_>,
    group: &'q [Literal],
    purpose: Purpose,
    from: RecordId,
    raised: bool,
    meter: &mut Meter<'_>,
) -> Result<Plan<'q>, Fault> {
    let literals: Vec<&Literal> = group.iter().collect();
    if contradicts(&literals) {
        return Ok(Plan::empty());
    }
    let live = state.rows.len();
    let mut positives: Vec<Found> = Vec::new();
    let mut domains: Vec<Found> = Vec::new();
    let mut absent: Vec<Found> = Vec::new();
    let mut runs: Vec<RunSpec<'q>> = Vec::new();
    let mut probes: Vec<(usize, &'q Literal)> = Vec::new();
    for (order, literal) in group.iter().enumerate() {
        let mut find = |term: TermKey| -> Result<Option<Found>, Fault> {
            let posting = lookup(state, loaders, &term, meter)?;
            Ok(posting.map(|posting| Found {
                term,
                posting,
                order,
            }))
        };
        match (&literal.term, literal.negated) {
            (Term::Eq { name, value }, false) => {
                let Some(found) = find(TermKey::value(name, value))? else {
                    return Ok(Plan::empty());
                };
                positives.push(found);
            }
            (Term::Exists { name, tag }, false) => {
                let Some(found) = find(TermKey::existence(name, *tag))? else {
                    return Ok(Plan::empty());
                };
                positives.push(found);
            }
            (Term::NotEq { name, value }, false) => {
                let Some(found) = find(TermKey::existence(name, value.tag()))? else {
                    return Ok(Plan::empty());
                };
                domains.push(found);
                absent.extend(find(TermKey::value(name, value))?);
            }
            (Term::Eq { name, value }, true) => {
                absent.extend(find(TermKey::value(name, value))?);
            }
            (Term::Exists { name, tag }, true) => {
                absent.extend(find(TermKey::existence(name, *tag))?);
            }
            (Term::Range { .. } | Term::StartsWith { .. }, false) => {
                add_run(&mut runs, order, literal);
            }
            _ => probes.push((order, literal)),
        }
    }
    // A negated literal whose posting holds every live record excludes all.
    if absent.iter().any(|found| found.len() == live) {
        return Ok(Plan::empty());
    }
    // The cheapest positive posting, then each run against the cheapest
    // source so far: a run completes only below its bound, so the last run
    // that completes is cheaper than every source before it.
    let mut best = positives.iter().map(Found::len).min();
    let mut chosen: Option<(usize, Walked)> = None;
    let mut capped = false;
    for (index, run) in runs.iter().enumerate() {
        let caps = if raised {
            WalkCaps::raised(meter)
        } else {
            WalkCaps::first()
        };
        let (limit, caps) = match (best, purpose) {
            (Some(cost), _) => (cost, caps),
            (None, Purpose::Count) => (u64::MAX, WalkCaps::UNLIMITED),
            (None, Purpose::Page) => (
                domains
                    .iter()
                    .map(Found::len)
                    .min()
                    .unwrap_or(live)
                    .min(live),
                caps,
            ),
        };
        let (walked, stop) = walk_run(state, loaders, run, limit, caps, from, meter)?;
        if raised {
            meter.spend_long_run_terms(walked.terms);
        }
        match stop {
            Stop::Complete if walked.terms == 0 => return Ok(Plan::empty()),
            Stop::Complete => {
                best = Some(walked.matches + walked.terms);
                chosen = Some((index, walked));
            }
            Stop::Cap => capped = true,
            Stop::Cost => {}
        }
    }
    for (index, run) in runs.iter().enumerate() {
        if chosen.as_ref().is_none_or(|(chosen, _)| *chosen != index) {
            probes.extend(run.literals.iter().copied());
        }
    }
    probes.sort_by_key(|(order, _)| *order);
    let probes = probes.into_iter().map(|(_, literal)| literal).collect();
    // Each positive term once, then the driver.
    let mut seen: Vec<TermKey> = Vec::new();
    dedup_terms(&mut positives, &mut seen);
    dedup_terms(&mut domains, &mut seen);
    let take_smallest = |found: &mut Vec<Found>| {
        let index = found
            .iter()
            .enumerate()
            .min_by_key(|(_, found)| (found.len(), found.order))
            .map(|(index, _)| index)?;
        Some(found.remove(index))
    };
    let driver = if let Some((_, walked)) = chosen {
        Driver::Run(walked)
    } else if let Some(found) = take_smallest(&mut positives) {
        Driver::Posting(found)
    } else if let Some(found) = take_smallest(&mut domains) {
        Driver::Posting(found)
    } else {
        Driver::Rows
    };
    let mut followers: Vec<Found> = positives
        .into_iter()
        .chain(domains)
        .filter(|found| found.len() != live)
        .collect();
    followers.sort_by_key(|found| (found.len(), found.order));
    dedup_terms(&mut absent, &mut Vec::new());
    absent.sort_by_key(|found| (Reverse(found.len()), found.order));
    Ok(Plan {
        driver,
        followers,
        absent,
        probes,
        capped,
    })
}

/// The number of matches a plan's sizes already decide: an empty plan, or
/// one left with its driver alone, less absent postings that are pairwise
/// disjoint and each inside the driver. `None` when the group must be
/// enumerated.
fn closed_count(plan: &Plan<'_>, live: u64) -> Option<u64> {
    if !plan.followers.is_empty() || !plan.probes.is_empty() {
        return None;
    }
    let (size, inside): (u64, &dyn Fn(&TermKey) -> bool) = match &plan.driver {
        Driver::Empty => return Some(0),
        Driver::Posting(found) => (found.len(), &|term: &TermKey| {
            *term == found.term
                || (found.term.value.is_none()
                    && term.name == found.term.name
                    && term.tag == found.term.tag)
        }),
        Driver::Run(walked) => (walked.matches, &|_: &TermKey| false),
        Driver::Rows => (live, &|_: &TermKey| true),
    };
    if plan.absent.is_empty() {
        return Some(size);
    }
    let disjoint = plan.absent.iter().enumerate().all(|(index, left)| {
        plan.absent[index + 1..].iter().all(|right| {
            left.term.name == right.term.name
                && (left.term.tag != right.term.tag
                    || (left.term.value.is_some()
                        && right.term.value.is_some()
                        && left.term.value != right.term.value))
        })
    });
    if !disjoint || !plan.absent.iter().all(|found| inside(&found.term)) {
        return None;
    }
    plan.absent
        .iter()
        .try_fold(size, |left, found| left.checked_sub(found.len()))
}

/// Positions a completely walked run at `from`, the `from` it was walked
/// for, as `open_run` does: each posting's seek and first entry are stepped
/// at once to prime the merge, the direct postings' ids (already from
/// `from` on) merged in advance as one sorted list. Priming is not charged
/// (the walk charged each term), so an interrupt is observed before the
/// sort and before each chunked posting: a count's run is not capped and
/// may hold millions. On a storage failure or an interrupt the postings
/// positioned so far are noted here, since no group will own them.
fn position_run<'a>(
    walked: Walked,
    loaders: &'a NamespaceLoaders<'a>,
    from: RecordId,
    meter: &mut Meter<'_>,
) -> Result<Source<'a>, Fault> {
    let mut postings = Vec::with_capacity(walked.chunked.len() + 1);
    let mut heads = BinaryHeap::new();
    meter.check_interrupt().map_err(Fault::from)?;
    let mut direct = walked.direct;
    direct.sort_unstable();
    prime(
        &mut heads,
        &mut postings,
        PostingRange::sorted(Arc::from(direct)),
    )?;
    for posting in walked.chunked {
        let primed = meter.check_interrupt().map_err(Fault::from).and_then(|()| {
            let entries = posting.range_from(from, &loaders.postings);
            prime(&mut heads, &mut postings, entries)
        });
        if let Err(error) = primed {
            Source::Run { heads, postings }.note_physical(meter);
            return Err(error);
        }
    }
    Ok(Source::Run { heads, postings })
}

/// Whether groups that postings decide are enumerated chunk by chunk
/// ([`super::sets`]): always, except where the tests of this module switch
/// it off on their thread to compare with the stream.
#[cfg(not(test))]
const fn sets_enabled() -> bool {
    true
}

#[cfg(test)]
fn sets_enabled() -> bool {
    tests::SETS.get()
}

/// Whether postings decide a plan's group, so that it is enumerated by
/// chunk-wise set operations ([`into_sets`]): its driver is a chunked
/// posting (more than seven ids) and no literal is left to a row probe.
fn decided_by_postings(plan: &Plan<'_>) -> bool {
    sets_enabled()
        && plan.probes.is_empty()
        && matches!(&plan.driver, Driver::Posting(found) if found.posting.directory().is_some())
}

/// The chunk-wise set operation of a plan that postings decide
/// ([`decided_by_postings`]) from `from`: its followers are kept and its
/// absent postings removed, in the plan's order.
fn into_sets<'a>(plan: Plan<'_>, loaders: &'a NamespaceLoaders<'a>, from: RecordId) -> Sets<'a> {
    let Driver::Posting(driver) = plan.driver else {
        unreachable!("a plan that postings decide is driven by a posting")
    };
    let directory = driver
        .posting
        .directory()
        .expect("a plan that postings decide is driven by a chunked posting");
    let others = plan
        .followers
        .into_iter()
        .map(|found| (found.posting, true))
        .chain(plan.absent.into_iter().map(|found| (found.posting, false)))
        .collect();
    Sets::new(directory, others, &loaders.postings, from)
}

/// A planned group's stream positioned at `from`.
fn stream<'a, 'q>(
    state: &TypedState,
    loaders: &'a NamespaceLoaders<'a>,
    plan: Plan<'q>,
    from: RecordId,
    meter: &mut Meter<'_>,
) -> Result<GroupStream<'a, 'q>, Fault> {
    let live = state.rows.len();
    let (source, matches) = match plan.driver {
        Driver::Empty => (Source::Empty, 0),
        Driver::Posting(found) => {
            let matches = found.len();
            (
                Source::Cursor(PostingCursor::driving(
                    found.posting,
                    &loaders.postings,
                    from,
                )),
                matches,
            )
        }
        Driver::Run(walked) => {
            let matches = walked.matches;
            (position_run(walked, loaders, from, meter)?, matches)
        }
        Driver::Rows => (
            Source::Rows(state.rows.range_from(&from, &loaders.rows)),
            live,
        ),
    };
    let followers = plan
        .followers
        .into_iter()
        .map(|found| {
            let gallop = follower_gallop(found.len(), matches);
            PostingCursor::following(found.posting, &loaders.postings, gallop)
        })
        .collect();
    Ok(GroupStream {
        source,
        followers,
        absent: plan.absent.into_iter().map(|found| found.posting).collect(),
        probes: plan.probes,
        head: None,
        head_row: None,
        replan: None,
    })
}

/// Opens one group for planned evaluation after the cursor: `QueryGroup` 1,
/// then the plan (see the module docs); a cursor past every id plans
/// nothing. With `sets`, a group that postings decide yields its matches
/// from chunk-wise set operations ([`super::sets`]) instead of its stream.
pub(crate) fn open_group<'a, 'q>(
    state: &TypedState,
    loaders: &'a NamespaceLoaders<'a>,
    group: &'q [Literal],
    from: Option<RecordId>,
    sets: bool,
    meter: &mut Meter<'_>,
) -> Result<GroupStream<'a, 'q>, Fault> {
    meter.charge(OperationClass::QueryGroup, 1)?;
    let Some(from) = from else {
        return Ok(GroupStream::written(Source::Empty, Vec::new()));
    };
    let plan = plan(state, loaders, group, Purpose::Page, from, false, meter)?;
    if sets && decided_by_postings(&plan) {
        let ids = SetIds::new(into_sets(plan, loaders, from));
        return Ok(GroupStream::written(Source::Sets(ids), Vec::new()));
    }
    let capped = plan.capped;
    let mut opened = stream(state, loaders, plan, from, meter)?;
    if capped && meter.long_run_terms() > walk_cap() {
        opened.replan = Some(Replan {
            group,
            loaders,
            misses: 0,
        });
    }
    Ok(opened)
}

/// Counts a probe miss of `group`, a candidate `id` whose row failed one of
/// its literals. At the [`REPLAN_MISSES`]th miss of a group that may re-plan,
/// it re-plans once, from the id after `id`, with raised caps, when the
/// read still allows more terms than [`RUN_WALK_CAP`]; the new plan's
/// stream replaces the group's. Whatever the outcome, the group does not
/// re-plan again. The old sources' traversals are noted first, and the
/// group is left empty until the new stream is in place, so every visited
/// node is noted once even if the re-plan fails.
pub(super) fn missed(
    group: &mut GroupStream<'_, '_>,
    state: &TypedState,
    id: RecordId,
    meter: &mut Meter<'_>,
) -> Result<(), Fault> {
    let Some(replan) = group.replan.as_mut() else {
        return Ok(());
    };
    replan.misses += 1;
    if replan.misses < replan_misses() {
        return Ok(());
    }
    let Some(Replan {
        group: literals,
        loaders,
        ..
    }) = group.replan.take()
    else {
        return Ok(());
    };
    if meter.long_run_terms() <= walk_cap() {
        return Ok(());
    }
    group.note_physical(meter);
    group.source = Source::Empty;
    group.followers.clear();
    let Some(from) = id.ordinal().checked_add(1).and_then(RecordId::from_ordinal) else {
        return Ok(());
    };
    let plan = plan(state, loaders, literals, Purpose::Page, from, true, meter)?;
    let fresh = stream(state, loaders, plan, from, meter)?;
    group.source = fresh.source;
    group.followers = fresh.followers;
    group.absent = fresh.absent;
    group.probes = fresh.probes;
    Ok(())
}

/// Counts every match of `query` by planned evaluation (see the module
/// docs): pairwise disjoint groups are summed, each from its sizes when its
/// plan decides them and by enumeration otherwise; overlapping groups are
/// merged and deduplicated.
pub(crate) fn count<'a>(
    state: &TypedState,
    loaders: &'a NamespaceLoaders<'a>,
    query: &Query,
    meter: &mut Meter<'_>,
) -> Result<u64, Fault> {
    // A count never re-plans its groups.
    meter.spend_long_run_terms(u64::MAX);
    if !pairwise_disjoint(&query.groups) {
        return enumerate(state, loaders, query, Evaluation::Planned, meter);
    }
    let mut total = 0u64;
    for group in &query.groups {
        total = total
            .checked_add(count_group(state, loaders, group, meter)?)
            .expect("disjoint groups count at most the live records");
    }
    Ok(total)
}

/// Counts one group's matches: from sizes when its plan decides them, by
/// chunk-wise set operations when its postings do
/// ([`decided_by_postings`]), otherwise by enumerating its stream from the
/// first id.
fn count_group<'a>(
    state: &TypedState,
    loaders: &'a NamespaceLoaders<'a>,
    group: &[Literal],
    meter: &mut Meter<'_>,
) -> Result<u64, Fault> {
    meter.charge(OperationClass::QueryGroup, 1)?;
    let first = RecordId::from_ordinal(1).expect("ordinals start at 1");
    let plan = plan(state, loaders, group, Purpose::Count, first, false, meter)?;
    if let Some(count) = closed_count(&plan, state.rows.len()) {
        return Ok(count);
    }
    if decided_by_postings(&plan) {
        let mut sets = into_sets(plan, loaders, first);
        let outcome = sets.count(meter);
        sets.note_physical(meter);
        return outcome;
    }
    let mut stream = stream(state, loaders, plan, first, meter)?;
    let mut walk = || {
        let mut total = 0u64;
        stream.pull(state, loaders, meter)?;
        while stream.head.is_some() {
            total += 1;
            stream.pull(state, loaders, meter)?;
        }
        Ok(total)
    };
    let outcome = walk();
    stream.note_physical(meter);
    outcome
}

#[cfg(test)]
mod tests {
    //! Posting cursors against a `BTreeSet` model, in memory and through a
    //! store: seeks across chunk boundaries, into lists and into bitmaps.

    use std::{collections::BTreeSet, sync::Arc};

    use arkiv_db_memory::MemoryVersionedStore;
    use arkiv_db_storage::versioned::{CommitOutcome, SpaceId, VersionedStore};
    use arkiv_db_trie::{Staged, TrieValue};

    use super::*;
    use crate::{
        Budget, NamespaceId, POSTING_CHUNK_BITS, PriceSchedule, nodes::Nodes, posting::Container,
    };

    thread_local! {
        /// [`RUN_WALK_CAP`] as the planner sees it on this thread.
        pub(super) static WALK_CAP: std::cell::Cell<u64> =
            const { std::cell::Cell::new(RUN_WALK_CAP) };
        /// [`REPLAN_MISSES`] as the planner sees it on this thread.
        pub(super) static REPLAN_MISSES: std::cell::Cell<u64> =
            const { std::cell::Cell::new(super::REPLAN_MISSES) };
        /// Whether the planner uses chunk-wise set operations on this
        /// thread ([`super::sets_enabled`]).
        pub(super) static SETS: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
    }

    fn at(chunk: u64, low: u64) -> RecordId {
        RecordId::from_ordinal(chunk << POSTING_CHUNK_BITS | low).unwrap()
    }

    /// Ids in a list chunk, a bitmap chunk, sparse distant chunks and at the
    /// top of the id space.
    fn model() -> BTreeSet<RecordId> {
        let mut ids = BTreeSet::new();
        ids.extend((1..600).map(|k| at(0, 7 * k)));
        ids.extend((0..2_000).map(|k| at(1, 8 * k + k % 3)));
        ids.extend([at(2, 0), at(2, 16_383), at(5, 1), at(40, 9_000)]);
        ids.extend((0..50).map(|k| at(1_000 + 3 * k, k)));
        ids.extend([
            RecordId::from_ordinal(u64::MAX - 1).unwrap(),
            RecordId::from_ordinal(u64::MAX).unwrap(),
        ]);
        ids
    }

    struct Rng(u64);
    impl Rng {
        fn below(&mut self, bound: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % bound
        }
    }

    /// The next seek target: a small step, a step inside a chunk or a jump
    /// over chunks.
    fn advance(target: RecordId, rng: &mut Rng) -> Option<RecordId> {
        let step = match rng.below(4) {
            0 => rng.below(3),
            1 => rng.below(200),
            2 => rng.below(1 << POSTING_CHUNK_BITS),
            _ => rng.below(8) << POSTING_CHUNK_BITS,
        };
        target
            .ordinal()
            .checked_add(step)
            .and_then(RecordId::from_ordinal)
    }

    fn check(posting: &Posting, loader: &Loader<'_>, model: &BTreeSet<RecordId>) {
        let schedule = PriceSchedule::FIXTURE;
        let mut meter = Meter::new(&schedule, Budget::unlimited(), None);
        let mut starts: Vec<RecordId> = model.iter().step_by(97).copied().collect();
        starts.extend([RecordId::MIN, at(1, 0), at(1, 16_383), at(2, 1), at(999, 0)]);
        // A driver steps through everything from its start.
        for from in starts {
            let mut cursor = PostingCursor::driving(posting.clone(), loader, from);
            let mut got = Vec::new();
            while let Some(id) = cursor.step(&mut meter).unwrap() {
                got.push(id);
            }
            let expected: Vec<RecordId> = model.range(from..).copied().collect();
            assert_eq!(got, expected, "driving from {from}");
            assert_eq!(cursor.step(&mut meter).unwrap(), None);
        }
        // Followers answer nondecreasing seeks with the first id at or
        // after the target, with and without a gallop step.
        for (gallop, seed) in [(0, 1), (1, 2), (0, 3), (1, 4)] {
            let mut rng = Rng(0x5eed_0000 + seed);
            let mut cursor = PostingCursor::following(posting.clone(), loader, gallop);
            let mut target = RecordId::MIN;
            loop {
                let found = cursor.seek(target, &mut meter).unwrap();
                assert_eq!(
                    found,
                    model.range(target..).next().copied(),
                    "gallop {gallop}, target {target}"
                );
                let Some(found) = found else { break };
                // Now and then onto (or just past) the id found, so that
                // the far ids at the top of the id space are reached.
                let next = if rng.below(4) == 0 {
                    found
                        .ordinal()
                        .checked_add(rng.below(2))
                        .and_then(RecordId::from_ordinal)
                } else {
                    advance(target, &mut rng)
                };
                match next {
                    Some(next) => target = next,
                    None => break,
                }
            }
        }
        // A driver that a follower moved: seeks past its head.
        let mut rng = Rng(0x5eed_0010);
        let mut cursor = PostingCursor::driving(posting.clone(), loader, RecordId::MIN);
        let mut head = cursor.step(&mut meter).unwrap();
        while let Some(current) = head {
            let Some(target) = advance(current, &mut rng)
                .and_then(|next| RecordId::from_ordinal(next.ordinal().max(current.ordinal() + 1)))
            else {
                break;
            };
            head = cursor.seek(target, &mut meter).unwrap();
            assert_eq!(head, model.range(target..).next().copied());
        }
    }

    #[test]
    fn cursors_follow_the_model_in_memory_and_through_a_store() {
        let model = model();
        let ids: Vec<RecordId> = model.iter().copied().collect();
        let posting = Posting::from_sorted(&ids).unwrap();
        let directory = posting.directory().unwrap();
        // The bitmap chunk and a list chunk are both held.
        let mut probe = Probe::new();
        assert!(
            directory
                .get(&1, &arkiv_db_trie::MemoryOnly, &mut probe)
                .unwrap()
                .is_some_and(|container: Container| container.is_bitmap())
        );
        let memory = Nodes::memory();
        let loaders = memory.namespace(NamespaceId::from_ordinal(1).unwrap());
        check(&posting, &loaders.postings, &model);

        let store = MemoryVersionedStore::new();
        let mut staged = Staged::new();
        let root = directory.stage(&mut staged).unwrap();
        let objects: Vec<_> = staged
            .into_objects()
            .into_iter()
            .map(|object| (SpaceId::Namespace(1), object.locator, object.stored))
            .collect();
        assert_eq!(store.stage_objects(1, &objects), CommitOutcome::Committed);
        let stored = Nodes::stored(Arc::new(store));
        let loaders = stored.namespace(NamespaceId::from_ordinal(1).unwrap());
        let mut decoded = Posting::decode(&posting.encode()).unwrap();
        decoded.locate(&[root]).unwrap();
        check(&decoded, &loaders.postings, &model);
        // And a direct posting.
        let direct = Posting::from_sorted(&ids[..7]).unwrap();
        check(
            &direct,
            &loaders.postings,
            &ids[..7].iter().copied().collect(),
        );
    }

    mod set_counts {
        //! Counts by chunk-wise set operations against counts by the stream
        //! (the same planner with set operations switched off) and the
        //! written evaluation: random conjunctions and unions over postings
        //! of every form, groups that stay on the stream, an older height
        //! after patches and deletes, and small budgets.

        use std::ops::Bound;

        use super::SETS;
        use crate::{
            Branch, Budget, Cell, CellName, Engine, Literal, NamespaceId, NamespaceName, OwnerId,
            PriceSchedule, Projection, Query, RecordKey, Rejection, Snapshot, SortKey, Term,
            TypeTag, Value, WriteOp,
        };

        fn ns() -> NamespaceId {
            NamespaceId::from_ordinal(1).unwrap()
        }

        fn name(text: &str) -> CellName {
            CellName::new(text).unwrap()
        }

        fn mix(n: u64) -> u64 {
            let mut h = n.wrapping_mul(0x9e37_79b9_7f4a_7c15);
            h ^= h >> 29;
            h.wrapping_mul(0xbf58_476d_1ce4_e5b9) >> 7
        }

        /// Cells of record `n`: `a` on every record (three values, bitmap
        /// chunks), `b` (four large values, forty of list size, many of a
        /// few ids), `c` on four in five, `rare` on about one in 1,500,
        /// `r` for ranges.
        fn cells(n: u64, salt: u64) -> Vec<(CellName, Cell)> {
            let h = mix(n ^ salt);
            let b = match h % 10 {
                0..6 => format!("s{}", h % 4),
                6..9 => format!("m{}", (h >> 8) % 40),
                _ => format!("x{}", (h >> 8) % 3_000),
            };
            let mut cells = vec![
                (name("a"), Cell::attribute(Value::U64((h >> 20) % 3))),
                (name("b"), Cell::attribute(Value::str(&b))),
                (name("r"), Cell::attribute(Value::U64((h >> 30) % 1_000))),
            ];
            if !h.is_multiple_of(5) {
                cells.push((
                    name("c"),
                    Cell::attribute(Value::Bool((h >> 12).is_multiple_of(2))),
                ));
            }
            if (h >> 40).is_multiple_of(1_500) {
                cells.push((name("rare"), Cell::attribute(Value::U64((h >> 4) % 4))));
            }
            // A sort cell: an attribute on most records, a field of its
            // type on some, of another type on a few, missing on the rest.
            let f = (h >> 44) % 500;
            match (h >> 50) % 9 {
                0 => cells.push((name("f"), Cell::field(Value::U64(f)))),
                1 => cells.push((name("f"), Cell::attribute(Value::I32(1)))),
                2 => {}
                _ => cells.push((name("f"), Cell::attribute(Value::U64(f)))),
            }
            cells.sort_by(|x, y| x.0.cmp(&y.0));
            cells
        }

        fn key(n: u64) -> RecordKey {
            RecordKey::new(&n.to_be_bytes()).unwrap()
        }

        fn create(branch: &mut Branch, n: u64) {
            let op = WriteOp::CreateRecord {
                namespace: ns(),
                key: key(n),
                cells: cells(n, 0),
            };
            branch
                .execute(OwnerId::new([1; 20]), op, Budget::unlimited())
                .unwrap();
        }

        /// The state after creating 36,000 records (three chunks of ids),
        /// and after patching every eleventh, deleting every thirteenth
        /// and creating 600 more; built once for the tests of this module.
        fn snapshots() -> &'static [Snapshot; 2] {
            static BUILT: std::sync::LazyLock<[Snapshot; 2]> = std::sync::LazyLock::new(build);
            &BUILT
        }

        fn build() -> [Snapshot; 2] {
            let owner = OwnerId::new([1; 20]);
            let mut engine = Engine::new(PriceSchedule::FIXTURE);
            let mut branch = engine.begin(engine.head(), None).unwrap();
            let namespace = WriteOp::CreateNamespace {
                name: NamespaceName::new("sets").unwrap(),
            };
            branch
                .execute(owner, namespace, Budget::unlimited())
                .unwrap();
            for n in 0..36_000 {
                create(&mut branch, n);
            }
            engine.publish(&branch.seal()).unwrap();
            let older = engine.head_snapshot();
            let mut branch = engine.begin(engine.head(), None).unwrap();
            for n in (0..36_000u64).filter(|n| n % 11 == 3) {
                let remove = if n.is_multiple_of(2) {
                    vec![name("c")]
                } else {
                    Vec::new()
                };
                let mut set = cells(n, 1);
                set.retain(|(cell, _)| !remove.contains(cell));
                let op = WriteOp::PatchRecord {
                    namespace: ns(),
                    key: key(n),
                    set,
                    remove,
                };
                branch.execute(owner, op, Budget::unlimited()).unwrap();
            }
            for n in (0..36_000u64).filter(|n| n % 13 == 5) {
                let op = WriteOp::DeleteRecord {
                    namespace: ns(),
                    key: key(n),
                };
                branch.execute(owner, op, Budget::unlimited()).unwrap();
            }
            for n in 36_000..36_600 {
                create(&mut branch, n);
            }
            engine.publish(&branch.seal()).unwrap();
            [older, engine.head_snapshot()]
        }

        struct Rng(u64);
        impl Rng {
            fn below(&mut self, bound: u64) -> u64 {
                self.0 ^= self.0 << 13;
                self.0 ^= self.0 >> 7;
                self.0 ^= self.0 << 17;
                self.0 % bound
            }
        }

        fn literal(rng: &mut Rng) -> Literal {
            let u64 = |value| Value::U64(value);
            let b = |rng: &mut Rng| match rng.below(3) {
                0 => Value::str(&format!("s{}", rng.below(4))),
                1 => Value::str(&format!("m{}", rng.below(40))),
                _ => Value::str(&format!("x{}", rng.below(3_000))),
            };
            let term = match rng.below(13) {
                0 | 1 => Term::eq(name("a"), u64(rng.below(3))),
                2 | 3 => Term::eq(name("b"), b(rng)),
                4 => Term::exists(name("c"), TypeTag::Bool),
                5 => Term::eq(name("c"), Value::Bool(rng.below(2) == 0)),
                6 => Term::not_eq(name("b"), b(rng)),
                7 => Term::not_eq(name("a"), u64(rng.below(3))),
                8 => Term::eq(name("rare"), u64(rng.below(4))),
                9 => Term::exists(name("rare"), TypeTag::U64),
                10 => Term::eq(name("missing"), u64(1)),
                // Left to row probes: the group stays on the stream.
                11 => Term::range(
                    name("r"),
                    Bound::Included(u64(rng.below(500))),
                    Bound::Excluded(u64(500 + rng.below(500))),
                ),
                _ => Term::starts_with(name("b"), "m1"),
            };
            if rng.below(3) == 0 {
                Literal::not(term)
            } else {
                Literal::of(term)
            }
        }

        fn queries(rng: &mut Rng, count: usize) -> Vec<Query> {
            let mut queries = Vec::with_capacity(count);
            for _ in 0..count {
                let groups = (0..1 + rng.below(3))
                    .map(|_| (0..1 + rng.below(4)).map(|_| literal(rng)).collect())
                    .collect();
                queries.push(Query { groups });
            }
            // Fixed shapes: two and three large postings, large and small,
            // a negation, a union of disjoint groups.
            let lit = |field: &str, value: Value| Literal::of(Term::eq(name(field), value));
            queries.extend([
                Query::all(vec![lit("a", Value::U64(1)), lit("b", Value::str("s2"))]),
                Query::all(vec![
                    lit("a", Value::U64(1)),
                    lit("b", Value::str("s2")),
                    lit("c", Value::Bool(true)),
                ]),
                Query::all(vec![lit("a", Value::U64(2)), lit("b", Value::str("m7"))]),
                Query::all(vec![
                    lit("a", Value::U64(0)),
                    Literal::not(Term::eq(name("b"), Value::str("s1"))),
                ]),
                Query::all(vec![lit("rare", Value::U64(1)), lit("a", Value::U64(0))]),
                Query {
                    groups: vec![
                        vec![lit("a", Value::U64(0)), lit("b", Value::str("s0"))],
                        vec![lit("a", Value::U64(1)), lit("b", Value::str("s0"))],
                    ],
                },
            ]);
            queries
        }

        fn count(
            snapshot: &Snapshot,
            query: &Query,
            sets: bool,
            budget: Budget,
        ) -> (Result<u64, Rejection>, u64) {
            SETS.set(sets);
            let read = snapshot.try_count(ns(), query, budget).unwrap();
            SETS.set(true);
            match read {
                Ok(read) => (Ok(read.value), read.receipt.spent.units()),
                Err(rejected) => (Err(rejected.reason), rejected.receipt.spent.units()),
            }
        }

        /// Sorted pages whose matches outside the index come from set
        /// operations are the pages the stream gives, in both directions:
        /// by an attribute some records hold as a field or of another type
        /// or not at all (`f`), on a fifth of the records (`c`), on a few
        /// (`rare`), and on every record (`a`, decided from sizes).
        #[test]
        fn sorted_pages_by_set_operations_equal_the_stream_pages() {
            let snapshots = snapshots();
            let mut rng = Rng(0x5e75_5047);
            let planned = Budget::unlimited().planned();
            let sorts = [
                ("f", TypeTag::U64),
                ("c", TypeTag::Bool),
                ("rare", TypeTag::U64),
                ("a", TypeTag::U64),
            ];
            let (mut cheaper, mut dearer) = (0, 0);
            for query in queries(&mut rng, 12) {
                for snapshot in snapshots {
                    for (sort, tag) in sorts {
                        for descending in [false, true] {
                            let sort = SortKey {
                                name: name(sort),
                                tag,
                                descending,
                            };
                            for (offset, limit) in [(0, 10), (37, 5)] {
                                let page = |sets: bool| {
                                    SETS.set(sets);
                                    let read = snapshot.sorted(
                                        ns(),
                                        &query,
                                        &sort,
                                        &Projection::ALL,
                                        offset,
                                        limit,
                                        planned,
                                    );
                                    SETS.set(true);
                                    let read = read.unwrap();
                                    (read.value, read.receipt.spent.units())
                                };
                                let (stream, stream_spent) = page(false);
                                let (sets, spent) = page(true);
                                assert_eq!(sets, stream, "{query:?} {sort:?} {offset}");
                                cheaper += u64::from(spent < stream_spent);
                                dearer += u64::from(spent > stream_spent);
                            }
                        }
                    }
                }
            }
            assert!(
                cheaper > 25 && dearer == 0,
                "{cheaper} cheaper, {dearer} dearer"
            );
        }

        #[test]
        fn set_counts_equal_stream_counts_and_written_counts() {
            let snapshots = snapshots();
            let mut rng = Rng(0x5e75_c0de);
            let planned = Budget::unlimited().planned();
            let (mut cheaper, mut dearer) = (0, 0);
            for query in queries(&mut rng, 80) {
                for snapshot in snapshots {
                    let written = snapshot
                        .count(ns(), &query, Budget::unlimited())
                        .unwrap()
                        .value;
                    let (stream, stream_spent) = count(snapshot, &query, false, planned);
                    let (sets, spent) = count(snapshot, &query, true, planned);
                    assert_eq!(stream, Ok(written), "{query:?}");
                    assert_eq!(sets, Ok(written), "{query:?}");
                    cheaper += u64::from(spent < stream_spent);
                    dearer += u64::from(spent > stream_spent);
                    // A smaller budget answers exactly or refuses.
                    for limit in [spent / 9, spent / 2, spent.saturating_sub(1)] {
                        let (answer, used) =
                            count(snapshot, &query, true, Budget::limit(limit).planned());
                        assert!(used <= limit, "{query:?}");
                        match answer {
                            Ok(value) => {
                                assert_eq!(value, written, "{query:?}");
                                assert_eq!(used, spent);
                            }
                            Err(reason) => {
                                assert_eq!(reason, Rejection::OutOfBudget);
                                assert!(limit < spent);
                            }
                        }
                    }
                }
            }
            assert!(
                cheaper > 25 && dearer == 0,
                "{cheaper} cheaper, {dearer} dearer"
            );
        }
    }

    mod long_runs {
        //! A planned page group whose first plan stopped a run at its cap
        //! re-plans once, after enough probe misses, with the read's
        //! allowance of terms (`Budget::walk_long_runs`): page for page the
        //! same rows, cursors and counts, whenever it re-plans, if at all.

        use std::ops::Bound;

        use super::{REPLAN_MISSES, WALK_CAP};
        use crate::{
            Branch, Budget, Cell, CellName, Cursor, Engine, LONG_RUN_TERMS, Literal, NamespaceId,
            NamespaceName, OperationClass, OwnerId, PriceSchedule, Projection, Query, RecordKey,
            Row, Snapshot, Term, Value, WriteOp,
        };

        fn ns() -> NamespaceId {
            NamespaceId::from_ordinal(1).unwrap()
        }

        fn name(text: &str) -> CellName {
            CellName::new(text).unwrap()
        }

        fn create(branch: &mut Branch, n: u64) {
            let owner = OwnerId::new([1; 20]);
            let mut cells = vec![(name("odd"), Cell::attribute(Value::Bool(n % 2 == 1)))];
            // One value per record: direct postings of one id.
            if n % 11 != 4 {
                cells.push((name("at"), Cell::attribute(Value::U64(n * 3))));
            }
            // Forty values of about ten records each: chunked postings.
            if n < 400 {
                cells.push((name("grp"), Cell::attribute(Value::U64(n % 40))));
            }
            cells.push((
                name("label"),
                Cell::attribute(Value::str(&format!("s{}", n % 60))),
            ));
            let op = WriteOp::CreateRecord {
                namespace: ns(),
                key: RecordKey::new(&n.to_be_bytes()).unwrap(),
                cells,
            };
            branch.execute(owner, op, Budget::unlimited()).unwrap();
        }

        /// 652 live records: 700 created, every thirteenth deleted, six of
        /// those created again under fresh ids at the end, so ids have gaps
        /// and run values are not in id order.
        fn snapshot() -> Snapshot {
            let owner = OwnerId::new([1; 20]);
            let mut engine = Engine::new(PriceSchedule::FIXTURE);
            let mut branch = engine.begin(engine.head(), None).unwrap();
            let namespace = WriteOp::CreateNamespace {
                name: NamespaceName::new("long").unwrap(),
            };
            branch
                .execute(owner, namespace, Budget::unlimited())
                .unwrap();
            for n in 0..700 {
                create(&mut branch, n);
            }
            for n in (0..700u64).filter(|n| n % 13 == 6) {
                let op = WriteOp::DeleteRecord {
                    namespace: ns(),
                    key: RecordKey::new(&n.to_be_bytes()).unwrap(),
                };
                branch.execute(owner, op, Budget::unlimited()).unwrap();
            }
            for n in (0..700).filter(|n| n % 130 == 6) {
                create(&mut branch, n);
            }
            engine.publish(&branch.seal()).unwrap();
            engine.head_snapshot()
        }

        fn range(field: &str, lower: Bound<u64>, upper: Bound<u64>) -> Literal {
            Literal::of(Term::range(
                name(field),
                lower.map(Value::U64),
                upper.map(Value::U64),
            ))
        }

        /// `field` in `[low, high)`.
        fn within(field: &str, low: u64, high: u64) -> Literal {
            range(field, Bound::Included(low), Bound::Excluded(high))
        }

        fn eq(field: &str, value: Value) -> Literal {
            Literal::of(Term::eq(name(field), value))
        }

        fn queries() -> Vec<Query> {
            use Bound::{Excluded, Included, Unbounded};
            vec![
                Query::all(vec![within("at", 300, 900)]),
                Query::all(vec![range("at", Excluded(1_500), Unbounded)]),
                Query::all(vec![range("at", Unbounded, Included(450))]),
                Query::all(vec![within("at", 0, 3)]),
                Query::all(vec![within("at", 5_000, 6_000)]),
                // Two literals of one name are one run.
                Query::all(vec![
                    range("at", Included(150), Unbounded),
                    range("at", Unbounded, Excluded(1_200)),
                ]),
                Query::all(vec![within("grp", 5, 30)]),
                Query::all(vec![Literal::of(Term::starts_with(name("label"), "s1"))]),
                // An absent posting, a row probe, a second run.
                Query::all(vec![
                    within("at", 300, 1_500),
                    Literal::not(Term::eq(name("odd"), Value::Bool(true))),
                ]),
                Query::all(vec![
                    within("at", 300, 1_500),
                    Literal::not(Term::range(
                        name("grp"),
                        Unbounded,
                        Excluded(Value::U64(10)),
                    )),
                ]),
                Query::all(vec![within("at", 300, 1_500), within("grp", 0, 20)]),
                // Two groups.
                Query {
                    groups: vec![vec![within("at", 0, 300)], vec![within("grp", 35, 40)]],
                },
                // Beside a `NotEq` domain, an `Eq` posting.
                Query::all(vec![
                    within("at", 300, 1_500),
                    Literal::of(Term::not_eq(name("label"), Value::str("s3"))),
                ]),
                Query::all(vec![within("at", 300, 1_500), eq("odd", Value::Bool(true))]),
                // A run of nearly every record: the rows drive it anyway.
                Query::all(vec![range("at", Included(0), Unbounded)]),
                // A posting that drives a run's probe, as `chainid = N AND
                // blocknumber in [..]`; matches early in id order, the
                // matches it holds then end; one group of two re-plans.
                Query::all(vec![eq("odd", Value::Bool(true)), within("at", 0, 450)]),
                Query::all(vec![within("at", 21, 360)]),
                Query {
                    groups: vec![vec![within("at", 300, 900)], vec![eq("grp", Value::U64(5))]],
                },
                Query::all(vec![within("grp", 10, 40)]),
            ]
        }

        /// Every page of `query` with `limit`, following cursors: its rows
        /// and the id its `next` continues after.
        fn pages(
            snapshot: &Snapshot,
            query: &Query,
            limit: usize,
            budget: Budget,
        ) -> Vec<(Vec<Row>, Option<u64>)> {
            let mut pages = Vec::new();
            let mut cursor: Option<Cursor> = None;
            loop {
                let page = snapshot
                    .query(
                        ns(),
                        query,
                        &Projection::ALL,
                        limit,
                        cursor.as_ref(),
                        budget,
                    )
                    .unwrap_or_else(|rejected| panic!("{query:?}: {rejected}"))
                    .value;
                pages.push((
                    page.rows,
                    page.next.as_ref().map(|next| next.after().ordinal()),
                ));
                match page.next {
                    Some(next) => cursor = Some(next),
                    None => return pages,
                }
            }
        }

        /// The charged count of `class` of the first page of `query` with
        /// `limit`.
        fn charged(
            snapshot: &Snapshot,
            query: &Query,
            limit: usize,
            budget: Budget,
            class: OperationClass,
        ) -> u64 {
            let read = snapshot
                .query(ns(), query, &Projection::ALL, limit, None, budget.traced())
                .unwrap();
            let ledger = read.receipt.ledger.unwrap();
            ledger
                .entries
                .iter()
                .find(|entry| entry.class == class)
                .map_or(0, |entry| entry.count)
        }

        const PLANNED: Budget = Budget::unlimited().planned();
        const LONG: Budget = Budget::unlimited().planned().walk_long_runs(LONG_RUN_TERMS);

        /// The caps, misses and budgets a page is compared under:
        /// `(RUN_WALK_CAP, REPLAN_MISSES, budget)`.
        const SETTINGS: [(u64, u64, Budget); 8] = [
            // Never re-planned: no allowance.
            (16, 1, PLANNED),
            // Re-planned at the first miss, a few misses in (mid-page for
            // some), late (after the last match for some), or at the
            // default, which this small namespace never reaches.
            (16, 1, LONG),
            (16, 5, LONG),
            (16, 20, LONG),
            (16, super::super::REPLAN_MISSES, LONG),
            // Re-planned with too small an allowance: capped again.
            (16, 1, PLANNED.walk_long_runs(40)),
            // Every run capped at once, then re-planned.
            (0, 1, LONG),
            // Every run walked to its end at once.
            (u64::MAX, 1, PLANNED),
        ];

        fn set(cap: u64, misses: u64) {
            WALK_CAP.set(cap);
            REPLAN_MISSES.set(misses);
        }

        #[test]
        fn re_plans_drive_the_same_pages_cursors_and_counts() {
            let snapshot = snapshot();
            for query in queries() {
                for limit in [1, 7, 64] {
                    let written = pages(&snapshot, &query, limit, Budget::unlimited());
                    for (cap, misses, budget) in SETTINGS {
                        set(cap, misses);
                        let planned = pages(&snapshot, &query, limit, budget);
                        assert_eq!(
                            planned, written,
                            "{cap}, {misses}, {budget:?}, {query:?}, {limit}"
                        );
                    }
                }
                let total = pages(&snapshot, &query, 200, Budget::unlimited())
                    .iter()
                    .map(|(rows, _)| rows.len() as u64)
                    .sum::<u64>();
                for (cap, misses, budget) in SETTINGS {
                    set(cap, misses);
                    assert_eq!(snapshot.count(ns(), &query, budget).unwrap().value, total);
                }
            }
            set(super::RUN_WALK_CAP, super::super::REPLAN_MISSES);
        }

        #[test]
        fn a_group_re_plans_once_after_its_probe_misses() {
            let snapshot = snapshot();
            let queries = queries();
            // The term seeks, term visits and row visits of a first page.
            let charges = |query: &Query, limit, (cap, misses, budget): (u64, u64, Budget)| {
                set(cap, misses);
                let count = |class| charged(&snapshot, query, limit, budget, class);
                (
                    count(OperationClass::TermSeek),
                    count(OperationClass::TermVisit),
                    count(OperationClass::RowVisit),
                )
            };
            // `at` in [300, 900): its rows start at the 101st record.
            let window = &queries[0];
            let terms = snapshot
                .count(ns(), window, Budget::unlimited())
                .unwrap()
                .value;
            assert!(terms > 16, "{terms}");
            // Never: the first plan's seek, its 16 terms, the rows.
            let (seeks, visits, rows) = charges(window, 7, (16, 1, PLANNED));
            assert_eq!((seeks, visits), (1, 16));
            assert!(rows > 100, "{rows}");
            // The default is never reached here: as before.
            assert_eq!(
                charges(window, 7, (16, super::super::REPLAN_MISSES, LONG)),
                (seeks, visits, rows)
            );
            // At the first miss: one row, then the whole run drives.
            assert_eq!(charges(window, 7, (16, 1, LONG)), (2, 16 + terms, 1));
            // With 40 terms allowed the re-plan is capped again: the rows
            // drive on.
            let (seeks, visits, rows) = charges(window, 7, (16, 1, PLANNED.walk_long_runs(40)));
            assert_eq!((seeks, visits), (2, 16 + 40));
            assert!(rows > 100, "{rows}");
            // Mid-page: a posting drives, the run is probed; the fifth
            // miss falls inside a page of 64 but after a page of 7.
            let posting = &queries[15];
            assert_eq!(charges(posting, 7, (16, 5, LONG)).0, 2);
            assert_eq!(charges(posting, 64, (16, 5, LONG)).0, 4);
            assert_eq!(charges(posting, 64, (16, 5, PLANNED)).0, 2);
            // Late: re-planned after the last match, from where the run
            // holds nothing more, so the scan stops there.
            let early = &queries[16];
            let (seeks, _, rows) = charges(early, 200, (16, 20, LONG));
            assert_eq!(seeks, 2);
            assert!(rows < 200, "{rows}");
            let (seeks, _, rows) = charges(early, 200, (16, 20, PLANNED));
            assert_eq!(seeks, 1);
            assert!(rows > 600, "{rows}");
            // Two groups: the run's re-plans, the posting's does not.
            let union = &queries[17];
            assert_eq!(charges(union, 7, (16, 1, PLANNED)).0, 2);
            assert_eq!(charges(union, 7, (16, 1, LONG)).0, 3);
            // Chunked postings stay within the cap in a re-plan too.
            let groups = &queries[18];
            let (seeks, visits, rows) = charges(groups, 7, (16, 1, LONG));
            assert_eq!((seeks, visits), (2, 32));
            assert!(rows > 0);
            assert_eq!(charges(groups, 7, (64, 1, LONG)), (1, 30, 0));
            // A count never re-plans.
            set(16, 1);
            let count = snapshot.count(ns(), window, LONG.traced()).unwrap();
            let seeks = count
                .receipt
                .ledger
                .unwrap()
                .entries
                .iter()
                .find(|entry| entry.class == OperationClass::TermSeek)
                .map_or(0, |entry| entry.count);
            assert_eq!(seeks, 1);
            set(super::RUN_WALK_CAP, super::super::REPLAN_MISSES);
        }
    }
}
