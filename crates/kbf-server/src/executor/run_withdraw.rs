//! The cancel of an operation's job for its callers, with the client of the operation's class
//! (the one that owns the job: the job service lets no other client cancel it), and the verdict
//! on a job taken up that ended cancelled.
//!
//! Over a state store the cancel is recorded first, in a transaction that checks this process
//! still runs the operation
//! ([`Rows::mark_cancelled`](super::super::rows::Rows::mark_cancelled)): a job another frontend
//! took up is that frontend's, and is not cancelled from here. A frontend that takes up an
//! operation whose job ended cancelled answers it CANCELLED when the record names the job, and
//! runs it again as the farm's failure when none does ([`judged`]).

use std::sync::Arc;

use js_proto::v1::{Job, JobResult, JobState};
use kbf_types::OperationId;
use tokio::time::sleep;

use super::super::Inner;
use super::super::api::{answered, note};
use super::super::class::RunClass;
use super::super::outcome::{Verdict, judge_after};
use super::super::rows::RowsError;
use super::{Ended, Op, on_rows};

/// Cancels `job`, the job of `op`, for its callers, and says how the run ends. Over a state
/// store the cancel is recorded first
/// ([`Rows::mark_cancelled`](super::super::rows::Rows::mark_cancelled)); when the store says
/// another process runs the operation now, nothing is cancelled and the run ends handed over,
/// so its callers follow that process's answer. A record that could not be written is logged,
/// and the job cancelled without it, as a release before this one did.
pub(super) async fn cancel_job(inner: &Arc<Inner>, op: &Op, job: &str) -> Ended {
    let (operation, named, retention) = (op.id, job.to_owned(), inner.cfg.finished_retention);
    let marked = on_rows(inner, move |rows| {
        rows.mark_cancelled(operation, &named, retention)
    })
    .await;
    match marked {
        Some(Err(RowsError::Conflict { .. })) => {
            tracing::info!(%operation, job, "another frontend runs the operation now: its job is not cancelled from here");
            return Ended::HandedOver;
        }
        Some(Err(error)) => {
            tracing::warn!(%operation, job, %error, "the record of the cancel is not in the state store: the job is cancelled without it");
        }
        // The record's task broke: as a store that failed.
        None if inner.rows.is_some() => {
            tracing::warn!(%operation, job, "the record of the cancel could not be written: the job is cancelled without it");
        }
        Some(Ok(())) | None => {}
    }
    withdraw(inner, op.class, job).await;
    Ended::Cancelled
}

/// The verdict on `read`, the job `job` of `operation`, which has ended, with its `result`: as
/// [`judge_after`] has it, the state store asked whether a frontend cancelled the job
/// ([`Rows::cancelled_by_kbf`](super::super::rows::Rows::cancelled_by_kbf)) only when it ended
/// cancelled. A store that cannot be read is taken as no record: the job is the farm's, as
/// before the record.
pub(super) async fn judged(
    inner: &Arc<Inner>,
    operation: OperationId,
    job: &str,
    read: &Job,
    result: &JobResult,
) -> Verdict {
    let mut by_kbf = false;
    if read.state() == JobState::Cancelled {
        let id = job.to_owned();
        match on_rows(inner, move |rows| rows.cancelled_by_kbf(operation, &id)).await {
            Some(Ok(recorded)) => by_kbf = recorded,
            Some(Err(error)) => {
                tracing::warn!(%operation, job, %error, "whether a frontend cancelled the job could not be read: it is taken as the farm's");
            }
            None => {}
        }
    }
    judge_after(read, result, by_kbf)
}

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
#[path = "run_cancel_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "run_cancel_taker_tests.rs"]
mod taker_tests;
