//! Eviction from the pack store by a frontend with no storage node: when the objects the index
//! records (packs, large blobs, tree lists) reach 90% of the store's size, the least recently
//! used are forgotten (their rows first) and then deleted, down to 80%; nothing used within the
//! spare is touched; a round that dies between the two is finished by the next; a client that
//! asks for an evicted blob is told it is missing, and an action whose output was evicted runs
//! again.
//!
//! Every test says the behaviour it asserts.

use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::time::Duration;

use bytes::Bytes;
use futures::FutureExt as _;
use kbf_front::large_backfill::LargeStore as _;
use kbf_front::{EVICT_SPARE, EvictError, EvictPlan, PackEvictRound};
use kbf_objstore::ObjectKey;
use kbf_pack_index::evict::{Evicted, Held};
use kbf_pack_index::{NewPack, PackIndex as _};
use kbf_types::Digest;
use tonic::Code;

use crate::cas::{item, missing, update};
use crate::execute_walk::action_tree;
use crate::rig::{Rig, blob_len};
use crate::unheld::{execute, get, names, service, upload};

const MINUTE: Duration = Duration::from_secs(60);
const HOUR: Duration = Duration::from_secs(3600);

/// A blob uploaded on its own, so that it is a pack of its own.
struct Packed {
    digest: Digest,
    key: String,
    size: u64,
}

/// Uploads the blob of `seed` as one client upload, and the pack the index recorded for it.
async fn pack_up(rig: &Rig, seed: u8) -> Packed {
    let (digest, bytes) = blob_len(200, seed);
    let codes = update(rig, vec![item(&digest, &bytes)]).await;
    assert_eq!(codes.expect("sent"), vec![0]);
    let key = rig
        .index
        .where_is(&[digest])
        .remove(0)
        .expect("recorded")
        .pack_key;
    let size = rig.index.inner.pack(&key).expect("asked");
    let size = size.expect("recorded").size;
    Packed { digest, key, size }
}

/// `n` packs of one blob each, a minute apart, the first the oldest. Every pack is as long as
/// the others, which the tests count on.
async fn fill(rig: &Rig, n: u8) -> Vec<Packed> {
    let mut packs: Vec<Packed> = Vec::new();
    for seed in 0..n {
        packs.push(pack_up(rig, seed).await);
        rig.wait(MINUTE);
    }
    let each = packs[0].size;
    assert!(packs.iter().all(|p| p.size == each), "equal packs");
    packs
}

/// The digests of `packs`, in order.
fn digests(packs: &[Packed]) -> Vec<Digest> {
    packs.iter().map(|p| p.digest).collect()
}

/// Moves the clock until every pack so far is older than the spare.
fn age(rig: &Rig) {
    rig.wait(EVICT_SPARE + HOUR);
}

/// A round over a store of `size` bytes, as the leader runs it.
async fn evict(rig: &Rig, size: u64) -> PackEvictRound {
    let (round, ended) = try_evict(rig, size, &|| true).await;
    ended.expect("a round");
    round
}

/// A round over a store of `size` bytes, `leading` saying whether this frontend leads: what it
/// did, and how it ended.
async fn try_evict(
    rig: &Rig,
    size: u64,
    leading: &(dyn Fn() -> bool + Send + Sync),
) -> (PackEvictRound, Result<(), EvictError>) {
    let plan = EvictPlan {
        size,
        spare: EVICT_SPARE,
        never_used: true,
        leading,
    };
    rig.stored.packs().evict_round(&plan).await
}

/// What the index holds.
fn held(rig: &Rig) -> Held {
    rig.index.inner.held().expect("held")
}

/// Asserts that a store holding 10 packs of 11 packs' room (90.9%) is evicted to at most 80% by
/// forgetting the two packs least recently used: the two oldest packs, which were used since,
/// stay; the round reports what it measured, forgot and freed; a client is told the two blobs
/// are missing and the rest are not; their objects are gone from the store and no other is.
#[tokio::test]
async fn a_store_past_ninety_percent_is_evicted_to_eighty_least_recently_used_first() {
    let rig = Rig::new().await;
    let packs = fill(&rig, 10).await;
    let each = packs[0].size;
    let all = digests(&packs);
    age(&rig);
    let used = missing(&rig, &all[..2]).await.expect("asked");
    assert!(used.is_empty(), "the blobs were missing: {used:?}");

    let round = evict(&rig, 11 * each).await;

    let want = PackEvictRound {
        led: true,
        held: 10 * each,
        objects: 2,
        bytes: 2 * each,
        finished: 0,
        short: 0,
    };
    assert_eq!(round, want);
    let gone = missing(&rig, &all).await.expect("asked");
    assert_eq!(gone, vec![all[2], all[3]]);
    let keys = rig.store.keys().await;
    for (n, pack) in packs.iter().enumerate() {
        let kept = keys.contains(&pack.key);
        assert_eq!(kept, n != 2 && n != 3, "pack {n}: {keys:?}");
    }
    let objects = held(&rig);
    assert_eq!(
        objects,
        Held {
            objects: 8,
            bytes: 8 * each
        }
    );
    assert!(rig.index.inner.evicting(10).expect("listed").is_empty());
}

/// Asserts that a store holding exactly 90% of its size is evicted, to 80% and no further: 9
/// packs of a store of 10 packs' room lose one pack, the oldest.
#[tokio::test]
async fn a_store_held_at_exactly_ninety_percent_is_evicted_to_eighty() {
    let rig = Rig::new().await;
    let packs = fill(&rig, 9).await;
    let each = packs[0].size;
    age(&rig);

    let round = evict(&rig, 10 * each).await;

    let want = PackEvictRound {
        led: true,
        held: 9 * each,
        objects: 1,
        bytes: each,
        finished: 0,
        short: 0,
    };
    assert_eq!(round, want);
    let gone = missing(&rig, &digests(&packs)).await.expect("asked");
    assert_eq!(gone, vec![packs[0].digest]);
}

/// Asserts that a store holding one byte under 90% of its size evicts nothing: the round
/// measures what it holds and leaves every pack, row and object.
#[tokio::test]
async fn a_store_one_byte_under_ninety_percent_evicts_nothing() {
    let rig = Rig::new().await;
    let packs = fill(&rig, 9).await;
    let each = packs[0].size;
    age(&rig);

    let round = evict(&rig, 10 * each + 1).await;

    let want = PackEvictRound {
        led: true,
        held: 9 * each,
        ..PackEvictRound::default()
    };
    assert_eq!(round, want);
    assert!(
        missing(&rig, &digests(&packs))
            .await
            .expect("asked")
            .is_empty()
    );
    assert_eq!(rig.store.keys().await.len(), 9);
}

/// Asserts that a pack used within the spare is never evicted, even when that leaves the target
/// unmet: of two packs in a store of one pack's room, only the old one is evicted, and the round
/// says how many bytes it still needed to free.
#[tokio::test]
async fn a_pack_used_within_the_spare_is_never_evicted_and_the_shortfall_is_reported() {
    let rig = Rig::new().await;
    let old = pack_up(&rig, 0).await;
    rig.wait(EVICT_SPARE + HOUR);
    let recent = pack_up(&rig, 1).await;
    let each = old.size;
    assert_eq!(recent.size, each);

    let round = evict(&rig, each).await;

    let target = each * 80 / 100;
    let want = PackEvictRound {
        led: true,
        held: 2 * each,
        objects: 1,
        bytes: each,
        finished: 0,
        short: each - target,
    };
    assert_eq!(round, want);
    let gone = missing(&rig, &[old.digest, recent.digest]).await;
    assert_eq!(gone.expect("asked"), vec![old.digest]);
    assert!(rig.store.held(&recent.key).await.is_some());
    assert!(rig.store.held(&old.key).await.is_none());
}

/// Asserts the boundary of the spare: a pack used one second less than the spare ago is kept
/// (its whole size is the shortfall), and the same pack, used exactly the spare ago, is evicted.
#[tokio::test]
async fn a_pack_used_exactly_the_spare_ago_is_evicted_and_one_second_less_is_not() {
    let rig = Rig::new().await;
    rig.wait(HOUR);
    let only = pack_up(&rig, 0).await;
    let each = only.size;
    rig.wait(EVICT_SPARE - Duration::from_secs(1));

    let kept = evict(&rig, each).await;

    let want = PackEvictRound {
        led: true,
        held: each,
        short: each - each * 80 / 100,
        ..PackEvictRound::default()
    };
    assert_eq!(kept, want);
    assert!(rig.store.held(&only.key).await.is_some());

    rig.wait(Duration::from_secs(1));
    let evicted = evict(&rig, each).await;

    let want = PackEvictRound {
        led: true,
        held: each,
        objects: 1,
        bytes: each,
        ..PackEvictRound::default()
    };
    assert_eq!(evicted, want);
    assert!(rig.store.held(&only.key).await.is_none());
}

/// Asserts that a follower evicts nothing: with `leading` false the round is the empty round
/// (`led` false), and every row and object is as it was.
#[tokio::test]
async fn a_follower_evicts_nothing_and_says_it_did_not_lead() {
    let rig = Rig::new().await;
    let packs = fill(&rig, 10).await;
    let each = packs[0].size;
    age(&rig);

    let (round, ended) = try_evict(&rig, 11 * each, &|| false).await;

    ended.expect("a round");
    assert_eq!(round, PackEvictRound::default());
    assert!(
        missing(&rig, &digests(&packs))
            .await
            .expect("asked")
            .is_empty()
    );
    assert_eq!(rig.store.keys().await.len(), 10);
}

/// Asserts that a leader that loses the lead after the round began evicts nothing from its first
/// page: it is asked again before each page, and the packs stay.
#[tokio::test]
async fn a_leader_that_loses_the_lead_before_its_first_page_evicts_nothing() {
    let rig = Rig::new().await;
    let packs = fill(&rig, 10).await;
    let each = packs[0].size;
    age(&rig);
    let asked = AtomicUsize::new(0);
    let first_only = || asked.fetch_add(1, SeqCst) == 0;

    let (round, ended) = try_evict(&rig, 11 * each, &first_only).await;

    ended.expect("a round");
    assert_eq!((round.objects, round.bytes), (0, 0));
    assert!(
        asked.load(SeqCst) >= 2,
        "the evictor did not ask again before the page"
    );
    assert!(
        missing(&rig, &digests(&packs))
            .await
            .expect("asked")
            .is_empty()
    );
    assert_eq!(rig.store.keys().await.len(), 10);
}

/// Asserts that the rows go before the object: in a store of 10 packs' room holding 9, one pack
/// is to go; with the store failing every call, the round fails with the delete of the first pack (`EvictError::Delete`) after its rows were forgotten
/// (a client is told its blob is missing, the second pack's is not) while its object is still in
/// the store; once the store answers, the next round finishes that delete (`finished` 1), and the
/// object is gone.
#[tokio::test]
async fn the_rows_go_before_the_object_and_the_next_round_finishes_a_failed_delete() {
    let rig = Rig::unretried().await;
    let packs = fill(&rig, 9).await;
    let each = packs[0].size;
    let all = digests(&packs);
    age(&rig);
    rig.store.fail_over_for(HOUR);

    let (round, refused) = try_evict(&rig, 10 * each, &|| true).await;

    let measured = PackEvictRound {
        led: true,
        held: 9 * each,
        ..PackEvictRound::default()
    };
    assert_eq!(
        round, measured,
        "the round counted a delete though the store failed every call"
    );
    match refused.expect_err("the store failed") {
        EvictError::Delete { key, .. } => assert_eq!(key, packs[0].key),
        other => panic!("not a refused delete: {other}"),
    }
    let gone = missing(&rig, &all).await.expect("asked");
    assert_eq!(gone, vec![all[0]]);
    assert!(rig.store.held(&packs[0].key).await.is_some());
    assert_eq!(
        held(&rig).bytes,
        9 * each,
        "the bytes of the pack whose delete failed were no longer counted"
    );
    let waiting = rig.index.inner.evicting(10).expect("listed");
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].key, packs[0].key);

    rig.store.fail_over_for(Duration::ZERO);
    let round = evict(&rig, 10 * each).await;

    let want = PackEvictRound {
        led: true,
        held: 8 * each,
        finished: 1,
        ..PackEvictRound::default()
    };
    assert_eq!(round, want);
    assert!(rig.store.held(&packs[0].key).await.is_none());
    assert!(rig.store.held(&packs[1].key).await.is_some());
    assert!(rig.index.inner.evicting(10).expect("listed").is_empty());
}

/// Asserts that a crash between the forget and the delete is finished by the next round, even
/// when the store is not under pressure: a pack whose rows were forgotten by a round that died
/// (its object still in the store, its bytes still counted) has its object deleted by the next
/// round, which reports `finished` 1 and a smaller held.
#[tokio::test]
async fn a_round_that_died_after_forgetting_is_finished_by_the_next() {
    let rig = Rig::new().await;
    let packs = fill(&rig, 10).await;
    let each = packs[0].size;
    age(&rig);
    let forgot = rig.index.evict_pack(&packs[0].key, EVICT_SPARE);
    assert_eq!(forgot.expect("forgotten"), Evicted::Forgotten { rows: 1 });
    assert!(rig.store.held(&packs[0].key).await.is_some());
    assert_eq!(held(&rig).bytes, 10 * each);
    let gone = missing(&rig, &digests(&packs)).await.expect("asked");
    assert_eq!(gone, vec![packs[0].digest]);

    let round = evict(&rig, 100 * each).await;

    let want = PackEvictRound {
        led: true,
        held: 9 * each,
        finished: 1,
        ..PackEvictRound::default()
    };
    assert_eq!(round, want);
    assert!(rig.store.held(&packs[0].key).await.is_none());
    let objects = held(&rig);
    assert_eq!(
        objects,
        Held {
            objects: 9,
            bytes: 9 * each
        }
    );
    assert!(rig.index.inner.evicting(10).expect("listed").is_empty());
}

/// Asserts that a build whose cached output was evicted runs again and succeeds: the action
/// result is a hit while its output is held; after the output's pack is evicted (the pack of the
/// action's own blobs, used since, stays) the lookup is a miss (NOT_FOUND) and an Execute of the
/// action is queued, not refused; once the client uploads the output again the action result is
/// written again and the lookup is a hit again.
#[tokio::test]
async fn an_action_whose_cached_output_was_evicted_runs_again_and_is_cached_again() {
    let rig = Rig::new().await;
    let (tree, action) = action_tree("evicted");
    let output = blob_len(100, 11);
    let first = pack_up_blob(&rig, &output).await;
    rig.wait(MINUTE);
    upload(&rig, &tree).await;
    rig.stored
        .put_action_result(&action, &names(&output.0))
        .await
        .expect("written");
    let hit = get(&rig, &action).await.expect("a hit");
    assert_eq!(hit.output_files[0].path, "out");
    age(&rig);
    let tree_digests: Vec<Digest> = tree.iter().map(|(d, _)| *d).collect();
    let used = missing(&rig, &tree_digests).await.expect("asked");
    assert!(used.is_empty(), "the action's blobs were missing: {used:?}");
    let size = held(&rig).bytes;

    let round = evict(&rig, size).await;

    assert_eq!((round.led, round.objects, round.bytes), (true, 1, first));
    let miss = get(&rig, &action).await.expect_err("a miss");
    assert_eq!(miss.code(), Code::NotFound);
    let (service, queue) = service(&rig);
    assert_eq!(execute(&service, &action).await, Code::Ok);
    assert_eq!(queue.submitted.lock().expect("lock").len(), 1);

    upload(&rig, std::slice::from_ref(&output)).await;
    rig.stored
        .put_action_result(&action, &names(&output.0))
        .await
        .expect("written again");
    let again = get(&rig, &action).await.expect("a hit again");
    assert_eq!(again.output_files[0].path, "out");
    let held_again = missing(&rig, &[output.0]).await.expect("asked");
    assert!(held_again.is_empty());
}

/// Uploads `blob` as one client upload; the length of the pack it made.
async fn pack_up_blob(rig: &Rig, blob: &(Digest, Bytes)) -> u64 {
    upload(rig, std::slice::from_ref(blob)).await;
    let location = rig.index.where_is(&[blob.0]).remove(0).expect("recorded");
    let info = rig.index.inner.pack(&location.pack_key).expect("asked");
    info.expect("recorded").size
}

/// Asserts that a tree list recorded through `hold_tree`, once the packs hold tree lists
/// (`Packs::hold_trees`, which the evictor's start calls), is counted, ranked and evicted like a
/// pack: it is listed as a tree of its length, counted in what the index holds, and, being the
/// least recently used, evicted with both its object (`cas/l/<id>`) and its sidecar
/// (`cas/l2/<id>`) deleted, while the pack used since stays.
#[tokio::test]
async fn a_tree_list_is_counted_and_evicted_with_its_sidecar() {
    let rig = Rig::new().await;
    let id = blob_len(10, 3).0.hash_hex();
    let (list, sidecar) = (format!("cas/l/{id}"), format!("cas/l2/{id}"));
    rig.store.seed(&list, &[7; 300]).await;
    rig.store.seed(&sidecar, b"its sidecar").await;
    let key = ObjectKey::new(&list).expect("a key");
    rig.stored.packs().hold_trees();
    rig.stored.packs().hold_tree(&key, 300).await;
    rig.wait(MINUTE);
    let pack = pack_up(&rig, 0).await;
    assert_eq!(
        held(&rig),
        Held {
            objects: 2,
            bytes: pack.size + 300
        }
    );
    let cold = rig.index.inner.coldest(Duration::ZERO, true, 10);
    let cold = cold.expect("listed");
    let tree = cold.iter().find(|c| c.key == list).expect("the list");
    assert_eq!((tree.tree, tree.size), (true, 300));
    let packed = cold.iter().find(|c| c.key == pack.key).expect("the pack");
    assert!(!packed.tree);
    age(&rig);
    let used = missing(&rig, &[pack.digest]).await.expect("asked");
    assert!(used.is_empty());

    // The store's size is what is held over 90%, rounded down, so what is held is at least 90%
    // of it and the round evicts; the need down to 80% is about a ninth of what is held, which
    // the 300 bytes of the list cover.
    let round = evict(&rig, (pack.size + 300) * 10 / 9).await;

    let want = PackEvictRound {
        led: true,
        held: pack.size + 300,
        objects: 1,
        bytes: 300,
        finished: 0,
        short: 0,
    };
    assert_eq!(round, want);
    let keys = rig.store.keys().await;
    assert!(!keys.contains(&list), "{keys:?}");
    assert!(!keys.contains(&sidecar), "{keys:?}");
    assert!(keys.contains(&pack.key), "{keys:?}");
    let objects = held(&rig);
    assert_eq!(
        objects,
        Held {
            objects: 1,
            bytes: pack.size
        }
    );
}

/// Asserts that packs that do not hold tree lists (no evictor) record none: a stored list's
/// `hold_tree` leaves the index as it was, so the collector of tree lists, which keeps a list the
/// index records, still deletes it once it is old.
#[tokio::test]
async fn packs_without_an_evictor_record_no_tree_list() {
    let rig = Rig::new().await;
    let id = blob_len(11, 3).0.hash_hex();
    let list = format!("cas/l/{id}");
    rig.store.seed(&list, &[7; 300]).await;
    let key = ObjectKey::new(&list).expect("a key");

    rig.stored.packs().hold_tree(&key, 300).await;

    assert_eq!(rig.index.inner.pack(&list), Ok(None));
    assert_eq!(held(&rig), Held::default());
}

/// Asserts that a write the store refused for want of room wakes the evictor: with the store's
/// next write answered 507, an upload makes one refusal, counted in `refused_full` and ready on
/// `full()` exactly once.
#[tokio::test]
async fn a_write_refused_for_want_of_room_wakes_the_evictor() {
    let rig = Rig::new().await;
    let waits = rig.stored.packs().store_waits();
    assert_eq!(waits.refused_full(), 0);
    assert_eq!(waits.full().now_or_never(), None);
    rig.store.reject_puts_with(1, 507);
    let (digest, bytes) = blob_len(200, 1);

    // The pack may be written again under its next key, so the upload's own answer is not what
    // this asserts.
    let _answered = update(&rig, vec![item(&digest, &bytes)]).await;

    assert_eq!(waits.refused_full(), 1);
    assert_eq!(waits.full().now_or_never(), Some(()));
    assert_eq!(waits.full().now_or_never(), None);
}

/// Asserts that a round that ends on a refused delete still counts the deletes that succeeded:
/// in a store of 10 packs' room holding 10, the two oldest are to go; the store refuses the
/// delete of the second, so the round ends with that refusal (`EvictError::Delete` naming it)
/// and counts the first, which it deleted, as evicted; the second's note waits for the next
/// round.
#[tokio::test]
async fn a_round_that_ends_on_a_refused_delete_counts_the_deletes_that_succeeded() {
    let rig = Rig::unretried().await;
    let packs = fill(&rig, 10).await;
    let each = packs[0].size;
    age(&rig);
    rig.store.fail_delete_of(&packs[1].key);

    let (round, ended) = try_evict(&rig, 10 * each, &|| true).await;

    match ended.expect_err("a delete was refused") {
        EvictError::Delete { key, .. } => assert_eq!(key, packs[1].key),
        other => panic!("not a refused delete: {other}"),
    }
    let want = PackEvictRound {
        led: true,
        held: 10 * each,
        objects: 1,
        bytes: each,
        ..PackEvictRound::default()
    };
    assert_eq!(round, want);
    assert!(rig.store.held(&packs[0].key).await.is_none());
    assert!(rig.store.held(&packs[1].key).await.is_some());
    assert_eq!(waiting(&rig), [packs[1].key.clone()]);
}

/// Asserts that the deletes an earlier round left are counted one by one: of two notes whose
/// objects are still in the store, the store refuses the delete of the second; the round ends
/// with that refusal, counts the first as finished, and leaves the second's note.
#[tokio::test]
async fn finishing_the_notes_counts_those_deleted_before_a_refusal() {
    let rig = Rig::unretried().await;
    let packs = fill(&rig, 2).await;
    age(&rig);
    for pack in &packs {
        let forgot = rig.index.evict_pack(&pack.key, EVICT_SPARE);
        assert_eq!(forgot.expect("forgotten"), Evicted::Forgotten { rows: 1 });
    }
    rig.store.fail_delete_of(&packs[1].key);

    let (round, ended) = try_evict(&rig, 100 * packs[0].size, &|| true).await;

    match ended.expect_err("a delete was refused") {
        EvictError::Delete { key, .. } => assert_eq!(key, packs[1].key),
        other => panic!("not a refused delete: {other}"),
    }
    let want = PackEvictRound {
        led: true,
        finished: 1,
        ..PackEvictRound::default()
    };
    assert_eq!(round, want);
    assert!(rig.store.held(&packs[0].key).await.is_none());
    assert_eq!(waiting(&rig), [packs[1].key.clone()]);
}

/// Asserts that a sidecar the store does not delete does not fail the round: the tree list is
/// evicted and counted and its note removed, and the sidecar is left in the store.
#[tokio::test]
async fn a_sidecar_the_store_does_not_delete_is_left_and_the_list_is_evicted() {
    let rig = Rig::unretried().await;
    let id = blob_len(12, 3).0.hash_hex();
    let (list, sidecar) = (format!("cas/l/{id}"), format!("cas/l2/{id}"));
    rig.store.seed(&list, &[7; 300]).await;
    rig.store.seed(&sidecar, b"its sidecar").await;
    rig.stored.packs().hold_trees();
    let key = ObjectKey::new(&list).expect("a key");
    rig.stored.packs().hold_tree(&key, 300).await;
    age(&rig);
    rig.store.fail_delete_of(&sidecar);

    let round = evict(&rig, 300).await;

    let want = PackEvictRound {
        led: true,
        held: 300,
        objects: 1,
        bytes: 300,
        ..PackEvictRound::default()
    };
    assert_eq!(round, want);
    assert_eq!(rig.store.keys().await, [sidecar]);
    assert!(waiting(&rig).is_empty());
    assert_eq!(held(&rig), Held::default());
}

/// Asserts that a tree list the index fails to record is left unrecorded and its write goes on:
/// with one record failing, the list is not in the index; the next record of it is.
#[tokio::test]
async fn a_tree_list_the_index_fails_to_record_is_not_counted_and_the_next_record_is() {
    let rig = Rig::new().await;
    let list = format!("cas/l/{}", blob_len(13, 3).0.hash_hex());
    let key = ObjectKey::new(&list).expect("a key");
    rig.stored.packs().hold_trees();
    rig.index.fail_record(1);

    rig.stored.packs().hold_tree(&key, 300).await;

    assert_eq!(rig.index.inner.pack(&list), Ok(None));
    rig.stored.packs().hold_tree(&key, 300).await;
    let recorded = rig.index.inner.pack(&list).map(|p| p.map(|p| p.size));
    assert_eq!(recorded, Ok(Some(300)));
}

/// Asserts that an object the index records under a key no object can have (a `..` segment;
/// the index takes any text) is forgotten with no delete: the round evicts and counts it, and
/// leaves no note that every later round would fail on.
#[tokio::test]
async fn a_key_no_object_can_have_is_forgotten_without_a_delete() {
    let rig = Rig::new().await;
    let odd = NewPack {
        key: "cas/f/w/../1".to_owned(),
        writer: "w".to_owned(),
        size: 100,
        blobs: Vec::new(),
    };
    rig.index.inner.record_pack(&odd).expect("recorded");
    age(&rig);

    let round = evict(&rig, 100).await;

    let want = PackEvictRound {
        led: true,
        held: 100,
        objects: 1,
        bytes: 100,
        ..PackEvictRound::default()
    };
    assert_eq!(round, want);
    assert!(waiting(&rig).is_empty());
    assert_eq!(held(&rig), Held::default());
}

/// Asserts that a pack found used between the listing and its eviction (`Evicted::Used`) is
/// passed over, not counted and not deleted by that eviction, and the round goes on: in a store
/// of 10 packs' room holding 10, the two oldest are to go; one of the first page's two
/// evictions answers `Used`, so the round lists again and evicts the pack that answer kept,
/// two objects in all, and the third pack stays.
#[tokio::test]
async fn a_pack_used_before_its_eviction_is_passed_over_and_the_round_goes_on() {
    let rig = Rig::new().await;
    let packs = fill(&rig, 10).await;
    let each = packs[0].size;
    age(&rig);
    rig.index.use_before_evict(1);

    let round = evict(&rig, 10 * each).await;

    let want = PackEvictRound {
        led: true,
        held: 10 * each,
        objects: 2,
        bytes: 2 * each,
        ..PackEvictRound::default()
    };
    assert_eq!(round, want);
    assert!(rig.store.held(&packs[0].key).await.is_none());
    assert!(rig.store.held(&packs[1].key).await.is_none());
    assert!(rig.store.held(&packs[2].key).await.is_some());
}

/// The keys whose eviction is noted and not finished.
fn waiting(rig: &Rig) -> Vec<String> {
    let notes = rig.index.inner.evicting(10).expect("listed");
    notes.into_iter().map(|note| note.key).collect()
}
