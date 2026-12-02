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
use std::time::Duration;

use bytes::Bytes;
use kbf_auth::Authorizers;
use kbf_front::{ExecutionService, PackSettings, Packs};
use kbf_objstore::{ObjectKey, ObjectStore as _};
use kbf_pack::{PackKeys, WriterKind};
use kbf_pack_index::PackIndex as _;
use kbf_proto::google::rpc::{self, PreconditionFailure};
use kbf_proto::reapi::action_cache_client::ActionCacheClient;
use kbf_proto::reapi::execution_server::Execution as _;
use kbf_proto::reapi::{ActionResult, ExecuteRequest, GetActionResultRequest, OutputFile};
use kbf_types::Digest;
use prost::Message as _;
use tonic::{Code, Status};

use crate::cas::{item, missing, read, update};
use crate::empty_blob::{Queue, proto};
use crate::execute_walk::action_tree;
use crate::rig::{Rig, SMALL, blob_of};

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

/// The blobs Executes were refused MISSING for, by kind, as the scrape renders them: the
/// Action, Command, Directory and file counts in that order.
fn refused_kinds(rig: &Rig) -> [u64; 4] {
    let text = rig.backend.render_metrics();
    ["action", "command", "directory", "file"].map(|kind| {
        let prefix = format!("kbf_execute_missing_blobs_total{{kind=\"{kind}\"}} ");
        let line = text.lines().find_map(|l| l.strip_prefix(&prefix));
        line.expect("rendered").parse().expect("a count")
    })
}

/// The value of the pack family `name`, as the scrape renders it.
fn pack_family(rig: &Rig, name: &str) -> u64 {
    let mut text = String::new();
    Packs::render_metrics_of(Some(rig.stored.packs()), &mut text);
    let prefix = format!("{name} ");
    let line = text.lines().find_map(|l| l.strip_prefix(&prefix));
    line.expect("rendered").parse().expect("a value")
}

/// The code GetActionResult of `action` is answered with: OK for a hit.
async fn looked_up(rig: &Rig, action: &Digest) -> Code {
    let asked = GetActionResultRequest {
        action_digest: Some(proto(action)),
        ..GetActionResultRequest::default()
    };
    let got = ActionCacheClient::new(rig.front.clone())
        .get_action_result(asked)
        .await;
    got.map_or_else(|status| status.code(), |_| Code::Ok)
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
    assert_eq!(refused_kinds(&rig), [0, 1, 1, 0]);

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
    assert_eq!(refused_kinds(&rig), [1, 0, 0, 0]);

    upload(&rig, &blobs[..1]).await;
    let taken = refused(&service, &action).await;
    assert!(taken.is_empty(), "the Execute was refused for {taken:?}");
}

/// Catches an Execute that names only some of the blobs it cannot have once their pack is
/// forgotten (a client that uploads what it is told would be refused again for the next one): a
/// Directory (`sub`) and a file (`top`) of the input tree share a pack that the index forgot.
/// The Execute is refused naming both, the Directory first, and counted under each kind;
/// FindMissingBlobs names both.
#[tokio::test]
async fn an_execute_names_every_blob_of_a_forgotten_pack_it_needs() {
    let rig = Rig::new().await;
    let (blobs, action) = action_tree("forgotten");
    // `action_tree` gives the Action, its Command, the root, `sub`, and the files `top` and
    // `inner`; `sub` and `top` go in one pack.
    let packs = other_frontend(&rig);
    each_alone(&packs, &blobs[..3]).await;
    let (sub, top) = (blobs[3].clone(), blobs[4].clone());
    packs
        .put(vec![sub.clone(), top.clone()])
        .await
        .expect("stored");
    each_alone(&packs, &blobs[5..]).await;
    let key = rig
        .index
        .where_is(&[sub.0])
        .remove(0)
        .expect("indexed")
        .pack_key;
    rig.wait(Duration::from_secs(1));
    rig.index
        .forget_pack(&key, Duration::ZERO)
        .expect("forgotten");
    let service = service(&rig);

    let named = refused(&service, &action).await;
    let reported = missing(&rig, &[sub.0, top.0]).await.expect("asked");

    assert_eq!(named, [subject(&sub.0), subject(&top.0)]);
    assert_eq!(refused_kinds(&rig), [0, 0, 1, 1]);
    assert_eq!(reported, [sub.0, top.0]);
}

/// Catches a blob reported missing for good once a read found its pack without its bytes, when
/// the store merely could not give them for a while (a volume server restarting): the read is
/// NOT_FOUND, the blob is marked unreadable (counted, and in the gauge) and FindMissingBlobs
/// names it, in the order asked beside a blob nobody uploaded and before a held one it does not
/// name, counting only the marked one as answered for its mark; asked only for blobs that are
/// not marked while it is, FindMissingBlobs names only the blob nobody uploaded and counts
/// nothing for a mark; the next read, the store giving the bytes again, serves it, the mark goes
/// and FindMissingBlobs names only the blob nobody uploaded.
#[tokio::test]
async fn a_blob_marked_unreadable_is_held_again_once_a_read_serves_it() {
    let rig = Rig::new().await;
    let blob = blob_of(b"a blob the store gives again after a restart");
    let kept = blob_of(b"a blob the store gives throughout");
    let (never, _) = blob_of(b"a blob nobody uploaded");
    each_alone(&other_frontend(&rig), &[blob.clone(), kept.clone()]).await;
    let asked = [never, blob.0, kept.0];

    rig.store.lose_reads(1);
    let refused = read(&rig, &[blob.0]).await.expect("read");
    let listed = missing(&rig, &asked).await.expect("asked");
    let others = missing(&rig, &[never, kept.0]).await.expect("asked");
    let marks = pack_family(&rig, "kbf_pack_unreadable_blobs");
    let served = read(&rig, &[blob.0]).await.expect("read");
    let held = missing(&rig, &asked).await.expect("asked");

    assert_eq!(refused[0].0, Code::NotFound as i32);
    assert_eq!(listed, [never, blob.0]);
    assert_eq!(others, [never]);
    assert_eq!(marks, 1);
    assert_eq!(
        pack_family(&rig, "kbf_pack_read_unreadable_marked_total"),
        1
    );
    assert_eq!(
        pack_family(&rig, "kbf_pack_find_missing_unreadable_total"),
        1
    );
    assert_eq!(served[0], (Code::Ok as i32, blob.1.to_vec()));
    assert_eq!(held, [never]);
    assert_eq!(pack_family(&rig, "kbf_pack_unreadable_blobs"), 0);
}

/// Catches an upload of a blob marked unreadable answered OK while it stored nothing: the index
/// fails the lookup of the blob's row, so the upload is UNAVAILABLE and the blob stays missing
/// for FindMissingBlobs; the next upload drops the row (counted), stores the blob in a pack of
/// its own and the read serves it.
#[tokio::test]
async fn an_upload_of_an_unreadable_blob_the_index_fails_is_refused_and_the_next_one_stores_it() {
    let rig = Rig::new().await;
    let blob = blob_of(b"a blob whose re-upload meets a failing index");
    each_alone(&other_frontend(&rig), std::slice::from_ref(&blob)).await;
    lose(&rig, &blob.0).await;
    let lost = rig
        .index
        .where_is(&[blob.0])
        .remove(0)
        .expect("indexed")
        .pack_key;
    read(&rig, &[blob.0]).await.expect("read");

    rig.index.fail_locate(1);
    let items = vec![item(&blob.0, &blob.1)];
    let refused = update(&rig, items).await.expect("answered");
    let still = missing(&rig, &[blob.0]).await.expect("asked");
    upload(&rig, std::slice::from_ref(&blob)).await;
    let held = missing(&rig, &[blob.0]).await.expect("asked");
    let served = read(&rig, &[blob.0]).await.expect("read");

    assert_eq!(refused, [Code::Unavailable as i32]);
    assert_eq!(still, [blob.0]);
    assert!(held.is_empty(), "{held:?}");
    assert_eq!(served[0], (Code::Ok as i32, blob.1.to_vec()));
    let row = rig.index.where_is(&[blob.0]).remove(0).expect("indexed");
    assert_ne!(row.pack_key, lost);
    assert_eq!(
        pack_family(&rig, "kbf_pack_unreadable_rows_dropped_total"),
        1
    );
}

/// Catches an upload of a blob marked unreadable that fails, or drops a row it should not, when
/// the blob's row is gone already (another frontend's guard had the index forget the pack): the
/// upload stores the blob, nothing is dropped, and the read serves it.
#[tokio::test]
async fn an_upload_of_an_unreadable_blob_whose_row_is_gone_stores_it() {
    let rig = Rig::new().await;
    let blob = blob_of(b"a blob whose pack another frontend had forgotten");
    each_alone(&other_frontend(&rig), std::slice::from_ref(&blob)).await;
    lose(&rig, &blob.0).await;
    let key = rig
        .index
        .where_is(&[blob.0])
        .remove(0)
        .expect("indexed")
        .pack_key;
    read(&rig, &[blob.0]).await.expect("read");
    rig.wait(Duration::from_secs(1));
    rig.index
        .forget_pack(&key, Duration::ZERO)
        .expect("forgotten");

    upload(&rig, std::slice::from_ref(&blob)).await;
    let served = read(&rig, &[blob.0]).await.expect("read");

    assert_eq!(served[0], (Code::Ok as i32, blob.1.to_vec()));
    assert_eq!(
        pack_family(&rig, "kbf_pack_unreadable_rows_dropped_total"),
        0
    );
    assert_eq!(pack_family(&rig, "kbf_pack_unreadable_blobs"), 0);
}

/// Catches an action-cache entry served while it names an output no read can serve: a client
/// that trusts a hit's outputs (Buck2 does, for hours) builds on them, and the next action is
/// refused MISSING for one while the entry keeps being served, so rerunning the producer never
/// happens. The producer's entry names one output, the consumer's input root, whose pack is gone.
/// Before anything read the pack, the entry is a hit (nothing can know yet); the consumer's
/// Execute is refused naming the output; from then on the entry is a miss (the client runs the
/// producer again) and FindMissingBlobs names the output; once the output is stored again, the
/// entry is a hit and the consumer's Execute is taken.
#[tokio::test]
async fn an_entry_naming_an_output_an_execute_could_not_read_is_a_miss() {
    let rig = Rig::new().await;
    let (blobs, consumer) = action_tree("built on a cached output");
    each_alone(&other_frontend(&rig), &blobs).await;
    // The root (`blobs[2]`) is the producer's one output.
    let output = blobs[2].clone();
    let (producer, _) = blob_of(b"the producer of the consumer's input root");
    let result = ActionResult {
        output_files: vec![OutputFile {
            path: "out".to_owned(),
            digest: Some(proto(&output.0)),
            ..OutputFile::default()
        }],
        ..ActionResult::default()
    };
    rig.stored
        .put_action_result(&producer, &result)
        .await
        .expect("written");
    lose(&rig, &output.0).await;
    let service = service(&rig);

    let believed = looked_up(&rig, &producer).await;
    let named = refused(&service, &consumer).await;
    let after = looked_up(&rig, &producer).await;
    let reported = missing(&rig, &[output.0]).await.expect("asked");

    assert_eq!(believed, Code::Ok, "nothing read the pack yet");
    assert_eq!(named, [subject(&output.0)]);
    assert_eq!(after, Code::NotFound);
    assert_eq!(reported, [output.0]);

    upload(&rig, std::slice::from_ref(&output)).await;
    assert_eq!(looked_up(&rig, &producer).await, Code::Ok);
    let taken = refused(&service, &consumer).await;
    assert!(taken.is_empty(), "the Execute was refused for {taken:?}");
}
