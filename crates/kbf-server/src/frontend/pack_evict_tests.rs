//! Opening the evictor: what it needs, and the packs recording the tree lists once it is open.

use std::sync::Arc;

use kbf_front::large_backfill::LargeStore as _;
use kbf_front::{PackSettings, Packs};
use kbf_objstore::{Capabilities, MemoryStore, ObjectKey};
use kbf_pack::{PackKeys, WriterKind};
use kbf_pack_index::PackIndex as _;
use kbf_pack_index::memory::MemoryPackIndex;
use kbf_state::ManualClock;

use crate::health::Readiness;

/// Asserts that the evictor opens only with a size and packs, and that opening it makes the
/// packs record the tree lists they store, so the evictor counts them: before it opens, a
/// stored list leaves the index as it was.
#[tokio::test]
async fn opening_the_evictor_makes_the_packs_record_tree_lists() {
    let store = Arc::new(MemoryStore::new(Capabilities {
        conditional_put: true,
        object_lock: false,
    }));
    let index = Arc::new(MemoryPackIndex::new(Arc::new(ManualClock::default())));
    let keys = PackKeys::new(WriterKind::Frontend, "fe1", "boot1").expect("keys");
    let packs = Packs::new(
        store,
        Arc::clone(&index) as _,
        keys,
        PackSettings::default(),
    );
    let packs = packs.expect("packs");
    let readiness = Arc::new(Readiness::default());
    let list = "cas/l/0a";
    let key = ObjectKey::new(list).expect("a key");

    assert!(super::open(None, Some(&packs), &readiness).is_none());
    assert!(super::open(Some(1000), None, &readiness).is_none());
    packs.hold_tree(&key, 300).await;
    assert_eq!(index.pack(list), Ok(None));

    assert!(super::open(Some(1000), Some(&packs), &readiness).is_some());
    packs.hold_tree(&key, 300).await;
    assert_eq!(index.pack(list).map(|p| p.map(|p| p.size)), Ok(Some(300)));
}
