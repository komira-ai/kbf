//! The VM an action's facts carry: read from its platform by the rule the front checked the
//! Execute by (`kbf_front::Lease::of`).

use super::*;

const GUEST: &str =
    "blackbox@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

/// Asserts that the facts of a `kbf-lease=vm` action carry its guest image and size, read from
/// the Action's platform, or else the Command's (the client of before REAPI 2.2), on Linux; and
/// that an action of any other lease carries none. Catches a VM read from nowhere, so its job
/// would be sent as a container job, and a VM given to every action.
#[tokio::test]
#[allow(deprecated)] // The Command's platform, which older clients send.
async fn the_facts_of_a_vm_action_carry_its_vm() {
    let rig = Rig::new();
    let vm = [
        ("kbf-lease", "vm"),
        ("vm.image", GUEST),
        ("kbf-book-cpus", "2"),
        ("kbf-book-mem-gib", "3"),
    ];
    let in_action = rig
        .action(|action| action.platform = Some(props(&vm)), |_| {})
        .await;
    let in_command = rig
        .action(|_| {}, |command| command.platform = Some(props(&vm)))
        .await;
    for digest in [in_action, in_command] {
        let facts = rig.front.action(&digest, None).await.expect("facts");
        assert_eq!(facts.system, System::Linux);
        let booked = facts.vm.expect("a vm");
        assert_eq!(booked.image.as_str(), GUEST);
        assert_eq!(
            (booked.cpu_millis(), booked.memory_bytes()),
            (2000, 3 << 30)
        );
    }

    for lease in [None, Some("action"), Some("whole_machine")] {
        let platform: Vec<(&str, &str)> = lease.map(|l| ("kbf-lease", l)).into_iter().collect();
        let digest = rig
            .action(|action| action.platform = Some(props(&platform)), |_| {})
            .await;
        let facts = rig.front.action(&digest, None).await.expect("facts");
        assert_eq!(facts.vm, None, "{lease:?}");
    }
}

/// Asserts that a `vm` lease that lacks a property the front's rule needs is the caller's here
/// too, with the rule's words: an operation taken up from the state store reads its action's
/// facts again, from the CAS.
/// Catches a VM with no image run as a container action, or a refused lease answered as the
/// farm's, which would run it again.
#[tokio::test]
async fn a_lease_the_rule_refuses_is_the_callers() {
    let rig = Rig::new();
    let no_image = rig
        .action(
            |action| {
                action.platform = Some(props(&[
                    ("kbf-lease", "vm"),
                    ("kbf-book-cpus", "2"),
                    ("kbf-book-mem-gib", "3"),
                ]));
            },
            |_| {},
        )
        .await;
    let refused = rig.front.action(&no_image, None).await;
    assert_eq!(
        refused,
        Err(InputsError::Invalid(
            "kbf-lease=vm needs the platform property vm.image: the guest image, \
             <name>@sha256:<64 lower-case hex digits>"
                .to_owned()
        ))
    );
}
