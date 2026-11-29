//! The CI run token an Execute carries in `x-ci-oidc-token`, as the mounted Execution handler
//! hands it to the dispatcher with the action (`Submission::run_token`), unchecked: the executor
//! verifies it and classes the build's jobs by it. No other header names a class.

mod common;

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use common::{Blob, Farm};
use kbf_front::{Dispatch, RUN_TOKEN_HEADER, RunToken, Stage, Submission, Ticket};
use kbf_proto::reapi::{Action, Command, Directory, ExecuteRequest};
use tokio::sync::watch;
use tonic::Status;
use tonic::metadata::{MetadataMap, MetadataValue};

/// A hang guard only: nothing here is timed.
const HANG: Duration = Duration::from_secs(10);

/// A dispatcher that keeps the run token of every action submitted to it and leaves each
/// operation executing.
#[derive(Default)]
struct Tokens {
    sent: Mutex<Vec<Option<RunToken>>>,
    stages: Mutex<Vec<watch::Sender<Stage>>>,
}

impl Tokens {
    fn sent(&self) -> Vec<Option<RunToken>> {
        self.sent
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl Dispatch for Tokens {
    fn submit(&self, submission: Submission) -> Result<Ticket, Status> {
        self.sent
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(submission.run_token);
        let (stage, watched) = watch::channel(Stage::Executing);
        let mut stages = self.stages.lock().unwrap_or_else(PoisonError::into_inner);
        let name = format!("operations/{}", stages.len());
        stages.push(stage);
        Ok(Ticket {
            name,
            instance: submission.key.instance,
            action: submission.key.action,
            stage: watched,
        })
    }

    fn wait(&self, _name: &str) -> Option<Ticket> {
        None
    }

    fn cancel(&self, _name: &str) -> bool {
        false
    }
}

/// An action running `argv` on an empty input tree, its blobs uploaded to `farm`.
async fn action(farm: &Farm, argv: &str) -> Blob {
    let root = Blob::of(&Directory::default());
    let command = Blob::of(&Command {
        arguments: vec![argv.to_owned()],
        ..Default::default()
    });
    let action = Blob::of(&Action {
        command_digest: Some(command.proto.clone()),
        input_root_digest: Some(root.proto.clone()),
        ..Default::default()
    });
    farm.upload(&[&root, &command, &action]).await;
    action
}

/// Sends an Execute of `action` with `metadata` and reads its first operation, which comes
/// once the action was submitted.
async fn execute(farm: &Farm, action: &Blob, metadata: MetadataMap) {
    let mut request = tonic::Request::new(ExecuteRequest {
        action_digest: Some(action.proto.clone()),
        skip_cache_lookup: true,
        ..Default::default()
    });
    *request.metadata_mut() = metadata;
    let mut ops = farm
        .exec()
        .execute(request)
        .await
        .expect("Execute")
        .into_inner();
    let first = tokio::time::timeout(HANG, ops.message())
        .await
        .expect("an answer in time")
        .expect("a healthy stream");
    assert!(first.is_some(), "a first operation");
}

/// Metadata of the given headers.
fn headers(pairs: &[(&'static str, &str)]) -> MetadataMap {
    let mut metadata = MetadataMap::new();
    for (name, value) in pairs {
        let value = MetadataValue::try_from(*value).expect("a header value");
        metadata.append(*name, value);
    }
    metadata
}

/// Asserts that an Execute carrying a run token hands exactly that token to the dispatcher, and
/// that one carrying none (even one whose build asks for a class by a header of its own, as a
/// pull request's workflow can write) hands none. Catches the token lost between the header and
/// the executor, which would class every build's jobs as the default.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_run_token_an_execute_carries_reaches_the_dispatcher_and_nothing_else_does() {
    let dispatch = Arc::new(Tokens::default());
    let farm = Farm::with_execution(Arc::clone(&dispatch)).await;
    let tokened = action(&farm, "tokened").await;
    let asking = action(&farm, "asking").await;
    execute(&farm, &tokened, headers(&[(RUN_TOKEN_HEADER, "aa.bb.cc")])).await;
    execute(
        &farm,
        &asking,
        headers(&[("farm-qos", "release"), ("x-job-class", "release")]),
    )
    .await;
    assert_eq!(dispatch.sent(), vec![Some(RunToken::new("aa.bb.cc")), None]);
}
