//! A frontend's cancel of an operation's job is recorded in the state store before it is sent,
//! and a frontend that takes the operation up and reads the job ended cancelled answers it
//! CANCELLED by that record; a job cancelled with no record (an operator's) runs again as the
//! farm's failure, as before. On the rig of the executor's tests: two executors over one state
//! store and one job service, and the paused clock.

use std::sync::atomic::Ordering;
use std::time::Duration;

use js_proto::v1::{Job, JobResult, JobSpec, JobState, NetworkLevel, ResultReason};
use kbf_front::{Dispatch, Finished};
use kbf_types::OperationId;
use tonic::Code;

use crate::executor::outcome::{Settled, Verdict, judge_after};
use crate::executor::rows::{Look, OpRow, op_key};
use crate::executor::task::RunId;
use crate::executor::tests::{Caller, IMAGE, Rig, Setup, digest_of, locked, settle, until_now};
use crate::executor::{Running, job_id};

/// The grace of these tests: shorter than a job's wall limit at the fake (six minutes).
const GRACE: Duration = Duration::from_secs(30);

async fn stored() -> Rig {
    let setup = Setup {
        store: true,
        record: false,
    };
    Rig::build(setup, |cfg| cfg.no_caller_grace = GRACE).await
}

fn job_state(rig: &Rig, job: &str) -> JobState {
    let jobs = rig.fake.jobs();
    jobs.iter().find(|j| j.id == job).expect("the job").state()
}

fn code_of(finished: &Finished) -> i32 {
    match finished {
        Finished::Failed(status) => status.code,
        other => panic!("not a failure: {other:?}"),
    }
}

/// The row of an operation a gone process left, its job of attempt 0 running on a host.
fn left_by_a_gone_process(rig: &Rig, operation: u64) -> String {
    let id = job_id(&rig.cfg.frontend, RunId::new(OperationId(operation), 0));
    rig.fake
        .record(JobSpec {
            job_id: id.clone(),
            image: IMAGE.to_owned(),
            wall_limit_seconds: Some(360),
            network: NetworkLevel::None.into(),
            constraints: Some(rig.cfg.constraints()),
            ..JobSpec::default()
        })
        .expect("a job");
    rig.host_runs(&id);
    let action = digest_of(1);
    let row = OpRow {
        owner: String::new(),
        instance: "main".to_owned(),
        hash: action.hash_hex(),
        size: action.size_bytes,
        attempt: 0,
        job: id.clone(),
        key: Some(format!("cas/b/{operation}-0/aa")),
        whole_machine: false,
        tree: None,
        class: None,
    };
    rig.rows("gone")
        .put_op(OperationId(operation), &row)
        .expect("row");
    id
}

/// Until the state store has the answer of `operation`, or a job of its next attempt was
/// submitted: what a frontend that took it up did.
async fn answered_or_run_again(rig: &Rig, operation: OperationId) {
    let reader = rig.rows("reader");
    let again = job_id(&rig.cfg.frontend, RunId::new(operation, 1));
    rig.until("the operation is answered, or run again", || {
        matches!(reader.look(operation), Ok(Look::Done(..))) || rig.fake.submitted(&again).is_some()
    })
    .await;
}

/// Catches a cancel kbf made itself that the frontend taking the operation up runs again as the
/// farm's failure: `p-main`'s grace runs out on its operation, whose job it records as
/// cancelled and cancels; its answer's write fails, so the operation's row is left, as when a
/// frontend stops between its cancel and its answer. `p-other` takes the operation up, reads
/// the job ended cancelled, and answers the operation CANCELLED in the store; no job of a next
/// attempt is submitted.
#[tokio::test(start_paused = true)]
async fn a_job_kbf_cancelled_is_answered_cancelled_by_the_frontend_that_takes_it_up() {
    let rig = stored().await;
    let caller = rig.submit(1);
    let job = rig.submitted(&caller, 0).await;
    rig.host_runs(&job);
    let operation = caller.operation();
    drop(caller);
    settle().await;
    let store = rig.store.as_ref().expect("a store");
    rig.advance(GRACE - Duration::from_millis(1)).await;
    // From here the first write is the record of the cancel, the second the answer.
    store.fail_nth_write(2);
    rig.advance(Duration::from_millis(1)).await;
    until_now(|| rig.calls_of("CancelJob") == 1 && store.fail_write.load(Ordering::SeqCst) == 0)
        .await;
    assert!(
        rig.fake.host_stopped(&job),
        "the host was not asked to stop the job"
    );
    assert_eq!(job_state(&rig, &job), JobState::Cancelled);
    let reader = rig.rows("reader");
    assert!(
        matches!(reader.look(operation), Ok(Look::Open(row)) if row.owner == "p-main"),
        "the operation's row is left"
    );
    assert_eq!(reader.cancelled_by_kbf(operation, &job), Ok(true));

    let other = rig.executor("p-other");
    let running = Running::spawn(&other);
    running.kept(1).await;
    assert_eq!(rig.counted("kbf_executor_operations_reattached_total "), 1);
    answered_or_run_again(&rig, operation).await;
    assert_eq!(
        rig.calls_of("SubmitJob"),
        1,
        "the cancelled job was run again as the farm's failure"
    );
    let Ok(Look::Done(_, finished)) = reader.look(operation) else {
        panic!("not answered");
    };
    assert_eq!(code_of(&finished), Code::Cancelled as i32);
    running.stop().await;
}

/// Catches a cancel with no record taken as kbf's: a job an operator cancelled at the job
/// service, of an operation a gone process left, is run again as the farm's failure by the
/// frontend that takes the operation up, as before the record.
#[tokio::test(start_paused = true)]
async fn a_job_cancelled_with_no_record_is_run_again_as_the_farms_failure() {
    let rig = stored().await;
    let job = left_by_a_gone_process(&rig, 60);
    let operator = rig.fake.client().expect("a client");
    operator.cancel_job(&job).await.expect("cancelled");
    assert!(
        rig.fake.host_stopped(&job),
        "the host was not asked to stop the job"
    );
    assert_eq!(job_state(&rig, &job), JobState::Cancelled);

    let running = Running::spawn(&rig.exec);
    running.kept(1).await;
    answered_or_run_again(&rig, OperationId(60)).await;
    let again = job_id(&rig.cfg.frontend, RunId::new(OperationId(60), 1));
    assert!(rig.fake.submitted(&again).is_some(), "not run again");
    running.stop().await;
}

/// Catches a store that cannot say whether a frontend cancelled the job taken as saying it did:
/// with the record there but its read failing, the frontend that takes the operation up runs it
/// again as the farm's failure, as before the record.
#[tokio::test(start_paused = true)]
async fn a_record_that_cannot_be_read_is_no_record() {
    let rig = stored().await;
    let job = left_by_a_gone_process(&rig, 61);
    rig.rows("gone")
        .mark_cancelled(OperationId(61), &job, Duration::ZERO)
        .expect("recorded");
    rig.fake
        .client()
        .expect("a client")
        .cancel_job(&job)
        .await
        .expect("cancelled");
    assert!(
        rig.fake.host_stopped(&job),
        "the host was not asked to stop the job"
    );
    let store = rig.store.as_ref().expect("a store");
    // The take-up reads the operation rows, then the gone process's liveness row; the third
    // read is the record's.
    store.fail_nth_read(3);
    let running = Running::spawn(&rig.exec);
    running.kept(1).await;
    answered_or_run_again(&rig, OperationId(61)).await;
    assert_eq!(
        store.fail_read.load(Ordering::SeqCst),
        0,
        "the reads were not as counted"
    );
    let again = job_id(&rig.cfg.frontend, RunId::new(OperationId(61), 1));
    assert!(rig.fake.submitted(&again).is_some(), "not run again");
    running.stop().await;
}

/// Catches a cancel lost because its record could not be written: the job is cancelled
/// without it and the operation answered CANCELLED, as before the record.
#[tokio::test(start_paused = true)]
async fn a_record_that_cannot_be_written_still_cancels_the_job() {
    let rig = stored().await;
    let caller = rig.submit(1);
    let job = rig.submitted(&caller, 0).await;
    rig.host_runs(&job);
    let operation = caller.operation();
    let store = rig.store.as_ref().expect("a store");
    store.fail_nth_write(1);
    assert!(rig.exec.cancel(&caller.name));
    assert_eq!(
        code_of(&rig.until_done(&caller).await),
        Code::Cancelled as i32
    );
    assert_eq!(store.fail_write.load(Ordering::SeqCst), 0);
    assert_eq!(rig.calls_of("CancelJob"), 1);
    assert!(
        rig.fake.host_stopped(&job),
        "the host was not asked to stop the job"
    );
    assert_eq!(job_state(&rig, &job), JobState::Cancelled);
    let reader = rig.rows("reader");
    assert_eq!(reader.cancelled_by_kbf(operation, &job), Ok(false));
}

/// The same with a write of the record whose task breaks: the job is still cancelled.
#[tokio::test(start_paused = true)]
async fn a_record_whose_write_breaks_still_cancels_the_job() {
    let rig = stored().await;
    let caller = rig.submit(1);
    let job = rig.submitted(&caller, 0).await;
    rig.host_runs(&job);
    let store = rig.store.as_ref().expect("a store");
    *locked(&store.before_read) = Some((
        op_key(caller.operation()),
        Box::new(|| panic!("the store broke")),
    ));
    assert!(rig.exec.cancel(&caller.name));
    assert_eq!(
        code_of(&rig.until_done(&caller).await),
        Code::Cancelled as i32
    );
    assert_eq!(rig.calls_of("CancelJob"), 1);
    assert!(
        locked(&store.before_read).is_none(),
        "the record's read ran"
    );
    let reader = rig.rows("reader");
    assert_eq!(reader.cancelled_by_kbf(caller.operation(), &job), Ok(false));
}

/// Catches a caller's CancelOperation that is not recorded: the record names the job it
/// cancelled, after the operation is answered too.
#[tokio::test(start_paused = true)]
async fn a_callers_cancel_is_recorded_before_the_job_is_cancelled() {
    let rig = stored().await;
    let caller = rig.submit(1);
    let job = rig.submitted(&caller, 0).await;
    rig.host_runs(&job);
    assert!(rig.exec.cancel(&caller.name));
    assert_eq!(
        code_of(&rig.until_done(&caller).await),
        Code::Cancelled as i32
    );
    assert_eq!(rig.calls_of("CancelJob"), 1);
    let reader = rig.rows("reader");
    assert_eq!(reader.cancelled_by_kbf(caller.operation(), &job), Ok(true));
}

/// Catches a CancelOperation on a frontend that lost the operation reaching the job of the
/// frontend that took it up: no cancel is sent to the job service, and the operation's callers
/// on the old frontend follow the answer of the new one.
#[tokio::test(start_paused = true)]
async fn a_cancel_on_a_frontend_another_took_the_operation_from_sends_no_cancel() {
    let rig = stored().await;
    let caller = rig.submit(1);
    let job = rig.submitted(&caller, 0).await;
    rig.host_runs(&job);
    let other = rig.executor("p-other");
    let running = Running::spawn(&other);
    running.kept(1).await;
    assert_eq!(rig.counted("kbf_executor_operations_reattached_total "), 1);

    let waiting = Caller::of(rig.exec.wait(&caller.name).expect("open"));
    assert!(rig.exec.cancel(&caller.name));
    rig.advance(rig.cfg.poll).await;
    assert_eq!(
        rig.calls_of("CancelJob"),
        0,
        "the new owner's job was cancelled"
    );
    assert_eq!(job_state(&rig, &job), JobState::Running);
    assert!(rig.fake.finish(&job, 0), "the job ran on");
    assert!(matches!(rig.until_done(&waiting).await, Finished::Ran(_)));
    running.stop().await;
}

/// Catches a record of a cancel that changes the verdict on a job that ended some other way:
/// only a job that ended cancelled is answered CANCELLED by it.
#[test]
fn a_record_does_not_change_the_verdict_on_a_job_that_ended_otherwise() {
    let job = |state: JobState| Job {
        id: "k0-1-0".to_owned(),
        state: state.into(),
        ..Job::default()
    };
    let clean = JobResult {
        state: JobState::Succeeded.into(),
        reason: ResultReason::Exit.into(),
        exit_code: Some(0),
        ..JobResult::default()
    };
    let wall = JobResult {
        reason: ResultReason::WallLimit.into(),
        ..JobResult::default()
    };
    assert_eq!(
        judge_after(&job(JobState::Succeeded), &clean, true),
        Verdict::Ingest
    );
    assert_eq!(
        judge_after(&job(JobState::Failed), &wall, true),
        Verdict::Settled(Settled::Timeout)
    );
    assert_eq!(
        judge_after(&job(JobState::Cancelled), &JobResult::default(), true),
        Verdict::Cancelled
    );
    assert!(matches!(
        judge_after(&job(JobState::Cancelled), &JobResult::default(), false),
        Verdict::Settled(Settled::Infra(_))
    ));
}
