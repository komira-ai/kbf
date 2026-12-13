//! The frontend's read of the pack of a job that ended well, and its wait for a Mac's.
//!
//! A Mac job's pack is stored by its Mac's tier store only after the job ended
//! ([`crate::executor::mac`], "The pack"): while the store has no object under its key it is
//! read again every poll, for up to [`PACK_WAIT`]. A pack still absent [`PACK_LATE`] after the
//! frontend saw the job end is written once at WARN, with the run, key, job and host, and
//! counted (`kbf_executor_mac_packs_late_total`): the wait goes on as before.

use js_proto::v1::Job;
use kbf_types::ActionKey;
use tokio::sync::watch;
use tokio::time::{Instant, sleep};

use super::super::Inner;
use super::super::mac::{PACK_LATE, PACK_WAIT, is_mac};
use super::super::task::{PackKey, RunId};
use super::super::traits::{Ingested, RejectReason, UntrustedLimits};
use super::{cancel_asked, reapi_digest};

/// The frontend's read of the pack `key` of `job`, the job of `run` of `action`, which ended
/// well: for a Mac job, read again every poll while the store has no object under the key, for
/// up to [`PACK_WAIT`], with one WARN line and one count once it is still absent
/// [`PACK_LATE`] after the first read. `None` when a caller cancels the operation first: the
/// job has ended, so there is nothing to withdraw.
pub(super) async fn ingest_ended(
    inner: &Inner,
    run: RunId,
    action: &ActionKey,
    (job, key): (&Job, &PackKey),
    cancel: &mut watch::Receiver<bool>,
) -> Option<Ingested> {
    let mac = is_mac(job.spec.as_ref());
    let began = Instant::now();
    let until = began + PACK_WAIT;
    let mut late = Some(began + PACK_LATE);
    loop {
        let ingested = ingest(inner, run, action, key).await;
        let absent = matches!(ingested, Ingested::Reject(RejectReason::Missing));
        let now = Instant::now();
        if !(mac && absent && now < until) {
            return Some(ingested);
        }
        if late.is_some_and(|at| now >= at) {
            late = None;
            inner.deps.metrics.mac_pack_late();
            tracing::warn!(
                %run,
                %key,
                job = %job.id,
                host = %job.host_id,
                waited_secs = now.duration_since(began).as_secs(),
                "the Mac job ended well, and its tier store still has no pack under its key: the frontend reads it again until the wait ends"
            );
        }
        tokio::select! {
            biased;
            () = cancel_asked(cancel) => return None,
            () = sleep(inner.cfg.poll) => {}
        }
    }
}

/// The frontend's read of the pack `key` of `run` of `action`.
async fn ingest(inner: &Inner, run: RunId, action: &ActionKey, key: &PackKey) -> Ingested {
    let cfg = &inner.cfg;
    let limits = UntrustedLimits {
        max_pack_bytes: cfg.max_pack_bytes,
        max_blob_bytes: cfg.max_blob_bytes,
        max_object_entries: cfg.max_object_entries,
        max_object_manifest_bytes: cfg.max_object_manifest_bytes,
        object_bytes_per_entry: cfg.object_bytes_per_entry,
    };
    let digest = reapi_digest(&action.action);
    inner.deps.ingest.ingest(run, key, &digest, &limits).await
}
