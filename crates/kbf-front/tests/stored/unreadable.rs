//! A blob whose index row names a pack the store answers "not found" for: a store whose
//! volume server restarts, or one that lost the object. FindMissingBlobs and an Execute must
//! not disagree about such a blob for longer than one read: once a read has found its bytes
//! gone, FindMissingBlobs reports it missing, so a client uploads it again, and the upload is
//! stored and served. The blobs are uploaded through another frontend's packs over the same
//! store and index (as before a frontend restarts), so this frontend's Execute reads every
//! Directory instead of taking it from what its own uploads taught it.
//!
//! Every test says the behaviour it asserts.

use std::sync::Arc;

use bytes::Bytes;
use kbf_auth::Authorizers;
use kbf_front::{ExecutionService, PackSettings, Packs};
use kbf_objstore::{ObjectKey, ObjectStore as _};
use kbf_pack::{PackKeys, WriterKind};
use kbf_proto::google::rpc::{self, PreconditionFailure};
use kbf_proto::reapi::ExecuteRequest;
use kbf_proto::reapi::execution_server::Execution as _;
use kbf_types::Digest;
use prost::Message as _;
use tonic::{Code, Status};

use crate::cas::{item, missing, update};
use crate::empty_blob::{Queue, proto};
use crate::execute_walk::action_tree;
use crate::rig::{Rig, SMALL};

/// Packs of another frontend over the rig's store and index.
fn other_frontend(rig: &Rig) -> Packs {
    let settings = PackSettings {
        max_blob_bytes: SMALL,
        ..PackSettings::default()
    };
    let keys = PackKeys::new(WriterKind::Frontend, "fe2", "boot1").expect("keys");
    Packs::new(Arc::clone(&rig.store), rig.index.clone(), keys, settings)
        .expect("the other frontend's packs")
}

/// Stores each of `blobs` through `packs` in a pack of its own.
async fn each_alone(packs: &Packs, blobs: &[(Digest, Bytes)]) {
    for blob in blobs {
        packs.put(vec![blob.clone()]).await.expect("stored");
    }
}

/// Uploads `blobs` through the rig's frontend, as a client does.
async fn upload(rig: &Rig, blobs: &[(Digest, Bytes)]) {
    let items = blobs.iter().map(|(d, b)| item(d, b)).collect();
    let codes = update(rig, items).await.expect("uploaded");
    assert!(codes.iter().all(|c| *c == Code::Ok as i32), "{codes:?}");
}

/// Deletes from the store the pack the index places `digest` in; the index is not told.
async fn lose(rig: &Rig, digest: &Digest) {
    let at = rig.index.where_is(&[*digest]).remove(0).expect("indexed");
    let key = ObjectKey::new(&at.pack_key).expect("a key");
    rig.store.delete(&key).await.expect("deleted");
}

/// An Execution service over the rig's backend whose dispatch queues what it is given.
fn service(rig: &Rig) -> ExecutionService<Queue> {
    let (_, closing) = kbf_front::closing();
    ExecutionService::with_authorizers(
        rig.backend.clone(),
        Arc::new(Queue::default()),
        closing,
        Arc::new(Authorizers::allow_all()),
    )
}

/// The `MISSING` subjects an Execute of `action` is refused for, in the order named; none when
/// the Execute was taken. Any other answer fails the test.
async fn refused(service: &ExecutionService<Queue>, action: &Digest) -> Vec<String> {
    let request = ExecuteRequest {
        instance_name: "main".to_owned(),
        action_digest: Some(proto(action)),
        ..ExecuteRequest::default()
    };
    match service.execute(tonic::Request::new(request)).await {
        Ok(_) => Vec::new(),
        Err(status) => missing_subjects(&status),
    }
}

/// The `MISSING` subjects of a FAILED_PRECONDITION, in order.
fn missing_subjects(status: &Status) -> Vec<String> {
    assert_eq!(status.code(), Code::FailedPrecondition, "{status:?}");
    let details = rpc::Status::decode(status.details()).expect("details decode");
    let [any] = details.details.as_slice() else {
        panic!("one detail expected: {details:?}");
    };
    PreconditionFailure::decode(any.value.as_slice())
        .expect("a PreconditionFailure")
        .violations
        .into_iter()
        .map(|v| {
            assert_eq!(v.r#type, "MISSING");
            v.subject
        })
        .collect()
}

/// The subject a `MISSING` violation names `digest` by.
fn subject(digest: &Digest) -> String {
    format!("blobs/{}/{}", digest.hash_hex(), digest.size_bytes)
}

/// Catches FindMissingBlobs answering "held" for blobs an Execute was just refused MISSING for:
/// a client then uploads nothing, and every Execute of the action is refused again until the
/// index forgets the pack, ten minutes or more later. The Command and the input root of an
/// action are in packs the store no longer has. FindMissingBlobs asked before anything read
/// them says held (nothing has looked at the packs yet); the Execute is refused naming both;
/// FindMissingBlobs then names both, and nothing else; once a client uploads the two again,
/// FindMissingBlobs names nothing and the Execute is taken.
#[tokio::test]
async fn blobs_an_execute_could_not_read_are_missing_until_uploaded_again() {
    let rig = Rig::new().await;
    let (blobs, action) = action_tree("unreadable");
    each_alone(&other_frontend(&rig), &blobs).await;
    // `action_tree` gives the Action, its Command, the root, `sub`, and the two files.
    let (command, root) = (blobs[1].clone(), blobs[2].clone());
    lose(&rig, &command.0).await;
    lose(&rig, &root.0).await;
    let all: Vec<Digest> = blobs.iter().map(|(d, _)| *d).collect();
    let service = service(&rig);

    let before = missing(&rig, &all).await.expect("asked");
    let named = refused(&service, &action).await;
    let after = missing(&rig, &all).await.expect("asked");

    assert!(before.is_empty(), "nothing read the packs yet: {before:?}");
    assert_eq!(named, [subject(&command.0), subject(&root.0)]);
    assert_eq!(after, [command.0, root.0]);

    upload(&rig, &[command, root]).await;
    let held = missing(&rig, &all).await.expect("asked");
    let taken = refused(&service, &action).await;
    assert!(held.is_empty(), "{held:?}");
    assert!(taken.is_empty(), "the Execute was refused for {taken:?}");
}

/// Catches an Action an Execute could not read left "held" for FindMissingBlobs: the Action's
/// pack is gone; the Execute is refused naming the Action alone (nothing else can be read
/// without it); FindMissingBlobs then names the Action; once a client uploads it again the
/// Execute is taken.
#[tokio::test]
async fn an_action_an_execute_could_not_read_is_missing_until_uploaded_again() {
    let rig = Rig::new().await;
    let (blobs, action) = action_tree("unreadable action");
    each_alone(&other_frontend(&rig), &blobs).await;
    lose(&rig, &action).await;
    let service = service(&rig);

    let named = refused(&service, &action).await;
    let after = missing(&rig, &[action]).await.expect("asked");

    assert_eq!(named, [subject(&action)]);
    assert_eq!(after, [action]);

    upload(&rig, &blobs[..1]).await;
    let taken = refused(&service, &action).await;
    assert!(taken.is_empty(), "the Execute was refused for {taken:?}");
}
