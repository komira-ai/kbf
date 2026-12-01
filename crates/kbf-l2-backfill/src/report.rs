//! What a run reports: the counts, as JSON and as lines an operator reads.

use serde::Serialize;

use crate::cli::Mode;

/// The most trees listed in a report's problems.
pub const MAX_PROBLEMS: usize = 100;

/// A tree that was not done, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Problem {
    /// The tree's id, in hex.
    pub tree: String,
    /// `lost` (an object the list names is not in the store; the row is kept) or `failed` (a
    /// call failed; the row is kept).
    pub kind: &'static str,
    /// What the engine or the store said.
    pub detail: String,
}

/// What the backfill pass did.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub struct Backfill {
    /// `--within-days`.
    pub within_days: u32,
    /// The unlisted trees handled.
    pub trees_seen: u64,
    /// The trees whose sidecar was written (an apply).
    pub written: u64,
    /// The trees whose list is in the store, in a dry run: an apply would handle them.
    pub would_write: u64,
    /// The trees whose list the store no longer has; in an apply their unlisted row is dropped.
    pub gone: u64,
    /// The trees with an object the store does not have; their row is kept.
    pub lost: u64,
    /// The trees that failed for another reason; their row is kept.
    pub failed: u64,
    /// The objects read for their cells.
    pub objects_read: u64,
    /// The bytes read for them.
    pub bytes_read: u64,
    /// Whether the unlisted trees were all handled (and not stopped at `--limit-trees`).
    pub finished: bool,
    /// The first [`MAX_PROBLEMS`] trees that were lost or failed.
    pub problems: Vec<Problem>,
}

impl Backfill {
    /// Notes a tree that was not done.
    pub fn problem(&mut self, tree: &str, kind: &'static str, detail: String) {
        note_problem(&mut self.problems, tree, kind, detail);
    }
}

/// Adds a problem to `problems` unless [`MAX_PROBLEMS`] are listed.
fn note_problem(problems: &mut Vec<Problem>, tree: &str, kind: &'static str, detail: String) {
    if problems.len() < MAX_PROBLEMS {
        problems.push(Problem {
            tree: tree.to_owned(),
            kind,
            detail,
        });
    }
}

/// What the scan of the bucket's tree lists did (`--scope all-lists`).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub struct Scan {
    /// The keys listed under `cas/l/`.
    pub keys_listed: u64,
    /// Those whose name after `cas/l/` is not 64 lowercase hex digits; skipped.
    pub keys_not_ids: u64,
    /// The ids that have a sidecar `cas/l2/<id>`.
    pub with_sidecar: u64,
    /// The ids with no sidecar whose object is under 64 bytes, too short to be a list.
    pub too_small: u64,
    /// The ids with no sidecar whose object is over the longest list a reader takes.
    pub too_large: u64,
    /// The ids whose first 8 bytes were read.
    pub probed: u64,
    /// The objects that are not a version 2 tree list: the first 8 bytes are not its magic, or
    /// (in an apply) the engine did not open the bytes as one. Not a failure.
    pub not_a_list: u64,
    /// The objects whose first 8 bytes are the magic of a version 2 tree list.
    pub lists_seen: u64,
    /// The lists a dry run found with no sidecar: an apply would handle them.
    pub would_write: u64,
    /// The lists whose sidecar was written (an apply).
    pub written: u64,
    /// The lists the store no longer had when they were read.
    pub gone: u64,
    /// The lists with an object the store does not have.
    pub lost: u64,
    /// The lists that failed for another reason, and the objects whose first bytes could not
    /// be read.
    pub failed: u64,
    /// The objects read for their cells.
    pub objects_read: u64,
    /// The bytes read for them.
    pub bytes_read: u64,
    /// The id of the last `cas/l/` key handled: `--start-after` resumes after it.
    pub last_key: Option<String>,
    /// Whether every key of `cas/l/` was handled (and the scan did not stop at `--limit-trees`
    /// or at a failed call).
    pub finished: bool,
    /// The first [`MAX_PROBLEMS`] lists that were lost or failed.
    pub problems: Vec<Problem>,
}

impl Scan {
    /// Notes a list that was not done.
    pub fn problem(&mut self, tree: &str, kind: &'static str, detail: String) {
        note_problem(&mut self.problems, tree, kind, detail);
    }
}

/// What the pass over the older manifests did (`--scope old-manifests`).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub struct OldManifests {
    /// `--older-than-minutes`: an object the store says was written more recently is kept.
    pub older_than_minutes: u32,
    /// The keys listed under `cas/l/`.
    pub keys_listed: u64,
    /// Those whose name after `cas/l/` is not 64 lowercase hex digits; kept.
    pub keys_not_ids: u64,
    /// The ids that have the new manifest `cas/l2/<id>` beside them; kept.
    pub with_new_manifest: u64,
    /// The objects too short to be a manifest (under 21 bytes); kept.
    pub too_small: u64,
    /// The objects over the longest tree list a reader takes; kept.
    pub too_large: u64,
    /// The objects the listing gave no write time for; kept.
    pub no_time: u64,
    /// The objects written within `--older-than-minutes`; kept.
    pub recent: u64,
    /// The objects the pack index records as a pack (a large blob); kept.
    pub blobs: u64,
    /// The objects whose first 8 bytes were read.
    pub probed: u64,
    /// The objects that are not a manifest: their first bytes begin neither a version 1
    /// manifest nor a version 2 tree list, or the whole object is not one tierstore reads
    /// under its key. Kept.
    pub not_manifests: u64,
    /// The objects the store no longer had when they were read or deleted.
    pub gone: u64,
    /// The version 1 manifests found.
    pub v1_manifests: u64,
    /// The version 2 tree lists found.
    pub v2_lists: u64,
    /// The manifests a dry run found: an apply would delete them.
    pub would_delete: u64,
    /// Their bytes.
    pub would_delete_bytes: u64,
    /// The manifests deleted (an apply).
    pub deleted: u64,
    /// Their bytes.
    pub deleted_bytes: u64,
    /// The objects a call failed for (the index, a read, a delete); kept.
    pub failed: u64,
    /// The id of the last `cas/l/` key handled: `--start-after` resumes after it.
    pub last_key: Option<String>,
    /// Whether every key of `cas/l/` was handled (and the pass did not stop at
    /// `--limit-trees` or at a failed listing).
    pub finished: bool,
    /// The first [`MAX_PROBLEMS`] objects that failed.
    pub problems: Vec<Problem>,
}

impl OldManifests {
    /// Notes an object that failed.
    pub fn problem(&mut self, tree: &str, kind: &'static str, detail: String) {
        note_problem(&mut self.problems, tree, kind, detail);
    }
}

/// What the sample did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Audit {
    /// The seed used, given or taken from the clock: pass it as `--audit-seed` to take the
    /// same sample again.
    pub seed: u64,
    /// `--audit-keys`.
    pub requested: usize,
    /// The packs the index holds live.
    pub live_packs: u64,
    /// The keys written.
    pub written: usize,
}

/// The report of a run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Report {
    /// `dry-run` or `apply`.
    pub mode: Mode,
    /// The backfill pass, if the run had one.
    pub backfill: Option<Backfill>,
    /// The scan of the bucket's tree lists, if the run had one; left out of the JSON when it
    /// had none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scan: Option<Scan>,
    /// The pass over the older manifests, if the run had one; left out of the JSON when it had
    /// none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old_manifests: Option<OldManifests>,
    /// The sample, if the run took one.
    pub audit: Option<Audit>,
}

/// The report as text, one fact to a line, ending with the problems it lists.
#[must_use]
pub fn render(report: &Report) -> String {
    let how = match report.mode {
        Mode::DryRun => "dry run, nothing was written",
        Mode::Apply => "apply",
    };
    let mut text = format!("kbf-l2-backfill: {how}\n");
    if let Some(b) = &report.backfill {
        let Backfill {
            within_days,
            trees_seen,
            written,
            would_write,
            gone,
            lost,
            failed,
            objects_read,
            bytes_read,
            finished,
            problems,
        } = b;
        text.push_str(&format!(
            "backfill: unlisted within {within_days} days, trees {trees_seen}, \
             all handled {finished}\n\
             sidecars written {written}, would write {would_write}, list gone {gone}, \
             object lost {lost}, failed {failed}\n\
             objects read {objects_read}, bytes read {bytes_read}\n\
             problems listed {}\n",
            problems.len()
        ));
        for problem in problems {
            text.push_str(&format!(
                "  {} {}: {}\n",
                problem.tree, problem.kind, problem.detail
            ));
        }
    }
    if let Some(scan) = &report.scan {
        render_scan(&mut text, scan);
    }
    if let Some(old) = &report.old_manifests {
        render_old(&mut text, old);
    }
    if let Some(a) = &report.audit {
        let Audit {
            seed,
            requested,
            live_packs,
            written,
        } = a;
        text.push_str(&format!(
            "audit sample: seed {seed}, {written} keys written of {requested} asked, \
             {live_packs} live packs\n"
        ));
    }
    text
}

/// The scan's lines.
fn render_scan(text: &mut String, scan: &Scan) {
    let Scan {
        keys_listed,
        keys_not_ids,
        with_sidecar,
        too_small,
        too_large,
        probed,
        not_a_list,
        lists_seen,
        would_write,
        written,
        gone,
        lost,
        failed,
        objects_read,
        bytes_read,
        last_key,
        finished,
        problems,
    } = scan;
    let last = last_key.as_deref().unwrap_or("none");
    text.push_str(&format!(
        "scan: cas/l keys {keys_listed}, with sidecar {with_sidecar}, not ids {keys_not_ids}, \
         too small {too_small}, too large {too_large}, probed {probed}, \
         not a list {not_a_list}, lists {lists_seen}, all handled {finished}\n\
         scan sidecars written {written}, would write {would_write}, list gone {gone}, \
         object lost {lost}, failed {failed}\n\
         scan objects read {objects_read}, bytes read {bytes_read}, last key {last}\n\
         scan problems listed {}\n",
        problems.len()
    ));
    for problem in problems {
        text.push_str(&format!(
            "  {} {}: {}\n",
            problem.tree, problem.kind, problem.detail
        ));
    }
}

/// The lines of the pass over the older manifests.
fn render_old(text: &mut String, old: &OldManifests) {
    let OldManifests {
        older_than_minutes,
        keys_listed,
        keys_not_ids,
        with_new_manifest,
        too_small,
        too_large,
        no_time,
        recent,
        blobs,
        probed,
        not_manifests,
        gone,
        v1_manifests,
        v2_lists,
        would_delete,
        would_delete_bytes,
        deleted,
        deleted_bytes,
        failed,
        last_key,
        finished,
        problems,
    } = old;
    let last = last_key.as_deref().unwrap_or("none");
    text.push_str(&format!(
        "old manifests: cas/l keys {keys_listed}, with new manifest {with_new_manifest}, \
         not ids {keys_not_ids}, too small {too_small}, too large {too_large}, \
         no time {no_time}, written within {older_than_minutes} minutes {recent}, \
         blobs {blobs}, probed {probed}, not manifests {not_manifests}, \
         all handled {finished}\n\
         old manifests found: v1 manifests {v1_manifests}, v2 lists {v2_lists}\n\
         old manifests would delete {would_delete} ({would_delete_bytes} bytes), \
         deleted {deleted} ({deleted_bytes} bytes), gone {gone}, failed {failed}, \
         last key {last}\n\
         old manifests problems listed {}\n",
        problems.len()
    ));
    for problem in problems {
        text.push_str(&format!(
            "  {} {}: {}\n",
            problem.tree, problem.kind, problem.detail
        ));
    }
}
