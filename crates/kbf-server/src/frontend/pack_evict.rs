//! The evictor of the pack store: the flag `--pack-store-size-bytes` and the [`PackEvictor`] it
//! starts, which runs [`Packs::evict_round`] on the leading frontend once a minute and at once
//! when the store refuses a write for want of room.
//!
//! **The size.** No store kbf writes to reports its size or its free room to an S3 client, so the
//! flag is the store's size as kbf counts it: the logical bytes of the objects kbf may keep
//! there. What kbf holds is what the pack index records ([`kbf_pack_index::PackIndex::held`]).
//! `docs/deploy/kbf-modes.md` says how an operator derives the size of a SeaweedFS store.
//!
//! **The rounds.** A round on the leader finishes the deletes an earlier one left, measures, and
//! evicts from 90% of the size down to 80%, least recently used first, never an object used
//! within [`EVICT_SPARE`] ([`kbf_front::EvictPlan`]). An object an earlier release recorded has
//! no recorded use, and is evicted only once this process has run for the spare, so that every
//! use made since it started is recorded. A follower's round does nothing. A round that fails is
//! logged and counted, and the next one goes on from where it stopped.
//!
//! Without the flag no evictor is made and nothing is evicted.

use std::fmt::Write as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use clap::{Arg, ArgMatches};
use kbf_front::{EVICT_SPARE, EvictPlan, PackEvictRound, Packs};

use super::pack_flags::PackFlags;
use crate::health::Readiness;

const SIZE: &str = "pack_store_size_bytes";

/// How long the evictor waits between rounds when the store refuses no write.
pub const EVICT_EVERY: Duration = Duration::from_secs(60);

/// The flag.
pub(super) fn args() -> [Arg; 1] {
    [Arg::new(SIZE)
        .long("pack-store-size-bytes")
        .value_name("BYTES")
        .value_parser(clap::value_parser!(u64).range(1..))
        .help(
            "The size, in bytes, of the store of `--pack-store-endpoint` as kbf counts it: the \
             logical bytes of the objects kbf may keep there (for a SeaweedFS store, the sum of \
             its volume disks less their `-minFreeSpace`, divided by the copies its replication \
             keeps, less what other collections hold). The leader evicts once the objects the \
             pack index records (packs, large blobs, tree lists) reach 90% of it: the least \
             recently used first, never one used within the last 51 minutes, until they are \
             80%. Its rows are forgotten before its object is deleted, so a client is told it \
             is missing and uploads it again or runs its action again. Needs \
             `--pack-store-endpoint`. Left out, nothing is evicted",
        )]
}

/// `--pack-store-size-bytes`, if given.
pub(super) fn from_matches(m: &ArgMatches) -> Option<u64> {
    m.get_one::<u64>(SIZE).copied()
}

/// Refuses a size with no pack store to bound.
pub(super) fn check(size: Option<u64>, packs: Option<&PackFlags>) -> Result<(), String> {
    match (size, packs) {
        (Some(_), None) => Err("--pack-store-size-bytes needs --pack-store-endpoint".to_owned()),
        _ => Ok(()),
    }
}

/// What the evictor measured and did since it started. Every family's `# HELP` line says what it
/// counts.
#[derive(Debug)]
pub struct EvictMetrics {
    size: u64,
    used: AtomicU64,
    evicted_objects: AtomicU64,
    evicted_bytes: AtomicU64,
    short: AtomicU64,
    failures: AtomicU64,
    rounds: tokio::sync::watch::Sender<u64>,
}

impl EvictMetrics {
    fn new(size: u64) -> Self {
        Self {
            size,
            used: AtomicU64::new(0),
            evicted_objects: AtomicU64::new(0),
            evicted_bytes: AtomicU64::new(0),
            short: AtomicU64::new(0),
            failures: AtomicU64::new(0),
            rounds: tokio::sync::watch::channel(0).0,
        }
    }

    /// The count of rounds the evictor has finished, led or not, failed or not, that a caller
    /// can wait on.
    #[must_use]
    pub fn rounds(&self) -> tokio::sync::watch::Receiver<u64> {
        self.rounds.subscribe()
    }

    /// Counts what a round evicted, whether or not it ended early, and how it ended, then the
    /// round. The measure and the shortfall are those of a round that ended; one that failed
    /// leaves the last ones.
    fn finished(&self, round: &PackEvictRound, ended: &Result<(), kbf_front::EvictError>) {
        self.evicted_objects
            .fetch_add(round.objects, Ordering::Relaxed);
        self.evicted_bytes.fetch_add(round.bytes, Ordering::Relaxed);
        match ended {
            Ok(()) => {
                self.used.store(round.held, Ordering::Relaxed);
                self.short.store(round.short, Ordering::Relaxed);
            }
            Err(error) => {
                tracing::warn!(%error, "a round of the pack store's evictor failed; the next one goes on from here");
                self.failures.fetch_add(1, Ordering::Relaxed);
            }
        }
        self.rounds.send_modify(|done| *done += 1);
    }

    /// Appends the evictor's families to `out` in the Prometheus text format.
    pub fn render(&self, out: &mut String) {
        let families = [
            (
                "kbf_pack_store_used_bytes",
                "gauge",
                "Bytes of the objects the pack index records (packs, large blobs, tree lists, and \
                 those evicted and not yet deleted), as the evictor's last round measured them; \
                 0 on a frontend that does not lead",
                self.used.load(Ordering::Relaxed),
            ),
            (
                "kbf_pack_store_size_bytes",
                "gauge",
                "The pack store's size as kbf counts it (--pack-store-size-bytes): eviction runs \
                 from 90% of it down to 80%",
                self.size,
            ),
            (
                "kbf_pack_evicted_objects_total",
                "counter",
                "Objects the evictor forgot in the pack index and then deleted from the store",
                self.evicted_objects.load(Ordering::Relaxed),
            ),
            (
                "kbf_pack_evicted_bytes_total",
                "counter",
                "Bytes of the objects the evictor forgot and deleted",
                self.evicted_bytes.load(Ordering::Relaxed),
            ),
            (
                "kbf_pack_evict_short_bytes",
                "gauge",
                "Bytes the last round could not free to reach 80% of the size, every object left \
                 having been used within the last 51 minutes",
                self.short.load(Ordering::Relaxed),
            ),
            (
                "kbf_pack_evict_failures_total",
                "counter",
                "Rounds of the evictor ended by a failure of the pack index or of a delete; the \
                 next round finishes what it forgot",
                self.failures.load(Ordering::Relaxed),
            ),
        ];
        for (name, kind, help, value) in families {
            let _ = writeln!(out, "# HELP {name} {help}");
            let _ = writeln!(out, "# TYPE {name} {kind}");
            let _ = writeln!(out, "{name} {value}");
        }
    }
}

/// The evictor of `packs`, when `size` is given, evicting only while `readiness` says this
/// frontend leads.
pub(super) fn open(
    size: Option<u64>,
    packs: Option<&Packs>,
    readiness: &Arc<Readiness>,
) -> Option<PackEvictor> {
    let (size, packs) = (size?, packs?);
    packs.hold_trees();
    let readiness = Arc::clone(readiness);
    let is_leader = Box::new(move || readiness.is_leader());
    Some(PackEvictor::new(packs.clone(), size, is_leader))
}

/// The evictor of a frontend's pack store, as the module says.
pub struct PackEvictor {
    packs: Packs,
    size: u64,
    is_leader: Box<dyn Fn() -> bool + Send + Sync>,
    metrics: Arc<EvictMetrics>,
}

impl PackEvictor {
    /// The evictor of `packs`' store of `size` bytes, evicting only while `is_leader` says so.
    #[must_use]
    pub fn new(packs: Packs, size: u64, is_leader: Box<dyn Fn() -> bool + Send + Sync>) -> Self {
        Self {
            packs,
            size,
            is_leader,
            metrics: Arc::new(EvictMetrics::new(size)),
        }
    }

    /// What the evictor measures and counts.
    #[must_use]
    pub fn metrics(&self) -> Arc<EvictMetrics> {
        Arc::clone(&self.metrics)
    }

    /// Runs a round at once, then one after each [`EVICT_EVERY`] or each refusal of a write for
    /// want of room, whichever comes first; never returns. A refusal that comes while a round
    /// runs is kept (the store's waits keep one wake for a waiter that is not there yet,
    /// [`kbf_front::store_wait::StoreWaits::full`]), so the next round starts as soon as that
    /// one ends; any number of refusals during one round start one round.
    pub async fn run(self) {
        let started = tokio::time::Instant::now();
        let waits = self.packs.store_waits();
        loop {
            let plan = EvictPlan {
                size: self.size,
                spare: EVICT_SPARE,
                never_used: started.elapsed() >= EVICT_SPARE,
                leading: &*self.is_leader,
            };
            let (round, ended) = self.packs.evict_round(&plan).await;
            self.metrics.finished(&round, &ended);
            tokio::select! {
                () = tokio::time::sleep(EVICT_EVERY) => {}
                () = waits.full() => {}
            }
        }
    }
}

#[cfg(test)]
#[path = "pack_evict_tests.rs"]
mod tests;
