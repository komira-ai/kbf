//! A grace that runs out on an operation another frontend took up cancels nothing: the job is
//! that frontend's, and this one follows its answer. On the rig of the executor's tests: two
//! executors over one state store and one job service, and the paused clock.

use std::time::Duration;

use js_proto::v1::JobState;
use kbf_front::{Dispatch, Finished};

use crate::executor::Running;
use crate::executor::rows::Look;
use crate::executor::tests::{Caller, Rig, Setup, settle};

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
