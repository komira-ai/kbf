use super::*;

#[tokio::test(start_paused = true)]
async fn a_wait_gives_the_value_once_the_probe_has_one() {
    let mut asked = 0;
    let got = until(PROMPT, "the third look", async || {
        asked += 1;
        Ok((asked == 3).then_some(asked))
    })
    .await;
    assert_eq!(got, Ok(3));
}

#[tokio::test(start_paused = true)]
async fn a_wait_ends_with_the_probes_failure() {
    let got: Outcome<u8> = until(PROMPT, "never", async || Err(Fail::new("the probe broke"))).await;
    assert_eq!(got, Err(Fail::new("the probe broke")));
}

#[tokio::test(start_paused = true)]
async fn a_wait_past_its_guard_says_what_did_not_happen() {
    let got: Outcome<u8> = until(Duration::from_secs(1), "the answer", async || Ok(None)).await;
    assert_eq!(
        got,
        Err(Fail::new(
            "the answer did not happen within the hang guard (1 s)"
        ))
    );
}

#[tokio::test]
async fn rounds_give_the_first_value_and_number_each_round() {
    let mut asked = Vec::new();
    let got = rounds(5, "the third round", async |n| {
        asked.push(n);
        Ok((n == 2).then_some(n * 10))
    })
    .await;
    assert_eq!(got, Ok(20));
    assert_eq!(asked, [0, 1, 2]);
}

#[tokio::test]
async fn rounds_end_with_a_rounds_failure_or_when_none_gave_a_value() {
    let broke: Outcome<u8> = rounds(3, "never", async |_| Err(Fail::new("round broke"))).await;
    assert_eq!(broke, Err(Fail::new("round broke")));
    let mut asked = 0;
    let none: Outcome<u8> = rounds(3, "a taken Execute", async |_| {
        asked += 1;
        Ok(None)
    })
    .await;
    assert_eq!(none, Err(Fail::new("a taken Execute: not within 3 rounds")));
    assert_eq!(asked, 3);
}
