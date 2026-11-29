//! A job whose host ran out of memory, ended by the job service once it gave up placing it
//! again (reason host-memory): the farm's fault, answered at once and never run again here,
//! and never the action's own out-of-memory.

use js_proto::v1::{Job, JobResult, JobState, ResultReason};
use tonic::Code;

use super::{HOST_MEMORY, Settled, Verdict, judge};

/// A job that ended in `state` on `host` (empty: none named).
fn job(state: JobState, host: &str) -> Job {
    Job {
        id: "k0123abcd-4-9".to_owned(),
        state: state.into(),
        host_id: host.to_owned(),
        ..Job::default()
    }
}

/// A result of `state` for the job service's host-memory reason, with exit code 137, as the
/// kernel's kill leaves it.
fn host_memory(state: JobState) -> JobResult {
    JobResult {
        state: state.into(),
        reason: HOST_MEMORY,
        exit_code: Some(137),
        ..JobResult::default()
    }
}

/// Catches the job service's host-memory reason being read as a reason this server does not
/// know, as the action's own memory kill, or as an ending to run again: a failed job with it is
/// `host-memory`, naming the job's host, never retried (the job service placed it again itself
/// and gave up), and answered `UNAVAILABLE` with a message naming the reason and the host and
/// saying it is not the action's limit, with no `ACTION_OUT_OF_MEMORY` detail.
#[test]
fn a_job_its_host_ran_out_of_memory_for_is_a_farm_fault_answered_at_once() {
    let verdict = judge(
        &job(JobState::Failed, "host-a"),
        &host_memory(JobState::Failed),
    );
    let Verdict::Settled(settled) = verdict else {
        panic!("not settled: {verdict:?}");
    };
    assert_eq!(settled, Settled::HostMemory("host-a".to_owned()));
    assert!(!settled.retried());
    let status = settled.status();
    assert_eq!(status.code, Code::Unavailable as i32);
    assert_eq!(
        status.message,
        "the job's host ran out of memory (host-memory, last on host host-a), and the job \
         service placed it again until it gave up (not the action's own memory limit)"
    );
    assert!(status.details.is_empty(), "{status:?}");
}

/// Catches a host-memory ending whose job names no host being answered with an empty host:
/// the message says "its host".
#[test]
fn a_host_memory_ending_with_no_host_says_its_host() {
    let verdict = judge(&job(JobState::Failed, ""), &host_memory(JobState::Failed));
    assert_eq!(
        verdict,
        Verdict::Settled(Settled::HostMemory(String::new()))
    );
    let Verdict::Settled(settled) = verdict else {
        panic!("not settled");
    };
    assert_eq!(
        settled.status().message,
        "the job's host ran out of memory (host-memory, last on its host), and the job \
         service placed it again until it gave up (not the action's own memory limit)"
    );
}

/// Catches the host-memory reason being read ahead of an input failure the same result names:
/// the inputs are read first, as for every other reason.
#[test]
fn an_input_failure_is_read_before_host_memory() {
    let result = JobResult {
        input_failure: Some("input-unreadable".to_owned()),
        ..host_memory(JobState::Failed)
    };
    let verdict = judge(&job(JobState::Failed, "host-a"), &result);
    assert!(
        matches!(verdict, Verdict::Settled(Settled::InputFailed(_))),
        "{verdict:?}"
    );
}

/// Catches the host-memory reason deciding the ending of a job that did not fail: a job that
/// succeeded with it is not a clean result, by the promotion rule, and a job cancelled by
/// another client is that, whatever the reason.
#[test]
fn the_host_memory_reason_decides_only_a_failed_job() {
    assert_eq!(
        judge(
            &job(JobState::Succeeded, "host-a"),
            &host_memory(JobState::Succeeded)
        ),
        Verdict::Settled(Settled::Infra(format!(
            "the job succeeded for a reason other than its exit ({})",
            ResultReason::Unspecified.as_str_name()
        )))
    );
    assert_eq!(
        judge(
            &job(JobState::Cancelled, "host-a"),
            &host_memory(JobState::Cancelled)
        ),
        Verdict::Settled(Settled::Infra(
            "the job was cancelled by another client".to_owned()
        ))
    );
}

/// Catches a reason number past host-memory, which this server does not know, being read as
/// host-memory or as the action's memory kill: it stays an ending for a reason this server does
/// not know.
#[test]
fn a_reason_number_past_host_memory_is_still_unknown() {
    let result = JobResult {
        reason: HOST_MEMORY + 1,
        ..host_memory(JobState::Failed)
    };
    assert_eq!(
        judge(&job(JobState::Failed, "host-a"), &result),
        Verdict::Settled(Settled::Infra(
            "the job failed for a reason this server does not know".to_owned()
        ))
    );
}
