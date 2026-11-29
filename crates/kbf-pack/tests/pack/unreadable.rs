//! A pack whose bytes the store refuses with a 5xx while it keeps the object: a store can keep an
//! object's entry and lose the bytes under it, and then it lists the object at its length and
//! answers every read of it 503, for good. The reader tells its loss guard of such a read as of
//! an absence; a second look, some time later, reads the bytes again and has the index forget
//! the pack only if the store still does not give them (and answers the object's length, or
//! says it does not have it), and only a pack old enough. The blob is then missing and a client
//! uploads it again; until then each read of it fails that blob alone. Time is the rig's manual
//! clock, which the index and the loss guard read.

use std::sync::Arc;
use std::time::Duration;

use kbf_objstore::{ObjectStore, ObjectStoreError};
use kbf_pack::{
    CONFIRM_AFTER, Fetch, LossGuard, LossRules, MIN_AGE, PackerConfig, ReaderConfig, is_unreadable,
};
use kbf_pack_index::PackIndex;

use crate::reader::{found, packed};
use crate::support::{Rig, blob, digests, filler, keys, limits, pack_all, pack_key};

/// A blob of a pack forgotten.
const FORGOTTEN: Fetch = Fetch::Lost { forgotten: true };

const MICRO: Duration = Duration::from_micros(1);

/// The answer for a blob of the first pack while the store refuses its bytes.
fn refused() -> Fetch {
    Fetch::Unreadable(format!(
        "reading pack {}: store answered 503 SlowDown: injected",
        pack_key(0)
    ))
}

/// Asserts the loop of a pack whose bytes the store refuses for good while it answers the
/// object's length: the first read fails the blob, asks no length and forgets nothing, and the
/// index still says the blob is held; a read just short of [`CONFIRM_AFTER`] later is the same;
/// the read at [`CONFIRM_AFTER`] reads the bytes again, asks the length once, and has the index
/// forget the pack: the blob is reported missing, the pack's row is gone, and the next read finds
/// no row; the blob packed again, as a client's upload packs it, is found.
#[tokio::test]
async fn a_pack_whose_bytes_the_store_keeps_refusing_is_forgotten_after_a_second_look() {
    let lost = blob("a blob whose bytes the store lost under its entry");
    let rig = packed(std::slice::from_ref(&lost)).await;
    rig.wait(MIN_AGE);
    rig.store.refuse_reads_of(&pack_key(0), u32::MAX);
    let reader = rig.reader(None, ReaderConfig::default());
    let asked = [lost.digest];

    let first = reader.read(&asked).await.unwrap();
    let believed = rig.index.find_missing(&asked).unwrap();
    rig.wait(CONFIRM_AFTER - MICRO);
    let too_soon = reader.read(&asked).await.unwrap();
    let unasked = rig.store.lens();
    let reads_before = rig.store.ranges().len();
    rig.wait(MICRO);
    let confirmed = reader.read(&asked).await.unwrap();

    assert_eq!(first, [refused()]);
    assert!(believed.is_empty(), "{believed:?}");
    assert_eq!(too_soon, [refused()]);
    assert!(unasked.is_empty(), "{unasked:?}");
    assert_eq!(confirmed, [FORGOTTEN]);
    assert_eq!(
        rig.store.ranges().len(),
        reads_before + 2,
        "a read and its second look"
    );
    assert_eq!(rig.store.lens(), [pack_key(0)]);
    assert_eq!(rig.index.find_missing(&asked).unwrap(), asked);
    assert!(rig.index.pack(&pack_key(0)).unwrap().is_none());
    assert_eq!(reader.read(&asked).await.unwrap(), [Fetch::Missing]);

    let packer = rig.packer(PackerConfig::default());
    pack_all(&packer, std::slice::from_ref(&lost)).await;
    assert_eq!(reader.read(&asked).await.unwrap(), [found(&lost)]);
}

/// Asserts that a pack the store refuses and then gives is kept: the second look reads the
/// bytes, asks no length and forgets nothing, the blob is served and stays held, and what was
/// noted is cleared, so the next refusal, [`CONFIRM_AFTER`] later, is a first look again (one
/// read, no second look).
#[tokio::test]
async fn a_refused_pack_the_store_gives_at_the_second_look_is_kept() {
    let held = blob("a blob the store refused for a while");
    let rig = packed(std::slice::from_ref(&held)).await;
    rig.wait(MIN_AGE);
    let reader = rig.reader(None, ReaderConfig::default());
    let asked = [held.digest];

    rig.store.refuse_reads_of(&pack_key(0), 1);
    let first = reader.read(&asked).await.unwrap();
    rig.wait(CONFIRM_AFTER);
    rig.store.refuse_reads_of(&pack_key(0), 1);
    let looked = reader.read(&asked).await.unwrap();
    let served = reader.read(&asked).await.unwrap();
    rig.wait(CONFIRM_AFTER);
    rig.store.refuse_reads_of(&pack_key(0), 1);
    let reads_before = rig.store.ranges().len();
    let anew = reader.read(&asked).await.unwrap();

    assert_eq!(first, [refused()]);
    assert_eq!(looked, [refused()]);
    assert_eq!(served, [found(&held)]);
    assert_eq!(anew, [refused()]);
    assert_eq!(
        rig.store.ranges().len(),
        reads_before + 1,
        "a first look only"
    );
    assert!(rig.store.lens().is_empty(), "{:?}", rig.store.lens());
    assert!(rig.index.find_missing(&asked).unwrap().is_empty());
    assert!(rig.index.pack(&pack_key(0)).unwrap().is_some());
}

/// Asserts that a second look that gets no answer forgets nothing and keeps what was noted: the
/// length answered 503 after the bytes were refused again, and the read of the bytes again cut by
/// a reset connection, each fail the blob and keep its row; the next read the store answers, its
/// bytes refused and its length given, has the index forget the pack.
#[tokio::test]
async fn a_refused_pack_whose_second_look_gets_no_answer_is_kept() {
    let lost = blob("a blob whose bytes the store lost under its entry");
    let rig = packed(std::slice::from_ref(&lost)).await;
    rig.wait(MIN_AGE);
    let reader = rig.reader(None, ReaderConfig::default());
    let asked = [lost.digest];
    rig.store.refuse_reads_of(&pack_key(0), u32::MAX);
    reader.read(&asked).await.unwrap();
    rig.wait(CONFIRM_AFTER);

    rig.store.fail_lens(1);
    let length_failed = reader.read(&asked).await.unwrap();
    rig.store.refuse_reads_of(&pack_key(0), 1);
    rig.store.reset_gets(1);
    let read_cut = reader.read(&asked).await.unwrap();
    let kept = rig.index.find_missing(&asked).unwrap();
    rig.store.refuse_reads_of(&pack_key(0), u32::MAX);
    let confirmed = reader.read(&asked).await.unwrap();

    assert_eq!(length_failed, [refused()]);
    assert_eq!(read_cut, [refused()]);
    assert!(kept.is_empty(), "{kept:?}");
    assert_eq!(confirmed, [FORGOTTEN]);
    assert_eq!(rig.store.lens(), [pack_key(0), pack_key(0)]);
}

/// Asserts that a pack the store refuses and no longer has is forgotten by the second look's read
/// of the bytes alone, which the store answers "not found", with no length asked.
#[tokio::test]
async fn a_refused_pack_the_store_no_longer_has_is_forgotten() {
    let gone = blob("a blob whose pack was deleted");
    let rig = packed(std::slice::from_ref(&gone)).await;
    rig.store.delete(&keys().key(0)).await.unwrap();
    rig.wait(MIN_AGE);
    let reader = rig.reader(None, ReaderConfig::default());
    let asked = [gone.digest];

    rig.store.refuse_reads_of(&pack_key(0), 1);
    let first = reader.read(&asked).await.unwrap();
    rig.wait(CONFIRM_AFTER);
    rig.store.refuse_reads_of(&pack_key(0), 1);
    let confirmed = reader.read(&asked).await.unwrap();

    assert_eq!(first, [refused()]);
    assert_eq!(confirmed, [FORGOTTEN]);
    assert!(rig.store.lens().is_empty(), "{:?}", rig.store.lens());
    assert_eq!(rig.index.find_missing(&asked).unwrap(), asked);
}

/// Asserts that a pack younger than [`MIN_AGE`] is never forgotten, its bytes refused and its
/// loss confirmed: the blob fails and stays held.
#[tokio::test]
async fn a_young_refused_pack_is_never_forgotten() {
    let young = blob("a blob packed a moment ago");
    let rig = packed(std::slice::from_ref(&young)).await;
    rig.store.refuse_reads_of(&pack_key(0), u32::MAX);
    let reader = rig.reader(None, ReaderConfig::default());
    let asked = [young.digest];

    reader.read(&asked).await.unwrap();
    rig.wait(CONFIRM_AFTER);
    let confirmed = reader.read(&asked).await.unwrap();

    assert_eq!(confirmed, [refused()]);
    assert_eq!(rig.store.lens(), [pack_key(0)]);
    assert!(rig.index.find_missing(&asked).unwrap().is_empty());
    assert!(rig.index.pack(&pack_key(0)).unwrap().is_some());
}

/// Asserts that a read whose caller stops waiting for it (an input walk cut at its deadline)
/// still ends and tells the guard: the caller's task is cancelled while the store holds the read
/// of a refused pack, the read is let go afterwards and the guard counts it, and the read
/// [`CONFIRM_AFTER`] later is the second look, which has the index forget the pack. A read that
/// ended with its caller would leave that later read a first look.
#[tokio::test]
async fn a_read_its_caller_stops_waiting_for_still_tells_the_guard() {
    let lost = blob("a blob whose bytes the store lost under its entry");
    let rig = packed(std::slice::from_ref(&lost)).await;
    rig.wait(MIN_AGE);
    rig.store.refuse_reads_of(&pack_key(0), u32::MAX);
    let guard = Arc::new(LossGuard::new(LossRules::default(), rig.loss_clock()));
    let index: Arc<dyn PackIndex> = rig.index.clone();
    let config = ReaderConfig::default();
    let reader = kbf_pack::Reader::new(Arc::clone(&rig.store), index, None, config);
    let reader = Arc::new(reader.with_loss_guard(Arc::clone(&guard)));
    let asked = [lost.digest];
    let (begun, release) = rig.store.hold_read_of(&pack_key(0));

    let caller = Arc::clone(&reader);
    let reading = tokio::spawn(async move { caller.read(&asked).await });
    begun.await.unwrap();
    reading.abort();
    let stopped = reading.await.unwrap_err();
    let told_before = guard.found();
    release.send(()).unwrap();
    // The read goes on on its own task: let it run until the guard counts it, a bounded number
    // of turns, so that a read that ended with its caller fails here rather than hangs.
    for _ in 0..10_000 {
        if guard.found() != told_before {
            break;
        }
        tokio::task::yield_now().await;
    }
    let told_after = guard.found();
    rig.wait(CONFIRM_AFTER);
    let confirmed = reader.read(&asked).await.unwrap();

    assert!(stopped.is_cancelled(), "{stopped}");
    assert_eq!(told_before, 0);
    assert_eq!(told_after, 1, "the read the caller left told the guard");
    assert_eq!(confirmed, [FORGOTTEN]);
    assert_eq!(rig.index.find_missing(&asked).unwrap(), asked);
}

/// Asserts that a pack refused in one span of a read and read whole in a later span keeps what
/// the guard noted of it: with one request at a time, the first span (the first blob) is refused
/// and the second (a blob past the gap) is served, and the read [`CONFIRM_AFTER`] later of the
/// first blob, refused again, is the second look and has the index forget the pack.
#[tokio::test]
async fn a_pack_refused_in_one_span_and_read_in_another_keeps_its_note() {
    let first = blob("a blob at the start of the pack");
    let between = filler(70_000, 7);
    let last = blob("a blob past the gap");
    let rig = packed(&[first.clone(), between, last.clone()]).await;
    rig.wait(MIN_AGE);
    let one_at_a_time = ReaderConfig {
        concurrency: 1,
        ..ReaderConfig::default()
    };
    let reader = rig.reader(None, one_at_a_time);

    rig.store.refuse_reads_of(&pack_key(0), 1);
    let split = reader.read(&[first.digest, last.digest]).await.unwrap();
    rig.wait(CONFIRM_AFTER);
    rig.store.refuse_reads_of(&pack_key(0), u32::MAX);
    let confirmed = reader.read(&[first.digest]).await.unwrap();

    assert_eq!(split, [refused(), found(&last)]);
    assert_eq!(
        rig.store.ranges().len(),
        4,
        "two spans, then a read and its second look"
    );
    assert_eq!(confirmed, [FORGOTTEN]);
}

/// Asserts that a refusal of a pack's bytes that is not a server error (a 403) is no look: the
/// blob fails with the store's answer, and a read [`CONFIRM_AFTER`] later, refused the same way,
/// reads the bytes once and asks no length (no second look), and the row stays.
#[tokio::test]
async fn a_refusal_that_is_not_a_server_error_is_no_look() {
    let denied = blob("a blob whose pack the store denies");
    let rig = packed(std::slice::from_ref(&denied)).await;
    rig.wait(MIN_AGE);
    rig.store.refuse_reads_with(&pack_key(0), u32::MAX, 403);
    let reader = rig.reader(None, ReaderConfig::default());
    let asked = [denied.digest];
    let answer = Fetch::Unreadable(format!(
        "reading pack {}: store answered 403 AccessDenied: injected",
        pack_key(0)
    ));

    let first = reader.read(&asked).await.unwrap();
    rig.wait(CONFIRM_AFTER);
    let later = reader.read(&asked).await.unwrap();

    assert_eq!(first, [answer.clone()]);
    assert_eq!(later, [answer]);
    assert_eq!(rig.store.ranges().len(), 2, "one read each, no second look");
    assert!(rig.store.lens().is_empty(), "{:?}", rig.store.lens());
    assert!(rig.index.find_missing(&asked).unwrap().is_empty());
}

/// Asserts which answers of the store are a refusal of its bytes: every 5xx, and nothing else
/// (a 4xx, a status past 599, an absence, a request that got no answer).
#[test]
fn only_a_server_error_is_a_refusal() {
    let service = |status: u16| ObjectStoreError::Service {
        status,
        code: "Code".to_owned(),
        message: "injected".to_owned(),
    };
    let key = kbf_objstore::ObjectKey::new("cas/x/pack").unwrap();
    let reset = std::io::Error::from(std::io::ErrorKind::ConnectionReset);

    for status in [500, 502, 503, 599] {
        assert!(is_unreadable(&service(status)), "{status}");
    }
    for status in [400, 403, 404, 499, 600] {
        assert!(!is_unreadable(&service(status)), "{status}");
    }
    assert!(!is_unreadable(&ObjectStoreError::NotFound(key)));
    assert!(!is_unreadable(&ObjectStoreError::Transport(Arc::new(
        reset
    ))));
}

/// Asserts that a refusal fails every blob of the refused span, and every refused pack of a call
/// on its own: two blobs that lie together in one refused pack and one blob of a second refused
/// pack all fail, each with its own pack's key; [`CONFIRM_AFTER`] later all three are lost with
/// their packs forgotten and reported missing.
#[tokio::test]
async fn every_blob_of_refused_packs_fails_and_is_lost_with_its_pack() {
    let blobs = [blob("alpha"), blob("bravo"), blob("charlie")];
    let rig = Rig::new();
    pack_all(&rig.packer(limits(1 << 20, 2)), &blobs).await;
    rig.wait(MIN_AGE);
    rig.store.refuse_reads_of(&pack_key(0), u32::MAX);
    rig.store.refuse_reads_of(&pack_key(1), u32::MAX);
    let reader = rig.reader(None, ReaderConfig::default());
    let asked = digests(&blobs);
    let second_pack = Fetch::Unreadable(format!(
        "reading pack {}: store answered 503 SlowDown: injected",
        pack_key(1)
    ));

    let first = reader.read(&asked).await.unwrap();
    rig.wait(CONFIRM_AFTER);
    let confirmed = reader.read(&asked).await.unwrap();

    assert_eq!(first, [refused(), refused(), second_pack]);
    assert_eq!(confirmed, [FORGOTTEN, FORGOTTEN, FORGOTTEN]);
    assert_eq!(rig.index.find_missing(&asked).unwrap(), asked);
}

/// Asserts that two spans of one refused pack, read together, are lost together once confirmed:
/// whichever span's second look forgets the pack, the other blob is lost with it, not answered
/// as unreadable.
#[tokio::test]
async fn two_spans_of_one_refused_pack_are_lost_together() {
    let first = blob("a blob at the start of the pack");
    let last = blob("a blob past the gap");
    let rig = packed(&[first.clone(), filler(70_000, 7), last.clone()]).await;
    rig.wait(MIN_AGE);
    rig.store.refuse_reads_of(&pack_key(0), u32::MAX);
    let reader = rig.reader(None, ReaderConfig::default());
    let asked = [first.digest, last.digest];

    let noted = reader.read(&asked).await.unwrap();
    rig.wait(CONFIRM_AFTER);
    let confirmed = reader.read(&asked).await.unwrap();

    assert_eq!(noted, [refused(), refused()]);
    assert_eq!(confirmed, [FORGOTTEN, FORGOTTEN]);
    assert!(rig.index.pack(&pack_key(0)).unwrap().is_none());
}

/// Asserts that a refusal noted of a pack is not cleared by a later read that gets other bytes of
/// it (a store that lost one part of an object): the first blob is refused, the blob past the gap
/// is then served by a read of its own, and the read [`CONFIRM_AFTER`] after the refusal, refused
/// again, is the second look and has the index forget the pack.
#[tokio::test]
async fn a_refusal_is_not_cleared_by_a_read_of_other_bytes_of_the_pack() {
    let first = blob("a blob in the part the store lost");
    let last = blob("a blob in a part the store keeps");
    let rig = packed(&[first.clone(), filler(70_000, 7), last.clone()]).await;
    rig.wait(MIN_AGE);
    let reader = rig.reader(None, ReaderConfig::default());

    rig.store.refuse_reads_of(&pack_key(0), 1);
    let refused_first = reader.read(&[first.digest]).await.unwrap();
    let served = reader.read(&[last.digest]).await.unwrap();
    rig.wait(CONFIRM_AFTER);
    rig.store.refuse_reads_of(&pack_key(0), u32::MAX);
    let confirmed = reader.read(&[first.digest]).await.unwrap();

    assert_eq!(refused_first, [refused()]);
    assert_eq!(served, [found(&last)]);
    assert_eq!(confirmed, [FORGOTTEN]);
}
