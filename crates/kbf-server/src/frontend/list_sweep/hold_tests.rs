//! The collector holding the tree lists for the pack store's evictor: a list no one recorded
//! (written before the lists were recorded) is recorded with its sidecar's bytes and no use, a
//! recorded one grows to count its sidecar, and the evictor, over the same store and index,
//! measures the lists and evicts them. Times are the stamps the store on loopback is given and
//! the pack index's manual clock; nothing reads the wall clock.

use kbf_front::{EVICT_SPARE, EvictPlan, PackEvictRound, PackSettings, Packs};
use kbf_pack::{PackKeys, WriterKind};
use kbf_pack_index::evict::{Held, TREE_WRITER};

use super::*;

/// Written an hour before [`NOW`]: young, kept by every pass.
const YOUNG: u64 = NOW - 3600;

/// Each list's bytes; its sidecar has 40 (`Rig::list`).
const LIST: u64 = 1000;

/// A list and its sidecar, as the evictor counts them.
const BOTH: u64 = LIST + 40;

/// A pass that deletes (`apply`) and holds the lists it keeps when `hold`, over pages of two.
fn holding(rig: &Rig, hold: bool) -> ListSweep {
    rig.sweep_with(PassConfig {
        apply: true,
        hold,
        ..config()
    })
}

/// An index whose clock is a day past [`NOW`], so the lists written before it are older than
/// the evictor's spare.
fn index_a_day_on() -> Arc<MemoryPackIndex> {
    let clock = Arc::new(ManualClock::default());
    clock.advance(Duration::from_secs(NOW + DAY));
    Arc::new(MemoryPackIndex::new(clock))
}

/// Asserts the lead's case: tree lists no one recorded fill the store past 90%, the collector
/// holds them, and the evictor, over the same store and index, measures that and evicts. Three
/// young lists and an old one, none recorded: the pass deletes the old one and holds the three,
/// each at its bytes and its sidecar's, of no use; the evictor of a store of 3400 bytes finds
/// 3120 held (91.8%) and evicts the first list and its sidecar, leaving 2080 (61.2%) with the
/// other two lists kept.
#[tokio::test]
async fn unrecorded_lists_past_ninety_percent_are_held_and_evicted() {
    let mut rig = Rig::new().await;
    rig.index = index_a_day_on();
    for tag in 1..=3 {
        rig.list(tag, 1000, YOUNG).await;
    }
    rig.list(9, 1000, OLD).await;

    let report = holding(&rig, true).sweep_once().await;

    assert_eq!(
        (
            report.held,
            report.grown,
            report.deleted_lists,
            report.young
        ),
        (3, 0, 1, 3)
    );
    let index = Arc::clone(&rig.index) as Arc<dyn PackIndex>;
    assert_eq!(
        index.held(),
        Ok(Held {
            objects: 3,
            bytes: 3 * BOTH
        })
    );
    let held = index.pack(&list_key(1)).expect("asked").expect("held");
    assert_eq!((held.writer.as_str(), held.size), (TREE_WRITER, BOTH));
    assert_eq!(
        held.created_us,
        i64::try_from(YOUNG * 1_000_000).expect("micros")
    );

    let store = Arc::new(rig.s3.store(Capabilities {
        conditional_put: true,
        object_lock: false,
    }));
    let keys = PackKeys::new(WriterKind::Frontend, "fe1", "boot1").expect("keys");
    let packs = Packs::new(store, index, keys, PackSettings::default()).expect("packs");
    let leading = || true;
    let plan = EvictPlan {
        size: 3400,
        spare: EVICT_SPARE,
        never_used: true,
        leading: &leading,
    };
    let (round, ended) = packs.evict_round(&plan).await;
    ended.expect("a round");

    assert_eq!(
        round,
        PackEvictRound {
            led: true,
            held: 3 * BOTH,
            objects: 1,
            bytes: BOTH,
            finished: 0,
            short: 0,
        }
    );
    let mut kept = rig.keys();
    kept.sort();
    assert_eq!(
        kept,
        [list_key(2), list_key(3), sidecar_key(2), sidecar_key(3)]
    );
}

/// Asserts that a list the frontend recorded at its own bytes grows to count its sidecar, and
/// that a second pass, finding every list held at its size, records and grows nothing.
#[tokio::test]
async fn a_recorded_list_grows_to_count_its_sidecar() {
    let rig = Rig::new().await;
    rig.list(1, 1000, YOUNG).await;
    rig.list(2, 1000, YOUNG).await;
    let recorded = NewPack {
        key: list_key(1),
        writer: TREE_WRITER.to_owned(),
        size: LIST,
        blobs: Vec::new(),
    };
    rig.index.record_pack(&recorded).expect("recorded");
    let sweep = holding(&rig, true);

    let first = sweep.sweep_once().await;
    let second = sweep.sweep_once().await;

    assert_eq!((first.held, first.grown), (1, 1));
    assert_eq!((second.held, second.grown), (0, 0));
    assert_eq!(
        rig.index.held(),
        Ok(Held {
            objects: 2,
            bytes: 2 * BOTH
        })
    );
    assert_eq!(sweep.metrics().get("held_lists"), 1);
    assert_eq!(sweep.metrics().get("grown_lists"), 1);
    assert_eq!(
        rig.index.record_pack(&recorded).map(|r| r.created),
        Ok(false)
    );
}

/// Asserts that a list the pass deletes is not held: with the evictor on, an old list no one
/// records is deleted with its sidecar, and the index is left empty, not given a row for an
/// object that is gone.
#[tokio::test]
async fn a_list_the_pass_deletes_is_not_held() {
    let rig = Rig::new().await;
    rig.list(1, 1000, OLD).await;

    let report = holding(&rig, true).sweep_once().await;

    assert_eq!((report.deleted_lists, report.held, report.grown), (1, 0, 0));
    assert_eq!(rig.index.held(), Ok(Held::default()));
    assert!(rig.keys().is_empty(), "{:?}", rig.keys());
}

/// Asserts that a collector of a frontend with no evictor records nothing: the lists it keeps
/// stay unrecorded, so a later pass deletes them once they are old.
#[tokio::test]
async fn without_the_evictor_no_list_is_held() {
    let rig = Rig::new().await;
    rig.list(1, 1000, YOUNG).await;

    let report = holding(&rig, false).sweep_once().await;

    assert_eq!((report.young, report.held, report.grown), (1, 0, 0));
    assert_eq!(rig.index.held(), Ok(Held::default()));
}

/// Asserts that a pack index that fails to hold the lists stops the pass with the index's
/// error, as a failed lookup of the recorded lists does: what it holds is then not known.
#[tokio::test]
async fn a_failed_hold_stops_the_pass() {
    let rig = Rig::new().await;
    rig.list(1, 1000, YOUNG).await;
    let config = PassConfig {
        hold: true,
        ..config()
    };
    let pass = rig.pass_over(config, Arc::new(Down { panics: false }));
    let mut report = PassReport::default();

    let ended = pass
        .run(
            SystemTime::UNIX_EPOCH + Duration::from_secs(NOW),
            &mut report,
        )
        .await;

    assert!(
        matches!(ended, Err(PassError::Index(PackIndexError::Unsupported))),
        "{ended:?}"
    );
    assert_eq!((report.young, report.held), (1, 0));
}
