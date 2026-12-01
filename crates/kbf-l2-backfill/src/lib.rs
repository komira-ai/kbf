//! `kbf-l2-backfill`: the operator tool that gives the tree lists recorded unlisted (a frontend
//! stored them without an L2 sidecar: an object they name had no recorded cells), and with
//! `--scope all-lists` every version 2 tree list in the bucket that lacks one, their sidecar,
//! and takes the live-key sample that `tierstore store audit --keys` reads; with
//! `--scope old-manifests` it deletes the older manifests instead
//! (tierstore's `docs/design/fetch-cache-serve.md`, 3.5 and 10.8; `docs/deploy/l2-backfill.md`
//! is the runbook). It is a binary of its own and never part of `kbf`.
//!
//! ```text
//! kbf-l2-backfill --store-endpoint <url> --store-bucket <bucket>
//!     --store-credentials-file <file> --pack-index <postgres-url>
//!     [--mode dry-run|apply]
//!     [--scope unlisted|all-lists|old-manifests [--start-after <id>]]
//!     [--within-days <n>] [--older-than-minutes <n>] [--trees-per-second <n>] [--limit-trees <n>]
//!     [--report-json <file>] [--audit-keys-out <file> [--audit-keys <n>] [--audit-seed <n>]]
//! ```
//!
//! The backfill pass takes the trees the pack index holds as unlisted within `--within-days`
//! and, for each, reads the list `cas/l/<id>` and hands it to
//! [`kbf_front::action_tree::Sidecars::backfill`]: the engine reads once each object the list
//! names that has no recorded cells, records them, writes the sidecar create-only and drops the
//! tree's unlisted row. A list the store no longer has is counted `gone` (its row is dropped in
//! an apply), an object the store does not have is counted `lost` (the row is kept: the
//! frontend's miss path republishes the tree), and any other failure is counted `failed` (the
//! row is kept).
//!
//! The scan (`--scope all-lists`, after the backfill pass) is for the lists the pack index has no
//! row for, which are the lists earlier releases wrote. It lists `cas/l/` and `cas/l2/` of the
//! bucket in key order, a page of each at a time, and joins them by id. An id with a sidecar is
//! counted and passed; an object under 64 bytes or over the longest list a reader takes is
//! counted and passed; of the rest, the first 8 bytes are read, and those that do not begin a
//! version 2 list are counted `not_a_list`. A dry run counts the lists left (`would_write`). An
//! apply reads each whole, checks that its SHA-256 is the id and hands it to the engine as the
//! backfill pass does: a list the store no longer has is `gone`, one naming an object the store
//! does not have is `lost`, bytes the engine does not open as a list are `not_a_list`, and any
//! other failure is `failed`. `--limit-trees` also stops the scan after that many lists handled,
//! and the report's `last_key` is what `--start-after` takes to go on. The key needs permission
//! to list the bucket. A failed listing ends the scan.
//!
//! The pass over the older manifests (`--scope old-manifests`, a run of its own with no backfill)
//! deletes the manifests of the formats before the L2 list: every version 1 manifest and version
//! 2 tree list at `cas/l/<id>` with no new manifest `cas/l2/<id>` beside it, that the store says
//! was written at least `--older-than-minutes` (60 or more) before the run, that the pack index
//! records no pack under, and that tierstore reads under its id when read whole ([`old`]). A dry
//! run counts them and their bytes; an apply deletes them, paced by `--trees-per-second`. Packs
//! and whole objects are kept, but a whole object whose bytes are themselves such a manifest. The frontend writes a tree's new manifest the next time the tree
//! is needed.
//!
//! The sample (`--audit-keys-out`) is a uniform random sample of the keys of the packs the index
//! holds live, one key per line. With `--mode dry-run` it is the whole run; with `--mode apply`
//! it follows the backfill.
//!
//! It does nothing unless run, and a run is a dry run unless `--mode apply` is given. The
//! credentials are a JSON file only its owner can read, never a flag, and the index URL carries
//! no password.
//!
//! Exit status: 0 done (or stopped at `--limit-trees`), 2 refused (the command line or a file it
//! names; nothing was changed), 1 failed (a call failed, or a tree, list or older manifest
//! failed). The report is
//! printed, and written with `--report-json`, whichever way the run ends.

pub mod app;
pub mod audit;
pub mod backfill;
pub mod cli;
pub mod credentials;
pub mod error;
pub mod files;
pub mod old;
pub mod pace;
pub mod report;
pub mod scan;
pub mod store;

pub use app::{
    OpenIndex, OpenStore, Seams, main_with, main_with_seams, open_bucket, open_postgres, run,
};
pub use cli::{Args, AuditPlan, Mode, Plan, Scope};
pub use error::Error;
pub use report::Report;
pub use store::{Listed, Lister, Listing, Stores};
