//! Eviction from the pack store: [`Packs::evict_round`], one round of the evictor a frontend
//! with no storage node runs ([`EvictPlan`]), and the record of each tree list a job is given,
//! so that it is counted and ranked as packs are.
//!
//! **What is evicted.** Every object the pack index records: the packs of client uploads and of
//! builds, large blobs (each recorded as a pack of one blob) and tree lists (recorded as packs
//! of no blobs, [`kbf_pack_index::evict::TREE_WRITER`]). A client can make each again: it
//! uploads a blob it is told is missing, an action whose output is missing is a cache miss and
//! runs again, and a job is given a tree list written anew. What the index does not record is
//! never deleted here (a base tree's objects among them).
//!
//! **When.** A round measures what the index holds ([`kbf_pack_index::PackIndex::held`]), the
//! objects recorded and those forgotten and not yet deleted. At [`EVICT_FROM_PERCENT`] of the
//! store's size or more, it evicts the least recently used until what is held is at most
//! [`EVICT_TO_PERCENT`]; a pack used within [`EvictPlan::spare`] (by default [`EVICT_SPARE`]) is
//! never evicted, and what is short of the target for that is reported ([`PackEvictRound::short`]).
//!
//! **Rows first.** Each object is forgotten in the index first, in one transaction that notes
//! its key as being evicted ([`kbf_pack_index::PackIndex::evict_pack`]): from then on a client
//! is told its blobs are missing and its key is not recorded again. Only then is the object
//! deleted, and its note removed ([`kbf_pack_index::PackIndex::evicted`]). A round that dies
//! between the two (a crash, a delete the store refuses) leaves the note, and the next round
//! deletes the objects of every note before it measures, so no object is left unrecorded and
//! undeleted.
//!
//! **One evictor.** Only the leading frontend evicts: [`EvictPlan::leading`] is asked before a
//! round and before each page of it.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use futures::stream::{self, StreamExt as _};
use kbf_objstore::{ObjectKey, ObjectStoreError};
use kbf_pack_index::evict::{Cold, Evicted, Evicting, TREE_WRITER, USE_QUANTUM};
use kbf_pack_index::{MAX_BATCH, NewPack, PackIndex, PackIndexError};

use super::store::{Packs, offload};

/// How long a client trusts the store's answer that it holds a blob: Buck2's `cas_ttl_secs`, as
/// kbf's client configurations set it.
pub const CLIENT_TRUST: Duration = Duration::from_secs(300);

/// What Buck2 adds to a blob's expiry before it asks after the blob again.
pub const TRUST_HEADROOM: Duration = Duration::from_secs(45 * 60);

/// No object used within this long is evicted: [`CLIENT_TRUST`] and [`TRUST_HEADROOM`], and the
/// [`USE_QUANTUM`] within which a use is not written, 51 minutes, so no blob a client still takes
/// as held is evicted under it: a client told a blob is present at most a quantum after its
/// pack's last written use trusts the answer for the trust and the headroom after that.
pub const EVICT_SPARE: Duration =
    Duration::from_secs(CLIENT_TRUST.as_secs() + TRUST_HEADROOM.as_secs() + USE_QUANTUM.as_secs());

/// A round evicts once what the index holds is this percent of the store's size or more...
pub const EVICT_FROM_PERCENT: u64 = 90;

/// ...and stops once it is this percent or less.
pub const EVICT_TO_PERCENT: u64 = 80;

/// The objects of a round being forgotten and deleted at once.
const DELETES_IN_FLIGHT: usize = 16;

/// The prefix of a tree list's key, and of its L2 sidecar's.
const LIST_PREFIX: &str = "cas/l/";
const SIDECAR_PREFIX: &str = "cas/l2/";

/// What a round of eviction goes by.
pub struct EvictPlan<'a> {
    /// The store's size in bytes, as kbf counts it (`--pack-store-size-bytes`).
    pub size: u64,
    /// No object used within this long is evicted.
    pub spare: Duration,
    /// Whether an object with no recorded use (one an earlier release recorded) may be
    /// evicted: not until this process has run for the spare, so that the uses an earlier
    /// release did not record cannot be within it.
    pub never_used: bool,
    /// Whether this frontend leads: asked before the round and before each page, and a round
    /// evicts only while it says true.
    pub leading: &'a (dyn Fn() -> bool + Send + Sync),
}

/// What a round did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PackEvictRound {
    /// The round ran: this frontend led.
    pub led: bool,
    /// The bytes the index held when the round measured: the objects recorded and those
    /// forgotten and not yet deleted.
    pub held: u64,
    /// The objects this round forgot and deleted.
    pub objects: u64,
    /// Their bytes.
    pub bytes: u64,
    /// The objects an earlier round forgot whose delete this round finished.
    pub finished: u64,
    /// The bytes still over the target that nothing could cover: every other object was used
    /// within the spare.
    pub short: u64,
}

/// Why a round ended early. What it did stays done and counted ([`Packs::evict_round`]), and
/// what it forgot and did not delete is finished by the next round.
#[derive(Debug, thiserror::Error)]
pub enum EvictError {
    /// The pack index failed.
    #[error("the pack index: {0}")]
    Index(#[from] PackIndexError),
    /// The store did not delete an object whose rows are forgotten.
    #[error("the pack store refused the delete of {key}: {source}")]
    Delete {
        /// The object's key.
        key: String,
        /// The store's answer.
        source: ObjectStoreError,
    },
}

impl Packs {
    /// One round of eviction, as [`EvictPlan`] says and the module describes: the deletes an
    /// earlier round left are finished, then, when the index holds [`EVICT_FROM_PERCENT`] of
    /// `plan.size` or more, the least recently used objects are forgotten and deleted until it
    /// holds [`EVICT_TO_PERCENT`] or less.
    ///
    /// The answer is what the round did, which stays done whether or not it ended early, and
    /// how it ended: an [`EvictError`] when the index failed or the store did not delete an
    /// object. A round that ends early still counts every delete that succeeded before it
    /// ended, those in flight with the one that failed among them.
    pub async fn evict_round(
        &self,
        plan: &EvictPlan<'_>,
    ) -> (PackEvictRound, Result<(), EvictError>) {
        let mut round = PackEvictRound::default();
        let ended = self.run_round(plan, &mut round).await;
        (round, ended)
    }

    /// [`Packs::evict_round`], counting into `round` as it goes.
    async fn run_round(
        &self,
        plan: &EvictPlan<'_>,
        round: &mut PackEvictRound,
    ) -> Result<(), EvictError> {
        if !(plan.leading)() {
            return Ok(());
        }
        round.led = true;
        self.finish_evicting(&mut round.finished).await?;
        let held = self.ask(|index| index.held()).await?;
        round.held = held.bytes;
        let (bytes, size) = (u128::from(held.bytes), u128::from(plan.size));
        if bytes * 100 < size * u128::from(EVICT_FROM_PERCENT) {
            return Ok(());
        }
        let target = size * u128::from(EVICT_TO_PERCENT) / 100;
        let mut need = u64::try_from(bytes.saturating_sub(target)).unwrap_or(u64::MAX);
        while need > 0 && (plan.leading)() {
            let (spare, never_used) = (plan.spare, plan.never_used);
            let page = self
                .ask(move |index| index.coldest(spare, never_used, MAX_BATCH))
                .await?;
            let mut take = Vec::new();
            let mut covered = 0_u64;
            for cold in page {
                if covered >= need {
                    break;
                }
                covered = covered.saturating_add(cold.size);
                take.push(cold);
            }
            let (objects, freed) = self.evict_these(take, spare, round).await?;
            need = need.saturating_sub(freed);
            if objects == 0 {
                // Nothing on this page was evicted: the page was empty (nothing left that is
                // cold enough), or every pack listed answered `Used` (used since it was listed)
                // or `NotRecorded` (forgotten since). The round stops here and reports what it
                // is short; colder packs past this page are not lost: those that answered are
                // not listed again, so the next round (a minute on, or at the next refusal of a
                // write for want of room) lists from what is left and goes on.
                round.short = need;
                break;
            }
        }
        Ok(())
    }

    /// From now on, records every tree list stored through these packs, and every clone of
    /// them, so the evictor counts and evicts it: called when the pack store has an evictor.
    /// Without one, no list is recorded, and the collector of tree lists deletes the old ones,
    /// as it keeps a list the index records.
    pub fn hold_trees(&self) {
        self.holds_trees.store(true, Ordering::Relaxed);
    }

    /// Notes the tree list `key`, `len` bytes, in the index as an object of no blobs, once it is
    /// stored, when the packs hold tree lists ([`Packs::hold_trees`]). A record that fails is
    /// logged; the list is then neither counted nor evicted.
    pub(super) async fn record_tree(&self, key: &ObjectKey, len: u64) {
        if !self.holds_trees.load(Ordering::Relaxed) {
            return;
        }
        let pack = NewPack {
            key: key.as_str().to_owned(),
            writer: TREE_WRITER.to_owned(),
            size: len,
            blobs: Vec::new(),
        };
        if let Err(error) = self.ask(move |index| index.record_pack(&pack)).await {
            tracing::warn!(%error, key = %key, "a tree list was not recorded in the pack index: the pack store's evictor neither counts nor evicts it");
        }
    }

    /// `call` on the index, off the async workers.
    async fn ask<T: Send + 'static>(
        &self,
        call: impl FnOnce(&dyn PackIndex) -> Result<T, PackIndexError> + Send + 'static,
    ) -> Result<T, PackIndexError> {
        let index = Arc::clone(&self.index);
        offload(move || call(&*index)).await
    }

    /// Deletes the object of every note an earlier round left, and removes the note, counting
    /// each finished in `finished`. The first failure of a page, in the order of the notes, is
    /// the answer, once every one in flight has ended; the others are counted.
    async fn finish_evicting(&self, finished: &mut u64) -> Result<(), EvictError> {
        loop {
            let page = self.ask(|index| index.evicting(MAX_BATCH)).await?;
            if page.is_empty() {
                return Ok(());
            }
            let done: Vec<Result<(), EvictError>> = stream::iter(page)
                .map(|note| self.delete_noted(note))
                .buffered(DELETES_IN_FLIGHT)
                .collect()
                .await;
            let mut first = None;
            for each in done {
                match each {
                    Ok(()) => *finished += 1,
                    Err(error) => first = first.or(Some(error)),
                }
            }
            if let Some(error) = first {
                return Err(error);
            }
        }
    }

    /// Forgets each of `cold` that is still not used within `spare`, deletes its object, and
    /// removes its note, counting each evicted in `round`: the objects and bytes evicted. The
    /// first failure, in the order of `cold`, is the answer, once every one in flight has
    /// ended; the evictions that succeeded are counted all the same.
    async fn evict_these(
        &self,
        cold: Vec<Cold>,
        spare: Duration,
        round: &mut PackEvictRound,
    ) -> Result<(u64, u64), EvictError> {
        let done: Vec<Result<Option<u64>, EvictError>> = stream::iter(cold)
            .map(|cold| self.evict_one(cold, spare))
            .buffered(DELETES_IN_FLIGHT)
            .collect()
            .await;
        let (mut objects, mut bytes, mut first) = (0, 0_u64, None);
        for each in done {
            match each {
                Ok(Some(size)) => {
                    objects += 1;
                    bytes = bytes.saturating_add(size);
                }
                Ok(None) => {}
                Err(error) => first = first.or(Some(error)),
            }
        }
        round.objects += objects;
        round.bytes = round.bytes.saturating_add(bytes);
        match first {
            None => Ok((objects, bytes)),
            Some(error) => Err(error),
        }
    }

    /// Forgets `cold` unless it was used within `spare`, then deletes its object: its size,
    /// or `None` when it was used since it was listed or is not recorded any more.
    async fn evict_one(&self, cold: Cold, spare: Duration) -> Result<Option<u64>, EvictError> {
        let key = cold.key.clone();
        let evicted = self.ask(move |index| index.evict_pack(&key, spare)).await?;
        match evicted {
            Evicted::Forgotten { .. } => {}
            Evicted::Used | Evicted::NotRecorded => return Ok(None),
        }
        let size = cold.size;
        self.delete_noted(Evicting {
            key: cold.key,
            size,
            tree: cold.tree,
        })
        .await?;
        Ok(Some(size))
    }

    /// Deletes the object of `note`, and a tree list's L2 sidecar with it, then removes the
    /// note. The sidecar's delete is not the round's failure: one left behind is small, and
    /// nothing reads it without its list. A key no object can have (the index takes any text,
    /// the store does not) has no object to delete, and its note is removed.
    async fn delete_noted(&self, note: Evicting) -> Result<(), EvictError> {
        if let Ok(object) = ObjectKey::new(note.key.clone()) {
            let deleted = self.store.delete(&object).await;
            deleted.map_err(|source| EvictError::Delete {
                key: note.key.clone(),
                source,
            })?;
        }
        let sidecar = note.key.strip_prefix(LIST_PREFIX).filter(|_| note.tree);
        let sidecar = sidecar.and_then(|id| ObjectKey::new(format!("{SIDECAR_PREFIX}{id}")).ok());
        if let Some(sidecar) = sidecar
            && let Err(error) = self.store.delete(&sidecar).await
        {
            tracing::debug!(%error, key = %sidecar, "an evicted tree list's sidecar was not deleted");
        }
        let key = note.key;
        self.ask(move |index| index.evicted(&key)).await?;
        Ok(())
    }
}
