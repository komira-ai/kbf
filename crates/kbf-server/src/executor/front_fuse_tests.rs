//! The FUSE device an action asks for (`fuse-device=true`), read by the real frontend from the
//! action's platform and given to its job as the job service's `Constraints.fuse_device`: a
//! Linux container job gets it, a job that does not ask is sent as before, and an action whose
//! job could never have the device (a Mac's, a VM's) or that names the property with another
//! value is refused as the caller's before anything of it is minted.

use js_proto::v1::Constraints;

use super::arch::{In, run_of};
use super::*;
use crate::executor::Config;
use crate::executor::outcome::Settled;

/// The properties of a platform, `(name, value)`, as a case of a table.
type Pairs = &'static [(&'static str, &'static str)];

const GUEST: &str =
    "blackbox@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

/// The constraints of the job of an action of `platform` (sent `within`) on an executor of
/// x86_64 hosts, and how many put directories were minted for it; panics on a refusal.
async fn constraints_of(platform: &[(&str, &str)], within: In) -> (Constraints, usize) {
    let (prepared, minted) = run_of("x86_64", platform, within).await;
    let constraints = prepared
        .map(|p| p.spec.constraints)
        .unwrap_or_else(|refused| panic!("{platform:?}: {refused:?}"))
        .expect("constraints");
    (constraints, minted)
}

/// The constraints every Linux job of an x86_64 executor asks for, the FUSE device set to
/// `fuse_device`.
fn linux(fuse_device: bool) -> Constraints {
    Constraints {
        fuse_device,
        ..Config::new("front").constraints()
    }
}

/// Asserts that a Linux action whose platform names `fuse-device=true`, the key buildrules'
/// `blackbox_test(devices = ["fuse"])` sends, in the Action's platform or the Command's, in any
/// case of the name, is a job that asks the job service for the FUSE device, and nothing else
/// of its constraints differs from a plain Linux job's; and that a put directory is minted for
/// it. Catches a property read from nowhere, so the black-box test runs without `/dev/fuse`,
/// and one read under only one spelling or from only one of the two platforms.
#[tokio::test]
async fn an_action_that_asks_for_the_fuse_device_is_a_job_that_asks_for_it() {
    let cases: [(Pairs, In); 4] = [
        (&[("fuse-device", "true")], In::Action),
        (
            &[("OSFamily", "Linux"), ("fuse-device", "true")],
            In::Action,
        ),
        (&[("FUSE-Device", "true")], In::Action),
        (&[("fuse-device", "true")], In::Command),
    ];
    for (platform, within) in cases {
        let (constraints, minted) = constraints_of(platform, within).await;
        assert_eq!(constraints, linux(true), "{platform:?} {within:?}");
        assert_eq!(minted, 1, "{platform:?}");
    }
}

/// Asserts that an action that does not name `fuse-device` is a job whose constraints are the
/// executor's own, `fuse_device` false, exactly as before the property was read: with no
/// platform, with other properties, and with `fuse-jobs=true`, the job service's key of the FUSE
/// device with `CAP_SYS_ADMIN`, which kbf does not give.
/// Catches the device given to every job, or the capability mode's key read as a request for
/// the device.
#[tokio::test]
async fn an_action_that_does_not_ask_for_the_fuse_device_is_sent_as_before() {
    let cases: [Pairs; 4] = [
        &[],
        &[("OSFamily", "Linux")],
        &[("ISA", "x86-64"), ("Pool", "fuse")],
        &[("fuse-jobs", "true")],
    ];
    for platform in cases {
        let (constraints, minted) = constraints_of(platform, In::Action).await;
        assert_eq!(constraints, linux(false), "{platform:?}");
        assert_eq!(constraints, Config::new("front").constraints());
        assert_eq!(minted, 1, "{platform:?}");
    }
}

/// Asserts that `fuse-device` with any value but `true` (exactly, as every kbf key's value is
/// compared) is refused as the caller's when the action's facts are read, naming the property
/// and its value in full, from the Action's platform or the Command's.
/// Catches `fuse-device=false` or a typo read as a request for the device, or silently ignored
/// so the test runs without it.
#[tokio::test]
#[allow(deprecated)] // The Command's platform, which older clients send.
async fn a_fuse_device_property_of_another_value_is_the_callers() {
    let rig = Rig::new();
    for value in ["false", "1", "TRUE", "yes"] {
        let platform = [("fuse-device", value)];
        let in_action = rig
            .action(|action| action.platform = Some(props(&platform)), |_| {})
            .await;
        let in_command = rig
            .action(|_| {}, |command| command.platform = Some(props(&platform)))
            .await;
        for digest in [in_action, in_command] {
            let refused = rig.front.action(&digest, None).await.map(|_| ());
            assert_eq!(
                refused,
                Err(InputsError::Invalid(format!(
                    "the action's platform property fuse-device={value:?} is not \"true\": name \
                     fuse-device=true to give its job the FUSE device, or leave it out"
                ))),
                "{value}"
            );
        }
    }
}

/// Asserts that `fuse-device` given twice (in two spellings of its name) or empty is refused as
/// the caller's when the facts are read, as every malformed capability key is.
/// Catches a second spelling that overrides the first, or an empty value read as no request.
#[tokio::test]
async fn a_fuse_device_property_given_twice_or_empty_is_the_callers() {
    let rig = Rig::new();
    let cases: [Pairs; 2] = [
        &[("fuse-device", "true"), ("Fuse-Device", "true")],
        &[("fuse-device", "")],
    ];
    for platform in cases {
        let digest = rig
            .action(|action| action.platform = Some(props(platform)), |_| {})
            .await;
        let facts = rig.front.action(&digest, None).await;
        assert!(
            matches!(facts, Err(InputsError::Invalid(_))),
            "{platform:?}: {facts:?}"
        );
    }
}

/// Asserts that a Mac action and a `kbf-lease=vm` action that ask for the FUSE device are
/// refused as the caller's, each with its reason in full, before a put directory is minted:
/// the job service gives the device only to a contained Linux job, and refuses it for a native
/// one, and a VM guest is not given the host's device.
/// Catches a request for the device dropped from a Mac's or a VM's job, so the action runs
/// without the device it asked for, or sent on to a job the job service refuses at submit.
#[tokio::test]
async fn a_mac_or_vm_action_that_asks_for_the_fuse_device_is_refused() {
    let refusal = |job: &str| {
        Settled::Invalid(format!(
            "the action asks for the FUSE device (fuse-device=true), which only a contained Linux \
             job can have: {job}"
        ))
    };
    let mac: Pairs = &[("OSFamily", "Darwin"), ("fuse-device", "true")];
    let vm: Pairs = &[
        ("kbf-lease", "vm"),
        ("vm.image", GUEST),
        ("kbf-book-cpus", "2"),
        ("kbf-book-mem-gib", "3"),
        ("fuse-device", "true"),
    ];
    let cases = [
        (mac, refusal("a Mac action's job runs natively")),
        (vm, refusal("a kbf-lease=vm action's job runs in a VM")),
    ];
    for (platform, want) in cases {
        let (prepared, minted) = run_of("x86_64", platform, In::Action).await;
        assert_eq!(
            prepared.map(|p| p.spec.constraints),
            Err(want),
            "{platform:?}"
        );
        assert_eq!(minted, 0, "{platform:?}");
    }
}
