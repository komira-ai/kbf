//! The mounts a VM job may name, as the job service holds them (jobscheduler's
//! `docs/design/vm-leases-linux.md`, section 9.2): the guest makes them, so each `READ_ONLY`
//! mount is an inputs disk of its own, of which the guest has at most eight, and the one
//! `READ_WRITE` mount is the put mount its outputs are copied to.
//!
//! The mounts are checked in order, each its target and then its mode, and the first broken
//! rule is `INVALID_ARGUMENT` naming its field, as the service names it:
//!
//! - a target at or below `/inputs` or `/outputs`, the guest's own mount points:
//!   `field: spec.mounts[<i>].target`;
//! - a `COPY_ON_WRITE` mount, or a `READ_WRITE` mount after the first:
//!   `field: spec.mounts[<i>].mode`;
//! - the ninth `READ_ONLY` mount (a mode left unspecified is read-only): `field: spec.mounts`.
//!
//! A job of the host's own runtime keeps none of these rules.

use js_proto::v1::{JobSpec, MountMode, Runtime};
use tonic::Status;

/// The most `READ_ONLY` mounts a VM job may name.
const MAX_READ_ONLY: usize = 8;

/// The guest's own mount points, where a VM job's mount may not be nor reach below.
const GUEST_PLACES: [&str; 2] = ["/inputs", "/outputs"];

/// Whether `spec`'s mounts keep the rules of a VM job's, when it is one; the first broken rule
/// is `INVALID_ARGUMENT` naming its field.
pub(super) fn check(spec: &JobSpec) -> Result<(), Status> {
    if spec.runtime() != Runtime::Vm {
        return Ok(());
    }
    let mut read_only = 0_usize;
    let mut read_write = 0_usize;
    for (at, mount) in spec.mounts.iter().enumerate() {
        let entry =
            |field: &str| Status::invalid_argument(format!("field: spec.mounts[{at}].{field}"));
        let guest_place = GUEST_PLACES.iter().any(|place| {
            mount
                .target
                .strip_prefix(place)
                .is_some_and(|rest| rest.is_empty() | rest.starts_with('/'))
        });
        if guest_place {
            return Err(entry("target"));
        }
        match mount.mode() {
            MountMode::Unspecified | MountMode::ReadOnly => read_only += 1,
            MountMode::ReadWrite => read_write += 1,
            MountMode::CopyOnWrite => return Err(entry("mode")),
        }
        if read_write > 1 {
            return Err(entry("mode"));
        }
        if read_only > MAX_READ_ONLY {
            return Err(Status::invalid_argument("field: spec.mounts"));
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "vm_mounts_tests.rs"]
mod tests;
