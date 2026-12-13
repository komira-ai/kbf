//! [`problems`] on the real files with one change made, so each rule refuses it, and the
//! boundaries each rule lets through.

use super::*;

/// The problems of the real workflows with the first `from` in the workflow `file` replaced by
/// `to`. The change must alter the text.
fn changed_to(file: &str, from: &str, to: &str) -> Vec<String> {
    let mut workflows = real_files();
    let text = &mut workflows
        .iter_mut()
        .find(|(n, _)| n == file)
        .unwrap_or_else(|| panic!("no {file}"))
        .1;
    let changed = text.replacen(from, to, 1);
    assert_ne!(&changed, text, "{file}: `{from}` is not in the file");
    *text = changed;
    problems(&workflows)
}

/// `found` is exactly `want`.
fn is(found: &[String], want: &[&str]) {
    assert_eq!(found, want, "the problems found");
}

/// Some line of `found` starts with `head` and holds `part`.
fn has_line(found: &[String], head: &str, part: &str) {
    assert!(
        found
            .iter()
            .any(|f| f.starts_with(head) && f.contains(part)),
        "want a line starting {head:?} with {part:?} in {found:#?}"
    );
}

/// ci.yml's `task-macos`, from its name to its runner.
const TASK_MACOS: &str =
    "  task-macos:\n    if: ${{ github.event_name == 'push' }}\n    runs-on: macos-latest\n";

/// [`TASK_MACOS`] with the `if:` `condition`, or none.
fn task_macos_if(condition: Option<&str>) -> String {
    match condition {
        Some(c) => format!("  task-macos:\n    if: {c}\n    runs-on: macos-latest\n"),
        None => "  task-macos:\n    runs-on: macos-latest\n".to_owned(),
    }
}

/// The `if:` of artifacts.yml's darwin build and of the two sums jobs that need it.
const DARWIN_IF: &str = "${{ (github.event_name == 'push') && inputs.stage != 'sign' }}";

/// The `if:` of artifacts.yml's Linux build and sums jobs: a pull request with the label.
const LABEL_IF: &str = "${{ (github.event_name != 'pull_request' || contains(github.event.pull_request.labels.*.name, 'needs-artifacts')) && inputs.stage != 'sign' }}";

#[test]
fn a_mac_job_a_pull_request_or_queue_entry_runs_is_refused() {
    // Catches: ci.yml's `task-macos` back on a pull request or in the merge queue (its gate
    // dropped, or one that holds for either run), artifacts.yml's darwin build back behind the
    // pull request label, and a macOS job added to a pull-request workflow, its runner spelt in
    // any case.
    is(
        &changed_to("ci.yml", TASK_MACOS, &task_macos_if(None)),
        &[
            "ci.yml#task-macos runs on a Mac and has no `if:`, so a pull request run runs it: a \
           macOS job runs after the merge alone",
        ],
    );
    is(
        &changed_to(
            "ci.yml",
            TASK_MACOS,
            &task_macos_if(Some("${{ github.event_name != 'pull_request' }}")),
        ),
        &[
            "ci.yml#task-macos runs on a Mac and its `if: ${{ github.event_name != 'pull_request' \
           }}` holds for a merge queue run: a macOS job runs after the merge alone",
        ],
    );
    is(
        &changed_to(
            "ci.yml",
            TASK_MACOS,
            &task_macos_if(Some("${{ github.event_name != 'merge_group' }}")),
        ),
        &[
            "ci.yml#task-macos runs on a Mac and its `if: ${{ github.event_name != 'merge_group' \
           }}` holds for a pull request run: a macOS job runs after the merge alone",
        ],
    );
    let found = changed_to(
        "artifacts.yml",
        &format!("    if: {DARWIN_IF}\n    runs-on: macos-15"),
        &format!("    if: {LABEL_IF}\n    runs-on: macos-15"),
    );
    // The label condition reads a pull request's labels, which the model does not hold: it is
    // reported for both runs, never passed.
    for run in ["a pull request run", "a merge queue run"] {
        has_line(
            &found,
            &format!("artifacts.yml#darwin-arm64 runs on a Mac, and its `if: {LABEL_IF}`"),
            &format!("cannot be evaluated for {run}: "),
        );
    }
    for runner in ["macos-15", "MacOS-15"] {
        is(
            &changed_to(
                "host-install-linux.yml",
                "runs-on: ubuntu",
                &format!("runs-on: {runner}\n    # was: ubuntu"),
            ),
            &[
                "host-install-linux.yml#real-linux runs on a Mac and has no `if:`, so a pull \
               request run runs it: a macOS job runs after the merge alone",
            ],
        );
    }
}

#[test]
fn a_job_that_needs_or_calls_a_mac_job_is_held_to_the_same_gate() {
    // Catches: a sums job of the darwin build given the Linux label condition (it would wait on,
    // or with `always()` run without, a Mac on a pull request), and a pull-request workflow that
    // calls a workflow with a macOS job, which runs that job before the merge.
    let found = changed_to(
        "artifacts.yml",
        &format!("  sums-darwin-arm64:\n    needs: [darwin-arm64]\n    if: {DARWIN_IF}\n"),
        &format!("  sums-darwin-arm64:\n    needs: [darwin-arm64]\n    if: {LABEL_IF}\n"),
    );
    for run in ["a pull request run", "a merge queue run"] {
        has_line(
            &found,
            &format!(
                "artifacts.yml#sums-darwin-arm64 needs `darwin-arm64`, which runs on a Mac, and its \
                 `if: {LABEL_IF}`"
            ),
            &format!("cannot be evaluated for {run}: "),
        );
    }
    is(
        &changed_to(
            "host-install-linux.yml",
            "jobs:\n",
            "jobs:\n  beta:\n    uses: ./.github/workflows/beta.yml\n",
        ),
        &[
            "host-install-linux.yml#beta calls beta.yml, which has a job on a Mac and has no \
           `if:`, so a pull request run runs it: a macOS job runs after the merge alone",
        ],
    );
    // The same call gated off every run before the merge is let through.
    is(
        &changed_to(
            "host-install-linux.yml",
            "jobs:\n",
            "jobs:\n  beta:\n    if: ${{ github.event_name == 'push' }}\n    uses: ./.github/workflows/beta.yml\n",
        ),
        &[],
    );
}

#[test]
fn each_run_before_the_merge_is_checked_only_for_a_workflow_it_starts() {
    // Catches: the lint reading a workflow for an event it has no trigger for (a gate that
    // holds only there is no problem), or reading a push-only workflow at all.
    let mut workflows = real_files();
    let ci = &mut workflows
        .iter_mut()
        .find(|(n, _)| n == "ci.yml")
        .expect("ci.yml")
        .1;
    *ci = ci.replacen("  pull_request:\n", "", 1).replacen(
        TASK_MACOS,
        &task_macos_if(Some("${{ github.event_name != 'merge_group' }}")),
        1,
    );
    is(&problems(&workflows), &[]);
    // beta.yml (called on a push) and macos-farm.yml (a push) gate their jobs on nothing here.
    is(
        &changed_to(
            "macos-farm.yml",
            "    runs-on: ubuntu-24.04\n",
            "    runs-on: macos-15\n",
        ),
        &[],
    );
}

#[test]
fn a_gate_the_lint_cannot_read_is_refused_not_passed() {
    // Catches: a condition with a context the model does not hold taken as false (so a Mac job
    // gated on it would pass unexamined) for a run before the merge, or for the push after it.
    let cond = "${{ github.workflow == 'ci' }}";
    is(
        &changed_to("ci.yml", TASK_MACOS, &task_macos_if(Some(cond))),
        &[
            "ci.yml#task-macos runs on a Mac, and its `if: ${{ github.workflow == 'ci' }}` cannot \
             be evaluated for a pull request run: `github.workflow`, which this lint does not \
             model for a pull request run",
            "ci.yml#task-macos runs on a Mac, and its `if: ${{ github.workflow == 'ci' }}` cannot \
             be evaluated for a merge queue run: `github.workflow`, which this lint does not \
             model for a merge queue run",
            "ci.yml#task-macos: its `if: ${{ github.workflow == 'ci' }}` cannot be evaluated for a \
             push to main: `github.workflow`, which this lint does not model for a push to main",
        ],
    );
}

#[test]
fn an_after_merge_mac_job_no_push_runs_or_that_is_gone_is_refused() {
    // Catches: `task-macos` gated off a push too (the Mac then tested by no run), and a listed
    // job moved off a Mac, renamed, or its workflow deleted.
    is(
        &changed_to(
            "ci.yml",
            TASK_MACOS,
            &task_macos_if(Some("${{ github.event_name == 'release' }}")),
        ),
        &[
            "ci.yml#task-macos is skipped on a push to main (`if: ${{ github.event_name == \
           'release' }}`): the Mac would be tested by no run",
        ],
    );
    is(
        &changed_to(
            "beta.yml",
            "  native-macos:\n    runs-on: macos-26\n",
            "  native-macos:\n    runs-on: ubuntu-24.04\n",
        ),
        &[
            "beta.yml#native-macos is listed as a Mac job after the merge, and is no job on a Mac: \
           drop it from the list",
        ],
    );
    is(
        &changed_to("beta.yml", "  native-macos:\n", "  native-mac:\n"),
        &[
            "beta.yml#native-macos is listed as a Mac job after the merge, and is no job on a Mac: \
           drop it from the list",
        ],
    );
    let mut workflows = real_files();
    workflows.retain(|(n, _)| n != "beta.yml");
    is(
        &problems(&workflows),
        &["beta.yml#native-macos is listed as a Mac job after the merge, and there is no beta.yml"],
    );
}

#[test]
fn a_crate_an_after_merge_mac_job_tests_whole_and_the_linux_check_misses_is_refused() {
    // Catches: a crate a Mac job tests whole that ci.yml's darwin `--tests` check leaves out, so
    // a macOS compile error in it reaches main from a pull request that runs no Mac.
    is(
        &changed_to(
            "ci.yml",
            " -p kbf-outputs -p update-register -p kbf-seatbelt",
            " -p kbf-outputs -p kbf-seatbelt",
        ),
        &[
            "beta.yml#native-macos tests update-register whole, and ci.yml's `lint` job does not \
           check its tests for aarch64-apple-darwin: add `-p update-register` there",
        ],
    );
    is(
        &changed_to(
            "ci.yml",
            "--target aarch64-apple-darwin --tests -p kbf-task",
            "--target aarch64-apple-darwin -p kbf-task",
        ),
        &[
            "ci.yml#task-macos tests kbf-task whole, and ci.yml's `lint` job does not check its \
           tests for aarch64-apple-darwin: add `-p kbf-task` there",
        ],
    );
}

#[test]
fn a_cargo_line_selects_its_packages_and_targets() {
    // Catches: a reader that takes a test filter after `--` for a package, misses `--package`,
    // or reads a line that selects one target as testing the crate whole.
    let s = |run: &str| selection(run);
    assert_eq!(
        s("cargo test -p a --package b --locked -- -p not-a-package --test nor"),
        Some(Selection {
            packages: vec!["a".into(), "b".into()],
            whole: true,
        })
    );
    assert_eq!(
        s("cargo test -p a --test t1 --test t2 -- --nocapture"),
        Some(Selection {
            packages: vec!["a".into()],
            whole: false,
        })
    );
    for partial in ["cargo build -p a --bin b", "cargo check -p a --lib"] {
        assert_eq!(
            s(partial),
            Some(Selection {
                packages: vec!["a".into()],
                whole: false,
            }),
            "{partial}"
        );
    }
    assert_eq!(s("cargo xtask fetch --url x"), None);
    assert_eq!(s("sw_vers"), None);
}
