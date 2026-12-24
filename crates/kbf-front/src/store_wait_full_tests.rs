//! Writes the store refuses for want of room: answered at once, counted, and the wake of the
//! evictor. A module of its own beside the waits' tests, whose fixtures it takes.

use futures::FutureExt as _;

use super::*;

/// The answer of a store with no room left.
fn full() -> ObjectStoreError {
    ObjectStoreError::Service {
        status: 507,
        code: "InsufficientStorage".to_owned(),
        message: "injected".to_owned(),
    }
}

/// The answer of a MinIO-compatible store with no room left, whatever its status.
fn minio_full() -> ObjectStoreError {
    ObjectStoreError::Service {
        status: 500,
        code: "XMinioStorageFull".to_owned(),
        message: "injected".to_owned(),
    }
}

/// A body of one byte.
fn one_byte() -> BodyStream {
    Box::pin(stream::iter([Ok(Bytes::from_static(b"s"))]))
}

/// Asserts that a whole write, a streamed write and a content-bound streamed write the store
/// refuses for want of room (a 507, or `XMinioStorageFull` under any status) are each answered
/// with that refusal at once (one attempt, no wait, the store not taken as down), counted in
/// `refused_full`, and that the refusals wake `full()` once: ready the first time, not ready
/// after it was taken.
#[tokio::test]
async fn a_write_refused_for_want_of_room_is_answered_at_once_and_wakes_the_evictor() {
    for (name, answer) in [
        ("507", full as fn() -> ObjectStoreError),
        ("minio", minio_full as fn() -> ObjectStoreError),
    ] {
        let clock = Arc::new(Clock::default());
        let store = Failing::new(&clock, Duration::MAX, answer);
        let waits = Arc::new(StoreWaits::default());
        let over = waiting(&store, &clock, STORE_WAIT, &waits);
        assert_eq!(waits.refused_full(), 0, "{name}");
        assert_eq!(waits.full().now_or_never(), None, "{name}");

        let whole = over
            .put_new(&key("w"), Bytes::from_static(b"w"), None)
            .await;
        assert_eq!(
            whole.expect_err("refused").to_string(),
            answer().to_string()
        );
        assert_eq!(store.calls(), 1, "{name}");
        assert_eq!(waits.refused_full(), 1, "{name}");

        let streamed = over.put_stream(&key("s"), 1, one_byte()).await;
        assert_eq!(
            streamed.expect_err("refused").to_string(),
            answer().to_string()
        );
        assert_eq!(store.calls(), 2, "{name}");
        assert_eq!(waits.refused_full(), 2, "{name}");

        let bound = over
            .put_stream_content_bound(&key("b"), 1, one_byte(), [0; 32])
            .await;
        assert_eq!(
            bound.expect_err("refused").to_string(),
            answer().to_string()
        );
        assert_eq!(store.calls(), 3, "{name}");
        assert_eq!(waits.refused_full(), 3, "{name}");

        assert!(clock.waits().is_empty(), "{name}");
        assert_eq!(waits.retries(Op::Put, Cause::Unavailable), 0, "{name}");
        assert_eq!(waits.exhausted(Op::Put), 0, "{name}");
        assert!(!waits.down(), "{name}");
        // The three refusals made one wake: taken once, then nothing is left.
        assert_eq!(waits.full().now_or_never(), Some(()), "{name}");
        assert_eq!(waits.full().now_or_never(), None, "{name}");
    }
}

/// Asserts that a refusal made while nobody waits for `full()` is kept: the wake is ready when
/// the evictor next asks, and a refusal after it was taken wakes it again.
#[tokio::test]
async fn a_refusal_nobody_waited_for_is_kept_and_each_taking_needs_a_new_one() {
    let clock = Arc::new(Clock::default());
    let store = Failing::new(&clock, Duration::MAX, full);
    let waits = Arc::new(StoreWaits::default());
    let over = waiting(&store, &clock, STORE_WAIT, &waits);

    over.put_new(&key("a"), Bytes::from_static(b"a"), None)
        .await
        .expect_err("refused");
    assert_eq!(waits.full().now_or_never(), Some(()));
    assert_eq!(waits.full().now_or_never(), None);
    over.put_new(&key("b"), Bytes::from_static(b"b"), None)
        .await
        .expect_err("refused");

    assert_eq!(waits.full().now_or_never(), Some(()));
    assert_eq!(waits.refused_full(), 2);
}

/// Asserts that only a refusal for want of room is counted and wakes: a 503 that is retried and
/// then answered, a 503 `SlowDown`, a 500 answered at once with no budget, and a streamed write
/// answered 503 count nothing and wake nothing.
#[tokio::test]
async fn an_answer_that_is_not_a_refusal_for_want_of_room_does_not_wake_the_evictor() {
    let clock = Arc::new(Clock::default());
    let store = Failing::new(&clock, Duration::from_secs(1), unavailable);
    let waits = Arc::new(StoreWaits::default());
    let over = waiting(&store, &clock, STORE_WAIT, &waits);
    over.put_new(&key("a"), Bytes::from_static(b"a"), None)
        .await
        .expect("written after the wait");
    assert_eq!(waits.retries(Op::Put, Cause::Unavailable), 2);

    for answer in [slow_down as fn() -> ObjectStoreError, internal, unavailable] {
        let clock = Arc::new(Clock::default());
        let store = Failing::new(&clock, Duration::MAX, answer);
        let over = waiting(&store, &clock, Duration::ZERO, &waits);
        over.put_new(&key("p"), Bytes::from_static(b"p"), None)
            .await
            .expect_err("refused");
        over.put_stream(&key("s"), 1, one_byte())
            .await
            .expect_err("refused");
        over.put_stream_content_bound(&key("b"), 1, one_byte(), [0; 32])
            .await
            .expect_err("refused");
    }

    assert_eq!(waits.refused_full(), 0);
    assert_eq!(waits.full().now_or_never(), None);
}

/// Asserts that a call that is not a write (a read, a length, a delete) answered with a 507 is
/// the call's answer at once and is not counted as a refused write.
#[tokio::test]
async fn only_writes_are_counted_as_refused_for_want_of_room() {
    let clock = Arc::new(Clock::default());
    let store = Failing::new(&clock, Duration::MAX, full);
    let waits = Arc::new(StoreWaits::default());
    let over = waiting(&store, &clock, STORE_WAIT, &waits);

    over.delete(&key("d")).await.expect_err("refused");
    over.len(&key("d")).await.expect_err("refused");

    assert_eq!(store.calls(), 2);
    assert_eq!(waits.refused_full(), 0);
    assert_eq!(waits.full().now_or_never(), None);
}

/// Asserts that the refused writes render as one counter family, `kbf_pack_store_full_total`,
/// with its help text, at 0 before any refusal and at the count after, and that the retries'
/// own render does not carry it.
#[tokio::test]
async fn the_refused_writes_render_as_one_counter() {
    let waits = Arc::new(StoreWaits::default());
    let head = "# HELP kbf_pack_store_full_total Writes to the packs' object store it refused \
                for want of room (a 507, or XMinioStorageFull); each wakes the evictor\n\
                # TYPE kbf_pack_store_full_total counter\n";
    let mut zero = String::new();
    waits.render_full(&mut zero);
    assert_eq!(zero, format!("{head}kbf_pack_store_full_total 0\n"));

    let clock = Arc::new(Clock::default());
    let store = Failing::new(&clock, Duration::MAX, full);
    let over = waiting(&store, &clock, STORE_WAIT, &waits);
    for name in ["a", "b"] {
        over.put_new(&key(name), Bytes::from_static(b"x"), None)
            .await
            .expect_err("refused");
    }
    let mut two = String::new();
    waits.render_full(&mut two);
    assert_eq!(two, format!("{head}kbf_pack_store_full_total 2\n"));
    let mut retries = String::new();
    waits.render(&mut retries);
    assert!(!retries.contains("kbf_pack_store_full_total"));
}
