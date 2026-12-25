//! Keeping the kbf base tree whole in the store (docs/design/actions-as-jobs.md, 3.3, item 6).
//!
//! The frontend publishes the base tree at its start and writes only the objects the store
//! lacks, so an object whose bytes did not change between releases is written once and only
//! read after. The store is a general-purpose one and can drop such an object while the
//! frontend serves; a host with no copy of it cached then cannot load the task tool at all, and
//! the job ends before the task tool can say which object it missed. So the frontend checks its
//! base tree again ([`BaseChecks::check`]: a length check of every object, and a write of each
//! the store lacks, the publish of [`Republish`]) for three reasons ([`BaseCheck`]):
//!
//! - **a lost object** ([`BaseCheck::Lost`]): a job did not start because the store answered
//!   absent an object neither the action's tree nor the writer's memos name;
//! - **a suspect end** ([`BaseCheck::Suspect`]): a job's task tool ended before the action's
//!   command ran, in a way a base tree with an object gone causes ([`suspect_exit`]: a signal,
//!   as SIGBUS is when a file the tool is loaded from cannot be read, or the task tool's own
//!   fetch, run or setup failure), or tierstore said a tree is lost ([`tree_lost`]). These
//!   name no object and most of them are not a loss, so one is skipped while a check that did
//!   not fail ended less than [`QUIET`] ago: a farm whose every job ends so checks the tree once a [`QUIET`], not
//!   once a job;
//! - **the time** ([`BaseCheck::Periodic`]): every [`CHECK_EVERY`] ([`keep_whole`], on the
//!   executor's own task), so an object the store dropped is written again within that time
//!   even if no job ended in a way that says so.
//!
//! One check runs at a time: a caller that finds one running waits for it and checks nothing
//! more. Each object a check finds absent is counted in `kbf_executor_base_tree_absent_total`,
//! and a check that finds any says how many in a WARN line, with the reason it ran.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use tokio::sync::watch;
use tokio::time::Instant;

use crate::executor::front::Republish;
use crate::executor::metrics::Metrics;
use crate::executor::traits::Ingest;

/// How often the base tree is checked whatever the jobs say: well inside the time a store keeps
/// an object no one writes (days), and one length check per object of the tree each time.
pub(crate) const CHECK_EVERY: Duration = Duration::from_secs(60 * 60);

/// How long after a check ended a [`BaseCheck::Suspect`] one is skipped.
pub(crate) const QUIET: Duration = Duration::from_secs(60);

/// The task tool's exit codes for a failure before the action's command ran (kbf-task's
/// `EXIT_FETCH`, `EXIT_RUN` and `EXIT_SETUP`): what a file of the base tree it cannot read
/// can make it end with.
const BEFORE_THE_COMMAND: [i32; 3] = [10, 11, 14];

/// The text of tierstore's error for a tree one of whose objects the store does not have.
pub(super) const TREE_LOST: &str = "the tree is lost";

/// Why the base tree is checked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BaseCheck {
    /// The store answered absent an object of a job's tree that the action's tree does not name.
    Lost,
    /// A job ended before the action's command ran, in a way a lost base object causes.
    Suspect,
    /// [`CHECK_EVERY`] passed.
    Periodic,
}

impl BaseCheck {
    /// The `why` of the log lines.
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Lost => "lost",
            Self::Suspect => "suspect",
            Self::Periodic => "periodic",
        }
    }
}

/// Whether a job that failed for its exit with `code`, the task tool's exit code, ended before the
/// action's command ran, in a way a base tree with an object gone causes: a code above 128 (a
/// signal ended the task tool, so it reported nothing: 135 is SIGBUS) or one of
/// [`BEFORE_THE_COMMAND`].
pub(super) fn suspect_exit(code: i32) -> bool {
    code > 128 || BEFORE_THE_COMMAND.contains(&code)
}

/// Whether the start failure `detail` holds tierstore's [`TREE_LOST`].
pub(super) fn tree_lost(detail: &str) -> bool {
    detail.contains(TREE_LOST)
}

/// The checks of the base tree of one frontend: what publishes it again, and when the last check
/// ended.
#[derive(Debug, Default)]
pub(crate) struct BaseChecks {
    /// What publishes the base tree again, set once the frontend published it.
    republish: Arc<OnceLock<Republish>>,
    /// Held while a check runs; when the last one ended.
    last: tokio::sync::Mutex<Option<Instant>>,
}

impl BaseChecks {
    /// The checks that publish with what `republish` will hold.
    pub(crate) fn new(republish: Arc<OnceLock<Republish>>) -> Self {
        Self {
            republish,
            last: tokio::sync::Mutex::new(None),
        }
    }

    /// Checks the base tree for `why`, counting what it finds absent into `metrics`: nothing
    /// when the frontend has not published it, nothing more when a check is running (this waits
    /// for it), and nothing for a [`BaseCheck::Suspect`] within [`QUIET`] of the end of the last
    /// check that did not fail.
    pub(crate) async fn check(&self, why: BaseCheck, metrics: &Metrics) {
        let Some(republish) = self.republish.get() else {
            return;
        };
        let Ok(mut last) = self.last.try_lock() else {
            let _ran = self.last.lock().await;
            return;
        };
        let recent = last.is_some_and(|ended| ended.elapsed() < QUIET);
        if why == BaseCheck::Suspect && recent {
            return;
        }
        let checked = republish.run().await;
        // A check that failed repaired nothing: the next suspect end checks again at once.
        if checked.is_ok() {
            *last = Some(Instant::now());
        }
        let why = why.label();
        match checked {
            Ok(0) => tracing::info!(why, "checked the kbf base tree: the store holds all of it"),
            Ok(absent) => {
                metrics.base_tree_absent(absent);
                tracing::warn!(
                    why,
                    absent,
                    "the store lacked {absent} objects of the kbf base tree: they are written again"
                );
            }
            Err(error) => {
                tracing::error!(why, %error, "could not check the kbf base tree");
            }
        }
    }
}

/// Has `ingest` check the base tree at `first` and every [`CHECK_EVERY`] after, until `stopped`
/// says stop; a check under way then ends first.
pub(super) async fn keep_whole(
    ingest: Arc<dyn Ingest>,
    mut stopped: watch::Receiver<bool>,
    first: Instant,
) {
    let mut tick = tokio::time::interval_at(first, CHECK_EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            // The guard the wait answers is dropped here, not held across the check's await.
            () = async { drop(stopped.wait_for(|stop| *stop).await) } => return,
            _ = tick.tick() => ingest.base_check(BaseCheck::Periodic).await,
        }
    }
}

#[cfg(test)]
#[path = "base_check_tests.rs"]
mod tests;
