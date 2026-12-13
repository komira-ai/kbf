//! A frontend's cancel of an operation's job is recorded in the state store before it is sent,
//! and only by the frontend that still runs the operation; a record that cannot be written or
//! read is no record, and changes no verdict but a cancelled job's. The take-up of a cancelled
//! job by that record is in `run_cancel_taker_tests.rs`. On the rig of the executor's tests: two
//! executors over one state store and one job service, and the paused clock.

use std::sync::atomic::Ordering;

use js_proto::v1::{Job, JobResult, JobState, ResultReason};
use kbf_front::{Dispatch, Finished};
use kbf_types::OperationId;
use tonic::Code;

use super::taker_tests::{
    answered_or_run_again, cancelled_at_the_job_service, code_of, job_state,
    left_by_a_gone_process, recorded_by_hand, stored,
};
use crate::executor::outcome::{Settled, Verdict, judge_after};
use crate::executor::rows::op_key;
use crate::executor::task::RunId;
use crate::executor::tests::{Caller, locked};
use crate::executor::{Running, job_id};

/// Catches a store that cannot say whether a frontend cancelled the job taken as saying it did:
/// with the record there but its read failing, the frontend that takes the operation up runs it
/// again as the farm's failure, as before the record.
#[tokio::test(start_paused = true)]
async fn a_record_that_cannot_be_read_is_no_record() {
    let rig = stored().await;
    let job = left_by_a_gone_process(&rig, 61);
    recorded_by_hand(&rig, OperationId(61), &job);
    cancelled_at_the_job_service(&rig, &job).await;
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
