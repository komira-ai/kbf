//! The checks of the kbf base tree: which job ends ask for one, what a check counts and logs, the
//! quiet time of the suspect ends, one check at a time, the executor's hourly check, and an
//! operation whose job's task tool died by a signal.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use futures::FutureExt as _;
use js_proto::v1::{Job, JobResult, JobState, ResultReason, StartFailureCode};
use kbf_front::Finished;
use tokio::sync::{Notify, Semaphore};

use super::{BaseCheck, BaseChecks, CHECK_EVERY, QUIET, suspect_exit, tree_lost};
use crate::executor::Running;
use crate::executor::front::Republish;
use crate::executor::metrics::Metrics;
use crate::executor::outcome::{Settled, Verdict, judge};
use crate::executor::tests::{Rig, locked};
use crate::test_log::capture;

/// The base tree's absent objects counted into `metrics`, as `GET /metrics` shows them.
fn absent_counted(metrics: &Metrics) -> String {
    let mut page = String::new();
    metrics.render(&mut page);
    page.lines()
        .find(|line| line.starts_with("kbf_executor_base_tree_absent_total "))
        .expect("the counter")
        .to_owned()
}

/// Checks over a publish again that counts its runs and answers `answer`.
fn checks(runs: &Arc<AtomicUsize>, answer: Result<u64, String>) -> BaseChecks {
    let runs = Arc::clone(runs);
    let slot = Arc::new(OnceLock::new());
    let _ = slot.set(Republish::new(move || {
        runs.fetch_add(1, Ordering::SeqCst);
        let answer = answer.clone();
        async move { answer }.boxed()
    }));
    BaseChecks::new(slot)
}

/// A job that failed for its exit with `code`.
fn exited(code: i32) -> (Job, JobResult) {
    let job = Job {
        id: "k0123abcd-4-9".to_owned(),
        state: JobState::Failed.into(),
        ..Job::default()
    };
    let result = JobResult {
        state: JobState::Failed.into(),
        reason: ResultReason::Exit.into(),
        exit_code: Some(code),
        ..JobResult::default()
    };
    (job, result)
}

/// A job that did not start, the agent refusing it with `detail`.
fn refused_with(detail: &str) -> Job {
    Job {
        id: "k0123abcd-4-9".to_owned(),
        state: JobState::FailedToStart.into(),
        start_failure: StartFailureCode::AgentRefused.into(),
        start_failure_detail: detail.to_owned(),
        ..Job::default()
    }
}

/// tierstore's error for a host with no copy of an object the store lost, with the tree's root.
const LOST_TREE: &str = "cannot read /usr/lib/x86_64-linux-gnu/ld-linux-x86-64.so.2 in the tree \
     a97b099e from cas/l/0f: the tree is lost";

/// Catches a check asked for after a task tool exit that a lost base object does not cause, or
/// none after one it does: a signal (any code above 128, 129 the first) and the task tool's
/// fetch, run and setup failures are suspect; 128 itself, the task tool's pack, put, confine
/// and killed codes, and the action's own codes are not.
#[test]
fn a_signal_or_a_failure_before_the_command_is_suspect_and_no_other_exit_is() {
    for code in [129, 135, 137, 139, 255, 10, 11, 14] {
        assert!(suspect_exit(code), "{code}");
    }
    for code in [0, 1, 2, 9, 12, 13, 15, 16, 127, 128] {
        assert!(!suspect_exit(code), "{code}");
    }
}

/// Catches tierstore's lost tree being missed in a start failure, or read into one that does not
/// say it.
#[test]
fn tierstore_saying_a_tree_is_lost_is_read_from_the_start_failure() {
    assert!(tree_lost(LOST_TREE));
    assert!(tree_lost("the tree is lost"));
    assert!(!tree_lost(
        "cannot read /etc/passwd in the tree a97b099e: input/output error"
    ));
    assert!(!tree_lost(""));
}

/// Asserts the verdicts that ask for a check: a task tool that died by SIGBUS is the same
/// `infra` end as before, with the base tree checked first; a task tool that exited 12 is a
/// plain `infra` end, and one that exited 16 is still ingested.
#[test]
fn a_task_tool_that_died_by_a_signal_has_the_base_tree_checked_and_ends_as_before() {
    let (job, result) = exited(135);
    assert_eq!(
        judge(&job, &result),
        Verdict::BaseSuspect(Settled::Infra(
            "the task tool exited nonzero (exit code Some(135))".to_owned()
        ))
    );
    let (job, result) = exited(12);
    assert_eq!(
        judge(&job, &result),
        Verdict::Settled(Settled::Infra(
            "the task tool exited nonzero (exit code Some(12))".to_owned()
        ))
    );
    let (job, result) = exited(16);
    assert_eq!(judge(&job, &result), Verdict::Ingest);
}

/// Asserts that a start tierstore failed with a lost tree has the base tree checked and ends as
/// its code says, and that one which also names the object the store lost takes the lost
/// object's path instead (which checks the base tree itself when the object is not the
/// action's).
#[test]
fn a_start_failed_on_a_lost_tree_has_the_base_tree_checked_unless_it_names_the_object() {
    let none = JobResult::default();
    let plain = judge(&refused_with("some-new-code: refused"), &none);
    let detail = format!("some-new-code: {LOST_TREE}");
    let Verdict::Settled(settled) = plain.clone() else {
        panic!("{plain:?}");
    };
    assert_eq!(
        judge(&refused_with(&detail), &none),
        Verdict::BaseSuspect(settled)
    );
    let named = format!(
        "cannot fetch manifest {}: upstream 404; {LOST_TREE}",
        "ab".repeat(32)
    );
    assert!(matches!(
        judge(&refused_with(&named), &none),
        Verdict::StoreLost { .. }
    ));
}

/// Asserts that a check that finds objects absent counts each into
/// `kbf_executor_base_tree_absent_total` and says how many in a WARN line with its reason; one
/// that finds the tree whole counts nothing and warns of nothing; one that fails says why and
/// counts nothing; and with no base tree published there is nothing to check.
#[tokio::test]
async fn a_check_counts_and_names_the_objects_it_found_absent() {
    let runs = Arc::new(AtomicUsize::new(0));
    let metrics = Metrics::default();
    let lines = capture();

    checks(&runs, Ok(3))
        .check(BaseCheck::Suspect, &metrics)
        .await;
    let found = lines.text();
    checks(&runs, Ok(0))
        .check(BaseCheck::Periodic, &metrics)
        .await;
    checks(&runs, Err("the bundle is gone".to_owned()))
        .check(BaseCheck::Lost, &metrics)
        .await;
    BaseChecks::new(Arc::default())
        .check(BaseCheck::Lost, &metrics)
        .await;

    assert_eq!(runs.load(Ordering::SeqCst), 3);
    assert_eq!(
        absent_counted(&metrics),
        "kbf_executor_base_tree_absent_total 3"
    );
    let warned: Vec<&str> = found.lines().filter(|l| l.contains("WARN")).collect();
    assert_eq!(warned.len(), 1, "{found}");
    assert!(
        warned[0]
            .contains("the store lacked 3 objects of the kbf base tree: they are written again"),
        "{found}"
    );
    assert!(warned[0].contains("suspect"), "{found}");
    assert!(warned[0].contains("absent=3"), "{found}");
    let text = lines.text();
    let after: &str = &text[found.len()..];
    assert!(!after.contains("WARN"), "{after}");
    assert!(
        after.contains("checked the kbf base tree: the store holds all of it"),
        "{after}"
    );
    assert!(
        after.contains("could not check the kbf base tree"),
        "{after}"
    );
    assert!(after.contains("the bundle is gone"), "{after}");
}

/// Asserts the quiet time: a suspect end within [`QUIET`] of the last check's end checks nothing,
/// one at [`QUIET`] checks again; a lost object and the hourly check are never held back.
#[tokio::test(start_paused = true)]
async fn a_suspect_end_within_the_quiet_time_of_a_check_checks_nothing() {
    let runs = Arc::new(AtomicUsize::new(0));
    let metrics = Metrics::default();
    let checks = checks(&runs, Ok(0));
    let ran = || runs.load(Ordering::SeqCst);

    checks.check(BaseCheck::Suspect, &metrics).await;
    checks.check(BaseCheck::Suspect, &metrics).await;
    assert_eq!(ran(), 1, "a suspect end right after a check");
    checks.check(BaseCheck::Lost, &metrics).await;
    checks.check(BaseCheck::Periodic, &metrics).await;
    assert_eq!(ran(), 3, "a lost object and the hour are not held back");
    tokio::time::advance(QUIET - Duration::from_secs(1)).await;
    checks.check(BaseCheck::Suspect, &metrics).await;
    assert_eq!(ran(), 3, "within the quiet time");
    tokio::time::advance(Duration::from_secs(1)).await;
    checks.check(BaseCheck::Suspect, &metrics).await;
    assert_eq!(ran(), 4, "at the end of the quiet time");
}

/// Asserts that a check that failed starts no quiet time: it repaired nothing, so the next
/// suspect end checks again at once.
#[tokio::test(start_paused = true)]
async fn a_suspect_end_right_after_a_failed_check_checks_again() {
    let runs = Arc::new(AtomicUsize::new(0));
    let metrics = Metrics::default();
    let checks = checks(&runs, Err("the store refused".to_owned()));

    checks.check(BaseCheck::Suspect, &metrics).await;
    checks.check(BaseCheck::Suspect, &metrics).await;

    assert_eq!(runs.load(Ordering::SeqCst), 2);
}

/// Asserts one check at a time: a check asked for while one runs waits for it and checks
/// nothing more; one asked for after it checks again.
#[tokio::test]
async fn a_check_asked_for_while_one_runs_waits_for_it_and_checks_nothing_more() {
    let runs = Arc::new(AtomicUsize::new(0));
    let entered = Arc::new(Notify::new());
    let gate = Arc::new(Semaphore::new(0));
    let slot = Arc::new(OnceLock::new());
    let (counted, inside, held) = (Arc::clone(&runs), Arc::clone(&entered), Arc::clone(&gate));
    let _ = slot.set(Republish::new(move || {
        let (counted, inside, held) =
            (Arc::clone(&counted), Arc::clone(&inside), Arc::clone(&held));
        async move {
            counted.fetch_add(1, Ordering::SeqCst);
            inside.notify_one();
            held.acquire().await.expect("open").forget();
            Ok(0)
        }
        .boxed()
    }));
    let checks = BaseChecks::new(slot);
    let metrics = Metrics::default();

    let first = checks.check(BaseCheck::Lost, &metrics);
    let second = async {
        entered.notified().await;
        let waiting = checks.check(BaseCheck::Lost, &metrics);
        let opened = async {
            tokio::task::yield_now().await;
            gate.add_permits(1);
        };
        futures::join!(waiting, opened);
    };
    futures::join!(first, second);
    assert_eq!(runs.load(Ordering::SeqCst), 1, "one check for both");

    gate.add_permits(1);
    checks.check(BaseCheck::Lost, &metrics).await;
    assert_eq!(runs.load(Ordering::SeqCst), 2, "a later one checks again");
}

/// Asserts that the executor's task has the base tree checked once every [`CHECK_EVERY`], the
/// first an hour after its start (the start has just published it), and no more once stopped.
#[tokio::test(start_paused = true)]
async fn the_executor_checks_the_base_tree_every_hour_until_it_stops() {
    let rig = Rig::start().await;
    let running = Running::spawn(&rig.exec);
    let checked = || locked(&rig.ingest.base_checked).clone();

    rig.advance(CHECK_EVERY - Duration::from_secs(1)).await;
    assert!(checked().is_empty(), "{:?}", checked());
    rig.advance(Duration::from_secs(1)).await;
    assert_eq!(checked(), [BaseCheck::Periodic]);
    rig.advance(CHECK_EVERY).await;
    assert_eq!(checked(), [BaseCheck::Periodic, BaseCheck::Periodic]);
    running.stop().await;
    rig.advance(CHECK_EVERY).await;
    assert_eq!(checked().len(), 2, "no check after the stop");
}

/// Asserts that the executor's stop waits for an hourly check under way, which ends its writes,
/// rather than cutting it.
#[tokio::test(start_paused = true)]
async fn the_executors_stop_waits_for_a_check_under_way() {
    let rig = Rig::start().await;
    let entered = Arc::new(Notify::new());
    let gate = Arc::new(Semaphore::new(0));
    let finished = Arc::new(AtomicUsize::new(0));
    let (inside, held, done) = (
        Arc::clone(&entered),
        Arc::clone(&gate),
        Arc::clone(&finished),
    );
    let _ = rig.ingest.republish.set(Republish::new(move || {
        let (inside, held, done) = (Arc::clone(&inside), Arc::clone(&held), Arc::clone(&done));
        async move {
            inside.notify_one();
            held.acquire().await.expect("open").forget();
            done.fetch_add(1, Ordering::SeqCst);
            Ok(0)
        }
        .boxed()
    }));
    let running = Running::spawn(&rig.exec);
    rig.advance(CHECK_EVERY).await;
    entered.notified().await;

    let opened = async {
        tokio::task::yield_now().await;
        gate.add_permits(1);
    };
    futures::join!(running.stop(), opened);

    assert_eq!(
        finished.load(Ordering::SeqCst),
        1,
        "the check ended before the stop did"
    );
}

/// Asserts that a run whose task tool died by SIGBUS has the base tree checked before the
/// operation's next job is submitted, and the next job's clean end answers the callers; and that
/// a run whose task tool exited 12 is run again with no check.
#[tokio::test(start_paused = true)]
async fn a_run_whose_task_tool_died_by_a_signal_has_the_base_checked_before_its_next_job() {
    let rig = Rig::start().await;
    let caller = rig.submit(1);
    let first = rig.submitted(&caller, 0).await;
    rig.host_finishes(&first, 135);
    let second = rig.submitted(&caller, 1).await;
    assert_eq!(*locked(&rig.ingest.base_checked), [BaseCheck::Suspect]);
    rig.host_finishes(&second, 0);
    assert!(matches!(rig.until_done(&caller).await, Finished::Ran(_)));

    let other = rig.submit(2);
    let first = rig.submitted(&other, 0).await;
    rig.host_finishes(&first, 12);
    rig.submitted(&other, 1).await;
    assert_eq!(*locked(&rig.ingest.base_checked), [BaseCheck::Suspect]);
}
