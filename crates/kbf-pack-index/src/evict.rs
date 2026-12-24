//! What eviction from the pack store reads from the index and writes to it: the bytes the
//! index holds ([`Held`]), the packs least recently used ([`Cold`]), what forgetting one came to
//! ([`Evicted`]) and the objects forgotten and not deleted yet ([`Evicting`]).
//!
//! A pack's last use is written when it is recorded, recorded again, and found by
//! [`crate::PackIndex::locate`] or [`crate::PackIndex::find_missing`], at most once a
//! [`USE_QUANTUM`]: a use within the quantum of the last one written writes nothing, so a pack
//! read a thousand times a minute is written once. A tree list (an object of no blobs that an
//! action's input tree is listed in) is recorded as a pack of no blobs under [`TREE_WRITER`],
//! so it is counted and evicted as packs are.

use std::time::Duration;

/// How long after a pack's last recorded use another use writes nothing. Eviction spares
/// what was used far longer ago than this, so the error it allows is small beside the spare.
pub const USE_QUANTUM: Duration = Duration::from_secs(60);

/// The writer a tree list is recorded under: an object of no blobs that eviction counts.
pub const TREE_WRITER: &str = "tree";

/// The objects the index holds, and their bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Held {
    /// Recorded packs (tree lists among them) and objects being evicted.
    pub objects: u64,
    /// Their bytes, as they were recorded.
    pub bytes: u64,
}

/// A pack [`crate::PackIndex::coldest`] lists.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cold {
    /// The pack's key in the object store.
    pub key: String,
    /// Its length in bytes.
    pub size: u64,
    /// Whether it is a tree list: a pack of no blobs, whose L2 sidecar goes with it.
    pub tree: bool,
    /// Its last use, in microseconds of the index's clock; `None` when an earlier release
    /// recorded it, which wrote none.
    pub used_us: Option<i64>,
}

/// What [`crate::PackIndex::evict_pack`] came to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Evicted {
    /// The pack's rows are gone and its key is being evicted; `rows` is how many blob rows.
    Forgotten {
        /// The blob rows removed.
        rows: usize,
    },
    /// The pack was used within the age asked: nothing was changed.
    Used,
    /// No pack is recorded under the key: nothing was changed.
    NotRecorded,
}

/// An object whose rows are forgotten and whose object may still be in the store.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Evicting {
    /// The object's key.
    pub key: String,
    /// Its length in bytes, as it was recorded.
    pub size: u64,
    /// Whether it is a tree list, whose L2 sidecar is deleted with it.
    pub tree: bool,
}
