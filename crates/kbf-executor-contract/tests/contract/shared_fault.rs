//! E1: a fault the whole farm shares holds the open operations; it does not fail them by
//! spending their attempts.
//!
//! Eight operations are open through the executor. The stand-in answers every start of every
//! job with the job service's no-capacity (no host had room within the queue wait), then
//! refuses the executor's token (`UNAUTHENTICATED`, as for a revoked credential). After each
//! poll the test checks that no operation is answered, that each is still queued, and that the
//! executor ended no run for a reason that spends an attempt: every run it ended is counted
//! `refused` in `kbf_executor_runs_total` (as `/metrics` shows it), the start the farm refused,
//! which the executor places again and counts against no attempt. Once the stand-in serves again, every operation runs and is answered with its
//! result.

use js_proto::v1::JobState;
use kbf_front::{Finished, Stage};
use kbf_job_client::fake::{CLIENT, TOKEN};

use crate::rig::{Caller, Rig, no_capacity, runs_to_the_end};

/// The operations open through the fault.
const OPEN: u8 = 8;

/// How long each fault lasts, in polls: five minutes at the default poll of 250 ms. Long
/// enough for every operation to be refused many times over, and far inside the actions'
/// deadline (3000 s) and the executor's bound on the placements of one run.
const FAULT_POLLS: u32 = 1200;

/// More refused starts of one operation than its attempts could absorb were each spending one:
/// the executor's runs of an operation are its first and two more.
const REFUSALS_PAST_ATTEMPTS: usize = 3;

/// The family of the runs the executor ended, one line per ending: `<FAMILY>{outcome="<end>"} <n>`.
const RUNS: &str = "kbf_executor_runs_total{outcome=\"";

/// The runs the executor ended, by ending, as its metrics page shows them.
fn runs(rig: &Rig) -> Vec<(String, u64)> {
    let page = rig.page();
    let lines = page.lines().filter_map(|line| line.strip_prefix(RUNS));
    let parsed = lines.map(|rest| {
        let (end, count) = rest.split_once("\"} ").expect("a counter line");
        (end.to_owned(), count.parse().expect("a count"))
    });
    parsed.collect()
}

/// The runs ended other than as one of `allowed`, with how many of each.
fn ended_otherwise(rig: &Rig, allowed: &[&str]) -> Vec<(String, u64)> {
    let ended = runs(rig).into_iter();
    ended
        .filter(|(end, n)| *n > 0 && !allowed.contains(&end.as_str()))
        .collect()
}

/// Asserts that every operation of `callers` is open and still queued, and that every run the
/// executor ended was a refused start, which spends no attempt, after poll `poll` of `fault`.
fn held(rig: &Rig, callers: &[Caller], fault: &str, poll: u32) {
    for caller in callers {
        let stage = caller.stage.borrow().clone();
        assert!(
            matches!(stage, Stage::Queued),
            "{fault}, poll {poll}: operation {} is {stage:?}, not queued",
            caller.name
        );
    }
    assert_eq!(
        ended_otherwise(rig, &["refused"]),
        [],
        "{fault}, poll {poll}: a run ended for a reason that spends an attempt"
    );
}

/// Polls until the stand-in serves again and runs every job to its end, then asserts that
/// every operation is answered with its action's result (exit code 0) and that no run ended
/// but as a refused start or with the action's result.
async fn recovers(rig: &Rig, callers: &[Caller]) {
    rig.until(
        "every operation is answered once the farm serves again",
        runs_to_the_end("host-1"),
        |_| callers.iter().all(|caller| caller.finished().is_some()),
    )
    .await;
    for caller in callers {
        let finished = caller.finished().expect("answered");
        assert!(
            matches!(finished, Finished::Ran(ref result) if result.exit_code == 0),
            "operation {} ended {finished:?}",
            caller.name
        );
    }
    assert_eq!(ended_otherwise(rig, &["refused", "ran"]), []);
}

/// Catches an executor that answers the job service's no-capacity, or a refused token, by
/// running the operation again under its attempts (so a fault every host shares fails every
/// open operation within a few polls): eight operations stay queued, unanswered and with no
/// attempt spent through five minutes of no-capacity on every start and then five minutes of
/// `UNAUTHENTICATED` on every call, and each is answered with its result once the stand-in
/// serves again. Also that the fault reached every operation: each action's jobs were refused
/// more times than its attempts could have absorbed.
#[tokio::test(start_paused = true)]
async fn a_shared_fault_holds_the_open_operations_and_spends_no_attempt() {
    let rig = Rig::start(&["host-1"]).await;
    let callers: Vec<Caller> = (1..=OPEN).map(|tag| rig.execute(tag)).collect();

    for poll in 0..FAULT_POLLS {
        rig.poll().await;
        no_capacity(&rig);
        held(&rig, &callers, "no capacity", poll);
    }
    for tag in 1..=OPEN {
        let jobs = rig.jobs_of(tag);
        let refused = jobs
            .iter()
            .filter(|job| job.state() == JobState::FailedToStart)
            .count();
        assert!(
            refused > REFUSALS_PAST_ATTEMPTS,
            "action {tag}: the fault refused {refused} of its jobs: {jobs:?}"
        );
    }

    assert!(
        rig.fake.revoke_client(TOKEN),
        "the executor's token is known"
    );
    let submits = rig.submits();
    for poll in 0..FAULT_POLLS {
        rig.poll().await;
        no_capacity(&rig);
        held(&rig, &callers, "a refused token", poll);
    }
    assert_eq!(rig.submits(), submits, "the stand-in took no job");

    rig.fake.add_client(CLIENT, TOKEN);
    recovers(&rig, &callers).await;
}

/// Catches an executor that spends an operation's attempts on a submit the job service refuses
/// for its token: with the token refused from the first call, eight operations stay queued,
/// unanswered and with no attempt spent for five minutes, and each is answered with its result
/// once the token is taken again.
#[tokio::test(start_paused = true)]
async fn a_refused_token_holds_the_open_operations_and_spends_no_attempt() {
    let rig = Rig::start(&["host-1"]).await;
    assert!(
        rig.fake.revoke_client(TOKEN),
        "the executor's token is known"
    );
    let callers: Vec<Caller> = (1..=OPEN).map(|tag| rig.execute(tag)).collect();

    for poll in 0..FAULT_POLLS {
        rig.poll().await;
        held(&rig, &callers, "a refused token", poll);
    }
    assert!(rig.jobs().is_empty(), "the stand-in took no job");

    rig.fake.add_client(CLIENT, TOKEN);
    recovers(&rig, &callers).await;
}
