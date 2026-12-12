//! The FUSE device an action asks for: `fuse-device=true` on its platform, the key buildrules'
//! `blackbox_test(devices = ["fuse"])` sends and the job service's own name for the device alone
//! (jobscheduler's `docs/design/agent-privilege.md`, section 8). The job of such an action asks
//! the job service for `Constraints.fuse_device`: `/dev/fuse` in its container and its device
//! rule, no capability and a plain job's seccomp filter, on a host whose agent reports
//! `fuse-device` (`--allow-fuse-device`). A job that does not ask is sent as before.
//!
//! The name is read in any case, as every kbf key is ([`kbf_caps::Request::from_platform`]); the
//! value exactly: any value but `true` is refused as the caller's ([`requested`]), so a typo or
//! `false` is never read as either answer. Only a contained Linux job can have the device: the job
//! service refuses it for a native job (a Mac's), and a VM guest is not given the host's device
//! (the job service would place a VM job on a `fuse-device` host and the guest would still have
//! none). So a Mac action or a `kbf-lease=vm` action that asks for it is refused as the caller's
//! before anything of it is minted ([`check`]). `fuse-jobs`, the job service's key of the device with
//! `CAP_SYS_ADMIN`, is not read: kbf gives no job a capability.

use kbf_caps::{FLAG_SET, FUSE_DEVICE, Request};
use kbf_proto::reapi::Platform;

use super::mac::System;

/// Whether `platform` (the Action's, or else the Command's) asks for the FUSE device.
///
/// # Errors
/// A platform [`Request::from_platform`] refuses (the property given twice, in two spellings, or
/// empty), and a value other than `true`, naming the property and its value.
pub(super) fn requested(platform: Option<&Platform>) -> Result<bool, String> {
    let properties = platform.map_or(&[][..], |p| p.properties.as_slice());
    let pairs = properties
        .iter()
        .map(|p| (p.name.as_str(), p.value.as_str()));
    let request = Request::from_platform(pairs).map_err(|e| e.to_string())?;
    match request.exact(FUSE_DEVICE) {
        None => Ok(false),
        Some(FLAG_SET) => Ok(true),
        Some(value) => Err(format!(
            "the action's platform property {FUSE_DEVICE}={value:?} is not {FLAG_SET:?}: name \
             {FUSE_DEVICE}=true to give its job the FUSE device, or leave it out"
        )),
    }
}

/// Refuses an action of `system` that asks for the FUSE device (`fuse_device`) when its job
/// could not have it: a Mac's, which runs natively, or a VM's (`vm`). An action that does not
/// ask is never refused.
///
/// # Errors
/// The refusal, naming what the action asked for and why its job cannot have it.
pub(super) fn check(fuse_device: bool, system: &System, vm: bool) -> Result<(), String> {
    let job = match (fuse_device, system, vm) {
        (false, _, _) | (true, System::Linux, false) => return Ok(()),
        (true, System::Macos { .. }, _) => "a Mac action's job runs natively",
        (true, System::Linux, true) => "a kbf-lease=vm action's job runs in a VM",
    };
    Err(format!(
        "the action asks for the FUSE device ({FUSE_DEVICE}=true), which only a contained Linux \
         job can have: {job}"
    ))
}

#[cfg(test)]
#[path = "fuse_tests.rs"]
mod tests;
