//! E2: a client that is cut and runs the same action again, many times over, holds at most one
//! host slot per action, and the slot is released once every client of the operation has gone.
//!
//! Four actions are each executed, cut and executed again fifty times, as a CI step whose
//! connection to the frontend is cut, and which is retried, does. A client is cut by dropping
//! its ticket, as the REAPI layer does when an Execute's stream ends without a
//! CancelOperation. Most retries come back twenty seconds after the cut, inside the executor's grace
//! for an operation with no client (`--executor-no-caller-grace-secs`, 600 s by default); every
//! tenth comes back eleven minutes after it, past the grace. The stand-in's hosts take every job
//! and keep it running, and stop a job when the job service asks them to.
//!
//! After every poll while a client watches, and after every second between a cut and its retry,
//! the test counts the slots each action's jobs hold at the stand-in (placed, starting or
//! running): at most one. Before each late retry, and at the end, the slot of the
//! abandoned operation must have been released and the operation answered `CANCELLED`.

use std::collections::BTreeMap;
use std::time::Duration;

use kbf_front::Finished;
use tonic::Code;

use crate::rig::{Caller, Rig, holds_a_slot, runs_until_stopped};

/// The actions, each cut and executed again.
const ACTIONS: [u8; 4] = [11, 12, 13, 14];

/// How many times each action is cut and executed again.
const RERUNS: u32 = 50;

/// Every how many retries one comes back past the grace.
const LATE_EVERY: u32 = 10;

/// How long a client waits on its Execute before its stream is cut.
const WATCHED: Duration = Duration::from_secs(5);

/// How long after the cut a retry inside the grace comes back.
const SOON: Duration = Duration::from_secs(20);

/// The step of the clock between a cut and its retry, as the executor's own tests of the grace
/// pass it: a second, four polls.
const SECOND: Duration = Duration::from_secs(1);

/// How long after the cut a retry past the grace comes back: the grace and a minute more.
const LATE: Duration = Duration::from_secs(660);

/// The steps of `step` in `span`.
fn steps_of(span: Duration, step: Duration) -> u32 {
    let steps = span.as_nanos() / step.as_nanos();
    u32::try_from(steps).expect("a span of a few minutes")
}

/// How many slots of the stand-in's hosts each action's jobs hold.
fn slots(rig: &Rig) -> BTreeMap<u8, usize> {
    ACTIONS
        .iter()
        .map(|&tag| {
            let jobs = rig.jobs_of(tag);
            (
                tag,
                jobs.iter().filter(|job| holds_a_slot(job.state())).count(),
            )
        })
        .collect()
}

/// Asserts that no action's jobs hold more than one slot, after step `step` of round `round`.
fn at_most_one_slot_each(rig: &Rig, round: u32, step: u32) {
    for (tag, held) in slots(rig) {
        assert!(
            held <= 1,
            "round {round}, step {step}: action {tag} holds {held} slots: {:?}",
            rig.jobs_of(tag)
        );
    }
}

/// `span` passes `step` at a time, the hosts running every job until stopped, with the slots
/// checked after each step.
async fn passes(rig: &Rig, span: Duration, step: Duration, round: u32) {
    let mut farm = runs_until_stopped("host-1");
    for at in 0..steps_of(span, step) {
        rig.step(step).await;
        farm(rig);
        at_most_one_slot_each(rig, round, at);
    }
}

/// The operation `name` is answered `CANCELLED` to a client that asks for it by name.
async fn answered_cancelled(rig: &Rig, name: &str) {
    let back = rig.wait(name).expect("the operation is kept by name");
    rig.until(
        "the abandoned operation is answered",
        runs_until_stopped("host-1"),
        |_| back.finished().is_some(),
    )
    .await;
    match back.finished() {
        Some(Finished::Failed(status)) => assert_eq!(
            status.code,
            Code::Cancelled as i32,
            "{name}: {}",
            status.message
        ),
        other => panic!("{name} ended {other:?}, not cancelled"),
    }
}

/// Polls, past the grace, until no action's jobs hold a slot, then asserts that each
/// abandoned operation of `names` is answered `CANCELLED`.
async fn released(rig: &Rig, names: &[String], round: u32) {
    rig.until(
        "every abandoned operation releases its host slot",
        runs_until_stopped("host-1"),
        |rig| slots(rig).values().all(|&held| held == 0),
    )
    .await;
    for name in names {
        answered_cancelled(rig, name).await;
    }
    assert_eq!(
        rig.exec.open(),
        0,
        "round {round}: an operation is still open"
    );
}

/// Catches a job left holding its host slot once every client of its operation is gone (no
/// client sends CancelOperation when its connection is cut), and a retried Execute that starts
/// a second job of an action whose first still runs: four actions are each cut and executed
/// again fifty times; after every poll and every second each action's jobs hold at most one
/// slot; a retry inside
/// the grace joins the running operation; each operation abandoned past the grace, the last one
/// among them, has released its slot and is answered `CANCELLED` once the grace has passed. The
/// stand-in holds exactly one job per operation the executor opened.
#[tokio::test(start_paused = true)]
async fn abandoned_reruns_hold_one_slot_per_action_and_release_it() {
    let rig = Rig::start(&["host-1"]).await;
    let mut opened = 0;
    let mut names: Vec<String> = Vec::new();

    for round in 1..=RERUNS {
        let callers: Vec<Caller> = ACTIONS.iter().map(|&tag| rig.execute(tag)).collect();
        let fresh = round == 1 || (round - 1).is_multiple_of(LATE_EVERY);
        if fresh {
            opened += 1;
        } else {
            let joined: Vec<&str> = callers.iter().map(|c| c.name.as_str()).collect();
            let before: Vec<&str> = names.iter().map(String::as_str).collect();
            assert_eq!(
                joined, before,
                "round {round}: a retry inside the grace joins"
            );
        }
        names = callers.iter().map(|c| c.name.clone()).collect();
        passes(&rig, WATCHED, rig.cfg.poll, round).await;
        for tag in ACTIONS {
            assert_eq!(
                slots(&rig)[&tag],
                1,
                "round {round}: action {tag} runs: {:?}",
                rig.jobs_of(tag)
            );
        }

        drop(callers);
        if round.is_multiple_of(LATE_EVERY) {
            passes(&rig, LATE, SECOND, round).await;
            released(&rig, &names, round).await;
        } else {
            passes(&rig, SOON, SECOND, round).await;
        }
    }

    for tag in ACTIONS {
        assert_eq!(
            rig.jobs_of(tag).len(),
            opened,
            "action {tag}: one job per operation: {:?}",
            rig.jobs_of(tag)
        );
    }
}
