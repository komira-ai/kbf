//! The purge of hosts' action-cache rows over a job service in the process
//! ([`FakeJobServer`]) and the in-memory action cache ([`MemoryPackIndex`]): which jobs are the
//! hosts' in the range, what a dry run lists and counts and an apply removes, and how the route
//! answers.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::body::Bytes;
use js_proto::v1::{ExecMode, Job, JobSpec, JobTimes, ListJobsResponse, Shape};
use kbf_job_client::fake::{FakeJobServer, Fault, Machine};
use kbf_pack_index::action::{ActionEntry, ActionPut, ActionStore};
use kbf_pack_index::memory::MemoryPackIndex;
use kbf_pack_index::{
    BlobDigest, Location, NewPack, PackIndex, PackIndexError, PackInfo, Recorded,
};
use kbf_state::ManualClock;
use prost::Message as _;
use tonic::Code;

use super::*;

/// The frontends' name the tests' jobs carry.
const FARM: &str = "farm";

/// The host that read wrong bytes, and one that did not.
const BAD: &str = "host-bad";
const GOOD: &str = "host-good";

/// The bearer of the route's tests.
const BEARER: &str = "purge-token-0123456789abcdef0123456789";

/// The action numbered `n`.
fn digest(n: u8) -> BlobDigest {
    BlobDigest {
        hash: [n; 32],
        size: 100,
    }
}

/// A job of the frontends `frontend` that runs `action` (none: arguments that name none).
fn spec(id: &str, frontend: &str, action: Option<u8>) -> JobSpec {
    let mut args = vec!["--tree".to_owned()];
    if let Some(n) = action {
        args.extend(["--action".to_owned(), text(&digest(n))]);
    }
    args.extend(["--lease".to_owned(), "7-1".to_owned()]);
    JobSpec {
        job_id: id.to_owned(),
        image: format!("task@sha256:{}", "a".repeat(64)),
        command: "/task".to_owned(),
        args,
        wall_limit_seconds: Some(600),
        labels: std::iter::once((FRONTEND_LABEL.to_owned(), frontend.to_owned())).collect(),
        ..JobSpec::default()
    }
}

/// A Linux host that fits every job of these tests.
fn machine() -> Machine {
    Machine {
        shape: Shape {
            cpu_millis: 16_000,
            memory_bytes: 64 << 30,
            gpus: 0,
            gpu_class: String::new(),
            disk_bytes: Some(1 << 40),
        },
        os: "linux".to_owned(),
        arch: "x86_64".to_owned(),
        exec: ExecMode::Container,
        xcodes: Vec::new(),
    }
}

/// 2026-12-01T00:00:00Z, in milliseconds since the epoch.
const DECEMBER_MS: u64 = 1_796_083_200_000;

/// A job service with the two hosts, its clock at [`DECEMBER_MS`].
async fn service() -> FakeJobServer {
    let fake = FakeJobServer::start().await.expect("a job service");
    fake.add_host(BAD, machine());
    fake.add_host(GOOD, machine());
    fake.advance(Duration::from_millis(DECEMBER_MS));
    fake
}

/// Records `spec` and runs it on `host`: started now.
fn run(fake: &FakeJobServer, spec: JobSpec, host: &str) {
    let id = spec.job_id.clone();
    fake.record(spec).expect("recorded");
    assert!(fake.place(&id, host), "{id} placed");
    assert!(fake.starting(&id), "{id} starting");
    assert!(fake.run(&id), "{id} running");
}

/// The in-memory action cache with a row for each action of `rows`.
fn cache(rows: &[u8]) -> Arc<MemoryPackIndex> {
    let index = Arc::new(MemoryPackIndex::new(Arc::new(ManualClock::default())));
    for n in rows {
        let put = index.put_action(&digest(*n), b"result", &[]);
        assert!(!put.expect("put").replaced);
    }
    index
}

/// The purge of the jobs of `clients` of the frontends [`FARM`] over `actions`.
fn purger(clients: Vec<Client>, actions: Arc<dyn ActionStore>) -> Purger {
    Purger::new(clients, FARM.to_owned(), Duration::from_secs(30), actions)
}

/// The actions of `index` that have a row, of `among`.
fn rows(index: &MemoryPackIndex, among: &[u8]) -> Vec<u8> {
    let held = |n: &&u8| index.get_action(&digest(**n)).expect("read").is_some();
    among.iter().filter(held).copied().collect()
}

/// The farm of the main tests: jobs on the bad host and the good one around a range of the
/// fake's clock, and the rows of their actions. Answers the range.
///
/// | job | host | ran | action | row |
/// |---|---|---|---|---|
/// | `before` | bad | ended before `since` | 1 | yes |
/// | `across` | bad | started before `since`, ended in the range | 2 | yes |
/// | `inside` | bad | in the range | 3 | yes |
/// | `good` | good | in the range | 4 | yes |
/// | `uncached` | bad | in the range | 5 | no |
/// | `other-farm` | bad | in the range, another farm's job | 6 | yes |
/// | `placed` | bad | placed in the range, never started | 7 | yes |
/// | `after` | bad | started at `until` | 8 | yes |
/// | `shared-bad`, `shared-good` | both | in the range | 9 | yes |
/// | `no-action` | bad | in the range, no `--action` | none | |
/// | `running` | bad | started in the range, not ended | 10 | yes |
/// | `inside-later` | bad | in the range, after `inside` | 3 | yes |
fn farm(fake: &FakeJobServer) -> Range {
    run(fake, spec("before", FARM, Some(1)), BAD);
    fake.advance(Duration::from_secs(10));
    assert!(fake.finish("before", 0));
    fake.advance(Duration::from_secs(5));
    run(fake, spec("across", FARM, Some(2)), BAD);
    fake.advance(Duration::from_secs(5));
    let since_ms = fake.now_ms();
    fake.advance(Duration::from_secs(10));
    for (id, frontend, action, host) in [
        ("inside", FARM, Some(3), BAD),
        ("good", FARM, Some(4), GOOD),
        ("uncached", FARM, Some(5), BAD),
        ("other-farm", "another-farm", Some(6), BAD),
        ("shared-bad", FARM, Some(9), BAD),
        ("shared-good", FARM, Some(9), GOOD),
        ("no-action", FARM, None, BAD),
        ("running", FARM, Some(10), BAD),
    ] {
        run(fake, spec(id, frontend, action), host);
    }
    fake.record(spec("placed", FARM, Some(7)))
        .expect("recorded");
    assert!(fake.place("placed", BAD));
    fake.advance(Duration::from_secs(5));
    run(fake, spec("inside-later", FARM, Some(3)), BAD);
    fake.advance(Duration::from_secs(5));
    for id in ["across", "inside", "inside-later", "good", "uncached"] {
        assert!(fake.finish(id, 0), "{id} finished");
    }
    for id in ["other-farm", "shared-bad", "shared-good", "no-action"] {
        assert!(fake.finish(id, 0), "{id} finished");
    }
    fake.advance(Duration::from_secs(10));
    let until_ms = fake.now_ms();
    run(fake, spec("after", FARM, Some(8)), BAD);
    Range { since_ms, until_ms }
}

/// Every action of [`farm`] that is cached.
const CACHED: [u8; 9] = [1, 2, 3, 4, 6, 7, 8, 9, 10];

/// The set of `hosts`.
fn hosts(hosts: &[&str]) -> BTreeSet<String> {
    hosts.iter().map(|h| (*h).to_owned()).collect()
}

/// A purge of [`BAD`] over `range`.
fn asked(range: Range, apply: bool) -> Asked {
    Asked {
        hosts: hosts(&[BAD]),
        range,
        apply,
    }
}

/// Asserts that a dry run counts the jobs the host ran in the range (one that crossed its
/// start and one still running among them), the actions they ran, and the ones with a row,
/// lists those rows with the latest job of each (of two jobs of one action, the one that
/// started later) and the time the row was written, and removes nothing. A job of the good
/// host, of another farm, one that ended before the range, one that started at its end and
/// one that never started are not counted; a job whose arguments name no action is counted
/// as such.
#[tokio::test]
async fn a_dry_run_lists_the_rows_of_the_hosts_actions_and_removes_nothing() {
    let fake = service().await;
    let range = farm(&fake);
    let index = cache(&CACHED);
    let purge = purger(vec![fake.client().expect("client")], index.clone());

    let report = purge.purge(&asked(range, false)).await.expect("purged");

    let entry = |n: u8, job: &str| Entry {
        action: text(&digest(n)),
        host: BAD.to_owned(),
        job: job.to_owned(),
        started_ms: fake
            .jobs()
            .iter()
            .find(|j| j.id == job)
            .and_then(|j| j.times.as_ref())
            .and_then(|t| t.started_at_ms)
            .expect("started"),
        written_us: index
            .get_action(&digest(n))
            .expect("read")
            .expect("a row")
            .written_us,
    };
    let farm_count = Count {
        jobs: 7,
        jobs_without_action: 1,
        actions: 5,
        cached: 4,
    };
    assert_eq!(
        report,
        Report {
            hosts: vec![BAD.to_owned()],
            since_ms: range.since_ms,
            until_ms: range.until_ms,
            applied: false,
            jobs: 7,
            jobs_without_action: 1,
            actions: 5,
            cached: 4,
            removed: 0,
            oldest_queued_ms: Some(DECEMBER_MS),
            by_host: vec![HostCount {
                host: BAD.to_owned(),
                count: farm_count,
                days: vec![DayCount {
                    day: "2026-12-01".to_owned(),
                    count: farm_count,
                }],
            }],
            entries: vec![
                entry(2, "across"),
                entry(3, "inside-later"),
                entry(9, "shared-bad"),
                entry(10, "running"),
            ],
            entries_truncated: false,
        }
    );
    assert_eq!(rows(&index, &CACHED), CACHED, "a dry run removed a row");
}

/// Asserts that an apply removes the rows of the actions the host ran in the range, the one
/// the good host also ran among them, and only those: the rows of the good host's, another
/// farm's, and the jobs outside the range stay. A second apply finds none of them cached and
/// removes nothing more.
#[tokio::test]
async fn an_apply_removes_only_the_rows_of_the_hosts_actions_and_repeats_as_a_no_op() {
    let fake = service().await;
    let range = farm(&fake);
    let index = cache(&CACHED);
    let purge = purger(vec![fake.client().expect("client")], index.clone());

    let report = purge.purge(&asked(range, true)).await.expect("purged");
    assert_eq!(
        (report.applied, report.cached, report.removed),
        (true, 4, 4)
    );
    assert_eq!(rows(&index, &CACHED), [1, 4, 6, 7, 8]);

    let again = purge.purge(&asked(range, true)).await.expect("purged");
    assert_eq!(
        (again.jobs, again.actions, again.cached, again.removed),
        (7, 5, 0, 0)
    );
    assert!(again.entries.is_empty());
    assert_eq!(rows(&index, &CACHED), [1, 4, 6, 7, 8]);
}

/// Asserts that the host's jobs are found with the client of each class: a job another
/// client submitted is listed only by that client, a job two listings return is counted
/// once, and the purge with both clients removes the rows of both clients' jobs.
#[tokio::test]
async fn the_jobs_of_every_class_client_are_listed() {
    let fake = service().await;
    let token = "release-client-token-0123456789abcdef";
    fake.add_client("release", token);
    let release = fake.client_with(token).expect("client");
    run(&fake, spec("default-job", FARM, Some(1)), BAD);
    let other = release
        .submit_job(spec("release-job", FARM, Some(2)))
        .await
        .expect("submitted");
    assert!(fake.place(&other.id, BAD) && fake.starting(&other.id) && fake.run(&other.id));
    let range = Range {
        since_ms: fake.now_ms(),
        until_ms: fake.now_ms() + 1,
    };
    let index = cache(&[1, 2]);

    let alone = purger(vec![fake.client().expect("client")], index.clone());
    let report = alone.purge(&asked(range, false)).await.expect("purged");
    assert_eq!((report.jobs, report.cached), (1, 1));

    let twice = vec![
        fake.client().expect("client"),
        fake.client().expect("client"),
    ];
    let report = purger(twice, index.clone())
        .purge(&asked(range, false))
        .await
        .expect("purged");
    assert_eq!(
        (report.jobs, report.actions),
        (1, 1),
        "a job two listings returned was counted twice"
    );

    let both = purger(vec![fake.client().expect("client"), release], index.clone());
    let report = both.purge(&asked(range, true)).await.expect("purged");
    assert_eq!((report.jobs, report.removed), (2, 2));
    assert_eq!(rows(&index, &[1, 2]), Vec::<u8>::new());
}

/// Asserts that a purge of several hosts counts each host, and each UTC day of each host,
/// apart: a job that started before the range counts on its first day, an action two hosts
/// ran counts for each of them and once in the totals, its entry names the host of the later
/// job, and a host asked for that ran no job is answered with zeros.
#[tokio::test]
async fn a_purge_of_several_hosts_counts_each_host_and_each_day() {
    let fake = FakeJobServer::start().await.expect("a job service");
    fake.add_host(BAD, machine());
    fake.add_host(GOOD, machine());
    fake.advance(Duration::from_millis(DECEMBER_MS - 10_000));
    run(&fake, spec("early", FARM, Some(1)), BAD);
    fake.advance(Duration::from_secs(10));
    let since_ms = fake.now_ms();
    run(&fake, spec("day-one", FARM, Some(2)), BAD);
    fake.advance(Duration::from_secs(24 * 60 * 60));
    run(&fake, spec("day-two", FARM, Some(3)), BAD);
    fake.advance(Duration::from_secs(1));
    run(&fake, spec("good-two", FARM, Some(3)), GOOD);
    run(&fake, spec("good-uncached", FARM, Some(4)), GOOD);
    for id in ["day-one", "day-two", "good-two", "good-uncached"] {
        assert!(fake.finish(id, 0), "{id} finished");
    }
    let range = Range {
        since_ms,
        until_ms: fake.now_ms() + 1,
    };
    let index = cache(&[1, 2, 3]);
    let purge = purger(vec![fake.client().expect("client")], index.clone());
    let asked = Asked {
        hosts: hosts(&[GOOD, "host-idle", BAD]),
        range,
        apply: false,
    };

    let report = purge.purge(&asked).await.expect("purged");

    let tally = |jobs, actions, cached| Count {
        jobs,
        jobs_without_action: 0,
        actions,
        cached,
    };
    let day = |day: &str, count| DayCount {
        day: day.to_owned(),
        count,
    };
    assert_eq!(report.hosts, [BAD, GOOD, "host-idle"]);
    assert_eq!((report.jobs, report.actions, report.cached), (5, 4, 3));
    assert_eq!(
        report.by_host,
        [
            HostCount {
                host: BAD.to_owned(),
                count: tally(3, 3, 3),
                days: vec![
                    day("2026-12-01", tally(2, 2, 2)),
                    day("2026-12-02", tally(1, 1, 1)),
                ],
            },
            HostCount {
                host: GOOD.to_owned(),
                count: tally(2, 2, 1),
                days: vec![day("2026-12-02", tally(2, 2, 1))],
            },
            HostCount {
                host: "host-idle".to_owned(),
                count: Count::default(),
                days: Vec::new(),
            },
        ]
    );
    let named: Vec<_> = report
        .entries
        .iter()
        .map(|e| (e.host.as_str(), e.job.as_str()))
        .collect();
    assert_eq!(
        named,
        [(BAD, "early"), (BAD, "day-one"), (GOOD, "good-two")]
    );
}

/// Asserts that a day is the UTC date of a time, and empty for a time past the year 9999.
#[test]
fn a_day_is_the_utc_date_of_a_time() {
    assert_eq!(day_of(DECEMBER_MS), "2026-12-01");
    assert_eq!(day_of(DECEMBER_MS - 1), "2026-11-30");
    assert_eq!(day_of(u64::MAX), "");
}

/// Asserts that a listing longer than one page is read to its end: every job of the host on
/// every page is counted and every row removed.
#[tokio::test]
async fn every_page_of_the_listing_is_read() {
    let fake = service().await;
    let jobs = u8::try_from(PAGE + 5).unwrap_or(u8::MAX);
    for n in 0..jobs {
        run(&fake, spec(&format!("job-{n}"), FARM, Some(n)), BAD);
    }
    let range = Range {
        since_ms: fake.now_ms(),
        until_ms: fake.now_ms() + 1,
    };
    let all: Vec<u8> = (0..jobs).collect();
    let index = cache(&all);
    let purge = purger(vec![fake.client().expect("client")], index.clone());

    let report = purge.purge(&asked(range, true)).await.expect("purged");

    assert_eq!(
        (report.jobs, report.removed),
        (u64::from(jobs), u64::from(jobs))
    );
    assert_eq!(rows(&index, &all), Vec::<u8>::new());
}

/// Asserts that a listing the service refuses ends the purge as the job service's failure,
/// naming it, before any row is read or removed.
#[tokio::test]
async fn a_refused_listing_removes_nothing() {
    let fake = service().await;
    let range = farm(&fake);
    let index = cache(&CACHED);
    let purge = purger(vec![fake.client().expect("client")], index.clone());
    fake.inject_on(
        "ListJobs",
        Fault::Status {
            code: Code::Unavailable,
            message: "the service is busy".to_owned(),
        },
    );

    let failed = purge.purge(&asked(range, true)).await;

    assert!(
        matches!(&failed, Err(PurgeError::JobService(why)) if why.starts_with("ListJobs: ")),
        "{failed:?}"
    );
    assert_eq!(rows(&index, &CACHED), CACHED);
}

/// Asserts that a page that does not come within the limit ends the purge as the job
/// service's failure, with the limit in its words.
#[tokio::test(start_paused = true)]
async fn a_page_that_does_not_come_ends_the_purge() {
    let fake = service().await;
    let index = cache(&[1]);
    let purge = Purger::new(
        vec![fake.client().expect("client")],
        FARM.to_owned(),
        Duration::from_millis(250),
        index,
    );
    fake.inject_on("ListJobs", Fault::Hang);
    let range = Range {
        since_ms: 1,
        until_ms: 2,
    };

    let failed = purge.purge(&asked(range, true)).await;

    assert_eq!(
        failed,
        Err(PurgeError::JobService(
            "a page of ListJobs took longer than 250 ms".to_owned()
        ))
    );
}

/// Asserts that a listing that gives the same page token twice is refused rather than read
/// for ever.
#[tokio::test]
async fn a_page_token_given_twice_ends_the_purge() {
    let fake = service().await;
    let page = ListJobsResponse {
        jobs: Vec::new(),
        next_page_token: "again".to_owned(),
    };
    for _ in 0..2 {
        fake.inject_on("ListJobs", Fault::Answer(Bytes::from(page.encode_to_vec())));
    }
    let purge = purger(vec![fake.client().expect("client")], cache(&[]));
    let range = Range {
        since_ms: 1,
        until_ms: 2,
    };

    let failed = purge.purge(&asked(range, false)).await;

    assert_eq!(
        failed,
        Err(PurgeError::JobService(
            "ListJobs gave the same page token twice".to_owned()
        ))
    );
}

/// An action cache that fails its `n`th delete and every read after `reads` reads; or one
/// whose rows go just before each delete (another remover got there first); or one whose
/// reads panic.
struct Breaks {
    inner: MemoryPackIndex,
    deletes_before: AtomicUsize,
    reads_before: AtomicUsize,
    odd: Odd,
}

/// How a [`Breaks`] goes wrong besides its counts.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Odd {
    No,
    RowsGoFirst,
    ReadsPanic,
}

impl Breaks {
    fn over(inner: &MemoryPackIndex, deletes: usize, reads: usize) -> Arc<Self> {
        Arc::new(Self {
            inner: inner.handle(),
            deletes_before: AtomicUsize::new(deletes),
            reads_before: AtomicUsize::new(reads),
            odd: Odd::No,
        })
    }

    fn odd(inner: &MemoryPackIndex, odd: Odd) -> Arc<Self> {
        Arc::new(Self {
            inner: inner.handle(),
            deletes_before: AtomicUsize::new(usize::MAX),
            reads_before: AtomicUsize::new(usize::MAX),
            odd,
        })
    }
}

/// Whether the counter has run out, counting this call.
fn spent(left: &AtomicUsize) -> bool {
    let n = left.load(Ordering::SeqCst);
    left.store(n.saturating_sub(1), Ordering::SeqCst);
    n == 0
}

impl PackIndex for Breaks {
    fn record_pack(&self, pack: &NewPack) -> Result<Recorded, PackIndexError> {
        self.inner.record_pack(pack)
    }
    fn pack(&self, key: &str) -> Result<Option<PackInfo>, PackIndexError> {
        self.inner.pack(key)
    }
    fn locate(&self, digests: &[BlobDigest]) -> Result<Vec<Option<Location>>, PackIndexError> {
        self.inner.locate(digests)
    }
    fn find_missing(&self, digests: &[BlobDigest]) -> Result<Vec<BlobDigest>, PackIndexError> {
        self.inner.find_missing(digests)
    }
    fn touch(&self, digests: &[BlobDigest]) -> Result<usize, PackIndexError> {
        self.inner.touch(digests)
    }
    fn dead_packs(&self, grace: Duration, limit: usize) -> Result<Vec<PackInfo>, PackIndexError> {
        self.inner.dead_packs(grace, limit)
    }
    fn unreferenced_keys(&self, keys: &[String]) -> Result<Vec<String>, PackIndexError> {
        self.inner.unreferenced_keys(keys)
    }
}

impl ActionStore for Breaks {
    fn get_action(&self, action: &BlobDigest) -> Result<Option<ActionEntry>, PackIndexError> {
        assert!(
            self.odd != Odd::ReadsPanic,
            "the action cache's read panicked"
        );
        if spent(&self.reads_before) {
            return Err(PackIndexError::NotMigrated);
        }
        self.inner.get_action(action)
    }
    fn put_action(
        &self,
        action: &BlobDigest,
        result: &[u8],
        packs: &[NewPack],
    ) -> Result<ActionPut, PackIndexError> {
        self.inner.put_action(action, result, packs)
    }
    fn delete_action(&self, action: &BlobDigest) -> Result<bool, PackIndexError> {
        if spent(&self.deletes_before) {
            return Err(PackIndexError::NotMigrated);
        }
        if self.odd == Odd::RowsGoFirst {
            self.inner.delete_action(action)?;
        }
        self.inner.delete_action(action)
    }
}

/// Asserts that a row another remover took between the read and the delete is counted as
/// cached and not as removed, and is gone all the same.
#[tokio::test]
async fn a_row_gone_before_its_delete_is_not_counted_removed() {
    let fake = service().await;
    let range = farm(&fake);
    let index = cache(&CACHED);
    let purge = purger(
        vec![fake.client().expect("client")],
        Breaks::odd(&index, Odd::RowsGoFirst),
    );

    let report = purge.purge(&asked(range, true)).await.expect("purged");

    assert_eq!((report.cached, report.removed), (4, 0));
    assert_eq!(rows(&index, &CACHED), [1, 4, 6, 7, 8]);
}

/// Asserts that a sweep that panics ends the purge as stopped part way, which may have
/// removed rows, not as a failure of the job service.
#[tokio::test]
async fn a_sweep_that_panics_ends_the_purge_as_stopped() {
    let fake = service().await;
    let range = farm(&fake);
    let index = cache(&CACHED);
    let purge = purger(
        vec![fake.client().expect("client")],
        Breaks::odd(&index, Odd::ReadsPanic),
    );

    let failed = purge.purge(&asked(range, true)).await;

    assert!(
        matches!(&failed, Err(PurgeError::Stopped(why)) if why.contains("panic")),
        "{failed:?}"
    );
    assert_eq!(rows(&index, &CACHED), CACHED);
}

/// Asserts that a listed job with no times is neither counted nor taken as the oldest queued.
#[test]
fn a_job_with_no_times_is_not_counted() {
    let mut ran = Ran::default();
    let job = Job {
        id: "untimed".to_owned(),
        host_id: BAD.to_owned(),
        ..Job::default()
    };
    let range = Range {
        since_ms: 0,
        until_ms: u64::MAX,
    };
    ran.note(&job, &hosts(&[BAD]), range);
    assert_eq!((ran.jobs, ran.oldest_queued_ms), (0, None));
    assert!(ran.tallies.is_empty());
}

/// Asserts that an action cache that fails part way through an apply ends the purge with the
/// count of the rows it had removed, and that a read that fails ends it with none removed;
/// repeating the purge over a working cache then removes the rest.
#[tokio::test]
async fn an_action_cache_that_fails_says_how_many_rows_were_removed() {
    let fake = service().await;
    let range = farm(&fake);
    let index = cache(&CACHED);
    let client = || vec![fake.client().expect("client")];
    let why = PackIndexError::NotMigrated.to_string();

    let deletes = purger(client(), Breaks::over(&index, 1, usize::MAX));
    let failed = deletes.purge(&asked(range, true)).await;
    assert_eq!(
        failed,
        Err(PurgeError::Store {
            removed: 1,
            why: why.clone()
        })
    );
    assert_eq!(rows(&index, &CACHED), [1, 3, 4, 6, 7, 8, 9, 10]);

    let reads = purger(client(), Breaks::over(&index, usize::MAX, 0));
    let failed = reads.purge(&asked(range, true)).await;
    assert_eq!(failed, Err(PurgeError::Store { removed: 0, why }));

    let report = purger(client(), index.clone())
        .purge(&asked(range, true))
        .await
        .expect("purged");
    assert_eq!(report.removed, 3);
    assert_eq!(rows(&index, &CACHED), [1, 4, 6, 7, 8]);
}

/// Asserts that an answer lists at most [`ENTRIES_LISTED`] rows, says it was cut, and counts
/// every row; a list of exactly the limit does not say it was cut.
#[test]
fn an_answer_lists_at_most_its_limit_of_rows() {
    let index = MemoryPackIndex::new(Arc::new(ManualClock::default()));
    let mut ran = BTreeMap::new();
    for n in 0..=ENTRIES_LISTED {
        let action = BlobDigest {
            hash: [7; 32],
            size: count(n),
        };
        index.put_action(&action, b"r", &[]).expect("put");
        let latest = Latest {
            host: BAD.to_owned(),
            job: format!("job-{n}"),
            started_ms: 1,
        };
        ran.insert(action, latest);
    }
    let swept = sweep(&index, &ran, false).expect("swept");
    assert_eq!(swept.cached, count(ENTRIES_LISTED) + 1);
    assert_eq!(swept.entries.len(), ENTRIES_LISTED);
    assert!(swept.truncated, "a list cut at its limit did not say so");
    ran.pop_last();
    let swept = sweep(&index, &ran, false).expect("swept");
    assert_eq!(swept.entries.len(), ENTRIES_LISTED);
    assert!(
        !swept.truncated,
        "a list of exactly its limit said it was cut"
    );
}

/// A job of `host` with `times`.
fn timed(host: &str, started: Option<u64>, ended: Option<u64>) -> Job {
    Job {
        host_id: host.to_owned(),
        times: Some(JobTimes {
            queued_at_ms: 1,
            placed_at_ms: Some(1),
            started_at_ms: started,
            ended_at_ms: ended,
        }),
        ..Job::default()
    }
}

/// Asserts which runs are in `[since, until)`: one that ends at `since` or starts just
/// before `until` is, one that ends just before `since` or starts at `until` is not, one not
/// ended is from its start on, and a job that never started, has no times, or is the host's
/// of no host asked for is not.
#[test]
fn a_run_is_in_the_range_when_it_overlaps_it() {
    let range = Range {
        since_ms: 100,
        until_ms: 200,
    };
    let cases = [
        (timed(BAD, Some(50), Some(100)), Some(50)),
        (timed(BAD, Some(199), Some(300)), Some(199)),
        (timed(BAD, Some(50), Some(99)), None),
        (timed(BAD, Some(200), Some(300)), None),
        (timed(BAD, Some(10), None), Some(10)),
        (timed(BAD, Some(200), None), None),
        (timed(BAD, None, None), None),
        (timed(GOOD, Some(150), Some(160)), None),
        (timed("host-other", Some(150), Some(160)), None),
        (
            Job {
                host_id: BAD.to_owned(),
                ..Job::default()
            },
            None,
        ),
    ];
    for (job, want) in cases {
        assert_eq!(ran_in(&job, &hosts(&[BAD]), range), want, "{:?}", job.times);
    }
    let both = hosts(&[BAD, GOOD]);
    assert_eq!(
        ran_in(&timed(GOOD, Some(150), None), &both, range),
        Some(150)
    );
    assert_eq!(
        ran_in(&timed("host-other", Some(150), None), &both, range),
        None
    );
}

/// Asserts that a job's action is the digest after `--action`, and that a job with no spec,
/// no `--action`, nothing after it, or a digest that does not parse names none.
#[test]
fn the_action_of_a_job_is_the_digest_after_its_action_flag() {
    let job = |args: &[&str]| Job {
        spec: Some(JobSpec {
            args: args.iter().map(|a| (*a).to_owned()).collect(),
            ..JobSpec::default()
        }),
        ..Job::default()
    };
    let named = text(&digest(4));
    let lettered = text(&BlobDigest {
        hash: [0xab; 32],
        size: 100,
    });
    assert_eq!(
        action_of(&job(&["--tree", "--action", &named, "--lease", "1-0"])),
        Some(digest(4))
    );
    assert!(action_of(&job(&["--action", &lettered])).is_some());
    for args in [
        &["--tree"][..],
        &["--action"][..],
        &["--action", "not-a-digest"][..],
        &["--action", &lettered.to_uppercase()][..],
    ] {
        assert_eq!(action_of(&job(args)), None, "{args:?}");
    }
    assert_eq!(action_of(&Job::default()), None);
}

/// Asserts that a body is read with its defaults and with an offset, and that each wrong body
/// is refused with its reason: not JSON, an unknown field, a missing field, no host, an empty
/// host, a time that is not RFC 3339 (a date with no time among them), and a range that is
/// empty. A host named twice is asked for once.
#[test]
fn a_body_is_parsed_or_refused_with_its_reason() {
    let parsed = Asked::parse(
        concat!(
            r#"{"hosts":["h2","h1","h2"],"since":"2026-12-01T00:00:00Z","#,
            r#""until":"2026-12-01T00:00:02.5Z"}"#
        )
        .as_bytes(),
    );
    assert_eq!(
        parsed,
        Ok(Asked {
            hosts: hosts(&["h1", "h2"]),
            range: Range {
                since_ms: DECEMBER_MS,
                until_ms: DECEMBER_MS + 2500,
            },
            apply: false,
        })
    );
    let applied = Asked::parse(
        concat!(
            r#"{"hosts":["h"],"since":"2026-12-01T00:00:00Z","#,
            r#""until":"2026-12-01T02:00:00+01:00","apply":true}"#
        )
        .as_bytes(),
    );
    assert_eq!(
        applied.map(|a| (a.apply, a.range.until_ms)),
        Ok((true, DECEMBER_MS + 3_600_000))
    );
    let shape = "the body is {\"hosts\", \"since\", \"until\"} and may have \"apply\": ";
    for (body, starts) in [
        (&b"not json"[..], shape),
        (
            br#"{"hosts":["h"],"since":"x","until":"y","extra":1}"#,
            shape,
        ),
        (br#"{"hosts":["h"],"since":"2026-12-01T00:00:00Z"}"#, shape),
        (br#"{"host":"h","since":"x","until":"y"}"#, shape),
    ] {
        let refused = Asked::parse(body).expect_err("refused");
        assert!(refused.starts_with(starts), "{refused}");
    }
    let since = "2026-12-01T00:00:00Z";
    for (named, from, to, why) in [
        (&[][..], since, since, "the body names no host".to_owned()),
        (&["h", ""][..], since, since, "a host is empty".to_owned()),
        (
            &["h"][..],
            "yesterday",
            since,
            "since is not an RFC 3339 time, such as 2026-12-01T00:00:00Z: \"yesterday\"".to_owned(),
        ),
        (
            &["h"][..],
            since,
            "2026-12-02",
            "until is not an RFC 3339 time, such as 2026-12-01T00:00:00Z: \"2026-12-02\""
                .to_owned(),
        ),
        (
            &["h"][..],
            since,
            since,
            format!("since ({since}) is not before until ({since})"),
        ),
    ] {
        let body = serde_json::json!({ "hosts": named, "since": from, "until": to });
        let body = serde_json::to_vec(&body).expect("json");
        assert_eq!(Asked::parse(&body), Err(why));
    }
}

#[path = "purge_route_tests.rs"]
mod route;

#[path = "purge_page_tests.rs"]
mod page;
