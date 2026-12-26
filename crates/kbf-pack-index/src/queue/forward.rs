//! [`Queued`] as the index it is in front of: every call of [`PackIndex`] and [`ActionStore`]
//! goes to the inner index in its turn ([`Queued::in_turn`]), and again in the turn it gets back
//! when the server refuses it a connection, and the three lookups a burst of cache hits repeats
//! may take the answer of the same lookup still waiting ([`Queued::shared`]).

use std::time::Duration;

use super::{QueueStats, Queued};
use crate::action::{ActionEntry, ActionPut, ActionStore};
use crate::cells::{LivePack, ObjectCells, Unlisted};
use crate::directory::NewDirectory;
use crate::evict::{Cold, Evicted, Evicting, Held, HeldTree, TreesHeld};
use crate::{BlobDigest, Forgot, Location, NewPack, PackIndex, PackIndexError, PackInfo, Recorded};

impl<I: PackIndex> PackIndex for Queued<I> {
    fn record_pack(&self, pack: &NewPack) -> Result<Recorded, PackIndexError> {
        self.in_turn(|| self.inner.record_pack(pack))
    }

    fn pack(&self, key: &str) -> Result<Option<PackInfo>, PackIndexError> {
        self.in_turn(|| self.inner.pack(key))
    }

    fn locate(&self, digests: &[BlobDigest]) -> Result<Vec<Option<Location>>, PackIndexError> {
        let asked = digests.to_vec();
        self.shared(&self.locates, asked, || self.inner.locate(digests))
    }

    fn find_missing(&self, digests: &[BlobDigest]) -> Result<Vec<BlobDigest>, PackIndexError> {
        let asked = digests.to_vec();
        self.shared(&self.missing, asked, || self.inner.find_missing(digests))
    }

    fn touch(&self, digests: &[BlobDigest]) -> Result<usize, PackIndexError> {
        self.in_turn(|| self.inner.touch(digests))
    }

    fn dead_packs(&self, grace: Duration, limit: usize) -> Result<Vec<PackInfo>, PackIndexError> {
        self.in_turn(|| self.inner.dead_packs(grace, limit))
    }

    fn unreferenced_keys(&self, keys: &[String]) -> Result<Vec<String>, PackIndexError> {
        self.in_turn(|| self.inner.unreferenced_keys(keys))
    }

    fn drop_location(&self, digest: &BlobDigest, pack_key: &str) -> Result<bool, PackIndexError> {
        self.in_turn(|| self.inner.drop_location(digest, pack_key))
    }

    fn forget_pack(&self, pack_key: &str, min_age: Duration) -> Result<Forgot, PackIndexError> {
        self.in_turn(|| self.inner.forget_pack(pack_key, min_age))
    }

    fn directories(&self, digests: &[BlobDigest]) -> Result<Vec<Option<Vec<u8>>>, PackIndexError> {
        self.in_turn(|| self.inner.directories(digests))
    }

    fn record_directories(&self, directories: &[NewDirectory]) -> Result<usize, PackIndexError> {
        self.in_turn(|| self.inner.record_directories(directories))
    }

    fn object_cells(&self, keys: &[String]) -> Result<Vec<Option<ObjectCells>>, PackIndexError> {
        self.in_turn(|| self.inner.object_cells(keys))
    }

    fn record_cells(&self, key: &str, cells: &ObjectCells) -> Result<bool, PackIndexError> {
        self.in_turn(|| self.inner.record_cells(key, cells))
    }

    fn record_unlisted(&self, tree: &[u8; 32]) -> Result<(), PackIndexError> {
        self.in_turn(|| self.inner.record_unlisted(tree))
    }

    fn unlisted(
        &self,
        within: Duration,
        after: Option<&[u8; 32]>,
        limit: usize,
    ) -> Result<Vec<Unlisted>, PackIndexError> {
        self.in_turn(|| self.inner.unlisted(within, after, limit))
    }

    fn drop_unlisted(&self, tree: &[u8; 32]) -> Result<bool, PackIndexError> {
        self.in_turn(|| self.inner.drop_unlisted(tree))
    }

    fn live_packs(
        &self,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<LivePack>, PackIndexError> {
        self.in_turn(|| self.inner.live_packs(after, limit))
    }

    fn held(&self) -> Result<Held, PackIndexError> {
        self.in_turn(|| self.inner.held())
    }

    fn coldest(
        &self,
        unused_for: Duration,
        never_used: bool,
        limit: usize,
    ) -> Result<Vec<Cold>, PackIndexError> {
        self.in_turn(|| self.inner.coldest(unused_for, never_used, limit))
    }

    fn evict_pack(&self, key: &str, unused_for: Duration) -> Result<Evicted, PackIndexError> {
        self.in_turn(|| self.inner.evict_pack(key, unused_for))
    }

    fn evicting(&self, limit: usize) -> Result<Vec<Evicting>, PackIndexError> {
        self.in_turn(|| self.inner.evicting(limit))
    }

    fn evicted(&self, key: &str) -> Result<bool, PackIndexError> {
        self.in_turn(|| self.inner.evicted(key))
    }

    fn hold_trees(&self, trees: &[HeldTree]) -> Result<TreesHeld, PackIndexError> {
        self.in_turn(|| self.inner.hold_trees(trees))
    }

    fn queue_stats(&self) -> Option<QueueStats> {
        Some(self.stats())
    }
}

impl<I: ActionStore> ActionStore for Queued<I> {
    fn get_action(&self, action: &BlobDigest) -> Result<Option<ActionEntry>, PackIndexError> {
        self.shared(&self.actions, *action, || self.inner.get_action(action))
    }

    fn put_action(
        &self,
        action: &BlobDigest,
        result: &[u8],
        packs: &[NewPack],
    ) -> Result<ActionPut, PackIndexError> {
        self.in_turn(|| self.inner.put_action(action, result, packs))
    }

    fn delete_action(&self, action: &BlobDigest) -> Result<bool, PackIndexError> {
        self.in_turn(|| self.inner.delete_action(action))
    }
}
