//! What Execute reads from the platform: the lease kind, its name in any case, and a `vm`
//! lease's guest image and sizes; and the Action and Command it decoded, which the submission
//! carries.

use super::*;

/// Catches: a lease kind read from the wrong place (REAPI 2.2 clients put the platform
/// in the Action, older ones in the Command), including an Action whose platform is
/// present but empty hiding the Command's; an unknown kind run as a shared action; and
/// a platform with a repeated property accepted.
#[tokio::test]
async fn the_lease_kind_comes_from_the_platform() {
    let script = Arc::new(Script::default());
    let farm = Farm::with_execution(Arc::clone(&script)).await;

    let in_action = job("mac", &[("kbf-lease", "whole_machine")], true);
    farm.upload(&in_action.blobs.iter().collect::<Vec<_>>())
        .await;
    start(&farm, &in_action.action).await.expect("Execute");

    // An older client: the Action has no platform, the Command has one.
    let older = job("old", &[], false);
    #[allow(deprecated)]
    let command = Blob::of(&Command {
        arguments: vec!["old".to_owned()],
        platform: Some(Platform {
            properties: vec![property("kbf-lease", "whole_machine")],
        }),
        ..Default::default()
    });
    let action = Blob::of(&Action {
        command_digest: Some(command.proto.clone()),
        input_root_digest: Some(older.blobs[2].proto.clone()),
        ..Default::default()
    });
    farm.upload(&[&action, &command, &older.blobs[2], &older.blobs[3]])
        .await;
    start(&farm, &action).await.expect("Execute");
    // The same, but the Action carries an empty platform rather than none.
    #[allow(deprecated)]
    let command = Blob::of(&Command {
        arguments: vec!["old, empty platform".to_owned()],
        platform: Some(Platform {
            properties: vec![property("kbf-lease", "whole_machine")],
        }),
        ..Default::default()
    });
    let action = Blob::of(&Action {
        command_digest: Some(command.proto.clone()),
        input_root_digest: Some(older.blobs[2].proto.clone()),
        platform: Some(Platform::default()),
        ..Default::default()
    });
    farm.upload(&[&action, &command]).await;
    start(&farm, &action).await.expect("Execute");

    let submitted = script.submitted();
    assert!(submitted[0].whole_machine);
    assert!(submitted[1].whole_machine, "the Command's platform ignored");
    assert!(
        submitted[2].whole_machine,
        "an empty Action platform hid the Command's"
    );

    for (why, props) in [
        ("an unknown kind", vec![("kbf-lease", "pool")]),
        (
            "a repeated property",
            vec![("kbf-lease", "action"), ("kbf-lease", "action")],
        ),
    ] {
        let bad = job(why, &props, false);
        farm.upload(&bad.blobs.iter().collect::<Vec<_>>()).await;
        let status = start(&farm, &bad.action).await.expect_err(why);
        assert_eq!(status.code(), Code::InvalidArgument, "{why}");
    }
    assert_eq!(script.submitted().len(), 3);

    for (why, props) in [("none", vec![]), ("action", vec![("kbf-lease", "action")])] {
        let shared = job(why, &props, false);
        farm.upload(&shared.blobs.iter().collect::<Vec<_>>()).await;
        start(&farm, &shared.action).await.expect(why);
        let submitted = script.submitted();
        assert!(!submitted.last().expect("submitted").whole_machine, "{why}");
    }
}

/// Catches: the lease property ignored because of its case, so `KBF-LEASE=whole_machine`
/// runs beside other work; and it sent in two spellings resolved silently by order.
#[tokio::test]
async fn the_lease_property_name_is_read_in_any_case() {
    let script = Arc::new(Script::default());
    let farm = Farm::with_execution(Arc::clone(&script)).await;
    let props = [
        ("osfamily", "linux"),
        ("KBF-Lease", "whole_machine"),
        ("Pool", "default"),
    ];
    let any_case = job("any case", &props, false);
    farm.upload(&any_case.blobs.iter().collect::<Vec<_>>())
        .await;
    start(&farm, &any_case.action).await.expect("Execute");
    let [submitted] = script.submitted().try_into().expect("one submission");
    assert!(submitted.whole_machine);

    let props = [("kbf-lease", "action"), ("Kbf-Lease", "whole_machine")];
    let bad = job("two spellings", &props, false);
    farm.upload(&bad.blobs.iter().collect::<Vec<_>>()).await;
    let status = start(&farm, &bad.action).await.expect_err("two spellings");
    assert_eq!(status.code(), Code::InvalidArgument, "{status:?}");
    assert!(status.message().contains("given twice"), "{status:?}");
    assert_eq!(script.submitted().len(), 1);
}

/// Catches: a submission that does not carry the Action and Command the Execute decoded, or
/// carries others (another action's, or the Command undecoded), so the run would read them from
/// the CAS again: the submission's `decoded` is the Action under the submitted digest and the
/// Command it names, as the CAS holds them.
#[tokio::test]
async fn the_submission_carries_the_action_and_command_the_execute_decoded() {
    let script = Arc::new(Script::default());
    let farm = Farm::with_execution(Arc::clone(&script)).await;
    let job = job("carried", &[("kbf-lease", "action")], false);
    farm.upload(&job.blobs.iter().collect::<Vec<_>>()).await;

    start(&farm, &job.action).await.expect("Execute");

    let [submission] = script.submitted().try_into().expect("one submission");
    let decoded = submission.decoded.expect("the decode is carried");
    assert_eq!(submission.key.action, job.action.digest);
    assert_eq!(
        decoded.action,
        Action::decode(job.action.data.as_slice()).expect("an Action")
    );
    assert_eq!(
        decoded.command,
        Command::decode(job.blobs[1].data.as_slice()).expect("a Command")
    );
    assert_eq!(decoded.command.arguments, ["carried"]);
}

/// A guest image pinned by digest, as `vm.image` names one.
const VM_IMAGE: &str =
    "blackbox@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

/// A `kbf-lease=vm` platform with [`VM_IMAGE`], 4 CPUs and 8 GiB, less the property named
/// `without`, and with `image` in place of the guest image when given.
fn vm_platform(without: &str, image: Option<&'static str>) -> Vec<(&'static str, &'static str)> {
    [
        ("kbf-lease", "vm"),
        ("vm.image", image.unwrap_or(VM_IMAGE)),
        ("kbf-book-cpus", "4"),
        ("kbf-book-mem-gib", "8"),
    ]
    .into_iter()
    .filter(|(name, _)| *name != without)
    .collect()
}

/// Asserts that `kbf-lease=vm` with its guest image and sizes is taken and submitted, not as a
/// whole machine, and that the submission carries the Action whose platform books that VM: the
/// image and the sizes the dispatcher reads from it. Catches the `vm` kind still refused as
/// unknown, a VM submitted as a whole machine (which the dispatcher refuses), and a VM booked
/// from anything but the client's platform.
#[tokio::test]
async fn a_vm_lease_with_its_image_and_sizes_is_submitted() {
    let script = Arc::new(Script::default());
    let farm = Farm::with_execution(Arc::clone(&script)).await;
    let vm = job("vm", &vm_platform("", None), false);
    farm.upload(&vm.blobs.iter().collect::<Vec<_>>()).await;
    start(&farm, &vm.action).await.expect("Execute");

    let [submitted] = script.submitted().try_into().expect("one submission");
    assert!(!submitted.whole_machine);
    let decoded = submitted.decoded.expect("the decode is carried");
    let platform = decoded
        .action
        .platform
        .clone()
        .expect("the Action's platform");
    let Ok(kbf_front::Lease::Vm(booked)) = kbf_front::Lease::of(&platform.properties) else {
        panic!("not a vm lease: {platform:?}");
    };
    assert_eq!(booked.image.as_str(), VM_IMAGE);
    assert_eq!((booked.cpus.get(), booked.mem_gib.get()), (4, 8));
}

/// Asserts that a `kbf-lease=vm` action without its guest image, with a guest image not pinned
/// by a well-formed digest, or without or with a bad size, is refused INVALID_ARGUMENT at the
/// Execute, by exact message naming the property, and nothing is submitted. Catches a VM action
/// sent to the job service with no image or no size, where it would be refused or sized from
/// another class's history, or wait for a host that holds no such image.
#[tokio::test]
async fn a_vm_lease_without_its_image_or_sizes_or_with_a_malformed_digest_is_refused() {
    let script = Arc::new(Script::default());
    let farm = Farm::with_execution(Arc::clone(&script)).await;
    let needs_image = "kbf-lease=vm needs the platform property vm.image: the guest image, \
                       <name>@sha256:<64 lower-case hex digits>";
    let upper = "blackbox@sha256:0123456789ABCDEF0123456789abcdef0123456789abcdef0123456789abcdef";
    let short = "blackbox@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcde";
    let cases = [
        (
            "no guest image",
            vm_platform("vm.image", None),
            needs_image.to_owned(),
        ),
        (
            "a tag",
            vm_platform("", Some("blackbox:latest")),
            "platform property vm.image=\"blackbox:latest\" is not a guest image: a guest image \
             needs a digest: <name>@sha256:<64 lower-case hex digits>"
                .to_owned(),
        ),
        (
            "upper-case hex",
            vm_platform("", Some(upper)),
            format!(
                "platform property vm.image={upper:?} is not a guest image: the digest of a guest \
                 image must be 64 lower-case hex digits"
            ),
        ),
        (
            "63 hex digits",
            vm_platform("", Some(short)),
            format!(
                "platform property vm.image={short:?} is not a guest image: the digest of a guest \
                 image must be 64 lower-case hex digits"
            ),
        ),
        (
            "no CPUs",
            vm_platform("kbf-book-cpus", None),
            "kbf-lease=vm needs the platform property kbf-book-cpus: the whole CPUs the VM books"
                .to_owned(),
        ),
        (
            "no memory",
            vm_platform("kbf-book-mem-gib", None),
            "kbf-lease=vm needs the platform property kbf-book-mem-gib: the whole GiB of memory \
             the VM books"
                .to_owned(),
        ),
        (
            "no memory at all",
            [
                vm_platform("kbf-book-mem-gib", None),
                vec![("kbf-book-mem-gib", "0")],
            ]
            .concat(),
            "platform property kbf-book-mem-gib=\"0\" is not a whole number above 0".to_owned(),
        ),
    ];
    for (why, props, message) in cases {
        let bad = job(why, &props, false);
        farm.upload(&bad.blobs.iter().collect::<Vec<_>>()).await;
        let status = start(&farm, &bad.action).await.expect_err(why);
        assert_eq!(status.code(), Code::InvalidArgument, "{why}");
        assert_eq!(status.message(), message, "{why}");
    }
    assert!(script.submitted().is_empty());
}

/// Asserts that `action`, no lease and `whole_machine` are as before with a VM's properties
/// beside them, even malformed ones: they are submitted, as a whole machine only for
/// `whole_machine`. Catches the VM's rules applied to every action, which would refuse actions
/// that ran before.
#[tokio::test]
async fn action_and_whole_machine_are_as_before_beside_vm_properties() {
    let script = Arc::new(Script::default());
    let farm = Farm::with_execution(Arc::clone(&script)).await;
    let beside = [
        ("vm.image", "blackbox:latest"),
        ("kbf-book-cpus", "0"),
        ("kbf-book-mem-gib", "lots"),
    ];
    for (why, kind, whole) in [
        ("no lease", None, false),
        ("action", Some("action"), false),
        ("whole_machine", Some("whole_machine"), true),
    ] {
        let mut props: Vec<(&str, &str)> = kind.map(|k| ("kbf-lease", k)).into_iter().collect();
        props.extend_from_slice(&beside);
        let ran = job(why, &props, false);
        farm.upload(&ran.blobs.iter().collect::<Vec<_>>()).await;
        start(&farm, &ran.action).await.expect(why);
        let submitted = script.submitted();
        assert_eq!(
            submitted.last().expect("submitted").whole_machine,
            whole,
            "{why}"
        );
    }
    assert_eq!(script.submitted().len(), 3);
}
