//! Integration tests for `GET /version` — the AGPL-3.0 section 13 source
//! offer ([api/http] route table, [server/ops-ui] "Source offer").
//!
//! The properties under test are licence obligations, not conveniences: the
//! offer must reach an unauthenticated network user, and it must identify
//! the running build rather than just the project.

#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::sync::Arc;

use axum::Router;
use falcon_api::{ApiState, GraphQLContext, api_router, build_schema};
use falcon_live::HlsRegistry;
use testkit::TestInfra;
use url::Url;

/// An `ApiState` with **auth enabled** — `dev_noauth: false` and a verifier
/// that rejects everything, so any route behind authentication returns 401.
/// That is the point: `/version` must answer anyway.
async fn auth_enforcing_state() -> ApiState {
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
        ptz: Arc::new(falcon_api::NoPtzBackend),
        discovery: Arc::new(falcon_api::NoDiscovery),
        config_zones: Arc::new(std::collections::HashMap::new()),
    };
    let schema = build_schema().data(gctx).finish();
    ApiState {
        schema,
        verifier: Arc::new(falcon_api::NoAuthVerifier),
        metrics: None,
        enable_playground: false,
        dev_noauth: false,
        readiness: None,
    }
}

async fn serve(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    format!("http://{addr}")
}

/// The offer must reach a caller with no credentials. An AGPL s13 offer
/// gated behind authentication is not an offer, so this asserts against the
/// auth-enforcing state, not the dev-noauth one.
#[tokio::test]
async fn version_is_served_without_any_credentials() {
    let base = serve(api_router(auth_enforcing_state().await)).await;

    let resp = reqwest::get(format!("{base}/version")).await.unwrap();
    assert_eq!(resp.status().as_u16(), 200);

    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["license"], "AGPL-3.0-only");
    assert_eq!(body["version"], env!("CARGO_PKG_VERSION"));
    assert!(
        body["sourceUrl"]
            .as_str()
            .is_some_and(|u| u.starts_with("https://")),
        "source offer must be a reachable URL, got {}",
        body["sourceUrl"]
    );
}

/// `revision` is always present as a key so a client can distinguish "this
/// build recorded none" from "this server is too old to report one". An
/// ordinary `cargo build` sets no `FALCON_GIT_SHA`, so null is expected
/// here; a release build supplies it.
#[tokio::test]
async fn version_always_carries_a_revision_key() {
    let base = serve(api_router(auth_enforcing_state().await)).await;

    let body: serde_json::Value = reqwest::get(format!("{base}/version"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        body.get("revision").is_some(),
        "revision key must always be present: {body}"
    );
    assert!(
        body["revision"].is_null() || body["revision"].is_string(),
        "revision must be null or a string, got {}",
        body["revision"]
    );
}

/// Guards the scope of the route: it must not become a place where
/// deployment detail leaks to unauthenticated callers.
#[tokio::test]
async fn version_exposes_nothing_beyond_the_offer() {
    let base = serve(api_router(auth_enforcing_state().await)).await;

    let body: serde_json::Value = reqwest::get(format!("{base}/version"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    // serde_json orders object keys, so compare against a sorted list
    // rather than declaration order.
    let mut keys: Vec<&str> = body
        .as_object()
        .expect("object body")
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(keys, ["license", "revision", "sourceUrl", "version"]);
}

/// A route that authenticates must still authenticate — this pins that the
/// unauthenticated `/version` is a deliberate exception rather than a hole
/// in the auth layer.
#[tokio::test]
async fn graphql_still_rejects_the_same_unauthenticated_caller() {
    let base = serve(api_router(auth_enforcing_state().await)).await;

    let resp = reqwest::Client::new()
        .post(format!("{base}/graphql"))
        .json(&serde_json::json!({ "query": "{ __typename }" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 401);
}
