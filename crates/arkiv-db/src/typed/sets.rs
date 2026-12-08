//! Set operations over postings chunk by chunk: the ids of one posting (the
//! *driver*) that some postings hold (*kept*) and others do not
//! (*removed*), computed one container at a time instead of one id at a
//! time.
//!
//! The driver's directory is walked in chunk order. For each of its chunks
//! the running result starts as the driver's container, and each other
//! posting in turn (the kept ones smallest first, then the removed ones, as
//! the planner orders its followers and absent postings) contributes its
//! container of the same chunk: a chunked posting's by a directory lookup,
//! a direct posting's (at most seven ids, possibly over several chunks) as
//! the list of its ids in that chunk. A kept chunked posting is sought
//! instead: its first chunk at or after the driver's. None ends the
//! operation; one further on empties the chunk and, when it lies more than
//! one chunk ahead, the driver repositions there (a leapfrog by chunks, as
//! a follower moves a driving posting). A removed posting without the
//! chunk changes nothing; a chunk whose result empties skips its remaining
//! postings. Two containers combine as
//! [`Lows::combine`] does: two bitmaps word by word, a list against a
//! bitmap by testing each list entry, two lists by searching the shorter's
//! entries in the longer.
//!
//! Charges, each before the work it covers, so a budget or an interrupt
//! stops the operation at its next chunk or posting:
//!
//! - `PostingEntry` 1 per chunk of the driver, after the directory step
//!   that reveals it (as a posting walk charges each entry);
//! - `RecordProbe` 1 per directory lookup or seek of another chunked
//!   posting's chunk (as a membership lookup or a repositioning), and 1 per
//!   repositioning of the driver;
//! - `PostingEntry` 1 per list entry or bitmap word a combination examines
//!   ([`Lows::examined`]: 256 for two bitmaps, else the entries of the list,
//!   or of the shorter list), less one when the container came from a
//!   lookup, whose `RecordProbe` covers its first.
//!
//! A chunk of the driver holding one id therefore costs what the stream
//! charges for that id (its posting entry, then one lookup per other
//! chunked posting), and a pair of full chunks costs 257 entries for up to
//! 16,384 ids.

use arkiv_db_trie::{Probe, Range};

use crate::{
    layout::Posting,
    meter::{Meter, OperationClass},
    nodes::{Fault, Loader, corrupt},
    posting::{Container, Directory, Lows, chunk_of, id_at, low_of},
    record::RecordId,
};

/// The chunk-wise set operation of one planned group: the ids at or after
/// `from` of the driver that every kept posting holds and no removed
/// posting holds, chunk by chunk.
pub(crate) struct Sets<'a> {
    loader: &'a Loader<'a>,
    directory: Directory,
    driver: Range<'a, u64, Container, Loader<'a>>,
    /// The other postings in the order they are applied, each with whether
    /// it is kept (`true`) or removed.
    others: Vec<(Posting, bool)>,
    from: RecordId,
    /// The first chunk a kept posting holds beyond the last one looked up,
    /// when it is beyond the driver's next chunk: the driver repositions
    /// there.
    floor: Option<u64>,
    /// A kept posting holds no chunk beyond the last one looked up.
    done: bool,
    /// Node visits of the lookups and of replaced driver ranges so far.
    nodes: u64,
}

impl<'a> Sets<'a> {
    /// The operation over the driver's `directory` and `others`, from
    /// `from`.
    pub(crate) fn new(
        directory: &Directory,
        others: Vec<(Posting, bool)>,
        loader: &'a Loader<'a>,
        from: RecordId,
    ) -> Self {
        Self {
            loader,
            directory: directory.clone(),
            driver: directory.range_from(&chunk_of(from), loader),
            others,
            from,
            floor: None,
            done: false,
            nodes: 0,
        }
    }

    /// The next chunk of the driver with a nonempty result, and the result.
    pub(crate) fn next_chunk(
        &mut self,
        meter: &mut Meter<'_>,
    ) -> Result<Option<(u64, Lows)>, Fault> {
        loop {
            if self.done {
                return Ok(None);
            }
            if let Some(floor) = self.floor.take() {
                // A kept posting holds nothing before `floor`: the driver
                // repositions there (as a driving posting repositions when
                // a follower moved it).
                meter.charge(OperationClass::RecordProbe, 1)?;
                self.nodes += self.driver.probe().nodes;
                self.driver = self.directory.range_from(&floor, self.loader);
            }
            let Some(entry) = self.driver.next() else {
                self.done = true;
                return Ok(None);
            };
            let (chunk, container) = entry?;
            meter.charge(OperationClass::PostingEntry, 1)?;
            // As a posting walk refuses one, whether or not an id is used.
            if id_at(chunk, container.next_from(0).unwrap_or(0)).is_none() {
                return Err(corrupt("a container names no record id").into());
            }
            let mut lows = container.to_lows();
            if chunk == chunk_of(self.from) {
                lows.drop_below(low_of(self.from));
            }
            if self.combine(chunk, &mut lows, meter)? {
                return Ok(Some((chunk, lows)));
            }
        }
    }

    /// Applies every other posting's container of `chunk` to `lows`;
    /// whether anything is left.
    fn combine(
        &mut self,
        chunk: u64,
        lows: &mut Lows,
        meter: &mut Meter<'_>,
    ) -> Result<bool, Fault> {
        let Self {
            loader,
            others,
            floor,
            done,
            nodes,
            ..
        } = self;
        for (posting, keep) in others.iter() {
            if lows.is_empty() {
                return Ok(false);
            }
            let (container, looked_up) = match (posting, keep) {
                (Posting::Direct(ids), _) => {
                    let held: Vec<u16> = ids
                        .iter()
                        .filter(|id| chunk_of(**id) == chunk)
                        .map(|id| low_of(*id))
                        .collect();
                    (
                        (!held.is_empty()).then(|| Container::from_lows(&held)),
                        false,
                    )
                }
                // A kept posting is sought: its first chunk at or after
                // this one, which also tells where the driver may resume.
                (Posting::Chunked { directory, .. }, true) => {
                    meter.charge(OperationClass::RecordProbe, 1)?;
                    let mut range = directory.range_from(&chunk, *loader);
                    let found = range.next().transpose();
                    *nodes += range.probe().nodes;
                    match found? {
                        None => {
                            *done = true;
                            return Ok(false);
                        }
                        Some((next, _)) if next > chunk => {
                            // The driver's next chunk is above this one.
                            if next > chunk + 1 {
                                *floor = Some(next);
                            }
                            return Ok(false);
                        }
                        Some((_, container)) => (Some(container), true),
                    }
                }
                (Posting::Chunked { directory, .. }, false) => {
                    meter.charge(OperationClass::RecordProbe, 1)?;
                    let mut probe = Probe::new();
                    let found = directory.get(&chunk, *loader, &mut probe);
                    *nodes += probe.nodes;
                    (found?, true)
                }
            };
            match container {
                None if *keep => return Ok(false),
                None => {}
                Some(container) => {
                    let examined = lows
                        .examined(&container)
                        .saturating_sub(u64::from(looked_up));
                    meter.charge(OperationClass::PostingEntry, examined)?;
                    lows.combine(&container, *keep);
                }
            }
        }
        Ok(!lows.is_empty())
    }

    /// The number of ids of every remaining chunk's result.
    pub(crate) fn count(&mut self, meter: &mut Meter<'_>) -> Result<u64, Fault> {
        let mut total = 0u64;
        while let Some((_, lows)) = self.next_chunk(meter)? {
            total += lows.len() as u64;
        }
        Ok(total)
    }

    /// Physical node visits of the operation so far (each once).
    pub(crate) fn note_physical(&self, meter: &mut Meter<'_>) {
        meter.note_index_nodes(self.nodes + self.driver.probe().nodes);
    }
}

/// The ids of a [`Sets`] in ascending order, a planned group's source: each
/// chunk's result is computed (and charged) when the previous one has been
/// yielded; the ids themselves are not charged again.
pub(crate) struct SetIds<'a> {
    sets: Sets<'a>,
    chunk: u64,
    lows: Vec<u16>,
    next: usize,
}

impl<'a> SetIds<'a> {
    pub(crate) const fn new(sets: Sets<'a>) -> Self {
        Self {
            sets,
            chunk: 0,
            lows: Vec::new(),
            next: 0,
        }
    }

    pub(crate) fn next(&mut self, meter: &mut Meter<'_>) -> Result<Option<RecordId>, Fault> {
        loop {
            if let Some(low) = self.lows.get(self.next) {
                self.next += 1;
                let id = id_at(self.chunk, *low)
                    .ok_or_else(|| corrupt("a container names no record id"))?;
                return Ok(Some(id));
            }
            let Some((chunk, lows)) = self.sets.next_chunk(meter)? else {
                return Ok(None);
            };
            self.chunk = chunk;
            self.lows = lows.iter().collect();
            self.next = 0;
        }
    }

    pub(crate) fn note_physical(&self, meter: &mut Meter<'_>) {
        self.sets.note_physical(meter);
    }
}

#[cfg(test)]
mod tests {
    //! Set operations against a `BTreeSet` model: direct, list and bitmap
    //! containers in every combination, ids at chunk edges, empty results,
    //! several postings of either polarity, in memory and from a store.

    use std::{collections::BTreeSet, sync::Arc};

    use arkiv_db_memory::MemoryVersionedStore;
    use arkiv_db_storage::versioned::{CommitOutcome, SpaceId, VersionedStore};
    use arkiv_db_trie::{Staged, TrieValue};

    use super::*;
    use crate::{
        Budget, NamespaceId, POSTING_CHUNK_BITS, PriceSchedule,
        meter::Rejection,
        nodes::{NamespaceLoaders, Nodes},
        posting::{BITMAP_MIN_IDS, CHUNK_IDS},
    };

    fn at(chunk: u64, low: u64) -> Option<RecordId> {
        RecordId::from_ordinal(chunk << POSTING_CHUNK_BITS | low)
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

    /// The ids of one chunk in one of several shapes: none, a few at its
    /// edges, a short or a long list, a sparse or dense bitmap, all of it.
    fn chunk_ids(chunk: u64, rng: &mut Rng, out: &mut BTreeSet<RecordId>) {
        let ids = CHUNK_IDS as u64;
        let mut add = |low: u64| out.extend(at(chunk, low));
        match rng.below(8) {
            0 => {}
            1 => [0, 1, ids - 2, ids - 1].into_iter().for_each(&mut add),
            2 => (0..1 + rng.below(12)).for_each(|_| add(rng.below(ids))),
            3 => (0..BITMAP_MIN_IDS as u64 - 1).for_each(|k| add(k * 16 + k % 16)),
            4 => {
                let (start, len) = (rng.below(ids - 1_100), 300 + rng.below(800));
                (start..start + len).for_each(&mut add);
            }
            5 => (0..ids).filter(|k| k % 2 == 1).for_each(&mut add),
            6 => (0..2_000).for_each(|_| add(rng.below(ids))),
            _ => (0..ids).for_each(&mut add),
        }
    }

    /// A posting's ids: direct (one to seven ids over the chunks), or
    /// chunks of mixed shapes.
    fn posting_ids(chunks: u64, rng: &mut Rng) -> BTreeSet<RecordId> {
        let mut ids = BTreeSet::new();
        if rng.below(4) == 0 {
            let edges = [0, 1, CHUNK_IDS as u64 - 1];
            while (ids.len() as u64) < 1 + rng.below(7) {
                let low = match rng.below(2) {
                    0 => edges[rng.below(3) as usize],
                    _ => rng.below(CHUNK_IDS as u64),
                };
                ids.extend(at(rng.below(chunks), low));
            }
            return ids;
        }
        while ids.len() as u64 <= crate::POSTING_DIRECT_MAX {
            for chunk in 0..chunks {
                chunk_ids(chunk, rng, &mut ids);
            }
        }
        ids
    }

    fn loaders_of(nodes: &Nodes) -> NamespaceLoaders<'_> {
        nodes.namespace(NamespaceId::from_ordinal(1).unwrap())
    }

    /// Runs the operation of `driver` with `others` (a posting and whether
    /// it is kept) through `loaders`: its count and its ids, each under an
    /// unlimited meter, and then under every budget below what the count
    /// spent, which must end it as `OutOfBudget`.
    fn run(
        driver: &Posting,
        others: &[(Posting, bool)],
        loaders: &NamespaceLoaders<'_>,
        from: RecordId,
    ) -> (u64, Vec<RecordId>, u64) {
        let schedule = PriceSchedule::FIXTURE;
        let open = || {
            Sets::new(
                driver.directory().unwrap(),
                others.to_vec(),
                &loaders.postings,
                from,
            )
        };
        let mut meter = Meter::new(&schedule, Budget::unlimited(), None);
        let count = open().count(&mut meter).unwrap();
        let spent = meter.spent().units();
        let mut meter = Meter::new(&schedule, Budget::unlimited(), None);
        let mut ids = SetIds::new(open());
        let mut got = Vec::new();
        while let Some(id) = ids.next(&mut meter).unwrap() {
            got.push(id);
        }
        assert_eq!(meter.spent().units(), spent, "ids and count charge alike");
        for limit in [0, spent / 3, spent.saturating_sub(1)] {
            if limit >= spent {
                continue;
            }
            let mut meter = Meter::new(&schedule, Budget::limit(limit), None);
            assert_eq!(
                open()
                    .count(&mut meter)
                    .map_err(|fault| fault == Rejection::OutOfBudget.into()),
                Err(true)
            );
            assert!(meter.spent().units() <= limit);
        }
        (count, got, spent)
    }

    #[test]
    fn set_operations_follow_the_model_in_memory_and_from_a_store() {
        let memory = Nodes::memory();
        let store = Arc::new(MemoryVersionedStore::new());
        let mut rng = Rng(0x5e75_0001);
        let mut cases = 0;
        for round in 0..40 {
            let chunks = 1 + rng.below(6);
            let sets: Vec<BTreeSet<RecordId>> =
                (0..6).map(|_| posting_ids(chunks, &mut rng)).collect();
            let postings: Vec<Posting> = sets
                .iter()
                .map(|ids| {
                    let ids: Vec<RecordId> = ids.iter().copied().collect();
                    Posting::from_sorted(&ids).unwrap()
                })
                .collect();
            // The same postings decoded from their term values, their
            // directories read from the store.
            let first = store.next_locator().unwrap();
            let mut staged = Staged::starting_at(first);
            let mut roots = Vec::new();
            for posting in &postings {
                let mut locators = Vec::new();
                posting.stage_nested(&mut staged, &mut locators);
                roots.push(locators);
            }
            let objects: Vec<_> = staged
                .into_objects()
                .into_iter()
                .map(|object| (SpaceId::Namespace(1), object.locator, object.stored))
                .collect();
            assert_eq!(
                store.stage_objects(first, &objects),
                CommitOutcome::Committed
            );
            let decoded: Vec<Posting> = postings
                .iter()
                .zip(&roots)
                .map(|(posting, locators)| {
                    let mut decoded = Posting::decode(&posting.encode()).unwrap();
                    decoded.locate(locators).unwrap();
                    decoded
                })
                .collect();
            let stored = Nodes::stored(store.clone());
            for _ in 0..12 {
                let Some(driver) = (0..sets.len())
                    .map(|_| rng.below(sets.len() as u64) as usize)
                    .find(|index| postings[*index].directory().is_some())
                else {
                    continue;
                };
                let others: Vec<(usize, bool)> = (0..rng.below(5))
                    .map(|_| (rng.below(sets.len() as u64) as usize, rng.below(3) != 0))
                    .collect();
                let from = match rng.below(3) {
                    0 => RecordId::MIN,
                    _ => *sets[driver]
                        .iter()
                        .nth(rng.below(sets[driver].len() as u64) as usize)
                        .unwrap(),
                };
                let mut model: BTreeSet<RecordId> = sets[driver].range(from..).copied().collect();
                for (index, keep) in &others {
                    model = if *keep {
                        model.intersection(&sets[*index]).copied().collect()
                    } else {
                        model.difference(&sets[*index]).copied().collect()
                    };
                }
                let model: Vec<RecordId> = model.into_iter().collect();
                let mut answers = Vec::new();
                for (nodes, postings) in [(&memory, &postings), (&stored, &decoded)] {
                    let others: Vec<(Posting, bool)> = others
                        .iter()
                        .map(|(index, keep)| (postings[*index].clone(), *keep))
                        .collect();
                    let loaders = loaders_of(nodes);
                    let (count, ids, spent) = run(&postings[driver], &others, &loaders, from);
                    assert_eq!(ids, model, "round {round}");
                    assert_eq!(count, model.len() as u64, "round {round}");
                    answers.push(spent);
                }
                assert_eq!(answers[0], answers[1], "charges do not depend on the store");
                cases += 1;
            }
        }
        assert!(cases > 300, "{cases}");
    }

    #[test]
    fn kept_postings_move_the_driver_past_their_gaps_and_end_it() {
        // A driver of one id in each of 300 chunks; a kept posting in
        // chunks 0, 1 and 150 only.
        let driver: Vec<RecordId> = (0..300).filter_map(|chunk| at(chunk, 5)).collect();
        let mut kept: Vec<RecordId> = (1..20).filter_map(|low| at(0, low)).collect();
        kept.extend([at(1, 5), at(150, 5), at(150, 6)].into_iter().flatten());
        let memory = Nodes::memory();
        let loaders = loaders_of(&memory);
        let driver = Posting::from_sorted(&driver).unwrap();
        let kept = Posting::from_sorted(&kept).unwrap();
        let (count, ids, spent) = run(&driver, &[(kept, true)], &loaders, RecordId::MIN);
        assert_eq!(count, 3);
        assert_eq!(ids, [at(0, 5), at(1, 5), at(150, 5)].map(Option::unwrap));
        // Chunks 0 and 1 (a step and a seek each), chunk 2 (a step and a
        // seek that finds 150), the driver repositioned at 150 (a seek),
        // chunk 150, chunk 151 (a step and a seek that finds nothing): five
        // `PostingEntry` (1 each under the fixture prices) and six
        // `RecordProbe` (2 each).
        assert_eq!(spent, 5 + 6 * 2);
    }

    #[test]
    fn an_interrupt_stops_the_operation_at_its_next_charge() {
        let every = |step: u64| -> Posting {
            let ids: Vec<RecordId> = (1..4 * CHUNK_IDS as u64)
                .step_by(step as usize)
                .filter_map(RecordId::from_ordinal)
                .collect();
            Posting::from_sorted(&ids).unwrap()
        };
        let (driver, other) = (every(2), every(3));
        let memory = Nodes::memory();
        let loaders = loaders_of(&memory);
        let schedule = PriceSchedule::FIXTURE;
        let interrupt = crate::Interrupt::new();
        interrupt.scope(|| {
            let mut meter = Meter::new(&schedule, Budget::unlimited().interruptible(), None);
            let mut sets = Sets::new(
                driver.directory().unwrap(),
                vec![(other, true)],
                &loaders.postings,
                RecordId::MIN,
            );
            assert!(sets.next_chunk(&mut meter).unwrap().is_some());
            let spent = meter.spent();
            interrupt.raise();
            assert_eq!(
                sets.next_chunk(&mut meter).unwrap_err(),
                Rejection::OutOfBudget.into()
            );
            assert_eq!(meter.spent(), spent);
        });
    }

    #[test]
    fn lows_combine_like_sets_in_every_form() {
        let forms: Vec<Vec<u16>> = vec![
            vec![0],
            vec![16_383],
            vec![0, 1, 63, 64, 16_383],
            (0..1_023).map(|k| k * 16).collect(),
            (0..1_023).map(|k| k * 16 + 1).collect(),
            (0..1_024).map(|k| k * 16).collect(),
            (0..16_384).filter(|k: &u16| k.is_multiple_of(3)).collect(),
            (0..16_384).collect(),
            (100..2_000).collect(),
        ];
        for left in &forms {
            for right in &forms {
                let container = Container::from_lows(right);
                for keep in [true, false] {
                    let model: Vec<u16> = left
                        .iter()
                        .copied()
                        .filter(|low| right.binary_search(low).is_ok() == keep)
                        .collect();
                    for start in [
                        Container::from_lows(left).to_lows(),
                        Lows::List(left.clone()),
                    ] {
                        let mut lows = start.clone();
                        assert!(lows.examined(&container) >= 1);
                        lows.combine(&container, keep);
                        assert_eq!(lows.iter().collect::<Vec<_>>(), model);
                        assert_eq!(lows.len(), model.len());
                        assert_eq!(lows.is_empty(), model.is_empty());
                        for low in [0, 1, 64, 1_000, 16_383] {
                            let mut dropped = lows.clone();
                            dropped.drop_below(low);
                            let above: Vec<u16> =
                                model.iter().copied().filter(|held| *held >= low).collect();
                            assert_eq!(dropped.iter().collect::<Vec<_>>(), above);
                        }
                    }
                }
            }
        }
    }
}
