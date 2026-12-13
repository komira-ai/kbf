//! macOS on a pull request (AGENTS.md, section 3, B9 of this repository): none. No pull request
//! and no merge queue entry runs a job on a macOS runner; the macOS jobs run after the merge, on
//! a push to main, so a Mac failure is red on main. [`problems`] reads the workflow files and
//! reports each way they differ from these rules:
//!
//! - **No macOS job before the merge.** In every workflow that runs on `pull_request` or
//!   `merge_group`, each job on a macOS runner (any case of `macos-`), each job that needs one,
//!   and each job that calls a workflow of this repository with one has an `if:` that is false
//!   for a modelled run of each of those events (the expressions are `merge_queue`'s `expr`;
//!   one it cannot evaluate is reported, never passed). A job with no `if:` runs, and is refused.
//! - **The after-merge Mac jobs.** Each of [`AFTER_MERGE`] is a job on a Mac whose `if:`, when it
//!   has one, is true for a push to main: a gate that holds for no run at all would leave the
//!   Mac untested. A listed job that is gone, or not on a Mac, is stale.
//! - **The Linux check of the same crates.** Every crate a `cargo test` step of a Mac job of
//!   [`AFTER_MERGE`] tests whole is named in a `cargo check --target aarch64-apple-darwin
//!   --tests` step of ci.yml's `lint` job, so a macOS compile error in one is named by a
//!   pull request's Linux job, not first by the Mac job on main.
//!
//! What it does not check: that the workflows of [`AFTER_MERGE`] run on a push to main (the
//! pipeline's and the suites' lints, `pipeline_workflow` and `suites_workflow`, hold their
//! calls), that a test passes on a Mac (the jobs do), or that the after-merge jobs test all of
//! the Mac code (a new Mac crate is added to a job by hand).

use super::merge_queue::expr::{self, Event, Run};
use super::workflows;

#[cfg(test)]
mod tests;

/// The directory of the workflow files.
const WORKFLOW_DIR: &str = ".github/workflows/";

/// The events that run a workflow before the merge, with the run each is modelled by.
const BEFORE_MERGE: [Run<'static>; 2] = [
    Run {
        event: Event::PullRequest,
        git_ref: "refs/pull/1/merge",
        run_id: "1001",
        sha: "1111111111111111111111111111111111111111",
    },
    Run {
        event: Event::MergeGroup,
        git_ref: "refs/heads/gh-readonly-queue/main/pr-1-aaaa",
        run_id: "1002",
        sha: "2222222222222222222222222222222222222222",
    },
];

/// A push to main, as the workflow it runs or calls sees it.
const PUSH: Run<'static> = Run {
    event: Event::Push,
    git_ref: "refs/heads/main",
    run_id: "1003",
    sha: "3333333333333333333333333333333333333333",
};

/// The Mac jobs that run after the merge, `(workflow, job)`: beta.yml's `native-macos` (suites.yml
/// calls it on a push to main), ci.yml's `task-macos` and artifacts.yml's darwin build (the
/// pipeline calls both on a push to main).
pub const AFTER_MERGE: [(&str, &str); 3] = [
    ("artifacts.yml", "darwin-arm64"),
    ("beta.yml", "native-macos"),
    ("ci.yml", "task-macos"),
];

/// Whether `label` is a macOS runner, in any case.
fn is_macos(label: &str) -> bool {
    label.to_ascii_lowercase().starts_with("macos-")
}

/// The workflow file a job's `uses:` names in this repository (`./.github/workflows/<file>`).
fn local_callee(uses: &str) -> Option<&str> {
    uses.strip_prefix("./")?.strip_prefix(WORKFLOW_DIR)
}

/// The text of the workflow `name` of `workflows`.
fn text<'a>(workflows: &'a [(String, String)], name: &str) -> Option<&'a str> {
    workflows
        .iter()
        .find(|(n, _)| n == name)
        .map(|(_, t)| t.as_str())
}

/// Whether the job `job` of a workflow text runs on a macOS runner.
fn on_mac(text: &str, job: &str) -> bool {
    workflows::job_runs_on(text, job).is_ok_and(|l| is_macos(&l))
}

/// Every way the workflows (`(file name in .github/workflows, text)`) differ from the rules of
/// this module, one sentence each.
pub fn problems(workflows: &[(String, String)]) -> Vec<String> {
    let mut out = Vec::new();
    for (name, text) in workflows {
        if let Err(e) = before_merge(workflows, name, text, &mut out) {
            out.push(format!("{name}: {e}"));
        }
    }
    // A file a check cannot read is a problem of its own, and the other checks still run.
    let unread = [
        after_merge(workflows, &mut out),
        cross_check(workflows, &mut out),
    ];
    out.extend(unread.into_iter().filter_map(Result::err));
    out
}

/// What makes the job `job` of the workflow text `body` a Mac job, for a message; `None` when it is none:
/// it runs on a Mac, needs a job that does, or calls a workflow of `workflows` with one.
fn mac_reason(
    workflows: &[(String, String)],
    body: &str,
    job: &str,
) -> Result<Option<String>, String> {
    if on_mac(body, job) {
        return Ok(Some("runs on a Mac".to_owned()));
    }
    for need in workflows::job_needs(body, job)? {
        if on_mac(body, &need) {
            return Ok(Some(format!("needs `{need}`, which runs on a Mac")));
        }
    }
    let callee = workflows::job_uses(body, job)?;
    if let Some(callee) = callee.as_deref().and_then(local_callee) {
        let calls_mac = text(workflows, callee).is_some_and(|t| {
            workflows::job_names(t).is_ok_and(|jobs| jobs.iter().any(|j| on_mac(t, j)))
        });
        if calls_mac {
            return Ok(Some(format!("calls {callee}, which has a job on a Mac")));
        }
    }
    Ok(None)
}

/// No Mac job of the workflow `name` runs for a pull request or a merge queue entry.
fn before_merge(
    workflows: &[(String, String)],
    name: &str,
    text: &str,
    out: &mut Vec<String>,
) -> Result<(), String> {
    let events = workflows::events(text)?;
    let runs: Vec<Run<'static>> = BEFORE_MERGE
        .into_iter()
        .filter(|r| events.iter().any(|e| e == r.event.name()))
        .collect();
    if runs.is_empty() {
        return Ok(());
    }
    for job in workflows::job_names(text)? {
        let Some(reason) = mac_reason(workflows, text, &job)? else {
            continue;
        };
        let at = format!("{name}#{job}");
        let Some(condition) = workflows::job_condition(text, &job)? else {
            out.push(format!(
                "{at} {reason} and has no `if:`, so {} runs it: a macOS job runs after the merge alone",
                runs[0].event.run()
            ));
            continue;
        };
        for run in &runs {
            match expr::condition(&condition, run) {
                Ok(false) => {}
                Ok(true) => out.push(format!(
                    "{at} {reason} and its `if: {condition}` holds for {}: a macOS job runs after the merge alone",
                    run.event.run()
                )),
                Err(e) => out.push(format!(
                    "{at} {reason}, and its `if: {condition}` cannot be evaluated for {}: {e}",
                    run.event.run()
                )),
            }
        }
    }
    Ok(())
}

/// Each of [`AFTER_MERGE`] is on a Mac and runs on a push to main.
fn after_merge(workflows: &[(String, String)], out: &mut Vec<String>) -> Result<(), String> {
    for (name, job) in AFTER_MERGE {
        let at = format!("{name}#{job}");
        let Some(text) = text(workflows, name) else {
            out.push(format!(
                "{at} is listed as a Mac job after the merge, and there is no {name}"
            ));
            continue;
        };
        if !workflows::job_names(text)?.iter().any(|j| j == job) || !on_mac(text, job) {
            out.push(format!(
                "{at} is listed as a Mac job after the merge, and is no job on a Mac: drop it from the list"
            ));
            continue;
        }
        if let Some(condition) = workflows::job_condition(text, job)? {
            match expr::condition(&condition, &PUSH) {
                Ok(true) => {}
                Ok(false) => out.push(format!(
                    "{at} is skipped on a push to main (`if: {condition}`): the Mac would be tested by no run"
                )),
                Err(e) => out.push(format!(
                    "{at}: its `if: {condition}` cannot be evaluated for a push to main: {e}"
                )),
            }
        }
    }
    Ok(())
}

/// What one cargo line selects: its packages, and whether it takes them whole (no `--lib`,
/// `--bin` or `--test`).
#[derive(Debug, PartialEq, Eq)]
pub struct Selection {
    pub packages: Vec<String>,
    pub whole: bool,
}

/// The selection of a `cargo test`, `cargo build` or `cargo check` line, read up to its `--`;
/// `None` for any other line.
pub fn selection(run: &str) -> Option<Selection> {
    let words: Vec<&str> = run.split_whitespace().collect();
    let rest = match words.as_slice() {
        ["cargo", "test" | "build" | "check", rest @ ..] => rest,
        _ => return None,
    };
    let mut s = Selection {
        packages: Vec::new(),
        whole: true,
    };
    let mut words = rest.iter().take_while(|w| **w != "--");
    while let Some(w) = words.next() {
        match *w {
            "-p" | "--package" => s.packages.extend(words.next().map(|p| (*p).to_owned())),
            "--test" | "--bin" => {
                s.whole = false;
                words.next();
            }
            "--lib" => s.whole = false,
            _ => {}
        }
    }
    Some(s)
}

/// Every crate a `cargo test` step of a Mac job of [`AFTER_MERGE`] tests whole is in a darwin
/// `--tests` check of ci.yml's `lint` job; a crate two steps of one job test is named once.
fn cross_check(workflows: &[(String, String)], out: &mut Vec<String>) -> Result<(), String> {
    let Some(ci) = text(workflows, "ci.yml") else {
        return Ok(());
    };
    let checked: Vec<String> = workflows::job_steps(ci, "lint")?
        .iter()
        .filter_map(|s| s.run.as_deref())
        .filter(|r| r.contains("--target aarch64-apple-darwin") && r.contains(" --tests"))
        .filter_map(selection)
        .flat_map(|s| s.packages)
        .collect();
    for (name, job) in AFTER_MERGE {
        let Some(text) = text(workflows, name) else {
            continue;
        };
        if !workflows::job_names(text)?.iter().any(|j| j == job) {
            continue;
        }
        let tested = workflows::job_steps(text, job)?
            .into_iter()
            .filter_map(|s| s.run)
            .filter(|r| r.starts_with("cargo test "))
            .filter_map(|r| selection(&r))
            .filter(|s| s.whole)
            .flat_map(|s| s.packages)
            .collect::<std::collections::BTreeSet<String>>();
        for p in tested {
            if !checked.contains(&p) {
                out.push(format!(
                    "{name}#{job} tests {p} whole, and ci.yml's `lint` job does not check its tests for \
                     aarch64-apple-darwin: add `-p {p}` there"
                ));
            }
        }
    }
    Ok(())
}

/// The repository's workflows, `(file name, text)`.
#[cfg(test)]
fn real_files() -> Vec<(String, String)> {
    let root = super::repo_root();
    let workflows: Vec<(String, String)> = super::listed_files(&root)
        .iter()
        .filter(|f| super::is_workflow(f))
        .filter_map(|f| {
            let text = std::fs::read_to_string(root.join(f)).ok()?;
            Some((f.strip_prefix(WORKFLOW_DIR)?.to_owned(), text))
        })
        .collect();
    assert!(
        AFTER_MERGE
            .iter()
            .all(|(name, _)| text(&workflows, name).is_some()),
        "the workflows were not found; the lint would check nothing: {:?}",
        workflows.iter().map(|(n, _)| n).collect::<Vec<_>>()
    );
    workflows
}

#[test]
fn no_pull_request_or_queue_entry_runs_a_mac_and_main_does() {
    // Catches, on the real files: a macOS job (or one that needs or calls one) that a pull
    // request or a merge queue entry runs, an after-merge Mac job that no push to main runs or
    // that is gone, and a crate it tests whole that the Linux check misses.
    assert_eq!(problems(&real_files()), Vec::<String>::new());
}
