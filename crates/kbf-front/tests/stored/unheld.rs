//! What a frontend with no storage node does when the blobs an action needs are not in the CAS:
//! an action-cache entry whose outputs are not all held is a miss, so the Execute runs the
//! action instead of handing the client a result it cannot fetch, and the miss is counted
//! (`kbf_pack_action_hits_unheld_total`); an Execute whose own blobs (the Action, its Command, its
//! input tree) are not held is refused FAILED_PRECONDITION, and the refusal is counted
//! (`kbf_execute_missing_inputs_total`).
//!
//! Every test says the behaviour it asserts.

use std::sync::Arc;

use bytes::Bytes;
use kbf_auth::Authorizers;
use kbf_front::{ExecutionService, Packs};
use kbf_pack_index::PackIndex as _;
use kbf_pack_index::action::ActionStore as _;
use kbf_proto::reapi::action_cache_client::ActionCacheClient;
use kbf_proto::reapi::execution_server::Execution as _;
use kbf_proto::reapi::{
    Action, ActionResult, Command, ExecuteRequest, GetActionResultRequest, OutputDirectory,
    OutputFile, Platform, platform,
};
use kbf_types::Digest;
use prost::Message as _;
use tonic::{Code, Status};

use crate::cas::{item, update};
use crate::empty_blob::{Queue, proto};
use crate::execute_walk::action_tree;
use crate::rig::{Rig, blob_len, blob_of, index_form};

/// The result a client gets for `action`.
pub async fn get(rig: &Rig, action: &Digest) -> Result<ActionResult, Status> {
    let got = ActionCacheClient::new(rig.front.clone())
        .get_action_result(GetActionResultRequest {
            action_digest: Some(proto(action)),
            ..GetActionResultRequest::default()
        })
        .await?;
    Ok(got.into_inner())
}

/// A result whose one output file is `output`.
pub fn names(output: &Digest) -> ActionResult {
    ActionResult {
        output_files: vec![OutputFile {
            path: "out".to_owned(),
            digest: Some(proto(output)),
            ..OutputFile::default()
        }],
        ..ActionResult::default()
    }
}

/// Uploads every blob of `blobs` as a client does.
pub async fn upload(rig: &Rig, blobs: &[(Digest, Bytes)]) {
    let items = blobs.iter().map(|(d, b)| item(d, b)).collect();
    update(rig, items).await.expect("uploaded");
}

/// An Execution service over the rig's backend whose dispatch queues what it is given, and that
/// queue.
pub fn service(rig: &Rig) -> (ExecutionService<Queue>, Arc<Queue>) {
    let (_, closing) = kbf_front::closing();
    let queue = Arc::new(Queue::default());
    let service = ExecutionService::with_authorizers(
        rig.backend.clone(),
        Arc::clone(&queue),
        closing,
        Arc::new(Authorizers::allow_all()),
    );
    (service, queue)
}

/// The code an Execute of `action` is answered with: OK once its stream is open.
pub async fn execute(service: &ExecutionService<Queue>, action: &Digest) -> Code {
    let request = ExecuteRequest {
        instance_name: "main".to_owned(),
        action_digest: Some(proto(action)),
        ..ExecuteRequest::default()
    };
    match service.execute(tonic::Request::new(request)).await {
        Ok(_) => Code::Ok,
        Err(status) => status.code(),
    }
}

/// The packs' counter of hits answered as a miss, as the scrape shows it.
fn unheld_in_scrape(packs: &Packs) -> Option<String> {
    let mut text = String::new();
    packs.metrics().render(&mut text);
    text.lines()
        .find(|l| l.starts_with("kbf_pack_action_hits_unheld_total "))
        .map(str::to_owned)
}

/// Catches an Execute answered from an action-cache entry whose output is no longer held (the
/// client would be told to fetch a blob no one has, and the next action that takes it as an
/// input is refused for it), and such a miss left uncounted: while the output is held, the
/// Execute is answered from the cache and nothing is queued; once the index forgets the output,
/// the Execute runs the action (one submission) and GetActionResult is NOT_FOUND, each counted
/// once in `kbf_pack_action_hits_unheld_total`. A lookup of an action with no entry, an Execute
/// that skips the lookup, and the served hit are not counted.
#[tokio::test]
async fn an_execute_whose_cached_output_is_not_held_runs_the_action_and_is_counted() {
    let rig = Rig::new().await;
    let (blobs, action) = action_tree("cached");
    let output = blob_len(100, 11);
    upload(&rig, &blobs).await;
    upload(&rig, std::slice::from_ref(&output)).await;
    rig.stored
        .put_action_result(&action, &names(&output.0))
        .await
        .expect("written");
    let (service, queue) = service(&rig);
    let submitted = || queue.submitted.lock().expect("lock").len();
    let counted = || rig.stored.packs().metrics().action_hits_unheld.get();
    let (never, _) = blob_of(b"an action with no entry");

    let cached = execute(&service, &action).await;
    let cold = get(&rig, &never).await.expect_err("no entry").code();
    assert_eq!((cached, submitted(), counted()), (Code::Ok, 0, 0));
    assert_eq!(cold, Code::NotFound);
    assert_eq!(counted(), 0, "an action with no entry is not counted");

    let location = rig.index.where_is(&[output.0]).remove(0).expect("recorded");
    rig.index
        .drop_location(&index_form(&output.0), &location.pack_key)
        .expect("dropped");
    let ran = execute(&service, &action).await;
    assert_eq!((ran, submitted(), counted()), (Code::Ok, 1, 1));
    let looked = get(&rig, &action).await.expect_err("a miss").code();
    assert_eq!((looked, counted()), (Code::NotFound, 2));
    let skipping = ExecuteRequest {
        instance_name: "main".to_owned(),
        action_digest: Some(proto(&action)),
        skip_cache_lookup: true,
        ..ExecuteRequest::default()
    };
    let skipped = service.execute(tonic::Request::new(skipping)).await;
    assert!(
        skipped.is_ok(),
        "the Execute that skips the cache was refused"
    );
    assert_eq!((submitted(), counted()), (2, 2));
    assert_eq!(
        unheld_in_scrape(rig.stored.packs()).as_deref(),
        Some("kbf_pack_action_hits_unheld_total 2")
    );
}

/// Catches an entry served, or failed, when an output tree it names cannot be followed: a row
/// whose tree blob nobody uploaded, and a row whose tree blob is held but is not a Tree, are
/// each NOT_FOUND (a miss, so the client runs the action) and counted once; neither is an error
/// the client would fail its build on.
#[tokio::test]
async fn an_entry_whose_output_tree_is_absent_or_not_a_tree_is_a_counted_miss() {
    let rig = Rig::new().await;
    let (absent_tree, _) = blob_of(b"a tree nobody uploaded");
    let not_a_tree = blob_of(b"not a Tree message at all");
    upload(&rig, std::slice::from_ref(&not_a_tree)).await;
    let row = |tree: &Digest| {
        ActionResult {
            output_directories: vec![OutputDirectory {
                path: "dir".to_owned(),
                tree_digest: Some(proto(tree)),
                ..OutputDirectory::default()
            }],
            ..ActionResult::default()
        }
        .encode_to_vec()
    };
    let (absent_action, _) = blob_of(b"an action whose tree is absent");
    let (garbled_action, _) = blob_of(b"an action whose tree is not a tree");
    rig.index
        .put_action(&index_form(&absent_action), &row(&absent_tree), &[])
        .expect("put");
    rig.index
        .put_action(&index_form(&garbled_action), &row(&not_a_tree.0), &[])
        .expect("put");
    let counted = || rig.stored.packs().metrics().action_hits_unheld.get();

    let absent = get(&rig, &absent_action).await.expect_err("absent tree");
    assert_eq!((absent.code(), counted()), (Code::NotFound, 1));
    let garbled = get(&rig, &garbled_action).await.expect_err("garbled tree");
    assert_eq!((garbled.code(), counted()), (Code::NotFound, 2));
}

/// Catches an Execute refused for blobs that are not in the CAS without being counted, or
/// counted for another refusal or for an Execute that was taken: an Execute of an Action nobody
/// uploaded, and one of an Action whose input file was never uploaded, are each
/// FAILED_PRECONDITION and counted once in `kbf_execute_missing_inputs_total`; an Execute whose
/// platform is refused (INVALID_ARGUMENT) and one whose every blob is held (queued) are not.
#[tokio::test]
async fn an_execute_refused_for_blobs_not_in_the_cas_is_counted_once_per_call() {
    let rig = Rig::new().await;
    let (whole, whole_action) = action_tree("whole");
    upload(&rig, &whole).await;
    let (partial, partial_action) = action_tree("partial");
    // The last blob of the tree is the file under `sub`: everything else is uploaded.
    upload(&rig, &partial[..partial.len() - 1]).await;
    let (nobody, _) = blob_of(b"an action nobody uploaded");
    let command = blob_of(
        &Command {
            arguments: vec!["true".to_owned()],
            ..Command::default()
        }
        .encode_to_vec(),
    );
    let refused_platform = blob_of(
        &Action {
            command_digest: Some(proto(&command.0)),
            input_root_digest: Some(proto(&whole[2].0)),
            platform: Some(Platform {
                properties: vec![platform::Property {
                    name: "kbf-lease".to_owned(),
                    value: "no such lease".to_owned(),
                }],
            }),
            ..Action::default()
        }
        .encode_to_vec(),
    );
    upload(&rig, &[command, refused_platform.clone()]).await;
    let (service, queue) = service(&rig);
    let counted = || rig.backend.metrics().execute_missing_inputs.get();

    assert_eq!(
        (execute(&service, &nobody).await, counted()),
        (Code::FailedPrecondition, 1)
    );
    assert_eq!(
        (execute(&service, &partial_action).await, counted()),
        (Code::FailedPrecondition, 2)
    );
    assert_eq!(
        (execute(&service, &refused_platform.0).await, counted()),
        (Code::InvalidArgument, 2)
    );
    assert_eq!(
        (execute(&service, &whole_action).await, counted()),
        (Code::Ok, 2)
    );
    assert_eq!(queue.submitted.lock().expect("lock").len(), 1);
    let text = rig.backend.render_metrics();
    assert!(
        text.lines()
            .any(|l| l == "kbf_execute_missing_inputs_total 2"),
        "{text}"
    );
}
