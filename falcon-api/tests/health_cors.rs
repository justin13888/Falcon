//! Integration tests for S12: real `/health/ready` dependency checks and the
//! `server.cors_allow_origins` exact-origin allowlist. Each test binds a real
//! axum server on an ephemeral port and drives it with `reqwest`.

#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::sync::Arc;

use axum::Router;
use falcon_api::{
    ApiState, GraphQLContext, ReadinessProbe, api_router, build_schema, cors_layer, readiness_probe,
};
use falcon_db::Repositories;
use falcon_live::HlsRegistry;
use falcon_storage::{DiskMonitor, MockStorage, OpendalStorage, Storage, StorageError};
use testkit::TestInfra;
use url::Url;

/// Build an `ApiState` backed by a fresh in-memory DB, using the supplied
/// readiness probe.
async fn make_state(readiness: Option<ReadinessProbe>) -> (ApiState, Repositories) {
    let infra = TestInfra::new().await.unwrap();
    let gctx = GraphQLContext {
        repositories: infra.repos.clone(),
        event_bus: infra.bus.clone(),
        hls_registry: HlsRegistry::new(),
        public_origin: Url::parse("http://localhost:3000").unwrap(),
        matcher: Arc::new(falcon_vision::CosineFaceMatcher::new(
            Arc::new(infra.repos.clone()),
            0.9,
        )),
        camera_lifecycle: Arc::new(falcon_api::NoopCameraLifecycle),
        discovery: Arc::new(falcon_api::NoDiscovery),
        config_zones: Arc::new(std::collections::HashMap::new()),
    };
    let schema = build_schema()
        .data(gctx)
        .data(falcon_api::User::dev_admin())
        .finish();
    let state = ApiState {
        schema,
        verifier: Arc::new(falcon_api::NoAuthVerifier),
        metrics: None,
        dev_noauth: true,
        readiness,
    };
    (state, infra.repos)
}

/// Serve `router` on `127.0.0.1:0` and return the base URL.
async fn serve(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    format!("http://{addr}")
}

/// The GraphQL Playground is gone (#27): `/playground` is not a route, so it
/// answers 404 like any other unknown path rather than serving an IDE.
#[tokio::test]
async fn playground_route_is_not_mounted() {
    let (state, _repos) = make_state(None).await;
    let base = serve(api_router(state)).await;

    let resp = reqwest::get(format!("{base}/playground")).await.unwrap();
    assert_eq!(resp.status().as_u16(), 404);
}

#[tokio::test]
async fn ready_returns_200_with_live_deps() {
    let storage: Arc<dyn Storage> = Arc::new(OpendalStorage::memory().unwrap());
    let (state, repos) = make_state(None).await;
    let probe = readiness_probe(repos, storage, None);
    let state = ApiState {
        readiness: Some(probe),
        ..state
    };
    let base = serve(api_router(state)).await;

    let resp = reqwest::get(format!("{base}/health/ready")).await.unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["status"], "ready");
    assert_eq!(body["checks"]["database"], "ok");
    assert_eq!(body["checks"]["storage"], "ok");
}

/// The `disk` readiness check degrades `/health/ready` when a filesystem root
/// falls below the `storage.disk_min_free_bytes` watermark ([api/http] D5:
/// readiness is the alert channel; recording continues best-effort).
#[tokio::test]
async fn ready_returns_503_below_disk_watermark() {
    let storage: Arc<dyn Storage> = Arc::new(OpendalStorage::memory().unwrap());
    let (state, repos) = make_state(None).await;
    // A watermark no real filesystem can satisfy forces the disk check to fail
    // while database and storage stay healthy.
    let tmp = tempfile::tempdir().unwrap();
    let monitor = Arc::new(DiskMonitor::new(vec![tmp.path().to_path_buf()], u64::MAX));
    let probe = readiness_probe(repos, storage, Some(monitor));
    let state = ApiState {
        readiness: Some(probe),
        ..state
    };
    let base = serve(api_router(state)).await;

    let resp = reqwest::get(format!("{base}/health/ready")).await.unwrap();
    assert_eq!(resp.status().as_u16(), 503);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["status"], "degraded");
    assert_eq!(body["checks"]["database"], "ok");
    assert_eq!(body["checks"]["storage"], "ok");
    let disk = body["checks"]["disk"].as_str().unwrap();
    assert!(disk.contains("disk_min_free_bytes"), "{disk}");
}

#[tokio::test]
async fn ready_returns_503_when_storage_unavailable() {
    // A storage backend whose `head` always errors → the storage check fails,
    // so readiness degrades to 503 while the DB check still passes.
    let mut mock = MockStorage::new();
    mock.expect_head().returning(|_| {
        Err(StorageError::InvalidKey {
            key: "_falcon/readiness-probe".into(),
            reason: "injected probe failure",
        })
    });
    let storage: Arc<dyn Storage> = Arc::new(mock);
    let (state, repos) = make_state(None).await;
    let probe = readiness_probe(repos, storage, None);
    let state = ApiState {
        readiness: Some(probe),
        ..state
    };
    let base = serve(api_router(state)).await;

    let resp = reqwest::get(format!("{base}/health/ready")).await.unwrap();
    assert_eq!(resp.status().as_u16(), 503);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["status"], "degraded");
    assert_eq!(body["checks"]["database"], "ok");
    assert_ne!(body["checks"]["storage"], "ok");
}

#[tokio::test]
async fn cors_preflight_allowed_origin_is_echoed() {
    let (state, _) = make_state(None).await;
    let origins = vec![Url::parse("https://app.example.com").unwrap()];
    let base = serve(api_router(state).layer(cors_layer(&origins))).await;

    let resp = reqwest::Client::new()
        .request(reqwest::Method::OPTIONS, format!("{base}/graphql"))
        .header("Origin", "https://app.example.com")
        .header("Access-Control-Request-Method", "POST")
        .send()
        .await
        .unwrap();
    let acao = resp
        .headers()
        .get("access-control-allow-origin")
        .map(|v| v.to_str().unwrap().to_string());
    assert_eq!(acao.as_deref(), Some("https://app.example.com"));
}

#[tokio::test]
async fn cors_preflight_disallowed_origin_gets_no_acao() {
    let (state, _) = make_state(None).await;
    let origins = vec![Url::parse("https://app.example.com").unwrap()];
    let base = serve(api_router(state).layer(cors_layer(&origins))).await;

    let resp = reqwest::Client::new()
        .request(reqwest::Method::OPTIONS, format!("{base}/graphql"))
        .header("Origin", "https://evil.example.com")
        .header("Access-Control-Request-Method", "POST")
        .send()
        .await
        .unwrap();
    assert!(
        resp.headers().get("access-control-allow-origin").is_none(),
        "a disallowed origin must not receive an Access-Control-Allow-Origin header"
    );
}

#[tokio::test]
async fn cors_empty_allowlist_emits_no_cors_headers() {
    let (state, _) = make_state(None).await;
    let base = serve(api_router(state).layer(cors_layer(&[]))).await;

    let resp = reqwest::Client::new()
        .request(reqwest::Method::OPTIONS, format!("{base}/graphql"))
        .header("Origin", "https://app.example.com")
        .header("Access-Control-Request-Method", "POST")
        .send()
        .await
        .unwrap();
    assert!(
        resp.headers().get("access-control-allow-origin").is_none(),
        "an empty allowlist must add no CORS headers at all"
    );
}
