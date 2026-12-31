use kbf_caps::Arch;
use kbf_proto::reapi::Platform;
use kbf_proto::reapi::platform::Property;

use super::{check, requested};
use crate::executor::config::Config;
use crate::executor::mac::{MacOptions, System};

/// The properties of a platform, `(name, value)`, as a case of a table.
type Pairs = &'static [(&'static str, &'static str)];

fn platform(pairs: &[(&str, &str)]) -> Platform {
    let property = |(name, value): &(&str, &str)| Property {
        name: (*name).to_owned(),
        value: (*value).to_owned(),
    };
    Platform {
        properties: pairs.iter().map(property).collect(),
    }
}

fn mac() -> System {
    System::Macos {
        os_version: None,
        options: MacOptions::default(),
    }
}

/// Asserts that the architecture is read from every name and spelling a client sends it by
/// (REAPI's `ISA` and `Arch`, kbf's `arch`, in any case, by architecture or by ISA level), and
/// that a platform that names none, or none at all, asks for none.
/// Catches an architecture read from one name or spelling only, so another spelling of arm64
/// reads as no request and runs anywhere.
#[test]
fn the_architecture_is_read_from_every_name_and_spelling() {
    let cases: [(Pairs, Option<Arch>); 9] = [
        (&[("ISA", "arm-a64")], Some(Arch::Arm64)),
        (&[("Arch", "aarch64")], Some(Arch::Arm64)),
        (&[("isa", "ARMV8.2-A")], Some(Arch::Arm64)),
        (&[("arch", "arm64")], Some(Arch::Arm64)),
        (&[("ISA", "x86-64")], Some(Arch::X86_64)),
        (&[("ARCH", "amd64")], Some(Arch::X86_64)),
        (&[("ISA", "x86-64-v4")], Some(Arch::X86_64)),
        (&[("OSFamily", "Linux"), ("container-image", "x")], None),
        (&[], None),
    ];
    for (pairs, want) in cases {
        assert_eq!(requested(Some(&platform(pairs))), want, "{pairs:?}");
    }
    assert_eq!(requested(None), None);
}

/// Asserts that a platform that names the architecture twice, or one no kbf host runs on, is
/// refused with the reason in full by [`System::of`], which the facts read before the
/// architecture, so such an action is never read as asking for none and run.
/// Catches a malformed or never-served architecture dropped, so the action runs on any host.
#[test]
fn a_repeated_or_unknown_architecture_is_refused() {
    let twice = platform(&[("ISA", "arm-a64"), ("Arch", "x86_64")]);
    assert_eq!(
        System::of(Some(&twice)),
        Err("capability key \"arch\" appears more than once".to_owned())
    );
    let unknown = platform(&[("ISA", "x86-32")]);
    assert_eq!(
        System::of(Some(&unknown)),
        Err(
            "platform property ISA=\"x86-32\" names an architecture no kbf daemon runs on \
             (x86_64 and arm64)"
                .to_owned()
        )
    );
    assert_eq!(requested(Some(&twice)), None);
    assert_eq!(requested(Some(&unknown)), None);
}

/// The settings of an executor whose Linux hosts are `linux`, serving arm64 Linux actions too
/// when `arm64` says so.
fn cfg(linux: &str, arm64: bool) -> Config {
    Config {
        arch: linux.to_owned(),
        arm64,
        ..Config::new("front")
    }
}

/// Asserts which requests the hosts of each system meet, and the architecture each job asks
/// for: none, and the hosts' own architecture, always, a Linux job asking for `--executor-arch`
/// and a Mac job for arm64; another, never, with the refusal naming what was asked for and what
/// the hosts are (for Linux, the flag that sets them).
/// Catches a check that compares against the wrong system's hosts (a Mac action held to
/// `--executor-arch`, or a Linux one to arm64), or that refuses an action that names none.
#[test]
fn each_system_meets_its_own_architecture_and_no_other() {
    for linux in ["x86_64", "arm64"] {
        let cfg = cfg(linux, false);
        assert_eq!(check(None, &System::Linux, &cfg), Ok(linux));
        assert_eq!(check(None, &mac(), &cfg), Ok("arm64"));
        assert_eq!(check(Some(Arch::Arm64), &mac(), &cfg), Ok("arm64"));
    }
    let x86 = cfg("x86_64", false);
    let arm = cfg("arm64", false);
    assert_eq!(
        check(Some(Arch::X86_64), &System::Linux, &x86),
        Ok("x86_64")
    );
    assert_eq!(check(Some(Arch::Arm64), &System::Linux, &arm), Ok("arm64"));
    assert_eq!(
        check(Some(Arch::Arm64), &System::Linux, &x86),
        Err(
            "no capable worker: the action's platform asks for an arm64 host, and this \
             executor runs its Linux actions on x86_64 hosts only (--executor-arch)"
                .to_owned()
        )
    );
    assert_eq!(
        check(Some(Arch::X86_64), &mac(), &x86),
        Err(
            "no capable worker: the action's platform asks for an x86_64 host, and this \
             executor runs its Mac actions on arm64 hosts only"
                .to_owned()
        )
    );
}

/// Asserts that an executor of x86_64 hosts that serves arm64 too (`--executor-arm64-base-image`)
/// gives a Linux action that names arm64 a job that asks for arm64, and one that names x86_64 or
/// none a job that asks for x86_64 as before; that a Mac action is held to arm64 Macs as before,
/// its x86_64 request still refused; and that on an executor of arm64 hosts an x86_64 action is
/// still refused, the setting adding arm64 and nothing else.
/// Catches an arm64 action placed on the default hosts, an x86_64 or unnamed one moved to arm64,
/// or the setting read as "any architecture".
#[test]
fn an_executor_that_serves_arm64_places_an_arm64_linux_action_on_arm64_and_no_other() {
    let both = cfg("x86_64", true);
    assert_eq!(check(Some(Arch::Arm64), &System::Linux, &both), Ok("arm64"));
    assert_eq!(
        check(Some(Arch::X86_64), &System::Linux, &both),
        Ok("x86_64")
    );
    assert_eq!(check(None, &System::Linux, &both), Ok("x86_64"));
    assert_eq!(check(Some(Arch::Arm64), &mac(), &both), Ok("arm64"));
    assert_eq!(
        check(Some(Arch::X86_64), &mac(), &both),
        Err(
            "no capable worker: the action's platform asks for an x86_64 host, and this \
             executor runs its Mac actions on arm64 hosts only"
                .to_owned()
        )
    );
    assert_eq!(
        check(Some(Arch::X86_64), &System::Linux, &cfg("arm64", true)),
        Err(
            "no capable worker: the action's platform asks for an x86_64 host, and this \
             executor runs its Linux actions on arm64 hosts only (--executor-arch)"
                .to_owned()
        )
    );
}
