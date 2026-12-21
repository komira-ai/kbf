//! A job whose action was killed (at its deadline, or by a SIGKILL the task tool did not send):
//! the task tool commits the object and exits 16, so the job ends failed, for its exit, with
//! exit code 16. The action ran, and the pack is ingested as a clean result's is.

use js_proto::v1::{Job, JobResult, JobState, ResultReason};

use super::{HOST_MEMORY, Settled, Verdict, judge};

/// A job that ended in `state`.
fn job(state: JobState) -> Job {
    Job {
        id: "k0123abcd-4-9".to_owned(),
        state: state.into(),
        host_id: "host-a".to_owned(),
        ..Job::default()
    }
}

/// A result of `state`, for the job's exit, with `exit_code`.
fn exited(state: JobState, exit_code: Option<i32>) -> JobResult {
    JobResult {
        state: state.into(),
        reason: ResultReason::Exit.into(),
        exit_code,
        ..JobResult::default()
    }
}

/// Catches a killed action answered as the farm's failure: a failed job whose result says
/// failed, for its exit, with the task tool's exit 16, has its pack ingested.
#[test]
fn a_job_the_task_tool_ended_with_exit_16_is_ingested() {
    let verdict = judge(
        &job(JobState::Failed),
        &exited(JobState::Failed, Some(16)),
    );
    assert_eq!(verdict, Verdict::Ingest);
}

/// Catches exit 16 taken for more than it says: every other exit code of a failed job (the task
/// tool's failures 10 to 15, the codes beside 16, none), a failed job whose result does not say
/// failed, and a job that succeeded with exit 16, stay the farm's, run again.
#[test]
fn only_a_failed_job_and_result_with_exit_16_is_ingested() {
    let cases = [
        (JobState::Failed, exited(JobState::Failed, Some(15))),
        (JobState::Failed, exited(JobState::Failed, Some(17))),
        (JobState::Failed, exited(JobState::Failed, Some(1))),
        (JobState::Failed, exited(JobState::Failed, None)),
        (JobState::Failed, exited(JobState::Unspecified, Some(16))),
        (JobState::Failed, exited(JobState::Succeeded, Some(16))),
        (JobState::Succeeded, exited(JobState::Succeeded, Some(16))),
        (JobState::Succeeded, exited(JobState::Failed, Some(16))),
    ];
    for (state, result) in cases {
        let verdict = judge(&job(state), &result);
        let Verdict::Settled(Settled::Infra(why)) = &verdict else {
            panic!("{state:?} {result:?}: not infra: {verdict:?}");
        };
        assert!(!why.is_empty(), "{state:?} {result:?}");
    }
}

/// Catches exit 16 read before what the job service says of the host: an input failure, and
/// the host-memory reason, are still the farm's, whatever the exit code.
#[test]
fn an_input_failure_or_host_memory_beats_exit_16() {
    let input = JobResult {
        input_failure: Some("input-unreadable".to_owned()),
        ..exited(JobState::Failed, Some(16))
    };
    let verdict = judge(&job(JobState::Failed), &input);
    assert!(
        matches!(verdict, Verdict::Settled(Settled::InputFailed(_))),
        "{verdict:?}"
    );
    let host = JobResult {
        reason: HOST_MEMORY,
        ..exited(JobState::Failed, Some(16))
    };
    assert_eq!(
        judge(&job(JobState::Failed), &host),
        Verdict::Settled(Settled::HostMemory("host-a".to_owned()))
    );
}
