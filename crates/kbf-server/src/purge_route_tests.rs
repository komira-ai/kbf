//! The route of the purge: the gate, the body, the answer of a server that cannot purge, and
//! the report and failures as JSON.

use std::sync::Arc;

use axum::body::{Bytes, to_bytes};
use axum::extract::State;
use axum::http::header::{AUTHORIZATION, CONTENT_TYPE};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use kbf_job_client::fake::Fault;
use kbf_pack_index::PackIndexError;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tonic::Code;

use super::*;
use crate::proxy_auth::Caller;
use crate::purge::{NOT_HERE, PurgeState, Purger, Range, purge, text};
use crate::token::ApiToken;

/// The headers of an operator's call.
fn operator() -> HeaderMap {
    let mut headers = HeaderMap::new();
    let bearer = HeaderValue::from_str(&format!("Bearer {BEARER}")).expect("a header");
    headers.insert(AUTHORIZATION, bearer);
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers
}

/// The route's answer to `body` with `headers`, over `purger`: its status and its JSON.
async fn call(
    purger: Option<Purger>,
    headers: HeaderMap,
    body: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    let state = Arc::new(PurgeState {
        token: Some(ApiToken::for_tests(BEARER)),
        purger: purger.map(Arc::new),
    });
    let peer = Caller::direct(std::net::SocketAddr::from(([127, 0, 0, 1], 9)));
    let body = Bytes::from(serde_json::to_vec(&body).expect("json"));
    let answer = purge(State(state), peer, headers, body).await;
    let status = answer.status();
    let bytes = to_bytes(answer.into_body(), 1 << 20).await.expect("a body");
    (status, serde_json::from_slice(&bytes).expect("JSON"))
}

/// The body of a purge of [`BAD`] over `range`.
fn body(range: Range, apply: bool) -> serde_json::Value {
    let rfc = |ms: u64| {
        let at = OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000);
        at.expect("a time").format(&Rfc3339).expect("formats")
    };
    serde_json::json!({
        "hosts": [BAD],
        "since": rfc(range.since_ms),
        "until": rfc(range.until_ms),
        "apply": apply,
    })
}

/// Asserts that the route answers an operator's apply with the report as JSON and removes the
/// rows; that a call without the token is 401 and removes nothing; that a body it cannot read
/// is 400 with its reason; and that a server that cannot purge answers 409, behind the gate.
#[tokio::test]
async fn the_route_answers_the_report_behind_the_gate() {
    let fake = service().await;
    let range = farm(&fake);
    let index = cache(&CACHED);
    let make = || Some(purger(vec![fake.client().expect("client")], index.clone()));

    let (status, _) = call(make(), HeaderMap::new(), body(range, true)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(rows(&index, &CACHED), CACHED);

    let (status, answer) = call(make(), operator(), serde_json::json!({ "hosts": [BAD] })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        answer["error"]
            .as_str()
            .is_some_and(|e| e.starts_with("the body is"))
    );

    let (status, answer) = call(None, operator(), body(range, false)).await;
    assert_eq!(
        (status, answer),
        (
            StatusCode::CONFLICT,
            serde_json::json!({ "error": NOT_HERE })
        )
    );

    let (status, answer) = call(make(), operator(), body(range, true)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        (&answer["hosts"], &answer["applied"], &answer["removed"]),
        (
            &serde_json::json!([BAD]),
            &serde_json::json!(true),
            &serde_json::json!(4)
        )
    );
    assert_eq!(
        answer["by_host"],
        serde_json::json!([{
            "host": BAD,
            "jobs": 7,
            "jobs_without_action": 1,
            "actions": 5,
            "cached": 4,
            "days": [{
                "day": "2026-12-01",
                "jobs": 7,
                "jobs_without_action": 1,
                "actions": 5,
                "cached": 4,
            }],
        }])
    );
    assert_eq!(
        (
            &answer["entries"][0]["action"],
            &answer["entries"][0]["host"]
        ),
        (
            &serde_json::json!(text(&digest(2))),
            &serde_json::json!(BAD)
        )
    );
    assert_eq!(rows(&index, &CACHED), [1, 4, 6, 7, 8]);
}

/// Asserts that the route answers a failed listing 502 and a failed action cache 500, each
/// with the purge's reason.
#[tokio::test]
async fn the_route_answers_a_failure_with_its_reason() {
    let fake = service().await;
    let range = farm(&fake);
    let index = cache(&CACHED);
    let client = || vec![fake.client().expect("client")];

    fake.inject_on(
        "ListJobs",
        Fault::Status {
            code: Code::Unavailable,
            message: "busy".to_owned(),
        },
    );
    let (status, answer) = call(
        Some(purger(client(), index.clone())),
        operator(),
        body(range, true),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert!(
        answer["error"]
            .as_str()
            .is_some_and(|e| e.starts_with("the job service: ListJobs: ")),
        "{answer}"
    );

    let broken = Breaks::over(&index, 0, usize::MAX);
    let (status, answer) = call(
        Some(purger(client(), broken)),
        operator(),
        body(range, true),
    )
    .await;
    let why = PackIndexError::NotMigrated.to_string();
    assert_eq!(
        (status, answer),
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({
                "error": format!("the action cache failed after 0 rows were removed: {why}")
            })
        )
    );
}
