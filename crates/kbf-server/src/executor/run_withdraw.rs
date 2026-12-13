//! The cancel of an operation's job for its callers, with the client of the operation's class
//! (the one that owns the job: the job service lets no other client cancel it).

use std::sync::Arc;

use tokio::time::sleep;

use super::super::Inner;
use super::super::api::{answered, note};
use super::super::class::RunClass;

/// How many cancels of a job that failed for a reason other than a busy service are sent.
const CANCEL_TRIES: u32 = 3;

/// Cancels `job` for its operation's callers. The first cancel is sent at once; a cancel the
/// service did not answer is sent again after the same wait as any call
/// ([`Busy::pause`](super::super::busy::Busy::pause)), on a task of its own so the callers are
/// answered at once: while the service is busy, until it answers, and for any other error, up
/// to [`CANCEL_TRIES`] cancels in all. Every cancel is sent by the client of `class`.
pub(super) async fn withdraw(inner: &Arc<Inner>, class: RunClass, job: &str) {
    let mut left = CANCEL_TRIES;
    if cancel_once(inner, class, job, &mut left).await {
        return;
    }
    let (inner, job) = (Arc::clone(inner), job.to_owned());
    tokio::spawn(async move {
        loop {
            sleep(inner.busy.pause()).await;
            if cancel_once(&inner, class, &job, &mut left).await {
                return;
            }
        }
    });
}

/// One cancel of `job`: whether no other is to be sent, because the service answered or `left`,
/// the tries for errors other than a busy service, ran out.
async fn cancel_once(inner: &Inner, class: RunClass, job: &str, left: &mut u32) -> bool {
    let answer = inner.api(class).cancel_job(job).await;
    if answer.is_ok() {
        inner.deps.metrics.job_cancelled();
    }
    let busy = inner.busy.saw("cancelling a job", &answer).busy();
    if !busy {
        note("cancelling a job", &answer);
        *left = left.saturating_sub(1);
    }
    answered(&answer) || *left == 0
}

#[cfg(test)]
#[path = "run_cancel_taker_tests.rs"]
mod taker_tests;
