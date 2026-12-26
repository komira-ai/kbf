use std::time::Duration;

use js_proto::v1::{Constraints, Job, JobSpec};
use kbf_front::Finished;
use kbf_proto::google::rpc::ErrorInfo;
use kbf_proto::reapi::{self, ActionResult, ExecutedActionMetadata, OutputFile};
use prost::Message as _;
use prost_types::Timestamp;
use tonic::Code;

use super::*;
use crate::executor::mac::MacOptions;

const SECOND: Duration = Duration::from_secs(1);

fn cfg() -> Config {
    Config::new("front-1")
}

/// A result of `exit_code` whose execution starts and ends as `span` says, in nanoseconds of
/// the epoch: absent when `None`.
fn result_of(exit_code: i32, span: Option<(Option<i128>, Option<i128>)>) -> ActionResult {
    let at = |nanos: Option<i128>| {
        nanos.map(|nanos| Timestamp {
            seconds: i64::try_from(nanos / 1_000_000_000).expect("seconds"),
            nanos: i32::try_from(nanos % 1_000_000_000).expect("nanos"),
        })
    };
    ActionResult {
        exit_code,
        execution_metadata: span.map(|(start, end)| ExecutedActionMetadata {
            execution_start_timestamp: at(start),
            execution_completed_timestamp: at(end),
            ..ExecutedActionMetadata::default()
        }),
        ..ActionResult::default()
    }
}

/// A result of `exit_code` whose command ran `ran`.
fn ran_for(exit_code: i32, ran: Duration) -> Box<ActionResult> {
    let start = 1_000 * 1_000_000_000_i128;
    let end = start + i128::try_from(ran.as_nanos()).expect("nanos");
    Box::new(result_of(exit_code, Some((Some(start), Some(end)))))
}

/// A job of the class `class` on Linux, labelled with `limit` when it has one.
fn job_of(class: Option<&str>, limit: Option<&str>) -> Job {
    let labels = [(SIZE_CLASS_LABEL, class), (TIME_LIMIT_LABEL, limit)]
        .into_iter()
        .filter_map(|(key, value)| Some((key.to_owned(), value?.to_owned())))
        .collect();
    Job {
        id: "k0123abcd-7-8".to_owned(),
        spec: Some(JobSpec {
            labels,
            constraints: Some(cfg().constraints()),
            ..JobSpec::default()
        }),
        ..Job::default()
    }
}

fn info_of(status: &rpc::Status) -> ErrorInfo {
    let detail = status.details.first().expect("a detail");
    assert_eq!(detail.type_url, "type.googleapis.com/google.rpc.ErrorInfo");
    ErrorInfo::decode(detail.value.as_slice()).expect("an ErrorInfo")
}

/// Catches an action's own timeout overridden by its class's history, or a limit from history
/// that is not four times the slowest run held to the least and the largest: a named timeout is
/// kept whatever the history; an unnamed one is four times the slowest run, at least
/// `default_timeout` and at most `max_run` (with a slowest run so long that four times it does
/// not fit a duration), and `max_run` with no history.
#[test]
fn a_limit_is_the_actions_own_else_four_times_its_class_slowest_run_held_to_the_bounds() {
    let cfg = cfg();
    let of = |named, slowest| TimeLimit::of(named, slowest, &cfg);
    let named = Some(7 * SECOND);
    assert_eq!(
        of(named, Some(9_000 * SECOND)),
        TimeLimit {
            limit: 7 * SECOND,
            from: LimitFrom::Action,
        }
    );
    let from_history = |slowest: Duration, limit: Duration| {
        assert_eq!(
            of(None, Some(slowest)),
            TimeLimit {
                limit,
                from: LimitFrom::History(slowest),
            },
            "{slowest:?}"
        );
    };
    from_history(1_000 * SECOND, 4_000 * SECOND);
    from_history(749 * SECOND, cfg.default_timeout);
    from_history(SECOND, cfg.default_timeout);
    from_history(3_526 * SECOND, cfg.max_run);
    from_history(Duration::MAX, cfg.max_run);
    assert_eq!(
        of(None, None),
        TimeLimit {
            limit: cfg.max_run,
            from: LimitFrom::MaxRun,
        }
    );
    assert_eq!(cfg.max_run, 14_100 * SECOND);
    assert_eq!(HISTORY_MULTIPLE, 4);
}

/// Catches a label that does not read back as the limit it was written for, one outside the
/// job service's alphabet or over its 63 bytes, and a value that is not a label of a limit read
/// as one: each source writes and reads back, to the millisecond, at the longest the longest
/// limit writes; anything else reads as no limit.
#[test]
fn a_limit_label_reads_back_as_its_limit_and_nothing_else_reads_as_one() {
    let longest = Duration::from_millis(u64::MAX);
    for limit in [
        TimeLimit {
            limit: Duration::from_millis(1_500),
            from: LimitFrom::Action,
        },
        TimeLimit {
            limit: 4_000 * SECOND,
            from: LimitFrom::History(1_000 * SECOND),
        },
        TimeLimit {
            limit: 14_100 * SECOND,
            from: LimitFrom::MaxRun,
        },
        TimeLimit {
            limit: longest,
            from: LimitFrom::History(longest),
        },
    ] {
        let label = limit.label();
        let alphabet = |c: char| matches!(c, 'a'..='z' | '0'..='9' | '.' | '_' | '-');
        assert!((1..=63).contains(&label.len()), "{label}");
        assert!(label.chars().all(alphabet), "{label}");
        assert_eq!(TimeLimit::parse(&label), Some(limit), "{label}");
    }
    let labels = ["action-1500", "history-4000000-1000000", "max-run-14100000"];
    let written: Vec<String> = [
        TimeLimit::of(Some(Duration::from_millis(1_500)), None, &cfg()),
        TimeLimit::of(None, Some(1_000 * SECOND), &cfg()),
        TimeLimit::of(None, None, &cfg()),
    ]
    .into_iter()
    .map(TimeLimit::label)
    .collect();
    assert_eq!(written, labels);
    for value in [
        "",
        "action-",
        "action-x",
        "max-run-",
        "max-run--1",
        "history-",
        "history-4000",
        "history-4000-",
        "history-x-1000",
        "history-4000-x",
        "timeout-4000",
        "action-18446744073709551616",
    ] {
        assert_eq!(TimeLimit::parse(value), None, "{value:?}");
    }
}

/// Catches a run time read from anything but the execution the result claims: the span from its
/// start to its end, to the nanosecond, and none when the result claims no execution, leaves out
/// either end, or ends before it starts.
#[test]
fn a_commands_run_time_is_the_span_of_its_claimed_execution() {
    let ran = |span| ran_of(&result_of(0, span));
    let start = 5_i128 * 1_000_000_000;
    assert_eq!(
        ran(Some((Some(start), Some(start + 1_500_000_001)))),
        Some(Duration::from_nanos(1_500_000_001))
    );
    assert_eq!(ran(Some((Some(start), Some(start)))), Some(Duration::ZERO));
    assert_eq!(ran(None), None);
    assert_eq!(ran(Some((None, Some(start)))), None);
    assert_eq!(ran(Some((Some(start), None))), None);
    assert_eq!(ran(Some((Some(start), Some(start - 1)))), None);
}

/// Catches a class's slowest run lowered by a faster one, a class's runs taught to another, and a
/// full history that drops a class in use: the slowest run of each class is kept, and past the
/// cap the class looked up or taught longest ago is dropped, a lookup counting as a use.
#[test]
fn the_history_keeps_each_class_slowest_run_and_drops_the_one_used_longest_ago() {
    let history = History::new(2);
    assert_eq!(history.slowest("a"), None);
    history.saw("a".to_owned(), 10 * SECOND);
    history.saw("a".to_owned(), 5 * SECOND);
    history.saw("b".to_owned(), 20 * SECOND);
    assert_eq!(history.slowest("a"), Some(10 * SECOND));
    history.saw("a".to_owned(), 30 * SECOND);
    assert_eq!(history.slowest("a"), Some(30 * SECOND));
    assert_eq!(history.slowest("b"), Some(20 * SECOND));
    // `a` was used after `b` was taught, then `b` looked up: `a` is the older.
    history.saw("c".to_owned(), SECOND);
    assert_eq!(history.classes_held(), 2);
    assert_eq!(history.slowest("a"), None);
    assert_eq!(history.slowest("b"), Some(20 * SECOND));
    assert_eq!(history.slowest("c"), Some(SECOND));
    let one = History::new(0);
    one.saw("x".to_owned(), SECOND);
    one.saw("y".to_owned(), SECOND);
    assert_eq!(one.classes_held(), 1);
    assert_eq!(one.slowest("y"), Some(SECOND));
    assert_eq!(History::default().cap, MAX_CLASSES);
}

/// Catches a class kept apart from itself or run together with another system's: the key is
/// the system the job's constraints name and its size class, Linux's the same from an action's
/// facts as from its job's constraints, and a Mac's apart.
#[test]
fn a_class_is_kept_per_system() {
    assert_eq!(class_key(os_of(&System::Linux), "c"), "linux c");
    assert_eq!(
        os_of(&System::Linux),
        cfg().constraints().os,
        "a Linux job's constraints name the system its facts give"
    );
    let mac = System::Macos {
        os_version: None,
        options: MacOptions::default(),
    };
    assert_eq!(class_key(os_of(&mac), "c"), "macos c");
}

/// Catches a run that did not succeed teaching its class, or a run of no class teaching one: a
/// result that exited 0 with a claimed execution, of a job labelled with its class, teaches the
/// class its run time; one that exited nonzero, claims no execution, or whose job has no spec,
/// no class label or no constraints teaches nothing. Each is answered as the action's result.
#[test]
fn only_a_clean_run_of_a_class_teaches_it() {
    let history = History::default();
    let key = class_key(LINUX_OS, "c");
    let ran = |job: &Job, result: Box<ActionResult>| {
        let (end, finished) = answer(&history, job, false, result.clone());
        assert_eq!(end, RunEnd::Ran);
        assert_eq!(finished, Finished::Ran(result));
    };
    ran(&job_of(Some("c"), None), ran_for(1, 50 * SECOND));
    ran(&job_of(Some("c"), None), Box::new(result_of(0, None)));
    ran(&job_of(None, None), ran_for(0, 50 * SECOND));
    ran(&Job::default(), ran_for(0, 50 * SECOND));
    let mut bare = job_of(Some("c"), None);
    if let Some(spec) = bare.spec.as_mut() {
        spec.constraints = None;
    }
    ran(&bare, ran_for(0, 50 * SECOND));
    assert_eq!(history.slowest(&key), None);
    ran(&job_of(Some("c"), None), ran_for(0, 40 * SECOND));
    assert_eq!(history.slowest(&key), Some(40 * SECOND));
    let mac = Job {
        spec: Some(JobSpec {
            labels: [(SIZE_CLASS_LABEL.to_owned(), "c".to_owned())].into(),
            constraints: Some(Constraints {
                os: MAC_OS.to_owned(),
                ..Constraints::default()
            }),
            ..JobSpec::default()
        }),
        ..Job::default()
    };
    ran(&mac, ran_for(0, 90 * SECOND));
    assert_eq!(history.slowest(&key), Some(40 * SECOND));
    assert_eq!(history.slowest("macos c"), Some(90 * SECOND));
}

/// Catches a kill from outside the task tool, or a job of an older release, answered as a time
/// limit, and a kill at the limit answered as the action's result: only a run the task tool says
/// SIGKILL ended, whose job's label names a limit and whose command ran at least that limit, is
/// `DEADLINE_EXCEEDED`; one that ran less (a kill from outside), one the task tool did not say
/// was killed, a job with no label or a label that names no limit, and a result that claims no
/// execution are each the action's result.
#[test]
fn only_a_run_killed_after_its_whole_limit_is_answered_as_killed_at_it() {
    let history = History::default();
    let limit = TimeLimit::of(Some(60 * SECOND), None, &cfg()).label();
    let labelled = job_of(Some("c"), Some(&limit));
    let ran = |job: &Job, killed: bool, result: Box<ActionResult>| {
        let (end, finished) = answer(&history, job, killed, result.clone());
        assert_eq!(end, RunEnd::Ran, "{finished:?}");
        assert_eq!(finished, Finished::Ran(result));
    };
    ran(
        &labelled,
        true,
        ran_for(137, 60 * SECOND - Duration::from_nanos(1)),
    );
    ran(&labelled, false, ran_for(137, 60 * SECOND));
    ran(&job_of(Some("c"), None), true, ran_for(137, 60 * SECOND));
    ran(
        &job_of(Some("c"), Some("x")),
        true,
        ran_for(137, 60 * SECOND),
    );
    ran(&labelled, true, Box::new(result_of(137, None)));
    let (end, finished) = answer(&history, &labelled, true, ran_for(137, 61 * SECOND));
    assert_eq!(end, RunEnd::TimeLimit);
    assert!(
        matches!(finished, Finished::TimedOut { .. }),
        "{finished:?}"
    );
}

/// Catches a kill at the limit answered without the action's partial result, or with its
/// outputs: the status is `DEADLINE_EXCEEDED` with one `ErrorInfo` of kbf's domain and reason
/// `ACTION_TIME_LIMIT`, its metadata the limit, its source and the run in milliseconds (and the
/// slowest run for a limit from history), the message writes a run of part of a second to the
/// millisecond, and the partial result keeps the exit code, both streams and the execution, and
/// no output.
#[test]
fn a_kill_at_the_limit_is_answered_with_its_partial_result_and_named() {
    let limit = TimeLimit::of(None, Some(Duration::from_millis(1_000_250)), &cfg());
    let label = limit.label();
    let job = job_of(Some("c"), Some(&label));
    let digest = |hash: &str| {
        Some(reapi::Digest {
            hash: hash.repeat(32),
            size_bytes: 1,
        })
    };
    let mut result = ran_for(137, Duration::from_millis(4_001_000));
    result.stdout_raw = b"out".to_vec();
    result.stdout_digest = digest("aa");
    result.stderr_raw = b"err".to_vec();
    result.stderr_digest = digest("bb");
    result.output_files = vec![OutputFile {
        path: "out/a.o".to_owned(),
        ..OutputFile::default()
    }];
    let execution = result.execution_metadata.clone();
    let (end, finished) = answer(&History::default(), &job, true, result);
    assert_eq!(end, RunEnd::TimeLimit);
    let Finished::TimedOut { status, partial } = finished else {
        panic!("not a time limit");
    };
    assert_eq!(status.code, Code::DeadlineExceeded as i32);
    assert_eq!(
        status.message,
        "the action was killed at its time limit of 4001 s, from the slowest successful run of \
         its class, 1000.250 s (4 times it, within --executor-default-timeout-secs and \
         --executor-max-run-secs), as it names no timeout; its command ran 4001 s"
    );
    assert_eq!(status.details.len(), 1);
    let info = info_of(&status);
    assert_eq!(info.reason, TIME_LIMIT_REASON);
    assert_eq!(info.domain, kbf_front::ERROR_DOMAIN);
    let metadata: std::collections::BTreeMap<_, _> = info.metadata.into_iter().collect();
    let want: std::collections::BTreeMap<String, String> = [
        ("from", "history"),
        ("limit_ms", "4001000"),
        ("ran_ms", "4001000"),
        ("slowest_ms", "1000250"),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_owned(), value.to_owned()))
    .collect();
    assert_eq!(metadata, want);
    assert_eq!(
        *partial,
        ActionResult {
            exit_code: 137,
            stdout_raw: b"out".to_vec(),
            stdout_digest: digest("aa"),
            stderr_raw: b"err".to_vec(),
            stderr_digest: digest("bb"),
            execution_metadata: execution,
            ..ActionResult::default()
        }
    );
}
