use super::*;

#[tokio::test]
async fn the_store_gives_an_objects_length_or_its_absence() {
    let store = Store::fake(false).await.expect("started");
    assert_eq!(store.name(), "the fake S3 service");
    let path = format!("/{BUCKET}/cas/l/ab");
    let put = crate::http::call(store.addr(), "PUT", &path, &[("content-length", "0")])
        .await
        .expect("answered");
    assert_eq!(put.status, 200);
    assert_eq!(store.length("cas/l/ab").await, Ok(Some(0)));
    assert_eq!(store.length("cas/l/none").await, Ok(None));
}

#[tokio::test]
async fn a_store_that_answers_otherwise_or_not_at_all_fails_the_look() {
    let store = Store::fake(true).await.expect("started");
    // A key past S3's limit is refused with 400.
    let long = "k".repeat(1100);
    assert_eq!(
        store.length(&long).await,
        Err(Fail::new(format!(
            "the fake S3 service answered HEAD {long} with 400"
        )))
    );
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bound");
    let addr = listener.local_addr().expect("address");
    drop(listener);
    let gone = Store {
        serving: store.serving,
        addr,
    };
    let why = gone
        .length("cas/l/ab")
        .await
        .expect_err("nothing listens")
        .0;
    assert_eq!(
        why,
        format!("HEAD /{BUCKET}/cas/l/ab on {addr} was not answered")
    );
}

#[test]
fn an_endpoint_gives_its_address() {
    assert_eq!(
        address("http://127.0.0.1:9000"),
        Ok(SocketAddr::from(([127, 0, 0, 1], 9000)))
    );
    let why = address("http://store").expect_err("no port").0;
    assert!(
        why.starts_with("the store's endpoint http://store: "),
        "{why}"
    );
}
