//! The pack index's migration, and the set of migrations a kbf release runs: the state
//! store's own ([`kbf_state::postgres::schema::embedded`]) followed by this crate's.
//!
//! The pack index's migration is number 2, named `pack_index`, an `expand` step; the database
//! records those three and nothing else of it, so they never change. The action cache's table
//! is number 3, `action_cache`, also `expand` (see [`ACTION_CACHE_VERSION`]); the Directory rows'
//! table is number 4, `directory`, also `expand` (see [`DIRECTORY_VERSION`]); the L2 cells' tables
//! are number 5, `l2_cells`, also `expand` (see [`L2_CELLS_VERSION`]); each pack's last use and the
//! objects being evicted are number 6, `pack_use`, also `expand` (see [`PACK_USE_VERSION`]); the
//! index of the packs of no use, oldest written first, is number 7, `pack_unused`, also `expand`
//! (see [`PACK_UNUSED_VERSION`]). The pack index's file is the one the state store
//! shipped before the pack index moved here, byte for byte, and a database that applied it
//! then is up to date now: the runner finds the row and skips it (`tests/postgres_schema.rs`).
//!
//! A binary that brings a database forward (`kbf-installer`, `kbf boot-check`) or reports
//! the schema it needs takes [`embedded`] and [`latest`] from here, not from `kbf-state`.
//!
//! The state store's set now has a migration 2 of its own (`writer_generation`, the table of
//! its writer-lock fence), whose number is the one every kbf database has recorded for
//! `pack_index`. A kbf release takes the state store's migrations only up to
//! [`STATE_STORE_UPTO`], so a database keeps the numbers and names it recorded. No kbf process
//! takes the state store's writer lock, the one reader of that table, so a kbf database does
//! without it.

use kbf_state::postgres::PostgresConfig;
use kbf_state::postgres::boot::{BootStep, LOCK_WAIT};
use kbf_state::postgres::schema::{self, Migration};

/// The migration's number.
pub const VERSION: u32 = 2;

/// The last of the state store's own migrations a kbf release runs: `state`. Its later ones
/// are numbered from 2, which a kbf database recorded as this crate's.
pub const STATE_STORE_UPTO: u32 = 1;

/// The name recorded in `schema_version`.
pub const NAME: &str = "pack_index";

/// The action cache's migration's number.
pub const ACTION_CACHE_VERSION: u32 = 3;

/// The action cache's migration's name in `schema_version`.
pub const ACTION_CACHE_NAME: &str = "action_cache";

/// The action cache's migration's file: one new table, `action_result`.
pub const ACTION_CACHE_SQL: &str = include_str!("../migrations/0003_action_cache.sql");

/// The Directory rows' migration's number.
pub const DIRECTORY_VERSION: u32 = 4;

/// The Directory rows' migration's name in `schema_version`.
pub const DIRECTORY_NAME: &str = "directory";

/// The Directory rows' migration's file: one new table, `directory`.
pub const DIRECTORY_SQL: &str = include_str!("../migrations/0004_directory.sql");

/// The L2 cells' migration's number.
pub const L2_CELLS_VERSION: u32 = 5;

/// The L2 cells' migration's name in `schema_version`.
pub const L2_CELLS_NAME: &str = "l2_cells";

/// The L2 cells' migration's file: two new tables, `object_cells` and `unlisted_tree`.
pub const L2_CELLS_SQL: &str = include_str!("../migrations/0005_l2_cells.sql");

/// The last uses' migration's number.
pub const PACK_USE_VERSION: u32 = 6;

/// The last uses' migration's name in `schema_version`.
pub const PACK_USE_NAME: &str = "pack_use";

/// The last uses' migration's file: a column of `pack`, `used_us`, its index, and one new table,
/// `pack_evicting`.
pub const PACK_USE_SQL: &str = include_str!("../migrations/0006_pack_use.sql");

/// The migration of the order of the packs of no use: its number.
pub const PACK_UNUSED_VERSION: u32 = 7;

/// The migration of the order of the packs of no use: its name in `schema_version`.
pub const PACK_UNUSED_NAME: &str = "pack_unused";

/// The migration of the order of the packs of no use: its file, one new partial index of
/// `pack`, `pack_unused`.
pub const PACK_UNUSED_SQL: &str = include_str!("../migrations/0007_pack_unused.sql");

/// The migration's file.
pub const SQL: &str = include_str!("../migrations/0002_pack_index.sql");

/// The pack index's migration.
///
/// # Panics
/// When the file fails its own lint (a test refuses that, so a release never ships one).
#[must_use]
pub fn migration() -> Migration {
    Migration::new(VERSION, NAME, SQL).expect("the pack index migration lints")
}

/// The action cache's migration.
///
/// # Panics
/// When the file fails its own lint (a test refuses that, so a release never ships one).
#[must_use]
pub fn action_cache_migration() -> Migration {
    Migration::new(ACTION_CACHE_VERSION, ACTION_CACHE_NAME, ACTION_CACHE_SQL)
        .expect("the action cache migration lints")
}

/// The Directory rows' migration.
///
/// # Panics
/// When the file fails its own lint (a test refuses that, so a release never ships one).
#[must_use]
pub fn directory_migration() -> Migration {
    Migration::new(DIRECTORY_VERSION, DIRECTORY_NAME, DIRECTORY_SQL)
        .expect("the directory migration lints")
}

/// The L2 cells' migration.
///
/// # Panics
/// When the file fails its own lint (a test refuses that, so a release never ships one).
#[must_use]
pub fn l2_cells_migration() -> Migration {
    Migration::new(L2_CELLS_VERSION, L2_CELLS_NAME, L2_CELLS_SQL)
        .expect("the L2 cells migration lints")
}

/// The last uses' migration.
///
/// # Panics
/// When the file fails its own lint (a test refuses that, so a release never ships one).
#[must_use]
pub fn pack_use_migration() -> Migration {
    Migration::new(PACK_USE_VERSION, PACK_USE_NAME, PACK_USE_SQL)
        .expect("the last uses migration lints")
}

/// The migration of the order of the packs of no use.
///
/// # Panics
/// When the file fails its own lint (a test refuses that, so a release never ships one).
#[must_use]
pub fn pack_unused_migration() -> Migration {
    Migration::new(PACK_UNUSED_VERSION, PACK_UNUSED_NAME, PACK_UNUSED_SQL)
        .expect("the unused order migration lints")
}

/// The migrations a kbf release embeds, in order: the state store's up to
/// [`STATE_STORE_UPTO`], then this crate's own.
///
/// # Panics
/// When [`migration`] does not continue the numbering of the state store's (a test refuses
/// that).
#[must_use]
pub fn embedded() -> Vec<Migration> {
    let state = schema::embedded()
        .into_iter()
        .filter(|m| m.version() <= STATE_STORE_UPTO)
        .collect();
    schema::extend(
        state,
        [
            migration(),
            action_cache_migration(),
            directory_migration(),
            l2_cells_migration(),
            pack_use_migration(),
            pack_unused_migration(),
        ],
    )
    .expect("the migrations are numbered")
}

/// The newest schema version a kbf release embeds.
#[must_use]
pub fn latest() -> u32 {
    PACK_UNUSED_VERSION
}

/// The schema step a kbf release runs before its unit starts (`kbf boot-check`).
#[must_use]
pub fn boot_step(config: PostgresConfig) -> BootStep {
    BootStep::new(config, embedded(), LOCK_WAIT)
}

/// A new database on the test server with the schema a kbf release embeds ([`embedded`])
/// applied, in the default schema a flag-opened store lives in. Test support (feature
/// `test-database`).
///
/// # Panics
/// As [`kbf_state::postgres::test_database`].
#[cfg(feature = "test-database")]
#[must_use]
pub fn test_database() -> kbf_state::postgres::TestDatabase {
    let database = kbf_state::postgres::TestDatabase::empty();
    let config = PostgresConfig::parse(&database.url()).expect("the test database URL parses");
    // The installer creates the schema in a deployment; a test plays the installer.
    schema::apply(&config, &embedded(), latest()).expect("the test database takes the schema");
    database
}
