//! `POST /v1/actions/purge-host` ([`PURGE_HOST`]): the action-cache rows of the actions that
//! the jobs placed on one or more hosts ran in a time range, listed, and with `"apply": true`
//! removed, so that the next build that needs one of those actions runs it again
//! (`docs/api.md`). The answer counts them for each host and each UTC day too.
//!
//! What it is for: a host that served its jobs wrong bytes (an input file read as zeros) leaves
//! the result of each action that read them and still exited 0 in the cache under the action's
//! own digest, and every later build of that action, on any host, is served the wrong output.
//! Nothing expires such a row.
//!
//! **Where the host comes from.** An action-cache row names no host and no job. The job
//! service does: every job kbf submits carries the action it runs (`--action <hash>/<size>`
//! in its arguments, [`crate::executor`]), and the service's record of the job names the
//! host it was placed on (`host_id`) and when it started and ended. So the jobs are listed
//! from the job service ([`Purger::ran`]):
//!
//! - with the client of each class that has its own, the default first: a client lists only
//!   the jobs it submitted;
//! - with the label that names this farm's frontends, so another farm's jobs are not read;
//! - queued from [`LOOKBACK_MS`] before the range's start up to its end: a job queued
//!   earlier than that and still running in the range is not listed.
//!
//! A job is a host's in the range when its `host_id` is that host and it ran at some time in
//! `[since, until)`: it started before `until`, and it ended at or after `since` or has not
//! ended. A job that never started ran nothing and is not counted. A job that has not ended
//! writes its row when it ends, after the purge: purge again once the host's jobs have ended
//! (a cordoned host starts none). A job's day is the UTC day it started, or the range's first
//! day for a job that started before the range. The service keeps a job
//! for its retention window after the job ends (seven days unless it is configured
//! otherwise), so the answer says how far back the listing reached (`oldest_queued_ms`, the
//! earliest queued time of any job listed).
//!
//! **What is removed** ([`sweep`]): the row of every action such a job ran, whoever wrote it
//! last. A row that a later run on another host wrote is removed too and costs that action
//! one more run, which is the safe side for a cache whose rows name no writer. An action with
//! no row (it exited non-zero, asked not to be cached, or its row is gone already) is counted
//! and changes nothing. Only the row goes: the packs and blobs its result names stay, as
//! [`ActionStore::delete_action`] says.
//!
//! **A dry run by default.** Without `"apply": true` nothing is removed, and the answer lists
//! what would be. The listing only reads, but it reads with the frontend's job service
//! credentials, so it passes the whole write gate ([`crate::api::gate`]) as a write does.
//! The answer lists at most [`ENTRIES_LISTED`] rows; its counts cover them all.
//!
//! **Where it is served.** By a frontend with an executor whose action cache is the Postgres
//! table (a frontend with no `--storage`). Any other server answers `409`: its action cache,
//! if it has one, is on storage nodes, which this does not reach.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::post;
use js_proto::v1::{Job, ListJobsRequest};
use kbf_job_client::Client;
use kbf_pack_index::action::ActionStore;
use kbf_pack_index::{BlobDigest, PackIndexError};
use kbf_types::{Digest, DigestFunction};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::api::{error, gate, json};
use crate::executor::{Executor, FRONTEND_LABEL};
use crate::proxy_auth::Caller;
use crate::token::ApiToken;

/// The path of `POST /v1/actions/purge-host`, re-exported as `api::PURGE_HOST`.
pub const PURGE_HOST: &str = "/v1/actions/purge-host";

/// How long before the range's start the listing begins: a job queued a day before the range
/// and still running in it is found.
pub(crate) const LOOKBACK_MS: u64 = 24 * 60 * 60 * 1000;

/// The most rows an answer lists. Its counts cover every row: at about 150 bytes a row this
/// keeps the answer well under what `kbf cluster` reads.
pub(crate) const ENTRIES_LISTED: usize = 1000;

/// The most jobs one page of the listing asks for: the executor's own page
/// (`crate::executor::follow`), well under the client's 4 MiB cap. A smaller page is no
/// cheaper for the job service: it reads its job table in windows of 1000 rows whatever the
/// page size, and applies the label and time filters to the rows it has read.
const PAGE: u32 = 250;

/// The most one page of the listing may take. A purge is an operator's call, not the
/// executor's hot path (whose call limit, `--executor-call-timeout-secs`, is seconds), and a
/// busy job service is slow to answer one. The job service of this writing filters by label
/// and time only after it has read the rows (komira-ai/jobscheduler#1437): a page reads one
/// or more windows of its whole job table, and each read may wait for a place among the
/// service's store calls and then for its database, so a page the service is still working
/// on can take minutes. A page later than this is not coming, and ends the
/// purge as the job service's failure with nothing removed. `kbf cluster purge-host` waits
/// an hour for the whole answer.
pub(crate) const PAGE_LIMIT: Duration = Duration::from_secs(10 * 60);

/// The answer of a server that cannot purge.
const NOT_HERE: &str = "this server cannot purge hosts' results: it is served by a frontend \
                        with an executor whose action cache is the Postgres table (no --storage)";

/// What the purge lists and removes with: the job service and the action cache.
pub(crate) struct Purger {
    /// The client of each class with its own, the default first.
    clients: Vec<Client>,
    /// The frontends' name, the value of [`FRONTEND_LABEL`] on each of their jobs.
    frontend: String,
    /// The most one page of the listing may take ([`PAGE_LIMIT`] when it serves).
    limit: Duration,
    /// The action cache table.
    actions: Arc<dyn ActionStore>,
}

impl Purger {
    /// The purge over `executor`'s job service clients and the action cache `actions`, each
    /// page of the listing within [`PAGE_LIMIT`].
    pub(crate) fn of(executor: &Executor, actions: Arc<dyn ActionStore>) -> Self {
        let inner = executor.inner();
        let clients = &inner.deps.clients;
        let each = clients.classes().into_iter();
        Self::new(
            each.map(|class| clients.client(class).clone()).collect(),
            inner.cfg.frontend.clone(),
            inner.cfg.call_timeout.min(PAGE_LIMIT),
            actions,
        )
    }

    /// The purge over `clients`, for the jobs labelled `frontend`, each page of the listing
    /// within `limit`, of the rows of `actions`. Each client's calls are given a deadline
    /// past `limit` ([`client_deadline`]), so that a page is limited by `limit` alone and
    /// not by the client's own deadline, which is the executor's.
    pub(crate) fn new(
        clients: Vec<Client>,
        frontend: String,
        limit: Duration,
        actions: Arc<dyn ActionStore>,
    ) -> Self {
        let deadline = client_deadline(limit);
        Self {
            clients: clients
                .into_iter()
                .map(|client| client.with_deadline(deadline))
                .collect(),
            frontend,
            limit,
            actions,
        }
    }

    /// The rows of the actions `asked`'s hosts ran in its range, removed when it applies.
    ///
    /// # Errors
    /// [`PurgeError::JobService`] when a listing fails (nothing has been removed);
    /// [`PurgeError::Store`] when the action cache fails, with the rows removed before it did;
    /// [`PurgeError::Stopped`] when the sweep of the action cache stopped part way.
    pub(crate) async fn purge(&self, asked: &Asked) -> Result<Report, PurgeError> {
        let ran = self.ran(&asked.hosts, asked.range).await?;
        let actions = Arc::clone(&self.actions);
        let apply = asked.apply;
        let (ran, swept) = tokio::task::spawn_blocking(move || {
            let swept = sweep(actions.as_ref(), &ran.actions, apply);
            (ran, swept)
        })
        .await
        .map_err(|e| PurgeError::Stopped(e.to_string()))?;
        let swept = swept?;
        Ok(Report {
            hosts: asked.hosts.iter().cloned().collect(),
            since_ms: asked.range.since_ms,
            until_ms: asked.range.until_ms,
            applied: apply,
            jobs: ran.jobs,
            jobs_without_action: ran.without_action,
            actions: count(ran.actions.len()),
            cached: swept.cached,
            removed: swept.removed,
            oldest_queued_ms: ran.oldest_queued_ms,
            by_host: by_host(&asked.hosts, &ran.tallies, &swept.rows),
            entries: swept.entries,
            entries_truncated: swept.truncated,
        })
    }

    /// The jobs of `hosts` in `range`, from every page of each client's listing.
    async fn ran(&self, hosts: &BTreeSet<String>, range: Range) -> Result<Ran, PurgeError> {
        let mut ran = Ran::default();
        for client in &self.clients {
            let mut filter = ListJobsRequest {
                labels: std::iter::once((FRONTEND_LABEL.to_owned(), self.frontend.clone()))
                    .collect(),
                queued_after_ms: Some(range.since_ms.saturating_sub(LOOKBACK_MS)),
                queued_before_ms: Some(range.until_ms),
                page_size: PAGE,
                ..ListJobsRequest::default()
            };
            let mut tokens = BTreeSet::new();
            loop {
                let began = tokio::time::Instant::now();
                let page = tokio::time::timeout(self.limit, client.list_jobs(filter.clone()))
                    .await
                    .map_err(|_| {
                        PurgeError::JobService(format!(
                            "a page of ListJobs took longer than {} ms",
                            self.limit.as_millis()
                        ))
                    })?
                    .map_err(|e| PurgeError::JobService(format!("ListJobs: {e}")))?;
                ran.paged(page.jobs.len(), began.elapsed());
                for job in &page.jobs {
                    ran.note(job, hosts, range);
                }
                if page.next_page_token.is_empty() {
                    break;
                }
                if !tokens.insert(page.next_page_token.clone()) {
                    return Err(PurgeError::JobService(
                        "ListJobs gave the same page token twice".to_owned(),
                    ));
                }
                filter.page_token = page.next_page_token;
            }
        }
        tracing::info!(
            pages = ran.pages,
            jobs = ran.listed,
            slowest_page_ms = millis(ran.slowest_page),
            listing_ms = millis(ran.listing),
            "the jobs of a purge listed from the job service"
        );
        Ok(ran)
    }
}

/// The deadline given to each client of a purge whose pages are limited to `limit`: the
/// client's connect timeout past it, so that the page's own limit is what ends a page.
fn client_deadline(_limit: Duration) -> Duration {
    kbf_job_client::Config::CONNECT_TIMEOUT + kbf_job_client::Config::REQUEST_TIMEOUT
}

/// `duration` in whole milliseconds, for a log line.
fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// A time range, `[since_ms, until_ms)` in milliseconds since the epoch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Range {
    pub(crate) since_ms: u64,
    pub(crate) until_ms: u64,
}

/// A purge as the body of the call asked for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Asked {
    pub(crate) hosts: BTreeSet<String>,
    pub(crate) range: Range,
    pub(crate) apply: bool,
}

/// The body of `POST /v1/actions/purge-host`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Body {
    hosts: Vec<String>,
    since: String,
    until: String,
    #[serde(default)]
    apply: bool,
}

impl Asked {
    /// The purge `body` asks for.
    ///
    /// # Errors
    /// The body is not the JSON object of [`Body`], it names no host or an empty one, a time
    /// is not RFC 3339, or `since` is not before `until`: the reason, for a `400`.
    pub(crate) fn parse(body: &[u8]) -> Result<Self, String> {
        let body: Body = serde_json::from_slice(body).map_err(|e| {
            format!("the body is {{\"hosts\", \"since\", \"until\"}} and may have \"apply\": {e}")
        })?;
        if body.hosts.is_empty() {
            return Err("the body names no host".to_owned());
        }
        if body.hosts.iter().any(String::is_empty) {
            return Err("a host is empty".to_owned());
        }
        let since_ms = time_ms("since", &body.since)?;
        let until_ms = time_ms("until", &body.until)?;
        if since_ms >= until_ms {
            return Err(format!(
                "since ({}) is not before until ({})",
                body.since, body.until
            ));
        }
        Ok(Self {
            hosts: body.hosts.into_iter().collect(),
            range: Range { since_ms, until_ms },
            apply: body.apply,
        })
    }
}

/// `text`, the field `name`, as milliseconds since the epoch.
fn time_ms(name: &str, text: &str) -> Result<u64, String> {
    let at = OffsetDateTime::parse(text, &Rfc3339).map_err(|_| {
        format!("{name} is not an RFC 3339 time, such as 2026-12-01T00:00:00Z: {text:?}")
    })?;
    // A time before the epoch is the epoch: no job ran before it.
    Ok(u64::try_from(at.unix_timestamp_nanos() / 1_000_000).unwrap_or(0))
}

/// What the purge came to: the answer's body.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Report {
    /// The hosts asked for, sorted, each once.
    pub(crate) hosts: Vec<String>,
    /// The range asked for, in milliseconds since the epoch.
    pub(crate) since_ms: u64,
    pub(crate) until_ms: u64,
    /// Whether the rows were removed (`false`: a dry run).
    pub(crate) applied: bool,
    /// The jobs of this farm's frontends that ran on the hosts in the range.
    pub(crate) jobs: u64,
    /// Of those, the ones whose arguments name no action (none of kbf's own jobs).
    pub(crate) jobs_without_action: u64,
    /// The actions those jobs ran, each once.
    pub(crate) actions: u64,
    /// Of those, the ones with an action-cache row when they were read.
    pub(crate) cached: u64,
    /// The rows removed: 0 on a dry run.
    pub(crate) removed: u64,
    /// The earliest queued time of any job the listing returned: how far back the job
    /// service still held jobs. `None` when it returned none.
    pub(crate) oldest_queued_ms: Option<u64>,
    /// The counts of each host asked for, in the order of `hosts`, a host with no job
    /// included. An action two hosts ran counts for each, so these do not add up to the totals.
    pub(crate) by_host: Vec<HostCount>,
    /// The rows, in the order of their actions' digests, at most [`ENTRIES_LISTED`].
    pub(crate) entries: Vec<Entry>,
    /// Whether there were more rows than `entries` lists.
    pub(crate) entries_truncated: bool,
}

/// The counts of one host, and of each UTC day it ran a job in the range.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct HostCount {
    /// The host, as the job service names it.
    pub(crate) host: String,
    /// Its jobs, its jobs that name no action, its actions, and those with a row.
    #[serde(flatten)]
    pub(crate) count: Count,
    /// Each day it ran a job, oldest first.
    pub(crate) days: Vec<DayCount>,
}

/// The counts of one host on one UTC day.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct DayCount {
    /// The day, `YYYY-MM-DD`.
    pub(crate) day: String,
    #[serde(flatten)]
    pub(crate) count: Count,
}

/// Jobs, actions and rows, as the answer counts them for a host or a day.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub(crate) struct Count {
    pub(crate) jobs: u64,
    pub(crate) jobs_without_action: u64,
    pub(crate) actions: u64,
    /// The actions with a row when they were read (removed, when the call applied).
    pub(crate) cached: u64,
}

/// One action-cache row of an action a host ran.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Entry {
    /// The action's digest, `<hash>/<size>`.
    pub(crate) action: String,
    /// The host of `job`.
    pub(crate) host: String,
    /// The latest job of the hosts in the range to run it.
    pub(crate) job: String,
    /// When that job started, in milliseconds since the epoch.
    pub(crate) started_ms: u64,
    /// When the row was written, in microseconds of the action cache's clock.
    pub(crate) written_us: i64,
}

/// Why a purge did not finish.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum PurgeError {
    /// A listing of the job service failed; nothing was removed.
    #[error("the job service: {0}")]
    JobService(String),
    /// The action cache failed, after `removed` rows were removed: the call may be repeated.
    #[error("the action cache failed after {removed} rows were removed: {why}")]
    Store { removed: u64, why: String },
    /// The sweep of the action cache stopped part way (it panicked), and may have removed
    /// rows: the call may be repeated.
    #[error("the sweep of the action cache stopped part way and may have removed rows: {0}")]
    Stopped(String),
}

/// The latest job to run an action: its host, its id and when it started.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Latest {
    host: String,
    job: String,
    started_ms: u64,
}

/// The jobs, and the actions, of one host or one day of it.
#[derive(Debug, Default)]
struct Tally {
    jobs: u64,
    without_action: u64,
    actions: BTreeSet<BlobDigest>,
}

impl Tally {
    fn add(&mut self, action: Option<BlobDigest>) {
        self.jobs += 1;
        match action {
            Some(action) => {
                self.actions.insert(action);
            }
            None => self.without_action += 1,
        }
    }

    /// The counts, `rows` being the actions with a row.
    fn count(&self, rows: &BTreeSet<BlobDigest>) -> Count {
        Count {
            jobs: self.jobs,
            jobs_without_action: self.without_action,
            actions: count(self.actions.len()),
            cached: count(self.actions.intersection(rows).count()),
        }
    }
}

/// A host's tally, and its tally of each day.
#[derive(Debug, Default)]
struct HostTally {
    all: Tally,
    days: BTreeMap<String, Tally>,
}

/// The jobs of the hosts in one range, as the listing found them.
#[derive(Debug, Default)]
struct Ran {
    /// The ids of the jobs counted, so a job two listings return is counted once.
    counted: BTreeSet<String>,
    jobs: u64,
    without_action: u64,
    /// Each action, with the latest job to run it.
    actions: BTreeMap<BlobDigest, Latest>,
    /// Each host that ran a counted job.
    tallies: BTreeMap<String, HostTally>,
    oldest_queued_ms: Option<u64>,
    /// The pages the listing read, the jobs on them, the longest any one took, and all of
    /// them together: what the purge's log line says of the job service.
    pages: u64,
    listed: u64,
    slowest_page: Duration,
    listing: Duration,
}

impl Ran {
    /// Counts a page of `jobs` jobs that took `took`.
    fn paged(&mut self, jobs: usize, took: Duration) {
        self.pages += 1;
        self.listed = self.listed.saturating_add(count(jobs));
        self.slowest_page = self.slowest_page.max(took);
        self.listing = self.listing.saturating_add(took);
    }

    /// Counts `job` if it is one of `hosts`' in `range`.
    fn note(&mut self, job: &Job, hosts: &BTreeSet<String>, range: Range) {
        if let Some(times) = &job.times {
            let queued = times.queued_at_ms;
            self.oldest_queued_ms = Some(self.oldest_queued_ms.map_or(queued, |o| o.min(queued)));
        }
        let Some(started) = ran_in(job, hosts, range) else {
            return;
        };
        if !self.counted.insert(job.id.clone()) {
            return;
        }
        self.jobs += 1;
        let action = action_of(job);
        let host = self.tallies.entry(job.host_id.clone()).or_default();
        host.all.add(action);
        let day = day_of(started.max(range.since_ms));
        host.days.entry(day).or_default().add(action);
        let Some(action) = action else {
            self.without_action += 1;
            return;
        };
        let now = Latest {
            host: job.host_id.clone(),
            job: job.id.clone(),
            started_ms: started,
        };
        let latest = self.actions.entry(action).or_insert_with(|| now.clone());
        if started > latest.started_ms {
            *latest = now;
        }
    }
}

/// The UTC day of `ms`, `YYYY-MM-DD`; empty past the year 9999.
fn day_of(ms: u64) -> String {
    i64::try_from(ms / 1000)
        .ok()
        .and_then(|s| OffsetDateTime::from_unix_timestamp(s).ok())
        .map(|t| t.date().to_string())
        .unwrap_or_default()
}

/// The counts of each of `hosts`, from `tallies`, `rows` being the actions with a row.
fn by_host(
    hosts: &BTreeSet<String>,
    tallies: &BTreeMap<String, HostTally>,
    rows: &BTreeSet<BlobDigest>,
) -> Vec<HostCount> {
    let none = HostTally::default();
    hosts
        .iter()
        .map(|host| {
            let tally = tallies.get(host).unwrap_or(&none);
            HostCount {
                host: host.clone(),
                count: tally.all.count(rows),
                days: tally
                    .days
                    .iter()
                    .map(|(day, t)| DayCount {
                        day: day.clone(),
                        count: t.count(rows),
                    })
                    .collect(),
            }
        })
        .collect()
}

/// When `job` started, if it ran on one of `hosts` at some time in `range`.
pub(crate) fn ran_in(job: &Job, hosts: &BTreeSet<String>, range: Range) -> Option<u64> {
    if !hosts.contains(&job.host_id) {
        return None;
    }
    let times = job.times.as_ref()?;
    let started = times.started_at_ms?;
    let ended = times.ended_at_ms.unwrap_or(u64::MAX);
    (started < range.until_ms && ended >= range.since_ms).then_some(started)
}

/// The action `job` runs: the digest after `--action` in its arguments.
pub(crate) fn action_of(job: &Job) -> Option<BlobDigest> {
    let mut args = job.spec.as_ref()?.args.iter();
    args.by_ref().find(|arg| *arg == "--action")?;
    let digest = Digest::parse(DigestFunction::Sha256, args.next()?).ok()?;
    Some(BlobDigest {
        hash: digest.hash,
        size: digest.size_bytes,
    })
}

/// What the sweep of the action cache found and did.
#[derive(Debug, Default)]
struct Swept {
    cached: u64,
    /// The actions with a row.
    rows: BTreeSet<BlobDigest>,
    removed: u64,
    entries: Vec<Entry>,
    /// Whether there were more rows than `entries` holds.
    truncated: bool,
}

/// Reads the row of each of `ran`'s actions and, when `apply`, removes it. Blocks.
fn sweep(
    actions: &dyn ActionStore,
    ran: &BTreeMap<BlobDigest, Latest>,
    apply: bool,
) -> Result<Swept, PurgeError> {
    let mut swept = Swept::default();
    let failed = |removed: u64| {
        move |e: PackIndexError| PurgeError::Store {
            removed,
            why: e.to_string(),
        }
    };
    for (action, latest) in ran {
        let Some(row) = actions.get_action(action).map_err(failed(swept.removed))? else {
            continue;
        };
        swept.cached += 1;
        swept.rows.insert(*action);
        if apply
            && actions
                .delete_action(action)
                .map_err(failed(swept.removed))?
        {
            swept.removed += 1;
        }
        if swept.entries.len() < ENTRIES_LISTED {
            swept.entries.push(Entry {
                action: text(action),
                host: latest.host.clone(),
                job: latest.job.clone(),
                started_ms: latest.started_ms,
                written_us: row.written_us,
            });
        } else {
            swept.truncated = true;
        }
    }
    Ok(swept)
}

/// `digest` as `<hash>/<size>`.
fn text(digest: &BlobDigest) -> String {
    Digest::new(DigestFunction::Sha256, digest.hash, digest.size).to_string()
}

/// `n` as a count of the answer.
fn count(n: usize) -> u64 {
    u64::try_from(n).unwrap_or(u64::MAX)
}

/// What the route answers from.
struct PurgeState {
    token: Option<ApiToken>,
    purger: Option<Arc<Purger>>,
}

/// The route of the purge over `purger` (`None`: this server cannot purge, which the route
/// answers `409` behind the gate); it needs `token`, as a write does.
pub(crate) fn routes(token: Option<ApiToken>, purger: Option<Arc<Purger>>) -> Router {
    Router::new()
        .route(PURGE_HOST, post(purge))
        .with_state(Arc::new(PurgeState { token, purger }))
}

/// `POST /v1/actions/purge-host`.
async fn purge(
    State(state): State<Arc<PurgeState>>,
    peer: Caller,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err((code, why)) = gate(state.token.as_ref(), &peer, &headers) {
        return error(code, &why);
    }
    let asked = match Asked::parse(&body) {
        Ok(asked) => asked,
        Err(why) => return error(StatusCode::BAD_REQUEST, &why),
    };
    let Some(purger) = &state.purger else {
        return error(StatusCode::CONFLICT, NOT_HERE);
    };
    match purger.purge(&asked).await {
        Ok(report) => {
            tracing::info!(
                hosts = ?report.hosts,
                since_ms = report.since_ms,
                until_ms = report.until_ms,
                applied = report.applied,
                cached = report.cached,
                removed = report.removed,
                "the action-cache rows of hosts' jobs, purged by the operator API"
            );
            json(StatusCode::OK, &report)
        }
        Err(e @ PurgeError::JobService(_)) => error(StatusCode::BAD_GATEWAY, &e.to_string()),
        Err(e @ (PurgeError::Store { .. } | PurgeError::Stopped(_))) => {
            error(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string())
        }
    }
}

#[cfg(test)]
#[path = "purge_tests.rs"]
mod tests;
