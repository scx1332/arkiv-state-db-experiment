//! Hand-built maps stored with the engine's trie, for tests that reopen an
//! engine over a state written by an independent construction: the
//! canonical objects are checked byte for byte against the reference
//! construction's, and the stored forms carry the locators the engine
//! reads them by.

use std::collections::BTreeMap;

use arkiv_db::{MapKind, StagedObject, StagedState};
use arkiv_db_storage::versioned::{Locator, SpaceId};
use arkiv_db_trie::{
    CodecError, MemoryOnly, MerkleMap, ObjectSink, Probe, Staged, TrieKey, TrieValue,
};

use crate::trie_support::reference;

/// A raw key of up to 256 bytes.
#[derive(Clone, Debug)]
pub struct Raw(pub Vec<u8>);

impl TrieKey for Raw {
    const MAX_LEN: usize = 256;

    fn encode(&self) -> Vec<u8> {
        self.0.clone()
    }

    fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        Ok(Self(bytes.to_vec()))
    }
}

/// A raw value naming the nested roots at the given locators, as an engine
/// value naming committed maps does.
#[derive(Clone, Debug)]
pub struct Naming(pub Vec<u8>, pub Vec<Locator>);

impl TrieValue for Naming {
    fn encode(&self) -> Vec<u8> {
        self.0.clone()
    }

    fn decode(_: &[u8]) -> Result<Self, CodecError> {
        Err(CodecError::new("written only"))
    }

    fn nested_count(&self) -> usize {
        self.1.len()
    }

    fn stage_nested(&self, _: &mut dyn ObjectSink, locators: &mut Vec<Locator>) {
        locators.extend_from_slice(&self.1);
    }
}

/// The objects of several hand-built maps under one counter.
#[derive(Debug)]
pub struct Located {
    pub objects: Vec<StagedObject>,
    next: Locator,
}

impl Default for Located {
    /// From locator 1: a store of these objects alone.
    fn default() -> Self {
        Self::starting_at(1)
    }
}

impl Located {
    /// The objects of maps stored after a store's own, from `first`.
    pub fn starting_at(first: Locator) -> Self {
        Self {
            objects: Vec::new(),
            next: first,
        }
    }

    /// Stores `entries` as one map of kind `map` in `space`, each value
    /// naming the roots `nested(value)` gives; checks that its canonical
    /// objects are exactly the reference construction's. Returns the root's
    /// locator (`None` for no entries).
    pub fn map(
        &mut self,
        space: SpaceId,
        map: MapKind,
        entries: &BTreeMap<Vec<u8>, Vec<u8>>,
        nested: impl Fn(&[u8]) -> Vec<Locator>,
    ) -> Option<Locator> {
        let mut built: MerkleMap<Raw, Naming> = MerkleMap::new();
        for (key, value) in entries {
            built = built
                .insert(
                    &Raw(key.clone()),
                    Naming(value.clone(), nested(value)),
                    &MemoryOnly,
                    &mut Probe::new(),
                )
                .unwrap()
                .0;
        }
        let mut staged = Staged::starting_at(self.next);
        let root = built.stage(&mut staged);
        self.next = staged.next_locator();
        let canonical: BTreeMap<_, _> = staged
            .objects()
            .iter()
            .map(|object| (object.id, object.canonical().to_vec()))
            .collect();
        assert_eq!(
            canonical,
            reference::object_bytes(entries),
            "the trie writes the reference construction's objects"
        );
        self.objects.extend(
            staged
                .into_objects()
                .into_iter()
                .map(|object| StagedObject {
                    space,
                    map,
                    locator: object.locator,
                    id: object.id.0,
                    bytes: object.stored,
                }),
        );
        root
    }

    /// The objects and the given roots.
    pub fn state(self, catalog: Option<Locator>, host: Option<Locator>) -> StagedState {
        StagedState {
            objects: self.objects,
            roots: arkiv_db::RootLocators { catalog, host },
        }
    }
}
