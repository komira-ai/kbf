//! The task that keeps an [`Executor`]'s place in the state store while the frontend serves:
//! it renews the process's liveness row every quarter of [`Config::live`], and every half of it
//! takes up the unfinished operations of processes whose liveness row has expired
//! ([`Rows::orphans`]). Each renewal also renews, in one transaction after it, the
//! `exec/watch/` row of every operation it runs that a caller of this process is on
//! ([`Rows::watch_all`](crate::executor::rows::Rows::watch_all)): a frontend that took one of
//! them up while this process's liveness row had expired counts that caller, which this process
//! still holds, and its grace does not cancel the operation under it. On [`Running::stop`] the
//! liveness row is deleted, so the frontends that go on take up at once what this process leaves.
//! An executor with no state store has nothing to keep, and its task only waits for the stop.
//!
//! A second task beside it has the frontend check the kbf base tree every
//! [`CHECK_EVERY`](crate::executor::base_check::CHECK_EVERY) until the stop
//! ([`crate::executor::base_check`]); a check under way when the stop comes ends first, and
//! one under way when the handle is dropped is cut (its writes are create-only, so a cut one
//! leaves nothing to undo).
//!
//! [`Config::live`]: crate::executor::Config::live
//! [`Rows::orphans`]: crate::executor::rows::Rows::orphans

use std::sync::Arc;

use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep};

use crate::executor::base_check::{CHECK_EVERY, keep_whole};
use crate::executor::run::{self, Op, Start};
use crate::executor::{Executor, Inner};

/// An executor's task beside the frontend. Dropped without [`Running::stop`], it ends its task:
/// a server whose serving future is dropped leaves its liveness row to expire.
pub struct Running {
    stop: watch::Sender<bool>,
    task: JoinHandle<()>,
    /// How many passes of [`keep`] the task has finished: what a test waits on.
    #[cfg(test)]
    kept: watch::Receiver<u64>,
    /// Ends the task when the handle is dropped unstopped.
    _abort: crate::serve::AbortOnDrop,
    /// The checks of the base tree, which [`Running::stop`] waits for.
    checks: JoinHandle<()>,
    /// Ends the checks of the base tree when the handle is dropped unstopped.
    _checks_abort: crate::serve::AbortOnDrop,
}

impl Running {
    /// Keeps `executor`'s place in the state store until [`stop`](Self::stop).
    #[must_use]
    pub fn spawn(executor: &Executor) -> Self {
        let (stop, stopped) = watch::channel(false);
        // Only a test keeps the receiver; outside one the sender counts with none.
        let (passes, _kept) = watch::channel(0);
        let inner = executor.inner();
        let first = Instant::now() + CHECK_EVERY;
        let checks = keep_whole(Arc::clone(&inner.deps.ingest), stopped.clone(), first);
        let checks = tokio::spawn(checks);
        let checks_abort = crate::serve::AbortOnDrop(checks.abort_handle());
        let task = tokio::spawn(drive(Arc::clone(inner), stopped, passes));
        let abort = crate::serve::AbortOnDrop(task.abort_handle());
        Self {
            stop,
            task,
            #[cfg(test)]
            kept: _kept,
            _abort: abort,
            checks,
            _checks_abort: checks_abort,
        }
    }

    /// Waits until the task has finished `passes` passes of [`keep`], counted from the start:
    /// the first pass renews the liveness row and sweeps, each beat after it is one more.
    #[cfg(test)]
    pub(crate) async fn kept(&self, passes: u64) {
        let mut kept = self.kept.clone();
        kept.wait_for(|done| *done >= passes)
            .await
            .expect("the task ended before that pass");
    }

    /// Stops the task and deletes the liveness row, and waits for a check of the base tree
    /// under way. Nothing is cancelled: an operation still open is taken up by another frontend
    /// of the store.
    pub async fn stop(self) {
        let Self {
            stop,
            task,
            _abort,
            checks,
            _checks_abort,
            ..
        } = self;
        let _ = stop.send(true);
        for ended in [task.await, checks.await] {
            if let Err(e) = ended {
                tracing::error!(error = %e, "the executor's task ended abnormally");
            }
        }
    }
}

/// Runs until the stop, counting each finished pass of [`keep`] in `passes`.
async fn drive(inner: Arc<Inner>, mut stopped: watch::Receiver<bool>, passes: watch::Sender<u64>) {
    if inner.rows.is_none() {
        let _ = stopped.wait_for(|stop| *stop).await;
        return;
    }
    let beat = inner.cfg.live / 4;
    let sweep = inner.cfg.live / 2;
    let mut swept = Instant::now();
    keep(&inner, true).await;
    passes.send_modify(|n| *n += 1);
    loop {
        tokio::select! {
            _ = stopped.wait_for(|stop| *stop) => break,
            () = sleep(beat) => {}
        }
        let due = swept.elapsed() >= sweep;
        if due {
            swept = Instant::now();
        }
        keep(&inner, due).await;
        passes.send_modify(|n| *n += 1);
    }
    let inner_for_leave = Arc::clone(&inner);
    let left =
        tokio::task::spawn_blocking(move || inner_for_leave.rows.as_ref().map(|rows| rows.leave()))
            .await;
    if let Ok(Some(Err(error))) = left {
        tracing::warn!(%error, "the liveness row could not be deleted: it expires on its own");
    }
}

/// Renews the liveness row and, when `sweep`, takes up the operations of gone processes.
async fn keep(inner: &Arc<Inner>, sweep: bool) {
    let live = inner.cfg.live;
    let held = Arc::clone(inner);
    let swept = tokio::task::spawn_blocking(move || {
        let rows = held.rows.as_ref()?;
        if let Err(error) = rows.beat(live) {
            tracing::warn!(%error, "the liveness row could not be renewed");
        }
        let waited = held.ops().waited();
        if let Err(error) = rows.watch_all(&waited, live) {
            tracing::warn!(%error, operations = waited.len(), "the rows of this frontend's callers of the operations it runs could not be written");
        }
        if !sweep {
            return Some(Vec::new());
        }
        let orphans = match rows.orphans() {
            Ok(orphans) => orphans,
            Err(error) => {
                tracing::warn!(%error, "the operations of gone frontends could not be read");
                return Some(Vec::new());
            }
        };
        let claimed = orphans.into_iter().filter_map(|orphan| match rows.claim(&orphan) {
            Ok(row) => Some((orphan.operation, row)),
            Err(error) => {
                tracing::info!(operation = %orphan.operation, %error, "another frontend took the operation up");
                None
            }
        });
        Some(claimed.collect())
    })
    .await;
    let Ok(Some(claimed)) = swept else {
        return;
    };
    for (operation, row) in claimed {
        let key = match row.action_key() {
            Ok(key) => key,
            Err(why) => {
                tracing::warn!(%operation, %why, "an operation row names no action: it is left");
                continue;
            }
        };
        let (cancel, callers) = {
            let mut ops = inner.ops();
            if ops.is_open(operation) {
                continue;
            }
            let cancel = ops.open(operation, key.clone()).1;
            (cancel, ops.callers(operation))
        };
        inner.deps.metrics.reattached();
        // No caller is on it yet: its grace starts now.
        super::callers::spawn(inner, operation, key.clone(), callers);
        // Taken up from the state store: its runs read the Action and the Command from the CAS.
        let op = Op::new(
            operation,
            key,
            (row.whole_machine, None, kbf_front::ActionLabel::default()),
            false,
            None,
        )
        .of_class(row.class());
        tokio::spawn(run::run(
            Arc::clone(inner),
            op,
            Start::Attached(row),
            cancel,
        ));
    }
}

#[cfg(test)]
#[path = "driver_tests.rs"]
mod tests;
