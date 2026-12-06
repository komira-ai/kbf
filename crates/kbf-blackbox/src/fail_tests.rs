use super::*;

#[test]
fn check_passes_what_holds_and_says_why_otherwise() {
    assert_eq!(check(true, "never said"), Ok(()));
    assert_eq!(check(false, "it broke"), Err(Fail::new("it broke")));
}

#[test]
fn check_eq_names_both_values() {
    assert_eq!(check_eq(&1, &1, "count"), Ok(()));
    assert_eq!(
        check_eq(&1, &2, "count"),
        Err(Fail::new("count: got 1, want 2"))
    );
}

#[test]
fn ctx_keeps_a_value_and_names_what_was_missing() {
    let ok: Result<u8, String> = Ok(3);
    assert_eq!(ok.ctx("a byte"), Ok(3));
    let err: Result<u8, String> = Err("refused".to_owned());
    assert_eq!(err.ctx("a byte"), Err(Fail::new("a byte: refused")));
    assert_eq!(Some(4).ctx("a value"), Ok(4));
    assert_eq!(None::<u8>.ctx("a value"), Err(Fail::new("a value")));
    assert_eq!(Fail::new("said").to_string(), "said");
}

#[test]
fn adding_keeps_a_value_and_follows_a_failure_with_what_was_seen() {
    assert_eq!(adding(Ok(5), "; unused"), Ok(5));
    assert_eq!(
        adding::<u8>(Err(Fail::new("no answer")), "; 3 were held"),
        Err(Fail::new("no answer; 3 were held"))
    );
}
