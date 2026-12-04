//! K3, what FindMissingBlobs says agrees with what Execute finds: the packs of an action's blobs
//! become unreadable while the index still has their rows, as a store being switched or a volume
//! lost leaves them, after which Executes once failed for ever with "N input blob(s) are not in
//! the CAS".
//!
//! An action is uploaded by a first frontend, which is stopped, so every pack is in the store;
//! a second frontend, which holds none of the blobs in memory, is then started over the same
//! database and store, and the case makes the packs unreadable at the store.

use tonic::Code;

use crate::fail::{Fail, Outcome, check, check_eq};
use crate::proxy::{Fault, Keys, Rule};
use crate::reapi::{self, Blob, Built, Executed, pattern};
use crate::rig::{Rig, Running, Setup};
use crate::store::Store;
use crate::wait::{LONG, PROMPT, until};

/// How many times a case executes the action, uploading what each refusal names: more than the
/// action has blobs.
const ROUNDS: usize = 8;

/// The line the packs' loss guard logs at the first look that finds a pack absent.
const NOTED: &str = "noted for a later second look";

/// The flags of the frontend that meets the store's errors: each call to the store is tried for
/// a second, and an Execute's walk of its inputs for five, so an error is the answer promptly.
const PROMPT_ERRORS: [&str; 2] = [
    "--pack-store-retry-budget-secs=1",
    "--pack-input-walk-secs=5",
];

/// A rig whose action is uploaded and packed, a frontend over it that holds none of it in
/// memory, and the packs the action's blobs are in.
struct Uploaded {
    rig: Rig,
    built: Built,
    packs: Vec<String>,
    running: Running,
}

async fn uploaded(setup: &Setup, case: &str, more: &[&str]) -> Outcome<Uploaded> {
    let rig = Rig::new(setup, case, Store::fake(false).await?, 0).await?;
    let inputs = vec![Blob::raw(pattern(4096, 1)), Blob::raw(pattern(8192, 2))];
    let built = reapi::action(case, inputs);
    let mut first = rig.start(&[]).await?;
    first.client.upload(&built.blobs).await?;
    first.frontend.terminate()?;
    let status = first.frontend.exited(LONG).await?;
    check(
        status.success(),
        format!("the first frontend exited {status} when stopped"),
    )?;
    let packs = rig.packs();
    check(!packs.is_empty(), "the first frontend wrote no pack")?;
    let running = rig.start(more).await?;
    let lacked = running.client.missing(&built.blobs).await?;
    check_eq(&lacked, &Vec::new(), "FindMissingBlobs before the fault")?;
    Ok(Uploaded {
        rig,
        built,
        packs,
        running,
    })
}

/// Executes the action until it is taken: each refusal MISSING must be followed by a
/// FindMissingBlobs that names every blob it named, and those blobs are uploaded again. At least
/// one refusal must come (the action's packs cannot be read).
async fn refused_until_uploaded(up: &Uploaded) -> Outcome {
    let mut refusals = 0;
    for _ in 0..ROUNDS {
        let named = match up.running.client.execute(&up.built.action).await? {
            Executed::Missing(named) => named,
            other => {
                reapi::taken(other, "an Execute while the packs could not be read")?;
                check(
                    refusals > 0,
                    "Execute was taken with the action's packs unreadable, before any refusal",
                )?;
                return up.rig.job(0).await.map(drop);
            }
        };
        refusals += 1;
        let lacked = up.running.client.missing(&up.built.blobs).await?;
        let unnamed: Vec<&String> = named.iter().filter(|n| !lacked.contains(n)).collect();
        check(
            unnamed.is_empty(),
            format!(
                "Execute was refused MISSING for {unnamed:?}, and the FindMissingBlobs after it \
                 does not name them (it names {lacked:?}): a client never uploads them again"
            ),
        )?;
        let again: Vec<Blob> = up
            .built
            .blobs
            .iter()
            .filter(|b| named.contains(&b.name()))
            .cloned()
            .collect();
        up.running.client.upload(&again).await?;
    }
    Err(Fail::new(format!(
        "Execute was still refused MISSING after {ROUNDS} uploads of what it named"
    )))
}

/// Asserts that when the action's packs answer 404 Not Found (the store lost them; the index
/// still has their rows), every Execute refused MISSING is followed by a FindMissingBlobs that
/// names the same blobs, and that uploading them again makes the Execute taken: a job is
/// submitted.
///
/// Catches a FindMissingBlobs that answers from the index rows alone: a client that
/// asks first uploads nothing, and every Execute is refused MISSING again.
pub(super) async fn not_found(setup: &Setup) -> Outcome {
    let up = uploaded(setup, "presence-not-found", &[]).await?;
    let gone = Keys::Named(up.packs.clone());
    up.rig
        .proxy
        .add(Rule::on(None, gone, Fault::Status(404, "NoSuchKey")));
    refused_until_uploaded(&up).await
}

/// Asserts the same as [`not_found`] when a read of the action's packs answers 200 with no bytes
/// (a store being switched, whose new instance does not have the object open yet) while a `HEAD`
/// of them still answers.
///
/// Catches a frontend that takes an empty read for an error of the moment rather than a blob it
/// cannot give, or one that refuses MISSING while FindMissingBlobs says the blobs are held.
pub(super) async fn empty_read(setup: &Setup) -> Outcome {
    let up = uploaded(setup, "presence-empty-read", &[]).await?;
    let empty = Keys::Named(up.packs.clone());
    up.rig.proxy.add(Rule::on(Some("GET"), empty, Fault::Empty));
    refused_until_uploaded(&up).await
}

/// Waits for an Execute of the action that is taken, while the frontend answers UNAVAILABLE (a
/// store call still within its error): a refusal MISSING fails it.
async fn taken_again(up: &Uploaded, what: &str) -> Outcome {
    until(PROMPT, what, async || {
        match up.running.client.execute(&up.built.action).await? {
            Executed::Refused(status) if status.code() == Code::Unavailable => Ok(None),
            other => reapi::taken(other, what).map(|_| Some(())),
        }
    })
    .await
}

/// Asserts that while every ranged read of the action's packs answers 503 for good (`HEAD` still
/// answering), an Execute is refused UNAVAILABLE, never MISSING; FindMissingBlobs names none of
/// the blobs; the packs' loss guard notes the absence for a second look; and once the store
/// answers again the Execute is taken without an upload.
///
/// Catches a frontend that forgets the blobs of a pack the store errs on (a 5xx taken as gone),
/// and one whose loss guard never looks at such a pack.
pub(super) async fn refused(setup: &Setup) -> Outcome {
    let up = uploaded(setup, "presence-refused", &PROMPT_ERRORS).await?;
    let failing = Keys::Named(up.packs.clone());
    let fault = Fault::Status(503, "SlowDown");
    up.rig
        .proxy
        .add(Rule::on(Some("GET"), failing, fault).ranged(true));
    let executed = up.running.client.execute(&up.built.action).await?;
    let code = match &executed {
        Executed::Refused(status) => Some(status.code()),
        _ => None,
    };
    check_eq(
        &code,
        &Some(Code::Unavailable),
        &format!("the refusal of {executed:?}"),
    )?;
    let lacked = up.running.client.missing(&up.built.blobs).await?;
    check_eq(
        &lacked,
        &Vec::new(),
        "FindMissingBlobs while the store errs",
    )?;
    until(PROMPT, "the loss guard's first look", async || {
        Ok(up.running.frontend.stderr().contains(NOTED).then_some(()))
    })
    .await?;
    up.rig.proxy.clear();
    taken_again(&up, "an Execute once the store answers again").await
}

/// Asserts that while reads of the action's packs get no answer (the connection closed), an
/// Execute is refused UNAVAILABLE, FindMissingBlobs names none of the blobs, and the loss guard
/// takes no look; and that once the store answers again, one 503 on the way is ridden out and
/// the Execute is taken without an upload.
///
/// Catches a frontend that forgets the blobs of a pack it could not reach, or counts a call
/// with no answer as a look at the pack.
pub(super) async fn transient(setup: &Setup) -> Outcome {
    let up = uploaded(setup, "presence-transient", &PROMPT_ERRORS).await?;
    let cut = Keys::Named(up.packs.clone());
    up.rig.proxy.add(Rule::on(Some("GET"), cut, Fault::Reset));
    let executed = up.running.client.execute(&up.built.action).await?;
    let code = match &executed {
        Executed::Refused(status) => Some(status.code()),
        _ => None,
    };
    check_eq(
        &code,
        &Some(Code::Unavailable),
        &format!("the refusal of {executed:?}"),
    )?;
    let lacked = up.running.client.missing(&up.built.blobs).await?;
    check_eq(
        &lacked,
        &Vec::new(),
        "FindMissingBlobs while the store is cut off",
    )?;
    let said = up.running.frontend.stderr();
    check(
        !said.contains(NOTED),
        format!("a call with no answer was taken for a look: {said}"),
    )?;
    up.rig.proxy.clear();
    let once = Keys::Named(up.packs.clone());
    up.rig
        .proxy
        .add(Rule::on(Some("GET"), once, Fault::Status(503, "SlowDown")).times(1));
    taken_again(&up, "an Execute once the store answers again").await?;
    let lacked = up.running.client.missing(&up.built.blobs).await?;
    check_eq(
        &lacked,
        &Vec::new(),
        "FindMissingBlobs after the store came back",
    )
}
