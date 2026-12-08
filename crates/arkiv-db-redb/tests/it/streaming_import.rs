use crate::common::BenchDir;
use arkiv_db::{
    PriceSchedule,
    durable::{DurableEngine, EngineGenesis, Initialization, Options},
};
use arkiv_db_redb::{RedbConfig, RedbStore};
use arkiv_db_storage::versioned::{
    CommitOutcome, FIRST_LOCATOR, ObjectReader, SpaceId, VersionedStore,
};
use std::sync::Arc;
fn committed(i: Initialization) -> DurableEngine {
    match i {
        Initialization::Committed(e) => e,
        other => panic!("{other:?}"),
    }
}
#[test]
fn headless_objects_survive_reopen_and_cannot_mutate_published_store() {
    let dir = BenchDir::new("headless-import");
    let path = dir.file("target.redb");
    let bytes = b"immutable staging object".to_vec();
    let batch = vec![(SpaceId::Host, FIRST_LOCATOR, bytes.clone())];
    let store = RedbStore::create(&path, RedbConfig::default()).unwrap();
    assert_eq!(
        store.stage_objects(FIRST_LOCATOR, &batch),
        CommitOutcome::Committed
    );
    assert_eq!(store.head().unwrap(), None);
    assert_eq!(store.next_locator().unwrap(), FIRST_LOCATOR + 1);
    drop(store);
    let store = Arc::new(RedbStore::open(&path, RedbConfig::default()).unwrap());
    assert_eq!(
        store.read_object(SpaceId::Host, FIRST_LOCATOR).unwrap(),
        Some(bytes)
    );
    // A retry of an applied staging is refused by the counter; the next
    // locators stage.
    assert!(matches!(
        store.stage_objects(FIRST_LOCATOR, &batch),
        CommitOutcome::NotCommitted(_)
    ));
    let next = vec![(SpaceId::Host, FIRST_LOCATOR + 1, b"next".to_vec())];
    assert_eq!(
        store.stage_objects(FIRST_LOCATOR + 1, &next),
        CommitOutcome::Committed
    );
    let genesis = EngineGenesis::new([1; 32], PriceSchedule::FIXTURE);
    assert!(DurableEngine::open(store.clone(), genesis.clone(), Options::default()).is_err());
    let _engine =
        committed(DurableEngine::initialize(store.clone(), genesis, Options::default()).unwrap());
    let after = store.next_locator().unwrap();
    let late = vec![(SpaceId::Host, after, b"late".to_vec())];
    assert!(matches!(
        store.stage_objects(after, &late),
        CommitOutcome::NotCommitted(_)
    ));
}
