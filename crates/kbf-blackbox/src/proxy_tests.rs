use super::*;
use crate::http::{call, try_call};
use kbf_objstore::s3::fake::FakeS3;

/// A proxy in front of a fake store, and the proxy's address.
async fn rig() -> (FakeS3, Proxy, SocketAddr) {
    let store = FakeS3::start().await;
    let upstream: SocketAddr = store
        .endpoint()
        .trim_start_matches("http://")
        .parse()
        .expect("an address");
    let proxy = Proxy::start(upstream).await.expect("started");
    let addr: SocketAddr = proxy
        .endpoint()
        .trim_start_matches("http://")
        .parse()
        .expect("an address");
    (store, proxy, addr)
}

#[test]
fn keys_are_told_apart_by_their_class() {
    assert!(Keys::Any.take("anything"));
    assert!(Keys::Large.take("cas/l/ab"));
    assert!(!Keys::Large.take("cas/f/w/b/1"));
    assert!(Keys::LargeBut("cas/l/root".to_owned()).take("cas/l/ab"));
    assert!(!Keys::LargeBut("cas/l/root".to_owned()).take("cas/l/root"));
    assert!(!Keys::LargeBut("cas/l/root".to_owned()).take("cas/f/w/b/1"));
    assert!(Keys::Packs.take("cas/f/frontend/boot/0000000000000001"));
    assert!(!Keys::Packs.take("cas/f/frontend/boot/selftest"));
    assert!(!Keys::Packs.take("cas/l/ab"));
    assert_eq!(key_of("/bucket/cas/l/ab"), "cas/l/ab");
    assert_eq!(key_of("/bucket"), "");
    let names: Vec<&str> = [
        Fault::Status(503, "SlowDown"),
        Fault::Reset,
        Fault::Empty,
        Fault::CutBody,
        Fault::Park,
    ]
    .into_iter()
    .map(Fault::name)
    .collect();
    assert_eq!(names, ["SlowDown", "reset", "empty", "cut-body", "parked"]);
}

#[tokio::test]
async fn a_rule_takes_its_calls_in_order_and_the_rest_pass() {
    let (_store, proxy, addr) = rig().await;
    proxy.add(Rule::on(Some("HEAD"), Keys::Large, Fault::Status(503, "SlowDown")).times(1));
    proxy.add(
        Rule::on(
            Some("HEAD"),
            Keys::Large,
            Fault::Status(500, "InternalError"),
        )
        .times(1),
    );
    assert_eq!(proxy.unspent().len(), 2);
    let first = call(addr, "HEAD", "/b/cas/l/aa", &[])
        .await
        .expect("answered");
    assert_eq!(first.status, 503);
    let second = call(addr, "GET", "/b/cas/l/aa", &[])
        .await
        .expect("answered");
    assert_eq!(second.status, 404, "a GET is not the rule's");
    let third = call(addr, "HEAD", "/b/cas/l/aa", &[])
        .await
        .expect("answered");
    assert_eq!(third.status, 500);
    let fourth = call(addr, "HEAD", "/b/cas/l/aa", &[])
        .await
        .expect("answered");
    assert_eq!(
        fourth.status, 404,
        "passed to the store, which has no object"
    );
    assert!(proxy.unspent().is_empty());
    let got: Vec<&str> = proxy.seen().iter().map(|s| s.got).collect();
    assert_eq!(got, ["SlowDown", "passed", "InternalError", "passed"]);
    let error = call(addr, "GET", "/b/x", &[]).await.expect("answered");
    assert_eq!(error.status, 404);
}

#[tokio::test]
async fn a_rule_for_every_call_and_ranged_reads_only() {
    let (_store, proxy, addr) = rig().await;
    proxy.add(Rule::on(Some("GET"), Keys::Packs, Fault::Empty).ranged(true));
    for _ in 0..2 {
        let empty = call(addr, "GET", "/b/cas/f/w/b/1", &[("range", "bytes=0-9")])
            .await
            .expect("answered");
        assert_eq!(empty.status, 416, "{}", empty.text());
        assert!(empty.text().contains("<Code>InvalidRange</Code>"));
        let range = empty.headers.get(http::header::CONTENT_RANGE);
        assert_eq!(range.and_then(|v| v.to_str().ok()), Some("bytes */0"));
    }
    let whole = call(addr, "GET", "/b/cas/f/w/b/1", &[])
        .await
        .expect("answered");
    assert_eq!(whole.status, 404, "an unranged read is passed on");
    assert!(
        proxy.unspent().is_empty(),
        "a rule for every call is never spent"
    );
    let seen = proxy.seen();
    assert_eq!(
        seen[0],
        Seen {
            method: "GET".to_owned(),
            key: "cas/f/w/b/1".to_owned(),
            ranged: true,
            got: "empty",
        }
    );
    proxy.clear();
    // A read of the whole of an object with no bytes is 200 and nothing.
    proxy.add(Rule::on(Some("GET"), Keys::Packs, Fault::Empty).ranged(false));
    let whole = call(addr, "GET", "/b/cas/f/w/b/1", &[])
        .await
        .expect("answered");
    assert_eq!((whole.status, whole.body.len()), (200, 0));
    proxy.clear();
    let passed = call(addr, "GET", "/b/cas/f/w/b/1", &[("range", "bytes=0-9")])
        .await
        .expect("answered");
    assert_eq!(passed.status, 404);
}

#[tokio::test]
async fn an_error_answer_is_an_s3_error_body() {
    let (_store, proxy, addr) = rig().await;
    proxy.add(Rule::on(None, Keys::Any, Fault::Status(503, "SlowDown")));
    let answer = call(addr, "GET", "/b/k", &[]).await.expect("answered");
    assert_eq!(answer.status, 503);
    assert_eq!(
        answer.headers.get("content-type").map(|v| v.as_bytes()),
        Some(&b"application/xml"[..])
    );
    assert!(
        answer.text().contains("<Code>SlowDown</Code>"),
        "{}",
        answer.text()
    );
    assert_eq!(
        super::answer(1000, body(Empty::<Bytes>::new())).status(),
        200
    );
}

#[tokio::test]
async fn a_reset_and_a_cut_body_close_the_callers_connection_unanswered() {
    let (store, proxy, addr) = rig().await;
    proxy.add(Rule::on(Some("HEAD"), Keys::Any, Fault::Reset));
    assert!(try_call(addr, "HEAD", "/b/k", &[]).await.is_none());
    store.keep_cut_bodies();
    proxy.add(Rule::on(Some("PUT"), Keys::Large, Fault::CutBody));
    assert!(
        try_call(addr, "PUT", "/b/cas/l/cut", &[("content-length", "1024")])
            .await
            .is_none()
    );
    assert_eq!(
        store.cut_requests(),
        1,
        "the store saw the head and a body cut short"
    );
}

#[tokio::test]
async fn a_store_that_cannot_be_reached_closes_the_callers_connection() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let upstream = listener.local_addr().expect("address");
    drop(listener);
    let proxy = Proxy::start(upstream).await.expect("started");
    let addr: SocketAddr = proxy
        .endpoint()
        .trim_start_matches("http://")
        .parse()
        .expect("an address");
    assert!(try_call(addr, "GET", "/b/k", &[]).await.is_none());
    proxy.add(Rule::on(None, Keys::Any, Fault::CutBody));
    assert!(try_call(addr, "PUT", "/b/k", &[]).await.is_none());
}

#[tokio::test]
async fn parked_calls_wait_for_the_gate_and_are_counted() {
    let (_store, proxy, addr) = rig().await;
    proxy.add(Rule::on(Some("HEAD"), Keys::Large, Fault::Park));
    let calls: Vec<_> = (0..3)
        .map(|i| {
            tokio::spawn(async move {
                let path = format!("/b/cas/l/{i}");
                call(addr, "HEAD", &path, &[]).await
            })
        })
        .collect();
    let parked = crate::wait::until(crate::wait::PROMPT, "three calls parked", async || {
        Ok((proxy.parked() == 3).then_some(()))
    })
    .await;
    assert_eq!(parked, Ok(()));
    assert_eq!(proxy.most_parked(), 3);
    assert_eq!(proxy.release(), 3);
    assert_eq!(proxy.parked(), 0, "counted from none after a release");
    for each in calls {
        let answer = each.await.expect("the call's task").expect("answered");
        assert_eq!(answer.status, 404);
    }
    let later = tokio::spawn(async move { call(addr, "HEAD", "/b/cas/l/later", &[]).await });
    let parked = crate::wait::until(crate::wait::PROMPT, "a later call parked", async || {
        Ok((proxy.parked() == 1).then_some(()))
    })
    .await;
    assert_eq!(parked, Ok(()));
    assert_eq!(proxy.most_parked(), 3);
    assert_eq!(proxy.release(), 1);
    let answer = later.await.expect("the call's task").expect("answered");
    assert_eq!(answer.status, 404);
}

#[test]
fn named_keys_are_those_keys_alone() {
    let keys = Keys::Named(vec!["cas/f/w/b/1".to_owned()]);
    assert!(keys.take("cas/f/w/b/1"));
    assert!(!keys.take("cas/f/w/b/2"));
    assert!(is_pack("cas/f/w/b/2"));
    assert!(!is_pack("cas/f/w/b/selftest"));
}
