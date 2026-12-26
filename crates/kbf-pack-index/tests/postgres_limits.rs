//! The state store server's limits on connections, read from its own settings, which the pack
//! index's share of them is worked out from.
//!
//! The tests need a server and fail without one: `KBF_TEST_POSTGRES_URL` names a database
//! they may create and drop in.
#![cfg(feature = "postgres")]

use kbf_pack_index::PackIndexError;
use kbf_pack_index::schema::test_database;
use kbf_pack_index::share::ServerLimits;
use kbf_state::postgres::PostgresConfig;
use kbf_testkit::dir::TestDir;
use postgres::{Client, NoTls};

/// Asserts that the limits read are the server's own settings, as `SHOW` gives them:
/// `max_connections`, and as reserved `superuser_reserved_connections` plus
/// `reserved_connections` on a server that has it.
#[test]
fn the_limits_are_the_servers_own_settings() {
    let db = test_database();
    let config = PostgresConfig::parse(&db.url()).expect("parses");

    let limits = ServerLimits::read(&config).expect("the server's limits");

    let mut client = Client::connect(&db.url(), NoTls).expect("connects");
    let mut show = |name: &str| -> i32 {
        let row = client
            .query_one(&format!("SHOW {name}"), &[])
            .expect("shown");
        row.get::<_, String>(0).parse().expect("a number")
    };
    let max = show("max_connections");
    let superuser = show("superuser_reserved_connections");
    let known = "SELECT current_setting('reserved_connections', true)";
    let row = client.query_one(known, &[]).expect("asked");
    let reserved = row
        .get::<_, Option<String>>(0)
        .map(|n| n.parse().expect("a number"));
    assert_eq!(
        limits,
        ServerLimits::from_settings(max, superuser, reserved)
    );
    assert!(limits.max_connections > limits.reserved, "{limits:?}");
}

/// Asserts that a server that cannot be reached is a store failure, not limits: the socket the
/// URL names does not exist.
#[test]
fn a_server_that_cannot_be_reached_has_no_limits() {
    let dir = TestDir::under(env!("CARGO_TARGET_TMPDIR"), "kbf-pack-index-limits");
    let url = format!("postgres:///kbf?host={}", dir.path().display());
    let config = PostgresConfig::parse(&url).expect("parses");

    let failed = ServerLimits::read(&config).expect_err("no server there");

    assert!(matches!(failed, PackIndexError::Store(_)), "{failed:?}");
}
