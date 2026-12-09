//! The executor `--executor js-agent` describes, built over the frontend's packs and blob seams
//! ([`executor_of`]). `frontend.rs` has the whole picture.

use std::error::Error;
use std::sync::Arc;
use std::time::Duration;

use kbf_front::{Backend, Packs, Recorder};
use kbf_pack_index::action::ActionStore;

use super::FrontendFlags;
use crate::executor::{Executor, Metrics as ExecutorMetrics, RunSource};
use crate::purge::{Purger, routes};
use crate::token::ApiToken;

/// A built executor, and the counts it keeps.
pub(super) struct ExecutorParts {
    pub(super) executor: Executor,
    pub(super) metrics: Arc<ExecutorMetrics>,
    /// The job service as `/readyz` asks about it, for a frontend with no storage node.
    pub(super) probe: Arc<dyn crate::health::Probe>,
}

/// The route the job service calls the executor's jobs back at, on the operator API
/// (`crate::executor::callback`); none without an executor. Without
/// `--executor-callback-origin` no job asks for a call, and the route answers every call 404.
pub(super) fn callback_routes(parts: Option<&ExecutorParts>) -> axum::Router {
    parts.map_or_else(axum::Router::new, |parts| {
        crate::executor::callback_routes(parts.executor.callbacks())
    })
}

/// The route of the purge of a host's action-cache rows ([`crate::purge`]), behind `token`:
/// over the executor's job service clients and `table`, the action cache when it is the
/// Postgres table (a frontend with no storage node). Without either it answers `409`.
pub(super) fn purge_routes(
    token: Option<ApiToken>,
    parts: Option<&ExecutorParts>,
    table: Option<Arc<dyn ActionStore>>,
) -> axum::Router {
    let purger = parts.zip(table);
    routes(
        token,
        purger.map(|(parts, table)| Arc::new(Purger::of(&parts.executor, table))),
    )
}

/// The executor `--executor js-agent` describes, with the metrics it counts into; none when
/// `--executor` is left out, which builds nothing and contacts no job service. The seams are
/// the frontend's own: the ingest of the packs, the CAS `backend` over the same packs, and the
/// `source` of the put directories. The rows of the operations are kept in `store`, the
/// frontend's state store, if it has one; the operations' events go to `recorder`, and a
/// finished operation is answered by name from memory for `--finished-retention-secs`.
///
/// # Errors
/// `--executor js-agent` without the packs or without a `source` (the frontend makes one from
/// the run preparation `--task-secret-file` opens, which the parse of the flags requires), or
/// as [`super::JsAgentFlags::build`].
pub(super) fn executor_of(
    flags: &FrontendFlags,
    packs: &Option<Packs>,
    backend: &Backend,
    source: Option<RunSource>,
    timeout: Duration,
    store: Option<Arc<dyn kbf_state::Store>>,
    recorder: Recorder,
) -> Result<Option<ExecutorParts>, Box<dyn Error>> {
    let finished_retention = Duration::from_secs(flags.server.finished_retention_secs);
    let Some(js) = &flags.executor.js else {
        return Ok(None);
    };
    let packs = packs
        .as_ref()
        .ok_or("--executor js-agent needs --pack-store-endpoint")?;
    let source = source.ok_or(
        "--executor js-agent: this frontend was started without the preparation of task runs \
         (the key mint and the put directory of each run): give --task-secret-file",
    )?;
    let metrics = Arc::new(ExecutorMetrics::default());
    let front =
        (js.front(packs.clone(), backend.clone(), source)).with_metrics(Arc::clone(&metrics));
    let executor = js.build(
        Arc::new(front),
        Arc::clone(&metrics),
        store,
        recorder,
        finished_retention,
    )?;
    let probe: Arc<dyn crate::health::Probe> = Arc::new(executor.probe(timeout));
    Ok(Some(ExecutorParts {
        executor,
        metrics,
        probe,
    }))
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::header::{AUTHORIZATION, CONTENT_TYPE};
    use axum::http::{Request, StatusCode};
    use js_proto::v1::JobSpec;
    use kbf_pack_index::BlobDigest;
    use kbf_pack_index::memory::MemoryPackIndex;
    use kbf_state::ManualClock;
    use tower_service::Service as _;

    use super::*;
    use crate::api::PURGE_HOST;
    use crate::executor::tests::Rig;
    use crate::proxy_auth::Trust;

    /// Asserts that the operator API serves the completion route only for a frontend with an
    /// executor: a GET of `/js-done/<reference>` is 405 (the route takes POST) with one, and
    /// 404 (no such route) without. Catches the route left off the operator API.
    #[tokio::test(start_paused = true)]
    async fn the_completion_route_is_served_only_with_an_executor() {
        let rig = Rig::start().await;
        let parts = ExecutorParts {
            executor: rig.exec.clone(),
            metrics: Arc::clone(&rig.metrics),
            probe: Arc::new(rig.exec.probe(Duration::from_secs(1))),
        };
        for (parts, status) in [
            (Some(&parts), StatusCode::METHOD_NOT_ALLOWED),
            (None, StatusCode::NOT_FOUND),
        ] {
            let request = Request::builder()
                .uri("/js-done/0123")
                .body(Body::empty())
                .expect("a request");
            let answer = callback_routes(parts)
                .call(request)
                .await
                .expect("an answer");
            assert_eq!(answer.status(), status);
        }
    }

    /// Asserts that the operator API purges a host's rows over the executor's own job service
    /// and frontends' label when the frontend has an executor and the action cache table: a
    /// job the executor's client submitted on the host has its action's row removed. Without
    /// the executor, or without the table (an action cache on storage nodes), the route
    /// answers 409 and removes nothing.
    #[tokio::test(start_paused = true)]
    async fn the_purge_route_purges_only_with_an_executor_and_the_table() {
        const BEARER: &str = "purge-route-token-0123456789abcdef0123";
        let rig = Rig::start().await;
        let action = BlobDigest {
            hash: [3; 32],
            size: 140,
        };
        let spec = JobSpec {
            job_id: "purged-job".to_owned(),
            image: format!("task@sha256:{}", "b".repeat(64)),
            command: "/task".to_owned(),
            args: vec!["--action".to_owned(), format!("{}/140", "03".repeat(32))],
            wall_limit_seconds: Some(600),
            labels: std::iter::once((
                crate::executor::FRONTEND_LABEL.to_owned(),
                rig.cfg.frontend.clone(),
            ))
            .collect(),
            ..JobSpec::default()
        };
        // The job runs on 2026-12-01, inside the range of the call.
        rig.fake.advance(Duration::from_millis(1_796_083_200_000));
        rig.fake.record(spec).expect("recorded");
        assert!(rig.fake.place("purged-job", "h1"));
        assert!(rig.fake.starting("purged-job"));
        assert!(rig.fake.run("purged-job"));
        let table = Arc::new(MemoryPackIndex::new(Arc::new(ManualClock::default())));
        table.put_action(&action, b"zeroed", &[]).expect("put");
        let parts = ExecutorParts {
            executor: rig.exec.clone(),
            metrics: Arc::clone(&rig.metrics),
            probe: Arc::new(rig.exec.probe(Duration::from_secs(1))),
        };
        let row: Option<Arc<dyn ActionStore>> = Some(table.clone());
        for (parts, table, status) in [
            (None, row.clone(), StatusCode::CONFLICT),
            (Some(&parts), None, StatusCode::CONFLICT),
            (Some(&parts), row.clone(), StatusCode::OK),
        ] {
            let body = concat!(
                r#"{"hosts":["h1"],"since":"2026-12-01T00:00:00Z","#,
                r#""until":"2100-01-01T00:00:00Z","apply":true}"#
            );
            let request = Request::builder()
                .method("POST")
                .uri(PURGE_HOST)
                .header(AUTHORIZATION, format!("Bearer {BEARER}"))
                .header(CONTENT_TYPE, "application/json")
                .extension(Trust::Direct)
                .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 9))))
                .body(Body::from(body))
                .expect("a request");
            let answer = purge_routes(Some(ApiToken::for_tests(BEARER)), parts, table)
                .call(request)
                .await
                .expect("an answer");
            assert_eq!(answer.status(), status);
            let held = row.as_ref().map(|t| t.get_action(&action).expect("read"));
            assert_eq!(
                held.flatten().is_some(),
                status != StatusCode::OK,
                "the row is removed only by the purge that answered 200"
            );
        }
    }
}
