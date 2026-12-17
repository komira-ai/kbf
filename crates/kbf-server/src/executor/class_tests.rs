//! The class of a CI run and the client that submits its jobs.

use std::sync::Arc;
use std::time::Duration;

use kbf_front::RunToken;
use kbf_job_client::fake::{CLIENT, FakeJobServer};
use kbf_oidc::testkit::{
    STATIC_ISSUER, StaticKeys, clock, jwks_of, keys, mint, mint_with, run_claims,
};
use kbf_oidc::{RunClaims, RunVerifier};
use serde_json::{Value, json};

use super::{JobClients, RUN_AUDIENCE, RunClass, class_of};
use crate::executor::rows::OpRow;

/// The release class's token at the fake job service.
pub(crate) const RELEASE_TOKEN: &str = "release-client-token-0123456789abcdef";

/// The pull-request-check class's token at the fake job service.
pub(crate) const PR_CHECK_TOKEN: &str = "pr-check-client-token-0123456789abcdef";

/// The merge-queue class's token at the fake job service.
pub(crate) const MERGE_QUEUE_TOKEN: &str = "merge-queue-client-token-0123456789abcd";

/// The ref of a merge group: the merge queue's temporary branch for pull request 12 on `main`.
pub(crate) const MERGE_GROUP_REF: &str =
    "refs/heads/gh-readonly-queue/main/pr-12-0123456789abcdef0123456789abcdef01234567";

/// The claims of a push of `release.yml` to `main` of `komira-ai/komira`.
fn release() -> RunClaims {
    RunClaims {
        repository: "komira-ai/komira".to_owned(),
        repository_owner: "komira-ai".to_owned(),
        workflow_ref: "komira-ai/komira/.github/workflows/release.yml@refs/heads/main".to_owned(),
        git_ref: "refs/heads/main".to_owned(),
        event_name: "push".to_owned(),
        runner_environment: "github-hosted".to_owned(),
    }
}

/// `release()` with `change` applied.
fn release_but(change: impl FnOnce(&mut RunClaims)) -> RunClaims {
    let mut claims = release();
    change(&mut claims);
    claims
}

/// The claims of a `pull_request` run of `komira-ai/komira`'s check workflow.
fn pull_request() -> RunClaims {
    RunClaims {
        repository: "komira-ai/komira".to_owned(),
        repository_owner: "komira-ai".to_owned(),
        workflow_ref: "komira-ai/komira/.github/workflows/ci.yml@refs/pull/7/merge".to_owned(),
        git_ref: "refs/pull/7/merge".to_owned(),
        event_name: "pull_request".to_owned(),
        runner_environment: "github-hosted".to_owned(),
    }
}

/// The claims of a `merge_group` run of `komira-ai/komira`'s `pr.yml` on a hosted runner.
fn merge_group() -> RunClaims {
    RunClaims {
        repository: "komira-ai/komira".to_owned(),
        repository_owner: "komira-ai".to_owned(),
        workflow_ref: format!("komira-ai/komira/.github/workflows/pr.yml@{MERGE_GROUP_REF}"),
        git_ref: MERGE_GROUP_REF.to_owned(),
        event_name: "merge_group".to_owned(),
        runner_environment: "github-hosted".to_owned(),
    }
}

/// `merge_group()` with `change` applied.
fn merge_group_but(change: impl FnOnce(&mut RunClaims)) -> RunClaims {
    let mut claims = merge_group();
    change(&mut claims);
    claims
}

#[test]
fn each_class_is_named_as_the_job_service_names_it() {
    let names: Vec<_> = RunClass::ALL.iter().map(|c| c.name()).collect();
    assert_eq!(names, ["default", "pr-check", "merge-queue", "release"]);
    for class in RunClass::ALL {
        assert_eq!(RunClass::from_name(class.name()), Some(class));
    }
    assert_eq!(RunClass::from_name("urgent"), None);
    assert_eq!(RunClass::from_name("Release"), None);
    assert_eq!(RunClass::default(), RunClass::Default);
    assert!(RunClass::Default < RunClass::PrCheck && RunClass::PrCheck < RunClass::Release);
    assert!(RunClass::PrCheck < RunClass::MergeQueue && RunClass::MergeQueue < RunClass::Release);
    assert_eq!(RunClass::from_name("merge_queue"), None);
}

/// A `merge_group` run of any workflow of a `komira-ai` repository, on a merge queue's branch,
/// on a hosted runner, is the merge-queue class, whatever the queue's base branch.
#[test]
fn a_merge_group_run_of_a_komira_ai_repository_is_the_merge_queue_class() {
    assert_eq!(class_of(&merge_group()), RunClass::MergeQueue);
    let cases: [(&str, RunClaims); 4] = [
        (
            "another workflow",
            merge_group_but(|c| {
                c.workflow_ref =
                    format!("komira-ai/komira/.github/workflows/ci.yml@{MERGE_GROUP_REF}")
            }),
        ),
        (
            "another repository of the owner",
            merge_group_but(|c| {
                c.repository = "komira-ai/kbf".to_owned();
                c.workflow_ref =
                    format!("komira-ai/kbf/.github/workflows/ci.yml@{MERGE_GROUP_REF}");
            }),
        ),
        (
            "a queue of another base branch",
            merge_group_but(|c| {
                c.git_ref = "refs/heads/gh-readonly-queue/release-1/pr-3-abc".to_owned();
            }),
        ),
        (
            "the shortest queue ref",
            merge_group_but(|c| c.git_ref = "refs/heads/gh-readonly-queue/m".to_owned()),
        ),
    ];
    for (what, claims) in cases {
        assert_eq!(class_of(&claims), RunClass::MergeQueue, "{what}");
    }
}

/// Each condition of the merge-queue class is needed: change any one and the run is the
/// default class (or a check, for a pull request's event).
#[test]
fn a_merge_group_run_that_misses_any_condition_is_the_default() {
    let cases: [(&str, RunClaims); 11] = [
        (
            "another owner",
            merge_group_but(|c| {
                c.repository = "someone/komira".to_owned();
                c.repository_owner = "someone".to_owned();
            }),
        ),
        (
            "a fork: the repository is another owner's",
            merge_group_but(|c| c.repository = "someone/komira".to_owned()),
        ),
        (
            "the owner claim disagrees",
            merge_group_but(|c| c.repository_owner = "someone".to_owned()),
        ),
        (
            "an owner whose name starts as ours",
            merge_group_but(|c| c.repository = "komira-ai-x/komira".to_owned()),
        ),
        (
            "a self-hosted runner",
            merge_group_but(|c| c.runner_environment = "self-hosted".to_owned()),
        ),
        (
            "the main branch",
            merge_group_but(|c| c.git_ref = "refs/heads/main".to_owned()),
        ),
        (
            "a branch outside the queue",
            merge_group_but(|c| c.git_ref = "refs/heads/feature".to_owned()),
        ),
        (
            "the queue prefix with nothing after it",
            merge_group_but(|c| c.git_ref = "refs/heads/gh-readonly-queue/".to_owned()),
        ),
        (
            "a branch whose name only starts as the queue's",
            merge_group_but(|c| c.git_ref = "refs/heads/gh-readonly-queue-x/main/pr-1".to_owned()),
        ),
        (
            "the queue's name deeper in the ref",
            merge_group_but(|c| c.git_ref = "refs/heads/feature/gh-readonly-queue/main".to_owned()),
        ),
        (
            "a push to the queue's branch",
            merge_group_but(|c| c.event_name = "push".to_owned()),
        ),
    ];
    for (what, claims) in cases {
        assert_eq!(class_of(&claims), RunClass::Default, "{what}");
    }
    let pull = merge_group_but(|c| c.event_name = "pull_request".to_owned());
    assert_eq!(
        class_of(&pull),
        RunClass::PrCheck,
        "a pull request on a queue ref"
    );
    assert_eq!(class_of(&pull_request()), RunClass::PrCheck);
    assert_eq!(class_of(&release()), RunClass::Release);
}

/// A run of `release.yml` on `main` or a tag, by a push, a dispatch or a release, on a hosted
/// runner, of a `komira-ai` repository, is the release class.
#[test]
fn a_release_run_on_main_or_a_tag_is_the_release_class() {
    assert_eq!(class_of(&release()), RunClass::Release);
    for event in ["workflow_dispatch", "release"] {
        let claims = release_but(|c| c.event_name = event.to_owned());
        assert_eq!(class_of(&claims), RunClass::Release, "{event}");
    }
    let tagged = release_but(|c| {
        c.git_ref = "refs/tags/v1.2.0".to_owned();
        c.workflow_ref =
            "komira-ai/komira/.github/workflows/release.yml@refs/tags/v1.2.0".to_owned();
    });
    assert_eq!(class_of(&tagged), RunClass::Release);
}

/// The brief's case: a pull request whose run says it is a release (its workflow names
/// `release.yml` on `main`, as a pull request's own workflow file can) is still a check, because
/// the event GitHub signed is `pull_request`.
#[test]
fn a_pull_request_run_is_a_check_whatever_its_workflow_claims() {
    assert_eq!(class_of(&pull_request()), RunClass::PrCheck);
    let claiming = release_but(|c| c.event_name = "pull_request".to_owned());
    assert_eq!(class_of(&claiming), RunClass::PrCheck);
    let merged_ref = release_but(|c| {
        c.event_name = "pull_request".to_owned();
        c.git_ref = "refs/pull/7/merge".to_owned();
    });
    assert_eq!(class_of(&merged_ref), RunClass::PrCheck);
    let target = release_but(|c| c.event_name = "pull_request_target".to_owned());
    assert_eq!(class_of(&target), RunClass::PrCheck);
}

/// Each condition of the release class is needed: change any one and the run is the default
/// class (or a check, for a pull request's event).
#[test]
fn a_run_that_misses_any_condition_of_a_release_is_the_default() {
    let cases: [(&str, RunClaims); 11] = [
        (
            "another workflow",
            release_but(|c| {
                c.workflow_ref =
                    "komira-ai/komira/.github/workflows/ci.yml@refs/heads/main".to_owned()
            }),
        ),
        (
            "another branch",
            release_but(|c| {
                c.git_ref = "refs/heads/feature".to_owned();
                c.workflow_ref =
                    "komira-ai/komira/.github/workflows/release.yml@refs/heads/feature".to_owned();
            }),
        ),
        (
            "an empty tag",
            release_but(|c| {
                c.git_ref = "refs/tags/".to_owned();
                c.workflow_ref =
                    "komira-ai/komira/.github/workflows/release.yml@refs/tags/".to_owned();
            }),
        ),
        (
            "a workflow of another ref",
            release_but(|c| {
                c.workflow_ref =
                    "komira-ai/komira/.github/workflows/release.yml@refs/heads/feature".to_owned()
            }),
        ),
        (
            "a workflow of another repository",
            release_but(|c| {
                c.workflow_ref =
                    "komira-ai/other/.github/workflows/release.yml@refs/heads/main".to_owned()
            }),
        ),
        (
            "a schedule",
            release_but(|c| c.event_name = "schedule".to_owned()),
        ),
        (
            "a merge queue run",
            release_but(|c| c.event_name = "merge_group".to_owned()),
        ),
        (
            "a self-hosted runner",
            release_but(|c| c.runner_environment = "self-hosted".to_owned()),
        ),
        (
            "another owner",
            release_but(|c| {
                c.repository = "someone/komira".to_owned();
                c.repository_owner = "someone".to_owned();
                c.workflow_ref =
                    "someone/komira/.github/workflows/release.yml@refs/heads/main".to_owned();
            }),
        ),
        (
            "an owner whose name starts as ours",
            release_but(|c| {
                c.repository = "komira-ai-x/komira".to_owned();
                c.workflow_ref =
                    "komira-ai-x/komira/.github/workflows/release.yml@refs/heads/main".to_owned();
            }),
        ),
        (
            "a repository with no name",
            release_but(|c| {
                c.repository = "komira-ai/".to_owned();
                c.workflow_ref =
                    "komira-ai//.github/workflows/release.yml@refs/heads/main".to_owned();
            }),
        ),
    ];
    for (what, claims) in cases {
        assert_eq!(class_of(&claims), RunClass::Default, "{what}");
    }
    let foreign_pull = RunClaims {
        repository: "someone/komira".to_owned(),
        repository_owner: "someone".to_owned(),
        ..pull_request()
    };
    assert_eq!(
        class_of(&foreign_pull),
        RunClass::Default,
        "another owner's pull request"
    );
    let owner_claim_only = RunClaims {
        repository_owner: "someone".to_owned(),
        ..release()
    };
    assert_eq!(
        class_of(&owner_claim_only),
        RunClass::Default,
        "the owner claim disagrees"
    );
}

/// A row names its class only when it is not the default, so a default row is the bytes an
/// earlier release wrote; a row with no class, or a class this release does not know, is read
/// as the default.
#[test]
fn a_row_carries_its_class_only_when_it_is_not_the_default() {
    let row = OpRow {
        owner: "p".to_owned(),
        instance: "main".to_owned(),
        hash: "00".repeat(32),
        size: 1,
        attempt: 0,
        job: "j".to_owned(),
        key: None,
        whole_machine: false,
        tree: None,
        class: None,
    };
    let plain: Value = serde_json::to_value(&row).expect("encodes");
    assert!(plain.get("class").is_none(), "{plain}");
    assert_eq!(row.class(), RunClass::Default);
    let release = OpRow {
        class: Some("release".to_owned()),
        ..row.clone()
    };
    let encoded: Value = serde_json::to_value(&release).expect("encodes");
    assert_eq!(encoded.get("class"), Some(&json!("release")));
    assert_eq!(release.class(), RunClass::Release);
    let older: OpRow = serde_json::from_value(plain).expect("an earlier release's row reads");
    assert_eq!(older.class(), RunClass::Default);
    let later = OpRow {
        class: Some("urgent".to_owned()),
        ..row
    };
    assert_eq!(later.class(), RunClass::Default);
}

/// A merge-queue row names its class as the job service does and reads back as it; a reader
/// that has no class of that name (an earlier release) reads it as the default, as any row
/// naming a class unknown to it.
#[test]
fn a_merge_queue_row_round_trips_and_an_unknown_name_still_reads_as_the_default() {
    let row = OpRow {
        owner: "p".to_owned(),
        instance: "main".to_owned(),
        hash: "00".repeat(32),
        size: 1,
        attempt: 0,
        job: "j".to_owned(),
        key: None,
        whole_machine: false,
        tree: None,
        class: Some(RunClass::MergeQueue.name().to_owned()),
    };
    let encoded: Value = serde_json::to_value(&row).expect("encodes");
    assert_eq!(encoded.get("class"), Some(&json!("merge-queue")));
    let decoded: OpRow = serde_json::from_value(encoded).expect("decodes");
    assert_eq!(decoded.class(), RunClass::MergeQueue);
    assert_eq!(decoded, row);
    for unknown in ["merge_queue", "Merge-Queue", "merge-queue-2", ""] {
        let later = OpRow {
            class: Some(unknown.to_owned()),
            ..row.clone()
        };
        assert_eq!(later.class(), RunClass::Default, "{unknown:?}");
    }
}

/// A fake job service that knows the clients of every class.
async fn service() -> FakeJobServer {
    let fake = FakeJobServer::start().await.expect("a loopback port");
    fake.add_client("release", RELEASE_TOKEN);
    fake.add_client("pr-check", PR_CHECK_TOKEN);
    fake.add_client("merge-queue", MERGE_QUEUE_TOKEN);
    fake
}

/// A verifier of run tokens signed by the first test key, at the test clock's now.
pub(crate) fn test_verifier() -> Arc<RunVerifier> {
    let keys = Arc::new(StaticKeys(jwks_of(&[&keys()[0]])));
    let (clock, _) = clock();
    Arc::new(RunVerifier::new(
        STATIC_ISSUER,
        RUN_AUDIENCE,
        keys,
        Duration::from_secs(30),
        clock,
    ))
}

/// A run token with `claims` changed by `change`, signed by the verifier's key.
pub(crate) fn run_token(change: impl FnOnce(&mut Value)) -> RunToken {
    let mut claims = run_claims(STATIC_ISSUER, RUN_AUDIENCE);
    change(&mut claims);
    RunToken::new(mint(&keys()[0], &claims))
}

/// A `merge_group` run's token: `pr.yml` on a merge queue's branch.
pub(crate) fn merge_group_run(claims: &mut Value) {
    claims["event_name"] = json!("merge_group");
    claims["ref"] = json!(MERGE_GROUP_REF);
    claims["workflow_ref"] = json!(format!(
        "komira-ai/komira/.github/workflows/pr.yml@{MERGE_GROUP_REF}"
    ));
    claims["job_workflow_ref"] = claims["workflow_ref"].clone();
}

/// A pull request's run token that names `release.yml` on `main` as its workflow.
pub(crate) fn pull_request_claiming_release(claims: &mut Value) {
    claims["event_name"] = json!("pull_request");
    claims["ref"] = json!("refs/pull/7/merge");
}

/// The clients of `fake`, the default class's and those of `classes`, run tokens verified.
pub(crate) fn clients_of(fake: &FakeJobServer, classes: &[RunClass]) -> JobClients {
    let mut clients = JobClients::from(fake.client().expect("a client"));
    for class in classes {
        let token = match class {
            RunClass::Default => kbf_job_client::fake::TOKEN,
            RunClass::PrCheck => PR_CHECK_TOKEN,
            RunClass::MergeQueue => MERGE_QUEUE_TOKEN,
            RunClass::Release => RELEASE_TOKEN,
        };
        clients = clients.with(*class, fake.client_with(token).expect("a client"));
    }
    clients.verifying(test_verifier())
}

/// The client name the service saw on the last call.
fn last_caller(fake: &FakeJobServer) -> String {
    fake.callers().last().cloned().expect("a call")
}

/// Each class is served by its own client when it has one and by the default client when it
/// does not; the default client can be replaced.
#[tokio::test]
async fn a_class_with_no_client_of_its_own_is_served_by_the_default_client() {
    let fake = service().await;
    let clients = clients_of(&fake, &[RunClass::Release]);
    assert_eq!(clients.classes(), [RunClass::Default, RunClass::Release]);
    for (class, name) in [
        (RunClass::Default, CLIENT),
        (RunClass::PrCheck, CLIENT),
        (RunClass::MergeQueue, CLIENT),
        (RunClass::Release, "release"),
    ] {
        let _ = clients.client(class).get_job("no-such-job").await;
        assert_eq!(last_caller(&fake), name, "{class:?}");
    }
    let both = clients_of(&fake, &[RunClass::PrCheck, RunClass::Release]);
    assert_eq!(
        both.classes(),
        [RunClass::Default, RunClass::PrCheck, RunClass::Release]
    );
    let _ = both.client(RunClass::PrCheck).get_job("no-such-job").await;
    assert_eq!(last_caller(&fake), "pr-check");
    let replaced = JobClients::from(fake.client().expect("a client")).with(
        RunClass::Default,
        fake.client_with(RELEASE_TOKEN).expect("a client"),
    );
    assert_eq!(replaced.classes(), [RunClass::Default]);
    let _ = replaced
        .client(RunClass::Default)
        .get_job("no-such-job")
        .await;
    assert_eq!(last_caller(&fake), "release");
}

/// The brief's three cases through the clients: a main `release.yml` run is the release class,
/// a pull request claiming to be one is a check, and a token that does not verify is the
/// default; so is a class with no client of its own, and anything with no token or no verifier.
#[tokio::test]
async fn an_operation_is_of_its_verified_runs_class_when_that_class_has_a_client() {
    let fake = service().await;
    let clients = clients_of(&fake, &[RunClass::PrCheck, RunClass::Release]);
    let release = run_token(|_| {});
    assert_eq!(clients.class_of(Some(&release)).await, RunClass::Release);
    let claiming = run_token(pull_request_claiming_release);
    assert_eq!(clients.class_of(Some(&claiming)).await, RunClass::PrCheck);
    let other = run_token(|c| c["event_name"] = json!("schedule"));
    assert_eq!(clients.class_of(Some(&other)).await, RunClass::Default);
    assert_eq!(clients.class_of(None).await, RunClass::Default);
    let forged = mint_with(
        &keys()[1],
        &json!({"alg": "RS256", "typ": "JWT", "kid": keys()[0].kid}),
        &run_claims(STATIC_ISSUER, RUN_AUDIENCE),
    );
    let forged = RunToken::new(forged);
    assert_eq!(clients.class_of(Some(&forged)).await, RunClass::Default);
    let elsewhere = run_token(|c| c["aud"] = json!("sts.amazonaws.com"));
    assert_eq!(clients.class_of(Some(&elsewhere)).await, RunClass::Default);
    let unknown_key = RunToken::new(mint(&keys()[2], &run_claims(STATIC_ISSUER, RUN_AUDIENCE)));
    assert_eq!(
        clients.class_of(Some(&unknown_key)).await,
        RunClass::Default
    );
    assert_eq!(
        clients.class_of(Some(&RunToken::new("not.a.token"))).await,
        RunClass::Default
    );

    let checks_only = clients_of(&fake, &[RunClass::PrCheck]);
    assert_eq!(
        checks_only.class_of(Some(&release)).await,
        RunClass::Default
    );
    assert_eq!(
        checks_only.class_of(Some(&claiming)).await,
        RunClass::PrCheck
    );
    let default_only = clients_of(&fake, &[]);
    assert_eq!(
        default_only.class_of(Some(&release)).await,
        RunClass::Default
    );
    let unverified = JobClients::from(fake.client().expect("a client")).with(
        RunClass::Release,
        fake.client_with(RELEASE_TOKEN).expect("a client"),
    );
    assert_eq!(unverified.class_of(Some(&release)).await, RunClass::Default);
}

/// A merge-queue class client serves its class, between the check's and the release's among the
/// classes; with none, a merge group's run is the default class and is still taken.
#[tokio::test]
async fn a_merge_group_run_is_its_class_with_a_merge_queue_client_and_the_default_without() {
    let fake = service().await;
    let all = [RunClass::PrCheck, RunClass::MergeQueue, RunClass::Release];
    let clients = clients_of(&fake, &all);
    assert_eq!(
        clients.classes(),
        [
            RunClass::Default,
            RunClass::PrCheck,
            RunClass::MergeQueue,
            RunClass::Release
        ]
    );
    let _ = clients
        .client(RunClass::MergeQueue)
        .get_job("no-such-job")
        .await;
    assert_eq!(last_caller(&fake), "merge-queue");
    let queued = run_token(merge_group_run);
    assert_eq!(clients.class_of(Some(&queued)).await, RunClass::MergeQueue);
    let self_hosted = run_token(|c| {
        merge_group_run(c);
        c["runner_environment"] = json!("self-hosted");
    });
    assert_eq!(
        clients.class_of(Some(&self_hosted)).await,
        RunClass::Default
    );
    assert_eq!(
        clients.class_of(Some(&run_token(|_| {}))).await,
        RunClass::Release
    );

    let without = clients_of(&fake, &[RunClass::PrCheck, RunClass::Release]);
    assert_eq!(without.class_of(Some(&queued)).await, RunClass::Default);
    let _ = without
        .client(RunClass::MergeQueue)
        .get_job("no-such-job")
        .await;
    assert_eq!(last_caller(&fake), CLIENT);
    let alone = clients_of(&fake, &[RunClass::MergeQueue]);
    assert_eq!(alone.classes(), [RunClass::Default, RunClass::MergeQueue]);
    assert_eq!(alone.class_of(Some(&queued)).await, RunClass::MergeQueue);
    assert_eq!(
        alone.class_of(Some(&run_token(|_| {}))).await,
        RunClass::Default
    );
}
