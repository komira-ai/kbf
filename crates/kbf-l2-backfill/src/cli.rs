//! The command line, and the checks made of it before anything is read or written.

use std::num::{NonZeroU32, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::{Parser, ValueEnum};
use kbf_objstore::Capabilities;
use kbf_objstore::s3::{S3Config, S3ConfigError, S3Store};
use kbf_state::postgres::PostgresConfig;
use serde::Serialize;

use crate::credentials;
use crate::error::Error;

const SECONDS_PER_DAY: u64 = 86_400;

/// The fewest minutes `--older-than-minutes` takes: a manifest a job may be mounting now is
/// one written within the hour.
pub const MIN_OLDER_THAN_MINUTES: u32 = 60;

const EXIT_STATUS: &str = "Exit status: 0 done (or stopped at --limit-trees), 2 refused \
     (nothing was changed), 1 failed (a call failed, or a tree failed: the report says which).";

const FILE_STORE: &str = "--store-endpoint: a file:// store is refused; give the http:// \
     endpoint of the S3-compatible store the frontends write their packs and tree lists to";

const BAD_INDEX_URL: &str = "--pack-index: not a postgres:// URL this client can use (it \
     needs a host, and an sslmode other than allow), as in postgres:///kbf?host=/run/postgresql";

const INDEX_PASSWORD: &str = "--pack-index: the URL must carry no password (a command line \
     is world-readable): give it in PGPASSWORD, or a line of ~/.pgpass (PGPASSFILE names another \
     file); a Unix socket with peer authentication, as in postgres:///kbf?host=/run/postgresql, \
     needs none";

/// What a run does.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Mode {
    /// Report what an apply would do; read the index and ask the store whether each list is
    /// there, and write nothing.
    DryRun,
    /// Read the objects of the trees, record their cells and write the sidecars; with
    /// `--scope old-manifests`, delete the older manifests.
    Apply,
}

/// Which tree lists a run looks at.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Scope {
    /// The trees the pack index records as unlisted.
    Unlisted,
    /// The unlisted trees, then every version 2 tree list stored in the bucket that has no
    /// sidecar: lists an earlier release wrote have no row in the index, so only a listing of
    /// the bucket finds them.
    AllLists,
    /// The older manifests alone, and no backfill: every version 1 manifest and version 2 tree
    /// list at `cas/l/<id>` with no new manifest `cas/l2/<id>` beside it, written at least
    /// `--older-than-minutes` ago, counted (a dry run) or deleted (`--mode apply`).
    OldManifests,
}

/// Gives the tree lists recorded unlisted their L2 sidecar, and samples the live keys
/// of the pack index for `tierstore store audit --keys`.
///
/// The backfill takes the trees the pack index holds as unlisted (a list was written and its
/// sidecar could not be, as an object it names had no recorded cells) that were recorded within
/// `--within-days`, and for each reads the list, reads once every object it names that has no
/// cells, records the cells, writes the sidecar `cas/l2/<id>` create-only, and drops the tree's
/// unlisted row. Run it off-peak: it reads the packs.
///
/// Without `--mode apply` a run is a dry run: it reads the index and asks the store whether
/// each list is still there, and writes nothing to either (only the files you name).
///
/// `--scope all-lists` adds a pass after the backfill: it lists `cas/l/` and `cas/l2/` of the
/// bucket in key order and, for every `cas/l/<id>` of 64 to 268435456 bytes that has no
/// `cas/l2/<id>`, reads its first 8 bytes and, if they begin a version 2 tree list, counts it
/// (a dry run) or backfills it (`--mode apply`). The key then needs permission to list the
/// bucket. `--start-after` resumes it.
///
/// `--scope old-manifests` is a run of its own, with no backfill: it lists `cas/l/` and `cas/l2/`
/// and, for every `cas/l/<id>` with no `cas/l2/<id>` that the store says was written at least
/// `--older-than-minutes` ago, reads its first 8 bytes; one that begins a version 1 manifest or
/// a version 2 tree list, is no pack of the pack index, and is one tierstore reads under its id
/// when read whole is counted with its bytes (a dry run) or deleted (`--mode apply`). Packs are
/// never deleted, nor whole objects but one whose bytes are themselves such a manifest. The key then needs permission to list the bucket, and in an
/// apply to delete. `--start-after` resumes it.
///
/// `--audit-keys-out` writes a uniform random sample of the keys of the packs the index holds
/// live, one key per line. With `--mode dry-run` and `--audit-keys-out` the run takes the sample
/// alone and does no backfill pass; with `--mode apply` it backfills and then takes the sample.
/// `--audit-keys` and `--audit-seed` need `--audit-keys-out`.
#[derive(Debug, Parser)]
#[command(name = "kbf-l2-backfill", version, after_help = EXIT_STATUS)]
pub struct Args {
    /// The S3-compatible object store the frontends write their packs and tree lists to, as
    /// `http://host:port`. A `file://` store is refused.
    #[arg(long, value_name = "URL")]
    pub store_endpoint: String,

    /// The bucket of the frontends' `--pack-store-bucket`: the tree lists are `cas/l/<id>`
    /// in it, and the sidecars are written to `cas/l2/<id>`.
    #[arg(long, value_name = "BUCKET")]
    pub store_bucket: String,

    /// The region the requests to `--store-endpoint` are signed for.
    #[arg(long, value_name = "REGION", default_value = "us-east-1")]
    pub store_region: String,

    /// A file with the key pair for `--store-endpoint`, as JSON
    /// `{"access_key_id": "...", "secret_access_key": "..."}`, readable by its owner alone
    /// (mode 0600 or 0400). The secret is never a flag: a command line is world-readable. A
    /// dry run needs a key that may read; an apply, one that may read and create objects.
    #[arg(long, value_name = "PATH")]
    pub store_credentials_file: PathBuf,

    /// The Postgres state store that holds the pack index, as a `postgres://` URL with no
    /// password, such as `postgres:///kbf?host=/run/postgresql`: the tool connects as the user
    /// that runs it. Its schema must have the cell and unlisted-tree tables (migration 5).
    #[arg(long, value_name = "URL")]
    pub pack_index: String,

    /// `dry-run` writes nothing; `apply` reads the objects and writes the sidecars, or with
    /// `--scope old-manifests` deletes the older manifests.
    #[arg(long, value_enum, default_value_t = Mode::DryRun)]
    pub mode: Mode,

    /// `unlisted` handles the trees the pack index records as unlisted; `all-lists` does that and
    /// then lists the bucket for every version 2 tree list that has no sidecar (the key must
    /// be allowed to list it). The bucket scan counts in a dry run and writes sidecars in an
    /// apply. `old-manifests` lists the bucket for the older manifests with no new manifest
    /// beside them and, alone, counts them (a dry run) or deletes them (an apply).
    #[arg(long, value_enum, default_value_t = Scope::Unlisted)]
    pub scope: Scope,

    /// With `--scope all-lists` or `old-manifests`: resume the listing of the bucket after this
    /// tree id (64 lowercase hex digits), as a report's `last_key` says.
    #[arg(long, value_name = "ID")]
    pub start_after: Option<String>,

    /// Take the unlisted trees last recorded within this many days.
    #[arg(long, value_name = "N", default_value = "14")]
    pub within_days: NonZeroU32,

    /// With `--scope old-manifests`: keep every object the store says was written less than
    /// this many minutes before the run started (at least 60).
    #[arg(
        long,
        value_name = "N",
        default_value_t = MIN_OLDER_THAN_MINUTES,
        value_parser = clap::value_parser!(u32).range(i64::from(MIN_OLDER_THAN_MINUTES)..)
    )]
    pub older_than_minutes: u32,

    /// The most trees handled a second. Each is a read of the list and, in an apply, of the
    /// objects it names that have no cells: start low on a live farm. Without it the tool goes
    /// as fast as the store and the index answer.
    #[arg(long, value_name = "N")]
    pub trees_per_second: Option<NonZeroU32>,

    /// Stop after this many trees; the report says so. Run again to go on: a tree done is no
    /// longer unlisted. The bucket scan of `--scope all-lists` has its own count of this many
    /// lists handled (written, or counted in a dry run) and stops with `last_key` in the
    /// report, which `--start-after` takes.
    #[arg(long, value_name = "N")]
    pub limit_trees: Option<u64>,

    /// Write the report, as JSON, to this file when the run ends (written beside it and
    /// renamed over it).
    #[arg(long, value_name = "PATH")]
    pub report_json: Option<PathBuf>,

    /// Write a uniform random sample of the live pack keys of the pack index to this file: one
    /// key per line, sorted, each ended by a newline, for `tierstore store audit --keys`.
    /// Alone with `--mode dry-run`; after the backfill with `--mode apply`.
    #[arg(long, value_name = "PATH")]
    pub audit_keys_out: Option<PathBuf>,

    /// How many keys the sample holds (all of them when fewer are live).
    #[arg(
        long,
        value_name = "N",
        default_value = "1000",
        requires = "audit_keys_out"
    )]
    pub audit_keys: NonZeroUsize,

    /// The seed of the sample: the same seed over the same live keys gives the same sample.
    /// Without it the seed is taken from the clock; the report says which was used.
    #[arg(long, value_name = "N", requires = "audit_keys_out")]
    pub audit_seed: Option<u64>,
}

/// The sample to take.
#[derive(Debug, PartialEq, Eq)]
pub struct AuditPlan {
    /// The file to write.
    pub out: PathBuf,
    /// How many keys.
    pub keys: NonZeroUsize,
    /// The seed, if given.
    pub seed: Option<u64>,
}

/// What the flags came to, once checked.
pub struct Plan {
    /// The store, built (nothing is sent to it yet).
    pub store: S3Store,
    /// Where the pack index is.
    pub index: PostgresConfig,
    /// What the run does.
    pub mode: Mode,
    /// Which lists the run looks at.
    pub scope: Scope,
    /// `--start-after`.
    pub start_after: Option<String>,
    /// How far back the unlisted trees are taken from.
    pub within: Duration,
    /// `--within-days`.
    pub within_days: u32,
    /// How recently written an older manifest is kept.
    pub older_than: Duration,
    /// `--older-than-minutes`.
    pub older_than_minutes: u32,
    /// `--trees-per-second`.
    pub rate: Option<NonZeroU32>,
    /// `--limit-trees`.
    pub limit_trees: Option<u64>,
    /// `--report-json`.
    pub report_json: Option<PathBuf>,
    /// The sample, if one is asked for.
    pub audit: Option<AuditPlan>,
}

impl Plan {
    /// Whether the run has the bucket scan: with `--scope all-lists`, after the backfill pass
    /// (so not in a dry run that is only the sample).
    #[must_use]
    pub fn scans(&self) -> bool {
        self.scope == Scope::AllLists && self.backfills()
    }

    /// Whether the run has a backfill pass: always with `--mode apply`, and in a dry run unless
    /// the run is only the sample; never with `--scope old-manifests`.
    #[must_use]
    pub fn backfills(&self) -> bool {
        self.scope != Scope::OldManifests && (self.mode == Mode::Apply || self.audit.is_none())
    }

    /// Whether the run is the pass over the older manifests (`--scope old-manifests`).
    #[must_use]
    pub fn deletes_old(&self) -> bool {
        self.scope == Scope::OldManifests
    }
}

impl Args {
    /// Checks the flags and the credentials file, and builds what a run needs from them.
    ///
    /// # Errors
    /// [`Error::Refused`]: the store is a `file://` store, `--limit-trees` is 0,
    /// `--start-after` is not a tree id or is given without `--scope all-lists` or
    /// `old-manifests`, `--audit-keys-out` is given with `--scope old-manifests`, the index URL,
    /// the credentials file or the store is not acceptable.
    pub fn plan(&self) -> Result<Plan, Error> {
        if self.store_endpoint.starts_with("file://") {
            return Err(Error::refused(FILE_STORE));
        }
        if self.limit_trees == Some(0) {
            return Err(Error::refused("--limit-trees: 0 would handle no tree"));
        }
        if self.scope == Scope::OldManifests && self.audit_keys_out.is_some() {
            return Err(Error::refused(
                "--audit-keys-out: not with --scope old-manifests, a run of its own",
            ));
        }
        if let Some(id) = &self.start_after {
            if self.scope == Scope::Unlisted {
                return Err(Error::refused(
                    "--start-after: needs --scope all-lists or old-manifests",
                ));
            }
            if !crate::scan::is_id(id) {
                return Err(Error::refused(
                    "--start-after: not a tree id (64 lowercase hex digits)",
                ));
            }
        }
        let index = self.index_config()?;
        let store = self.store()?;
        let days = self.within_days.get();
        Ok(Plan {
            store,
            index,
            mode: self.mode,
            scope: self.scope,
            start_after: self.start_after.clone(),
            within: Duration::from_secs(u64::from(days) * SECONDS_PER_DAY),
            within_days: days,
            older_than: Duration::from_secs(u64::from(self.older_than_minutes) * 60),
            older_than_minutes: self.older_than_minutes,
            rate: self.trees_per_second,
            limit_trees: self.limit_trees,
            report_json: self.report_json.clone(),
            audit: self.audit_keys_out.as_ref().map(|out| AuditPlan {
                out: out.clone(),
                keys: self.audit_keys,
                seed: self.audit_seed,
            }),
        })
    }

    fn index_config(&self) -> Result<PostgresConfig, Error> {
        index_config(&self.pack_index, &kbf_pg_auth::Context::of_process())
    }

    fn store(&self) -> Result<S3Store, Error> {
        let file = &self.store_credentials_file;
        let credentials = credentials::read(file).map_err(|why| bad_credentials(file, &why))?;
        let config = S3Config {
            endpoint: self.store_endpoint.clone(),
            region: self.store_region.clone(),
            bucket: self.store_bucket.clone(),
            credentials,
            capabilities: Capabilities::default(),
            connect_timeout: Duration::from_secs(5),
            request_timeout: Duration::from_secs(60),
            min_body_rate: None,
        };
        S3Store::new(config).map_err(bad_store)
    }
}

fn bad_store(error: S3ConfigError) -> Error {
    Error::refused(format!("--store-endpoint or --store-bucket: {error}"))
}

fn bad_credentials(path: &Path, why: &str) -> Error {
    let shown = path.display();
    Error::refused(format!("--store-credentials-file {shown}: {why}"))
}

/// The index's configuration: `url` with the password `PGPASSWORD` or libpq's file gives it as
/// `context` has them ([`kbf_pg_auth`]), and a libpq file that was skipped said on standard
/// error. The client's own messages may quote the URL: none is kept.
fn index_config(url: &str, context: &kbf_pg_auth::Context) -> Result<PostgresConfig, Error> {
    let found = kbf_pg_auth::authenticate(url, None, context).map_err(|why| match why {
        kbf_pg_auth::AuthError::Url(_) => Error::refused(BAD_INDEX_URL),
        kbf_pg_auth::AuthError::InUrl => Error::refused(INDEX_PASSWORD),
        why => Error::refused(format!("--pack-index: {why}")),
    })?;
    if let Some(skipped) = &found.skipped {
        eprintln!("kbf-l2-backfill: warning: {skipped}");
    }
    let config = found.config.with_application_name("kbf-l2-backfill");
    Ok(config.with_max_connections(2))
}

#[cfg(test)]
#[path = "cli_index_tests.rs"]
mod index_tests;
