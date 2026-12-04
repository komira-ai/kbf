//! K4, the drain: a frontend that is stopped writes every answer it owes before it exits, and
//! a stop that cuts the drain short (a second SIGTERM, `--shutdown-timeout-secs`) answers the
//! calls still open UNAVAILABLE, which a client makes again, never leaving them to the exit, as
//! a rolling update once cut a client's BatchReadBlobs.
//!
//! The calls are made by a client that speaks HTTP/2 itself and reads slowly (`slow`), as a
//! client far away or busy does.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use kbf_proto::google::bytestream::{ReadRequest, ReadResponse, WriteRequest};
use kbf_proto::google::longrunning::Operation;
use kbf_proto::reapi::execution_stage::Value as Stage;
use kbf_proto::reapi::{
    BatchReadBlobsRequest, BatchReadBlobsResponse, BatchUpdateBlobsRequest,
    ExecuteOperationMetadata, batch_update_blobs_request,
};
use prost::Message as _;
use tonic::{Code, Streaming};

use crate::fail::{Ctx as _, Outcome, check, check_eq};
use crate::reapi::{self, Blob, pattern};
use crate::rig::{HOST, Rig, Running, Setup};
use crate::slow;
use crate::store::Store;
use crate::wait::{PROMPT, until};

/// The size of each large answer: more than the frontend's connection and the sockets between
/// it and the client hold at once, so while the client is held the frontend still has part of
/// each answer to write.
const LARGE: usize = 8 << 20;

/// The last bytes of the connection the client reads slowly: many times what a frontend that
/// exits once it has handed over the last frame of its answers takes to exit, so such a frontend
/// is caught with part of an answer unwritten.
const SLOW_TAIL: usize = 2 << 20;

/// What the frontend answers a call the drain ends.
const CLOSED: &str = "the server is shutting down; this call was not finished, make it again";

/// The next update on `stream`, within the hang guard.
async fn next(stream: &mut Streaming<Operation>) -> Outcome<Operation> {
    tokio::time::timeout(PROMPT, stream.message())
        .await
        .ctx("an update of the operation in time")?
        .ctx("an update of the operation")?
        .ctx("the operation's stream ended")
}

/// The stage `op` reports.
fn stage(op: &Operation) -> Outcome<i32> {
    let any = op.metadata.as_ref().ctx("an update with no metadata")?;
    let metadata = ExecuteOperationMetadata::decode(any.value.as_slice());
    Ok(metadata.ctx("the update's metadata")?.stage)
}

/// Uploads and executes an action running `argv`, and runs its job on the host: the stream is
/// read up to its EXECUTING update.
async fn run_on_host(rig: &Rig, running: &Running, argv: &str) -> Outcome<Streaming<Operation>> {
    let built = reapi::action(argv, vec![Blob::raw(argv.as_bytes().to_vec())]);
    running.client.upload(&built.blobs).await?;
    let executed = running.client.execute(&built.action).await?;
    let mut stream = reapi::taken(executed, "the Execute of the job the drain waits for")?;
    let job = rig.job(0).await?;
    run(rig, &job)?;
    until(PROMPT, "the operation's EXECUTING update", async || {
        let op = next(&mut stream).await?;
        Ok((stage(&op)? == Stage::Executing as i32).then_some(()))
    })
    .await?;
    Ok(stream)
}

/// Places the job `job` on the host and runs it.
fn run(rig: &Rig, job: &str) -> Outcome {
    let placed = rig.jobs.place(job, HOST);
    let started = rig.jobs.starting(job);
    let ran = rig.jobs.run(job);
    check_eq(
        &(placed, started, ran),
        &(true, true, true),
        &format!("job {job} placed, starting, running"),
    )
}

/// Waits until the drain reports the phase `draining`, from which new calls are refused.
async fn draining(running: &Running) -> Outcome<serde_json::Value> {
    until(PROMPT, "the drain's phase `draining`", async || {
        let answer = running.get("/v1/frontend/drain").await?;
        check_eq(
            &answer.status,
            &200,
            &format!("GET /v1/frontend/drain: {}", answer.text()),
        )?;
        let drain: serde_json::Value =
            serde_json::from_slice(&answer.body).ctx("the drain's JSON")?;
        Ok((drain["phase"] == "draining").then_some(drain))
    })
    .await
}

/// The value of the gauge `name` on the frontend's `/metrics` page.
async fn gauge(running: &Running, name: &str) -> Outcome<u64> {
    let page = running.get("/metrics").await?.text();
    let prefix = format!("{name} ");
    page.lines()
        .find_map(|line| {
            line.strip_prefix(&prefix)
                .and_then(|v| v.trim().parse().ok())
        })
        .ctx(&format!("no gauge {name} on the metrics page"))
}

/// Opens an upload whose request does not end: a `BatchUpdateBlobs` with its message sent and
/// a ByteStream write with its first chunk sent. The frontend counts both as open calls.
async fn open_uploads(
    send: &h2::client::SendRequest<bytes::Bytes>,
) -> Outcome<
    Vec<(
        &'static str,
        h2::client::ResponseFuture,
        h2::SendStream<bytes::Bytes>,
    )>,
> {
    let blob = Blob::raw(pattern(64 << 10, 3));
    let batch = BatchUpdateBlobsRequest {
        instance_name: "main".to_owned(),
        requests: vec![batch_update_blobs_request::Request {
            digest: Some(blob.digest.clone()),
            data: blob.data.clone(),
            ..Default::default()
        }],
        ..Default::default()
    };
    let (batch_answer, batch_rest) = slow::open(send, slow::BATCH_UPDATE, &batch, false).await?;
    let write = WriteRequest {
        resource_name: format!("uploads/u/{}", blob.name()),
        data: blob.data[..1024].to_vec(),
        ..Default::default()
    };
    let (write_answer, write_rest) = slow::open(send, slow::WRITE, &write, false).await?;
    Ok(vec![
        ("BatchUpdateBlobs", batch_answer, batch_rest),
        ("ByteStream Write", write_answer, write_rest),
    ])
}

/// Each upload is answered UNAVAILABLE with the drain's message, in headers alone.
async fn closed(
    uploads: Vec<(
        &'static str,
        h2::client::ResponseFuture,
        h2::SendStream<bytes::Bytes>,
    )>,
) -> Outcome {
    for (what, answer, _rest) in uploads {
        let head = slow::head(answer, what).await?;
        let (code, message) = slow::status_of(&head);
        check_eq(
            &(code.as_str(), message.as_str()),
            &("14", CLOSED),
            &format!("{what}: the answer's grpc-status and grpc-message"),
        )?;
    }
    Ok(())
}

/// Asserts what a frontend that is stopped owes the calls it took: a large `BatchReadBlobs` and
/// a large ByteStream read, made by a client that then stops reading, and an Execute stream whose
/// job runs. SIGTERM comes while all three are in flight. The job then ends (lost by its host
/// three times) and the Execute stream gets the done operation that says so, UNAVAILABLE; the
/// process has not exited with the reads still being written. The client then reads on, the end
/// slowly, and each answer comes to its end, every byte of the blob and an OK status; the
/// frontend then exits 0 by itself.
///
/// Catches a frontend that exits once the last frame of each answer has been handed to its
/// connection, which still holds bytes of it for the client, so the answer breaks off.
pub(super) async fn owed_answers(setup: &Setup) -> Outcome {
    let rig = Rig::new(setup, "drain-owed-answers", Store::fake(false).await?, 0).await?;
    let mut running = rig.start(&[]).await?;
    let batch = Blob::raw(pattern(LARGE, 1));
    let streamed = Blob::raw(pattern(LARGE, 2));
    running.client.upload(std::slice::from_ref(&batch)).await?;
    running
        .client
        .upload(std::slice::from_ref(&streamed))
        .await?;
    let mut executed = run_on_host(&rig, &running, "answered beside two reads").await?;

    let held = Arc::new(AtomicBool::new(false));
    let send = slow::client(running.at.reapi, &held, 2 * LARGE - SLOW_TAIL).await?;
    let read_batch = BatchReadBlobsRequest {
        instance_name: "main".to_owned(),
        digests: vec![batch.digest.clone()],
        ..Default::default()
    };
    let batch_answer = slow::call(&send, slow::BATCH_READ, &read_batch).await?;
    let read = ReadRequest {
        resource_name: streamed.name(),
        ..Default::default()
    };
    let read_answer = slow::call(&send, slow::READ, &read).await?;
    held.store(true, Ordering::SeqCst);

    running.frontend.terminate()?;
    draining(&running).await?;
    for attempt in 0..3 {
        let job = rig.job(attempt).await?;
        check(rig.jobs.lose(&job), format!("attempt {attempt} lost"))?;
        if attempt < 2 {
            run(&rig, &rig.job(attempt + 1).await?)?;
        }
    }
    let last = until(PROMPT, "the done operation", async || {
        let op = next(&mut executed).await?;
        Ok(op.done.then_some(op))
    })
    .await?;
    let code = reapi::response(&last)?.status.map(|s| s.code);
    check_eq(
        &code,
        &Some(Code::Unavailable as i32),
        "the done operation's status",
    )?;
    check_eq(
        &running.frontend.exit()?,
        &None,
        "the exit with two answers being written",
    )?;

    held.store(false, Ordering::SeqCst);
    let reading_batch = tokio::spawn(slow::read_to_end(batch_answer, "BatchReadBlobs"));
    let reading_stream = tokio::spawn(slow::read_to_end(read_answer, "ByteStream Read"));
    let (messages, status) = reading_batch.await.ctx("the read's task")??;
    check_eq(&status.as_str(), &"0", "BatchReadBlobs: the status")?;
    check_eq(&messages.len(), &1, "BatchReadBlobs: the messages")?;
    let answer = BatchReadBlobsResponse::decode(messages[0].clone()).ctx("BatchReadBlobs")?;
    let blobs: Vec<(Option<&kbf_proto::reapi::Digest>, i32, bool)> = answer
        .responses
        .iter()
        .map(|r| {
            (
                r.digest.as_ref(),
                r.status.as_ref().map_or(0, |s| s.code),
                r.data == batch.data,
            )
        })
        .collect();
    check_eq(
        &blobs,
        &vec![(Some(&batch.digest), 0, true)],
        "BatchReadBlobs: the blob",
    )?;
    let (messages, status) = reading_stream.await.ctx("the read's task")??;
    check_eq(&status.as_str(), &"0", "ByteStream Read: the status")?;
    let mut data = Vec::with_capacity(LARGE);
    for message in messages {
        data.extend(ReadResponse::decode(message).ctx("a ReadResponse")?.data);
    }
    check(
        data == streamed.data,
        "ByteStream Read: not the blob's bytes",
    )?;
    let exit = running.frontend.exited(PROMPT).await?;
    check(exit.success(), format!("the frontend exited {exit}"))
}

/// Asserts that when the operator's bound runs out (`--shutdown-timeout-secs=1` after SIGTERM),
/// the calls whose handlers are still at work, two uploads whose requests have not all come, are
/// answered UNAVAILABLE with the drain's message, in headers alone, and the frontend exits 0.
///
/// Catches a frontend whose hard stop leaves the calls it finds to the exit, which closes their
/// connection: the client sees a cancelled call, which it does not make again.
pub(super) async fn bound(setup: &Setup) -> Outcome {
    let rig = Rig::new(setup, "drain-bound", Store::fake(false).await?, 0).await?;
    let mut running = rig.start(&["--shutdown-timeout-secs=1"]).await?;
    let held = Arc::new(AtomicBool::new(false));
    let send = slow::client(running.at.reapi, &held, usize::MAX).await?;
    let uploads = open_uploads(&send).await?;
    until(PROMPT, "both uploads counted open", async || {
        Ok((gauge(&running, "kbf_front_open_calls").await? >= 2).then_some(()))
    })
    .await?;
    running.frontend.terminate()?;
    closed(uploads).await?;
    let exit = running.frontend.exited(PROMPT).await?;
    check(exit.success(), format!("the frontend exited {exit}"))
}

/// Asserts that a second SIGTERM ends a drain that waits for an Execute stream and two open
/// uploads (with no `--shutdown-timeout-secs`, nothing else would): the first SIGTERM drains and
/// keeps them (the drain status names one open execution); the second ends the Execute stream
/// UNAVAILABLE and answers both uploads UNAVAILABLE with the drain's message, and the process
/// exits 0.
///
/// Catches a second SIGTERM that is swallowed, and one that ends the process with the calls
/// left to the exit (cancelled, which a client does not make again).
pub(super) async fn second_sigterm(setup: &Setup) -> Outcome {
    let rig = Rig::new(setup, "drain-second-sigterm", Store::fake(false).await?, 0).await?;
    let mut running = rig.start(&[]).await?;
    let mut executed = run_on_host(&rig, &running, "ended by a second signal").await?;
    let held = Arc::new(AtomicBool::new(false));
    let send = slow::client(running.at.reapi, &held, usize::MAX).await?;
    let uploads = open_uploads(&send).await?;
    running.frontend.terminate()?;
    let drain = draining(&running).await?;
    check_eq(
        &drain["open_executions"],
        &serde_json::json!(1),
        &format!("the drain status {drain}"),
    )?;
    running.frontend.terminate()?;
    let ended = tokio::time::timeout(PROMPT, executed.message())
        .await
        .ctx("the end of the Execute stream after the second signal")?;
    let code = ended.map(drop).map_err(|s| s.code());
    check_eq(
        &code,
        &Err(Code::Unavailable),
        "the end of the Execute stream",
    )?;
    closed(uploads).await?;
    let exit = running.frontend.exited(PROMPT).await?;
    check(exit.success(), format!("the frontend exited {exit}"))
}
