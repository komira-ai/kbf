//! The pull request gate of the build jobs, read on the workflow of `rules` changed one way at a
//! time: a Linux build job runs on a pull request only with the label `needs-artifacts`, and the
//! darwin build names no label, so no pull request takes a macOS runner.

use super::*;

#[test]
fn a_linux_build_job_runs_on_a_pull_request_only_with_the_label() {
    // Catches: a Linux build job left without the label condition, so every pull request
    // queues a runner for it (the load this gate removes).
    let w = good();
    let line = format!(
        "    if: ${{{{ github.event_name != 'pull_request' || contains(github.event.pull_request.labels.*.name, '{PR_LABEL}') }}}}\n"
    );
    assert!(w.contains(&line), "the fixture's condition");
    let linux: Vec<&str> = BUILD_JOBS
        .iter()
        .copied()
        .filter(|j| *j != DARWIN_JOB)
        .collect();
    let parts: Vec<&str> = w.split(&line).collect();
    assert_eq!(
        parts.len(),
        linux.len() + 1,
        "one condition per Linux build job"
    );
    for (k, job) in linux.iter().enumerate() {
        let mut without_one = String::new();
        for (i, part) in parts.iter().enumerate() {
            without_one.push_str(part);
            if i < linux.len() && i != k {
                without_one.push_str(&line);
            }
        }
        names(
            &without_one,
            &[&format!("the build job `{job}` does not run")],
        );
    }
}

#[test]
fn the_darwin_build_names_no_label() {
    // Catches: the darwin build given the label condition again, so a labelled pull request
    // takes a macOS runner (`a_workflow_meeting_every_rule_passes` holds that the push-only
    // darwin build of `good` is not refused for lacking the label).
    let w = good();
    let labelled = w.replacen(
        &format!("  {DARWIN_JOB}:\n    if: {DARWIN_IF}\n"),
        &format!(
            "  {DARWIN_JOB}:\n    if: ${{{{ github.event_name != 'pull_request' || contains(github.event.pull_request.labels.*.name, '{PR_LABEL}') }}}}\n"
        ),
        1,
    );
    assert_ne!(labelled, w, "the fixture's darwin condition");
    names(
        &labelled,
        &[&format!(
            "the build job `{DARWIN_JOB}` runs on a pull request with the label `{PR_LABEL}`"
        )],
    );
}
