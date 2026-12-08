//! Collection of objects that left the head, by dead lists.
//!
//! Objects are stored under [`Locator`]s from one counter and are never
//! shared: every reference in a state has its own copy, so every stored
//! object has exactly one parent in any one state. What a commit makes
//! unreachable from the head is therefore exact and found by its writer
//! (the engine's release walk compares the old head with the new one); the
//! store keeps no reference counts and no rows per object. In the same
//! atomic transaction as every head move a collecting store:
//!
//! - **writes the commit's dead list**: the `(space, locator)` of every
//!   object that left the head in it, one record keyed by the new head's
//!   height ([`Collect::dead`]). Such an object is still part of every
//!   snapshot below that height, and of none at or above it;
//! - **keeps the release list**: stored subtrees the commit dropped whole
//!   (a nested map with no successor), which later commits walk within a
//!   budget, listing what they reach as their own dead ([`Collect::release_push`],
//!   [`Collect::release_pop`]; the entries are opaque to the store);
//! - **deletes dead lists the horizon passed**: once the horizon (the
//!   lowest snapshot height any reader may still open) is at or above a
//!   list's height, its objects and the list are deleted, whole lists in
//!   height order, at least [`Collect::delete_budget`] objects plus twice
//!   those that died in the commit when that many are deletable. Deletion
//!   keeps up with any steady load, since it can delete more each commit
//!   than a commit kills.
//!
//! Locators are never reused while the store's head moves forward: a
//! deleted object's locator stays unused. (A commit that is lost in a
//! crash, with the counter it advanced, is the one case in which a locator
//! names a different object later; see the stores' crash notes.)
//!
//! Nothing here enters a logical hash: locators, dead lists, the release
//! list and the counters are local to one store.

use crate::versioned::{Locator, SpaceId, StorageError, StorageErrorKind};

/// Metadata name of the collector's counters ([`CollectorState::encode`]).
pub const COLLECTOR_KEY: &str = "store/collector";

/// Metadata name of the next locator (the counter, big-endian u64).
pub const NEXT_LOCATOR_KEY: &str = "store/next_locator";

/// What one commit asks the store to do besides storing its objects, when
/// its writer collects. A commit without it (an archive) lists nothing and
/// deletes nothing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Collect {
    /// Objects that left the head in this commit: the dead list of the new
    /// head's height. Each must be present and listed once.
    pub dead: Vec<(SpaceId, Locator)>,
    /// Dropped subtrees to walk in later commits, appended to the release
    /// list in order (opaque to the store).
    pub release_push: Vec<Vec<u8>>,
    /// Release-list entries (by sequence) this commit walked: removed.
    pub release_pop: Vec<u64>,
    /// The lowest snapshot height a reader may still open: dead lists of
    /// heights at or below it are deleted.
    pub horizon: u64,
    /// Objects to delete at least, when that many are deletable, on top of
    /// twice the commit's own dead.
    pub delete_budget: u64,
}

/// The durable counters of one store's objects and collection, kept under
/// [`COLLECTOR_KEY`] and rewritten by every commit that stores, lists or
/// deletes anything.
///
/// Every counter is kept exact by the commits themselves, so a metrics
/// exporter reads them without walking the database.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CollectorState {
    /// Objects present in the object tables, live or listed dead.
    pub stored_objects: u64,
    /// Their stored bytes.
    pub stored_bytes: u64,
    /// Objects on dead lists not yet deleted.
    pub dead_objects: u64,
    /// Dead lists not yet deleted.
    pub dead_lists: u64,
    /// Entries on the release list.
    pub release_entries: u64,
    /// The sequence the next release-list entry gets (starts at one).
    pub next_release: u64,
    /// Objects stored since the store was created.
    pub born_total: u64,
    /// Objects listed dead.
    pub died_total: u64,
    /// Objects deleted, and their bytes.
    pub deleted_total: u64,
    pub deleted_bytes_total: u64,
    /// Listed objects that were already absent when their list was
    /// deleted: an object listed twice. Zero unless the writer is wrong.
    pub absent_deletes_total: u64,
    /// Commits that deleted more than their floor to finish a dead list.
    pub over_budget_total: u64,
}

const STATE_VERSION: u8 = 1;
const STATE_FIELDS: usize = 12;

impl CollectorState {
    /// The state of a store that has stored nothing.
    pub const fn new() -> Self {
        Self {
            stored_objects: 0,
            stored_bytes: 0,
            dead_objects: 0,
            dead_lists: 0,
            release_entries: 0,
            next_release: 1,
            born_total: 0,
            died_total: 0,
            deleted_total: 0,
            deleted_bytes_total: 0,
            absent_deletes_total: 0,
            over_budget_total: 0,
        }
    }

    /// Present objects not on a dead list.
    pub fn live_objects(&self) -> u64 {
        self.stored_objects.saturating_sub(self.dead_objects)
    }

    fn fields(&self) -> [u64; STATE_FIELDS] {
        [
            self.stored_objects,
            self.stored_bytes,
            self.dead_objects,
            self.dead_lists,
            self.release_entries,
            self.next_release,
            self.born_total,
            self.died_total,
            self.deleted_total,
            self.deleted_bytes_total,
            self.absent_deletes_total,
            self.over_budget_total,
        ]
    }

    /// `version byte ‖ 12 big-endian u64 fields`.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(1 + 8 * STATE_FIELDS);
        out.push(STATE_VERSION);
        for field in self.fields() {
            out.extend_from_slice(&field.to_be_bytes());
        }
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, StorageError> {
        if bytes.len() != 1 + 8 * STATE_FIELDS || bytes[0] != STATE_VERSION {
            return Err(corrupt("malformed collector state record"));
        }
        let field =
            |i: usize| u64::from_be_bytes(bytes[1 + 8 * i..9 + 8 * i].try_into().expect("8"));
        Ok(Self {
            stored_objects: field(0),
            stored_bytes: field(1),
            dead_objects: field(2),
            dead_lists: field(3),
            release_entries: field(4),
            next_release: field(5),
            born_total: field(6),
            died_total: field(7),
            deleted_total: field(8),
            deleted_bytes_total: field(9),
            absent_deletes_total: field(10),
            over_budget_total: field(11),
        })
    }
}

impl Default for CollectorState {
    fn default() -> Self {
        Self::new()
    }
}

/// The figures of one collecting commit (not persisted; for metrics and
/// tests).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CollectReport {
    /// Objects the commit stored.
    pub born: u64,
    /// Objects it listed dead.
    pub died: u64,
    /// Release-list entries it added and removed.
    pub release_pushed: u64,
    pub release_popped: u64,
    /// Dead lists and objects it deleted, and their bytes.
    pub deleted_lists: u64,
    pub deleted: u64,
    pub deleted_bytes: u64,
    /// The horizon it was given.
    pub horizon: u64,
    /// It deleted past its floor to finish a list.
    pub over_budget: bool,
}

fn corrupt(detail: impl Into<String>) -> StorageError {
    StorageError::new(StorageErrorKind::Corrupt, detail)
}

/// Length of an encoded [`SpaceId`].
pub const SPACE_KEY_LEN: usize = 9;

/// A space as 9 bytes: a tag, then a big-endian namespace ordinal. Orders
/// like [`SpaceId`].
pub fn space_key(space: SpaceId) -> [u8; SPACE_KEY_LEN] {
    let mut key = [0u8; SPACE_KEY_LEN];
    let (tag, ordinal) = match space {
        SpaceId::Catalog => (0, 0),
        SpaceId::Host => (1, 0),
        SpaceId::Namespace(n) => (2, n),
    };
    key[0] = tag;
    key[1..].copy_from_slice(&ordinal.to_be_bytes());
    key
}

/// Decodes [`space_key`]; `Corrupt` on an unknown tag.
pub fn split_space_key(key: &[u8]) -> Result<SpaceId, StorageError> {
    let key: &[u8; SPACE_KEY_LEN] = key
        .try_into()
        .map_err(|_| corrupt("space key of the wrong length"))?;
    let ordinal = u64::from_be_bytes(key[1..].try_into().expect("8 bytes"));
    match (key[0], ordinal) {
        (0, 0) => Ok(SpaceId::Catalog),
        (1, 0) => Ok(SpaceId::Host),
        (2, n) => Ok(SpaceId::Namespace(n)),
        _ => Err(corrupt("space key with an unknown tag")),
    }
}

/// Encodes a dead list: its entries grouped by space in space order, each
/// group `space (9 bytes) ‖ count u32 ‖ locators (8 bytes each)`, the
/// locators in ascending order.
pub fn encode_dead_list(entries: &[(SpaceId, Locator)]) -> Vec<u8> {
    let mut sorted = entries.to_vec();
    sorted.sort_unstable();
    let mut out = Vec::with_capacity(entries.len() * 8 + 13);
    let mut index = 0;
    while index < sorted.len() {
        let space = sorted[index].0;
        let end = index + sorted[index..].partition_point(|(of, _)| *of == space);
        out.extend_from_slice(&space_key(space));
        out.extend_from_slice(
            &u32::try_from(end - index)
                .expect("a list fits")
                .to_be_bytes(),
        );
        for (_, locator) in &sorted[index..end] {
            out.extend_from_slice(&locator.to_be_bytes());
        }
        index = end;
    }
    out
}

/// Decodes [`encode_dead_list`].
pub fn decode_dead_list(bytes: &[u8]) -> Result<Vec<(SpaceId, Locator)>, StorageError> {
    let mut out = Vec::new();
    let mut rest = bytes;
    while !rest.is_empty() {
        if rest.len() < SPACE_KEY_LEN + 4 {
            return Err(corrupt("dead list group header cut short"));
        }
        let space = split_space_key(&rest[..SPACE_KEY_LEN])?;
        let count = u32::from_be_bytes(
            rest[SPACE_KEY_LEN..SPACE_KEY_LEN + 4]
                .try_into()
                .expect("4 bytes"),
        ) as usize;
        rest = &rest[SPACE_KEY_LEN + 4..];
        let len = count
            .checked_mul(8)
            .filter(|len| *len <= rest.len())
            .ok_or_else(|| corrupt("dead list group overruns the list"))?;
        for locator in rest[..len].chunks_exact(8) {
            out.push((space, u64::from_be_bytes(locator.try_into().expect("8"))));
        }
        rest = &rest[len..];
    }
    Ok(out)
}

/// Access to one store's collection tables inside the transaction of a
/// commit, as [`apply`] uses it.
pub trait CollectTables {
    /// Removes the object; returns its stored length, `None` if absent.
    fn remove_object(
        &mut self,
        space: SpaceId,
        locator: Locator,
    ) -> Result<Option<u64>, StorageError>;
    /// The dead list of the lowest height, if any.
    fn first_dead_list(&mut self) -> Result<Option<(u64, Vec<u8>)>, StorageError>;
    /// Inserts a dead list; a list already under `height` is `Corrupt`.
    fn insert_dead_list(&mut self, height: u64, list: &[u8]) -> Result<(), StorageError>;
    fn remove_dead_list(&mut self, height: u64) -> Result<(), StorageError>;
    fn insert_release(&mut self, sequence: u64, entry: &[u8]) -> Result<(), StorageError>;
    /// Removes a release entry; whether it was present.
    fn remove_release(&mut self, sequence: u64) -> Result<bool, StorageError>;
}

/// Applies `collect` for a commit to `height` that stored `born` objects
/// (already counted in `state.stored_*` by the caller): writes the dead
/// list, updates the release list and deletes what the horizon allows.
/// Updates `state` and returns the commit's figures. Every failure is a
/// failure of the whole commit.
pub fn apply(
    tables: &mut dyn CollectTables,
    state: &mut CollectorState,
    collect: &Collect,
    height: u64,
    born: u64,
) -> Result<CollectReport, StorageError> {
    let mut report = CollectReport {
        born,
        horizon: collect.horizon,
        ..CollectReport::default()
    };
    if collect.horizon >= height {
        return Err(StorageError::new(
            StorageErrorKind::Incompatible,
            format!(
                "collection horizon {} is not below the new head {height}",
                collect.horizon
            ),
        ));
    }
    let died = collect.dead.len() as u64;
    if died > 0 {
        tables.insert_dead_list(height, &encode_dead_list(&collect.dead))?;
        state.dead_objects += died;
        state.dead_lists += 1;
        state.died_total += died;
        report.died = died;
    }
    for sequence in &collect.release_pop {
        if !tables.remove_release(*sequence)? {
            return Err(StorageError::new(
                StorageErrorKind::Incompatible,
                format!("release entry {sequence} is not on the release list"),
            ));
        }
        state.release_entries -= 1;
        report.release_popped += 1;
    }
    for entry in &collect.release_push {
        tables.insert_release(state.next_release, entry)?;
        state.next_release += 1;
        state.release_entries += 1;
        report.release_pushed += 1;
    }
    let floor = collect.delete_budget.saturating_add(2 * died);
    while report.deleted < floor {
        let Some((listed, list)) = tables.first_dead_list()? else {
            break;
        };
        if listed > collect.horizon {
            break;
        }
        let entries = decode_dead_list(&list)?;
        for (space, locator) in &entries {
            match tables.remove_object(*space, *locator)? {
                Some(bytes) => {
                    report.deleted += 1;
                    report.deleted_bytes += bytes;
                }
                None => state.absent_deletes_total += 1,
            }
        }
        tables.remove_dead_list(listed)?;
        report.deleted_lists += 1;
        state.dead_lists -= 1;
        state.dead_objects = state
            .dead_objects
            .checked_sub(entries.len() as u64)
            .ok_or_else(|| corrupt("dead lists hold more objects than counted"))?;
    }
    if report.deleted > floor {
        report.over_budget = true;
        state.over_budget_total += 1;
    }
    state.stored_objects = state
        .stored_objects
        .checked_sub(report.deleted)
        .ok_or_else(|| corrupt("deleted more objects than are stored"))?;
    state.stored_bytes = state.stored_bytes.saturating_sub(report.deleted_bytes);
    state.deleted_total += report.deleted;
    state.deleted_bytes_total += report.deleted_bytes;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dead_lists_round_trip_grouped_by_space() {
        let entries = vec![
            (SpaceId::Namespace(3), 9),
            (SpaceId::Catalog, 4),
            (SpaceId::Namespace(3), 2),
            (SpaceId::Host, 7),
        ];
        let encoded = encode_dead_list(&entries);
        // Three groups: 3 · 13 header bytes and four locators.
        assert_eq!(encoded.len(), 3 * 13 + 4 * 8);
        let mut sorted = entries;
        sorted.sort_unstable();
        assert_eq!(decode_dead_list(&encoded).unwrap(), sorted);
        assert!(decode_dead_list(&encoded[..encoded.len() - 1]).is_err());
        assert!(decode_dead_list(&encoded[..5]).is_err());
        assert_eq!(decode_dead_list(&[]).unwrap(), vec![]);
    }

    #[test]
    fn state_round_trips() {
        let state = CollectorState {
            stored_objects: 1,
            stored_bytes: 2,
            dead_objects: 3,
            dead_lists: 4,
            release_entries: 5,
            next_release: 6,
            born_total: 7,
            died_total: 8,
            deleted_total: 9,
            deleted_bytes_total: 10,
            absent_deletes_total: 11,
            over_budget_total: 12,
        };
        assert_eq!(CollectorState::decode(&state.encode()).unwrap(), state);
        assert!(CollectorState::decode(&state.encode()[1..]).is_err());
        assert_eq!(
            split_space_key(&space_key(SpaceId::Namespace(77))).unwrap(),
            SpaceId::Namespace(77)
        );
        assert!(split_space_key(&[9; SPACE_KEY_LEN]).is_err());
    }
}
