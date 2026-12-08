//! An action that books a VM (`kbf-lease=vm`), through the executor and the job service: what the
//! service is asked to run, and where the action's output is read from once its job ends.

use std::time::Duration;

use js_proto::v1::{Needs, Runtime, VmSpec, mount};
use kbf_front::{Finished, Lease, VmLease};
use kbf_job_client::fake::Fault;
use kbf_proto::reapi::platform::Property;
use kbf_server::executor::{ActionFacts, OUT_TARGET, System};
use tonic::Code;

use crate::rig::{HOST, IMAGE, Rig, built_class, locked, submits};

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
        vm,
        size_class: built_class(),
    });
    rig
}

/// Asserts that a VM action is submitted as a job of `runtime` vm with the guest image as
/// `vm.image` and no output to copy, its needs the booked 4 CPUs (4000 thousandths) and 8 GiB and
/// nothing else, no size class and no history key; that it keeps the put directory read-write at
/// `/out` as a container action's job does; and that once the job ends well the action's output
/// is read from that put directory, the key the mount names. Catches a VM action sent as a
/// container job, with another image or size, sized from a class's history, or whose output is
/// looked for anywhere but the put directory of its job.
#[tokio::test]
async fn a_vm_action_is_a_vm_job_and_its_output_is_read_from_its_put_directory() {
    let rig = rig(Some(booked())).await;
    let mut caller = rig.submit(1);
    let job = rig.first_job(1).await;
    let spec = &job.spec;
    assert_eq!(spec.runtime(), Runtime::Vm);
    assert_eq!(
        spec.vm,
        Some(VmSpec {
            image: GUEST.to_owned(),
            outputs: Vec::new(),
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
    let [put] = spec.mounts.as_slice() else {
        panic!("not one mount: {:?}", spec.mounts);
    };
    assert_eq!(put.target, OUT_TARGET);
    let Some(mount::Source::HostPath(dir)) = &put.source else {
        panic!("not a host path: {put:?}");
    };

    rig.host_finishes(job.id(), HOST, 0);
    assert!(matches!(caller.done().await, Finished::Ran(_)));
    let [read] = rig.ingest.keys_read().try_into().expect("one output read");
    assert_eq!(*dir, format!("/mnt/ts/put/{read}"));
}

/// Asserts what a VM action ends with while the job service refuses a VM job that carries layers
/// (as it does today, answering INVALID_ARGUMENT `field: spec.layers` without details): the job
/// kbf sends is the VM job with the action tree as its layer, it is sent once and not again, no
/// job is made, and the caller is answered INVALID_ARGUMENT with exactly
/// "the job service refused the job as written (INVALID_ARGUMENT)". Catches a refused VM job
/// sent again for ever, answered as the farm's fault, or sent as a container job that would run.
#[tokio::test]
async fn a_vm_job_the_service_refuses_for_its_layers_ends_invalid_argument() {
    let rig = rig(Some(booked())).await;
    rig.fake.inject_on(
        "SubmitJob",
        Fault::Status {
            code: Code::InvalidArgument,
            message: "field: spec.layers".to_owned(),
        },
    );
    let mut caller = rig.submit(1);
    let Finished::Failed(status) = caller.done().await else {
        panic!("not refused");
    };
    assert_eq!(Code::from_i32(status.code), Code::InvalidArgument);
    assert_eq!(
        status.message,
        "the job service refused the job as written (INVALID_ARGUMENT)"
    );
    let [sent] = submits(&rig.fake.calls()).try_into().expect("one submit");
    assert_eq!(sent.runtime(), Runtime::Vm);
    assert!(!sent.layers.is_empty(), "{:?}", sent.layers);
    assert!(rig.jobs().is_empty());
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
