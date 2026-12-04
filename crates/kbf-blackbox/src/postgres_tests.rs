use super::*;
use crate::fail::Fail;

#[test]
fn a_url_names_the_case_database_without_its_password() {
    assert_eq!(
        with_database("postgres://kbf:secret@db.test:5432/postgres", "case_a"),
        Ok("postgres://kbf@db.test:5432/case_a".to_owned())
    );
    assert_eq!(
        with_database(
            "postgresql://postgres@%2Ftmp%2Fpg.1:5432/postgres?sslmode=disable",
            "case_b"
        ),
        Ok("postgresql://postgres@%2Ftmp%2Fpg.1:5432/case_b?sslmode=disable".to_owned())
    );
    assert_eq!(
        with_database("postgres://localhost", "case_c"),
        Ok("postgres://localhost/case_c".to_owned())
    );
    assert_eq!(
        with_database("mysql://localhost/db", "case_d"),
        Err(Fail::new(
            "the Postgres server's URL is not a postgres:// URL"
        ))
    );
}

#[test]
fn a_name_that_would_need_quoting_is_refused() {
    assert_eq!(check_name("case_1"), Ok(()));
    for bad in ["", "1case", "Case", "case-1", "case;drop"] {
        assert_eq!(
            check_name(bad),
            Err(Fail::new(format!("{bad:?} is not a database name")))
        );
    }
    let server = Server::new("postgres://localhost/postgres");
    assert_eq!(
        server.database("bad-name").map(|d| d.url().to_owned()),
        Err(Fail::new("\"bad-name\" is not a database name"))
    );
}

#[test]
fn a_server_that_does_not_answer_says_so() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("address").port();
    drop(listener);
    let server = Server::new(&format!("postgres://kbf@127.0.0.1:{port}/postgres"));
    let got = server.database("case_closed").map(|d| d.url().to_owned());
    let why = got.expect_err("nothing listens").0;
    assert!(why.starts_with("connect to the Postgres server: "), "{why}");
}

#[test]
fn a_database_is_made_with_synchronous_commit_on_and_dropped_after() {
    let test = kbf_state::postgres::TestDatabase::empty();
    let server = Server::new(&test.url());
    let name = format!("kbf_blackbox_unit_{}", std::process::id());
    let database = server.database(&name).expect("made");
    let mut client = postgres::Client::connect(&with_password(&test.url(), &name), postgres::NoTls)
        .expect("connect");
    let row = client
        .query_one("SHOW synchronous_commit", &[])
        .expect("shown");
    assert_eq!(row.get::<_, String>(0), "on");
    drop(client);
    assert!(
        database.url().ends_with(&format!("/{name}")),
        "{}",
        database.url()
    );
    // A statement the server refuses is named.
    assert_eq!(
        server
            .run(&["SELECT FROM no_such_table"])
            .map_err(|f| f.0.starts_with("SELECT FROM no_such_table: ")),
        Err(true)
    );
    drop(database);
    let mut client = postgres::Client::connect(&test.url(), postgres::NoTls).expect("connect");
    let left = client
        .query_one(
            "SELECT count(*) FROM pg_database WHERE datname = $1",
            &[&name],
        )
        .expect("counted");
    assert_eq!(left.get::<_, i64>(0), 0);
}

/// `url` naming `name`, keeping its password (the test's own client may need it).
fn with_password(url: &str, name: &str) -> String {
    let (head, _) = url.rsplit_once('/').expect("a path");
    let query = url
        .split_once('?')
        .map_or(String::new(), |(_, q)| format!("?{q}"));
    format!("{head}/{name}{query}")
}
