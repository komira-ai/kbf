//! A frontend that takes up an operation whose job ended cancelled answers it by the state
//! store's `exec/cancel/` row: CANCELLED when the row names the job (a frontend cancelled it for
//! the operation's callers), run again as the farm's failure when there is no row (an
//! operator's cancel). On the rig of the executor's tests, the state store and the paused clock.
//!
//! The record is written here byte for byte through the store, not by the code that writes it,
//! so that these tests build on the executor before the record existed as well;
//! `the_owners_record_names_its_job_for_at_least_ten_minutes` holds the writer to the same key
//! and bytes.

use std::time::Duration;

use js_proto::v1::{JobSpec, JobState, NetworkLevel};
use kbf_front::Finished;
use kbf_state::{Cond, Store, Txn};
use kbf_types::OperationId;
use tonic::Code;

use crate::executor::rows::{Look, OpRow};
use crate::executor::task::RunId;
use crate::executor::tests::{IMAGE, Rig, Setup, digest_of};
use crate::executor::{Running, job_id};

/// The grace of these tests: shorter than a job's wall limit at the fake (six minutes).
const GRACE: Duration = Duration::from_secs(30);

pub(super) async fn stored() -> Rig {
    let setup = Setup {
        store: true,
        record: false,
    };
    Rig::build(setup, |cfg| cfg.no_caller_grace = GRACE).await
}

pub(super) fn job_state(rig: &Rig, job: &str) -> JobState {
    let jobs = rig.fake.jobs();
    jobs.iter().find(|j| j.id == job).expect("the job").state()
}

pub(super) fn code_of(finished: &Finished) -> i32 {
    match finished {
        Finished::Failed(status) => status.code,
        other => panic!("not a failure: {other:?}"),
    }
}

/// The row of an operation a gone process left, its job of attempt 0 running on a host.
pub(super) fn left_by_a_gone_process(rig: &Rig, operation: u64) -> String {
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

/// Writes the `exec/cancel/` row a frontend writes before it cancels `job` of `operation`: the
/// key `exec/cancel/<operation, 16 hex digits>`, the value the version byte 1 and then the job's
/// id.
pub(super) fn recorded_by_hand(rig: &Rig, operation: OperationId, job: &str) {
    let mut value = vec![1];
    value.extend(job.as_bytes());
    let key = format!("exec/cancel/{:016x}", operation.0);
    let store = rig.store.as_ref().expect("a store");
    let written = store.txn(Txn::new().put(key, value, Cond::Any));
    assert!(matches!(written, Ok(Ok(_))), "the record is not written");
}

/// Cancels `job` at the job service, as an operator or a frontend does, and its host stops it.
pub(super) async fn cancelled_at_the_job_service(rig: &Rig, job: &str) {
    let client = rig.fake.client().expect("a client");
    client.cancel_job(job).await.expect("cancelled");
    assert!(
        rig.fake.host_stopped(job),
        "the host was not asked to stop the job"
    );
    assert_eq!(job_state(rig, job), JobState::Cancelled);
}

/// Until the state store has the answer of `operation`, or a job of its next attempt was
/// submitted: what a frontend that took it up did.
pub(super) async fn answered_or_run_again(rig: &Rig, operation: OperationId) {
    let reader = rig.rows("reader");
    let again = job_id(&rig.cfg.frontend, RunId::new(operation, 1));
    rig.until("the operation is answered, or run again", || {
        matches!(reader.look(operation), Ok(Look::Done(..))) || rig.fake.submitted(&again).is_some()
    })
    .await;
}

/// Catches a cancel kbf made itself that the frontend taking the operation up runs again as the
/// farm's failure: a process recorded its cancel of its operation's job and cancelled it, then
/// stopped before its answer, so the operation's row is left with the job ended cancelled. The
/// frontend that takes the operation up answers it CANCELLED in the store, and no job of a next
/// attempt is submitted.
#[tokio::test(start_paused = true)]
async fn a_job_kbf_cancelled_is_answered_cancelled_by_the_frontend_that_takes_it_up() {
    let rig = stored().await;
    let operation = OperationId(62);
    let job = left_by_a_gone_process(&rig, 62);
    recorded_by_hand(&rig, operation, &job);
    cancelled_at_the_job_service(&rig, &job).await;
    let reader = rig.rows("reader");
    assert!(
        matches!(reader.look(operation), Ok(Look::Open(row)) if row.owner == "gone"),
        "the operation's row is left"
    );

    let running = Running::spawn(&rig.exec);
    running.kept(1).await;
    assert_eq!(rig.counted("kbf_executor_operations_reattached_total "), 1);
    answered_or_run_again(&rig, operation).await;
    assert_eq!(
        rig.calls_of("SubmitJob"),
        0,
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
    cancelled_at_the_job_service(&rig, &job).await;

    let running = Running::spawn(&rig.exec);
    running.kept(1).await;
    answered_or_run_again(&rig, OperationId(60)).await;
    let again = job_id(&rig.cfg.frontend, RunId::new(OperationId(60), 1));
    assert!(rig.fake.submitted(&again).is_some(), "not run again");
    running.stop().await;
}
