//! The black-box contract suite of `kbf frontend` (README.md): a driver that starts the `kbf`
//! binary it is given as a farm starts a frontend, over stand-ins of every other component (a job
//! service, an object store behind a fault proxy, a database of its own), and checks what the
//! frontend answers its clients while the store is busy, failing or cut off, and while it is
//! stopped. One component is under test, through its external interfaces only: its REAPI
//! listener, its operator API, its exit and what it writes to the store.

pub mod bundle;
pub mod cases;
pub mod driver;
pub mod fail;
pub mod frontend;
pub mod http;
pub mod postgres;
pub mod proxy;
pub mod reapi;
pub mod rig;
pub mod seaweed;
pub mod slow;
pub mod store;
pub mod wait;

use std::path::Path;
use std::process::ExitCode;

/// The driver as a program: its command line, the directory of its binary, its report on
/// stdout.
#[must_use]
pub fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let exe = std::env::current_exe().unwrap_or_default();
    let beside = exe.parent().unwrap_or(Path::new("."));
    ExitCode::from(driver::drive(&args, beside, &mut std::io::stdout()))
}

#[cfg(test)]
#[path = "lib_tests.rs"]
mod tests;
