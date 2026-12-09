//! The reason a host gave for an input it could not have (`input-unavailable`), as the callers
//! are answered and the log says it: the reason the agent carried, on one line, plain words
//! only (a host path, a URL, a flag, an address, a token-like word or any other word withheld or
//! named), and bounded; every other start failure keeps its fixed phrase.

use js_proto::v1::{Job, JobResult, JobState, StartFailureCode};
use tonic::Code;

use super::tests::Log;
use super::{Settled, Verdict, judge};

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

/// Catches a word that only starts with the code being cut down to its tail: the code is
/// dropped only as a word of its own.
#[test]
fn a_word_that_starts_with_the_code_is_kept_whole() {
    let (status, _) = input_unavailable("input-unavailable-ish: slow");
    assert_eq!(
        status,
        (
            Code::Unavailable,
            "the job failed to start: input-unavailable: input-unavailable-ish: slow".to_owned()
        )
    );
}

/// Catches a word that ends right where a long reason is cut being dropped with the next: it
/// is kept, and `…` follows it.
#[test]
fn a_word_that_ends_at_the_cut_is_kept() {
    let first = "a".repeat(253);
    let (status, _) = input_unavailable(&format!("input-unavailable: {first} {}", "b".repeat(10)));
    assert_eq!(
        status,
        (
            Code::Unavailable,
            format!("the job failed to start: input-unavailable: {first}\u{2026}")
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
                  --pack-url token=MARKER-SECRET user@MARKER-SECRET /srv/kbf/run failed";
    let (status, log) = input_unavailable(detail);
    let message = "the job failed to start: input-unavailable: provider-wait: fetch <withheld> \
                   <withheld> <withheld> <withheld> <path> failed";
    assert_eq!(status, (Code::Unavailable, message.to_owned()));
    assert!(log.contains(message), "{log}");
    for (i, withheld) in ["MARKER-SECRET", "--pack-url", "/srv", "https:"]
        .into_iter()
        .enumerate()
    {
        assert!(
            !log.contains(withheld),
            "withheld word {i} reached the log: {log}"
        );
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

/// Catches a long reason given whole: it is cut to 256 bytes at the end of the last word that
/// fits and ends in `…`; a reason of exactly 256 bytes is kept whole.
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

/// Catches one word longer than the bound given whole: it is cut, `…` included in the bound.
#[test]
fn a_reason_of_one_long_word_is_cut() {
    let long = "x".repeat(300);
    let (status, _) = input_unavailable(&format!("input-unavailable: {long}"));
    // 253 bytes and the 3 of `…` are 256.
    let kept = format!("{}\u{2026}", "x".repeat(253));
    assert_eq!(
        status,
        (
            Code::Unavailable,
            format!("the job failed to start: input-unavailable: {kept}")
        )
    );
}

/// Catches a host path reaching the callers or the log behind a quote, a bracket or a `:`:
/// the quotes and brackets around it are kept, and the path is named `<path>`.
#[test]
fn a_path_in_quotes_in_brackets_or_after_a_colon_is_named_a_path() {
    let detail = "input-unavailable: provider-wait: open '/srv/kbf/run': EIO (/opt/cc) at:/srv/x";
    let (status, log) = input_unavailable(detail);
    let message = "the job failed to start: input-unavailable: provider-wait: open '<path>': EIO \
                   (<path>) <path>";
    assert_eq!(status, (Code::Unavailable, message.to_owned()));
    assert!(log.contains(message), "{log}");
    assert!(!log.contains("/srv"), "{log}");
    assert!(!log.contains("/opt"), "{log}");
}

/// Catches a token, an access key or a network address reaching the callers or the log: a word
/// of 12 bytes or more with an upper-case letter and a digit is withheld, and so is a word with
/// a `:` within it that is not an address (`user:password`); an IPv4 address (with its port or
/// its prefix length) or an IPv6 one (with `::` or in full) is named `<address>`; a lower-case
/// digest and a long word with no digit are given.
#[test]
fn a_token_or_an_address_is_never_given() {
    let digest = "0a1b2c3d4e5f60718293a4b5c6d7e8f9";
    let detail = format!(
        "input-unavailable: provider-wait: bearer eyJhbGciOiJIUzI1NiJ9.e30.c2ln key \
         AKIA0123456789 dial 192.0.2.7:8080 2001:db8::1 2001:db8:0:0:0:0:0:1 192.0.2.0/24 \
         as admin:hunter2 ProviderTimeout sha {digest}"
    );
    let (status, log) = input_unavailable(&detail);
    let message = format!(
        "the job failed to start: input-unavailable: provider-wait: bearer <withheld> key \
         <withheld> dial <address> <address> <address> <address> as <withheld> ProviderTimeout \
         sha {digest}"
    );
    assert_eq!(status, (Code::Unavailable, message.clone()));
    assert!(log.contains(&message), "{log}");
    for (i, withheld) in ["eyJ", "AKIA", "192.0.2", "2001:db8", "hunter2"]
        .into_iter()
        .enumerate()
    {
        assert!(
            !log.contains(withheld),
            "withheld word {i} reached the log: {log}"
        );
    }
}

/// Catches a word that is not plain ASCII (a bidirectional override that reorders what the
/// reader sees, any other non-ASCII text) reaching the callers or the log: it is withheld.
#[test]
fn a_word_that_is_not_plain_ascii_is_withheld() {
    let (status, log) =
        input_unavailable("input-unavailable: provider-wait: slow\u{202E}gnp.exe café");
    let message =
        "the job failed to start: input-unavailable: provider-wait: <withheld> <withheld>";
    assert_eq!(status, (Code::Unavailable, message.to_owned()));
    assert!(!log.contains('\u{202E}'), "{log}");
    assert!(!log.contains("caf"), "{log}");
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
