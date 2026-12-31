//! An action that names an architecture, sent as a client sends it: an Execute of the frontend's
//! own service, over the executor the flags build (`--executor-arch` left at its default,
//! x86_64), the frontend's own reading of the action, the job service and the action cache.
//!
//! The farm of most of these tests has one host, an x86_64 one. An action of another
//! architecture is refused to its client and leaves nothing behind it: no job, and no result
//! under its key, which a later build of that architecture would be answered with. A frontend
//! given `--executor-arm64-base-image` serves arm64 Linux actions too: on a farm with an arm64
//! host such an action is a job of that host, its tree written over the arm64 base tree, and on
//! a farm with none the job service refuses its job at submit, `no-capable-host`.

use std::sync::Arc;

use futures::StreamExt as _;
use js_proto::v1::{ExecMode, JobSpec, layer};
use kbf_auth::Authorizers;
use kbf_front::{Closer, ExecutionService, closing};
use kbf_proto::google::longrunning::operation;
use kbf_proto::reapi::execution_server::Execution as _;
use kbf_proto::reapi::platform::Property;
use kbf_proto::reapi::{Action, Command, Directory, ExecuteRequest, ExecuteResponse, Platform};
use kbf_server::executor::Executor;
use kbf_types::Digest;
use prost::Message as _;
use tonic::{Code, Request};

use crate::rig::PROMPT;
use crate::wiring::{IMAGE, Wired, put_dir_of, wire};

/// Where an action's platform is sent: in the Action, or in the Command (a client of before
/// REAPI 2.2).
#[derive(Clone, Copy, Debug)]
enum In {
    Action,
    Command,
}

/// Every value of `ISA` and `Arch` that names arm64 (`docs/design/capabilities.md`, "The names
/// build tools send"): its three names, and each ISA level of it.
const ARM64: [&str; 8] = [
    "arm-a64",
    "arm64",
    "aarch64",
    "armv8.0-a",
    "armv8.1-a",
    "armv8.2-a",
    "armv8.3-a",
    "armv8.4-a",
];

/// The frontend's Execution service over `wired`'s executor and CAS. The closer must be kept: it
/// is what would end the streams.
fn service(wired: &Wired) -> (ExecutionService<Executor>, Closer) {
    let (closer, closing) = closing();
    let service = ExecutionService::with_authorizers(
        wired.backend.clone(),
        Arc::clone(&wired.executor),
        closing,
        Arc::new(Authorizers::allow_all()),
    );
    (service, closer)
}

/// Stores an action of no input whose platform, sent `within`, is a Linux host and `property`.
#[allow(deprecated)] // The Command's platform, which older clients send.
async fn action_of(wired: &Wired, property: (&str, &str), within: In) -> Digest {
    let properties = [("OSFamily", "Linux"), property].map(|(name, value)| Property {
        name: name.to_owned(),
        value: value.to_owned(),
    });
    let platform = Some(Platform {
        properties: properties.to_vec(),
    });
    let (in_action, in_command) = match within {
        In::Action => (platform, None),
        In::Command => (None, platform),
    };
    let command = wired
        .store(&Command {
            arguments: vec!["uname".to_owned(), "-m".to_owned()],
            platform: in_command,
            ..Command::default()
        })
        .await;
    let root = wired.store(&Directory::default()).await;
    wired
        .store(&Action {
            command_digest: Some(wire(&command)),
            input_root_digest: Some(wire(&root)),
            platform: in_action,
            ..Action::default()
        })
        .await
}

/// What the client of an Execute of `action` is answered once its operation is done.
async fn execute(service: &ExecutionService<Executor>, action: &Digest) -> ExecuteResponse {
    let answered = async {
        let request = Request::new(ExecuteRequest {
            instance_name: "main".to_owned(),
            action_digest: Some(wire(action)),
            ..ExecuteRequest::default()
        });
        let mut operations = service.execute(request).await.expect("taken").into_inner();
        loop {
            let next = operations.next().await.expect("open until it is done");
            if let Some(operation::Result::Response(done)) = next.expect("an operation").result {
                return ExecuteResponse::decode(done.value.as_slice()).expect("a response");
            }
        }
    };
    tokio::time::timeout(PROMPT, answered)
        .await
        .expect("answered")
}

/// Asserts that a Linux action that names arm64, by `ISA` or by `Arch`, in any of the words kbf
/// reads as arm64, in the Action's platform or the Command's, is refused to its client by a farm
/// of x86_64 hosts: `INVALID_ARGUMENT`, no capable worker, with the reason in full and no result.
/// And that nothing is left of it: the job service was given no job, no put directory was minted,
/// and the action cache holds no result under its key.
/// Catches an arm64 action run on an x86_64 host, whose x86_64 output every later arm64 build
/// would be served from the cache.
#[tokio::test]
async fn an_arm64_action_is_refused_to_its_client_and_no_result_is_cached_under_its_key() {
    let wired = Wired::start().await;
    let (service, _closer) = service(&wired);
    for name in ["ISA", "Arch"] {
        for value in ARM64 {
            for within in [In::Action, In::Command] {
                let case = format!("{name}={value} in the {within:?}");
                let action = action_of(&wired, (name, value), within).await;
                let answer = execute(&service, &action).await;
                let status = answer.status.expect("a status");
                assert_eq!(
                    (Code::from_i32(status.code), status.message.as_str()),
                    (
                        Code::InvalidArgument,
                        "no capable worker: the action's platform asks for an arm64 host, and \
                         this executor runs its Linux actions on x86_64 hosts only \
                         (--executor-arch)"
                    ),
                    "{case}"
                );
                assert_eq!(answer.result, None, "{case}");
                let cached = wired.node.action_result(&action).await.expect("read");
                assert_eq!(cached, None, "{case}");
            }
        }
    }
    assert_eq!(wired.fake.jobs(), []);
    assert_eq!(wired.minted(), []);
}

/// Asserts that an action that names the hosts' own architecture (`ISA=x86-64`) runs on the same
/// farm: one job, whose result the client is given and the action cache holds under the action's
/// key, so that the next Execute of it is answered from the cache with no other job.
/// Catches a refusal of what the hosts can run, and shows that the cache these tests read is the
/// one a run's result is written to.
#[tokio::test]
async fn an_action_of_the_hosts_architecture_runs_and_its_result_is_cached_under_its_key() {
    let wired = Wired::start().await;
    let (service, _closer) = service(&wired);
    let action = action_of(&wired, ("ISA", "x86-64"), In::Action).await;

    let host = async {
        let (job, spec) = wired.submitted().await;
        let (lease, minted_for, _) = wired.minted()[0].clone();
        assert_eq!(minted_for, action);
        wired
            .runs(&job, (&lease, action), &put_dir_of(&spec), 0)
            .await;
    };
    let (ran, ()) = tokio::join!(execute(&service, &action), host);
    assert_eq!(ran.status.expect("a status").code, Code::Ok as i32);
    assert!(!ran.cached_result);
    let result = ran.result.expect("a result");

    let cached = wired.node.action_result(&action).await.expect("read");
    assert_eq!(cached.map(|(_, cached)| cached), Some(result.clone()));
    let again = execute(&service, &action).await;
    assert!(again.cached_result);
    assert_eq!(again.result, Some(result));
    assert_eq!(wired.fake.jobs().len(), 1);
}

/// The action tree `spec`'s one layer names: the last part of its host directory.
fn tree_of(spec: &JobSpec) -> String {
    let source = spec.layers.first().and_then(|l| l.source.clone());
    let Some(layer::Source::HostPath(path)) = source else {
        panic!("no host directory as the layer: {:?}", spec.layers);
    };
    path.rsplit('/').next().expect("a last part").to_owned()
}

/// A farm of an x86_64 host and an arm64 one, under a frontend that serves arm64 too.
const BOTH: [(&str, &str); 2] = [("host-1", "x86_64"), ("host-2", "arm64")];

/// Asserts that a frontend given `--executor-arm64-base-image`, over a farm of an x86_64 host and
/// an arm64 one, runs a Linux action that names arm64 as a job that asks for an arm64 Linux host
/// in a container, whose tree is written over the arm64 base tree (its root holds the arm64
/// base's entry and not the base's); that the client gets its result, the action cache holds it
/// under the action's key, and that the same command named for x86_64 is another action, with
/// another digest, under whose key nothing is cached.
/// Catches an arm64 action placed on the x86_64 hosts or written over the x86_64 base tree (whose
/// task tool and files are of the other architecture), and an arm64 result served to an x86_64
/// build of the same command from the cache.
#[tokio::test]
async fn an_arm64_action_runs_on_an_arm64_host_over_the_arm64_base_cached_under_its_own_key() {
    let wired = Wired::start_with(true, &BOTH).await;
    let (service, _closer) = service(&wired);
    let arm64 = action_of(&wired, ("ISA", "arm-a64"), In::Action).await;
    let x86_64 = action_of(&wired, ("ISA", "x86-64"), In::Action).await;
    assert_ne!(
        arm64, x86_64,
        "the architecture is part of the action's digest"
    );

    let host = async {
        let (job, spec) = wired.submitted().await;
        let wants = spec.constraints.clone().expect("constraints");
        assert_eq!(
            (wants.os.as_str(), wants.arch.as_str(), wants.exec()),
            ("linux", "arm64", ExecMode::Container)
        );
        let root = wired.manifest(&tree_of(&spec)).await;
        assert!(root.contains("usr/lib"), "{root}");
        assert!(!root.contains("usr/bin"), "{root}");
        let (lease, minted_for, _) = wired.minted()[0].clone();
        assert_eq!(minted_for, arm64);
        let dir = put_dir_of(&spec);
        wired
            .runs_on("host-2", &job, (&lease, arm64), &dir, 0)
            .await;
    };
    let (ran, ()) = tokio::join!(execute(&service, &arm64), host);
    assert_eq!(ran.status.expect("a status").code, Code::Ok as i32);
    let result = ran.result.expect("a result");

    let cached = wired.node.action_result(&arm64).await.expect("read");
    assert_eq!(cached.map(|(_, cached)| cached), Some(result));
    let other = wired.node.action_result(&x86_64).await.expect("read");
    assert_eq!(other, None);
    assert_eq!(wired.fake.jobs().len(), 1);
}

/// Asserts that a frontend that serves arm64 too runs a Linux action that names x86_64, and one
/// that names no architecture (only the base image), as before: a job that asks for an x86_64 Linux
/// host, its tree written over the base tree (its root holds the base's entry and not the arm64
/// base's). Catches the arm64 setting moving the x86_64 or unnamed actions to arm64 hosts or to the
/// arm64 base tree.
#[tokio::test]
async fn an_x86_64_or_unnamed_action_of_a_frontend_that_serves_arm64_runs_as_before() {
    for property in [("ISA", "x86-64"), ("container-image", IMAGE)] {
        let wired = Wired::start_with(true, &BOTH).await;
        let (service, _closer) = service(&wired);
        let action = action_of(&wired, property, In::Action).await;
        let host = async {
            let (job, spec) = wired.submitted().await;
            let wants = spec.constraints.clone().expect("constraints");
            assert_eq!(
                (wants.os.as_str(), wants.arch.as_str()),
                ("linux", "x86_64")
            );
            let root = wired.manifest(&tree_of(&spec)).await;
            assert!(root.contains("usr/bin"), "{property:?}: {root}");
            assert!(!root.contains("usr/lib"), "{property:?}: {root}");
            let (lease, _, _) = wired.minted()[0].clone();
            let dir = put_dir_of(&spec);
            wired.runs(&job, (&lease, action), &dir, 0).await;
        };
        let (ran, ()) = tokio::join!(execute(&service, &action), host);
        assert_eq!(
            ran.status.expect("a status").code,
            Code::Ok as i32,
            "{property:?}"
        );
    }
}

/// Asserts that a frontend that serves arm64, over a farm with no arm64 host, has an arm64
/// action refused at once by name: the job service refuses its job at submit (`no-capable-host`,
/// which no host could ever satisfy, so it is never queued), the client gets `INVALID_ARGUMENT`
/// with that reason in full and no result, no job is left, and nothing is cached under its key.
/// Catches an arm64 action waiting for a host no pool has, or run on the x86_64 host.
#[tokio::test]
async fn an_arm64_action_on_a_farm_with_no_arm64_host_is_refused_by_name_and_nothing_is_cached() {
    let wired = Wired::start_with(true, &[("host-1", "x86_64")]).await;
    let (service, _closer) = service(&wired);
    let action = action_of(&wired, ("Arch", "aarch64"), In::Command).await;

    let answer = execute(&service, &action).await;

    let status = answer.status.expect("a status");
    assert_eq!(
        (Code::from_i32(status.code), status.message.as_str()),
        (
            Code::InvalidArgument,
            "the job service refused the job: no-capable-host"
        )
    );
    assert_eq!(answer.result, None);
    assert_eq!(wired.node.action_result(&action).await.expect("read"), None);
    assert_eq!(wired.fake.jobs(), []);
}
