use super::*;
use crate::fail::Fail;

/// A loopback address nothing listens on.
async fn closed() -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("address");
    drop(listener);
    addr
}

#[tokio::test]
async fn a_call_nothing_answers_says_so() {
    let addr = closed().await;
    let got = call(addr, "GET", "/readyz", &[]).await;
    assert_eq!(
        got.map(|a| a.status),
        Err(Fail::new(format!("GET /readyz on {addr} was not answered")))
    );
}

#[tokio::test]
async fn an_answer_gives_its_status_length_and_body() {
    let s3 = kbf_objstore::s3::fake::FakeS3::start().await;
    let addr: SocketAddr = s3
        .endpoint()
        .trim_start_matches("http://")
        .parse()
        .expect("an address");
    let absent = call(addr, "HEAD", "/bucket/key", &[("x-test", "1")])
        .await
        .expect("answered");
    assert_eq!(absent.status, 404);
    let listed = call(addr, "GET", "/bucket/key", &[])
        .await
        .expect("answered");
    assert_eq!(listed.status, 404);
    assert!(listed.text().contains("NoSuchKey"), "{}", listed.text());
    assert_eq!(
        listed.length(),
        Some(u64::try_from(listed.body.len()).expect("a length"))
    );
}
