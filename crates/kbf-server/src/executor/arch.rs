//! The architecture an action asks for, held against the hosts this executor places its jobs on.
//!
//! An action names an architecture with `ISA` or `Arch` (REAPI's names: `x86-64`, `arm-a64`, an
//! ISA level such as `x86-64-v3` or `armv8.2-a`, in any case) or kbf's own `arch`, read as
//! [`kbf_caps::Request::from_platform`] reads them ([`requested`]). The job service is never told
//! it: a Linux job asks for a host of the executor's `--executor-arch`
//! ([`Config::constraints`](super::Config::constraints)), and a Mac job for an arm64 Mac
//! ([`MAC_ARCH`]), whatever the action named. So the executor holds the action to it itself
//! ([`check`]): an action that names an architecture other than the one its jobs run on is
//! refused as the caller's (`INVALID_ARGUMENT`), as the job service's `no-capable-host` is,
//! before anything of it is minted, written or submitted. It is never run on a host of another
//! architecture, whose result would be cached under the action's key, and the refusal says what
//! it asked for and what this executor's hosts are. An action that names no architecture runs on
//! the executor's hosts, as before.

use kbf_caps::{Arch, Request};
use kbf_proto::reapi::Platform;

use super::mac::{MAC_ARCH, System};

/// The architecture `platform` (the Action's, or else the Command's) names, `None` if it names
/// none.
///
/// Read after [`System::of`] took the same platform: a platform [`Request::from_platform`]
/// refuses (one key given twice, `ISA` and `Arch` say, or an architecture no kbf host runs on,
/// `x86-32`) is refused there, as the caller's, and names none here.
pub(super) fn requested(platform: Option<&Platform>) -> Option<Arch> {
    let properties = platform.map_or(&[][..], |p| p.properties.as_slice());
    let pairs = properties
        .iter()
        .map(|p| (p.name.as_str(), p.value.as_str()));
    let request = Request::from_platform(pairs).ok()?;
    request
        .properties()
        .into_iter()
        .find(|(key, _)| *key == "arch")
        .and_then(|(_, value)| value.parse().ok())
}

/// Refuses an action of `system` that asks for the architecture `want` when its jobs run on
/// hosts of another: `linux` (`--executor-arch`) for a Linux action, arm64 for a Mac one. `None`
/// asks for nothing and is never refused.
///
/// # Errors
/// The refusal, naming what the action asked for and what this executor's hosts are.
pub(super) fn check(want: Option<Arch>, system: &System, linux: &str) -> Result<(), String> {
    let (kind, serves, flag) = match system {
        System::Linux => ("Linux", linux, " (--executor-arch)"),
        System::Macos { .. } => ("Mac", MAC_ARCH, ""),
    };
    match want {
        Some(want) if want.name() != serves => Err(format!(
            "no capable worker: the action's platform asks for an {want} host, and this \
             executor runs its {kind} actions on {serves} hosts only{flag}"
        )),
        _ => Ok(()),
    }
}

#[cfg(test)]
#[path = "arch_tests.rs"]
mod tests;
