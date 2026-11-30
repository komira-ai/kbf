//! The small parts: the pace, the clocks, the store adapter, the report and the errors.

use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use futures::stream;
use kbf_front::action_tree::Sleeper;
use kbf_front::large_backfill::LargeStore;
use kbf_l2_backfill::Error;
use kbf_l2_backfill::pace::{Clock, Pace, SystemClock, TokioSleeper};
use kbf_l2_backfill::report::{Backfill, MAX_PROBLEMS};
use kbf_l2_backfill::store::{Bucket, Lister};
use kbf_objstore::{
    BodyStream, Capabilities, MemoryStore, ObjectKey, ObjectStore as _, ObjectStoreError,
};

use crate::support::{Naps, StepClock};

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime")
}

/// Asserts the sequence of waits a pace asks for: none before the first, the spacing after.
#[test]
fn a_pace_waits_the_spacing_after_the_first() {
    let clock = Arc::new(StepClock::default());
    let naps = Naps {
        waits: Default::default(),
        clock: clock.clone(),
    };
    let mut pace = Pace::new(NonZeroU32::new(10));

    runtime().block_on(async {
        for _ in 0..3 {
            pace.wait(clock.as_ref(), &naps).await;
        }
    });

    assert_eq!(naps.waits(), vec![Duration::from_millis(100); 2]);
}

/// Asserts that the system clock does not go back, and that the tokio sleeper completes.
#[test]
fn the_system_clock_is_monotonic_and_the_sleeper_completes() {
    let clock = SystemClock::default();
    let first = clock.now();
    let second = clock.now();
    assert!(second >= first);

    runtime().block_on(async { TokioSleeper.sleep(Duration::ZERO).await });
}

fn key(text: &str) -> ObjectKey {
    ObjectKey::new(text).expect("a key")
}

/// Asserts that the store adapter writes create-only, reads lengths and ranges, and refuses a
/// read of no bytes.
#[test]
fn the_store_adapter_puts_measures_and_reads_ranges() {
    let bucket = Bucket::new(Arc::new(MemoryStore::new(Capabilities::default())));
    let object = key("cas/l/x");

    runtime().block_on(async {
        assert_eq!(bucket.len(&object).await.expect("len"), None);
        let body: BodyStream = Box::pin(stream::iter([Ok(Bytes::from_static(b"hello world"))]));
        bucket.put(&object, 11, body).await.expect("a put");
        assert_eq!(bucket.len(&object).await.expect("len"), Some(11));
        let piece = bucket.read_range(&object, 6, 5).await.expect("a range");
        assert_eq!(&piece[..], b"world");
        let none = bucket.read_range(&object, 0, 0).await;
        assert!(matches!(none, Err(ObjectStoreError::Unsupported(_))));
        let missing = bucket.read_range(&key("cas/l/y"), 0, 1).await;
        assert!(matches!(missing, Err(ObjectStoreError::NotFound(_))));
    });
}

/// Asserts that a report lists at most the first `MAX_PROBLEMS` problems.
#[test]
fn a_report_lists_the_first_hundred_problems() {
    let mut report = Backfill::default();

    for at in 0..MAX_PROBLEMS + 5 {
        report.problem(&format!("{at}"), "failed", "x".to_owned());
    }

    assert_eq!(report.problems.len(), MAX_PROBLEMS);
    assert_eq!(report.problems[0].tree, "0");
}

/// Asserts the exit status of each kind of end.
#[test]
fn a_refusal_is_status_2_and_a_failure_status_1() {
    assert_eq!(Error::refused("x").code(), 2);
    assert_eq!(Error::failed("x").code(), 1);
    let io = Error::from(std::io::Error::other("disk"));
    assert_eq!(io.code(), 1);
    assert_eq!(io.to_string(), "failed: disk");
}

/// Asserts that a file written whole lands under its name with nothing left beside it, and that
/// a rename that fails (the name is a directory) leaves no temporary file behind.
#[test]
fn a_file_is_written_whole_and_a_failed_rename_leaves_no_temporary_file() {
    let world = crate::support::World::new("units-atomic");
    let path = world.path("report.json");

    kbf_l2_backfill::files::write_atomic(&path, b"{}").expect("written");

    assert_eq!(std::fs::read(&path).expect("read"), b"{}");
    assert!(!world.path("report.json.tmp").exists());
    let taken = world.path("taken");
    std::fs::create_dir(&taken).expect("a directory");
    std::fs::write(taken.join("inside"), b"x").expect("a file in it");

    let failed = kbf_l2_backfill::files::write_atomic(&taken, b"{}");

    assert!(failed.is_err());
    assert!(
        !world.path("taken.tmp").exists(),
        "the temporary file is removed"
    );
}

fn names(page: &kbf_l2_backfill::store::Listing) -> Vec<&str> {
    page.objects.iter().map(|o| o.key.as_str()).collect()
}

/// Asserts that the lister returns the keys under a prefix only, in key order with their sizes,
/// starting after a key that may not exist, and says whether keys follow.
#[test]
fn the_lister_pages_a_prefix_in_key_order_after_a_key() {
    let store = Arc::new(MemoryStore::new(Capabilities::default()));
    let bucket = Bucket::new(Arc::clone(&store));

    runtime().block_on(async {
        for name in ["cas/l/c", "cas/l/a", "cas/l/b", "cas/l2/a", "cas/m/z"] {
            let body = Bytes::from_static(b"xyz");
            store.put_new(&key(name), body, None).await.expect("a put");
        }

        let all = bucket.page("cas/l/", None).await.expect("a page");
        assert_eq!(names(&all), ["cas/l/a", "cas/l/b", "cas/l/c"]);
        assert!(all.objects.iter().all(|o| o.size == 3));
        assert!(!all.more);

        let after = bucket
            .page("cas/l/", Some("cas/l/a"))
            .await
            .expect("a page");
        assert_eq!(names(&after), ["cas/l/b", "cas/l/c"]);

        let between = bucket
            .page("cas/l/", Some("cas/l/bb"))
            .await
            .expect("a page");
        assert_eq!(names(&between), ["cas/l/c"]);

        let none = bucket
            .page("cas/l/", Some("cas/l/c"))
            .await
            .expect("a page");
        assert!(none.objects.is_empty() && !none.more);
    });
}

/// Asserts that a prefix of more than 1000 keys comes in a page of 1000 that says more follow,
/// and then the rest.
#[test]
fn the_lister_pages_at_a_thousand_keys() {
    let store = Arc::new(MemoryStore::new(Capabilities::default()));
    let bucket = Bucket::new(Arc::clone(&store));

    runtime().block_on(async {
        for at in 0..1001 {
            let body = Bytes::from_static(b"x");
            let name = format!("cas/l/{at:05}");
            store.put_new(&key(&name), body, None).await.expect("a put");
        }

        let first = bucket.page("cas/l/", None).await.expect("a page");
        assert_eq!(first.objects.len(), 1000);
        assert!(first.more);
        let last = first.objects.last().expect("a key").key.as_str().to_owned();
        let second = bucket.page("cas/l/", Some(&last)).await.expect("a page");
        assert_eq!(names(&second), ["cas/l/01000"]);
        assert!(!second.more);
    });
}

/// Asserts that a prefix or a resume key the store cannot take is an error of the call.
#[test]
fn the_lister_refuses_a_key_the_store_cannot_take() {
    let bucket = Bucket::new(Arc::new(MemoryStore::new(Capabilities::default())));

    runtime().block_on(async {
        let long = "p".repeat(2000);
        let prefix = bucket.page(&long, None).await;
        assert!(matches!(prefix, Err(ObjectStoreError::Protocol(_))));
        let dots = bucket.page("cas/l/", Some("cas/../l")).await;
        assert!(matches!(dots, Err(ObjectStoreError::Protocol(_))));
    });
}
