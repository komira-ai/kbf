//! The reason a host gave for an input it could not have (`input-unavailable`), as the callers
//! are answered and the log says it: the reason the agent carried, on one line, with nothing in
//! it that could name a secret or a host path, and bounded; every other start failure keeps its
//! fixed phrase.

use std::sync::{Arc, Mutex, PoisonError};

use js_proto::v1::{Job, JobResult, JobState, StartFailureCode};
use tonic::Code;

use super::{Settled, Verdict, judge};

/// What a test's log holds, as text.
#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

struct LogWriter(Log);

impl std::io::Write for LogWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        (self.0)
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Log {
    type Writer = LogWriter;

    fn make_writer(&'a self) -> LogWriter {
        LogWriter(self.clone())
    }
}

impl Log {
    fn text(&self) -> String {
        let bytes = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

/// The status the callers are answered, and the log, for a job that failed to start with
/// `code` and `detail`.
fn answered(code: StartFailureCode, detail: &str) -> ((Code, String), String) {
    let job = Job {
        id: "k0123abcd-7-1".to_owned(),
        state: JobState::FailedToStart.into(),
        start_failure: code.into(),
        start_failure_detail: detail.to_owned(),
        ..Job::default()
    };
    let log = Log::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(log.clone())
        .with_ansi(false)
        .finish();
    let verdict =
        tracing::subscriber::with_default(subscriber, || judge(&job, &JobResult::default()));
    let Verdict::Settled(settled @ Settled::Infra(_)) = verdict else {
        panic!("not a farm's ending: {verdict:?}");
    };
    let status = settled.status();
    ((Code::from(status.code), status.message), log.text())
}

/// The answer to an input-unavailable start whose detail is `detail`.
fn input_unavailable(detail: &str) -> ((Code, String), String) {
    answered(StartFailureCode::InputUnavailable, detail)
}

/// Catches a provider that did not mount a job's tree in time being answered as a bare
/// `input-unavailable`: the callers and the log get the host's reason, `provider-wait` and its
/// message, after the fixed phrase.
#[test]
fn a_provider_wait_is_answered_and_logged_with_the_hosts_reason() {
    let reason = "provider-wait: the provider tierstore did not mount cas/l/0a1b2c within 120s";
    let (status, log) = input_unavailable(&format!("input-unavailable: {reason}"));
    let message = format!("the job failed to start: input-unavailable: {reason}");
    assert_eq!(status, (Code::Unavailable, message.clone()));
    assert!(log.contains(&message), "{log}");
    assert!(log.contains("k0123abcd-7-1"), "{log}");
}

/// Catches a reason that does not lead with the code being dropped: it is given as it came.
#[test]
fn a_reason_without_the_leading_code_is_given_whole() {
    let (status, _) = input_unavailable("provider-wait: slow");
    assert_eq!(
        status,
        (
            Code::Unavailable,
            "the job failed to start: input-unavailable: provider-wait: slow".to_owned()
        )
    );
}

/// Catches an empty detail, the code alone, or a detail of nothing but spaces and separators
/// giving a dangling `: `: each is answered with the fixed phrase alone.
#[test]
fn no_reason_is_answered_with_the_fixed_phrase_alone() {
    for detail in ["", "input-unavailable", "input-unavailable: ", " :\n\t "] {
        let (status, _) = input_unavailable(detail);
        assert_eq!(
            status,
            (
                Code::Unavailable,
                "the job failed to start: input-unavailable".to_owned()
            ),
            "{detail:?}"
        );
    }
}

/// Catches a reason that quotes a URL, a flag, a key and value, an address or a host path
/// reaching the callers or the log: each such word is withheld or named a path, and the rest
/// of the reason is kept. Asserted in full, so nothing else of the secret survives.
#[test]
fn a_reason_never_gives_a_url_a_flag_a_setting_an_address_or_a_host_path() {
    let detail = "input-unavailable: provider-wait: fetch https://store/key?sig=MARKER-SECRET \
                  --pack-url token=MARKER-SECRET user@MARKER-SECRET /Users/build/.kbf/run failed";
    let (status, log) = input_unavailable(detail);
    let message = "the job failed to start: input-unavailable: provider-wait: fetch <withheld> \
                   <withheld> <withheld> <withheld> <path> failed";
    assert_eq!(status, (Code::Unavailable, message.to_owned()));
    assert!(log.contains(message), "{log}");
    for secret in ["MARKER-SECRET", "--pack-url", "/Users", "https:"] {
        assert!(!log.contains(secret), "{secret}: {log}");
    }
}

/// Catches a reason over several lines, or with control characters, reaching the callers or
/// the log as it came: each run of white space and control characters is one space.
#[test]
fn a_reason_is_given_on_one_line() {
    let (status, log) =
        input_unavailable("input-unavailable:\n provider-wait:\tslow\u{7}\r\nmount");
    let message = "the job failed to start: input-unavailable: provider-wait: slow mount";
    assert_eq!(status, (Code::Unavailable, message.to_owned()));
    assert!(log.contains(message), "{log}");
}

/// Catches a long reason given whole: it is cut to 256 bytes at a word's end and ends in `…`,
/// so no key or digest is given in part; a reason of exactly 256 bytes is kept whole.
#[test]
fn a_long_reason_is_cut_at_a_words_end() {
    let word = "abcdefghi";
    let words = vec![word; 30];
    let (status, _) = input_unavailable(&format!("input-unavailable: {}", words.join(" ")));
    // 25 words and their spaces are 249 bytes; with the 3 bytes of `…`, 252: a 26th is over 256.
    let kept = format!("{}\u{2026}", words[..25].join(" "));
    assert_eq!(
        status,
        (
            Code::Unavailable,
            format!("the job failed to start: input-unavailable: {kept}")
        )
    );
    let exact = format!("{} {}", vec![word; 24].join(" "), "x".repeat(16));
    assert_eq!(exact.len(), 256);
    let (status, _) = input_unavailable(&format!("input-unavailable: {exact}"));
    assert_eq!(
        status,
        (
            Code::Unavailable,
            format!("the job failed to start: input-unavailable: {exact}")
        )
    );
}

/// Catches one word longer than the bound given whole: it is cut at a character's end, `…`
/// included in the bound.
#[test]
fn a_reason_of_one_long_word_is_cut_at_a_characters_end() {
    let long = "é".repeat(200);
    let (status, _) = input_unavailable(&format!("input-unavailable: {long}"));
    // 126 two-byte characters (252 bytes) and `…` (3) are 255 bytes; a 127th would be 257.
    let kept = format!("{}\u{2026}", "é".repeat(126));
    assert_eq!(
        status,
        (
            Code::Unavailable,
            format!("the job failed to start: input-unavailable: {kept}")
        )
    );
}

/// Catches the reason being carried for a start failure other than input-unavailable, whose
/// detail can quote the job's arguments: those keep their fixed phrase, and the log holds no
/// word of the detail.
#[test]
fn other_start_failures_keep_their_fixed_phrase() {
    let detail = "start-timeout: --pack-url https://store/key?sig=MARKER-SECRET";
    for (code, phrase) in [
        (
            StartFailureCode::StartTimeout,
            "the job failed to start: start-timeout",
        ),
        (
            StartFailureCode::ExclusiveNotReady,
            "the job failed to start: exclusive-not-ready",
        ),
    ] {
        let (status, log) = answered(code, detail);
        assert_eq!(status, (Code::Unavailable, phrase.to_owned()), "{code:?}");
        assert!(!log.contains("MARKER-SECRET"), "{log}");
        assert!(!log.contains("--pack-url"), "{log}");
    }
}
