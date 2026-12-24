//! A database that applied the pack index's migration while it was part of the state store
//! (the rows the state store's runner recorded) is up to date for the runner that now takes
//! the migration from this crate: nothing is run again, nothing is refused, the rows are
//! untouched, and the index and the store open on it.
//!
//! The tests need a server and fail without one: `KBF_TEST_POSTGRES_URL` names a database
//! they may create and drop in.
#![cfg(feature = "postgres")]

use kbf_pack_index::action::ActionStore;
use kbf_pack_index::evict::HeldTree;
use kbf_pack_index::postgres::PostgresPackIndex;
use kbf_pack_index::schema::{self, SQL};
use kbf_pack_index::{BlobDigest, NewPack, PackBlob, PackIndex};
use kbf_state::postgres::schema as state_schema;
use kbf_state::postgres::{PostgresConfig, PostgresStore, TestDatabase};
use postgres::{Client, NoTls};

/// The rows of `schema_version` as text, with the time each was applied.
fn recorded(client: &mut Client) -> Vec<(i32, String, String, String)> {
    let sql = "SELECT version, name, kind, applied_at::text \
               FROM kbf_state.schema_version ORDER BY version";
    let rows = client.query(sql, &[]).expect("the version table");
    rows.iter()
        .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3)))
        .collect()
}

/// A database as the state store's own runner left it when the pack index was part of it:
/// migration 1 applied, then the file of migration 2 run and its row inserted as that runner
/// did (version, name, kind), written here without the runner of today.
fn a_database_the_old_runner_migrated() -> (TestDatabase, PostgresConfig) {
    let db = TestDatabase::empty();
    let config = PostgresConfig::parse(&db.url()).expect("parses");
    state_schema::apply(&config, &state_schema::embedded(), 1).expect("migration 1");
    let mut client = Client::connect(&db.url(), NoTls).expect("connects");
    client
        .batch_execute(&format!(
            "BEGIN; SET LOCAL search_path TO kbf_state; {SQL}; \
             INSERT INTO schema_version (version, name, kind) \
             VALUES (2, 'pack_index', 'expand'); COMMIT"
        ))
        .expect("migration 2 as it was applied");
    (db, config)
}

/// Asserts that the runner over the set this crate extends recognises the old runner's rows:
/// up to migration 2 it runs nothing and says the schema is at 2, the rows (their names, kinds and times) are as
/// they were, the unit's boot step leaves the database alone, and both the pack index and the
/// state store open on it. Catches: a changed number, name or file that makes the migration
/// look new (it would run again and fail on the existing tables), and an extension that
/// renumbers the base.
#[test]
fn a_database_the_old_runner_migrated_is_up_to_date() {
    let (db, config) = a_database_the_old_runner_migrated();
    let mut client = Client::connect(&db.url(), NoTls).expect("connects");
    let before = recorded(&mut client);
    assert_eq!(before.len(), 2);
    let out = state_schema::apply(&config, &schema::embedded(), schema::VERSION).expect("applies");
    assert_eq!((out.from, out.to), (Some(2), 2));
    assert!(out.ran.is_empty(), "{out:?}");
    assert_eq!(recorded(&mut client), before);
    let said = schema::boot_step(config.clone())
        .migrate_to(schema::VERSION)
        .expect("the unit may start");
    assert_eq!(said, "the schema is at version 2, nothing to apply");
    assert_eq!(recorded(&mut client), before);
    let index = PostgresPackIndex::open(&config).expect("the index opens");
    assert_eq!(index.pack("no-such-pack"), Ok(None));
    PostgresStore::open(&config).expect("the store opens");
}

/// Asserts that a database at migration 1 only (a release before the pack index) is brought to
/// 2 by the extended set, running exactly the pack index's migration, and that the rows are
/// then the ones the old runner would have recorded.
#[test]
fn a_database_at_migration_one_is_brought_to_two_with_the_old_rows() {
    let db = TestDatabase::empty();
    let config = PostgresConfig::parse(&db.url()).expect("parses");
    state_schema::apply(&config, &state_schema::embedded(), 1).expect("migration 1");
    let out = state_schema::apply(&config, &schema::embedded(), schema::VERSION).expect("applies");
    assert_eq!((out.from, out.to, out.ran), (Some(1), 2, vec![2]));
    let mut client = Client::connect(&db.url(), NoTls).expect("connects");
    let names: Vec<(i32, String, String)> = recorded(&mut client)
        .into_iter()
        .map(|(v, n, k, _)| (v, n, k))
        .collect();
    let want = [(1, "state", "expand"), (2, "pack_index", "expand")];
    let want: Vec<(i32, String, String)> = want
        .iter()
        .map(|(v, n, k)| (*v, (*n).to_owned(), (*k).to_owned()))
        .collect();
    assert_eq!(names, want);
}

/// Asserts that a database the old runner migrated is brought to the release's latest by
/// running the action cache's migration alone: the earlier rows are untouched, and the new
/// row is the one a fresh database records.
#[test]
fn a_database_the_old_runner_migrated_takes_the_action_cache_migration_alone() {
    let (db, config) = a_database_the_old_runner_migrated();
    let mut client = Client::connect(&db.url(), NoTls).expect("connects");
    let before = recorded(&mut client);
    let upto = schema::ACTION_CACHE_VERSION;
    let out = state_schema::apply(&config, &schema::embedded(), upto).expect("applies");
    assert_eq!((out.from, out.to, out.ran), (Some(2), upto, vec![3]));
    let after = recorded(&mut client);
    assert_eq!(after[..2], before[..]);
    let names: Vec<(i32, &str, &str)> = after
        .iter()
        .map(|(v, n, k, _)| (*v, n.as_str(), k.as_str()))
        .collect();
    assert_eq!(names[2..], [(3, "action_cache", "expand")]);
}

/// Asserts that a database at the action cache's migration (the release before the Directory
/// rows) is brought to the release's latest by running the directory migration alone: the
/// earlier rows are untouched, the new row is `directory`, an expand step, and the pack and
/// action rows written before are still read.
#[test]
fn a_database_at_the_action_cache_takes_the_directory_migration_alone() {
    let (db, config) = a_database_the_old_runner_migrated();
    state_schema::apply(&config, &schema::embedded(), schema::ACTION_CACHE_VERSION)
        .expect("the release before the directory rows");
    let blob = BlobDigest {
        hash: [9; 32],
        size: 10,
    };
    let pack = NewPack {
        key: "cas/f/fe/1/1".to_owned(),
        writer: "f/fe".to_owned(),
        size: 26,
        blobs: vec![PackBlob {
            digest: blob,
            offset: 0,
        }],
    };
    let index = PostgresPackIndex::open(&config).expect("opens at migration 3");
    index
        .put_action(&blob, b"result", std::slice::from_ref(&pack))
        .expect("the older release writes");
    let mut client = Client::connect(&db.url(), NoTls).expect("connects");
    let before = recorded(&mut client);
    let out = state_schema::apply(&config, &schema::embedded(), schema::DIRECTORY_VERSION)
        .expect("applies");
    assert_eq!(
        (out.from, out.to, out.ran),
        (Some(3), schema::DIRECTORY_VERSION, vec![4])
    );
    let located = index.locate(&[blob]).expect("locates after the migration");
    assert_eq!(
        located[0].as_ref().map(|l| l.pack_key.as_str()),
        Some("cas/f/fe/1/1")
    );
    let action = index.get_action(&blob).expect("reads after the migration");
    assert_eq!(action.map(|a| a.result), Some(b"result".to_vec()));
    let after = recorded(&mut client);
    assert_eq!(after[..3], before[..]);
    let names: Vec<(i32, &str, &str)> = after
        .iter()
        .map(|(v, n, k, _)| (*v, n.as_str(), k.as_str()))
        .collect();
    assert_eq!(names[3..], [(4, "directory", "expand")]);
}

/// The pack a release before the last uses wrote: its own statements, without `used_us`, which
/// that release does not know, through `client` on the store's schema.
fn an_older_release_records(client: &mut Client, key: &str, blob: &BlobDigest) {
    let size = i64::try_from(blob.size).expect("a small blob");
    client
        .batch_execute("SET search_path TO kbf_state")
        .expect("the store's schema");
    let row = client
        .query_one(
            "INSERT INTO pack (key, writer, size, created_us, blob_count, live_blobs) \
             VALUES ($1, 'f/fe', 26, 1, 1, 0) RETURNING pack_id",
            &[&key],
        )
        .expect("the older release's pack row");
    let pack_id: i64 = row.get(0);
    client
        .execute(
            "INSERT INTO blob (hash, size, pack_id, off, last_touch_us) VALUES ($1, $2, $3, 0, 1)",
            &[&blob.hash.to_vec(), &size, &pack_id],
        )
        .expect("the older release's blob row");
    client
        .execute(
            "UPDATE pack SET live_blobs = 1 WHERE pack_id = $1",
            &[&pack_id],
        )
        .expect("the older release's live count");
}

/// Asserts that a database at the Directory rows' migration (the release before the L2 cells) is
/// brought to the L2 cells by running the L2 cells' migration alone: the earlier rows are
/// untouched, the new row is `l2_cells`, an expand step, the pack rows written before are
/// still read, and the two new tables are empty and usable.
#[test]
fn a_database_at_the_directory_rows_takes_the_l2_cells_migration_alone() {
    let (db, config) = a_database_the_old_runner_migrated();
    state_schema::apply(&config, &schema::embedded(), schema::DIRECTORY_VERSION)
        .expect("the release before the L2 cells");
    let blob = BlobDigest {
        hash: [9; 32],
        size: 10,
    };
    let mut client = Client::connect(&db.url(), NoTls).expect("connects");
    an_older_release_records(&mut client, "cas/f/fe/1/1", &blob);
    let before = recorded(&mut client);
    let out = state_schema::apply(&config, &schema::embedded(), schema::L2_CELLS_VERSION)
        .expect("applies");
    assert_eq!(
        (out.from, out.to, out.ran),
        (Some(4), schema::L2_CELLS_VERSION, vec![5])
    );
    let index = PostgresPackIndex::open(&config).expect("opens at migration 5");
    let live = index
        .live_packs(None, 10)
        .expect("reads after the migration");
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].key, "cas/f/fe/1/1");
    assert!(!live[0].has_cells);
    let after = recorded(&mut client);
    assert_eq!(after[..4], before[..]);
    let names: Vec<(i32, &str, &str)> = after
        .iter()
        .map(|(v, n, k, _)| (*v, n.as_str(), k.as_str()))
        .collect();
    assert_eq!(names[4..], [(5, "l2_cells", "expand")]);
}

/// Asserts that a database at the L2 cells (the release before the last uses) is brought to
/// migration 6 by running the last uses' migration alone: the earlier rows are
/// untouched, the new row is `pack_use`, an expand step, and a pack the older release wrote is
/// listed with no recorded use (so that eviction takes it first) and then found, which is its
/// use; and that the older
/// release's own statements still record a pack on the new schema (its rows carry no use).
#[test]
fn a_database_at_the_l2_cells_takes_the_last_uses_migration_alone() {
    let (db, config) = a_database_the_old_runner_migrated();
    state_schema::apply(&config, &schema::embedded(), schema::L2_CELLS_VERSION)
        .expect("the release before the last uses");
    let blob = BlobDigest {
        hash: [9; 32],
        size: 10,
    };
    let mut client = Client::connect(&db.url(), NoTls).expect("connects");
    an_older_release_records(&mut client, "cas/f/fe/1/1", &blob);
    let before = recorded(&mut client);
    let out = state_schema::apply(&config, &schema::embedded(), schema::PACK_USE_VERSION)
        .expect("applies");
    assert_eq!(
        (out.from, out.to, out.ran),
        (Some(5), schema::PACK_USE_VERSION, vec![6])
    );
    let after = recorded(&mut client);
    assert_eq!(after[..5], before[..]);
    let names: Vec<(i32, &str, &str)> = after
        .iter()
        .map(|(v, n, k, _)| (*v, n.as_str(), k.as_str()))
        .collect();
    assert_eq!(names[5..], [(6, "pack_use", "expand")]);
    let later = BlobDigest {
        hash: [8; 32],
        size: 10,
    };
    an_older_release_records(&mut client, "cas/f/fe/1/2", &later);
    let index = PostgresPackIndex::open(&config).expect("opens at migration 6");
    let listed = |index: &PostgresPackIndex| -> Vec<(String, bool)> {
        let cold = index.coldest(std::time::Duration::ZERO, true, 10);
        let cold = cold.expect("lists");
        cold.into_iter()
            .map(|c| (c.key, c.used_us.is_some()))
            .collect()
    };
    // Neither has a use: both are listed, and both were written at 1 µs, so they tie and come in
    // the order they were recorded (`pack_id`).
    assert_eq!(
        listed(&index),
        [
            ("cas/f/fe/1/1".to_owned(), false),
            ("cas/f/fe/1/2".to_owned(), false)
        ]
    );
    assert_eq!(
        index.find_missing(&[blob, later]).expect("asks"),
        Vec::<BlobDigest>::new()
    );
    // The lookup that found both is a use of each, written at one time: the order is still
    // `pack_id`'s.
    assert_eq!(
        listed(&index),
        [
            ("cas/f/fe/1/1".to_owned(), true),
            ("cas/f/fe/1/2".to_owned(), true)
        ]
    );
    let pack = NewPack {
        key: "cas/f/fe/1/3".to_owned(),
        writer: "f/fe".to_owned(),
        size: 26,
        blobs: vec![PackBlob {
            digest: BlobDigest {
                hash: [7; 32],
                size: 10,
            },
            offset: 0,
        }],
    };
    assert!(index.record_pack(&pack).expect("records").created);
}

/// The statement the release of migration 6 lists the coldest packs with, word for word: an
/// older release still serving on a schema a newer installer brought forward runs it.
const COLDEST_OF_MIGRATION_6: &str = concat!(
    "SELECT key, size, blob_count, used_us FROM kbf_state.pack ",
    "WHERE coalesce(used_us, created_us) <= $1::bigint ",
    "AND (used_us IS NOT NULL OR $2::boolean) ",
    "ORDER BY used_us ASC NULLS FIRST, pack_id LIMIT $3::bigint"
);

/// Asserts that a database at the last uses (migration 6) is brought to the release's latest
/// by running the order of the packs of no use (migration 7) alone, an expand step that leaves
/// the earlier rows as they were and makes the partial index `pack_unused` of `created_us` then
/// `pack_id` over the rows of no use; that this release lists the packs of no use oldest
/// written first on both schemas (a pack an older release wrote at 1 µs, then the tree list
/// written at 1000 µs though it was recorded after the one written at 2000 µs), so a release
/// runs on a database its installer has not migrated yet; and that the statement of the
/// release of migration 6 still lists every pack on migration 7, in its own order.
#[test]
fn a_database_at_the_last_uses_takes_the_unused_order_migration_alone() {
    let (db, config) = a_database_the_old_runner_migrated();
    state_schema::apply(&config, &schema::embedded(), schema::PACK_USE_VERSION)
        .expect("the release of the last uses");
    let mut client = Client::connect(&db.url(), NoTls).expect("connects");
    let blob = BlobDigest {
        hash: [9; 32],
        size: 10,
    };
    an_older_release_records(&mut client, "cas/f/fe/1/1", &blob);
    let index = PostgresPackIndex::open(&config).expect("opens at migration 6");
    let held = |key: &str, written_us: i64| HeldTree {
        key: key.to_owned(),
        size: 300,
        written_us,
    };
    // One call takes the keys in key order: `cas/l/01` is recorded first.
    let trees = [held("cas/l/01", 2000), held("cas/l/02", 1000)];
    assert_eq!(
        index.hold_trees(&trees).map(|t| t.recorded),
        Ok(2),
        "the two tree lists were not recorded"
    );
    let oldest_written_first = [
        "cas/f/fe/1/1".to_owned(),
        "cas/l/02".to_owned(),
        "cas/l/01".to_owned(),
    ];
    let listed = |index: &PostgresPackIndex| -> Vec<String> {
        let cold = index.coldest(std::time::Duration::ZERO, true, 10);
        cold.expect("lists").into_iter().map(|c| c.key).collect()
    };
    assert_eq!(
        listed(&index),
        oldest_written_first,
        "on migration 6 the packs of no use did not come oldest written first"
    );
    drop(index);
    let before = recorded(&mut client);

    let out = state_schema::apply(&config, &schema::embedded(), schema::latest()).expect("applies");

    assert_eq!(
        (out.from, out.to, out.ran),
        (Some(6), schema::latest(), vec![7])
    );
    let after = recorded(&mut client);
    assert_eq!(after[..6], before[..]);
    let names: Vec<(i32, &str, &str)> = after
        .iter()
        .map(|(v, n, k, _)| (*v, n.as_str(), k.as_str()))
        .collect();
    assert_eq!(names[6..], [(7, "pack_unused", "expand")]);
    let def: String = client
        .query_one(
            "SELECT indexdef FROM pg_indexes \
             WHERE schemaname = 'kbf_state' AND indexname = 'pack_unused'",
            &[],
        )
        .expect("the index pack_unused")
        .get(0);
    assert!(
        def.contains("(created_us, pack_id) WHERE (used_us IS NULL)"),
        "{def}"
    );
    let again = PostgresPackIndex::open(&config).expect("opens at migration 7");
    assert_eq!(
        listed(&again),
        oldest_written_first,
        "on migration 7 the packs of no use did not come oldest written first"
    );
    let limit: i64 = 10;
    let rows = client
        .query(COLDEST_OF_MIGRATION_6, &[&i64::MAX, &true, &limit])
        .expect("the statement of the release of migration 6");
    let keys: Vec<String> = rows.iter().map(|r| r.get(0)).collect();
    assert_eq!(
        keys,
        ["cas/f/fe/1/1", "cas/l/01", "cas/l/02"],
        "the statement of the release of migration 6 did not list every pack on migration 7"
    );
}
