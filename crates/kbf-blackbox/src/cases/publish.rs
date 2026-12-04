//! K2, the base tree's publish: the start writes the tree's objects with a bounded number of
//! calls in flight, every object once, the root last, so a start does not take the tree's size
//! times a store's round trip, which outlasts the health probes of a rolling update.

use crate::fail::{Fail, Outcome, check, check_eq};
use crate::proxy::{Fault, Keys, Rule};
use crate::rig::{Rig, Setup};
use crate::store::Store;
use crate::wait::{LONG, until};

/// The calls the publish has in flight at once.
const IN_FLIGHT: usize = 16;

/// The base tree's further files: with its two files and four manifests, 2,301 objects.
const FILES: usize = 2_295;

/// Asserts that the publish of a base tree of 2,301 objects has exactly 16 calls in flight: the
/// store holds every `HEAD` but the root's at a gate, and the case opens the gate each time 16
/// are held (fewer only for the last of the objects), never seeing more than 16 held at once.
/// Then every object is in the store with its length, the root's `PUT` comes after every other
/// object's, and the frontend is ready.
///
/// Catches a publish that writes one object at a time (a start that takes the tree's size times
/// a store's round trip), one that writes them all at once, and one that writes the root
/// before the objects it names.
pub(super) async fn in_flight(setup: &Setup) -> Outcome {
    let rig = Rig::new(
        setup,
        "base-publish-in-flight",
        Store::fake(false).await?,
        FILES,
    )
    .await?;
    let root = rig.tree.root_key();
    rig.proxy.add(Rule::on(
        Some("HEAD"),
        Keys::LargeBut(root.clone()),
        Fault::Park,
    ));
    let mut frontend = rig.spawn(&[])?;
    let others = rig.tree.objects.len() - 1;
    let mut released = 0;
    while released < others {
        let want = IN_FLIGHT.min(others - released);
        let what = format!("{want} calls held at once ({released} of {others} let through)");
        let held = until(LONG, &what, async || {
            frontend.running("while its publish was held")?;
            Ok((rig.proxy.parked() >= want).then_some(()))
        })
        .await;
        held.map_err(|f| {
            Fail::new(format!(
                "{f}; at most {} were held",
                rig.proxy.most_parked()
            ))
        })?;
        check(
            rig.proxy.most_parked() <= IN_FLIGHT,
            format!(
                "{} calls were in flight at once, over {IN_FLIGHT}",
                rig.proxy.most_parked()
            ),
        )?;
        released += rig.proxy.release();
    }
    check_eq(
        &rig.proxy.most_parked(),
        &IN_FLIGHT,
        "the most calls in flight at once",
    )?;
    let at = frontend.started().await?;
    frontend.ready(at.api).await?;
    let puts: Vec<String> = rig
        .proxy
        .seen()
        .into_iter()
        .filter(|s| s.method == "PUT" && s.key.starts_with("cas/l/"))
        .map(|s| s.key)
        .collect();
    check_eq(&puts.last(), &Some(&root), "the last object written")?;
    check_eq(&puts.len(), &rig.tree.objects.len(), "the objects written")?;
    super::start::published(&rig).await
}
