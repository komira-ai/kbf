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
