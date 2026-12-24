//! The eviction of packs on a real Postgres server: the conformance clauses (the ones
//! `tests/evict_memory.rs` runs against the in-memory index), and what is Postgres's alone: a
//! pack row an older release wrote has no last use and is ranked and evicted by the time it was
//! recorded, an older release's record still works on the new schema, this release still
//! records and reads on a schema before the migration and refuses to evict there, and the
//! migration's column, index and table are the ones the rules are specified by.
//!
//! The tests need a server and fail without one: `KBF_TEST_POSTGRES_URL` names a database
//! they may create and drop schemas in. Every time is the manual clock's.
#![cfg(feature = "postgres")]

use std::sync::Arc;
use std::time::Duration;

use kbf_pack_index::evict::{Cold, Evicted};
use kbf_pack_index::evict_conformance::{
    e1_held_counts_packs_and_trees_until_the_delete_is_done,
    e2_the_coldest_come_by_last_use_then_record_order, e3_the_unused_for_boundary_is_inclusive,
    e4_a_lookup_is_a_use_of_the_packs_it_finds, e5_a_use_within_the_quantum_is_not_written,
    e6_recording_a_pack_again_is_a_use, e7_a_touch_is_not_a_use,
    e8_evicting_a_pack_forgets_its_rows_at_once, e9_a_key_being_evicted_is_not_recorded,
    e10_an_eviction_is_finished_once, e11_the_evicting_list_is_oldest_first,
    e12_the_lists_are_bounded, e13_the_refusal_to_record_is_not_final,
    e14_a_tree_list_is_held_ranked_and_evicted, e15_the_tree_key_conflicts_as_a_pack_does,
    e16_held_trees_are_recorded_unused_and_grown,
};
use kbf_pack_index::postgres::{PostgresPackBackend, PostgresPackIndex};
use kbf_pack_index::schema::{self as pack_schema, test_database};
use kbf_pack_index::{BlobDigest, NewPack, PackBlob, PackIndex, PackIndexError};
use kbf_state::ManualClock;
use kbf_state::postgres::schema as state_schema;
use kbf_state::postgres::{PostgresConfig, TestDatabase};
use postgres::{Client, NoTls};

fn backend() -> PostgresPackBackend {
    PostgresPackBackend::new(&kbf_testkit::database::server_url())
}

// ---- the suite -------------------------------------------------------------------------

/// Asserts that held counts packs and tree lists by their sizes and keeps counting a forgotten
/// pack until its delete is done.
#[test]
fn e1_held_counts_a_pack_until_its_delete_is_done() {
    e1_held_counts_packs_and_trees_until_the_delete_is_done(&backend());
}

/// Asserts that the coldest packs come by last use and then by record order.
#[test]
fn e2_the_coldest_come_by_last_use() {
    e2_the_coldest_come_by_last_use_then_record_order(&backend());
}

/// Asserts that a pack used exactly `unused_for` ago is listed and evicted and one used a
/// microsecond less ago is not.
#[test]
fn e3_the_unused_for_edge_is_inclusive() {
    e3_the_unused_for_boundary_is_inclusive(&backend());
}

/// Asserts that find_missing and locate are a use of the packs they find, and of those alone.
#[test]
fn e4_a_lookup_is_a_use_of_what_it_finds() {
    e4_a_lookup_is_a_use_of_the_packs_it_finds(&backend());
}

/// Asserts that a use within the quantum is not written, at and a microsecond past its edge.
#[test]
fn e5_a_use_within_the_quantum_is_not_written_to_the_row() {
    e5_a_use_within_the_quantum_is_not_written(&backend());
}

/// Asserts that recording a pack again is a use once the last is older than the quantum.
#[test]
fn e6_a_record_again_is_a_use() {
    e6_recording_a_pack_again_is_a_use(&backend());
}

/// Asserts that a touch leaves the last use of the pack.
#[test]
fn e7_a_touch_leaves_the_last_use() {
    e7_a_touch_is_not_a_use(&backend());
}

/// Asserts that an eviction removes the pack's rows, blob rows and cells at once, counts its
/// bytes as held and lists it as evicting, and refuses a pack used within `unused_for`.
#[test]
fn e8_an_eviction_forgets_the_rows_at_once() {
    e8_evicting_a_pack_forgets_its_rows_at_once(&backend());
}

/// Asserts that a key being evicted is refused by a record, with nothing written, until its
/// delete is done.
#[test]
fn e9_a_key_being_evicted_is_refused_a_record() {
    e9_a_key_being_evicted_is_not_recorded(&backend());
}

/// Asserts that `evicted` answers true once and then false.
#[test]
fn e10_an_eviction_is_finished_once_only() {
    e10_an_eviction_is_finished_once(&backend());
}

/// Asserts that the evicting list is oldest first, ties by key, and cut by its limit.
#[test]
fn e11_the_evicting_list_comes_oldest_first() {
    e11_the_evicting_list_is_oldest_first(&backend());
}

/// Asserts the batch bound of `coldest` and `evicting`, at the bound and one past it.
#[test]
fn e12_the_lists_are_bounded_by_the_batch() {
    e12_the_lists_are_bounded(&backend());
}

/// Asserts that the refusal of a key being evicted names the key and is not final.
#[test]
fn e13_the_refusal_of_an_evicting_key_is_not_final() {
    e13_the_refusal_to_record_is_not_final(&backend());
}

/// Asserts that a tree list is held, listed as a tree and evicted with no rows to forget.
#[test]
fn e14_a_tree_list_is_listed_and_evicted() {
    e14_a_tree_list_is_held_ranked_and_evicted(&backend());
}

/// Asserts that a larger size or a pack of blobs under a tree list's key is a conflict, and a
/// smaller size is the same list.
#[test]
fn e15_a_tree_key_conflicts() {
    e15_the_tree_key_conflicts_as_a_pack_does(&backend());
}

/// Asserts that a held tree list is recorded of no use at the size and time given, ranked
/// first among objects of no use, and grown to a larger size, and that a pack of blobs, a key
/// being evicted and a batch over the limit are refused or left.
#[test]
fn e16_held_tree_lists_are_recorded_unused_and_grown() {
    e16_held_trees_are_recorded_unused_and_grown(&backend());
}

// ---- Postgres alone ----------------------------------------------------------------------

const MINUTES_10: Duration = Duration::from_secs(600);

/// The microseconds of `d`.
fn micros(d: Duration) -> i64 {
    i64::try_from(d.as_micros()).expect("small")
}

/// A pack row as an older release wrote it: the columns of migration 2 and no `used_us`.
fn write_as_older_release(client: &mut Client, key: &str, size: i64, created_us: i64) {
    let sql = "INSERT INTO kbf_state.pack (key, writer, size, created_us, blob_count, live_blobs) \
               VALUES ($1, 'older', $2, $3, 1, 0)";
    client
        .execute(sql, &[&key, &size, &created_us])
        .expect("the older release's insert");
}

/// A database with the latest schema, an index on it judging time by a clock three hours past
/// the origin, and a connection for plain SQL.
fn database() -> (
    kbf_state::postgres::TestDatabase,
    PostgresPackIndex,
    Arc<ManualClock>,
    Client,
) {
    let db = test_database();
    let config = PostgresConfig::parse(&db.url()).expect("parses");
    let clock = Arc::new(ManualClock::default());
    clock.advance(Duration::from_secs(3 * 3600));
    let index = PostgresPackIndex::open(&config)
        .expect("opens")
        .with_clock(Arc::clone(&clock) as _);
    let client = Client::connect(&db.url(), NoTls).expect("connects");
    (db, index, clock, client)
}

fn cold_entry(key: &str, size: u64, used_us: Option<i64>) -> Cold {
    Cold {
        key: key.to_owned(),
        size,
        tree: false,
        used_us,
    }
}

/// Asserts that a pack row an older release wrote (no last use) is listed first, before packs
/// with a use, only when `never_used` is true; that the listing says it has no use; that it is
/// evicted once it was recorded `unused_for` ago by `created_us`, and one recorded less ago is
/// `Used`.
#[test]
fn a_pack_an_older_release_wrote_is_ranked_and_evicted_by_when_it_was_recorded() {
    let (_db, index, clock, mut client) = database();
    let hour = micros(Duration::from_secs(3600));
    // Recorded by this release at three hours: used then.
    let used_at = 3 * hour;
    let new = NewPack {
        key: "cas/f/new/1/1".to_owned(),
        writer: "new".to_owned(),
        size: 26,
        blobs: vec![PackBlob {
            digest: BlobDigest {
                hash: [1; 32],
                size: 10,
            },
            offset: 0,
        }],
    };
    index.record_pack(&new).expect("recorded");
    clock.advance(Duration::from_secs(3600));
    write_as_older_release(&mut client, "cas/f/old/1/1", 500, 2 * hour);
    write_as_older_release(
        &mut client,
        "cas/f/old/1/2",
        600,
        micros(Duration::from_secs(4 * 3600)) - micros(MINUTES_10) / 2,
    );
    assert_eq!(
        index.coldest(MINUTES_10, true, 10),
        Ok(vec![
            cold_entry("cas/f/old/1/1", 500, None),
            cold_entry("cas/f/new/1/1", 26, Some(used_at)),
        ]),
        "a row with no use did not come first, before a pack used earlier, or a row not old enough was listed"
    );
    assert_eq!(
        index.coldest(MINUTES_10, false, 10),
        Ok(vec![cold_entry("cas/f/new/1/1", 26, Some(used_at))]),
        "a row with no use was listed when never_used was false"
    );
    assert_eq!(
        index.evict_pack("cas/f/old/1/2", MINUTES_10),
        Ok(Evicted::Used),
        "a row with no use recorded less than unused_for ago was not answered Used"
    );
    assert_eq!(
        index.evict_pack("cas/f/old/1/1", MINUTES_10),
        Ok(Evicted::Forgotten { rows: 0 }),
        "a row with no use recorded long ago was not answered Forgotten"
    );
}

/// Asserts that an older release's insert of a pack (the columns of migration 2, then its blob
/// rows) works on the schema with the new column and table, the pack and its blob are read as
/// before, the listing says it has never been used until a lookup finds its blob, and that the
/// older release's own query of the pack's columns still reads a row this release wrote.
#[test]
fn an_older_releases_record_still_works_on_the_new_schema() {
    let (_db, index, clock, mut client) = database();
    let now = micros(Duration::from_secs(3 * 3600));
    write_as_older_release(&mut client, "cas/f/old/1/1", 26, now);
    client
        .execute(
            "INSERT INTO kbf_state.blob (hash, size, pack_id, off, last_touch_us) \
             SELECT $1, 10, pack_id, 0, $2 FROM kbf_state.pack WHERE key = 'cas/f/old/1/1'",
            &[&vec![7_u8; 32], &now],
        )
        .expect("the older release's blob row");
    let digest = BlobDigest {
        hash: [7; 32],
        size: 10,
    };
    assert_eq!(
        index.pack("cas/f/old/1/1").map(|p| p.map(|p| p.size)),
        Ok(Some(26)),
        "the pack an older release wrote was not read"
    );
    clock.advance(Duration::from_secs(3600));
    assert_eq!(
        index.coldest(MINUTES_10, true, 10),
        Ok(vec![cold_entry("cas/f/old/1/1", 26, None)]),
        "an older release's pack was not listed as never used"
    );
    assert_eq!(
        index.find_missing(&[digest]),
        Ok(Vec::new()),
        "the blob an older release wrote was missing"
    );
    let used = micros(Duration::from_secs(4 * 3600));
    assert_eq!(
        index.coldest(Duration::ZERO, true, 10),
        Ok(vec![cold_entry("cas/f/old/1/1", 26, Some(used))]),
        "a lookup did not set the first use of an older release's pack"
    );
    let older_query = "SELECT key, writer, size, created_us, blob_count, live_blobs \
                       FROM kbf_state.pack WHERE key = 'cas/f/old/1/1'";
    let row = client.query_one(older_query, &[]).expect("the older query");
    assert_eq!(row.get::<_, String>(0), "cas/f/old/1/1");
    assert_eq!(row.get::<_, i64>(2), 26);
}

/// Asserts that an index opened on a schema at the L2 cells (the release before the last uses)
/// records, records again, locates and finds missing as that release does, that the
/// eviction calls are `NotMigrated` there, and that once migration 6 has run an index opened
/// again counts the pack as held and lists it as never used: a release runs on a database its
/// installer has not migrated yet.
#[test]
fn a_schema_before_the_last_uses_records_and_reads_and_refuses_to_evict() {
    let db = TestDatabase::empty();
    let config = PostgresConfig::parse(&db.url()).expect("parses");
    state_schema::apply(
        &config,
        &pack_schema::embedded(),
        pack_schema::L2_CELLS_VERSION,
    )
    .expect("the release before the last uses");
    let index = PostgresPackIndex::open(&config).expect("opens before migration 6");
    let blob = BlobDigest {
        hash: [5; 32],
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
    assert!(index.record_pack(&pack).expect("records").created);
    assert!(!index.record_pack(&pack).expect("records again").created);
    let located = index.locate(&[blob]).expect("locates");
    assert_eq!(
        located[0].as_ref().map(|l| l.pack_key.as_str()),
        Some("cas/f/fe/1/1")
    );
    let other = BlobDigest {
        hash: [6; 32],
        size: 10,
    };
    assert_eq!(index.find_missing(&[blob, other]), Ok(vec![other]));
    assert_eq!(index.held(), Err(PackIndexError::NotMigrated));
    assert_eq!(
        index.coldest(Duration::ZERO, true, 10),
        Err(PackIndexError::NotMigrated)
    );
    assert_eq!(
        index.evict_pack(&pack.key, Duration::ZERO),
        Err(PackIndexError::NotMigrated)
    );
    assert_eq!(index.evicting(10), Err(PackIndexError::NotMigrated));
    assert_eq!(index.evicted(&pack.key), Err(PackIndexError::NotMigrated));
    assert_eq!(index.hold_trees(&[]), Err(PackIndexError::NotMigrated));
    drop(index);
    state_schema::apply(
        &config,
        &pack_schema::embedded(),
        pack_schema::PACK_USE_VERSION,
    )
    .expect("migration 6");
    let again = PostgresPackIndex::open(&config).expect("opens after migration 6");
    assert_eq!(again.held().map(|h| (h.objects, h.bytes)), Ok((1, 26)));
    let cold = again.coldest(Duration::ZERO, true, 10).expect("listed");
    let cold: Vec<(&str, Option<i64>)> = cold.iter().map(|c| (c.key.as_str(), c.used_us)).collect();
    assert_eq!(cold, [("cas/f/fe/1/1", None)]);
}

/// Asserts that migration 6 is recorded as `pack_use`, `expand`; that it makes the nullable
/// `bigint` column `pack.used_us`, an index of it with nulls first then the pack's id, and the
/// table `pack_evicting` with the columns key, size, tree and forgotten_us, a primary key of
/// its key, and no row to start with; and that a use is the microseconds of the clock in the
/// column.
#[test]
fn the_migration_makes_the_column_the_index_and_the_table_the_rules_name() {
    let (_db, index, _clock, mut client) = database();
    let version = client
        .query_one(
            "SELECT name::text, kind::text FROM kbf_state.schema_version WHERE version = $1",
            &[&i32::try_from(pack_schema::PACK_USE_VERSION).expect("small")],
        )
        .expect("migration 6 is recorded");
    assert_eq!(
        (version.get::<_, String>(0), version.get::<_, String>(1)),
        ("pack_use".to_owned(), "expand".to_owned())
    );
    assert_eq!(pack_schema::latest(), pack_schema::PACK_UNUSED_VERSION);
    let columns = |client: &mut Client, table: &str| -> Vec<(String, String, String)> {
        let sql = "SELECT column_name::text, data_type::text, is_nullable::text \
                   FROM information_schema.columns \
                   WHERE table_schema = 'kbf_state' AND table_name = $1::text \
                   ORDER BY ordinal_position";
        let rows = client.query(sql, &[&table]).expect("the catalog");
        rows.iter()
            .map(|r| (r.get(0), r.get(1), r.get(2)))
            .collect()
    };
    let used = columns(&mut client, "pack")
        .into_iter()
        .find(|c| c.0 == "used_us");
    assert_eq!(
        used,
        Some(("used_us".to_owned(), "bigint".to_owned(), "YES".to_owned())),
        "pack.used_us is not a nullable bigint"
    );
    let named = |rows: &[(&str, &str, &str)]| -> Vec<(String, String, String)> {
        rows.iter()
            .map(|(a, b, c)| ((*a).to_owned(), (*b).to_owned(), (*c).to_owned()))
            .collect()
    };
    assert_eq!(
        columns(&mut client, "pack_evicting"),
        named(&[
            ("key", "text", "NO"),
            ("size", "bigint", "NO"),
            ("tree", "boolean", "NO"),
            ("forgotten_us", "bigint", "NO"),
        ])
    );
    let sql = "SELECT indexname::text, indexdef FROM pg_indexes \
               WHERE schemaname = 'kbf_state' AND indexname = 'pack_use' \
               OR schemaname = 'kbf_state' AND tablename = 'pack_evicting'";
    let defs: Vec<(String, String)> = client
        .query(sql, &[])
        .expect("the catalog")
        .iter()
        .map(|r| (r.get(0), r.get(1)))
        .collect();
    assert_eq!(defs.len(), 2, "{defs:?}");
    let by_use = defs.iter().find(|d| d.0 == "pack_use").expect("pack_use");
    assert!(
        by_use.1.contains("(used_us NULLS FIRST, pack_id)"),
        "{defs:?}"
    );
    assert!(
        defs.iter()
            .any(|d| d.1.contains("UNIQUE") && d.1.contains("(key)")),
        "{defs:?}"
    );
    assert_eq!(
        index.evicting(10),
        Ok(Vec::new()),
        "a new schema had an entry"
    );
    let pack = NewPack {
        key: "cas/f/x/1/1".to_owned(),
        writer: "x".to_owned(),
        size: 26,
        blobs: vec![PackBlob {
            digest: BlobDigest {
                hash: [2; 32],
                size: 10,
            },
            offset: 0,
        }],
    };
    index.record_pack(&pack).expect("recorded");
    let stored: Option<i64> = client
        .query_one(
            "SELECT used_us FROM kbf_state.pack WHERE key = 'cas/f/x/1/1'",
            &[],
        )
        .expect("the row")
        .get(0);
    assert_eq!(
        stored,
        Some(micros(Duration::from_secs(3 * 3600))),
        "a record did not store the clock's microseconds as the use"
    );
}
