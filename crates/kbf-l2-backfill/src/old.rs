//! The pass over the older manifests (`--scope old-manifests`): every version 1 manifest and
//! version 2 tree list stored at `cas/l/<id>` that has no new manifest (the L2 list
//! `cas/l2/<id>`) beside it, and that the store says was written at least
//! `--older-than-minutes` before the run started, counted (a dry run) or deleted (an apply).
//!
//! Only manifest objects are deleted: the packs are not under `cas/l/`, and a whole object
//! there (a large blob, a file of the kbf base tree, a blob a tree names whole) is kept. The pass
//! lists `cas/l/` and `cas/l2/` in key order, joins them by id as the scan does, and keeps:
//!
//! - a name that is not 64 lowercase hex digits (`keys_not_ids`);
//! - an id with `cas/l2/<id>` (`with_new_manifest`);
//! - an object under 21 bytes, the shortest version 1 manifest (`too_small`), or over the
//!   longest tree list a reader takes (`too_large`);
//! - an object the listing gives no write time for (`no_time`), or written within
//!   `--older-than-minutes` of the run's start (`recent`);
//! - an object whose first 8 bytes begin neither a version 1 manifest as kbf writes one
//!   (`{"v":1,`) nor a version 2 tree list (its magic) (`not_manifests`);
//! - an object the pack index records a pack under: a large blob of the CAS (`blobs`);
//! - an object that begins a version 1 manifest and is over the longest one a reader takes
//!   (64 MiB), unread (`not_manifests`);
//! - an object that, read whole, is not a manifest tierstore reads under its key: its SHA-256
//!   is not the id, or tierstore's reader refuses it (`not_manifests`).
//!
//! A whole object whose bytes are themselves such a manifest (a build's file that is a tierstore
//! manifest, stored whole with no pack row) cannot be told from one, and is deleted with them;
//! a build that needs it again finds it missing and uploads it again.
//!
//! What is left is a manifest, counted `v1_manifests` or `v2_lists`; a dry run counts it in
//! `would_delete` and its bytes, and an apply deletes it. A call that fails (the index, a read,
//! a delete) keeps the object and is counted `failed`. An object the store no longer has when it
//! is read is `gone`.
//!
//! No record says when a manifest was last read: a node reads it through its own cache, and the
//! store keeps the time of its first write only (a create-only write of a key it holds changes
//! nothing). So a manifest written before the window and handed to a job since may be deleted.
//! That job's start is refused (no tree list at its key, or a manifest the store does not have),
//! and the frontend writes its tree again; the run spends no attempt of the operation.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use kbf_front::action_tree::Sleeper;
use kbf_front::large_backfill::LargeStore;
use kbf_objstore::{ObjectKey, ObjectStoreError};
use kbf_pack_index::PackIndex;
use tierstore::{
    MAX_MANIFEST_BYTES, MAX_TREE_LIST_BYTES, TreeDigest, TreeListV2, is_tree_list_v2,
    parse_manifest,
};

use crate::cli::Mode;
use crate::error::Error;
use crate::pace::{Clock, Pace};
use crate::report::OldManifests;
use crate::scan::{Keys, LISTS, PROBE_BYTES, SIDECARS, is_id, sidecar_of};
use crate::store::{Listed, Stores};

/// The shortest version 1 manifest, `{"v":1,"children":[]}`: nothing shorter is a manifest.
pub const MIN_MANIFEST_BYTES: u64 = 21;

/// How a version 1 manifest kbf writes begins (the action tree's writer and the kbf base tree).
const V1_START: &[u8] = br#"{"v":1,"#;

/// What the pass needs besides the index and the stores.
pub struct Settings {
    /// What the run does.
    pub mode: Mode,
    /// An object written less than this before `now` is kept.
    pub older_than: Duration,
    /// When the run started.
    pub now: SystemTime,
    /// Spaces the reads and the deletes.
    pub pace: Pace,
    /// The most manifests to handle.
    pub limit: Option<u64>,
    /// Resume after this id.
    pub start_after: Option<String>,
}

/// Which older format a manifest is in.
#[derive(Clone, Copy)]
enum Kind {
    V1,
    V2,
}

/// What the first bytes of an object said.
enum Probed {
    Manifest(Kind),
    Not,
    Gone,
    Failed(String),
}

/// What an object read whole came to.
enum Whole {
    Manifest(u64),
    Not,
    Gone,
    Failed(String),
}

/// What handling an object calls on.
struct Others<'a> {
    mode: Mode,
    index: &'a dyn PackIndex,
    store: &'a dyn LargeStore,
    clock: &'a dyn Clock,
    sleeper: &'a dyn Sleeper,
}

/// Milliseconds since the Unix epoch of `time`; 0 for a time before it.
fn millis(time: SystemTime) -> u64 {
    let since = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
}

/// The pass. `report` is filled as it goes, so a failure leaves the counts of the keys done.
///
/// # Errors
/// [`Error::Failed`] when a page of either prefix cannot be listed.
pub async fn run(
    settings: Settings,
    index: &Arc<dyn PackIndex>,
    stores: &Stores,
    clock: &dyn Clock,
    sleeper: &dyn Sleeper,
    report: &mut OldManifests,
) -> Result<(), Error> {
    let Settings {
        mode,
        older_than,
        now,
        mut pace,
        limit,
        start_after,
    } = settings;
    let now_ms = millis(now);
    let window_ms = u64::try_from(older_than.as_millis()).unwrap_or(u64::MAX);
    let resume = |prefix: &str| start_after.as_ref().map(|id| format!("{prefix}{id}"));
    let mut lists = Keys::new(stores.lister.as_ref(), LISTS, resume(LISTS));
    let mut sides = Keys::new(stores.lister.as_ref(), SIDECARS, resume(SIDECARS));
    let with = Others {
        mode,
        index: index.as_ref(),
        store: stores.store.as_ref(),
        clock,
        sleeper,
    };
    loop {
        let Some(entry) = lists.peek().await? else {
            report.finished = true;
            return Ok(());
        };
        lists.pop();
        report.keys_listed += 1;
        let tail = entry.key.as_str().strip_prefix(LISTS).unwrap_or_default();
        if !is_id(tail) {
            report.keys_not_ids += 1;
            continue;
        }
        let id = tail.to_owned();
        let has_new = sidecar_of(&mut sides, &id).await?;
        report.last_key = Some(id.clone());
        if has_new {
            report.with_new_manifest += 1;
        } else if entry.size < MIN_MANIFEST_BYTES {
            report.too_small += 1;
        } else if entry.size > MAX_TREE_LIST_BYTES as u64 {
            report.too_large += 1;
        } else {
            match entry.written_ms {
                None => report.no_time += 1,
                Some(written) if now_ms.saturating_sub(written) < window_ms => report.recent += 1,
                Some(_) => {
                    candidate(&id, &entry, &with, &mut pace, report).await;
                    let found = report.v1_manifests + report.v2_lists;
                    if limit.is_some_and(|limit| found >= limit) {
                        return Ok(());
                    }
                }
            }
        }
    }
}

/// An object old enough with no new manifest beside it: its first bytes are read; one that
/// begins a manifest and is no pack of the index is read whole and checked, then counted or
/// deleted.
async fn candidate(
    id: &str,
    entry: &Listed,
    with: &Others<'_>,
    pace: &mut Pace,
    report: &mut OldManifests,
) {
    let key = &entry.key;
    pace.wait(with.clock, with.sleeper).await;
    report.probed += 1;
    let kind = match probe(with.store, key).await {
        Probed::Manifest(kind) => kind,
        Probed::Not => {
            report.not_manifests += 1;
            return;
        }
        Probed::Gone => {
            report.gone += 1;
            return;
        }
        Probed::Failed(detail) => {
            report.failed += 1;
            report.problem(id, "failed", detail);
            return;
        }
    };
    if matches!(kind, Kind::V1) && entry.size > MAX_MANIFEST_BYTES as u64 {
        report.not_manifests += 1;
        return;
    }
    match with.index.pack(key.as_str()) {
        Ok(None) => {}
        Ok(Some(_)) => {
            report.blobs += 1;
            return;
        }
        Err(error) => {
            report.failed += 1;
            report.problem(
                id,
                "failed",
                format!("asking the pack index for {key}: {error}"),
            );
            return;
        }
    }
    let bytes = match whole(with.store, key, entry.size, id, kind).await {
        Whole::Manifest(bytes) => bytes,
        Whole::Not => {
            report.not_manifests += 1;
            return;
        }
        Whole::Gone => {
            report.gone += 1;
            return;
        }
        Whole::Failed(detail) => {
            report.failed += 1;
            report.problem(id, "failed", detail);
            return;
        }
    };
    match kind {
        Kind::V1 => report.v1_manifests += 1,
        Kind::V2 => report.v2_lists += 1,
    }
    if with.mode == Mode::DryRun {
        report.would_delete += 1;
        report.would_delete_bytes += bytes;
        return;
    }
    pace.wait(with.clock, with.sleeper).await;
    match with.store.delete(key).await {
        Ok(()) => {
            report.deleted += 1;
            report.deleted_bytes += bytes;
        }
        Err(error) => {
            report.failed += 1;
            report.problem(id, "failed", format!("deleting {key}: {error}"));
        }
    }
}

/// Reads the first 8 bytes of `key`: the magic of a version 2 list, or the start of a version 1
/// manifest.
async fn probe(store: &dyn LargeStore, key: &ObjectKey) -> Probed {
    match store.read_range(key, 0, PROBE_BYTES).await {
        Ok(bytes) if is_tree_list_v2(&bytes) => Probed::Manifest(Kind::V2),
        Ok(bytes) if bytes.starts_with(V1_START) => Probed::Manifest(Kind::V1),
        Ok(_) => Probed::Not,
        Err(ObjectStoreError::NotFound(_)) => Probed::Gone,
        Err(error) => Probed::Failed(format!("reading the first bytes of {key}: {error}")),
    }
}

/// Reads `key` whole and checks that it is a manifest of `kind` that tierstore reads under the
/// id `id`: its SHA-256 is the id, and tierstore's reader of that format takes it.
async fn whole(store: &dyn LargeStore, key: &ObjectKey, len: u64, id: &str, kind: Kind) -> Whole {
    let bytes = match store.read_range(key, 0, len).await {
        Ok(bytes) => bytes,
        Err(ObjectStoreError::NotFound(_)) => return Whole::Gone,
        Err(error) => return Whole::Failed(format!("reading {key}: {error}")),
    };
    let digest = TreeDigest::of(&bytes);
    let read = digest.to_string() == id
        && match kind {
            Kind::V1 => parse_manifest(&bytes, &digest).is_ok(),
            Kind::V2 => TreeListV2::open(&bytes).is_ok(),
        };
    if read {
        Whole::Manifest(bytes.len() as u64)
    } else {
        Whole::Not
    }
}
