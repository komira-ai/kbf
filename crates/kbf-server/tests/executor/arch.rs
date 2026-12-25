//! An action that names an architecture, sent as a client sends it: an Execute of the frontend's
//! own service, over the executor the flags build (`--executor-arch` left at its default,
//! x86_64), the frontend's own reading of the action, the job service and the action cache.
//!
//! The farm of these tests has one host, an x86_64 one. An action of another architecture is
//! refused to its client and leaves nothing behind it: no job, and no result under its key, which
//! a later build of that architecture would be answered with.

use std::sync::Arc;

use futures::StreamExt as _;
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
use crate::wiring::{Wired, put_dir_of, wire};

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
