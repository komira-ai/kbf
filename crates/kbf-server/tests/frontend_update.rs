//! An update of a frontend over a state store while a build runs across it, as a rolling update
//! with a load balancer in front runs it: the new frontend starts beside the old one over the
//! same database, job service and pack store; the old one is given its stop signal; and the
//! client, which plays Buck2, sends its later calls to the new one on a connection of its own,
//! as the load balancer gives a new connection to the frontend that is ready. Buck2 keeps an
//! Execute stream open for the whole of its action and never re-attaches one that breaks
//! (`docs/api.md`, the drain), so every action of the build must end on the stream it
//! began on, whichever frontend that is, and the old frontend must stand down only once the
//! last of its streams has ended.
//!
//! Each frontend is started as a start is (`start_frontend`), so it runs the real drain sequence
//! and the real executor; the waits of the drain are ended by hand and followed by its phases
//! ([`kbf_server::Drain::phases`]), never by the clock. The tests need a Postgres server and fail
//! without one: `KBF_TEST_POSTGRES_URL` names a server they may create and drop databases on.

mod support;

#[path = "frontend_update/rig.rs"]
mod rig;

use std::time::Duration;

use kbf_proto::google::longrunning::Operation;
use kbf_proto::reapi::content_addressable_storage_client::ContentAddressableStorageClient;
use kbf_proto::reapi::execution_stage::Value as ExecStage;
use kbf_proto::reapi::{BatchUpdateBlobsRequest, batch_update_blobs_request};
use kbf_server::drain::Phase;
use rig::{Farm, Front};
use support::{Client, Job, done, response, stage};
use tonic::Streaming;

/// Reads `ops` until the update that says the action is executing.
async fn executing(ops: &mut Streaming<Operation>) {
    loop {
        let op = tokio::time::timeout(support::PROMPT, ops.message())
            .await
            .expect("an update in time")
            .expect("a healthy stream")
            .expect("an update before the end");
        if stage(&op) == ExecStage::Executing as i32 {
            return;
        }
    }
}

/// Asserts that `ops` ends with the done operation of an action that ran and exited 0, on the
/// stream it began on.
async fn succeeds(ops: &mut Streaming<Operation>, what: &str) {
    let op = done(ops).await;
    let answer = response(&op);
    let status = answer.status.unwrap_or_default();
    assert_eq!(status.code, 0, "{what}: {status:?}");
    assert_eq!(
        answer.result.expect("a result").exit_code,
        0,
        "{what}: the action's exit code"
    );
}

/// Gives the old frontend its stop signal and ends its load balancer wait: from then on its
/// listeners take no new connection, each connection it has is sent GOAWAY once it has had no
/// call open for a moment, and it waits for its streams.
async fn update(old: &mut Front) {
    old.signal();
    old.reaches(Phase::LbWait).await;
    old.drain.end_lb_wait();
    old.reaches(Phase::Draining).await;
}

/// Asserts that a build whose actions run across an update all succeed, each on the stream it
/// began on: three actions running as jobs on the old frontend when it is stopped, and one the
/// build sends after, to the new frontend. The old frontend stays up, `draining`, while any of
/// its streams is open (checked after each but the last of its jobs ends), and stands down and
/// stops serving only once the last has ended. No action is run twice.
///
/// Catches an update that fails a running build: a drain that stands down, or ends streams,
/// while an action of the old frontend still runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_action_of_a_build_running_across_an_update_succeeds() {
    let farm = Farm::start("build").await;
    let mut old = farm.front("front-old");
    let client = old.client().await;
    let before: Vec<Job> = (0..3)
        .map(|i| Job::new(&format!("run before the update {i}"), &[]))
        .collect();
    let mut streams = Vec::new();
    for job in &before {
        client.upload(&job.blobs()).await;
        let mut ops = client.execute(&job.action).await;
        let id = farm.job_of(&job.action).await;
        farm.runs(&id);
        executing(&mut ops).await;
        streams.push((job, id, ops));
    }

    let new = farm.front("front-new");
    update(&mut old).await;
    // The build's next action goes to the new frontend, on a connection of its own.
    let after = Job::new("run after the update", &[]);
    let moved = new.client().await;
    moved.upload(&after.blobs()).await;
    let mut late = moved.execute(&after.action).await;
    let late_id = farm.job_of(&after.action).await;
    farm.runs(&late_id);
    executing(&mut late).await;

    let last = streams.len() - 1;
    for (n, (job, id, ops)) in streams.iter_mut().enumerate() {
        assert_eq!(
            old.drain.phase(),
            Phase::Draining,
            "{} streams open",
            last + 1 - n
        );
        assert!(
            !old.has_ended(),
            "the old frontend stopped with a stream open"
        );
        farm.finishes(id, &job.action).await;
        succeeds(ops, &format!("action {n} of the old frontend")).await;
    }
    old.reaches(Phase::Closing).await;
    old.exits()
        .await
        .expect("the old frontend ends without an error");

    farm.finishes(&late_id, &after.action).await;
    succeeds(&mut late, "the action sent after the update").await;
    assert_eq!(farm.jobs.jobs().len(), 4, "an action was run twice");
}

/// Asserts that an action the old frontend took before the update, whose job had not yet
/// started when the update came, starts and ends after it and succeeds on its stream, while the
/// new frontend serves the build's other actions; and that the old frontend stands down once
/// that stream has ended.
///
/// Catches a drain that ends, or stands down over, an execution that is still queued: one whose
/// stream has not yet reported EXECUTING.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_action_queued_before_an_update_runs_after_it_and_succeeds() {
    let farm = Farm::start("queued").await;
    let mut old = farm.front("front-old");
    let client = old.client().await;
    let queued = Job::new("queued across the update", &[]);
    client.upload(&queued.blobs()).await;
    let mut ops = client.execute(&queued.action).await;
    let id = farm.job_of(&queued.action).await;

    let new = farm.front("front-new");
    update(&mut old).await;
    let other = Job::new("served by the new frontend", &[]);
    let moved = new.client().await;
    moved.upload(&other.blobs()).await;
    let mut other_ops = moved.execute(&other.action).await;
    let other_id = farm.job_of(&other.action).await;
    farm.runs(&other_id);
    farm.finishes(&other_id, &other.action).await;
    succeeds(&mut other_ops, "the new frontend's action").await;
    assert_eq!(old.drain.phase(), Phase::Draining);
    assert!(
        !old.has_ended(),
        "the old frontend stopped with a stream open"
    );

    farm.runs(&id);
    executing(&mut ops).await;
    assert_eq!(old.drain.phase(), Phase::Draining);
    farm.finishes(&id, &queued.action).await;
    succeeds(&mut ops, "the action queued across the update").await;
    old.reaches(Phase::Closing).await;
    old.exits()
        .await
        .expect("the old frontend ends without an error");
    assert_eq!(farm.jobs.jobs().len(), 2, "an action was run twice");
}

/// How many connections the client holds to the old frontend, as Buck2 keeps a pool of them:
/// each has an action of its own running on it when the update comes, so none is quiet.
const POOL: usize = 3;

/// How many times the client starts an action on each of its connections once the old
/// frontend's load balancer wait is over.
const ROUNDS: usize = 2;

/// A bound on the old frontend's stand-down once its last call has ended, which only a hang
/// reaches: its connections are sent GOAWAY once each has been quiet for a moment.
const STAND_DOWN: Duration = Duration::from_secs(60);

/// Uploads the blobs of `job` on `client`'s connection, and returns the status of a call that
/// is refused or whose connection closed.
async fn try_upload(client: &Client, job: &Job) -> Result<(), tonic::Status> {
    let requests = job
        .blobs()
        .iter()
        .map(|blob| batch_update_blobs_request::Request {
            digest: Some(blob.proto.clone()),
            data: blob.data.clone(),
            ..Default::default()
        })
        .collect();
    let request = BatchUpdateBlobsRequest {
        requests,
        ..Default::default()
    };
    let answer = ContentAddressableStorageClient::new(client.channel())
        .batch_update_blobs(request)
        .await?;
    for blob in answer.into_inner().responses {
        assert_eq!(blob.status.expect("a status").code, 0, "{:?}", blob.digest);
    }
    Ok(())
}

/// Starts `job` on `client`'s connection, as a build starts an action: its inputs uploaded,
/// then its Execute, whose stream has said it executes once the farm runs its job. Fails,
/// naming `what`, when the upload or the Execute is refused or its connection closed.
async fn starts(
    farm: &Farm,
    client: &Client,
    job: &Job,
    what: &str,
) -> (String, Streaming<Operation>) {
    if let Err(status) = try_upload(client, job).await {
        panic!("{what}: the upload was refused or its connection closed: {status:?}");
    }
    let started = client.execute_with(&job.action, false).await;
    let mut ops = started.unwrap_or_else(|status| {
        panic!("{what}: the Execute was refused or its connection closed: {status:?}")
    });
    let id = farm.job_of(&job.action).await;
    farm.runs(&id);
    executing(&mut ops).await;
    (id, ops)
}

/// Asserts that a client which holds its connections to the old frontend through an update, as
/// Buck2 holds its pool through a load balancer that moves only new connections, has every
/// action it starts on them served: before the stop signal, in the load balancer wait, and
/// once the wait is over, while each connection still has an action running. Every action
/// succeeds on its stream, the old frontend stays `draining` while any call of the client is
/// open, and stands down and exits once they have ended and the connections the client still
/// holds have been quiet. No action runs twice.
///
/// Catches an update that fails the actions a build starts during the hand-over: a drain that
/// refuses a new Execute on a connection its client holds, or sends that connection GOAWAY with
/// a call open, which loses the client's next call on it (Buck2 then makes the start again on
/// the next connection of its pool, which is the old frontend's too, and fails the action).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_action_started_on_the_old_frontends_connections_during_an_update_is_served() {
    let farm = Farm::start("pool").await;
    let mut old = farm.front("front-old");
    let mut pool = Vec::new();
    let mut running = Vec::new();
    for n in 0..POOL {
        let client = old.client().await;
        let job = Job::new(&format!("running on connection {n} across the update"), &[]);
        let (id, ops) = starts(
            &farm,
            &client,
            &job,
            &format!("connection {n}, before the update"),
        )
        .await;
        running.push((job, id, ops));
        pool.push(client);
    }
    let new = farm.front("front-new");

    old.signal();
    old.reaches(Phase::LbWait).await;
    let mut started = Vec::new();
    for (n, client) in pool.iter().enumerate() {
        let job = Job::new(&format!("started in the wait on connection {n}"), &[]);
        let what = format!("connection {n}, in the load balancer wait");
        let (id, ops) = starts(&farm, client, &job, &what).await;
        started.push((job, id, ops, what));
    }
    old.drain.end_lb_wait();
    old.reaches(Phase::Draining).await;
    for round in 0..ROUNDS {
        for (n, client) in pool.iter().enumerate() {
            let job = Job::new(
                &format!("started after the wait, round {round}, connection {n}"),
                &[],
            );
            let what = format!("connection {n}, round {round} after the wait");
            let (id, ops) = starts(&farm, client, &job, &what).await;
            started.push((job, id, ops, what));
        }
    }
    // A connection the client opens now is the load balancer's to place: on the new frontend.
    let fresh = new.client().await;
    let moved = Job::new("started on a new connection", &[]);
    let (moved_id, mut moved_ops) = starts(&farm, &fresh, &moved, "a new connection").await;

    for (job, id, ops, what) in &mut started {
        farm.finishes(id, &job.action).await;
        succeeds(ops, what).await;
    }
    farm.finishes(&moved_id, &moved.action).await;
    succeeds(&mut moved_ops, "the action on a new connection").await;
    for (n, (job, id, ops)) in running.iter_mut().enumerate() {
        assert_eq!(
            old.drain.phase(),
            Phase::Draining,
            "{} actions open",
            POOL - n
        );
        assert!(
            !old.has_ended(),
            "the old frontend stopped with an action open"
        );
        farm.finishes(id, &job.action).await;
        succeeds(ops, &format!("the action running on connection {n}")).await;
    }

    // The client still holds its connections: the old frontend closes them once quiet.
    let mut phases = old.drain.phases();
    let closing = tokio::time::timeout(STAND_DOWN, phases.wait_for(|now| *now == Phase::Closing));
    closing
        .await
        .expect("the old frontend stands down in time")
        .expect("its drain is alive");
    old.exits()
        .await
        .expect("the old frontend ends without an error");
    drop(pool);
    let all = POOL + POOL + POOL * ROUNDS + 1;
    assert_eq!(farm.jobs.jobs().len(), all, "an action was run twice");
}
