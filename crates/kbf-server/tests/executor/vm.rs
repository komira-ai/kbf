//! An action that books a VM (`kbf-lease=vm`), through the executor and the job service: what the
//! service is asked to run (its tree and put directory as mounts, no layer, its pack as its one
//! output), and where the action's output is read from once its job ends.

use std::time::Duration;

use js_proto::v1::{JobSpec, MountMode, Needs, ProviderSource, Runtime, VmSpec, mount};
use kbf_front::{Finished, Lease, VmLease};
use kbf_proto::reapi::platform::Property;
use kbf_server::executor::{
    ActionFacts, Ingested, InputTree, MAC_OUT_TARGET, RejectReason, System, TASK_IN_TREE,
    TREE_TARGET,
};

use crate::rig::{HOST, IMAGE, Rig, TREE, built_class, locked};

/// The guest image the actions here book.
const GUEST: &str =
    "blackbox@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

/// The VM a platform of `kbf-lease=vm`, [`GUEST`], 4 CPUs and 8 GiB books, as the front reads it.
fn booked() -> VmLease {
    let platform: Vec<Property> = [
        ("kbf-lease", "vm"),
        ("vm.image", GUEST),
        ("kbf-book-cpus", "4"),
        ("kbf-book-mem-gib", "8"),
    ]
    .into_iter()
    .map(|(name, value)| Property {
        name: name.to_owned(),
        value: value.to_owned(),
    })
    .collect();
    match Lease::of(&platform) {
        Ok(Lease::Vm(vm)) => vm,
        other => panic!("not a vm lease: {other:?}"),
    }
}

/// A rig of one Linux host whose actions' facts book `vm`, or none.
async fn rig(vm: Option<VmLease>) -> Rig {
    let rig = Rig::start(&[HOST], |_| {}).await;
    *locked(&rig.inputs.facts) = Ok(ActionFacts {
        image: IMAGE.to_owned(),
        timeout: Some(Duration::from_secs(60)),
        system: System::Linux,
        arch: None,
        vm,
        fuse_device: false,
        size_class: built_class(),
    });
    rig
}

/// The put directory a job is given: the host path of its read-write mount.
fn put_dir(spec: &JobSpec) -> String {
    let put = spec
        .mounts
        .iter()
        .find(|m| m.mode() == MountMode::ReadWrite)
        .expect("a read-write mount");
    match &put.source {
        Some(mount::Source::HostPath(dir)) => dir.clone(),
        other => panic!("the put mount is not a host path: {other:?}"),
    }
}

/// Asserts that a VM action is submitted, and taken by the job service, as a job of `runtime` vm
/// with the guest image as `vm.image`, its needs the booked 4 CPUs (4000 thousandths) and 8 GiB
/// and nothing else, no size class and no history key; with no image and no layer; with the
/// action tree as a read-only mount from tierstore's provider at `/work/.kbf-tree` and the put
/// directory read-write at `/work/.kbf-out`; with the task tool of the tree as its program; and
/// with `/work/.kbf-out/pack`, the pack the task writes below the put mount's target, as its one
/// output. Once the job ends well, the action's output is read from that put directory, the key
/// the mount names. Catches a VM action sent as a container job, with a layer, with another
/// image or size, sized from a class's history, with no output to copy back, or whose output is
/// looked for anywhere but the put directory of its job.
#[tokio::test]
async fn a_vm_action_mounts_its_tree_and_its_output_is_read_from_its_put_directory() {
    let rig = rig(Some(booked())).await;
    let mut caller = rig.submit(1);
    let job = rig.first_job(1).await;
    let spec = &job.spec;
    assert_eq!(spec.runtime(), Runtime::Vm);
    assert_eq!(
        spec.vm,
        Some(VmSpec {
            image: GUEST.to_owned(),
            outputs: vec![format!("{MAC_OUT_TARGET}/pack")],
        })
    );
    assert_eq!(
        spec.needs,
        Some(Needs {
            cpu_millis: 4000,
            memory_bytes: 8 << 30,
            ..Needs::default()
        })
    );
    assert!(!spec.labels.contains_key("size-class"), "{:?}", spec.labels);
    assert!(
        !spec.labels.contains_key("size-fallback"),
        "{:?}",
        spec.labels
    );
    assert_eq!(spec.history_key, "");
    assert_eq!(spec.image, "");
    assert!(spec.layers.is_empty(), "{:?}", spec.layers);
    assert_eq!(spec.command, format!("{TREE_TARGET}{TASK_IN_TREE}"));
    let [tree, put] = spec.mounts.as_slice() else {
        panic!("not two mounts: {:?}", spec.mounts);
    };
    assert_eq!(
        tree.source,
        Some(mount::Source::Provider(ProviderSource {
            provider: "tierstore".to_owned(),
            r#ref: TREE.to_owned(),
        }))
    );
    assert_eq!(
        (tree.target.as_str(), tree.mode()),
        (TREE_TARGET, MountMode::ReadOnly)
    );
    assert_eq!(
        (put.target.as_str(), put.mode()),
        (MAC_OUT_TARGET, MountMode::ReadWrite)
    );
    assert_eq!(*locked(&rig.ingest.forms), [InputTree::Provider]);

    rig.host_finishes(job.id(), HOST, 0);
    assert!(matches!(caller.done().await, Finished::Ran(_)));
    let [read] = rig.ingest.keys_read().try_into().expect("one output read");
    assert_eq!(put_dir(spec), format!("/mnt/ts/put/{read}"));
}

/// Asserts that a VM job that ended well but whose pack the store does not have (the job
/// service copies the outputs into the put directory before it answers, so a copy that failed
/// leaves none) is read once and not waited for: the action runs again as a second VM job with a
/// put directory of its own, whose pack is read, and the caller is answered from it. Catches a
/// VM job's pack waited for as a Mac job's (up to 30 minutes for a pack that never comes), read
/// from the first job's directory again, or an absent pack answered to the caller as the action's
/// result.
#[tokio::test]
async fn a_vm_job_whose_pack_did_not_come_back_runs_again_into_a_new_put_directory() {
    let rig = rig(Some(booked())).await;
    locked(&rig.ingest.script).push_back(Ingested::Reject(RejectReason::Missing));
    let mut caller = rig.submit(1);
    let first = rig.first_job(1).await;
    rig.host_finishes(first.id(), HOST, 0);
    let jobs = rig.until_jobs(1, 2).await;
    let second = &jobs[1];
    assert_eq!(second.spec.runtime(), Runtime::Vm);
    rig.host_finishes(second.id(), HOST, 0);
    assert!(matches!(caller.done().await, Finished::Ran(_)));
    let read = rig.ingest.keys_read();
    let dirs = [put_dir(&first.spec), put_dir(&second.spec)];
    assert_ne!(dirs[0], dirs[1]);
    assert_eq!(
        read.iter()
            .map(|key| format!("/mnt/ts/put/{key}"))
            .collect::<Vec<_>>(),
        dirs
    );
}

/// Asserts that an action that books no VM is submitted as before: no `runtime` and no `vm`, the
/// host's own runtime, and its size class kept. Catches every action sent as a VM, or a container
/// action's job made with fields an older job service does not read.
#[tokio::test]
async fn an_action_that_books_no_vm_names_no_runtime_and_no_vm() {
    let rig = rig(None).await;
    let _caller = rig.submit(1);
    let job = rig.first_job(1).await;
    assert_eq!(job.spec.runtime, 0);
    assert_eq!(job.spec.vm, None);
    assert_eq!(job.spec.labels["size-class"], "root.pkg.t.cc.build");
}
