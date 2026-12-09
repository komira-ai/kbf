//! How long a page of the purge's listing may take: a busy job service answers a page in
//! minutes, not in the seconds the executor gives its own calls. The service answers on the
//! paused Tokio clock ([`Fault::Late`], [`Fault::Hang`]), so each outcome is decided by the
//! durations alone.

use std::time::Duration;

use kbf_job_client::Config as ClientConfig;
use kbf_job_client::fake::Fault;

use super::{BAD, CACHED, FARM, asked, cache, farm, rows, run, service, spec};
use crate::executor::Config as ExecutorConfig;
use crate::purge::{PAGE, PAGE_LIMIT, PurgeError, Purger, Range};

/// The error a page that has not come within [`PAGE_LIMIT`] ends the purge with.
fn not_come() -> PurgeError {
    PurgeError::JobService(format!(
        "a page of ListJobs took longer than {} ms",
        PAGE_LIMIT.as_millis()
    ))
}

/// Asserts that a page the job service answers just inside [`PAGE_LIMIT`], later than both
/// the executor's call limit and the job client's own deadline, is waited for: the purge
/// answers the same report as it does when the page comes at once, and a dry run removes
/// nothing. Catches a purge whose page is held to the executor's call limit (the `502`
/// "took longer than 5000 ms" of a busy service), or to the client's deadline.
#[tokio::test(start_paused = true)]
async fn a_page_later_than_the_executors_limit_completes_the_purge() {
    let fake = service().await;
    let range = farm(&fake);
    let index = cache(&CACHED);
    let client = fake.client().expect("client");
    let purge = Purger::new(vec![client], FARM.to_owned(), PAGE_LIMIT, index.clone());
    let late = PAGE_LIMIT - Duration::from_secs(1);
    assert!(late > ExecutorConfig::new(FARM).call_timeout);
    assert!(late > ClientConfig::CONNECT_TIMEOUT + ClientConfig::REQUEST_TIMEOUT);
    let at_once = purge.purge(&asked(range, false)).await.expect("purged");

    fake.inject_on("ListJobs", Fault::Late(late));
    let waited = purge.purge(&asked(range, false)).await.expect("purged");

    assert_eq!(waited, at_once);
    assert_eq!((waited.jobs, waited.cached), (7, 4));
    assert_eq!(rows(&index, &CACHED), CACHED, "a dry run removed a row");
}

/// Asserts that a page that never comes, and one that comes just after [`PAGE_LIMIT`], each
/// end the purge at the limit as the job service's failure, with the limit in its words, and
/// that an apply then removes nothing. Catches a purge that waits for ever on a page, and a
/// client deadline that ends a page before the page's own limit does (its error would name
/// the client's deadline, not the limit).
#[tokio::test(start_paused = true)]
async fn a_page_that_does_not_come_within_the_page_limit_ends_the_purge() {
    let fake = service().await;
    let range = farm(&fake);
    let index = cache(&CACHED);
    let client = fake.client().expect("client");
    let purge = Purger::new(vec![client], FARM.to_owned(), PAGE_LIMIT, index.clone());

    for fault in [
        Fault::Hang,
        Fault::Late(PAGE_LIMIT + Duration::from_secs(1)),
    ] {
        fake.inject_on("ListJobs", fault.clone());

        let failed = purge.purge(&asked(range, true)).await;

        assert_eq!(failed, Err(not_come()), "{fault:?}");
        assert_eq!(rows(&index, &CACHED), CACHED, "{fault:?}");
    }
}

/// Asserts that the purge a frontend serves (`Purger::of`, over its executor) holds each page
/// to [`PAGE_LIMIT`], not to the executor's own call limit, over the executor's one client.
/// Catches the purge built over the executor's call limit, which ended every page of
/// a busy job service at 5 s.
#[tokio::test]
async fn the_purge_a_frontend_serves_holds_a_page_to_the_page_limit() {
    let rig = crate::executor::tests::Rig::start().await;
    assert_ne!(rig.cfg.call_timeout, PAGE_LIMIT);

    let purge = Purger::of(&rig.exec, cache(&[]));

    assert_eq!(purge.limit, PAGE_LIMIT);
    assert_eq!(purge.clients.len(), 1);
}

/// Asserts the log line of a purge's listing: over two pages, the first answered 7 s late and
/// the second 3 s late on the paused clock, it says two pages, the jobs on both, the slower
/// page's 7000 ms and the 10000 ms of the two together. Catches a count of the pages or
/// jobs that is off, a slowest page that is the last page's or the first's whatever their
/// times, and a total that is not the sum of the pages.
#[tokio::test(start_paused = true)]
async fn a_purge_logs_the_pages_of_its_listing_and_how_long_they_took() {
    let fake = service().await;
    let jobs = u8::try_from(PAGE + 5).unwrap_or(u8::MAX);
    for n in 0..jobs {
        run(&fake, spec(&format!("job-{n}"), FARM, Some(n)), BAD);
    }
    let range = Range {
        since_ms: fake.now_ms(),
        until_ms: fake.now_ms() + 1,
    };
    let client = fake.client().expect("client");
    let purge = Purger::new(vec![client], FARM.to_owned(), PAGE_LIMIT, cache(&[]));
    fake.inject_on("ListJobs", Fault::Late(Duration::from_secs(7)));
    fake.inject_on("ListJobs", Fault::Late(Duration::from_secs(3)));
    let log = crate::test_log::capture();

    let report = purge.purge(&asked(range, false)).await.expect("purged");

    assert_eq!(report.jobs, u64::from(jobs));
    let text = log.text();
    let listed: Vec<&str> = text
        .lines()
        .filter(|line| line.contains("the jobs of a purge listed from the job service"))
        .collect();
    assert_eq!(listed.len(), 1, "{text}");
    let fields = format!("pages=2 jobs={jobs} slowest_page_ms=7000 listing_ms=10000");
    assert!(listed[0].ends_with(&fields), "{text}");
}
