//! K1, the start: the frontend publishes its base tree to a store that is busy, failing or cut
//! off for a while, and the start rides it out; a store that stays down past
//! `--pack-store-start-wait-secs` ends the start with exit 1, saying what the store answered.

use crate::fail::{Outcome, check, check_eq};
use crate::proxy::{Fault, Keys, Rule};
use crate::rig::{Rig, Setup};
use crate::store::Store;
use crate::wait::{LONG, PROMPT, until};

/// The base tree's further files: a small tree, its objects published one by one.
const FILES: usize = 8;

/// Every object of the base tree is in the store with its length.
pub(super) async fn published(rig: &Rig) -> Outcome {
    for (sha256, length) in &rig.tree.objects {
        let key = format!("cas/l/{sha256}");
        let held = rig.store.length(&key).await?;
        check_eq(
            &held,
            &Some(*length),
            &format!("{} holds {key}", rig.store.name()),
        )?;
    }
    Ok(())
}

/// Asserts that a start whose store answers its first calls 503 SlowDown, 500, and with a
/// connection closed unanswered, then answers again, comes up: the process does not exit, its
/// `/readyz` answers 200, every object of the base tree (its root among them) is in the store,
/// and every fault was met.
///
/// Catches a start that gives up on the first answer that is not a success (exit 2 on a 503
/// SlowDown from a store being switched, which rolls a rolling update back).
pub(super) async fn store_faults(setup: &Setup) -> Outcome {
    let rig = Rig::new(
        setup,
        "start-store-faults",
        Store::fake(false).await?,
        FILES,
    )
    .await?;
    for (method, fault) in [
        ("HEAD", Fault::Status(503, "SlowDown")),
        ("HEAD", Fault::Status(500, "InternalError")),
        ("HEAD", Fault::Reset),
        ("PUT", Fault::Status(503, "SlowDown")),
        ("PUT", Fault::Reset),
    ] {
        rig.proxy
            .add(Rule::on(Some(method), Keys::Large, fault).times(1));
    }
    let mut running = rig.start(&[]).await?;
    check_eq(
        &rig.proxy.unspent(),
        &Vec::new(),
        "the faults the start did not meet",
    )?;
    published(&rig).await?;
    check_eq(
        &running.frontend.exit()?,
        &None,
        "the frontend's exit once ready",
    )
}

/// Asserts that a start whose store answers every call 503 SlowDown for good ends once
/// `--pack-store-start-wait-secs` is spent: exit 1, its last words naming the flag and the
/// store's answer.
///
/// Catches a start that waits for ever, or ends with exit 2 (a configuration error, which the
/// host does not restart) for a store that is down.
pub(super) async fn store_down(setup: &Setup) -> Outcome {
    let rig = Rig::new(setup, "start-store-down", Store::fake(false).await?, FILES).await?;
    rig.proxy
        .add(Rule::on(None, Keys::Any, Fault::Status(503, "SlowDown")));
    let mut frontend = rig.spawn(&["--pack-store-start-wait-secs=2"])?;
    let status = frontend.exited(LONG).await?;
    // The frontend has exited; what it wrote last reaches the reader soon after. A wait that
    // ends without the words leaves the checks below to name what it did say.
    let _ = until(PROMPT, "the frontend's last words", async || {
        let said = frontend.stderr();
        Ok(said
            .contains("gave up at --pack-store-start-wait-secs=2")
            .then_some(()))
    })
    .await;
    let said = frontend.stderr();
    check_eq(
        &status.code(),
        &Some(1),
        &format!("the exit code; it said: {said}"),
    )?;
    check(
        said.contains("gave up at --pack-store-start-wait-secs=2"),
        format!("its last words do not name the bound: {said}"),
    )?;
    check(
        said.contains("503"),
        format!("its last words do not name the store's 503: {said}"),
    )
}
