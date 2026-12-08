//! Committed state held in an object store, for tests that reopen an engine
//! over objects they can count, fail, hide and replace.

use std::sync::Arc;

use alloy_primitives::keccak256;
use arkiv_db::{Engine, Limits, StagedState, StateHeader};
use arkiv_db_memory::MemoryVersionedStore;
use arkiv_db_storage::{
    testing::FaultyStore,
    versioned::{CommitOutcome, VersionedStore},
};

/// Counts object reads (`stats().object_reads()`), fails them
/// (`fail_reads_after`) and hides or replaces single objects
/// (`override_object`).
pub type ObjectStore = FaultyStore<MemoryVersionedStore>;

/// Adds the objects of `staged` to `store`, whose counter must be where
/// they start (`staged_state(store.next_locator())`).
pub fn stage(store: &ObjectStore, staged: &StagedState) {
    let Some(first) = staged.objects.first().map(|object| object.locator) else {
        return;
    };
    let objects: Vec<_> = staged
        .objects
        .iter()
        .map(|object| {
            let canonical = arkiv_db_trie::split_stored(&object.bytes).unwrap().0;
            assert_eq!(
                keccak256(canonical).0,
                object.id,
                "ids hash the canonical part"
            );
            (object.space, object.locator, object.bytes.clone())
        })
        .collect();
    assert_eq!(
        store.stage_objects(first, &objects),
        CommitOutcome::Committed
    );
}

/// A store holding the objects of `staged`, and an engine reading the
/// state `header` names from it, its roots where `staged` says.
pub fn reopen(header: &StateHeader, staged: StagedState) -> (Arc<ObjectStore>, Engine) {
    let store = Arc::new(FaultyStore::new(MemoryVersionedStore::new()));
    stage(&store, &staged);
    let engine = Engine::from_state(header, staged.roots, Limits::DEFAULT, store.clone())
        .expect("the header names a readable state");
    (store, engine)
}
