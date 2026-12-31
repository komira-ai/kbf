//! The architecture an action asks for, held against the hosts this executor places its jobs on.
//!
//! An action names an architecture with `ISA` or `Arch` (REAPI's names: `x86-64`, `arm-a64`, an
//! ISA level such as `x86-64-v3` or `armv8.2-a`, in any case) or kbf's own `arch`, read as
//! [`kbf_caps::Request::from_platform`] reads them ([`requested`]). A Linux job asks for a host of
//! the executor's `--executor-arch` ([`Config::arch`]) when its action names none or names that
//! one; on an executor given `--executor-arm64-base-image` ([`Config::arm64`]), a Linux action
//! that names arm64 is a job that asks for an arm64 host, its tree written over the arm64 base
//! tree (`front.rs`). A Mac job asks for an arm64 Mac ([`MAC_ARCH`]) whatever the action named.
//! The executor holds the action to the hosts it serves itself ([`check`]): an action that names
//! an architecture none of its jobs run on is refused as the caller's (`INVALID_ARGUMENT`), as
//! the job service's `no-capable-host` is, before anything of it is minted, written or
//! submitted, and the refusal says what it asked for and what this executor's hosts are. An
//! arm64 action an executor serves on a farm with no arm64 host is refused by the job service
//! itself at submit (`no-capable-host`), never queued.
//!
//! An action is never run on a host of an architecture other than the one it names, so no result
//! of one architecture is cached under the key of an action that names another: the
//! architecture is a property of the action's platform, which is part of the Action (or of the
//! Command it names by digest) and so of the action's digest, the key its result is kept under.

use kbf_caps::{Arch, Request};
use kbf_proto::reapi::Platform;

use super::config::Config;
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

/// The architecture the job of an action of `system` that asks for `want` asks its host for, on
/// an executor configured as `cfg`: `--executor-arch` for a Linux action that names none or names
/// it, arm64 for a Linux action that names arm64 when [`Config::arm64`] serves it, and arm64 for
/// a Mac one. `None` asks for nothing and is never refused.
///
/// # Errors
/// The refusal of an action that names an architecture no job of this executor runs on, naming
/// what the action asked for and what this executor's hosts are.
pub(super) fn check<'a>(
    want: Option<Arch>,
    system: &System,
    cfg: &'a Config,
) -> Result<&'a str, String> {
    let (kind, serves, flag) = match system {
        System::Linux => ("Linux", cfg.arch.as_str(), " (--executor-arch)"),
        System::Macos { .. } => ("Mac", MAC_ARCH, ""),
    };
    let arm64 = cfg.arm64 && *system == System::Linux;
    match want {
        None => Ok(serves),
        Some(want) if want.name() == serves => Ok(serves),
        Some(Arch::Arm64) if arm64 => Ok(Arch::Arm64.name()),
        Some(want) => Err(format!(
            "no capable worker: the action's platform asks for an {want} host, and this \
             executor runs its {kind} actions on {serves} hosts only{flag}"
        )),
    }
}

#[cfg(test)]
#[path = "arch_tests.rs"]
mod tests;
