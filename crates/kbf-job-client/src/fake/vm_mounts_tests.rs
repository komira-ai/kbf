use js_proto::v1::{Mount, VmSpec, mount};
use tonic::Code;

use super::*;

/// A mount of the host directory `/srv/src` at `target`, in `mode`.
fn at(target: &str, mode: MountMode) -> Mount {
    Mount {
        source: Some(mount::Source::HostPath("/srv/src".to_owned())),
        target: target.to_owned(),
        mode: mode.into(),
        ..Mount::default()
    }
}

/// A job of `runtime` with `mounts`.
fn job(runtime: Runtime, mounts: Vec<Mount>) -> JobSpec {
    JobSpec {
        command: "/work/tool".to_owned(),
        mounts,
        runtime: runtime.into(),
        vm: (runtime == Runtime::Vm).then(|| VmSpec {
            image: "guest@sha256:00".to_owned(),
            outputs: Vec::new(),
        }),
        ..JobSpec::default()
    }
}

/// The message of `spec`'s refusal, which is `INVALID_ARGUMENT`; `None` when it is taken.
fn refused(spec: &JobSpec) -> Option<String> {
    let status = check(spec).err()?;
    assert_eq!(status.code(), Code::InvalidArgument, "{spec:?}");
    Some(status.message().to_owned())
}

/// `count` read-only mounts at `/work/t0`, `/work/t1`, ...
fn trees(count: usize) -> Vec<Mount> {
    (0..count)
        .map(|n| at(&format!("/work/t{n}"), MountMode::ReadOnly))
        .collect()
}

/// Asserts the mounts a VM job may name, as a kbf VM action names them and at each bound: no
/// mount, eight read-only mounts (a mode left unspecified among them) and one read-write mount,
/// in any order, and a target that only begins with a guest place's letters (`/inputsx`,
/// `/work/inputs`), are all taken. Catches a fake that refuses a VM job's tree or put mount, counts
/// a read-write mount as a read-only one, or refuses by a target's text rather than its path.
#[test]
fn a_vm_job_takes_its_trees_and_one_put_mount() {
    let mut most = trees(7);
    most.insert(3, at("/work/.kbf-out", MountMode::ReadWrite));
    most.push(at("/work/t7", MountMode::Unspecified));
    let kept = [
        Vec::new(),
        vec![
            at("/work/.kbf-tree", MountMode::ReadOnly),
            at("/work/.kbf-out", MountMode::ReadWrite),
        ],
        most,
        vec![
            at("/inputsx", MountMode::ReadOnly),
            at("/work/inputs", MountMode::ReadOnly),
            at("/outputs2", MountMode::ReadWrite),
        ],
    ];
    for mounts in kept {
        let spec = job(Runtime::Vm, mounts);
        assert_eq!(refused(&spec), None, "{spec:?}");
    }
}

/// Asserts each refusal of a VM job's mounts, with the field the service names, the first broken
/// rule winning: a target at `/inputs` or `/outputs` or below one, before that mount's mode; a
/// `COPY_ON_WRITE` mount; a second `READ_WRITE` mount, named at its own index; a ninth read-only
/// mount (an unspecified mode counting as read-only), named as the whole list. Catches a fake
/// that takes a mount the guest cannot make, or names another field than the service does.
#[test]
fn a_vm_job_is_refused_each_mount_the_guest_cannot_make() {
    let put = || at("/work/.kbf-out", MountMode::ReadWrite);
    let mut ninth = trees(8);
    ninth.push(at("/work/t8", MountMode::Unspecified));
    let cases = [
        (
            vec![at("/inputs", MountMode::ReadOnly)],
            "field: spec.mounts[0].target",
        ),
        (
            vec![put(), at("/inputs/tree", MountMode::ReadOnly)],
            "field: spec.mounts[1].target",
        ),
        (
            vec![at("/outputs", MountMode::ReadWrite)],
            "field: spec.mounts[0].target",
        ),
        (
            vec![at("/outputs/m/0", MountMode::CopyOnWrite)],
            "field: spec.mounts[0].target",
        ),
        (
            vec![put(), at("/work/scratch", MountMode::CopyOnWrite)],
            "field: spec.mounts[1].mode",
        ),
        (
            vec![
                put(),
                at("/work/t", MountMode::ReadOnly),
                at("/work/o", MountMode::ReadWrite),
            ],
            "field: spec.mounts[2].mode",
        ),
        (ninth, "field: spec.mounts"),
    ];
    for (mounts, field) in cases {
        let spec = job(Runtime::Vm, mounts);
        assert_eq!(refused(&spec).as_deref(), Some(field), "{spec:?}");
    }
}

/// Asserts that a job of the host's own runtime, unspecified or container, keeps none of a VM
/// job's mount rules: a copy-on-write mount at `/inputs`, two read-write mounts and nine
/// read-only ones are each taken here. Catches a fake that holds every job to a guest's rules.
#[test]
fn a_container_job_keeps_no_vm_mount_rule() {
    let mut many = trees(9);
    many.push(at("/work/a", MountMode::ReadWrite));
    many.push(at("/work/b", MountMode::ReadWrite));
    many.push(at("/inputs", MountMode::CopyOnWrite));
    for runtime in [Runtime::Unspecified, Runtime::Container] {
        let spec = job(runtime, many.clone());
        assert_eq!(refused(&spec), None, "{spec:?}");
    }
}
