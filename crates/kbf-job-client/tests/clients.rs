//! Several clients of one fake: each is named by its bearer token, owns the jobs it submits,
//! and sees only those, as the job service's `client` role does.

mod support;

use js_proto::v1::{JobState, ListJobsRequest, RefusalCode};
use kbf_job_client::fake::{CLIENT, Call, FakeJobServer};
use kbf_job_client::{Client, Error};
use support::{fake, spec, status_code};
use tonic::Code;

const ALICE_TOKEN: &str = "alice-token-0000000000000000";
const BOB_TOKEN: &str = "bob-token-111111111111111111";

/// A fake with the clients `alice` and `bob`, and a client of each.
async fn two() -> (FakeJobServer, Client, Client) {
    let (server, _) = fake().await;
    server.add_client("alice", ALICE_TOKEN);
    server.add_client("bob", BOB_TOKEN);
    let alice = server.client_with(ALICE_TOKEN).unwrap();
    let bob = server.client_with(BOB_TOKEN).unwrap();
    (server, alice, bob)
}

fn message(error: &Error) -> String {
    match error {
        Error::Status { message, .. } => message.clone(),
        other => panic!("not a definite status: {other:?}"),
    }
}

/// Each client's job names it in `Job.client` and in `submitter`, whichever call shows it,
/// and the default token is the client `CLIENT`.
#[tokio::test]
async fn a_job_names_the_client_that_submitted_it() {
    let (server, alice, bob) = two().await;
    let default = server.client().unwrap();
    let a = alice.submit_job(spec("a-job")).await.unwrap();
    let b = bob.submit_job(spec("b-job")).await.unwrap();
    let d = default.submit_job(spec("d-job")).await.unwrap();
    assert_eq!(a.client.as_deref(), Some("alice"));
    assert_eq!(b.client.as_deref(), Some("bob"));
    assert_eq!(d.client.as_deref(), Some(CLIENT));
    assert_eq!(
        alice.get_job("a-job").await.unwrap().client.as_deref(),
        Some("alice")
    );
    assert_eq!(server.submitter("a-job").as_deref(), Some("alice"));
    assert_eq!(server.submitter("b-job").as_deref(), Some("bob"));
    assert_eq!(server.submitter("d-job").as_deref(), Some(CLIENT));
    assert_eq!(server.submitter("nobody"), None);
    let named: Vec<_> = server.jobs().into_iter().map(|job| job.client).collect();
    assert_eq!(
        named,
        [
            Some("alice".to_owned()),
            Some("bob".to_owned()),
            Some(CLIENT.to_owned())
        ]
    );
}

/// Each client lists only its own jobs, whatever the filter, and a job of the other is not
/// in a listing that names its state.
#[tokio::test]
async fn a_listing_holds_only_the_callers_own_jobs() {
    let (_server, alice, bob) = two().await;
    alice.submit_job(spec("a-1")).await.unwrap();
    bob.submit_job(spec("b-1")).await.unwrap();
    alice.submit_job(spec("a-2")).await.unwrap();
    let ids = |jobs: Vec<js_proto::v1::Job>| jobs.into_iter().map(|j| j.id).collect::<Vec<_>>();
    let mine = alice.list_all_jobs(ListJobsRequest::default()).await;
    assert_eq!(ids(mine.unwrap()), ["a-1", "a-2"]);
    let theirs = bob.list_all_jobs(ListJobsRequest::default()).await;
    assert_eq!(ids(theirs.unwrap()), ["b-1"]);
    let queued = ListJobsRequest {
        states: vec![JobState::Queued.into()],
        ..ListJobsRequest::default()
    };
    assert_eq!(ids(bob.list_all_jobs(queued).await.unwrap()), ["b-1"]);
}

/// A call about another client's job is answered exactly as one about an id no job holds,
/// and does not act; the same calls about the caller's own job work.
#[tokio::test]
async fn another_clients_job_is_an_unknown_job() {
    let (server, alice, bob) = two().await;
    let before = alice.get_job("b-job").await.unwrap_err();
    assert_eq!(status_code(&before), Code::NotFound);
    bob.submit_job(spec("b-job")).await.unwrap();

    let calls = [
        alice.get_job("b-job").await.map(|_| ()),
        alice.get_result("b-job").await.map(|_| ()),
        alice.get_logs("b-job").await.map(|_| ()),
        alice.cancel_job("b-job").await.map(|_| ()),
    ];
    for answer in calls {
        let error = answer.unwrap_err();
        assert_eq!(status_code(&error), Code::NotFound, "{error:?}");
        assert_eq!(message(&error), message(&before));
    }
    // The cancel of the other did not act: the job is still queued for its owner.
    let job = bob.get_job("b-job").await.unwrap();
    assert_eq!(job.state(), JobState::Queued);
    assert_eq!(
        bob.get_logs("b-job").await.unwrap().state(),
        JobState::Queued
    );
    let live = bob.get_result("b-job").await.unwrap_err();
    assert_eq!(status_code(&live), Code::FailedPrecondition);
    assert_eq!(
        bob.cancel_job("b-job").await.unwrap().state(),
        JobState::Cancelled
    );
    assert_eq!(
        bob.get_result("b-job").await.unwrap().state(),
        JobState::Cancelled
    );
    assert!(server.submitter("b-job").is_some());
}

/// A submit of an id another client holds is `job-id-conflict`, the same job included; the
/// holder's own repeat is answered from the job it made.
#[tokio::test]
async fn an_id_another_client_holds_is_a_conflict() {
    let (server, alice, bob) = two().await;
    alice.submit_job(spec("shared")).await.unwrap();
    let error = bob.submit_job(spec("shared")).await.unwrap_err();
    assert!(error.is(RefusalCode::JobIdConflict), "{error:?}");
    assert_eq!(server.submitter("shared").as_deref(), Some("alice"));
    let again = alice.submit_job(spec("shared")).await.unwrap();
    assert_eq!(again.client.as_deref(), Some("alice"));
    assert_eq!(server.jobs().len(), 1);
}

/// A token no client has is `UNAUTHENTICATED` and handles no call; a token added later
/// works from then on, and the default token keeps working.
#[tokio::test]
async fn an_unregistered_token_is_unauthenticated() {
    let (server, alice, _bob) = two().await;
    let stranger = server.client_with("stranger-token-2222222222").unwrap();
    let error = stranger.submit_job(spec("x")).await.unwrap_err();
    assert_eq!(status_code(&error), Code::Unauthenticated);
    assert!(server.calls().is_empty());
    server.add_client("carol", "stranger-token-2222222222");
    let job = stranger.submit_job(spec("x")).await.unwrap();
    assert_eq!(job.client.as_deref(), Some("carol"));
    // A token given again is the client named last: what carol made is not dave's.
    server.add_client("dave", "stranger-token-2222222222");
    let error = stranger.get_job("x").await.unwrap_err();
    assert_eq!(status_code(&error), Code::NotFound);
    assert_eq!(server.submitter("x").as_deref(), Some("carol"));
    // The default token still works, as itself.
    let default = server.client().unwrap();
    assert!(
        default
            .list_all_jobs(ListJobsRequest::default())
            .await
            .unwrap()
            .is_empty()
    );
    assert!(alice.get_job("nothing").await.is_err());
}

/// Catches a revoked token that still reaches the service, or a revoke that loses the client's
/// jobs: once `alice`'s token is revoked, every call with it is `UNAUTHENTICATED` and recorded
/// nowhere while `bob` keeps working; a second revoke, or one of a token no client has, says
/// false; registering the token again serves the same client, whose job is still there.
#[tokio::test]
async fn a_revoked_token_is_unauthenticated_until_it_is_registered_again() {
    let (server, alice, bob) = two().await;
    alice.submit_job(spec("a-job")).await.unwrap();
    let handled = server.calls().len();

    assert!(server.revoke_client(ALICE_TOKEN));
    let error = alice.submit_job(spec("a-later")).await.unwrap_err();
    assert_eq!(status_code(&error), Code::Unauthenticated);
    let error = alice.get_job("a-job").await.unwrap_err();
    assert_eq!(status_code(&error), Code::Unauthenticated);
    assert_eq!(
        server.calls().len(),
        handled,
        "a refused call is not recorded"
    );
    assert!(bob.submit_job(spec("b-job")).await.is_ok());
    assert!(!server.revoke_client(ALICE_TOKEN), "already revoked");
    assert!(!server.revoke_client("stranger-token-2222222222"));

    server.add_client("alice", ALICE_TOKEN);
    let job = alice.get_job("a-job").await.unwrap();
    assert_eq!(job.client.as_deref(), Some("alice"));
    assert_eq!(server.submitter("a-later"), None);
}

/// The recorded calls carry the name of the client that made each, in order, including a
/// call a fault answered without applying it.
#[tokio::test]
async fn each_recorded_call_names_its_client() {
    let (server, alice, bob) = two().await;
    alice.submit_job(spec("a")).await.unwrap();
    server.inject_on(
        "GetJob",
        kbf_job_client::fake::Fault::Status {
            code: Code::Unavailable,
            message: "down".to_owned(),
        },
    );
    let _ = bob.get_job("a").await;
    bob.list_all_jobs(ListJobsRequest::default()).await.unwrap();
    assert_eq!(server.callers(), ["alice", "bob", "bob"]);
    let kinds: Vec<_> = server
        .calls()
        .iter()
        .map(|call| match call {
            Call::SubmitJob(_) => "submit",
            Call::GetJob(_) => "get",
            Call::ListJobs(_) => "list",
            _ => "other",
        })
        .collect();
    assert_eq!(kinds, ["submit", "get", "list"]);
}
