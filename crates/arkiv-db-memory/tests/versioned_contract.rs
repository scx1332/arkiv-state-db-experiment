//! The versioned storage contract suite against the memory store.
//!
//! Runs every case of `arkiv_db_storage::testing::contract` against
//! `MemoryVersionedStore`, and the cases that arm no fault against the same
//! store wrapped in a `FaultyStore`. The memory store is volatile, so the
//! reopen case has nothing to check here.

use arkiv_db_memory::MemoryVersionedStore;
use arkiv_db_storage::testing::{
    FaultyStore,
    contract::{StoreFactory, TestStore},
};

struct Memory;

impl StoreFactory for Memory {
    fn create(&self) -> TestStore {
        TestStore {
            store: Box::new(MemoryVersionedStore::new()),
            reopen: None,
        }
    }
}

struct WrappedMemory;

impl StoreFactory for WrappedMemory {
    fn create(&self) -> TestStore {
        TestStore {
            store: Box::new(FaultyStore::new(MemoryVersionedStore::new())),
            reopen: None,
        }
    }
}

mod memory {
    arkiv_db_storage::versioned_store_contract!(super::Memory);
}

mod faulty_memory {
    arkiv_db_storage::versioned_store_contract!(@base super::WrappedMemory);
}
