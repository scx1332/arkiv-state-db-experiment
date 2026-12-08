use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, HashSet},
};

use arkiv_db_storage::versioned::{Locator, SpaceId};
use arkiv_db_trie::{ObjectSink, StoredRef};

use crate::{
    codec::B256,
    layout::{NamespaceState, Posting},
    state::{MapKind, RootLocators, StagedObject, StagedState},
};

use super::WorkingState;

impl WorkingState {
    /// Test aid: the staging walk over the whole state, from locator
    /// `first`, as the durable engine's preparation stages it: children
    /// before parents, the catalog's nested namespace maps and the chunked
    /// postings' directories into their namespace's space before the value
    /// that names them, one object per reference. See
    /// [`Snapshot::staged_state`](super::Snapshot::staged_state) and
    /// [`SealedCandidate::hashed_nodes`](super::SealedCandidate::hashed_nodes).
    ///
    /// # Panics
    ///
    /// If the state references one stored object twice, which the durable
    /// staging walk refuses to commit.
    pub(super) fn staging(&self, first: Locator) -> Staging {
        let shared = Shared {
            staging: RefCell::new(Staging::default()),
            next: Cell::new(first),
        };
        let catalog = self.catalog.stage_with(
            &mut shared.sink(SpaceId::Catalog, MapKind::Catalog),
            &mut |leaf: &NamespaceState, locators| {
                let space = SpaceId::Namespace(leaf.descriptor.id.ordinal());
                locators.extend(
                    leaf.records
                        .stage(&mut shared.sink(space, MapKind::Records)),
                );
                locators.extend(
                    leaf.typed
                        .keys
                        .stage(&mut shared.sink(space, MapKind::Keys)),
                );
                locators.extend(
                    leaf.typed
                        .rows
                        .stage(&mut shared.sink(space, MapKind::Rows)),
                );
                locators.extend(leaf.typed.terms.stage_with(
                    &mut shared.sink(space, MapKind::Terms),
                    &mut |posting: &Posting, locators| {
                        if let Some(directory) = posting.directory() {
                            locators.extend(
                                directory.stage(&mut shared.sink(space, MapKind::Postings)),
                            );
                        }
                    },
                ));
            },
        );
        let host = self
            .host
            .stage(&mut shared.sink(SpaceId::Host, MapKind::Host));
        let mut staging = shared.staging.into_inner();
        staging.roots = RootLocators { catalog, host };
        staging
    }
}

/// The staging of several maps under one locator counter.
struct Shared {
    staging: RefCell<Staging>,
    next: Cell<Locator>,
}

impl Shared {
    fn sink(&self, space: SpaceId, map: MapKind) -> MapSink<'_> {
        MapSink {
            space,
            map,
            shared: self,
        }
    }
}

/// Staged objects of several maps, one per reference, under one locator
/// counter, and the roots' locators.
///
/// `recorded` counts, per map, every object the walks recorded.
#[derive(Default)]
pub(super) struct Staging {
    pub(super) objects: Vec<StagedObject>,
    pub(super) roots: RootLocators,
    pub(super) recorded: BTreeMap<MapKind, u64>,
    kept: HashSet<(SpaceId, Locator)>,
}

impl Staging {
    pub(super) fn state(self) -> StagedState {
        StagedState {
            objects: self.objects,
            roots: self.roots,
        }
    }
}

/// The sink of one map in one object space.
struct MapSink<'s> {
    space: SpaceId,
    map: MapKind,
    shared: &'s Shared,
}

impl ObjectSink for MapSink<'_> {
    fn record(&mut self, id: B256, stored: &[u8]) -> Locator {
        let locator = self.shared.next.get();
        self.shared.next.set(locator + 1);
        let mut staging = self.shared.staging.borrow_mut();
        *staging.recorded.entry(self.map).or_default() += 1;
        staging.objects.push(StagedObject {
            space: self.space,
            map: self.map,
            locator,
            id: id.0,
            bytes: stored.to_vec(),
        });
        locator
    }

    fn keep(&mut self, at: StoredRef) {
        let inserted = self
            .shared
            .staging
            .borrow_mut()
            .kept
            .insert((self.space, at.locator));
        assert!(
            inserted,
            "the state references the stored object {} at locator {} twice",
            at.id, at.locator
        );
    }
}
