//! The job of a run whose action books a VM (`kbf-lease=vm`): its tree and put directory as
//! mounts, no layer, and its pack as its one output.

use std::sync::Arc;
use std::time::Duration;

use js_proto::v1::{
    JobSpec, Mount, MountMode, MountPropagation, Needs, ProviderSource, Runtime, VmSpec, mount,
};
use kbf_front::{DecodedAction, Lease, VmLease};
use kbf_proto::reapi::Digest;
use kbf_proto::reapi::platform::Property;

use super::tests::{Harness, RUN, built_class};
use super::{Booking, FRONTEND_LABEL, INSTANCE_LABEL, Prepared, Preparer, Settled, prepare};
use crate::executor::mac::mac_argv;
use crate::executor::traits::InputsError;
use crate::executor::{
    ActionFacts, DEFAULT_MAC_OS_VERSION, InputTree, Inputs, MacOptions, MacPool, RunId, System,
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
            arch: None,
            vm: self.vm.clone(),
            fuse_device: false,
            size_class: built_class(),
        })
    }

    async fn tree(&self, _: RunId) -> Result<String, InputsError> {
        Ok(tree_list())
    }
}

/// The action every run here runs.
fn action() -> Digest {
    Digest {
        hash: "cd".repeat(32),
        size_bytes: 3,
    }
}

/// Prepares the job of [`RUN`] over `harness`, with `inputs` in place of its own.
async fn prepared(harness: &Harness, inputs: Booked) -> Result<Prepared, Settled> {
    let inputs: Arc<dyn Inputs> = Arc::new(inputs);
    let action = action();
    let ctx = Preparer {
        inputs: &inputs,
        ..harness.preparer()
    };
    let sent = kbf_front::ActionLabel::default();
    prepare(&ctx, RUN, (&action, None, &sent), Booking::Share).await
}

/// The put root of [`Harness`].
const PUT: &str = "/mnt/ts/put";

/// The key of the tree list [`Booked`] answers for every run.
fn tree_list() -> String {
    "ef".repeat(32)
}

/// Inputs of a Linux action that books `vm`, or none.
fn linux(vm: Option<VmLease>) -> Booked {
    Booked {
        system: System::Linux,
        vm,
    }
}

/// Asserts that a VM action's job has no image and no layer; runs the task tool of its tree,
/// `/work/.kbf-tree/.kbf-tools/kbf-task`, with the Mac job's flags (the inputs copied out of
/// `.kbf-tree`, `pack` written into `.kbf-out`, both below the guest's `/work`); has exactly two
/// mounts, the action tree from tierstore's provider (the key of its tree list), read-only and
/// not `no_exec`, at `/work/.kbf-tree`, and the run's put directory, read-write and `no_exec`, at
/// `/work/.kbf-out`; names `/work/.kbf-out/pack` as its one output; and runs in a VM of its
/// guest image with the booked CPUs and memory, no size class and no history key. Everything else
/// (the constraints, the network, the wall limit, the retry policy, the put directory) is the
/// container action's job's. Catches a VM job that still carries the tree as a layer (refused by
/// the job service), loses its tree or its put directory, cannot run its program from a
/// `no_exec` tree, or names no output, so that nothing comes back out of the guest.
#[tokio::test(start_paused = true)]
async fn a_vm_job_mounts_its_tree_and_put_directory_and_names_its_pack_as_its_output() {
    let harness = Harness::new();
    let container = prepared(&harness, linux(None)).await.expect("prepared");
    let vm = prepared(&harness, linux(Some(booked("4", "8"))))
        .await
        .expect("prepared");
    assert_eq!(container.spec.runtime(), Runtime::Unspecified);
    assert_eq!(container.spec.vm, None);
    assert_eq!(container.spec.labels["size-class"], "root.pkg.t.cc.build");
    assert_eq!(container.spec.layers.len(), 1);

    assert_eq!(vm.spec.image, "");
    assert!(vm.spec.layers.is_empty(), "{:?}", vm.spec.layers);
    assert_eq!(vm.spec.command, "/work/.kbf-tree/.kbf-tools/kbf-task");
    assert_eq!(
        vm.spec.args,
        mac_argv(&action(), RUN, Duration::from_secs(20))
    );
    assert_eq!(
        vm.spec.mounts,
        vec![
            Mount {
                source: Some(mount::Source::Provider(ProviderSource {
                    provider: "tierstore".to_owned(),
                    r#ref: tree_list(),
                })),
                target: "/work/.kbf-tree".to_owned(),
                mode: MountMode::ReadOnly.into(),
                sub_path: String::new(),
                no_exec: false,
                propagation: MountPropagation::Private.into(),
            },
            Mount {
                source: Some(mount::Source::HostPath(format!("{PUT}/{}", vm.key))),
                target: "/work/.kbf-out".to_owned(),
                mode: MountMode::ReadWrite.into(),
                sub_path: String::new(),
                no_exec: true,
                propagation: MountPropagation::Private.into(),
            },
        ]
    );
    assert_eq!(vm.spec.runtime(), Runtime::Vm);
    assert_eq!(
        vm.spec.vm,
        Some(VmSpec {
            image: GUEST.to_owned(),
            outputs: vec!["/work/.kbf-out/pack".to_owned()],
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
        [FRONTEND_LABEL, INSTANCE_LABEL, "kbf-time-limit"]
    );
    assert_eq!(vm.spec.history_key, "");
    let as_container = JobSpec {
        command: container.spec.command.clone(),
        args: container.spec.args.clone(),
        layers: container.spec.layers.clone(),
        mounts: container.spec.mounts.clone(),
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

/// Asserts that a VM job's tree is always the provider's mount of its tree list, and its form
/// the provider's, on an executor configured for host directories of manifests
/// (`--executor-input-tree manifests`), where a container action's job gets the host directory
/// as its layer. Catches a VM job given a directory of manifests, which no guest can read as a
/// tree, or a mint asked for a form the job does not mount.
#[tokio::test(start_paused = true)]
async fn a_vm_jobs_tree_is_its_tree_list_whatever_the_executor_input_tree() {
    let mut harness = Harness::new();
    harness.cfg.input_tree = InputTree::Manifests;
    let container = prepared(&harness, linux(None)).await.expect("prepared");
    let vm = prepared(&harness, linux(Some(booked("1", "1"))))
        .await
        .expect("prepared");
    assert_eq!(container.form, InputTree::Manifests);
    let roots = harness.cfg.task_out.as_ref().expect("roots");
    assert_eq!(container.spec.layers, vec![roots.layer(&tree_list())]);

    assert_eq!(vm.form, InputTree::Provider);
    assert!(vm.spec.layers.is_empty(), "{:?}", vm.spec.layers);
    let tree = vm.spec.mounts.first().expect("the tree's mount");
    assert_eq!(
        tree.source,
        Some(mount::Source::Provider(ProviderSource {
            provider: "tierstore".to_owned(),
            r#ref: tree_list(),
        }))
    );
}

/// Asserts that a VM action on an executor given no roots for its put directories is refused as
/// the caller's, by exact message, as a container action is. Catches a VM job sent with no put
/// directory, whose output would have nowhere to go.
#[tokio::test(start_paused = true)]
async fn a_vm_action_with_no_put_roots_is_refused() {
    let mut harness = Harness::new();
    harness.cfg.task_out = None;
    let refused = prepared(&harness, linux(Some(booked("1", "1"))))
        .await
        .err()
        .expect("refused");
    assert_eq!(
        refused,
        Settled::Invalid(
            "a Linux action commits into a put directory: give --task-out-root".to_owned()
        )
    );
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
