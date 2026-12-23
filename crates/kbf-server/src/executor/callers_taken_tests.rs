//! A caller that waits on an operation at the frontend another frontend took the operation
//! from (its liveness row expired while the state store was slow) is counted by the frontend
//! that runs it now: no grace cancels the operation while that caller is there, during and
//! after a store that fails every call, and the grace still cancels it once the caller has
//! gone. On the rig of the executor's tests: two executors over one state store and one job
//! service, and the paused clock.

use std::sync::atomic::Ordering;
use std::time::Duration;

use js_proto::v1::JobState;
use kbf_front::Finished;
use kbf_types::OperationId;

use crate::executor::Running;
use crate::executor::rows::Look;
use crate::executor::tests::{Caller, Rig, Setup, settle};

/// The grace of these tests: shorter than a job's wall limit at the fake (six minutes), and
/// longer than the live time and a quarter of it, the most a caller's row can be late after
/// the store answers again.
const GRACE: Duration = Duration::from_secs(30);

const CANCELLED: &str = "kbf_executor_operations_cancelled_no_caller_total ";
const REATTACHED: &str = "kbf_executor_operations_reattached_total ";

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

/// The store fails every read and write (`true`), or answers again.
fn store_fails(rig: &Rig, fails: bool) {
    let store = rig.store.as_ref().expect("a store");
    store.reads_fail.store(fails, Ordering::SeqCst);
    store.writes_fail.store(fails, Ordering::SeqCst);
}

/// `p-main`, whose task keeps its place in the store, runs the action of `tag` for a caller
/// that stays, its job running at the host. The caller, its operation and its job.
async fn waited_on_main(rig: &Rig, tag: u8) -> (Caller, OperationId, String) {
    let caller = rig.submit(tag);
    let job = rig.submitted(&caller, 0).await;
    rig.host_runs(&job);
    let operation = caller.operation();
    (caller, operation, job)
}

/// `p-other` starts keeping its place in the store, and its first sweep takes the operation
/// up: `p-main`'s liveness row is not there.
async fn taken_by_other(rig: &Rig, operation: OperationId) -> Running {
    let other = rig.executor("p-other");
    let running = Running::spawn(&other);
    running.kept(1).await;
    assert_eq!(rig.counted(REATTACHED), 1, "p-other took the operation up");
    let reader = rig.rows("reader");
    assert!(
        matches!(reader.look(operation), Ok(Look::Open(row)) if row.owner == "p-other"),
        "p-other runs the operation"
    );
    running
}

/// Catches a caller on the frontend an operation was taken from that the frontend which took
/// it does not count. `p-main`'s liveness row has expired (deleted here, as the store's clock
/// would), and `p-other` takes the operation up while the client's Execute stream stays open on
/// `p-main`, which still holds the operation. Three graces later no cancel has reached the job
/// service and none is counted; when the job ends, the client on `p-main` is answered with its
/// result, and one job ran for the action.
#[tokio::test(start_paused = true)]
async fn a_caller_on_the_frontend_an_operation_was_taken_from_keeps_its_job() {
    let rig = stored().await;
    let main = Running::spawn(&rig.exec);
    main.kept(1).await;
    let (caller, operation, job) = waited_on_main(&rig, 1).await;
    rig.rows("p-main")
        .leave()
        .expect("the liveness row is gone");
    let other = taken_by_other(&rig, operation).await;

    pass(&rig, GRACE * 3).await;
    assert_eq!(
        rig.calls_of("CancelJob"),
        0,
        "the frontend that took the operation up cancelled a job a client waits on"
    );
    assert_eq!(rig.counted(CANCELLED), 0);
    assert_eq!(job_state(&rig, &job), JobState::Running);

    assert!(rig.fake.finish(&job, 0), "the job ran on");
    assert!(matches!(rig.until_done(&caller).await, Finished::Ran(_)));
    assert_eq!(rig.calls_of("SubmitJob"), 1, "one job for the action");
    other.stop().await;
    main.stop().await;
}

/// Catches the same caller lost to a store that fails for longer than the live time. The store
/// fails every read and write for two live times while the client waits on `p-main`, so
/// `p-main`'s liveness row expires on the store's clock; when it answers again `p-other` takes
/// the operation up. Then the store fails every call for two live times again, the rows of
/// `p-main`'s caller expiring, and answers again. Three graces after that, nothing has been
/// cancelled, and the client on `p-main` is answered with the job's result.
#[tokio::test(start_paused = true)]
async fn a_caller_kept_through_a_failing_store_keeps_the_operation_taken_from_its_frontend() {
    let rig = stored().await;
    let main = Running::spawn(&rig.exec);
    main.kept(1).await;
    let (caller, operation, job) = waited_on_main(&rig, 2).await;
    let live = rig.cfg.live;

    store_fails(&rig, true);
    pass(&rig, live * 2).await;
    store_fails(&rig, false);
    settle().await;
    let other = taken_by_other(&rig, operation).await;

    pass(&rig, GRACE / 2).await;
    store_fails(&rig, true);
    pass(&rig, live * 2).await;
    store_fails(&rig, false);
    pass(&rig, GRACE * 3).await;
    assert_eq!(
        rig.calls_of("CancelJob"),
        0,
        "an operation a client waits on was cancelled after the store answered again"
    );
    assert_eq!(rig.counted(CANCELLED), 0);
    assert_eq!(job_state(&rig, &job), JobState::Running);

    assert!(rig.fake.finish(&job, 0), "the job ran on");
    assert!(matches!(rig.until_done(&caller).await, Finished::Ran(_)));
    assert_eq!(rig.calls_of("SubmitJob"), 1, "one job for the action");
    other.stop().await;
    main.stop().await;
}

/// Catches a grace that stops working for an operation taken up: once the client on `p-main`
/// has really gone (its stream dropped, no stream anywhere), the frontend that runs the
/// operation now cancels its job when the grace runs out, counts the cancel, and the host is
/// asked to stop the job.
#[tokio::test(start_paused = true)]
async fn a_caller_that_left_the_frontend_an_operation_was_taken_from_is_cancelled_after_the_grace()
{
    let rig = stored().await;
    let main = Running::spawn(&rig.exec);
    main.kept(1).await;
    let (caller, operation, job) = waited_on_main(&rig, 3).await;
    rig.rows("p-main")
        .leave()
        .expect("the liveness row is gone");
    let other = taken_by_other(&rig, operation).await;
    pass(&rig, GRACE * 2).await;
    assert_eq!(
        rig.calls_of("CancelJob"),
        0,
        "cancelled while the caller waits"
    );

    drop(caller);
    settle().await;
    rig.until("the job is cancelled", || rig.calls_of("CancelJob") == 1)
        .await;
    assert_eq!(rig.counted(CANCELLED), 1);
    assert!(
        rig.fake.host_stopped(&job),
        "the host was not asked to stop the job"
    );
    assert_eq!(job_state(&rig, &job), JobState::Cancelled);
    other.stop().await;
    main.stop().await;
}

/// The rows of the callers a frontend has on the operations it runs: one per operation, written
/// in one transaction (none for no operation), each living for the live time, and read as callers
/// by another frontend.
#[tokio::test(start_paused = true)]
async fn a_frontends_rows_of_its_callers_are_one_per_operation_in_one_transaction() {
    let rig = stored().await;
    let store = rig.store.as_ref().expect("a store");
    let main = rig.rows("p-main");
    let other = rig.rows("p-other");
    let batches = store.batches.load(Ordering::SeqCst);
    main.watch_all(&[OperationId(1), OperationId(2)], rig.cfg.live)
        .expect("written");
    assert_eq!(
        store.batches.load(Ordering::SeqCst),
        batches + 1,
        "one transaction"
    );
    assert_eq!(other.watched(OperationId(1)), Ok(true));
    assert_eq!(other.watched(OperationId(2)), Ok(true));
    assert_eq!(other.watched(OperationId(3)), Ok(false));

    let batches = store.batches.load(Ordering::SeqCst);
    main.watch_all(&[], rig.cfg.live).expect("nothing to write");
    assert_eq!(
        store.batches.load(Ordering::SeqCst),
        batches,
        "no transaction for no operation"
    );

    // The fake store's clock also moves by the time of each sync, a few milliseconds a write:
    // the bound is checked a second either side.
    rig.advance(rig.cfg.live - Duration::from_secs(1)).await;
    assert_eq!(other.watched(OperationId(2)), Ok(true));
    rig.advance(Duration::from_secs(1)).await;
    assert_eq!(other.watched(OperationId(2)), Ok(false), "expired");

    store.writes_fail.store(true, Ordering::SeqCst);
    assert!(main.watch_all(&[OperationId(2)], rig.cfg.live).is_err());
}
