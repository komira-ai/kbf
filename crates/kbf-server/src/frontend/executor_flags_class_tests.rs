//! The flags of the job service's class clients: each class's token file, from the command line
//! to the credential its client presents.

use std::sync::Arc;

use kbf_oidc::KeySource;

use super::tests::{flags_of, js_with, write_private};
use crate::executor::RunClass;
use crate::test_dir::scratch_dir;

/// The class token flags become the token files of their classes; with none given, there is
/// none and every job is the default class's.
#[test]
fn the_class_token_flags_name_the_token_file_of_each_class() {
    let flags = js_with(&[
        "--executor-job-release-token-file=/etc/kbf/job-service-release.token",
        "--executor-job-pr-check-token-file=/etc/kbf/job-service-pr-check.token",
        "--executor-job-merge-queue-token-file=/etc/kbf/job-service-merge-queue.token",
    ])
    .expect("flags");
    let js = flags.executor.js.expect("js-agent");
    let files: Vec<_> = js.class_token_files.into_iter().collect();
    assert_eq!(
        files,
        [
            (
                RunClass::PrCheck,
                "/etc/kbf/job-service-pr-check.token".into()
            ),
            (
                RunClass::MergeQueue,
                "/etc/kbf/job-service-merge-queue.token".into()
            ),
            (
                RunClass::Release,
                "/etc/kbf/job-service-release.token".into()
            ),
        ]
    );
    let plain = js_with(&[]).expect("flags").executor.js.expect("js-agent");
    assert!(plain.class_token_files.is_empty());
    let queue_only =
        js_with(&["--executor-job-merge-queue-token-file=/etc/kbf/job-service-merge-queue.token"])
            .expect("flags")
            .executor
            .js
            .expect("js-agent");
    let files: Vec<_> = queue_only.class_token_files.into_iter().collect();
    assert_eq!(
        files,
        [(
            RunClass::MergeQueue,
            "/etc/kbf/job-service-merge-queue.token".into()
        )]
    );
}

/// Keys that hold the first test key, as a key source.
fn test_keys() -> Result<Arc<dyn KeySource>, String> {
    let jwks = kbf_oidc::testkit::jwks_of(&[&kbf_oidc::testkit::keys()[0]]);
    Ok(Arc::new(kbf_oidc::testkit::StaticKeys(jwks)))
}

/// Catches a class token file that is not used, or one that is used though it should be
/// refused: each class's file is a client of that class, the default's is always there, and a
/// file the job client refuses is refused naming its own flag. With no class file, the clients
/// are the default's alone and no key source is made; with one, a key source that cannot be
/// made is refused.
#[tokio::test]
async fn each_class_token_file_is_a_client_and_a_bad_one_is_refused_naming_its_flag() {
    let dir = scratch_dir("executor-class-clients");
    let token = dir.path().join("token");
    write_private(&token, "a-token-of-printable-bytes-0123456789\n", 0o600);
    let release = dir.path().join("release");
    write_private(&release, "a-release-token-of-printable-bytes-0123\n", 0o400);
    let open = dir.path().join("open");
    write_private(&open, "an-open-token-of-printable-bytes-012345\n", 0o644);

    let plain = flags_of("http://127.0.0.1:7", &token, None);
    let unmade = || -> Result<Arc<dyn KeySource>, String> { panic!("no key source is made") };
    let clients = plain
        .clients_with(unmade)
        .expect("the default client alone");
    assert_eq!(clients.classes(), [RunClass::Default]);
    assert_eq!(
        plain.clients().expect("no key source").classes(),
        [RunClass::Default]
    );

    let mut classed = flags_of("http://127.0.0.1:7", &token, None);
    classed
        .class_token_files
        .insert(RunClass::Release, release.clone());
    let clients = classed.clients_with(test_keys).expect("clients");
    assert_eq!(clients.classes(), [RunClass::Default, RunClass::Release]);
    let why = classed
        .clients_with(|| Err("no roots".to_owned()))
        .expect_err("refused")
        .to_string();
    assert_eq!(why, "GitHub's keys, for the run tokens: no roots");

    let mut queued = flags_of("http://127.0.0.1:7", &token, None);
    queued
        .class_token_files
        .insert(RunClass::MergeQueue, release.clone());
    let clients = queued.clients_with(test_keys).expect("clients");
    assert_eq!(clients.classes(), [RunClass::Default, RunClass::MergeQueue]);
    let why = queued
        .clients_with(|| Err("no roots".to_owned()))
        .expect_err("the merge-queue file alone verifies run tokens")
        .to_string();
    assert_eq!(why, "GitHub's keys, for the run tokens: no roots");

    for (class, flag) in [
        (RunClass::Release, "--executor-job-release-token-file"),
        (RunClass::PrCheck, "--executor-job-pr-check-token-file"),
        (
            RunClass::MergeQueue,
            "--executor-job-merge-queue-token-file",
        ),
    ] {
        let mut bad = flags_of("http://127.0.0.1:7", &token, None);
        bad.class_token_files.insert(class, open.clone());
        let why = bad
            .clients_with(test_keys)
            .expect_err("refused")
            .to_string();
        assert!(why.starts_with(flag), "{why}");
    }
}

/// From the command line to the job service: the token files given by the four flags each
/// become the credential of their class's client, which the job service names as that client;
/// a class with no file of its own would have presented the default credential.
#[tokio::test]
async fn each_class_flag_s_token_is_the_credential_its_class_presents_to_the_job_service() {
    let fake = kbf_job_client::fake::FakeJobServer::start()
        .await
        .expect("a loopback port");
    let release_secret = "a-release-token-of-printable-bytes-0123";
    let check_secret = "a-pr-check-token-of-printable-bytes-012";
    let queue_secret = "a-merge-queue-token-of-printable-bytes-0";
    fake.add_client("kbf-release", release_secret);
    fake.add_client("kbf-pr-check", check_secret);
    fake.add_client("kbf-merge-queue", queue_secret);
    let dir = scratch_dir("executor-class-flags");
    let files = [
        ("default", kbf_job_client::fake::TOKEN),
        ("release", release_secret),
        ("pr-check", check_secret),
        ("merge-queue", queue_secret),
    ]
    .map(|(name, secret)| {
        let file = dir.path().join(name);
        write_private(&file, &format!("{secret}\n"), 0o600);
        file.display().to_string()
    });
    let url = format!("--executor-job-url={}", fake.origin());
    let flags = [
        url,
        format!("--executor-job-token-file={}", files[0]),
        format!("--executor-job-release-token-file={}", files[1]),
        format!("--executor-job-pr-check-token-file={}", files[2]),
        format!("--executor-job-merge-queue-token-file={}", files[3]),
    ];
    let flags: Vec<&str> = flags.iter().map(String::as_str).collect();
    let js = js_with(&flags)
        .expect("flags")
        .executor
        .js
        .expect("js-agent");
    let clients = js.clients_with(test_keys).expect("clients");
    for (class, client) in [
        (RunClass::Default, kbf_job_client::fake::CLIENT),
        (RunClass::PrCheck, "kbf-pr-check"),
        (RunClass::MergeQueue, "kbf-merge-queue"),
        (RunClass::Release, "kbf-release"),
    ] {
        let read = clients.client(class).get_job("no-such-job").await;
        assert!(read.is_err(), "no such job");
        let callers = fake.callers();
        assert_eq!(
            callers.last().map(String::as_str),
            Some(client),
            "{class:?}"
        );
    }
}
