//! The cases: each starts the frontend over a rig of its own, makes one contract's fault or
//! load, and checks what the frontend does while the fault lasts and after it. A case passes on
//! what it saw, never on how long anything took; every wait has a hang guard.

mod drain;
mod large;
mod presence;
mod publish;
mod start;

use crate::fail::{Fail, Outcome};
use crate::rig::Setup;

/// Every case by name, in the order the driver runs them.
pub const ALL: &[&str] = &[
    "start-store-faults",
    "start-store-down",
    "base-publish-in-flight",
    "presence-not-found",
    "presence-empty-read",
    "presence-refused",
    "presence-transient",
    "drain-owed-answers",
    "drain-bound",
    "drain-second-sigterm",
    "large-put-cut-store",
    "large-put-cut-client",
];

/// Runs the case `name`.
///
/// # Errors
/// What the frontend did that the case's contract forbids, or the rig that could not be made;
/// an unknown name.
pub async fn run(name: &str, setup: &Setup) -> Outcome {
    match name {
        "start-store-faults" => start::store_faults(setup).await,
        "start-store-down" => start::store_down(setup).await,
        "base-publish-in-flight" => publish::in_flight(setup).await,
        "presence-not-found" => presence::not_found(setup).await,
        "presence-empty-read" => presence::empty_read(setup).await,
        "presence-refused" => presence::refused(setup).await,
        "presence-transient" => presence::transient(setup).await,
        "drain-owed-answers" => drain::owed_answers(setup).await,
        "drain-bound" => drain::bound(setup).await,
        "drain-second-sigterm" => drain::second_sigterm(setup).await,
        "large-put-cut-store" => large::cut_store(setup).await,
        "large-put-cut-client" => large::cut_client(setup).await,
        other => Err(Fail::new(format!(
            "no case {other:?}; the cases are {}",
            ALL.join(", ")
        ))),
    }
}
