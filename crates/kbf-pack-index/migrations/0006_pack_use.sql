-- kbf-migration: expand
-- What eviction from the pack store reads and keeps: when each pack was last used, and the
-- objects whose rows are forgotten and whose objects are not deleted yet. The column is new
-- and may be empty (a row an earlier release wrote has no recorded use), and the table is new,
-- outside kv, feed and the commit head like the pack index's. Names are unqualified; the
-- runner sets the search path to the store's schema.
--
-- pack.used_us: the store's clock when the pack was last used (recorded, found by a lookup or
-- a question of which blobs are missing), written at most once a minute. Eviction takes the
-- packs with no recorded use first, then the least recently used, and the index serves that
-- order.
--
-- pack_evicting: one row per object whose pack row and blob rows are forgotten and whose
-- object is not deleted yet. It goes in with the forget, in one transaction, and comes out
-- once the delete succeeded, so a delete cut short is finished by the next round; a key with
-- a row here is not recorded again. `tree` says the object is a tree list (a pack of no
-- blobs), whose L2 sidecar goes with it. `forgotten_us` is the store's clock at the forget.
ALTER TABLE pack ADD COLUMN used_us bigint;
CREATE INDEX pack_use ON pack (used_us NULLS FIRST, pack_id);
CREATE TABLE pack_evicting (
    key text PRIMARY KEY,
    size bigint NOT NULL,
    tree boolean NOT NULL,
    forgotten_us bigint NOT NULL);
