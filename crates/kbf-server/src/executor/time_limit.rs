//! The time limit of a run: what bounds an action's command, where the bound comes from, and how
//! a run its task tool killed at the bound is answered.
//!
//! The task tool kills the action's command when its deadline (`--deadline-ms`) passes, and the
//! job's wall limit is that deadline plus the run margin ([`Config::wall`]). The deadline is the
//! run's time limit ([`TimeLimit::of`]):
//!
//! - an action that names a timeout is given it, at most [`Config::max_run`] (more is refused);
//! - an action that names none is given [`HISTORY_MULTIPLE`] times the slowest successful run of
//!   its class this process has seen, at least [`Config::default_timeout`] and at most
//!   [`Config::max_run`];
//! - an action that names none, of a class with no successful run yet, is given
//!   [`Config::max_run`], the largest limit there is.
//!
//! A class is the job's size class (its `size-class` label, [`crate::executor::size_class`]) on
//! one system (Linux or macOS). Its slowest successful run is the longest a command of the class
//! ran, by the execution time the task's manifest claims, in a job that ended with exit code 0
//! ([`History`]). A job of no class (a whole-host or VM job, which the job service does not size
//! either) teaches nothing and is given the limit of a class with no history. The history is
//! this process's own, in memory: a frontend that starts again starts with none, so its first run
//! of each class is given the largest limit. Only the slowest run is kept, so once a class has
//! a successful run its limit never shrinks while the process runs. A claim moves only its own
//! class's limit, and only within [`Config::default_timeout`] and [`Config::max_run`]: its first
//! successful run takes the class from the largest limit to at least the least one, which is
//! what an action that named no timeout was given before limits came from history, and a later
//! claim can only raise it.
//!
//! Each job carries its limit and where the limit came from in its `kbf-time-limit` label
//! ([`TIME_LIMIT_LABEL`]), so a frontend that takes up the job from the state store reads them
//! from the job. A job whose task tool says SIGKILL ended its action (exit 16) and whose command
//! ran at least its limit was killed at the limit, not by anything from outside: it is answered
//! `DEADLINE_EXCEEDED`, the action's partial result (its exit code, its standard output and
//! error, no outputs) with it, the message naming the limit, where it came from and how long the
//! command ran, and an `ErrorInfo` of reason [`TIME_LIMIT_REASON`] saying the same in its
//! metadata ([`answer`]). A job with no such label (submitted by an older release) or no claimed
//! execution time is answered as before: the action's result, exit code 137.

use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use js_proto::v1::{Job, JobSpec};
use kbf_front::{ERROR_DOMAIN, Finished};
use kbf_proto::google::rpc::{self, ErrorInfo};
use kbf_proto::reapi::ActionResult;
use prost::Message as _;
use prost_types::Timestamp;
use tonic::Code;

use super::config::{Config, LINUX_OS};
use super::mac::{MAC_OS, System};
use super::metrics::RunEnd;
use super::size_class::SIZE_CLASS_LABEL;

/// How many times its class's slowest successful run an action that names no timeout is given.
/// The runs of one class on one loaded farm have been seen to differ threefold within an hour.
pub(crate) const HISTORY_MULTIPLE: u32 = 4;

/// The most classes whose slowest run is kept. Past it the class used longest ago is dropped,
/// and its next action is given the limit of a class with no history: the largest.
pub(crate) const MAX_CLASSES: usize = 1 << 16;

/// The label every job carries with its time limit and where it came from
/// ([`TimeLimit::label`]).
pub(crate) const TIME_LIMIT_LABEL: &str = "kbf-time-limit";

/// The `ErrorInfo.reason` of an action killed at its time limit.
pub(crate) const TIME_LIMIT_REASON: &str = "ACTION_TIME_LIMIT";

/// Where a run's time limit came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LimitFrom {
    /// The action's own timeout.
    Action,
    /// The slowest successful run of the action's class, `0`: the action names no timeout.
    History(Duration),
    /// The longest run: the action names no timeout, and its class has no successful run yet.
    MaxRun,
}

impl LimitFrom {
    /// The word the label and the `ErrorInfo` name it by.
    const fn word(self) -> &'static str {
        match self {
            Self::Action => "action",
            Self::History(_) => "history",
            Self::MaxRun => "max-run",
        }
    }

    /// Where the limit came from, as the message of a kill at it says.
    fn why(self) -> String {
        match self {
            Self::Action => "its own timeout".to_owned(),
            Self::History(slowest) => format!(
                "from the slowest successful run of its class, {} ({HISTORY_MULTIPLE} times it, \
                 within --executor-default-timeout-secs and --executor-max-run-secs), as it names \
                 no timeout",
                seconds(slowest)
            ),
            Self::MaxRun => {
                "the longest run (--executor-max-run-secs), as it names no timeout and \
                             its class has no successful run yet"
                    .to_owned()
            }
        }
    }
}

/// A run's time limit: the task tool's deadline for the action's command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TimeLimit {
    /// How long the command may run.
    pub(crate) limit: Duration,
    /// Where that came from.
    pub(crate) from: LimitFrom,
}

impl TimeLimit {
    /// The limit of an action that `named` a timeout (or none), of a class whose slowest
    /// successful run is `slowest` (or that has none), under `cfg` (see the module docs).
    pub(crate) fn of(named: Option<Duration>, slowest: Option<Duration>, cfg: &Config) -> Self {
        match (named, slowest) {
            (Some(limit), _) => Self {
                limit,
                from: LimitFrom::Action,
            },
            (None, Some(slowest)) => Self {
                limit: slowest
                    .saturating_mul(HISTORY_MULTIPLE)
                    .max(cfg.default_timeout)
                    .min(cfg.max_run),
                from: LimitFrom::History(slowest),
            },
            (None, None) => Self {
                limit: cfg.max_run,
                from: LimitFrom::MaxRun,
            },
        }
    }

    /// The value of [`TIME_LIMIT_LABEL`]: `action-<ms>`, `max-run-<ms>` or
    /// `history-<ms>-<slowest ms>`, in whole milliseconds; at most 49 bytes of the label
    /// alphabet.
    pub(crate) fn label(self) -> String {
        let limit = millis(self.limit);
        match self.from {
            LimitFrom::History(slowest) => format!("history-{limit}-{}", millis(slowest)),
            from => format!("{}-{limit}", from.word()),
        }
    }

    /// The limit a label's `value` names; `None` for one that names none.
    pub(crate) fn parse(value: &str) -> Option<Self> {
        let ms = |text: &str| text.parse::<u64>().ok().map(Duration::from_millis);
        let (limit, from) = if let Some(limit) = value.strip_prefix("action-") {
            (limit, LimitFrom::Action)
        } else if let Some(limit) = value.strip_prefix("max-run-") {
            (limit, LimitFrom::MaxRun)
        } else {
            let (limit, slowest) = value.strip_prefix("history-")?.split_once('-')?;
            (limit, LimitFrom::History(ms(slowest)?))
        };
        Some(Self {
            limit: ms(limit)?,
            from,
        })
    }

    /// The limit `spec` carries in its label; `None` for a job with none.
    fn of_spec(spec: &JobSpec) -> Option<Self> {
        Self::parse(spec.labels.get(TIME_LIMIT_LABEL)?)
    }

    /// What the callers of a run killed at this limit after its command `ran` are answered.
    fn status(self, ran: Duration) -> rpc::Status {
        let message = format!(
            "the action was killed at its time limit of {}, {}; its command ran {}",
            seconds(self.limit),
            self.from.why(),
            seconds(ran),
        );
        let slowest = match self.from {
            LimitFrom::History(slowest) => Some(("slowest_ms", millis(slowest).to_string())),
            _ => None,
        };
        let metadata = [
            ("limit_ms", millis(self.limit).to_string()),
            ("from", self.from.word().to_owned()),
            ("ran_ms", millis(ran).to_string()),
        ]
        .into_iter()
        .chain(slowest)
        .map(|(key, value)| (key.to_owned(), value))
        .collect();
        let info = ErrorInfo {
            reason: TIME_LIMIT_REASON.to_owned(),
            domain: ERROR_DOMAIN.to_owned(),
            metadata,
        };
        rpc::Status {
            code: Code::DeadlineExceeded as i32,
            message,
            details: vec![prost_types::Any {
                type_url: super::output::ERROR_INFO.to_owned(),
                value: info.encode_to_vec(),
            }],
        }
    }
}

/// Whole milliseconds of `duration`, as the label and the `ErrorInfo` write them.
fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// `duration` as a message writes it: whole seconds, or seconds and milliseconds.
fn seconds(duration: Duration) -> String {
    match duration.subsec_millis() {
        0 => format!("{} s", duration.as_secs()),
        ms => format!("{}.{ms:03} s", duration.as_secs()),
    }
}

/// The key a class's history is kept under: the system and the size class.
pub(crate) fn class_key(os: &str, class: &str) -> String {
    format!("{os} {class}")
}

/// The system a job of an action of `system` runs on, as its constraints name it.
pub(crate) const fn os_of(system: &System) -> &'static str {
    match system {
        System::Linux => LINUX_OS,
        System::Macos { .. } => MAC_OS,
    }
}

/// The key of the class of the job of `spec`, if it has one: its `size-class` label, on the
/// system its constraints name.
fn spec_key(spec: &JobSpec) -> Option<String> {
    let class = spec.labels.get(SIZE_CLASS_LABEL)?;
    let os = spec.constraints.as_ref()?.os.as_str();
    Some(class_key(os, class))
}

/// How long the action's command ran, as the execution of `result` claims it; `None` when it
/// claims no execution, or one that ends before it starts.
pub(crate) fn ran_of(result: &ActionResult) -> Option<Duration> {
    let metadata = result.execution_metadata.as_ref()?;
    let start = metadata.execution_start_timestamp.as_ref()?;
    let end = metadata.execution_completed_timestamp.as_ref()?;
    let nanos = |at: &Timestamp| i128::from(at.seconds) * 1_000_000_000 + i128::from(at.nanos);
    let span = u64::try_from(nanos(end) - nanos(start)).ok()?;
    Some(Duration::from_nanos(span))
}

/// The slowest successful run of each class this process has seen, for at most a number of
/// classes; past it the class looked up or taught longest ago is dropped.
#[derive(Debug)]
pub(crate) struct History {
    classes: Mutex<Classes>,
    cap: usize,
}

#[derive(Debug, Default)]
struct Classes {
    /// Each class's slowest run, and when it was last looked up or taught.
    by_key: BTreeMap<String, (Duration, u64)>,
    /// The count of lookups and lessons so far: the time of the next.
    tick: u64,
}

impl Default for History {
    fn default() -> Self {
        Self::new(MAX_CLASSES)
    }
}

impl History {
    /// A history of no class, that keeps at most `cap` (at least one).
    pub(crate) fn new(cap: usize) -> Self {
        Self {
            classes: Mutex::new(Classes::default()),
            cap: cap.max(1),
        }
    }

    fn classes(&self) -> std::sync::MutexGuard<'_, Classes> {
        self.classes.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The slowest successful run of the class `key`, if it has had one.
    pub(crate) fn slowest(&self, key: &str) -> Option<Duration> {
        let mut classes = self.classes();
        let now = classes.tick;
        let (slowest, used) = classes.by_key.get_mut(key)?;
        *used = now;
        let slowest = *slowest;
        classes.tick += 1;
        Some(slowest)
    }

    /// A run of the class `key` succeeded after its command ran `ran`.
    pub(crate) fn saw(&self, key: String, ran: Duration) {
        let mut classes = self.classes();
        let now = classes.tick;
        classes.tick += 1;
        if let Some((slowest, used)) = classes.by_key.get_mut(&key) {
            *slowest = (*slowest).max(ran);
            *used = now;
            return;
        }
        let full = classes.by_key.len() >= self.cap;
        let oldest = full.then(|| {
            let by_key = classes.by_key.iter();
            let oldest = by_key.min_by_key(|(_, (_, used))| *used);
            oldest.map(|(key, _)| key.clone())
        });
        if let Some(oldest) = oldest.flatten() {
            classes.by_key.remove(&oldest);
        }
        classes.by_key.insert(key, (ran, now));
    }

    /// How many classes it holds.
    #[cfg(test)]
    pub(crate) fn classes_held(&self) -> usize {
        self.classes().by_key.len()
    }
}

/// What the callers of a run whose job ended clean are answered, and how the run is counted:
/// the action's `result`, which teaches the history of the job's class when it exited 0; or, when
/// the task tool says SIGKILL ended the action (`killed`) and its command ran at least the
/// limit the job's label names, `DEADLINE_EXCEEDED` naming it, with the partial result.
pub(crate) fn answer(
    history: &History,
    job: &Job,
    killed: bool,
    result: Box<ActionResult>,
) -> (RunEnd, Finished) {
    let spec = job.spec.as_ref();
    let ran = ran_of(&result);
    if result.exit_code == 0 {
        if let (Some(key), Some(ran)) = (spec.and_then(spec_key), ran) {
            history.saw(key, ran);
        }
        return (RunEnd::Ran, Finished::Ran(result));
    }
    let limit = spec.and_then(TimeLimit::of_spec);
    match (killed, limit, ran) {
        (true, Some(limit), Some(ran)) if ran >= limit.limit => {
            tracing::warn!(job = %job.id, limit = ?limit.limit, from = limit.from.word(), ?ran, "the task tool killed the action at its time limit: answered DEADLINE_EXCEEDED");
            let status = limit.status(ran);
            let partial = Box::new(partial(*result));
            (RunEnd::TimeLimit, Finished::TimedOut { status, partial })
        }
        _ => (RunEnd::Ran, Finished::Ran(result)),
    }
}

/// What a run killed at its limit wrote before then: its exit code, its standard output and
/// error, and its execution, with no outputs (REAPI's partial result, never cached).
fn partial(result: ActionResult) -> ActionResult {
    ActionResult {
        exit_code: result.exit_code,
        stdout_raw: result.stdout_raw,
        stdout_digest: result.stdout_digest,
        stderr_raw: result.stderr_raw,
        stderr_digest: result.stderr_digest,
        execution_metadata: result.execution_metadata,
        ..ActionResult::default()
    }
}

#[cfg(test)]
#[path = "time_limit_tests.rs"]
mod tests;
