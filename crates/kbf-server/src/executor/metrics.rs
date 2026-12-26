//! What the executor counts, for `GET /metrics`: how the runs ended (among them the runs the
//! task tool killed at their time limit, `outcome="time_limit"`), what the ingest made of
//! the packs, and what it asked of the job service: the jobs submitted, those submitted again
//! after an answer was lost, the operations run again as a new attempt, the jobs cancelled for
//! their callers, the Mac packs still absent a while after their job ended well, the operations
//! cancelled because no caller was left on them and those with none now, the operations taken
//! up from the state store, the jobs seen on a host that missed its grace, and the objects of
//! the kbf base tree a check found absent ([`crate::executor::base_check`]); how long the
//! phases of a run ([`crate::executor::phases`]) and the steps of its preparation and submit
//! ([`crate::executor::steps`]) took; and where the time of an action tree's writes went, and
//! how many manifests each tree wrote ([`crate::executor::tree_writes`]).
//!
//! The counters are shared by the executor and the page that renders them. A server that never
//! builds an executor builds none of this and renders none of it.

use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};

use kbf_front::action_tree::WriteTimed;

use crate::executor::RejectReason;
use crate::executor::config::InputTree;
use crate::executor::outcome::Settled;
use crate::executor::phases::{Phase, PhaseHistograms};
use crate::executor::steps::{Step, StepHistograms, StepOf};
use crate::executor::traits::MissPath;
use crate::executor::tree_writes::{self, ManifestsWritten, WriteHistograms};

/// How a run ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RunEnd {
    /// The action ran and the frontend rebuilt its result.
    Ran,
    /// An ending for infrastructure reasons: the operation runs again while it has attempts left.
    Infra,
    /// The job's wall limit: the action's command, or its fetch or upload, outran its time.
    Timeout,
    /// Killed at its own memory limit, once the job service gave up: answered at once.
    OutOfMemory,
    /// Ended because its host ran out of memory, once the job service gave up: answered at once.
    HostMemory,
    /// Lost to the host or the job service.
    Lost,
    /// An action that cannot run here.
    Invalid,
    /// Inputs the store lost: the client uploads them again.
    Missing,
    /// A host refused the job's tree list as not mountable through tierstore.
    ListRefused,
    /// The job's host could not provide or read its inputs.
    InputFailed,
    /// The job's host would not start it now (no room, held for an update, tainted): placed
    /// again, spending no attempt.
    Refused,
    /// The task tool killed the action's command at its time limit
    /// ([`crate::executor::time_limit`]): answered `DEADLINE_EXCEEDED` with its partial result.
    TimeLimit,
}

impl RunEnd {
    const ALL: [Self; 12] = [
        Self::Ran,
        Self::Infra,
        Self::Timeout,
        Self::OutOfMemory,
        Self::HostMemory,
        Self::Lost,
        Self::Invalid,
        Self::Missing,
        Self::ListRefused,
        Self::InputFailed,
        Self::Refused,
        Self::TimeLimit,
    ];

    const fn label(self) -> &'static str {
        match self {
            Self::Ran => "ran",
            Self::Infra => "infra",
            Self::Timeout => "timeout",
            Self::OutOfMemory => "out_of_memory",
            Self::HostMemory => "host_memory",
            Self::Lost => "lost",
            Self::Invalid => "invalid",
            Self::Missing => "missing",
            Self::ListRefused => "list_refused",
            Self::InputFailed => "input_failed",
            Self::Refused => "refused",
            Self::TimeLimit => "time_limit",
        }
    }

    /// How a run that produced no result ends.
    pub(crate) const fn of(settled: &Settled) -> Self {
        match settled {
            Settled::Infra(_) | Settled::ManifestLost(_) => Self::Infra,
            Settled::Timeout => Self::Timeout,
            Settled::OutOfMemory => Self::OutOfMemory,
            Settled::HostMemory(_) => Self::HostMemory,
            Settled::Lost(_) => Self::Lost,
            Settled::Invalid(_) => Self::Invalid,
            Settled::Missing(_) => Self::Missing,
            Settled::ListRefused(_) => Self::ListRefused,
            Settled::InputFailed(_) => Self::InputFailed,
        }
    }
}

/// What the ingest of a task's pack came to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum IngestEnd {
    /// The pack was read and the result rebuilt.
    Ok,
    /// The pack was refused, for a reason.
    Rejected(RejectReason),
    /// The store could not be read.
    Unavailable,
}

impl IngestEnd {
    fn labels() -> impl Iterator<Item = &'static str> {
        ["ok", "unavailable"]
            .into_iter()
            .chain(REASONS.iter().map(|(_, label)| *label))
    }

    fn slot(self) -> usize {
        match self {
            Self::Ok => 0,
            Self::Unavailable => 1,
            Self::Rejected(reason) => {
                2 + REASONS
                    .iter()
                    .position(|(r, _)| *r == reason)
                    .unwrap_or_default()
            }
        }
    }
}

/// Every reason a pack is refused, with its label.
const REASONS: [(RejectReason, &str); 9] = [
    (RejectReason::Missing, "rejected_missing"),
    (RejectReason::WrongKey, "rejected_wrong_key"),
    (RejectReason::TooLarge, "rejected_too_large"),
    (RejectReason::Malformed, "rejected_malformed"),
    (RejectReason::HashMismatch, "rejected_hash_mismatch"),
    (RejectReason::BadManifest, "rejected_bad_manifest"),
    (RejectReason::Incomplete, "rejected_incomplete"),
    (RejectReason::Expired, "rejected_expired"),
    (RejectReason::Claimed, "rejected_claimed"),
];

/// The executor's counters.
#[derive(Debug, Default)]
pub struct Metrics {
    runs: [AtomicU64; RunEnd::ALL.len()],
    ingests: [AtomicU64; 11],
    jobs_submitted: AtomicU64,
    jobs_resubmitted: AtomicU64,
    attempts: AtomicU64,
    jobs_cancelled: AtomicU64,
    /// Mac jobs that ended well whose pack the store did not have a while after.
    mac_packs_late: AtomicU64,
    cancelled_no_caller: AtomicU64,
    /// Open operations whose grace with no caller is running: a gauge.
    no_caller: AtomicU64,
    reattached: AtomicU64,
    joined: AtomicU64,
    host_silence_seen: AtomicU64,
    /// Objects of the kbf base tree a check found absent and wrote again.
    base_tree_absent: AtomicU64,
    /// Refused tree lists, by the step of the miss path taken ([`MissPath`]).
    list_refused: [AtomicU64; MissPath::ALL.len()],
    phases: PhaseHistograms,
    steps: StepHistograms,
    tree_writes: WriteHistograms,
    manifests_written: ManifestsWritten,
}

impl Metrics {
    pub(crate) fn run_ended(&self, end: RunEnd) {
        let at = RunEnd::ALL
            .iter()
            .position(|e| *e == end)
            .unwrap_or_default();
        self.runs[at].fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn ingested(&self, end: IngestEnd) {
        self.ingests[end.slot()].fetch_add(1, Ordering::Relaxed);
    }

    /// One `phase` of a run took `took`.
    pub(crate) fn phase_took(&self, phase: Phase, took: std::time::Duration) {
        self.phases.observe(phase, took);
    }

    /// One `step` of a run's preparation or submit, for an action tree of `form`, took `took`
    /// ([`Step::Facts`] is counted with no form, whatever `form` says).
    pub(crate) fn step_took(&self, step: Step, form: InputTree, took: std::time::Duration) {
        self.steps.observe(StepOf { step, form }, took);
    }

    /// What the writes of an action tree of `form` told their timer: a stage, timed as its
    /// step; one write of a stage, by part ([`crate::executor::tree_writes`]); or how many
    /// manifests the tree wrote.
    pub(crate) fn tree_write(&self, form: InputTree, timed: WriteTimed) {
        match timed {
            WriteTimed::Stage(stage, took) => self.step_took(Step::of_write(stage), form, took),
            WriteTimed::Write(stage, waits) => {
                if let Some(stage) = tree_writes::Stage::of(stage) {
                    tree_writes::observe(&self.tree_writes, stage, waits);
                }
            }
            WriteTimed::Manifests(written) => self.manifests_written.observe(written),
        }
    }

    /// The `facts` step of a run took `took`: before the run's form is chosen.
    pub(crate) fn facts_took(&self, took: std::time::Duration) {
        self.step_took(Step::Facts, InputTree::default(), took);
    }

    /// The job service answered a submit with the job.
    pub(crate) fn job_submitted(&self) {
        self.jobs_submitted.fetch_add(1, Ordering::Relaxed);
    }

    /// A submit is sent again because the answer to the one before was lost.
    pub(crate) fn job_resubmitted(&self) {
        self.jobs_resubmitted.fetch_add(1, Ordering::Relaxed);
    }

    /// An operation is run again as its next attempt, after a run that ended for an
    /// infrastructure reason of its own.
    pub(crate) fn attempt_resubmitted(&self) {
        self.attempts.fetch_add(1, Ordering::Relaxed);
    }

    /// A Mac job ended well, and its tier store still had no pack under its key
    /// [`PACK_LATE`](crate::executor::mac::PACK_LATE) after: once a job.
    pub(crate) fn mac_pack_late(&self) {
        self.mac_packs_late.fetch_add(1, Ordering::Relaxed);
    }

    /// The job service answered a cancel of a job, asked for by its operation's callers.
    pub(crate) fn job_cancelled(&self) {
        self.jobs_cancelled.fetch_add(1, Ordering::Relaxed);
    }

    /// An operation was cancelled because no caller had waited on it for the grace.
    pub(crate) fn cancelled_no_caller(&self) {
        self.cancelled_no_caller.fetch_add(1, Ordering::Relaxed);
    }

    /// An open operation's last caller left (`true`), or its grace with no caller ended
    /// (`false`): each `true` is followed by one `false`.
    pub(crate) fn no_caller(&self, alone: bool) {
        if alone {
            self.no_caller.fetch_add(1, Ordering::Relaxed);
        } else {
            self.no_caller.fetch_sub(1, Ordering::Relaxed);
        }
    }

    /// An unfinished operation another process left in the state store was taken up.
    pub(crate) fn reattached(&self) {
        self.reattached.fetch_add(1, Ordering::Relaxed);
    }

    /// An operation follows one of the same action another frontend runs, with no job of its
    /// own.
    pub(crate) fn joined(&self) {
        self.joined.fetch_add(1, Ordering::Relaxed);
    }

    /// A job was seen on a host that has missed its grace.
    pub(crate) fn host_silence(&self) {
        self.host_silence_seen.fetch_add(1, Ordering::Relaxed);
    }

    /// A check of the kbf base tree found `absent` of its objects absent, and wrote them again.
    pub(crate) fn base_tree_absent(&self, absent: u64) {
        self.base_tree_absent.fetch_add(absent, Ordering::Relaxed);
    }

    /// The frontend took `step` of its miss path for an action whose tree list a host refused.
    pub(crate) fn list_refused(&self, step: MissPath) {
        let at = MissPath::ALL
            .iter()
            .position(|s| *s == step)
            .unwrap_or_default();
        self.list_refused[at].fetch_add(1, Ordering::Relaxed);
    }

    /// Appends the families to `out`, in the Prometheus text format.
    pub fn render(&self, out: &mut String) {
        let _ = writeln!(
            out,
            "# HELP kbf_executor_runs_total Runs the executor ended, by how they ended\n\
             # TYPE kbf_executor_runs_total counter"
        );
        for (end, count) in RunEnd::ALL.iter().zip(&self.runs) {
            let _ = writeln!(
                out,
                "kbf_executor_runs_total{{outcome=\"{}\"}} {}",
                end.label(),
                count.load(Ordering::Relaxed)
            );
        }
        let _ = writeln!(
            out,
            "# HELP kbf_executor_ingests_total What the ingest of a task's pack came to\n\
             # TYPE kbf_executor_ingests_total counter"
        );
        for (label, count) in IngestEnd::labels().zip(&self.ingests) {
            let _ = writeln!(
                out,
                "kbf_executor_ingests_total{{result=\"{label}\"}} {}",
                count.load(Ordering::Relaxed)
            );
        }
        let _ = writeln!(
            out,
            "# HELP kbf_executor_list_refused_total Tree lists a host refused as not mountable through tierstore, by the step of the miss path the frontend took\n\
             # TYPE kbf_executor_list_refused_total counter"
        );
        for (step, count) in MissPath::ALL.iter().zip(&self.list_refused) {
            let _ = writeln!(
                out,
                "kbf_executor_list_refused_total{{step=\"{}\"}} {}",
                step.label(),
                count.load(Ordering::Relaxed)
            );
        }
        let counters = [
            (
                "kbf_executor_jobs_submitted_total",
                "Submits the job service answered with the job",
                &self.jobs_submitted,
            ),
            (
                "kbf_executor_jobs_resubmitted_after_lost_answer_total",
                "Submits sent again, with the same job id, because the answer to the one before was lost",
                &self.jobs_resubmitted,
            ),
            (
                "kbf_executor_attempts_resubmitted_total",
                "Operations run again as a new job after a run that ended for a reason of the farm's, a refused start among them",
                &self.attempts,
            ),
            (
                "kbf_executor_jobs_cancelled_total",
                "Cancels of jobs, asked for by their operation's callers or for no caller left on it, the job service answered",
                &self.jobs_cancelled,
            ),
            (
                "kbf_executor_mac_packs_late_total",
                "Mac jobs that ended well whose pack the tier store still did not have 60 s after, once a job; the frontend reads it again until its wait ends",
                &self.mac_packs_late,
            ),
            (
                "kbf_executor_operations_cancelled_no_caller_total",
                "Operations cancelled because no Execute or WaitExecution had waited on them for the grace",
                &self.cancelled_no_caller,
            ),
            (
                "kbf_executor_operations_reattached_total",
                "Unfinished operations another process left in the state store, taken up",
                &self.reattached,
            ),
            (
                "kbf_executor_operations_joined_total",
                "Operations that followed an operation of the same action another frontend runs, \
                 with no job of their own",
                &self.joined,
            ),
            (
                "kbf_executor_host_silence_seen_total",
                "Jobs seen on a host that has missed its grace, once a job",
                &self.host_silence_seen,
            ),
            (
                "kbf_executor_base_tree_absent_total",
                "Objects of the kbf base tree a check found the store did not have, each written again",
                &self.base_tree_absent,
            ),
        ];
        for (name, help, count) in counters {
            let _ = writeln!(
                out,
                "# HELP {name} {help}\n# TYPE {name} counter\n{name} {}",
                count.load(Ordering::Relaxed)
            );
        }
        let _ = writeln!(
            out,
            "# HELP kbf_executor_operations_no_caller Open operations no Execute or \
             WaitExecution waits on, whose grace before they are cancelled is running\n\
             # TYPE kbf_executor_operations_no_caller gauge\n\
             kbf_executor_operations_no_caller {}",
            self.no_caller.load(Ordering::Relaxed)
        );
        self.phases.render(out);
        self.steps.render(out);
        self.tree_writes.render(out);
        self.manifests_written.render(out);
    }
}

#[cfg(test)]
#[path = "metrics_tests.rs"]
mod tests;
