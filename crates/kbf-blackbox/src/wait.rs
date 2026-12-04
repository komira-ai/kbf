//! Waiting for an event: a probe asked again until it says the event came. Every wait has a hang
//! guard, so a frontend that never does what a case waits for fails the case instead of hanging
//! the run. The guard is never a pass condition: a case passes on what it saw, not on how long it
//! took, and a guard is set many times longer than the event needs on a loaded host.

use std::time::Duration;

use crate::fail::{Fail, Outcome};

/// The guard of an event that follows a call at once (an answer, a state the frontend reports).
pub const PROMPT: Duration = Duration::from_secs(30);

/// The guard of an event that takes a start or a drain (a process up and ready, a process gone).
pub const LONG: Duration = Duration::from_secs(180);

/// How long a wait sleeps between two looks.
const POLL: Duration = Duration::from_millis(20);

/// Asks `probe` until it gives a value, and gives that value. A probe that fails ends the wait
/// with its failure.
///
/// # Errors
/// The probe's failure, or `<what> did not happen` once `guard` has passed without the event.
pub async fn until<T>(
    guard: Duration,
    what: &str,
    mut probe: impl AsyncFnMut() -> Outcome<Option<T>>,
) -> Outcome<T> {
    let deadline = tokio::time::Instant::now() + guard;
    loop {
        if let Some(value) = probe().await? {
            return Ok(value);
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(Fail::new(format!(
                "{what} did not happen within the hang guard ({} s)",
                guard.as_secs()
            )));
        }
        tokio::time::sleep(POLL).await;
    }
}

/// Runs `round` with 0, 1, ... until it gives a value, at most `most` times, and gives that
/// value. A round that fails ends the rounds with its failure.
///
/// # Errors
/// The round's failure, or `<what>: not within <most> rounds` when none gave a value.
pub async fn rounds<T>(
    most: usize,
    what: &str,
    mut round: impl AsyncFnMut(usize) -> Outcome<Option<T>>,
) -> Outcome<T> {
    for n in 0..most {
        if let Some(value) = round(n).await? {
            return Ok(value);
        }
    }
    Err(Fail::new(format!("{what}: not within {most} rounds")))
}

#[cfg(test)]
#[path = "wait_tests.rs"]
mod tests;
