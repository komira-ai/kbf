//! A grace that runs out on an operation another frontend took up cancels nothing: the job is
//! that frontend's, and this one follows its answer. A store that cannot say who runs the
//! operation cancels nothing either, until it can. On the rig of the executor's tests: two
//! executors over one state store and one job service, and the paused clock.

use std::time::Duration;

use js_proto::v1::JobState;
use kbf_front::{Dispatch, Finished};
use tonic::Code;

use crate::executor::Running;
use crate::executor::rows::{Look, op_key};
use crate::executor::tests::{Caller, Rig, Setup, locked, settle, until_now};

/// The grace of these tests: shorter than a job's wall limit at the fake (six minutes).
const GRACE: Duration = Duration::from_secs(30);

const CANCELLED: &str = "kbf_executor_operations_cancelled_no_caller_total ";

async fn stored() -> Rig {
    let setup = Setup {
        store: true,
        record: false,
    };
    Rig::build(setup, |cfg| cfg.no_caller_grace = GRACE).await
}

/// Moves the clock by `total` in steps of a second, as the tasks that read and write the state
/// store every poll see it go.
async fn pass(rig: &Rig, total: Duration) {
    let step = Duration::from_secs(1);
    let mut gone = Duration::ZERO;
    while gone < total {
        rig.advance(step).await;
        gone += step;
    }
}

fn job_state(rig: &Rig, job: &str) -> JobState {
    let jobs = rig.fake.jobs();
    jobs.iter().find(|j| j.id == job).expect("the job").state()
}

/// A caller of the rig's executor (`p-main`) submits the action of `tag`, whose job the host
/// runs, and leaves: the operation's grace starts. Its name, operation and job.
async fn left_running(rig: &Rig, tag: u8) -> (String, kbf_types::OperationId, String) {
    let caller = rig.submit(tag);
    let job = rig.submitted(&caller, 0).await;
    rig.host_runs(&job);
    let (name, operation) = (caller.name.clone(), caller.operation());
    drop(caller);
    settle().await;
    (name, operation, job)
}

/// The scenario of a frontend whose liveness row expired while the store was slow: `p-main`
/// runs an operation with no caller left, and writes no liveness row (its task is not
/// started); halfway through its grace `p-other` takes the operation up from the store, and a
/// client waits on it there by name.
///
/// Catches the old frontend cancelling the new owner's job when its own grace runs out, and a
/// cancel there that the new owner runs again as the farm's failure: at `p-main`'s grace no
/// cancel reaches the job service and none is counted, the job runs on, and when it ends the
/// client on `p-other` is answered with its result, as is a WaitExecution by name on
/// `p-main`, which follows `p-other`'s answer; one job ran for the action.
#[tokio::test(start_paused = true)]
async fn a_grace_that_runs_out_on_an_operation_another_frontend_took_up_cancels_no_job() {
    let rig = stored().await;
    let (name, operation, job) = left_running(&rig, 1).await;
    pass(&rig, GRACE / 2).await;

    let other = rig.executor("p-other");
    let running = Running::spawn(&other);
    running.kept(1).await;
    assert_eq!(rig.counted("kbf_executor_operations_reattached_total "), 1);
    let reader = rig.rows("reader");
    assert!(
        matches!(reader.look(operation), Ok(Look::Open(row)) if row.owner == "p-other"),
        "p-other took the operation up"
    );
    let theirs = Caller::of(other.wait(&name).expect("open on p-other"));

    pass(&rig, GRACE).await;
    assert_eq!(
        rig.calls_of("CancelJob"),
        0,
        "the old frontend cancelled the new owner's job"
    );
    assert_eq!(rig.counted(CANCELLED), 0);
    assert_eq!(job_state(&rig, &job), JobState::Running);

    let ours = Caller::of(rig.exec.wait(&name).expect("followed on p-main"));
    assert!(rig.fake.finish(&job, 0), "the job ran on");
    assert!(matches!(rig.until_done(&theirs).await, Finished::Ran(_)));
    assert!(matches!(rig.until_done(&ours).await, Finished::Ran(_)));
    assert_eq!(rig.calls_of("SubmitJob"), 1, "one job for the action");
    assert_eq!(rig.exec.open(), 0, "p-main no longer runs it");
    running.stop().await;
}

/// Catches a cancel made on a read of who runs the operation that failed: a grace that runs
/// out on that failed read cancels nothing, and the grace starts again; a whole grace later,
/// with the store read, the job is cancelled.
#[tokio::test(start_paused = true)]
async fn a_failed_read_of_who_runs_the_operation_cancels_nothing_now() {
    let rig = stored().await;
    let (name, _operation, job) = left_running(&rig, 1).await;
    let store = rig.store.as_ref().expect("a store");
    rig.advance(GRACE - Duration::from_millis(1)).await;
    // At the grace the watch scans the rows of other frontends' callers, then reads the
    // operation's row: the second read fails.
    store.fail_nth_read(2);
    rig.advance(Duration::from_millis(1)).await;
    until_now(|| store.fail_read.load(std::sync::atomic::Ordering::SeqCst) == 0).await;
    settle().await;
    assert_eq!(rig.calls_of("CancelJob"), 0, "cancelled on a failed read");
    assert_eq!(rig.counted(CANCELLED), 0);

    rig.advance(GRACE - Duration::from_secs(1)).await;
    assert_eq!(
        rig.calls_of("CancelJob"),
        0,
        "the grace did not start again"
    );
    rig.until("the job is cancelled", || rig.calls_of("CancelJob") == 1)
        .await;
    assert_eq!(rig.counted(CANCELLED), 1);
    assert!(
        rig.fake.host_stopped(&job),
        "the host was not asked to stop the job"
    );
    assert_eq!(job_state(&rig, &job), JobState::Cancelled);
    let kept = Caller::of(rig.exec.wait(&name).expect("kept by name"));
    match rig.until_done(&kept).await {
        Finished::Failed(status) => assert_eq!(status.code, Code::Cancelled as i32),
        other => panic!("not cancelled: {other:?}"),
    }
}

/// The same with a read of the operation's row that breaks its task, which says nothing either.
#[tokio::test(start_paused = true)]
async fn a_read_of_who_runs_the_operation_that_breaks_cancels_nothing_now() {
    let rig = stored().await;
    let (_name, operation, _job) = left_running(&rig, 1).await;
    let store = rig.store.as_ref().expect("a store");
    let broke = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let seen = std::sync::Arc::clone(&broke);
    *locked(&store.before_read) = Some((
        op_key(operation),
        Box::new(move || {
            seen.store(true, std::sync::atomic::Ordering::SeqCst);
            panic!("the store broke");
        }),
    ));
    rig.advance(GRACE).await;
    until_now(|| broke.load(std::sync::atomic::Ordering::SeqCst)).await;
    settle().await;
    assert_eq!(rig.calls_of("CancelJob"), 0, "cancelled on a broken read");
    assert_eq!(rig.counted(CANCELLED), 0);

    rig.advance(GRACE - Duration::from_secs(1)).await;
    assert_eq!(
        rig.calls_of("CancelJob"),
        0,
        "the grace did not start again"
    );
    rig.until("the job is cancelled", || rig.calls_of("CancelJob") == 1)
        .await;
    assert_eq!(rig.counted(CANCELLED), 1);
}
