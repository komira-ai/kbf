//! The last uses and the objects being evicted of the in-memory index: a field of each pack row
//! and a map beside the pack maps, changed under the same lock.

use std::collections::BTreeSet;

use super::{PackRow, State};
use crate::evict::{Cold, Evicted, Evicting, Held, USE_QUANTUM};
use crate::{BlobDigest, micros};

/// Writes `now` as the last use of the pack under `key`, unless its last use is within
/// [`USE_QUANTUM`] of `now`.
pub(super) fn used(state: &mut State, key: &str, now: i64) {
    let stale = now.saturating_sub(micros(USE_QUANTUM));
    if let Some(row) = state.packs.get_mut(key)
        && row.used_us < stale
    {
        row.used_us = now;
    }
}

/// Writes `now` as a use of every pack one of `digests` lies in, as [`used`] does.
pub(super) fn found(state: &mut State, digests: &[BlobDigest], now: i64) {
    let packs: BTreeSet<String> = digests
        .iter()
        .filter_map(|digest| state.blobs.get(digest))
        .map(|row| row.pack.clone())
        .collect();
    for key in packs {
        used(state, &key, now);
    }
}

/// [`crate::PackIndex::held`] on the index's state.
pub(super) fn held(state: &State) -> Held {
    let packs = state.packs.values().map(|row| row.info.size);
    let evicting = state.evicting.values().map(|(_, e)| e.size);
    let sizes: Vec<u64> = packs.chain(evicting).collect();
    Held {
        objects: u64::try_from(sizes.len()).unwrap_or(u64::MAX),
        bytes: sizes
            .iter()
            .fold(0_u64, |sum, size| sum.saturating_add(*size)),
    }
}

/// [`crate::PackIndex::coldest`] on the index's state: the packs last used at or before
/// `cutoff`. Every pack here has a recorded use, so whether those with none are asked for
/// changes nothing.
pub(super) fn coldest(state: &State, cutoff: i64, limit: usize) -> Vec<Cold> {
    let mut cold: Vec<&PackRow> = state
        .packs
        .values()
        .filter(|row| row.used_us <= cutoff)
        .collect();
    cold.sort_by_key(|row| (row.used_us, row.id));
    cold.into_iter()
        .take(limit)
        .map(|row| Cold {
            key: row.info.key.clone(),
            size: row.info.size,
            tree: row.info.blob_count == 0,
            used_us: Some(row.used_us),
        })
        .collect()
}

/// [`crate::PackIndex::evict_pack`] on the index's state: the pack under `key` is forgotten
/// when it was last used at or before `cutoff`, and noted as being evicted at `now`.
pub(super) fn evict(state: &mut State, key: &str, cutoff: i64, now: i64) -> Evicted {
    let Some(row) = state.packs.get(key) else {
        return Evicted::NotRecorded;
    };
    if row.used_us > cutoff {
        return Evicted::Used;
    }
    let evicting = Evicting {
        key: key.to_owned(),
        size: row.info.size,
        tree: row.info.blob_count == 0,
    };
    let before = state.blobs.len();
    state.blobs.retain(|_, blob| blob.pack != key);
    let rows = before - state.blobs.len();
    state.packs.remove(key);
    state.cells.remove(key);
    state.evicting.insert(key.to_owned(), (now, evicting));
    Evicted::Forgotten { rows }
}

/// [`crate::PackIndex::evicting`] on the index's state: the earliest forgotten first, then by
/// key.
pub(super) fn evicting(state: &State, limit: usize) -> Vec<Evicting> {
    let mut all: Vec<&(i64, Evicting)> = state.evicting.values().collect();
    all.sort_by(|a, b| (a.0, &a.1.key).cmp(&(b.0, &b.1.key)));
    all.into_iter()
        .take(limit)
        .map(|(_, e)| e.clone())
        .collect()
}
