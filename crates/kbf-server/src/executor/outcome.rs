//! How a job ends, and what the operation's callers are answered.
//!
//! The job service reports a job's state, its exit code, why it ended and, for one that did
//! not start, a code; nothing else. So the task tool's own exit status carries the contract:
//! exit 0 means the action ran, whatever its own exit code, and the pack holds the rest; exit
//! [`TASK_KILLED`] (16) means the action ran and SIGKILL ended it (its deadline, the run's time
//! limit, or a kill from outside the task tool), and the pack holds the rest too. The task tool exits nonzero for a
//! killed action so that the job service, which learns how much a class of jobs uses only from
//! the jobs that exited 0, does not learn from a run an outside cause cut short. Any other
//! ending says why the action did not run, and the executor submits the operation's next
//! attempt or answers its callers ([`Settled::retried`], [`Settled::status`]).
//!
//! **The promotion rule.** A job's pack is read, and its outputs promoted to CAS and
//! action-cache entries, only from a clean result: the job's state is succeeded, and its
//! result's state is succeeded, its reason is exit and its exit code is 0; or the job's state is
//! failed, and its result's state is failed, its reason is exit and its exit code is
//! [`TASK_KILLED`]. A result that says anything else, or leaves any of it out, is not clean,
//! however complete the pack the job already wrote: the pack is never read (its key is left to
//! the janitor) and the row's class decides the rest. Nothing written to the store is promoted
//! for having been written. What the frontend's ingest makes of a killed action's pack is what
//! it made of it when the task tool exited 0 for it: the action's own exit code (137) and
//! outputs, never written to the action cache.
//!
//! Each row's class is what the code below decides, and a test reads this table and holds the
//! code to it:
//!
//! | the job | class | what follows |
//! |---|---|---|
//! | succeeded, its result succeeded, reason exit, exit code 0 | `ingest` | whatever the frontend's ingest of the pack says, and an action that exited nonzero because its host could not read a declared input is run again ([`InputFailure`]) |
//! | failed, its result failed, reason exit, exit code 16 (the task tool's [`TASK_KILLED`]: the action ran and SIGKILL ended it, and its object was committed) | `ingest` | as the row above: whatever the frontend's ingest of the pack says (the action's exit code 137, not cached), the unreadable input read the same way; never run again. When its command ran at least the time limit the job's label names, the task tool killed it at that limit: `DEADLINE_EXCEEDED` naming the limit, with the partial result ([`crate::executor::time_limit`]) |
//! | any state but failed to start, its result naming an input failure (`input_failure`, or reason input-failed) | `input-failed` | `UNAVAILABLE` naming the host and the agent's code: the host could not provide or read the job's inputs, rerun |
//! | failed to start, its result naming an input failure | `input-failed` | `UNAVAILABLE` naming the host and the agent's code: the host could not provide the job's inputs, rerun |
//! | succeeded with a nonzero exit code | `infra` | `UNAVAILABLE`: infrastructure, rerun |
//! | succeeded with no exit code | `infra` | `UNAVAILABLE`: not a clean result, rerun |
//! | succeeded for a reason other than exit | `infra` | `UNAVAILABLE`: not a clean result, rerun |
//! | succeeded, its result in another state | `infra` | `UNAVAILABLE`: not a clean result, rerun |
//! | failed, reason wall limit | `timeout` | `DEADLINE_EXCEEDED`: the action's own timeout, since nothing cuts a job's wall limit |
//! | failed, reason memory | `out-of-memory` | killed at its own limit once the job service gave up running it again with a larger booking: `FAILED_PRECONDITION` with reason `ACTION_OUT_OF_MEMORY`, at once and never rerun |
//! | failed, reason host-memory (the job service placed it again after its host ran out of memory, and gave up) | `host-memory` | `UNAVAILABLE` naming the job's host, at once and never rerun: the farm's fault, not the action's own limit, so never `ACTION_OUT_OF_MEMORY` ([`HOST_MEMORY`]) |
//! | failed, reason exit, an exit code above 128 (a signal ended the task tool before it could report: 135 is SIGBUS), or 10, 11 or 14 (the task tool's fetch, run or setup failed, before the action's command ran) | `infra` | `UNAVAILABLE`: the task tool exited nonzero; before the rerun the frontend checks the kbf base tree and writes what the store lost ([`BaseCheck::Suspect`](super::BaseCheck::Suspect)) |
//! | failed, reason exit, any other exit code or result | `infra` | `UNAVAILABLE`: the task tool exited nonzero, rerun |
//! | failed, any other reason | `infra` | `UNAVAILABLE`: rerun |
//! | cancelled, with no record in the state store of a frontend's cancel (an operator's, at the job service) | `infra` | `UNAVAILABLE`: rerun |
//! | cancelled, the state store's `exec/cancel/` row naming the job (a frontend cancelled it for the operation's callers, and another took the operation up: [`judge_after`]) | `cancelled` | `CANCELLED`, never rerun |
//! | lost | `lost` | the container is gone with no result, the host's fault: rerun |
//! | not found after it was seen | `lost` | the service no longer knows the id: rerun |
//! | failed to start quota-unavailable | `lost` | the host's scratch quota is out of order: rerun |
//! | failed to start files-unsupported | `infra` | `UNAVAILABLE`: the host cannot write the files of a job, rerun |
//! | failed to start invalid-file | `invalid` | `INVALID_ARGUMENT`: a file of the job is ours to fix |
//! | failed to start no-capacity (the job service's code: no room within the pool's queue wait) | `refused` | placed again, spending no attempt, within the action's deadline |
//! | failed to start, its detail the agent's code no-capacity alone (the job does not fit what is free on the host) | `refused` | placed again, spending no attempt, within the action's deadline ([`refused`](super::refused)) |
//! | failed to start, its detail host-held alone (the host is drained for an update, or its update halted) | `refused` | placed again, spending no attempt, within the action's deadline |
//! | failed to start host-tainted | `refused` | placed again, spending no attempt, within the action's deadline |
//! | failed to start, its detail no-capacity or host-held followed by the hosts that refused it (the job service placed it again itself and gave up) | `infra` | `UNAVAILABLE`: the job service retried it, rerun as the next attempt |
//! | failed to start platform-mismatch | `invalid` | `INVALID_ARGUMENT`: the job's image is not built for the platform the job names, so no host can ever run it |
//! | failed to start start-timeout | `infra` | `UNAVAILABLE`: rerun |
//! | failed to start exclusive-not-ready | `infra` | `UNAVAILABLE`: rerun |
//! | failed to start input-unavailable | `infra` | `UNAVAILABLE`: a host path the job named could not be read on its host, or a provider did not mount a source in time (`provider-wait`), rerun; the message goes on with the host's reason, on one line, what may name a secret, a host path or an address withheld, at most 256 bytes |
//! | failed to start host-unsafe | `infra` | `UNAVAILABLE`: rerun |
//! | failed to start, any code, its detail naming a manifest of its tree the store answered 404 for (an older manifest an operator deleted, or one the store lost) | `infra` | `UNAVAILABLE`: the frontend drops what its memos say of the manifest, and the next attempt's tree is written checked against the store, so every manifest of it is stored again; the run is rerun without spending an attempt, up to [`LIST_REFUSALS`] times in an operation, counted with the refused lists |
//! | failed to start, any code, its detail naming a span of its tree the store has no object for | `infra` | `UNAVAILABLE`: the frontend drops what its memos say of the pack and tells its packs of the absence, and the next attempt's tree is checked against the store, rerun |
//! | failed to start, any code, its detail saying the host refused the job's tree list as not mountable (`tree list not supported: <reason>`) or found no list at its key (`no tree list at <key>`) | `list-refused` | `UNAVAILABLE`: the frontend takes its miss path, and the next attempt's tree is written again (the first time) or as manifests (after); the run is rerun without spending an attempt, up to [`LIST_REFUSALS`] times in an operation |
//! | failed to start, any code, its detail saying tierstore found a tree lost (`the tree is lost`) and naming no object the store lost | `infra` | as its code says (`UNAVAILABLE` for an unnamed one); before the rerun the frontend checks the kbf base tree and writes what the store lost ([`BaseCheck::Suspect`](super::BaseCheck::Suspect)) |
//! | failed to start egress-unchecked | `infra` | `UNAVAILABLE`: the host's agent could not check the limits of the job's network, rerun |
//! | failed to start, any other code or detail | `infra` | `UNAVAILABLE`, its message led by the code ([`unnamed`]): rerun |
//! | in a state this server does not know | `infra` | `UNAVAILABLE`: rerun |
//! | refused at submit no-capable-host | `invalid` | `INVALID_ARGUMENT`: nothing could ever run it |
//! | refused at submit wall-time-not-positive | `invalid` | `INVALID_ARGUMENT`: nothing could ever run it |
//! | refused at submit wall-time-above-ceiling | `invalid` | `INVALID_ARGUMENT`: nothing could ever run it |
//! | refused at submit job-id-conflict | `infra` | `UNAVAILABLE`: another spec holds the id, rerun under the next attempt's id |
//! | refused at submit as written (`INVALID_ARGUMENT`) | `invalid` | `INVALID_ARGUMENT`: nothing could ever run it |
//! | refused at submit with a code this server does not know | `infra` | `UNAVAILABLE`: rerun |
//! | refused at submit otherwise | `infra` | `UNAVAILABLE`: rerun |
//!
//! A submit the job service did not take because it is busy or cannot be reached (no answer
//! within the call's limit, a broken or reset connection, `RESOURCE_EXHAUSTED` or another status
//! of its load, or a status that it will not serve this frontend now, `UNAUTHENTICATED`,
//! `PERMISSION_DENIED` or `UNIMPLEMENTED`: [`busy`](super::busy)) is not in the table: it decides nothing, and the same
//! submit is sent again, under the same id, until the service answers or a caller cancels; it
//! spends no attempt.
//!
//! Every `infra`, `input-failed` and `lost` row is run again, as the operation's next attempt, at most
//! [`RESUBMITS`] times, each after a wait ([`rerun`](super::rerun)); then the callers are answered
//! `UNAVAILABLE`. A `list-refused` row, and an `infra` row of a manifest the store did not have,
//! is run again too, but the first [`LIST_REFUSALS`] of them in an operation spend none of those
//! attempts. A `refused` row (a host
//! that would not start the job now: no room, or held for an update, or tainted, given as the
//! agent's bare code, which a job service passes on without placing the job again; or the job
//! service's own no-capacity, no host having had room within the pool's queue wait) is not the
//! action's failure and spends no attempt: the operation places its job again, with a wait
//! between, while the next job would be submitted before the action's own deadline and at most
//! [`REFUSED_STARTS`](super::refused::REFUSED_STARTS) times; then the callers are answered
//! `UNAVAILABLE` naming every refusal ([`refused`](super::refused)). A refusal that says no host
//! can ever run the job (`no-capable-host` at submit, `platform-mismatch` at start) is answered
//! `INVALID_ARGUMENT` at once, naming it. A status names the code, never the job: a job
//! carries the arguments and the mounts. The agent's detail of a start it refused is a
//! code (`quota-unavailable`, ...) or text that can quote those: only the code is
//! read, from the start of the detail, and only the detail's length is logged. The one start
//! failure whose reason is carried is `input-unavailable`, whose detail the agent writes itself
//! (`input-unavailable: <reason>`): the callers and the log get the reason with every word that
//! may name a secret, a host path or an address withheld (`reason_of`).
//!
//! **A code this server does not name.** A start that failed on a code of the agent's this table
//! does not name, or on a start-failure code of the job service's this server does not know, is
//! an `infra` ending whose message (to the callers, and in the log) is led by that code, so two
//! such failures can be told apart ([`unnamed`]): the agent's leading code
//! (`some-new-code: the host refused to start the job`) or the job service's number
//! (`start-failure-12: the job failed to start`), at most [`CODE_BYTES`] of it, and nothing else
//! of the detail.
//!
//! **A lost object.** The detail of a start that failed on any code is also read for one thing
//! more: 64 lower-case hex digits right before `: upstream 404`, which is how tierstore says the
//! store has no object of a SHA-256 the job's tree names (`cannot fetch manifest <sha256>:
//! upstream 404`) ([`lost_object`]); or else an object key under `cas/` right after
//! `source missing: `, which is how tierstore says the store has no object a span of the tree is
//! read from (`404 source missing: <key>`) ([`source_missing`]). The store is a general-purpose
//! one, and its objects can vanish while the frontend's state still names them; and a store can
//! answer "not found" for a while for an object it holds. Only those digits or that key are
//! taken, and logged; the callers get a fixed phrase. The run is `infra`
//! ([`Verdict::StoreLost`]): before the next attempt the frontend drops what its memos say of
//! the object, tells its packs of the absence (a pack is forgotten only once a second look, some
//! time after the first absence, confirms it), and writes that attempt's tree checked against
//! the store, so a pack forgotten has its blobs reported missing ([`Settled::Missing`]), which
//! the client uploads again.
//!
//! **A refused tree list.** A start that failed on any code is read for one more thing, before
//! the lost object: the text `tree list not supported: ` anywhere in the detail
//! ([`list_refused`]), which is the `Display` of tierstore's `ListVersionUnsupported`, said by a
//! node whose reader refuses a version 2 tree list that has no readable L2 sidecar
//! (`cas/l2/<id>`; the reason follows: `v1_list`, `missing_sidecar`, `unknown_cell_digest` or
//! `unknown_version`; tierstore's `docs/design/fetch-cache-serve.md`, 3.5). The tree is not
//! mountable through tierstore, which is not the action's fault and not the host's: the run is
//! `list-refused` ([`Verdict::ListRefused`]) and the frontend takes its miss path
//! ([`Ingest::list_refused`](super::Ingest::list_refused)): first it writes the action's tree
//! list again with its sidecar republished, then it gives the action's jobs the tree as
//! manifests, which tierstore's file system serves without the mount provider. Such a run does
//! not spend an attempt of [`RESUBMITS`]; the operation has [`LIST_REFUSALS`] of them, and a
//! refusal after those is run again as any `infra` ending. The text is read before
//! [`lost_of`]: when a detail holds both, the tree list is what the host could not use, and the
//! lost object, if there is one, is found again by the next attempt's refusal.
//!
//! **A tree list the store no longer has.** tierstore's provider refuses a start whose list is
//! not in the store with `no tree list at <key>`. The collector of tree lists deletes a list no
//! open operation names once it is a day old, and a list written create-only keeps the time of
//! its first write, so an operation that takes up an old list (from the 600 s memo, or a write
//! that found the key there) after the collector last read the rows can find it deleted. That
//! start is read as a refused list too: the miss path's first step drops the action's
//! remembered trees, so the next attempt writes the list again (the store no longer has it, so
//! the create-only write stores it), and the run spends no attempt.
//!
//! **An input the host could not read.** A job service result says the job's inputs failed on its
//! host with `input_failure` (the agent's code: `input-unreadable`, `host-port-lost`), its reason
//! then being input-failed. That is the host's failure whatever the job's state, reason and exit,
//! so it is read before anything else of the result ([`input_failed`]): it is read before a wall
//! limit, a memory kill or a cancel by another client too, and the run is `input-failed`
//! ([`Settled::InputFailed`]): run again as an `infra` ending is, and at the last attempt
//! answered `UNAVAILABLE` with a message that names the host and the code. Only the code's leading
//! run of lower-case letters, digits and dashes is taken. A start that failed is read for the
//! refused tree list and the lost object first, which the frontend acts on. The job service at
//! this revision cannot be asked to place the next attempt away from the host, so the next job
//! goes where the service places it.
//!
//! The agent sets `input_failure` only on a job that did not succeed, and the task tool exits 0
//! whenever the action ran and was not killed, so an action whose compiler could not read a
//! declared input because the host's tree answered EIO comes back as a clean result with the
//! action's exit code 1.
//! Until the host reports that itself, the frontend's ingest is asked about such a result too
//! ([`Ingest::unreadable_input`](super::Ingest::unreadable_input)): when the action's standard
//! error holds the compiler's own could-not-open line for one of its declared input files with
//! the text of EIO, the run is `input-failed` as above, naming that file and the host.
//!
//! **Memory is the job service's to retry.** This server sends a job no memory request, and
//! never runs a memory ending again: the job service retries both itself. A job killed at its
//! own memory is run again with a larger booking, and a job the kernel ended because its host
//! ran out of memory is placed again (jobscheduler's `docs/design/memory-over-time.md`, build
//! step 1). It ends the job failed with reason memory or host-memory only once it has given up,
//! so every such ending this server sees is at the job service's bound, and its callers are
//! answered at once, spending none of [`RESUBMITS`]: `out-of-memory` is the action's,
//! `FAILED_PRECONDITION` with `ACTION_OUT_OF_MEMORY`; `host-memory` is the farm's,
//! `UNAVAILABLE` naming the job's last host, and never `ACTION_OUT_OF_MEMORY`. An input failure
//! is still read first, as above. The reason is read as its number ([`HOST_MEMORY`]), so the
//! check stays the same whatever `js-proto` names; a job service of the release before never
//! sends it, and its host-memory kills stay plain failures, run again as an `infra` ending.
//!
//! What a job that did not end well wrote goes with the status as a detail, cut to a cap
//! ([`output`](super::output)); the code and the message above are unchanged by it.
//!
//! A job this executor cancelled for its callers is not judged here: they are answered
//! `CANCELLED`.

use js_proto::v1::{Job, JobResult, JobState, RefusalCode, ResultReason, StartFailureCode};
use kbf_front::ERROR_DOMAIN;
use kbf_job_client::Error;
use kbf_proto::google::rpc::{self, ErrorInfo};
use prost::Message;
use tonic::Code;

use super::base_check::{suspect_exit, tree_lost};
use super::busy::busy;
use super::refused::Refusal;
use super::traits::{LostObject, MissPath};

/// How many times an operation is submitted again after a run that ended for a reason of the
/// farm's (`infra`, `lost`, `input-failed`): each is a new attempt, a new job and a new key.
pub(crate) const RESUBMITS: u32 = 2;

/// How many runs of one operation that ended in a refused tree list, or in a manifest of its tree
/// the store did not have ([`Settled::ManifestLost`]), are run again without spending an attempt
/// of [`RESUBMITS`]: for a refused list, the first has the frontend write the list again with its
/// L2 sidecar, the second has it give the action's jobs the tree as manifests; for a lost
/// manifest, each has it write the next tree checked, every manifest stored again. One after
/// these is an ordinary `infra` ending. Counted by the operation's task, from zero: an operation
/// taken up from the state store starts its count again.
pub(crate) const LIST_REFUSALS: u32 = 2;

/// The number of the job service's `RESULT_REASON_HOST_MEMORY`, appended to `ResultReason` after
/// input-failed: the job's host ran out of memory, and the job service placed the job again
/// until it gave up. Read from `JobResult.reason` as a number.
pub(super) const HOST_MEMORY: i32 = ResultReason::HostMemory as i32;

/// The task tool's exit code for an action that ran and that SIGKILL ended (its deadline, or a
/// kill from outside the task tool), its object committed: kbf-task's `EXIT_KILLED`. A job that
/// ended so is read as a clean result is ([`promote`]).
pub(super) const TASK_KILLED: i32 = 16;

/// The `ErrorInfo.reason` of an action killed at its memory limit at its last attempt.
pub const OUT_OF_MEMORY_REASON: &str = "ACTION_OUT_OF_MEMORY";

/// What an ended job comes to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Verdict {
    /// The action ran and its pack is to be ingested.
    Ingest,
    /// The job did not produce a result.
    Settled(Settled),
    /// The job did not start because the host refused its tree list as not mountable through
    /// tierstore: the frontend takes its miss path before the run ends as
    /// [`Settled::ListRefused`].
    ListRefused,
    /// The job did not start because its host would not start it now, for `0`: not the
    /// action's failure, and the operation places its job again ([`super::refused`]).
    Refused(Refusal),
    /// The job did not start because the store does not have an object of its tree, `object`:
    /// the frontend's state is told before the run ends as `settled`.
    StoreLost {
        /// The object the store answered 404 for.
        object: LostObject,
        /// How the run ends: `infra`.
        settled: Settled,
    },
    /// The job was cancelled by a frontend, for the operation's callers ([`judge_after`]): the
    /// operation is answered CANCELLED, not run again.
    Cancelled,
    /// The job ended in a way a lost object of the kbf base tree causes: the frontend checks
    /// the base tree ([`BaseCheck::Suspect`](super::BaseCheck::Suspect)) before the run ends as `0`.
    BaseSuspect(Settled),
}

/// `verdict`, or, when `suspect` and it settles the run, the same end with the base tree checked
/// first ([`Verdict::BaseSuspect`]).
fn base_suspect(suspect: bool, verdict: Verdict) -> Verdict {
    match verdict {
        Verdict::Settled(settled) if suspect => Verdict::BaseSuspect(settled),
        verdict => verdict,
    }
}

/// A job that did not produce a pack, by what follows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Settled {
    /// Infrastructure: the action runs again.
    Infra(String),
    /// The job did not start because the store does not have a manifest of its tree (an older
    /// manifest an operator deleted, or one the store lost): the frontend has dropped what its
    /// memos say of it, the next attempt's tree is written checked, and the action runs again.
    /// An `infra` ending, whose first [`LIST_REFUSALS`] in an operation, counted with the
    /// refused lists, spend no attempt.
    ManifestLost(String),
    /// The action's timeout: the caller's.
    Timeout,
    /// Killed at its own memory limit, once the job service gave up running it again with a
    /// larger booking: the action's, answered at once.
    OutOfMemory,
    /// Ended because its host ran out of memory, once the job service gave up placing it again:
    /// the farm's, answered at once, naming `0`, the job's last host as the job service names it
    /// (empty when it named none).
    HostMemory(String),
    /// Lost to the host or the job service: the action runs again.
    Lost(&'static str),
    /// The action cannot run here: the caller's to fix.
    Invalid(String),
    /// Input blobs the store no longer has, which the index said it held: the frontend forgot
    /// them, and the client is to upload them again and execute again.
    Missing(Vec<kbf_types::Digest>),
    /// The host refused the job's tree list as not mountable through tierstore, and the frontend
    /// took `0` as its miss path: the action runs again, and the first
    /// [`LIST_REFUSALS`] of these in an operation spend no attempt.
    ListRefused(MissPath),
    /// The job's host could not provide or read its inputs: the farm's failure, never the
    /// action's, and the action runs again.
    InputFailed(InputFailure),
}

/// An input a job's host could not provide or read, and the host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct InputFailure {
    /// The job's host, as the job service names it; empty when it named none.
    pub(crate) host: String,
    /// What failed.
    pub(crate) input: FailedInput,
}

/// What a host could not provide or read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum FailedInput {
    /// The job service's result says so, with the agent's code (`input-unreadable`), cut to its
    /// leading code ([`agent_code`]); empty when the result named none.
    Reported(String),
    /// The action's own standard error says it could not open this declared input file, with
    /// the text of EIO: the path as the action named it.
    Unread(String),
}

impl InputFailure {
    /// What the callers are told: the input, the host, and that the farm failed.
    fn message(&self) -> String {
        let host = match self.host.as_str() {
            "" => "its host".to_owned(),
            host => format!("host {host}"),
        };
        match &self.input {
            FailedInput::Reported(code) if code.is_empty() => format!(
                "the farm could not provide the job's inputs on {host}: the job service \
                 reported an input failure (not the action's own failure)"
            ),
            FailedInput::Reported(code) => format!(
                "the farm could not provide the job's inputs on {host}: the job service \
                 reported {code} (not the action's own failure)"
            ),
            FailedInput::Unread(path) => format!(
                "the farm could not read the action's input {path:?} on {host}: opening it \
                 answered an I/O error (not the action's own failure)"
            ),
        }
    }
}

/// The codes an agent gives a start it refuses, as `js-agent-wire` spells them.
const QUOTA_UNAVAILABLE: &str = "quota-unavailable";
const FILES_UNSUPPORTED: &str = "files-unsupported";
const INVALID_FILE: &str = "invalid-file";
/// The job does not fit what is free on the host.
const NO_CAPACITY: &str = "no-capacity";
/// The host is held: drained for an update, or its update halted. Nothing was created.
const HOST_HELD: &str = "host-held";
/// The host is tainted, and refuses every start until its taint is cleared.
const HOST_TAINTED: &str = "host-tainted";
/// The start's platform is not the one its image is built for, or not one a start can name:
/// the agent's own word is that retrying cannot change it.
const PLATFORM_MISMATCH: &str = "platform-mismatch";
/// The agent could not check that the network the job would get is limited as it was told
/// (its firewall or its job network is missing or changed), and created nothing. The proto has
/// no start-failure code of its own for it: it is a detail of `AGENT_REFUSED`.
const EGRESS_UNCHECKED: &str = "egress-unchecked";

/// The code an agent's detail starts with: its leading run of lower-case letters, digits and
/// dashes. The rest is never read.
fn agent_code(detail: &str) -> &str {
    let end = detail
        .find(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'))
        .unwrap_or(detail.len());
    &detail[..end]
}

/// What tierstore writes right after the SHA-256 of an object the store does not have.
const UPSTREAM_404: &str = ": upstream 404";

/// The SHA-256 of the object a start failure's `detail` says the store answered 404 for: the 64
/// lower-case hex digits right before [`UPSTREAM_404`], that are not the end of a longer run of
/// hex digits, where the status is not the start of a longer number (the first such), or
/// `None`. Nothing else of the detail is read.
pub(super) fn lost_object(detail: &str) -> Option<[u8; 32]> {
    let is_hex = |b: &u8| b.is_ascii_digit() || (b'a'..=b'f').contains(b);
    let bytes = detail.as_bytes();
    let mut from = 0;
    while let Some(found) = detail[from..].find(UPSTREAM_404) {
        let at = from + found;
        from = at + UPSTREAM_404.len();
        let ends = bytes.get(from).is_none_or(|b| !b.is_ascii_digit());
        let Some(start) = at.checked_sub(64) else {
            continue;
        };
        let alone = start == 0 || !is_hex(&bytes[start - 1]);
        let sha = sha256_of(&bytes[start..at]);
        if let (true, true, Some(sha)) = (ends, alone, sha) {
            return Some(sha);
        }
    }
    None
}

/// What tierstore writes right before the key of an object a span of a tree is read from, when
/// the store does not have it.
const SOURCE_MISSING: &str = "source missing: ";

/// The longest object key a store takes, in bytes.
const MAX_KEY_BYTES: usize = 1024;

/// The key of the object a start failure's `detail` says is a missing source of the job's tree:
/// the run of key characters (ASCII letters and digits, `/`, `.`, `_`, `-`) right after
/// [`SOURCE_MISSING`], when it starts `cas/`, names something under it, and is at most
/// [`MAX_KEY_BYTES`] long (the first such), or `None`. Nothing else of the detail is read.
pub(super) fn source_missing(detail: &str) -> Option<String> {
    let is_key = |c: char| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-');
    let mut rest = detail;
    while let Some(found) = rest.find(SOURCE_MISSING) {
        rest = &rest[found + SOURCE_MISSING.len()..];
        let end = rest.find(|c: char| !is_key(c)).unwrap_or(rest.len());
        let key = &rest[..end];
        let named = key
            .strip_prefix("cas/")
            .is_some_and(|under| !under.is_empty());
        if named && key.len() <= MAX_KEY_BYTES {
            return Some(key.to_owned());
        }
    }
    None
}

/// What tierstore's `ListVersionUnsupported` writes before its reason: `tree list not
/// supported: v1_list` (or `missing_sidecar`, `unknown_cell_digest`, `unknown_version`).
pub(super) const LIST_NOT_SUPPORTED: &str = "tree list not supported: ";

/// What tierstore's provider writes before the key of a job's tree list the store does not have
/// (`no tree list at cas/l/<id>`).
pub(super) const LIST_ABSENT: &str = "no tree list at ";

/// Whether a start failure's `detail` says a node refused the job's tree list as not mountable
/// through tierstore, or found no list at its key: [`LIST_NOT_SUPPORTED`] or [`LIST_ABSENT`]
/// anywhere in it. Nothing else of the detail is read.
pub(super) fn list_refused(detail: &str) -> bool {
    detail.contains(LIST_NOT_SUPPORTED) || detail.contains(LIST_ABSENT)
}

/// The object a start failure's `detail` says the store does not have: a manifest
/// ([`lost_object`]) first, else a source ([`source_missing`]).
pub(super) fn lost_of(detail: &str) -> Option<LostObject> {
    lost_object(detail)
        .map(LostObject::Manifest)
        .or_else(|| source_missing(detail).map(LostObject::Source))
}

/// The 32 bytes `hex` (64 bytes, as its one caller cuts it) spells, when every byte is a
/// lower-case hex digit.
fn sha256_of(hex: &[u8]) -> Option<[u8; 32]> {
    let digit = |b: u8| match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        _ => None,
    };
    let mut sha = [0_u8; 32];
    for (byte, pair) in sha.iter_mut().zip(hex.chunks_exact(2)) {
        *byte = digit(pair[0])? << 4 | digit(pair[1])?;
    }
    Some(sha)
}

/// The SHA-256 `sha` in lower-case hex.
pub(super) fn hex(sha: &[u8; 32]) -> String {
    sha.iter().map(|b| format!("{b:02x}")).collect()
}

/// An infrastructure ending, `what` logged with the job id and the detail's length: `what` holds
/// no word of the detail, but for an input-unavailable start's reason ([`reason_of`]).
fn infra(job: &Job, what: &str) -> Verdict {
    let detail_bytes = job.start_failure_detail.len();
    tracing::warn!(job = %job.id, detail_bytes, "{what}");
    Verdict::Settled(Settled::Infra(what.to_owned()))
}

/// The verdict on a job whose `result` says its inputs failed on its host (`input_failure`, or
/// reason input-failed), or `None`.
fn input_failed(job: &Job, result: &JobResult) -> Option<Verdict> {
    let named = result.input_failure.as_deref();
    if named.is_none() && result.reason() != ResultReason::InputFailed {
        return None;
    }
    let code = agent_code(named.unwrap_or_default()).to_owned();
    tracing::warn!(job = %job.id, host = %job.host_id, code = %code, "the host could not provide or read the job's inputs");
    Some(Verdict::Settled(Settled::InputFailed(InputFailure {
        host: job.host_id.clone(),
        input: FailedInput::Reported(code),
    })))
}

/// The verdict on `job`, which has ended, with its `result`, when `by_kbf` says whether the state
/// store records that a frontend cancelled it for its operation's callers
/// ([`Rows::cancelled_by_kbf`](super::rows::Rows::cancelled_by_kbf)): a job so cancelled that
/// ended cancelled is [`Verdict::Cancelled`]; any other as [`judge`] has it, a job cancelled with
/// no record (by an operator, at the job service) the farm's.
pub(super) fn judge_after(job: &Job, result: &JobResult, by_kbf: bool) -> Verdict {
    if by_kbf && job.state() == JobState::Cancelled {
        tracing::info!(job = %job.id, "the job was cancelled by a frontend for its operation's callers: the operation is answered CANCELLED");
        return Verdict::Cancelled;
    }
    judge(job, result)
}

/// The verdict on `job`, which has ended, with its `result`.
pub(super) fn judge(job: &Job, result: &JobResult) -> Verdict {
    if job.state() == JobState::FailedToStart {
        return failed_to_start(job, result);
    }
    if let Some(verdict) = input_failed(job, result) {
        return verdict;
    }
    match job.state() {
        JobState::Succeeded => promote(job, result),
        JobState::Failed if result.reason == HOST_MEMORY => host_memory(job),
        JobState::Failed if result.reason() == ResultReason::Exit => promote(job, result),
        JobState::Failed => match result.reason() {
            ResultReason::WallLimit => Verdict::Settled(Settled::Timeout),
            ResultReason::Memory => Verdict::Settled(Settled::OutOfMemory),
            _ => infra(job, "the job failed for a reason this server does not know"),
        },
        JobState::Cancelled => infra(job, "the job was cancelled by another client"),
        JobState::Lost => {
            tracing::warn!(job = %job.id, "the job was lost with its host");
            Verdict::Settled(Settled::Lost("the job was lost with its host"))
        }
        _ => infra(job, "the job ended in a state this server does not know"),
    }
}

/// The verdict on `job`, which failed because its host ran out of memory after the job service
/// placed it again until it gave up ([`HOST_MEMORY`]): the farm's, answered at once, naming the
/// job's host.
fn host_memory(job: &Job) -> Verdict {
    tracing::warn!(job = %job.id, host = %job.host_id, "the job's host ran out of memory, and the job service gave up placing it again");
    Verdict::Settled(Settled::HostMemory(job.host_id.clone()))
}

/// The verdict on `job`, which succeeded, or failed for its exit, by the promotion rule: its
/// pack is ingested only when `result` also says succeeded, for its exit, with exit code 0, or
/// the job and `result` say failed, for its exit, with [`TASK_KILLED`].
fn promote(job: &Job, result: &JobResult) -> Verdict {
    if job.state() == JobState::Failed {
        return match (result.state(), result.exit_code) {
            (JobState::Failed, Some(TASK_KILLED)) => {
                tracing::info!(job = %job.id, "the task tool says SIGKILL ended the action and its object was committed: its pack is read");
                Verdict::Ingest
            }
            (state, Some(TASK_KILLED)) => infra(
                job,
                &format!(
                    "the task tool says the action was killed, but its result says {}",
                    state.as_str_name()
                ),
            ),
            (_, code) => base_suspect(
                code.is_some_and(suspect_exit),
                infra(
                    job,
                    &format!("the task tool exited nonzero (exit code {code:?})"),
                ),
            ),
        };
    }
    match (result.state(), result.reason(), result.exit_code) {
        (JobState::Succeeded, ResultReason::Exit, Some(0)) => Verdict::Ingest,
        (JobState::Succeeded, ResultReason::Exit, Some(code)) => {
            infra(job, &format!("the job succeeded with exit code {code}"))
        }
        (JobState::Succeeded, ResultReason::Exit, None) => {
            infra(job, "the job succeeded with no exit code")
        }
        (JobState::Succeeded, reason, _) => infra(
            job,
            &format!(
                "the job succeeded for a reason other than its exit ({})",
                reason.as_str_name()
            ),
        ),
        (state, _, _) => infra(
            job,
            &format!(
                "the job succeeded but its result says {}",
                state.as_str_name()
            ),
        ),
    }
}

/// The verdict on a job that did not start, with its `result`.
fn failed_to_start(job: &Job, result: &JobResult) -> Verdict {
    if list_refused(&job.start_failure_detail) {
        let detail_bytes = job.start_failure_detail.len();
        tracing::warn!(job = %job.id, detail_bytes, "the job failed to start: the host refused its tree list as not mountable through tierstore");
        return Verdict::ListRefused;
    }
    if let Some(object) = lost_of(&job.start_failure_detail) {
        let detail_bytes = job.start_failure_detail.len();
        let object_named = match &object {
            LostObject::Manifest(sha) => hex(sha),
            LostObject::Source(key) => key.clone(),
        };
        tracing::warn!(job = %job.id, detail_bytes, object = %object_named, "the job failed to start: the store does not have an object of its tree");
        let why = "the job failed to start: the store does not have an object of its tree";
        let settled = match &object {
            LostObject::Manifest(_) => Settled::ManifestLost(why.to_owned()),
            LostObject::Source(_) => Settled::Infra(why.to_owned()),
        };
        return Verdict::StoreLost { object, settled };
    }
    let lost = tree_lost(&job.start_failure_detail);
    base_suspect(lost, failed_to_start_coded(job, result))
}

/// The verdict on a job that did not start, with its `result`, by its input failure or its code.
fn failed_to_start_coded(job: &Job, result: &JobResult) -> Verdict {
    if let Some(verdict) = input_failed(job, result) {
        return verdict;
    }
    match job.start_failure() {
        StartFailureCode::NoCapacity => not_now(job, Refusal::NoCapacity),
        StartFailureCode::StartTimeout => infra(job, "the job failed to start: start-timeout"),
        StartFailureCode::ExclusiveNotReady => {
            infra(job, "the job failed to start: exclusive-not-ready")
        }
        StartFailureCode::InputUnavailable => input_unavailable(job),
        StartFailureCode::AgentRefused => match agent_code(&job.start_failure_detail) {
            QUOTA_UNAVAILABLE => {
                tracing::warn!(job = %job.id, "the host refused the start: its scratch quota is out of order");
                Verdict::Settled(Settled::Lost("the host's scratch quota is out of order"))
            }
            FILES_UNSUPPORTED => infra(job, "the host cannot write the files of a job"),
            INVALID_FILE => Verdict::Settled(Settled::Invalid(
                "the host refused a file of the job".to_owned(),
            )),
            code @ (NO_CAPACITY | HOST_HELD) if code != job.start_failure_detail => {
                retried_by_the_service(job, code)
            }
            NO_CAPACITY => not_now(job, Refusal::NoCapacity),
            HOST_HELD => not_now(job, Refusal::HostHeld),
            HOST_TAINTED => not_now(job, Refusal::HostTainted),
            PLATFORM_MISMATCH => Verdict::Settled(Settled::Invalid(
                "the host refused to start the job: platform-mismatch (the job's image is not \
                 built for the platform the job names, so no host can ever run it)"
                    .to_owned(),
            )),
            "host-unsafe" => infra(job, "the job failed to start: host-unsafe"),
            EGRESS_UNCHECKED => infra(
                job,
                "the host refused to start the job: its agent could not check the limits of \
                 the job's network (egress-unchecked)",
            ),
            code => infra(job, &unnamed(code, "the host refused to start the job")),
        },
        StartFailureCode::Unspecified => {
            let number = match job.start_failure {
                0 => String::new(),
                number => format!("start-failure-{number}"),
            };
            infra(job, &unnamed(&number, "the job failed to start"))
        }
    }
}

/// The fixed phrase of a start whose host could not have one of its inputs.
const INPUT_UNAVAILABLE: &str = "input-unavailable";

/// The verdict on `job`, which failed to start because its host could not have one of its
/// inputs: the farm's, answered and logged as the fixed phrase followed by the host's reason
/// ([`reason_of`]), such as `provider-wait: <the provider's message>` for a provider that did
/// not mount a source in time, or the fixed phrase alone when the host gave none.
fn input_unavailable(job: &Job) -> Verdict {
    let what = format!("the job failed to start: {INPUT_UNAVAILABLE}");
    match reason_of(&job.start_failure_detail) {
        Some(reason) => infra(job, &format!("{what}: {reason}")),
        None => infra(job, &what),
    }
}

/// The most bytes of a host's reason a message carries ([`reason_of`]), its `…` included.
const REASON_BYTES: usize = 256;

/// What ends a reason that was cut.
const CUT: char = '\u{2026}';

/// The reason in an input-unavailable start's `detail`, as the callers are told it and the log
/// says it, or `None` when nothing of it is left:
///
/// - **One line.** Each run of white space and control characters becomes one space, and the
///   leading code (`input-unavailable`) and the `:` and spaces after it are dropped.
/// - **Plain words only** ([`shown`]). A word is given only when, less the quotes, brackets
///   and punctuation around it, it is ASCII letters, digits and `._-/`; and even then not a
///   host path, a URL, a flag, an address or a word that looks like a token. The agent strips
///   host paths too; this server holds its own rule rather than trust every agent's revision,
///   and holds it by what it lets through, not by what it knows to keep out.
/// - **At most [`REASON_BYTES`] bytes** ([`bounded`]). A longer reason is cut at the end of
///   the last word that fits and ends in `…`; a first word too long to fit is itself cut
///   inside it.
fn reason_of(detail: &str) -> Option<String> {
    let line = detail
        .split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|word| !word.is_empty())
        .map(shown)
        .collect::<Vec<_>>()
        .join(" ");
    // The code is dropped only as a word of its own: `input-unavailable-ish` is not it.
    let rest = match line.strip_prefix(INPUT_UNAVAILABLE) {
        Some(after) if after.is_empty() || after.starts_with([':', ' ']) => after,
        _ => line.as_str(),
    };
    let rest = rest.trim_start_matches([':', ' ']);
    (!rest.is_empty()).then(|| bounded(rest))
}

/// What may stand around a word and is kept as it is: quotes, brackets and punctuation.
const AROUND: [char; 13] = [
    '\'', '"', '`', '(', ')', '[', ']', '<', '>', ',', ';', ':', '.',
];

/// `word` as a reason may give it ([`reason_of`]): what is around it ([`AROUND`]) kept, and
/// what is within it given when it is a plain word, else named for what it is: `<path>` for a
/// path on the host (it starts with `/`, or a `:` leads into one), `<address>` for a network
/// address ([`address`]), `<withheld>` for anything else that is not plain ([`plain`]).
fn shown(word: &str) -> String {
    let within = word.trim_matches(AROUND);
    if within.is_empty() {
        return word.to_owned();
    }
    let before = &word[..word.len() - word.trim_start_matches(AROUND).len()];
    let after = &word[word.trim_end_matches(AROUND).len()..];
    let named = if within.contains("://") {
        "<withheld>"
    } else if within.starts_with('/') || within.contains(":/") {
        "<path>"
    } else if address(within) {
        "<address>"
    } else if plain(within) {
        within
    } else {
        "<withheld>"
    };
    format!("{before}{named}{after}")
}

/// Whether `word` is a network address, a `/prefix` after it or not: an IP address, an IPv4
/// address with a `:port`, or anything holding two `:` or more (an IPv6 address in any form).
fn address(word: &str) -> bool {
    let host = word.split('/').next().unwrap_or_default();
    let v4 = host.split(':').next().unwrap_or_default();
    host.parse::<std::net::IpAddr>().is_ok()
        || v4.parse::<std::net::Ipv4Addr>().is_ok()
        || host.matches(':').count() >= 2
}

/// Whether `word` may be given: ASCII letters, digits and `._-/` only (so no `user:password`),
/// not a flag (it starts with `-`), and not like a token: 12 bytes or more holding both an upper-case letter and a
/// digit (a JWT, an access key; a lower-case digest or key is given).
fn plain(word: &str) -> bool {
    let token = word.len() >= 12
        && word.bytes().any(|b| b.is_ascii_uppercase())
        && word.bytes().any(|b| b.is_ascii_digit());
    !token
        && !word.starts_with('-')
        && word
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-/".contains(&b))
}

/// `reason` whole when it is at most [`REASON_BYTES`] bytes, else cut as [`reason_of`] says.
/// Every word of a reason is ASCII ([`shown`]), so each byte ends a character.
fn bounded(reason: &str) -> String {
    if reason.len() <= REASON_BYTES {
        return reason.to_owned();
    }
    let end = REASON_BYTES - CUT.len_utf8();
    let part = reason.get(..end).unwrap_or(reason);
    // A space right after the part ends a word there; else the part's last space does.
    let kept = match reason.get(end..).is_some_and(|rest| rest.starts_with(' ')) {
        true => part,
        false => part.rfind(' ').map_or(part, |space| &part[..space]),
    };
    format!("{}{CUT}", kept.trim_end())
}

/// The most bytes of a code this server does not name that lead a message ([`unnamed`]).
pub(super) const CODE_BYTES: usize = 64;

/// `what`, led by `code` (a run of lower-case letters, digits and dashes, as [`agent_code`]
/// reads one, or the job service's number of a code) cut to [`CODE_BYTES`]: what the callers of a
/// start that failed on a code this server does not name are answered, and what is logged.
/// `what` alone when `code` is empty.
fn unnamed(code: &str, what: &str) -> String {
    match code.get(..CODE_BYTES).unwrap_or(code) {
        "" => what.to_owned(),
        code => format!("{code}: {what}"),
    }
}

/// The verdict on `job`, refused `code` (`no-capacity`, `host-held`) with more after the code:
/// the hosts that refused it, which is how a job service that places such a start again itself
/// ends the job once it gives up. The job service has retried it, so it is an ordinary `infra`
/// ending (the operation's attempts bound it), not a refusal placed again for free: placing it
/// again here would retry it twice over. The hosts are not read.
fn retried_by_the_service(job: &Job, code: &str) -> Verdict {
    infra(
        job,
        &format!(
            "the host refused to start the job ({code}), and the job service placed it again \
             until it gave up"
        ),
    )
}

/// The verdict on `job`, whose host would not start it now, for `refusal`.
fn not_now(job: &Job, refusal: Refusal) -> Verdict {
    tracing::warn!(job = %job.id, host = %job.host_id, code = refusal.code(), "the host would not start the job now: it is placed again");
    Verdict::Refused(refusal)
}

/// The ending of a job the service no longer knows, after it was seen.
pub(super) fn forgotten() -> Settled {
    Settled::Lost("the job service no longer knows the job")
}

/// What a submit that failed with `error` comes to; `None` when nothing is decided, because
/// nothing was sent, the answer was lost, or the service is busy or will not serve this frontend
/// now ([`busy`]: a `RESOURCE_EXHAUSTED` and an `UNAUTHENTICATED` among them), and the same
/// submit is sent again.
pub(super) fn refused(error: &Error) -> Option<Settled> {
    match error {
        error if busy(error) => None,
        Error::Unreachable(_) | Error::Transport(_) | Error::Decode(_) => None,
        Error::Refused(refusal) => Some(match refusal.code() {
            RefusalCode::JobIdConflict => Settled::Infra(
                "the job service holds another job under this job's id (job-id-conflict)"
                    .to_owned(),
            ),
            code @ (RefusalCode::NoCapableHost
            | RefusalCode::WallTimeNotPositive
            | RefusalCode::WallTimeAboveCeiling) => Settled::Invalid(format!(
                "the job service refused the job: {}",
                code.as_str()
            )),
            RefusalCode::Unspecified => Settled::Infra(
                "the job service refused the job for a reason this server does not know".to_owned(),
            ),
        }),
        Error::Status {
            code: Code::InvalidArgument,
            ..
        } => Some(Settled::Invalid(
            "the job service refused the job as written (INVALID_ARGUMENT)".to_owned(),
        )),
        Error::Status { code, .. } => Some(Settled::Infra(format!(
            "the job service did not take the job ({code:?})"
        ))),
        Error::TooMany(_) | Error::Stuck(_) => Some(Settled::Infra(
            "the job service gave an answer a submit does not have".to_owned(),
        )),
    }
}

impl Settled {
    /// Whether the operation is submitted again, if it has an attempt left ([`RESUBMITS`]):
    /// an infrastructure, lost or input-failed ending, and a tree list the host refused. The
    /// action's own timeout, an action that cannot run here, inputs the client is to upload again
    /// and a memory ending (the job service's to retry, and it has given up) are answered at once.
    pub(super) const fn retried(&self) -> bool {
        matches!(
            self,
            Self::Infra(_)
                | Self::ManifestLost(_)
                | Self::Lost(_)
                | Self::ListRefused(_)
                | Self::InputFailed(_)
        )
    }

    /// Whether the run is one of the operation's [`LIST_REFUSALS`] that spend no attempt while
    /// that many are left: a refused tree list, or a manifest of its tree the store did not
    /// have. The frontend writes the next attempt's tree again for either.
    pub(super) const fn free(&self) -> bool {
        matches!(self, Self::ListRefused(_) | Self::ManifestLost(_))
    }

    /// The status the callers are answered with when this is the operation's last run.
    pub(super) fn status(&self) -> rpc::Status {
        let status = |code: Code, message: &str| rpc::Status {
            code: code as i32,
            message: message.to_owned(),
            details: Vec::new(),
        };
        match self {
            Self::Infra(why) | Self::ManifestLost(why) => status(Code::Unavailable, why),
            Self::Lost(why) => status(Code::Unavailable, why),
            Self::InputFailed(failure) => status(Code::Unavailable, &failure.message()),
            Self::ListRefused(path) => status(
                Code::Unavailable,
                match path {
                    MissPath::Republish => {
                        "the host refused the job's tree list as not mountable (the list was \
                         written again with its sidecar)"
                    }
                    MissPath::Manifests => {
                        "the host refused the job's tree list as not mountable (the tree is \
                         given as manifests)"
                    }
                },
            ),
            Self::Timeout => status(Code::DeadlineExceeded, "the action ran out of time"),
            Self::OutOfMemory => with_reason(
                status(
                    Code::FailedPrecondition,
                    "the action passed its memory limit, and the job service gave up running it \
                     again with a larger booking",
                ),
                OUT_OF_MEMORY_REASON,
            ),
            Self::HostMemory(host) => {
                let host = match host.as_str() {
                    "" => "its host".to_owned(),
                    host => format!("host {host}"),
                };
                status(
                    Code::Unavailable,
                    &format!(
                        "the job's host ran out of memory (host-memory, last on {host}), and the \
                         job service placed it again until it gave up (not the action's own \
                         memory limit)"
                    ),
                )
            }
            Self::Invalid(why) => status(Code::InvalidArgument, why),
            Self::Missing(digests) => kbf_front::missing_status(digests),
        }
    }
}

/// `answer` with an `ErrorInfo` of kbf's domain and `reason` among its details.
fn with_reason(mut answer: rpc::Status, reason: &str) -> rpc::Status {
    let info = ErrorInfo {
        reason: reason.to_owned(),
        domain: ERROR_DOMAIN.to_owned(),
        metadata: Default::default(),
    };
    answer.details.push(prost_types::Any {
        type_url: super::output::ERROR_INFO.to_owned(),
        value: info.encode_to_vec(),
    });
    answer
}

#[cfg(test)]
#[path = "outcome_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "outcome_list_tests.rs"]
mod list_tests;

#[cfg(test)]
#[path = "outcome_input_tests.rs"]
mod input_tests;

#[cfg(test)]
#[path = "outcome_refused_tests.rs"]
mod refused_tests;

#[cfg(test)]
#[path = "outcome_detail_tests.rs"]
mod detail_tests;

#[cfg(test)]
#[path = "outcome_host_memory_tests.rs"]
mod host_memory_tests;

#[cfg(test)]
#[path = "outcome_killed_tests.rs"]
mod killed_tests;
