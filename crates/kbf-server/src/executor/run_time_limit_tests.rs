//! The time limit of a run: what an action that names no timeout is given (four times the
//! slowest successful run of its class, or the longest run while its class has none), and how a
//! run the task tool killed at its limit is answered (`DEADLINE_EXCEEDED`, naming the limit,
//! where it came from and how long the command ran, with the action's partial result).

use std::time::Duration;

use js_proto::v1::JobSpec;
use kbf_front::Finished;
use kbf_proto::google::rpc;
use kbf_proto::reapi::{self, ActionResult, ExecutedActionMetadata};
use prost_types::Timestamp;
use tonic::Code;

use crate::executor::Ingested;
use crate::executor::tests::{Rig, error_info, locked};

/// A result of `exit_code` whose command ran `ran_secs`, as the frontend rebuilds it from a
/// task's manifest: the execution's start and end a whole number of seconds apart, and the
/// standard error the action wrote.
fn ran_for(exit_code: i32, ran_secs: i64) -> Ingested {
    let at = |seconds: i64| Some(Timestamp { seconds, nanos: 0 });
    Ingested::Ran {
        result: Box::new(ActionResult {
            exit_code,
            stderr_digest: Some(reapi::Digest {
                hash: "ab".repeat(32),
                size_bytes: 3,
            }),
            execution_metadata: Some(ExecutedActionMetadata {
                execution_start_timestamp: at(1_000_000),
                execution_completed_timestamp: at(1_000_000 + ran_secs),
                ..ExecutedActionMetadata::default()
            }),
            ..ActionResult::default()
        }),
        cached: exit_code == 0,
    }
}

/// The rig's actions name no timeout from now on.
fn names_no_timeout(rig: &Rig) {
    if let Ok(facts) = locked(&rig.inputs.facts).as_mut() {
        facts.timeout = None;
    }
}

/// The deadline the job's task tool is given, as its argument says it.
fn deadline_of(spec: &JobSpec) -> Option<&str> {
    let at = spec.args.iter().position(|arg| arg == "--deadline-ms")?;
    spec.args.get(at + 1).map(String::as_str)
}

/// The spec of the first job of the action of `tag`, once it is submitted.
async fn first_job(rig: &Rig, tag: u8) -> (crate::executor::tests::Caller, String, JobSpec) {
    let caller = rig.submit(tag);
    let job = rig.submitted(&caller, 0).await;
    let spec = rig.fake.submitted(&job).expect("the job's spec");
    (caller, job, spec)
}

/// Runs the action of `tag` to a clean end whose command ran `ran_secs`.
async fn succeeds_after(rig: &Rig, tag: u8, ran_secs: i64) {
    locked(&rig.ingest.script).push_back(ran_for(0, ran_secs));
    let (caller, job, _) = first_job(rig, tag).await;
    rig.host_finishes(&job, 0);
    let finished = rig.until_done(&caller).await;
    assert!(matches!(finished, Finished::Ran(_)), "{finished:?}");
}

/// The status and the partial result of a run answered as killed at its time limit.
fn timed_out(finished: Finished) -> (rpc::Status, ActionResult) {
    match finished {
        Finished::TimedOut { status, partial } => (status, *partial),
        other => panic!("not a run killed at its time limit: {other:?}"),
    }
}

/// Catches an action that names no timeout given one fixed timeout whatever its class has done:
/// once a run of its class succeeded with its command running 1000 s, the next action of the
/// class is given four times that, 4000 s, as the task tool's deadline, and that plus the run
/// margin as the job's wall limit.
#[tokio::test(start_paused = true)]
async fn an_action_that_names_no_timeout_gets_four_times_its_class_slowest_successful_run() {
    let rig = Rig::start().await;
    names_no_timeout(&rig);
    succeeds_after(&rig, 1, 1000).await;
    let (_, _, spec) = first_job(&rig, 2).await;
    assert_eq!(deadline_of(&spec), Some("4000000"));
    assert_eq!(spec.wall_limit_seconds, Some(4300));
}

/// Catches an action that names no timeout, of a class with no successful run yet, given less
/// than the longest run: it is given `--executor-max-run-secs` (here 7200 s) as its deadline,
/// and that plus the run margin as its wall limit.
#[tokio::test(start_paused = true)]
async fn an_action_that_names_no_timeout_and_whose_class_has_no_history_gets_the_longest_run() {
    let rig = Rig::with(|cfg| cfg.max_run = Duration::from_secs(7200)).await;
    names_no_timeout(&rig);
    let (_, _, spec) = first_job(&rig, 1).await;
    assert_eq!(deadline_of(&spec), Some("7200000"));
    assert_eq!(spec.wall_limit_seconds, Some(7500));
}

/// Catches a kill at the longest run answered as the action's own exit 137: a job the task tool
/// ended with exit 16 whose command ran the whole 7200 s it was given is answered
/// `DEADLINE_EXCEEDED`, naming the limit, that it is the longest run and why, and how long the
/// command ran, with reason `ACTION_TIME_LIMIT` and the action's partial result (its exit code
/// and its standard error); counted as a run that ended at its time limit, not one that ran.
#[tokio::test(start_paused = true)]
async fn an_action_killed_at_the_longest_run_is_answered_deadline_exceeded_naming_the_limit() {
    let rig = Rig::with(|cfg| cfg.max_run = Duration::from_secs(7200)).await;
    names_no_timeout(&rig);
    locked(&rig.ingest.script).push_back(ran_for(137, 7200));
    let (caller, job, _) = first_job(&rig, 1).await;
    rig.host_finishes(&job, 16);
    let (status, partial) = timed_out(rig.until_done(&caller).await);
    assert_eq!(status.code, Code::DeadlineExceeded as i32);
    assert_eq!(
        status.message,
        "the action was killed at its time limit of 7200 s, the longest run \
         (--executor-max-run-secs), as it names no timeout and its class has no successful run \
         yet; its command ran 7200 s"
    );
    let info = error_info(&status, "ACTION_TIME_LIMIT").expect("the time limit is named");
    assert_eq!(info.metadata["limit_ms"], "7200000");
    assert_eq!(info.metadata["from"], "max-run");
    assert_eq!(info.metadata["ran_ms"], "7200000");
    assert_eq!(info.metadata.get("slowest_ms"), None);
    assert_eq!(partial.exit_code, 137);
    assert!(partial.stderr_digest.is_some());
    assert_eq!(rig.fake.jobs().len(), 1);
    assert_eq!(
        rig.counted("kbf_executor_runs_total{outcome=\"time_limit\"} "),
        1
    );
    assert_eq!(rig.counted("kbf_executor_runs_total{outcome=\"ran\"} "), 0);
}

/// Catches a kill at a limit from history answered as a bare exit 137: after a run of its class
/// succeeded in 1000 s, an action killed at the 4000 s it was given is answered
/// `DEADLINE_EXCEEDED` naming the limit and the slowest successful run it came from.
#[tokio::test(start_paused = true)]
async fn an_action_killed_at_a_limit_from_history_names_its_class_slowest_run() {
    let rig = Rig::start().await;
    names_no_timeout(&rig);
    succeeds_after(&rig, 1, 1000).await;
    locked(&rig.ingest.script).push_back(ran_for(137, 4000));
    let (caller, job, _) = first_job(&rig, 2).await;
    rig.host_finishes(&job, 16);
    let (status, partial) = timed_out(rig.until_done(&caller).await);
    assert_eq!(status.code, Code::DeadlineExceeded as i32);
    assert_eq!(
        status.message,
        "the action was killed at its time limit of 4000 s, from the slowest successful run of \
         its class, 1000 s (4 times it, within --executor-default-timeout-secs and \
         --executor-max-run-secs), as it names no timeout; its command ran 4000 s"
    );
    let info = error_info(&status, "ACTION_TIME_LIMIT").expect("the time limit is named");
    assert_eq!(info.metadata["limit_ms"], "4000000");
    assert_eq!(info.metadata["from"], "history");
    assert_eq!(info.metadata["slowest_ms"], "1000000");
    assert_eq!(info.metadata["ran_ms"], "4000000");
    assert_eq!(partial.exit_code, 137);
}

/// Catches a kill at the action's own timeout answered as a bare exit 137: an action that names
/// 60 s, killed after its command ran 60 s, is answered `DEADLINE_EXCEEDED` naming its own
/// timeout.
#[tokio::test(start_paused = true)]
async fn an_action_killed_at_its_own_timeout_is_answered_deadline_exceeded_naming_it() {
    let rig = Rig::start().await;
    locked(&rig.ingest.script).push_back(ran_for(137, 60));
    let (caller, job, spec) = first_job(&rig, 1).await;
    assert_eq!(deadline_of(&spec), Some("60000"));
    rig.host_finishes(&job, 16);
    let (status, _) = timed_out(rig.until_done(&caller).await);
    assert_eq!(status.code, Code::DeadlineExceeded as i32);
    assert_eq!(
        status.message,
        "the action was killed at its time limit of 60 s, its own timeout; its command ran 60 s"
    );
    let info = error_info(&status, "ACTION_TIME_LIMIT").expect("the time limit is named");
    assert_eq!(info.metadata["from"], "action");
    assert_eq!(info.metadata["limit_ms"], "60000");
}
