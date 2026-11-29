//! The run verifier ([`super::RunVerifier`]) over a static key source and a settable clock:
//! the token of a CI run is checked, not spent, and is a run's for a window after its `iat`.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::{Value, json};

use super::testkit::{
    AUDIENCE, NOW, STATIC_ISSUER, StaticKeys, clock, jwks_of, keys, mint, mint_raw, mint_with,
    run_claims,
};
use super::{RUN_WINDOW_SECS, Refusal, RunClaims, RunVerifier};

fn run_verifier() -> (RunVerifier, Arc<AtomicU64>) {
    let (clock, now) = clock();
    let verifier = RunVerifier::new(
        STATIC_ISSUER,
        AUDIENCE,
        Arc::new(StaticKeys(jwks_of(&[&keys()[0]]))),
        Duration::from_secs(30),
        clock,
    );
    (verifier, now)
}

fn token_of(claims: &Value) -> String {
    mint(&keys()[0], claims)
}

fn good() -> Value {
    run_claims(STATIC_ISSUER, AUDIENCE)
}

async fn refused_mutating(mutate: impl FnOnce(&mut Value)) -> Refusal {
    let (verifier, _) = run_verifier();
    let mut claims = good();
    mutate(&mut claims);
    verifier
        .verify(&token_of(&claims))
        .await
        .expect_err("the token is refused")
}

fn without(name: &'static str) -> impl FnOnce(&mut Value) {
    move |c| {
        c.as_object_mut().expect("an object").remove(name);
    }
}

#[tokio::test]
async fn a_good_run_token_verifies_and_returns_its_runs_claims() {
    let (verifier, _) = run_verifier();
    let claims = verifier.verify(&token_of(&good())).await.expect("accepted");
    assert_eq!(
        claims,
        RunClaims {
            repository: "komira-ai/komira".to_owned(),
            repository_owner: "komira-ai".to_owned(),
            workflow_ref: "komira-ai/komira/.github/workflows/release.yml@refs/heads/main"
                .to_owned(),
            git_ref: "refs/heads/main".to_owned(),
            event_name: "push".to_owned(),
            runner_environment: "github-hosted".to_owned(),
        }
    );
}

#[tokio::test]
async fn the_same_token_verifies_again_because_nothing_is_spent() {
    let (verifier, _) = run_verifier();
    let token = token_of(&good());
    let first = verifier.verify(&token).await.expect("first");
    assert_eq!(verifier.verify(&token).await, Ok(first));
}

#[tokio::test]
async fn a_token_is_still_its_runs_after_its_own_exp_within_the_window() {
    let (verifier, now) = run_verifier();
    let token = token_of(&good());
    now.store(NOW + 5 * 3600 + 59 * 60, Ordering::SeqCst);
    assert!(verifier.verify(&token).await.is_ok());
}

#[tokio::test]
async fn a_token_is_expired_once_the_window_and_the_leeway_have_passed_since_its_iat() {
    let (verifier, now) = run_verifier();
    let token = token_of(&good());
    let edge = NOW + RUN_WINDOW_SECS + super::LEEWAY_SECS;
    now.store(edge - 1, Ordering::SeqCst);
    assert!(verifier.verify(&token).await.is_ok());
    now.store(edge, Ordering::SeqCst);
    assert_eq!(verifier.verify(&token).await, Err(Refusal::Expired));
}

#[tokio::test]
async fn a_wrong_issuer_is_refused_for_a_run() {
    let refusal = refused_mutating(|c| c["iss"] = json!("https://other.example")).await;
    assert_eq!(refusal, Refusal::Issuer);
}

#[tokio::test]
async fn a_missing_issuer_is_refused_for_a_run() {
    assert_eq!(
        refused_mutating(without("iss")).await,
        Refusal::MissingClaim("iss")
    );
}

#[tokio::test]
async fn a_wrong_audience_is_refused_for_a_run() {
    let refusal = refused_mutating(|c| c["aud"] = json!("someone-else")).await;
    assert_eq!(refusal, Refusal::Audience);
}

#[tokio::test]
async fn a_missing_audience_is_refused_for_a_run() {
    assert_eq!(
        refused_mutating(without("aud")).await,
        Refusal::MissingClaim("aud")
    );
}

#[tokio::test]
async fn an_audience_of_one_string_in_an_array_is_accepted_for_a_run() {
    let (verifier, _) = run_verifier();
    let mut claims = good();
    claims["aud"] = json!([AUDIENCE]);
    assert!(verifier.verify(&token_of(&claims)).await.is_ok());
}

#[tokio::test]
async fn a_signature_of_another_key_under_the_issuers_kid_is_refused_for_a_run() {
    let (verifier, _) = run_verifier();
    let forged = mint_with(&keys()[1], &json!({"alg": "RS256", "kid": "k1"}), &good());
    assert_eq!(verifier.verify(&forged).await, Err(Refusal::BadSignature));
}

#[tokio::test]
async fn a_kid_the_issuer_does_not_publish_is_refused_for_a_run() {
    let (verifier, _) = run_verifier();
    let token = mint(&keys()[2], &good());
    assert_eq!(verifier.verify(&token).await, Err(Refusal::UnknownKey));
}

#[tokio::test]
async fn keys_that_cannot_be_read_refuse_a_run_token() {
    let (clock, _) = clock();
    let verifier = RunVerifier::new(
        STATIC_ISSUER,
        AUDIENCE,
        Arc::new(StaticKeys("not a jwks".to_owned())),
        Duration::from_secs(30),
        clock,
    );
    assert_eq!(
        verifier.verify(&token_of(&good())).await,
        Err(Refusal::KeysUnavailable)
    );
}

#[tokio::test]
async fn a_malformed_token_is_refused_for_a_run() {
    let (verifier, _) = run_verifier();
    assert!(matches!(
        verifier.verify("not a token").await,
        Err(Refusal::Malformed(_))
    ));
    let raw = mint_raw(&json!({"alg": "none", "kid": "k1"}), &good(), b"");
    assert_eq!(verifier.verify(&raw).await, Err(Refusal::Algorithm));
}

#[tokio::test]
async fn each_claim_of_the_run_is_required() {
    for name in [
        "repository",
        "repository_owner",
        "workflow_ref",
        "ref",
        "event_name",
        "runner_environment",
    ] {
        assert_eq!(
            refused_mutating(without(name)).await,
            Refusal::MissingClaim(name),
            "{name}"
        );
    }
}

#[tokio::test]
async fn a_claim_of_the_run_that_is_not_text_is_refused() {
    let refusal = refused_mutating(|c| c["repository"] = json!(7)).await;
    assert_eq!(refusal, Refusal::MissingClaim("repository"));
}

#[tokio::test]
async fn a_missing_iat_is_refused_for_a_run() {
    assert_eq!(
        refused_mutating(without("iat")).await,
        Refusal::MissingClaim("iat")
    );
}

#[tokio::test]
async fn a_missing_exp_is_refused_for_a_run() {
    assert_eq!(
        refused_mutating(without("exp")).await,
        Refusal::MissingClaim("exp")
    );
}

#[tokio::test]
async fn an_nbf_that_is_not_an_integer_is_refused_for_a_run() {
    let refusal = refused_mutating(|c| c["nbf"] = json!("soon")).await;
    assert_eq!(refusal, Refusal::MissingClaim("nbf"));
}

#[tokio::test]
async fn a_token_without_nbf_is_accepted_for_a_run() {
    let (verifier, _) = run_verifier();
    let mut claims = good();
    without("nbf")(&mut claims);
    assert!(verifier.verify(&token_of(&claims)).await.is_ok());
}

#[tokio::test]
async fn an_nbf_beyond_the_leeway_is_refused_for_a_run() {
    let (verifier, _) = run_verifier();
    let mut claims = good();
    claims["nbf"] = json!(NOW + super::LEEWAY_SECS);
    assert!(verifier.verify(&token_of(&claims)).await.is_ok());
    claims["nbf"] = json!(NOW + super::LEEWAY_SECS + 1);
    assert_eq!(
        verifier.verify(&token_of(&claims)).await,
        Err(Refusal::NotYetValid)
    );
}

#[tokio::test]
async fn an_iat_beyond_the_leeway_is_refused_for_a_run() {
    let (verifier, _) = run_verifier();
    let mut claims = good();
    claims["nbf"] = json!(NOW);
    claims["iat"] = json!(NOW + super::LEEWAY_SECS + 1);
    claims["exp"] = json!(NOW + super::LEEWAY_SECS + 301);
    assert_eq!(
        verifier.verify(&token_of(&claims)).await,
        Err(Refusal::IssuedInFuture)
    );
}

#[tokio::test]
async fn an_exp_not_after_iat_is_refused_for_a_run() {
    let refusal = refused_mutating(|c| c["exp"] = json!(NOW)).await;
    assert_eq!(refusal, Refusal::Lifetime);
}

#[tokio::test]
async fn a_lifetime_over_the_ceiling_is_refused_for_a_run() {
    let (verifier, _) = run_verifier();
    let mut claims = good();
    claims["exp"] = json!(NOW + super::config::MAX_LIFETIME_CEILING_SECS);
    assert!(verifier.verify(&token_of(&claims)).await.is_ok());
    claims["exp"] = json!(NOW + super::config::MAX_LIFETIME_CEILING_SECS + 1);
    assert_eq!(
        verifier.verify(&token_of(&claims)).await,
        Err(Refusal::Lifetime)
    );
}

#[test]
fn the_debug_output_names_only_the_issuer() {
    let (verifier, _) = run_verifier();
    assert_eq!(
        format!("{verifier:?}"),
        format!("RunVerifier {{ issuer: {STATIC_ISSUER:?}, .. }}")
    );
}
