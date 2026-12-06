use std::cell::RefCell;
use std::rc::Rc;

use super::*;

// Every test of a wait drives it with a probe of one type, made by one function, so the wait's
// one instantiation for that probe takes each of its paths.

/// A probe that gives `answers` in turn, then "not yet" for good.
fn probe(answers: Vec<Outcome<Option<u8>>>) -> impl AsyncFnMut() -> Outcome<Option<u8>> {
    let mut answers = answers.into_iter();
    async move || answers.next().unwrap_or(Ok(None))
}

#[tokio::test(start_paused = true)]
async fn a_wait_gives_the_value_once_the_probe_has_one() {
    let got = until(
        PROMPT,
        "the third look",
        probe(vec![Ok(None), Ok(None), Ok(Some(3))]),
    )
    .await;
    assert_eq!(got, Ok(3));
}

#[tokio::test(start_paused = true)]
async fn a_wait_ends_with_the_probes_failure() {
    let got = until(
        PROMPT,
        "never",
        probe(vec![Ok(None), Err(Fail::new("the probe broke"))]),
    )
    .await;
    assert_eq!(got, Err(Fail::new("the probe broke")));
}

#[tokio::test(start_paused = true)]
async fn a_wait_past_its_guard_says_what_did_not_happen() {
    let got = until(Duration::from_secs(1), "the answer", probe(Vec::new())).await;
    assert_eq!(
        got,
        Err(Fail::new(
            "the answer did not happen within the hang guard (1 s)"
        ))
    );
}

/// The numbers a round was run with, in turn.
type Asked = Rc<RefCell<Vec<usize>>>;

/// A round that gives `answers` in turn (`Ok(true)`: the round's own number), then "not yet"
/// for good, and notes each number it is run with in `asked`.
fn round(
    answers: Vec<Outcome<bool>>,
    asked: Asked,
) -> impl AsyncFnMut(usize) -> Outcome<Option<usize>> {
    let mut answers = answers.into_iter();
    async move |n| {
        asked.borrow_mut().push(n);
        Ok(answers.next().unwrap_or(Ok(false))?.then_some(n))
    }
}

#[tokio::test]
async fn rounds_give_the_first_value_and_number_each_round() {
    let asked: Asked = Rc::default();
    let script = vec![Ok(false), Ok(false), Ok(true)];
    let got = rounds(5, "the third round", round(script, Rc::clone(&asked))).await;
    assert_eq!(got, Ok(2));
    assert_eq!(*asked.borrow(), [0, 1, 2]);
}

#[tokio::test]
async fn rounds_end_with_a_rounds_failure() {
    let asked: Asked = Rc::default();
    let script = vec![Ok(false), Err(Fail::new("round broke"))];
    let broke = rounds(3, "never", round(script, Rc::clone(&asked))).await;
    assert_eq!(broke, Err(Fail::new("round broke")));
    assert_eq!(*asked.borrow(), [0, 1]);
}

#[tokio::test]
async fn rounds_end_when_none_gave_a_value() {
    let asked: Asked = Rc::default();
    let none = rounds(3, "a taken Execute", round(Vec::new(), Rc::clone(&asked))).await;
    assert_eq!(none, Err(Fail::new("a taken Execute: not within 3 rounds")));
    assert_eq!(*asked.borrow(), [0, 1, 2]);
}
