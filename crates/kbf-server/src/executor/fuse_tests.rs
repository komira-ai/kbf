//! The FUSE device read from a platform, and the jobs that cannot have it, without a frontend.

use kbf_proto::reapi::Platform;
use kbf_proto::reapi::platform::Property;

use super::{check, requested};
use crate::executor::mac::{MacOptions, System};

fn platform(pairs: &[(&str, &str)]) -> Platform {
    Platform {
        properties: pairs
            .iter()
            .map(|(name, value)| Property {
                name: (*name).to_owned(),
                value: (*value).to_owned(),
            })
            .collect(),
    }
}

/// Asserts that no platform, a platform without the property and one with `fuse-device=true`
/// read as the request they are, and that a platform the capability rules refuse (the property
/// in two spellings, or empty) is refused here too rather than read as no request.
/// Catches a malformed platform read as an action that does not ask for the device.
#[test]
fn the_fuse_device_is_read_from_the_platform_and_a_malformed_one_is_refused() {
    assert_eq!(requested(None), Ok(false));
    assert_eq!(requested(Some(&platform(&[("Pool", "x")]))), Ok(false));
    assert_eq!(
        requested(Some(&platform(&[("fuse-device", "true")]))),
        Ok(true)
    );
    for pairs in [
        &[("fuse-device", "true"), ("FUSE-DEVICE", "true")][..],
        &[("fuse-device", "")][..],
    ] {
        assert!(requested(Some(&platform(pairs))).is_err(), "{pairs:?}");
    }
}

/// Asserts that an action that does not ask for the device is never refused, whatever its system
/// or lease, and that one that asks is refused for a Mac (with or without a VM, which the
/// submit refuses for a Mac on its own) and for a VM, and not for a Linux container.
/// Catches a refusal of a plain action, and a Mac or VM job given a request it cannot carry.
#[test]
fn only_a_linux_container_job_may_ask_for_the_fuse_device() {
    let mac = System::Macos {
        os_version: None,
        options: MacOptions::default(),
    };
    for (system, vm) in [
        (&System::Linux, false),
        (&System::Linux, true),
        (&mac, false),
        (&mac, true),
    ] {
        assert_eq!(check(false, system, vm), Ok(()), "{system:?} {vm}");
    }
    assert_eq!(check(true, &System::Linux, false), Ok(()));
    let refused = |job: &str| {
        Err(format!(
            "the action asks for the FUSE device (fuse-device=true), which only a contained Linux \
             job can have: {job}"
        ))
    };
    assert_eq!(
        check(true, &mac, false),
        refused("a Mac action's job runs natively")
    );
    assert_eq!(
        check(true, &mac, true),
        refused("a Mac action's job runs natively")
    );
    assert_eq!(
        check(true, &System::Linux, true),
        refused("a kbf-lease=vm action's job runs in a VM")
    );
}
