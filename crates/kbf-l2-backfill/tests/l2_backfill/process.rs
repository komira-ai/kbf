//! The tool as a process and through its real seams: help, a usage error, a refusal and an index
//! that cannot be opened end as documented, and the store's listing and delete work against an
//! S3 service on loopback.

use std::ffi::OsString;
use std::process::{Command, Output};
use std::sync::Arc;

use bytes::Bytes;
use kbf_l2_backfill::store::{Lister as _, Stamped};
use kbf_l2_backfill::{main_with, main_with_seams, open_bucket, open_postgres};
use kbf_objstore::s3::fake::FakeS3;
use kbf_objstore::{Capabilities, ObjectKey, ObjectStore as _, ObjectStoreError};

use crate::support::{ENDPOINT, NOW_SECS, SOCKET_URL, World, says, sha_hex};

fn run(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_kbf-l2-backfill"))
        .args(args)
        .output()
        .expect("runs")
}

/// Every flag the tool takes.
const FLAGS: &[&str] = &[
    "--store-endpoint",
    "--store-bucket",
    "--store-region",
    "--store-credentials-file",
    "--pack-index",
    "--mode",
    "--scope",
    "--start-after",
    "--within-days",
    "--older-than-minutes",
    "--trees-per-second",
    "--limit-trees",
    "--report-json",
    "--audit-keys-out",
    "--audit-keys",
    "--audit-seed",
    "--help",
];

/// Asserts that `--help` ends with status 0 on the standard output, names every flag and
/// default, says how the sample and the mode interplay, and gives the exit statuses.
#[test]
fn the_help_names_every_flag_default_and_the_sample_interplay() {
    let out = run(&["--help"]);

    assert_eq!(out.status.code(), Some(0));
    assert!(out.stderr.is_empty());
    let help = String::from_utf8_lossy(&out.stdout).into_owned();
    says(&help, "Usage: kbf-l2-backfill");
    for flag in FLAGS {
        says(&help, flag);
    }
    for default in [
        "[default: dry-run]",
        "[default: unlisted]",
        "[default: 14]",
        "[default: 60]",
        "[default: 1000]",
        "[default: us-east-1]",
    ] {
        says(&help, default);
    }
    says(&help, "does no backfill pass");
    says(&help, "Exit status: 0 done");
}

/// Asserts that a missing flag is a usage error, status 2, on the standard error.
#[test]
fn a_usage_error_ends_with_status_2_on_the_standard_error() {
    let out = run(&["--mode", "apply"]);

    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty());
    says(&String::from_utf8_lossy(&out.stderr), "required arguments");
}

/// Asserts that a refusal prints one line to the standard error, status 2, and that the real
/// seams open an index only when asked: an index that is not there is a failure, status 1.
#[test]
fn a_refusal_is_status_2_and_an_index_that_is_not_there_is_status_1() {
    let world = World::new("process-real");
    let (mut out, mut err) = (Vec::new(), Vec::new());

    let refused = main_with(world.argv(&["--limit-trees", "0"]), &mut out, &mut err);
    assert_eq!(refused, 2);
    says(&String::from_utf8_lossy(&err), "kbf-l2-backfill: refused:");

    err.clear();
    let mut argv = world.argv(&[]);
    let at = argv
        .iter()
        .position(|a| a == "postgres:///kbf?host=/run/postgresql");
    let no_server = world.path("no-server");
    argv[at.expect("the url")] = format!("postgres:///kbf?host={}", no_server.display()).into();
    let failed = main_with(argv, &mut out, &mut err);
    assert_eq!(failed, 1);
    says(&String::from_utf8_lossy(&err), "kbf-l2-backfill: failed:");
    assert!(out.is_empty());
}

/// Asserts that the real seams are made: the index opener refuses a missing server, and the
/// store opener wraps the flags' store.
#[test]
fn the_real_seams_open_a_store_and_refuse_a_missing_index() {
    let world = World::new("process-seams");
    let url = format!("postgres:///kbf?host={}", world.path("no-server").display());
    let config = kbf_state::postgres::PostgresConfig::parse(&url).expect("a config");
    assert!(open_postgres(&config).is_err());

    let args = <kbf_l2_backfill::Args as clap::Parser>::try_parse_from([
        "kbf-l2-backfill",
        "--store-endpoint",
        ENDPOINT,
        "--store-bucket",
        "kbf-fake",
        "--pack-index",
        "postgres:///kbf?host=/run/postgresql",
        "--store-credentials-file",
        world.credentials.to_str().expect("a path"),
    ])
    .expect("flags");
    let plan = args.plan().expect("a plan");
    let _store = open_bucket(plan.store);
    let seams = kbf_l2_backfill::Seams::default();
    let _ = (seams.seed)();
}

/// An S3 service on loopback, served by a thread of its own while a run of the tool blocks the
/// test's thread on the tool's runtime.
fn s3_on_loopback() -> FakeS3 {
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a runtime");
        runtime.block_on(async move {
            sender.send(FakeS3::start().await).expect("sent");
            std::future::pending::<()>().await;
        });
    });
    receiver.recv().expect("a service")
}

/// Asserts the real store seams over an S3 service on loopback: the listing gives each object
/// the time the store says it was written, so an apply of the pass over the older manifests
/// deletes a version 1 manifest written a day before the run through the store's delete, and
/// keeps one written a minute before it and a whole object.
#[test]
fn the_real_store_lists_write_times_and_deletes_an_old_manifest() {
    let world = World::new("process-s3");
    let fake = s3_on_loopback();
    let store = fake.store(Capabilities::default());
    let old: &[u8] = br#"{"v":1,"children":[]}"#;
    let new: &[u8] = br#"{"v":1,"children":[{"name":"n","kind":"symlink","target":"t"}]}"#;
    let blob: &[u8] = &[b'z'; 100];
    let key = |bytes: &[u8]| format!("cas/l/{}", sha_hex(bytes));
    world.runtime.block_on(async {
        for (bytes, at) in [
            (old, NOW_SECS - 86_400),
            (blob, NOW_SECS - 86_400),
            (new, NOW_SECS - 60),
        ] {
            fake.set_time(at);
            let object = ObjectKey::new(key(bytes)).expect("a key");
            let body = Bytes::copy_from_slice(bytes);
            store.put_new(&object, body, None).await.expect("a put");
        }
    });
    let mut seams = world.seams();
    seams.open_store = Box::new(open_bucket);
    let mut argv: Vec<OsString> = [
        "kbf-l2-backfill",
        "--store-endpoint",
        fake.endpoint(),
        "--store-bucket",
        "tierstore-fake",
        "--pack-index",
        SOCKET_URL,
        "--scope",
        "old-manifests",
        "--mode",
        "apply",
        "--store-credentials-file",
    ]
    .into_iter()
    .map(OsString::from)
    .collect();
    argv.push(world.credentials.clone().into_os_string());
    let (mut out, mut err) = (Vec::new(), Vec::new());

    let code = main_with_seams(argv, &seams, &mut out, &mut err);

    assert_eq!(code, 0, "{}", String::from_utf8_lossy(&err));
    let out = String::from_utf8_lossy(&out);
    says(
        &out,
        "no time 0, written within 60 minutes 1, blobs 0, probed 2",
    );
    says(&out, "deleted 1 (21 bytes)");
    let held = fake.keys();
    assert!(!held.contains(&key(old)), "{held:?}");
    assert!(held.contains(&key(new)), "{held:?}");
    assert!(held.contains(&key(blob)), "{held:?}");
}

/// Asserts that the real listing refuses a prefix or a resume key the store cannot take as an
/// error of the call, sending nothing.
#[test]
fn the_real_listing_refuses_a_key_the_store_cannot_take() {
    let world = World::new("process-s3-refuse");
    let fake = s3_on_loopback();
    let lister = Stamped::new(Arc::new(fake.store(Capabilities::default())));

    world.runtime.block_on(async {
        let long = "p".repeat(2000);
        let prefix = lister.page(&long, None).await;
        assert!(matches!(prefix, Err(ObjectStoreError::Protocol(_))));
        let dots = lister.page("cas/l/", Some("cas/../l")).await;
        assert!(matches!(dots, Err(ObjectStoreError::Protocol(_))));
    });
    assert!(fake.requests().is_empty());
}
