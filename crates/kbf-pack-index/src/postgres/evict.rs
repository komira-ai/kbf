//! Eviction on Postgres: the calls of [`crate::evict`] for [`PostgresPackIndex`], over the
//! `used_us` column of `pack` and the `pack_evicting` table of the state schema (migration 6,
//! [`crate::schema`]) and the `pack_unused` index (migration 7), and the statements that write a
//! pack's last use.
//!
//! **One statement per call.** An eviction is one statement: it locks the pack's row, and only
//! when the pack was not used within the age asked deletes its blob rows, its cell row and its
//! row and inserts its key into `pack_evicting`. A use that committed meanwhile is the row it
//! locks, so a pack used while an eviction waited on its row is kept.
//!
//! **A use takes no wait.** The statements of [`crate::PackIndex::locate`] and
//! [`crate::PackIndex::find_missing`] write the last use of the packs they find in the same
//! statement, only of the packs whose use is older than [`USE_QUANTUM`] (so a pack read often
//! is written once a quantum), locking them in id order and skipping a row another
//! transaction holds: a read never waits on a write, and two never wait on each other.
//!
//! **A schema before migration 6.** [`PostgresPackIndex::open`] reads whether the schema has
//! `pack_evicting` ([`USES`]). On one that has not, a record, `locate` and `find_missing` run
//! the release before's statements ([`LOCATE_BEFORE_USES`], [`MISSING_BEFORE_USES`]), which
//! write no use, and the eviction calls are [`PackIndexError::NotMigrated`]: a release runs on a
//! database its installer has not migrated yet, and evicts once it has and the index is
//! opened again. On a schema at migration 6, which has no `pack_unused`, every call works and
//! [`COLDEST`] answers as on migration 7, reading the whole table for the packs of no use.

use std::collections::BTreeSet;
use std::time::Duration;

use postgres::types::ToSql;

use super::action::failed_on_table;
use super::{Conn, PostgresPackIndex, big, failed, unbig};
use crate::evict::{Cold, Evicted, Evicting, Held, HeldTree, TREE_WRITER, TreesHeld, USE_QUANTUM};
use crate::{PackIndexError, check_batch, micros, micros_of};

/// The common table expressions that write a use of the packs of the blobs `$1` hashes, `$2`
/// sizes name: `$3` the time (null for the database's clock), `$4` the quantum. The statement
/// they open reads the blobs as they were before it.
macro_rules! using {
    ($($rest:literal),* $(,)?) => {
        concat!(
            "WITH n AS (SELECT coalesce($3::bigint, ",
            "floor(extract(epoch from clock_timestamp()) * 1000000)::bigint) AS now), ",
            "l AS (SELECT p.pack_id FROM pack p, n WHERE p.pack_id IN (SELECT b.pack_id ",
            "FROM blob b JOIN UNNEST($1::bytea[], $2::bigint[]) AS r(hash, size) ",
            "ON b.hash = r.hash AND b.size = r.size) ",
            "AND (p.used_us IS NULL OR p.used_us < n.now - $4::bigint) ",
            "ORDER BY p.pack_id FOR NO KEY UPDATE OF p SKIP LOCKED), ",
            "u AS (UPDATE pack SET used_us = n.now FROM l, n WHERE pack.pack_id = l.pack_id) ",
            $($rest),*
        )
    };
}

/// Whether the schema has the last uses: `pack_evicting`, which migration 6 creates with
/// `pack.used_us`.
pub(super) const USES: &str = "SELECT to_regclass('pack_evicting') IS NOT NULL";

/// [`LOCATE`] on a schema before migration 6: `$1` hashes, `$2` sizes, and no use written.
pub(super) const LOCATE_BEFORE_USES: &str = concat!(
    "SELECT r.ord, p.key, b.off, b.size, b.last_touch_us ",
    "FROM UNNEST($1::bytea[], $2::bigint[]) ",
    "WITH ORDINALITY AS r(hash, size, ord) ",
    "JOIN blob b ON b.hash = r.hash AND b.size = r.size ",
    "JOIN pack p ON p.pack_id = b.pack_id"
);

/// [`MISSING`] on a schema before migration 6: `$1` hashes, `$2` sizes, and no use written.
pub(super) const MISSING_BEFORE_USES: &str = concat!(
    "SELECT r.ord FROM UNNEST($1::bytea[], $2::bigint[]) ",
    "WITH ORDINALITY AS r(hash, size, ord) ",
    "WHERE NOT EXISTS (SELECT 1 FROM blob b WHERE b.hash = r.hash AND b.size = r.size) ",
    "ORDER BY r.ord"
);

/// `$1` hashes, `$2` sizes, `$3` the time, `$4` the quantum: for each digest that has a row,
/// its place in the question, its pack's key, offset, length and touch time.
pub(super) const LOCATE: &str = using!(
    "SELECT r.ord, p.key, b.off, b.size, b.last_touch_us ",
    "FROM UNNEST($1::bytea[], $2::bigint[]) ",
    "WITH ORDINALITY AS r(hash, size, ord) ",
    "JOIN blob b ON b.hash = r.hash AND b.size = r.size ",
    "JOIN pack p ON p.pack_id = b.pack_id",
);

/// `$1` hashes, `$2` sizes, `$3` the time, `$4` the quantum: the place in the question of
/// each digest without a row.
pub(super) const MISSING: &str = using!(
    "SELECT r.ord FROM UNNEST($1::bytea[], $2::bigint[]) ",
    "WITH ORDINALITY AS r(hash, size, ord) ",
    "WHERE NOT EXISTS (SELECT 1 FROM blob b WHERE b.hash = r.hash AND b.size = r.size) ",
    "ORDER BY r.ord",
);

/// `$1` key, `$2` the time, `$3` the quantum: a record of a pack recorded before is a use, by
/// `record_pack` or by a put of an action result that names it.
pub(super) const USED: &str = concat!(
    "UPDATE pack SET used_us = $2::bigint WHERE key = $1 ",
    "AND (used_us IS NULL OR used_us < $2::bigint - $3::bigint)"
);

/// `$1` key: whether the key's object is being evicted.
pub(super) const EVICTING_KEY: &str = "SELECT EXISTS (SELECT 1 FROM pack_evicting WHERE key = $1)";

/// The objects and bytes of the recorded packs and of the objects being evicted.
const HELD: &str = concat!(
    "SELECT (SELECT count(*) FROM pack) + (SELECT count(*) FROM pack_evicting), ",
    "(coalesce((SELECT sum(size) FROM pack), 0) ",
    "+ coalesce((SELECT sum(size) FROM pack_evicting), 0))::bigint"
);

/// `$1` the latest last use (or, of no use, write) listed, `$2` whether packs of no use are
/// listed, `$3` the limit. The packs of no use come first, oldest written first (the order of
/// the partial index `pack_unused`, migration 7), then the others by last use (the order of
/// `pack_use`, migration 6), each in `pack_id` order at one time. Each branch reads the first
/// `$3` of its own index and the outer sort orders at most twice `$3` rows. On a schema before
/// migration 7 the first branch reads `pack` whole, and answers the same.
const COLDEST: &str = concat!(
    "SELECT key, size, blob_count, used_us FROM (",
    "(SELECT key, size, blob_count, used_us, created_us AS last, pack_id FROM pack ",
    "WHERE used_us IS NULL AND $2::boolean AND created_us <= $1::bigint ",
    "ORDER BY created_us, pack_id LIMIT $3::bigint) ",
    "UNION ALL ",
    "(SELECT key, size, blob_count, used_us, used_us AS last, pack_id FROM pack ",
    "WHERE used_us IS NOT NULL AND used_us <= $1::bigint ",
    "ORDER BY used_us NULLS FIRST, pack_id LIMIT $3::bigint)",
    ") c ORDER BY used_us IS NOT NULL, last, pack_id LIMIT $3::bigint"
);

/// `$1` key, `$2` the time, `$3` the latest last use evicted: forgets the pack when its last
/// use (its record, with none) is at or before `$3`, and notes its key as being evicted;
/// answers whether the key is recorded, whether it was evicted, and how many blob rows went.
const EVICT: &str = concat!(
    "WITH p AS (SELECT pack_id, key, size, blob_count, coalesce(used_us, created_us) AS last ",
    "FROM pack WHERE key = $1 FOR UPDATE), ",
    "o AS (SELECT pack_id, key, size, blob_count FROM p WHERE last <= $3::bigint), ",
    "d AS (DELETE FROM blob b USING o WHERE b.pack_id = o.pack_id RETURNING 1), ",
    "c AS (DELETE FROM object_cells x USING o WHERE x.key = o.key RETURNING 1), ",
    "k AS (DELETE FROM pack USING o WHERE pack.pack_id = o.pack_id RETURNING 1), ",
    "e AS (INSERT INTO pack_evicting (key, size, tree, forgotten_us) ",
    "SELECT key, size, blob_count = 0, $2::bigint FROM o ON CONFLICT (key) DO NOTHING ",
    "RETURNING 1) ",
    "SELECT (SELECT count(*) FROM p), (SELECT count(*) FROM o), (SELECT count(*) FROM d)"
);

/// `$1` the limit: the objects being evicted, the earliest forgotten first.
const EVICTING: &str =
    "SELECT key, size, tree FROM pack_evicting ORDER BY forgotten_us, key LIMIT $1::bigint";

/// `$1` key.
const EVICTED: &str = "DELETE FROM pack_evicting WHERE key = $1";

/// `$1` keys, `$2` sizes, `$3` times written, `$4` the tree writer: records each key no object
/// is recorded under and no eviction holds as a tree list of no use, and grows a recorded tree
/// list's size to the size given; a row for each, true when it was recorded now. The keys are
/// taken in key order, so two holds never wait on each other in a cycle.
const HOLD_TREES: &str = concat!(
    "INSERT INTO pack (key, writer, size, created_us, blob_count, live_blobs, used_us) ",
    "SELECT t.key, $4::text, t.size, t.written, 0, 0, NULL ",
    "FROM UNNEST($1::text[], $2::bigint[], $3::bigint[]) AS t(key, size, written) ",
    "WHERE NOT EXISTS (SELECT 1 FROM pack_evicting e WHERE e.key = t.key) ",
    "ORDER BY t.key ",
    "ON CONFLICT (key) DO UPDATE SET size = EXCLUDED.size ",
    "WHERE pack.blob_count = 0 AND pack.size < EXCLUDED.size ",
    "RETURNING xmax = 0"
);

impl PostgresPackIndex {
    /// [`PackIndexError::NotMigrated`] on a schema before migration 6, for the eviction calls.
    pub(super) fn migrated(&self) -> Result<(), PackIndexError> {
        if self.uses {
            Ok(())
        } else {
            Err(PackIndexError::NotMigrated)
        }
    }

    /// The injected clock's time, for the statements that read the database's when it is
    /// null.
    pub(super) fn injected_now(&self) -> Option<i64> {
        self.clock.as_ref().map(|clock| micros_of(clock.now()))
    }

    /// Whether the key's object is being evicted, inside the record's transaction: read after
    /// the pack's row is inserted, so an eviction that committed while the insert waited on the
    /// key is seen.
    pub(super) fn refuse_evicting(client: &mut Conn, key: &str) -> Result<(), PackIndexError> {
        let row = client.query_one(EVICTING_KEY, &[&key]);
        let evicting: bool = row.map_err(failed_on_table)?.get(0);
        if evicting {
            return Err(PackIndexError::Evicting {
                key: key.to_owned(),
            });
        }
        Ok(())
    }

    /// Writes a use of the pack under `key`, once its record has found it recorded before.
    pub(super) fn record_use(&self, key: &str) -> Result<(), PackIndexError> {
        let mut session = self.session()?;
        let now = self.now(session.conn())?;
        let quantum = micros(USE_QUANTUM);
        let args: [&(dyn ToSql + Sync); 3] = [&key, &now, &quantum];
        session.conn().execute(USED, &args).map_err(failed)?;
        Ok(())
    }

    /// [`crate::PackIndex::held`].
    pub(super) fn read_held(&self) -> Result<Held, PackIndexError> {
        let mut session = self.session()?;
        let row = session.conn().query_one(HELD, &[]);
        let row = row.map_err(failed_on_table)?;
        Ok(Held {
            objects: unbig(row.get(0)),
            bytes: unbig(row.get(1)),
        })
    }

    /// [`crate::PackIndex::coldest`].
    pub(super) fn read_coldest(
        &self,
        unused_for: Duration,
        never_used: bool,
        limit: usize,
    ) -> Result<Vec<Cold>, PackIndexError> {
        check_batch(limit)?;
        let mut session = self.session()?;
        let now = self.now(session.conn())?;
        let latest = now.saturating_sub(micros(unused_for));
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let args: [&(dyn ToSql + Sync); 3] = [&latest, &never_used, &limit];
        let rows = session.conn().query(COLDEST, &args).map_err(failed)?;
        let cold = rows.iter().map(|row| {
            let blob_count: i32 = row.get(2);
            Cold {
                key: row.get(0),
                size: unbig(row.get(1)),
                tree: blob_count == 0,
                used_us: row.get(3),
            }
        });
        Ok(cold.collect())
    }

    /// [`crate::PackIndex::evict_pack`].
    pub(super) fn evict(&self, key: &str, unused_for: Duration) -> Result<Evicted, PackIndexError> {
        let mut session = self.session()?;
        let now = self.now(session.conn())?;
        let latest = now.saturating_sub(micros(unused_for));
        let args: [&(dyn ToSql + Sync); 3] = [&key, &now, &latest];
        let row = session.conn().query_one(EVICT, &args);
        let row = row.map_err(failed_on_table)?;
        let (recorded, old, removed): (i64, i64, i64) = (row.get(0), row.get(1), row.get(2));
        Ok(match (recorded, old) {
            (0, _) => Evicted::NotRecorded,
            (_, 0) => Evicted::Used,
            _ => Evicted::Forgotten {
                rows: usize::try_from(removed).unwrap_or(usize::MAX),
            },
        })
    }

    /// [`crate::PackIndex::evicting`].
    pub(super) fn read_evicting(&self, limit: usize) -> Result<Vec<Evicting>, PackIndexError> {
        check_batch(limit)?;
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let mut session = self.session()?;
        let rows = session.conn().query(EVICTING, &[&limit]);
        let rows = rows.map_err(failed_on_table)?;
        let evicting = rows.iter().map(|row| Evicting {
            key: row.get(0),
            size: unbig(row.get(1)),
            tree: row.get(2),
        });
        Ok(evicting.collect())
    }

    /// [`crate::PackIndex::evicted`].
    pub(super) fn delete_evicting(&self, key: &str) -> Result<bool, PackIndexError> {
        let mut session = self.session()?;
        let removed = session.conn().execute(EVICTED, &[&key]);
        Ok(removed.map_err(failed_on_table)? > 0)
    }

    /// [`crate::PackIndex::hold_trees`].
    pub(super) fn hold(&self, trees: &[HeldTree]) -> Result<TreesHeld, PackIndexError> {
        check_batch(trees.len())?;
        let mut seen = BTreeSet::new();
        let trees: Vec<&HeldTree> = trees
            .iter()
            .filter(|tree| seen.insert(tree.key.as_str()))
            .collect();
        let keys: Vec<&str> = trees.iter().map(|tree| tree.key.as_str()).collect();
        let sizes: Vec<i64> = trees.iter().map(|tree| big(tree.size)).collect();
        let written: Vec<i64> = trees.iter().map(|tree| tree.written_us).collect();
        let args: [&(dyn ToSql + Sync); 4] = [&keys, &sizes, &written, &TREE_WRITER];
        let mut session = self.session()?;
        let rows = session.conn().query(HOLD_TREES, &args).map_err(failed)?;
        let mut held = TreesHeld::default();
        for row in &rows {
            let recorded: bool = row.get(0);
            if recorded {
                held.recorded += 1;
            } else {
                held.grown += 1;
            }
        }
        Ok(held)
    }
}
