//! The job of a run whose action books a VM (`kbf-lease=vm`).

use std::sync::Arc;
use std::time::Duration;

use js_proto::v1::{JobSpec, Needs, Runtime, VmSpec};
use kbf_front::{DecodedAction, Lease, VmLease};
use kbf_proto::reapi::Digest;
use kbf_proto::reapi::platform::Property;

use super::tests::{Harness, RUN, built_class};
use super::{Booking, FRONTEND_LABEL, INSTANCE_LABEL, Prepared, Preparer, Settled, prepare};
use crate::executor::traits::InputsError;
use crate::executor::{
    ActionFacts, DEFAULT_MAC_OS_VERSION, Inputs, MacOptions, MacPool, RunId, System,
};

const GUEST: &str =
    "blackbox@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

/// The VM a platform of `kbf-lease=vm`, [`GUEST`], `cpus` CPUs and `mem_gib` GiB books.
fn booked(cpus: &str, mem_gib: &str) -> VmLease {
    let platform: Vec<Property> = [
        ("kbf-lease", "vm"),
        ("vm.image", GUEST),
        ("kbf-book-cpus", cpus),
        ("kbf-book-mem-gib", mem_gib),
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

/// Inputs of an action of `system` that books `vm`, or none.
struct Booked {
    system: System,
    vm: Option<VmLease>,
}

#[tonic::async_trait]
impl Inputs for Booked {
    async fn action(
        &self,
        _: &Digest,
        _decoded: Option<&DecodedAction>,
    ) -> Result<ActionFacts, InputsError> {
        Ok(ActionFacts {
            image: format!("registry.test/app@sha256:{}", "ab".repeat(32)),
            timeout: Some(Duration::from_secs(20)),
            system: self.system.clone(),
            vm: self.vm.clone(),
            size_class: built_class(),
        })
    }

    async fn tree(&self, _: RunId) -> Result<String, InputsError> {
        Ok("ef".repeat(32))
    }
}

/// Prepares the job of [`RUN`] over `harness`, with `inputs` in place of its own.
async fn prepared(harness: &Harness, inputs: Booked) -> Result<Prepared, Settled> {
    let inputs: Arc<dyn Inputs> = Arc::new(inputs);
    let action = Digest {
        hash: "cd".repeat(32),
        size_bytes: 3,
    };
    let ctx = Preparer {
        inputs: &inputs,
        ..harness.preparer()
    };
    let sent = kbf_front::ActionLabel::default();
    prepare(&ctx, RUN, (&action, None, &sent), Booking::Share).await
}

/// Asserts that a VM action's job is the container action's put-directory job with only these
/// changed: `runtime` vm, `vm` its guest image with no output, its needs the booked CPUs and
/// memory, and no size class or history key; and that the container action's job names no
/// runtime and no VM. The tree, the program, its flags, the put directory, the constraints, the
/// network and the key are the same. Catches a VM job that loses the action's inputs or its put
/// directory, a VM sized from a class's history, and a container job that gains a runtime.
#[tokio::test(start_paused = true)]
async fn a_vm_job_is_the_put_dir_job_in_a_vm_of_the_booked_size() {
    let harness = Harness::new();
    let linux = |vm| Booked {
        system: System::Linux,
        vm,
    };
    let container = prepared(&harness, linux(None)).await.expect("prepared");
    let vm = prepared(&harness, linux(Some(booked("4", "8"))))
        .await
        .expect("prepared");
    assert_eq!(container.spec.runtime(), Runtime::Unspecified);
    assert_eq!(container.spec.vm, None);
    assert_eq!(container.spec.labels["size-class"], "root.pkg.t.cc.build");

    assert_eq!(vm.spec.runtime(), Runtime::Vm);
    assert_eq!(
        vm.spec.vm,
        Some(VmSpec {
            image: GUEST.to_owned(),
            outputs: Vec::new(),
        })
    );
    assert_eq!(
        vm.spec.needs,
        Some(Needs {
            cpu_millis: 4000,
            memory_bytes: 8 << 30,
            ..Needs::default()
        })
    );
    assert_eq!(
        vm.spec.labels.keys().collect::<Vec<_>>(),
        [FRONTEND_LABEL, INSTANCE_LABEL]
    );
    assert_eq!(vm.spec.history_key, "");
    let as_container = JobSpec {
        runtime: container.spec.runtime,
        vm: None,
        needs: container.spec.needs.clone(),
        labels: container.spec.labels.clone(),
        history_key: container.spec.history_key.clone(),
        ..vm.spec.clone()
    };
    assert_eq!(as_container, container.spec);
    assert_eq!(vm.key, container.key);
}

/// Asserts that a Mac action that books a VM is refused as the caller's, by exact message,
/// whether or not the executor has Macs. Catches a VM booked on a Mac, which reports no guest
/// image, so its job would wait for a host that never comes.
#[tokio::test(start_paused = true)]
async fn a_mac_action_cannot_book_a_vm() {
    let mut harness = Harness::new();
    let mac = || Booked {
        system: System::Macos {
            os_version: None,
            options: MacOptions::default(),
        },
        vm: Some(booked("1", "1")),
    };
    for macs in [false, true] {
        harness.cfg.mac = macs.then(|| MacPool {
            bundle: format!("kbf-task@sha256:{}", "9a".repeat(32)),
            os_version: DEFAULT_MAC_OS_VERSION,
            roots: None,
        });
        let refused = prepared(&harness, mac()).await.err().expect("refused");
        assert_eq!(
            refused,
            Settled::Invalid(
                "a kbf-lease=vm action runs in a Linux VM of the job service: it cannot ask for \
                 a Mac"
                    .to_owned()
            ),
            "macs: {macs}"
        );
    }
}
