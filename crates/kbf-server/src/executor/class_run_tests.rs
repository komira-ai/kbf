//! An operation's class from its Execute's run token, as the job service sees it: which client
//! submits its jobs, reads, lists and cancels them, and which one a frontend that takes the
//! operation up from its row uses.

use std::time::Duration;

use js_proto::v1::{JobSpec, NetworkLevel};
use kbf_front::{Dispatch, Finished, RunToken, Submission};
use kbf_job_client::fake::CLIENT;
use kbf_types::OperationId;

use super::class::tests::{
    MERGE_QUEUE_TOKEN, RELEASE_TOKEN, clients_of, merge_group_run, pull_request_claiming_release,
    run_token,
};
use super::rows::OpRow;
use super::task::RunId;
use super::tests::{Caller, IMAGE, Rig, call_name, digest_of, no_jitter, submission_of};
use super::{Deps, Executor, RunClass, Running, job_id, stored_name};
use crate::health::Probe as _;

/// A rig over a state store whose executor has a client for each of `classes` besides the
/// default's, and verifies run tokens.
async fn classed(classes: &[RunClass]) -> Rig {
    let mut rig = Rig::stored().await;
    rig.fake.add_client("release", RELEASE_TOKEN);
    rig.fake
        .add_client("pr-check", super::class::tests::PR_CHECK_TOKEN);
    rig.fake.add_client("merge-queue", MERGE_QUEUE_TOKEN);
    rig.exec = executor_of(&rig, "p-main", classes);
    rig
}

/// An executor of `rig` as the process `instance`, with the clients of `classes`.
fn executor_of(rig: &Rig, instance: &str, classes: &[RunClass]) -> Executor {
    let mut cfg = rig.cfg.clone();
    cfg.instance = instance.to_owned();
    let deps = Deps {
        clients: clients_of(&rig.fake, classes),
        ..rig.deps()
    };
    Executor::with_jitter(cfg, deps, no_jitter).expect("a valid config")
}

/// Executes the action of `tag`, its Execute carrying `token`.
fn submit_with(rig: &Rig, tag: u8, token: Option<RunToken>) -> Caller {
    let submission = Submission {
        run_token: token,
        ..submission_of(digest_of(tag))
    };
    Caller::of(rig.exec.submit(submission).expect("taken"))
}

/// The class the operation's row names.
fn row_class(rig: &Rig, caller: &Caller) -> Option<String> {
    let row = rig.rows("reader").op(caller.operation()).expect("read");
    row.expect("the row is there").class
}

/// The client names of the calls of `method` the job service took.
fn callers_of(rig: &Rig, method: &str) -> Vec<String> {
    let calls = rig.fake.calls();
    let callers = rig.fake.callers();
    calls
        .iter()
        .zip(callers)
        .filter(|(call, _)| call_name(call) == method)
        .map(|(_, caller)| caller)
        .collect()
}

/// The brief's release case: a build of a main `release.yml` run has its job submitted by the
/// release class's client, its row names the class, and the job is read and its result taken
/// by that client to the end, with no second attempt.
#[tokio::test(start_paused = true)]
async fn a_main_release_runs_job_is_submitted_and_read_by_the_release_client() {
    let rig = classed(&[RunClass::PrCheck, RunClass::Release]).await;
    let caller = submit_with(&rig, 1, Some(run_token(|_| {})));
    let job = rig.submitted(&caller, 0).await;
    assert_eq!(rig.fake.submitter(&job).as_deref(), Some("release"));
    assert_eq!(row_class(&rig, &caller).as_deref(), Some("release"));
    rig.host_finishes(&job, 0);
    let finished = rig.until_done(&caller).await;
    assert!(matches!(finished, Finished::Ran(_)), "{finished:?}");
    let callers = rig.fake.callers();
    assert!(callers.iter().all(|c| c == "release"), "{callers:?}");
    let second = rig.job_of(&caller, 1);
    assert!(rig.fake.submitted(&second).is_none(), "no second attempt");
}

/// The brief's pull-request case: a pull request's build whose run claims to be a main
/// `release.yml` run is submitted by the pull-request-check client, and its row says so.
#[tokio::test(start_paused = true)]
async fn a_pull_request_run_that_claims_a_release_is_submitted_as_a_check() {
    let rig = classed(&[RunClass::PrCheck, RunClass::Release]).await;
    let caller = submit_with(&rig, 1, Some(run_token(pull_request_claiming_release)));
    let job = rig.submitted(&caller, 0).await;
    assert_eq!(rig.fake.submitter(&job).as_deref(), Some("pr-check"));
    assert_eq!(row_class(&rig, &caller).as_deref(), Some("pr-check"));
    rig.host_finishes(&job, 0);
    rig.until_done(&caller).await;
}

/// The brief's unverifiable case, and the cases next to it: a token that does not verify, no
/// token, and a release run on a frontend with no release client are all submitted by the
/// default client, and their rows name no class (the bytes an earlier release wrote).
#[tokio::test(start_paused = true)]
async fn an_unverifiable_token_no_token_and_a_class_with_no_client_are_the_default() {
    let rig = classed(&[RunClass::PrCheck, RunClass::Release]).await;
    let forged = RunToken::new(format!("{}x", run_token(|_| {}).as_str()));
    for (tag, token) in [(1, Some(forged)), (2, None)] {
        let caller = submit_with(&rig, tag, token);
        let job = rig.submitted(&caller, 0).await;
        assert_eq!(rig.fake.submitter(&job).as_deref(), Some(CLIENT), "{tag}");
        assert_eq!(row_class(&rig, &caller), None, "{tag}");
    }
    let checks_only = classed(&[RunClass::PrCheck]).await;
    let caller = submit_with(&checks_only, 3, Some(run_token(|_| {})));
    let job = checks_only.submitted(&caller, 0).await;
    assert_eq!(checks_only.fake.submitter(&job).as_deref(), Some(CLIENT));
    assert_eq!(row_class(&checks_only, &caller), None);
}

/// Catches a frontend that takes up a gone process's release operation and reads its job with
/// the default client: the service would answer that client "no such job", and the action
/// would run again. Read with the release client the row names, the job is followed to its end
/// and answered, with no second attempt.
#[tokio::test(start_paused = true)]
async fn a_release_operation_taken_up_is_read_with_the_client_its_row_names() {
    let rig = classed(&[RunClass::Release]).await;
    let operation = OperationId(50);
    let job = job_id(&rig.cfg.frontend, RunId::new(operation, 0));
    let spec = JobSpec {
        job_id: job.clone(),
        image: IMAGE.to_owned(),
        wall_limit_seconds: Some(360),
        network: NetworkLevel::None.into(),
        constraints: Some(rig.cfg.constraints()),
        ..JobSpec::default()
    };
    let release = rig.fake.client_with(RELEASE_TOKEN).expect("a client");
    release.submit_job(spec).await.expect("submitted");
    let action = digest_of(1);
    let row = OpRow {
        owner: String::new(),
        instance: "main".to_owned(),
        hash: action.hash_hex(),
        size: action.size_bytes,
        attempt: 0,
        job: job.clone(),
        key: Some("cas/b/50-0/aa".to_owned()),
        whole_machine: false,
        tree: None,
        class: Some("release".to_owned()),
    };
    rig.rows("gone").put_op(operation, &row).expect("row");
    let running = Running::spawn(&rig.exec);
    running.kept(1).await;
    let ticket = rig.exec.wait(&stored_name(operation)).expect("open here");
    let caller = Caller::of(ticket);
    rig.host_finishes(&job, 0);
    let finished = rig.until_done(&caller).await;
    assert!(matches!(finished, Finished::Ran(_)), "{finished:?}");
    let second = job_id(&rig.cfg.frontend, RunId::new(operation, 1));
    assert!(rig.fake.submitted(&second).is_none(), "no second attempt");
    let reads = callers_of(&rig, "GetJob");
    assert!(
        !reads.is_empty() && reads.iter().all(|c| c == "release"),
        "{reads:?}"
    );
    running.stop().await;
}

/// The follower lists the running jobs of each class with that class's client, since the
/// service shows a client only its own: a release job and a check running at once are each
/// listed, and both are answered.
#[tokio::test(start_paused = true)]
async fn the_follower_lists_the_jobs_of_each_class_with_its_client() {
    let rig = classed(&[RunClass::PrCheck, RunClass::Release]).await;
    let release = submit_with(&rig, 1, Some(run_token(|_| {})));
    let check = submit_with(&rig, 2, Some(run_token(pull_request_claiming_release)));
    let release_job = rig.submitted(&release, 0).await;
    let check_job = rig.submitted(&check, 0).await;
    rig.host_runs(&release_job);
    rig.host_runs(&check_job);
    for _ in 0..200 {
        let listers = callers_of(&rig, "ListJobs");
        if listers.iter().any(|c| c == "release") && listers.iter().any(|c| c == "pr-check") {
            break;
        }
        rig.advance(rig.cfg.poll).await;
    }
    let listers = callers_of(&rig, "ListJobs");
    assert!(listers.iter().any(|c| c == "release"), "{listers:?}");
    assert!(listers.iter().any(|c| c == "pr-check"), "{listers:?}");
    assert!(!listers.iter().any(|c| c == CLIENT), "{listers:?}");
    assert!(rig.fake.finish(&release_job, 0));
    assert!(rig.fake.finish(&check_job, 0));
    rig.until_done(&release).await;
    rig.until_done(&check).await;
}

/// The readiness probe asks with the client of every class that has one, and names the class
/// whose client the service does not serve.
#[tokio::test(start_paused = true)]
async fn the_readiness_probe_asks_with_every_classs_client() {
    let rig = classed(&[RunClass::PrCheck, RunClass::Release]).await;
    rig.exec
        .probe(Duration::from_secs(5))
        .probe()
        .await
        .expect("ready");
    assert_eq!(callers_of(&rig, "GetJob"), [CLIENT, "pr-check", "release"]);
    let revoked = Deps {
        clients: clients_of(&rig.fake, &[RunClass::Release]).with(
            RunClass::Release,
            rig.fake
                .client_with("a-token-no-client-has-0123456789")
                .expect("a client"),
        ),
        ..rig.deps()
    };
    let exec = Executor::with_jitter(rig.cfg.clone(), revoked, no_jitter).expect("valid");
    let refused = exec.probe(Duration::from_secs(5)).probe().await;
    let error = refused.expect_err("the release client is not served");
    assert!(error.contains("by the release class's client"), "{error}");
}

/// A cancel of an operation's job is sent by the client that owns it.
#[tokio::test(start_paused = true)]
async fn a_cancel_is_sent_by_the_client_of_the_operations_class() {
    let rig = classed(&[RunClass::Release]).await;
    let caller = submit_with(&rig, 1, Some(run_token(|_| {})));
    rig.submitted(&caller, 0).await;
    assert!(rig.exec.cancel(&caller.name));
    rig.until("the cancel reaches the service", || {
        !callers_of(&rig, "CancelJob").is_empty()
    })
    .await;
    assert_eq!(callers_of(&rig, "CancelJob"), ["release"]);
}

/// The brief's merge-queue case through the fake job service: a merge group's build has its job
/// submitted by the merge-queue class's client, its row names `merge-queue`, and the job is
/// read and its result taken by that client to the end; a cancel of another such operation is
/// sent by that client too.
#[tokio::test(start_paused = true)]
async fn a_merge_group_runs_job_is_submitted_read_and_cancelled_by_the_merge_queue_client() {
    let all = [RunClass::PrCheck, RunClass::MergeQueue, RunClass::Release];
    let rig = classed(&all).await;
    let caller = submit_with(&rig, 1, Some(run_token(merge_group_run)));
    let job = rig.submitted(&caller, 0).await;
    assert_eq!(rig.fake.submitter(&job).as_deref(), Some("merge-queue"));
    assert_eq!(row_class(&rig, &caller).as_deref(), Some("merge-queue"));
    rig.host_finishes(&job, 0);
    let finished = rig.until_done(&caller).await;
    assert!(matches!(finished, Finished::Ran(_)), "{finished:?}");
    let reads = callers_of(&rig, "GetJob");
    assert!(
        !reads.is_empty() && reads.iter().all(|c| c == "merge-queue"),
        "{reads:?}"
    );
    let callers = rig.fake.callers();
    assert!(callers.iter().all(|c| c == "merge-queue"), "{callers:?}");

    let cancelled = submit_with(&rig, 2, Some(run_token(merge_group_run)));
    rig.submitted(&cancelled, 0).await;
    assert!(rig.exec.cancel(&cancelled.name));
    rig.until("the cancel reaches the service", || {
        !callers_of(&rig, "CancelJob").is_empty()
    })
    .await;
    assert_eq!(callers_of(&rig, "CancelJob"), ["merge-queue"]);
}

/// A merge group's build on a frontend with no merge-queue client is taken and submitted by the
/// default client, and its row names no class; the readiness probe of a frontend with one asks
/// with it.
#[tokio::test(start_paused = true)]
async fn a_merge_group_run_with_no_merge_queue_client_is_submitted_as_the_default() {
    let rig = classed(&[RunClass::PrCheck, RunClass::Release]).await;
    let caller = submit_with(&rig, 1, Some(run_token(merge_group_run)));
    let job = rig.submitted(&caller, 0).await;
    assert_eq!(rig.fake.submitter(&job).as_deref(), Some(CLIENT));
    assert_eq!(row_class(&rig, &caller), None);
    rig.host_finishes(&job, 0);
    let finished = rig.until_done(&caller).await;
    assert!(matches!(finished, Finished::Ran(_)), "{finished:?}");

    let queued = classed(&[RunClass::MergeQueue]).await;
    queued
        .exec
        .probe(Duration::from_secs(5))
        .probe()
        .await
        .expect("ready");
    assert_eq!(callers_of(&queued, "GetJob"), [CLIENT, "merge-queue"]);
}
