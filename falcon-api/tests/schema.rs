//! Integration tests for the GraphQL schema.

#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::sync::Arc;

use async_graphql::{Request, Variables};
use falcon_api::{ApiState, GraphQLContext, api_router, build_schema};
use falcon_core::EventBus;
use falcon_live::HlsRegistry;
use serde_json::json;
use testkit::TestInfra;
use url::Url;

async fn make_state() -> (ApiState, Arc<dyn EventBus>) {
    let infra = TestInfra::new().await.unwrap();
    let matcher = Arc::new(falcon_vision::CosineFaceMatcher::new(
        Arc::new(infra.repos.clone()),
        0.9,
    ));
    let gctx = GraphQLContext {
        repositories: infra.repos.clone(),
        event_bus: infra.bus.clone(),
        hls_registry: HlsRegistry::new(),
        public_origin: Url::parse("http://localhost:3000").unwrap(),
        matcher,
        camera_lifecycle: Arc::new(falcon_api::NoopCameraLifecycle),
        ptz: Arc::new(falcon_api::NoPtzBackend),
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
        enable_playground: false,
        dev_noauth: true,
        readiness: None,
    };
    (state, infra.bus)
}

#[tokio::test]
async fn me_returns_dev_user_under_noauth() {
    let (state, _) = make_state().await;
    let response = state
        .schema
        .execute(Request::new("{ me { sub roles } }"))
        .await;
    assert!(response.errors.is_empty(), "errors: {:?}", response.errors);
    let data = response.data.into_json().unwrap();
    assert_eq!(data["me"]["sub"], "dev");
    assert_eq!(data["me"]["roles"][0], "admin");
}

#[tokio::test]
async fn add_camera_and_query_it_back() {
    let (state, _) = make_state().await;
    let mutation = r#"
        mutation Add($input: AddCameraInput!) {
            addCamera(input: $input) { id name url state }
        }
    "#;
    let vars = Variables::from_json(json!({
        "input": { "name": "Front", "url": "rtsp://cam-1.lan/main" }
    }));
    let resp = state
        .schema
        .execute(Request::new(mutation).variables(vars))
        .await;
    assert!(resp.errors.is_empty(), "errors: {:?}", resp.errors);
    let data = resp.data.into_json().unwrap();
    let id = data["addCamera"]["id"].as_str().unwrap().to_string();
    assert_eq!(data["addCamera"]["name"], "Front");

    let list_resp = state
        .schema
        .execute(Request::new("{ cameras { id name } }"))
        .await;
    assert!(
        list_resp.errors.is_empty(),
        "errors: {:?}",
        list_resp.errors
    );
    let list_data = list_resp.data.into_json().unwrap();
    let arr = list_data["cameras"].as_array().unwrap();
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["id"], id);
}

#[tokio::test]
async fn live_stream_returns_url_for_camera() {
    let (state, _) = make_state().await;
    let mutation = r#"
        mutation Add($input: AddCameraInput!) {
            addCamera(input: $input) { id }
        }
    "#;
    let vars = Variables::from_json(json!({
        "input": { "name": "Back", "url": "rtsp://cam-2.lan/main" }
    }));
    let resp = state
        .schema
        .execute(Request::new(mutation).variables(vars))
        .await;
    let id = resp.data.into_json().unwrap()["addCamera"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    let live_query = format!(r#"{{ liveStream(cameraId: "{id}") {{ masterUrl playlistUrl }} }}"#);
    let live_resp = state.schema.execute(Request::new(live_query)).await;
    assert!(
        live_resp.errors.is_empty(),
        "errors: {:?}",
        live_resp.errors
    );
    let data = live_resp.data.into_json().unwrap();
    let master = data["liveStream"]["masterUrl"].as_str().unwrap();
    assert!(master.starts_with("http://localhost:3000/streams/"));
    assert!(master.ends_with("/master.m3u8"));
}

#[tokio::test]
async fn health_live_returns_200() {
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt as _;

    let (state, _) = make_state().await;
    let app = api_router(state);
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/health/live")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn unknown_camera_returns_null() {
    let (state, _) = make_state().await;
    let resp = state
        .schema
        .execute(Request::new(
            r#"{ camera(id: "0192f7b8-7c80-7000-8000-000000000099") { id } }"#,
        ))
        .await;
    assert!(resp.errors.is_empty(), "errors: {:?}", resp.errors);
    let data = resp.data.into_json().unwrap();
    assert!(data["camera"].is_null());
}

#[tokio::test]
async fn admin_mutation_audit_entry_carries_the_client_ip() {
    // The HTTP layer's resolved ClientIp rides into the GraphQL request data;
    // record_audit writes it into details_json as "client_ip"
    // (docs/api/graphql.md). Without one (the second mutation) the field is
    // omitted, not blanked.
    let infra = TestInfra::new().await.unwrap();
    let matcher = Arc::new(falcon_vision::CosineFaceMatcher::new(
        Arc::new(infra.repos.clone()),
        0.9,
    ));
    let gctx = GraphQLContext {
        repositories: infra.repos.clone(),
        event_bus: infra.bus.clone(),
        hls_registry: HlsRegistry::new(),
        public_origin: Url::parse("http://localhost:3000").unwrap(),
        matcher,
        camera_lifecycle: Arc::new(falcon_api::NoopCameraLifecycle),
        ptz: Arc::new(falcon_api::NoPtzBackend),
        discovery: Arc::new(falcon_api::NoDiscovery),
        config_zones: Arc::new(std::collections::HashMap::new()),
    };
    let schema = build_schema()
        .data(gctx)
        .data(falcon_api::User::dev_admin())
        .finish();
    let mutation = r#"
        mutation Add($input: AddCameraInput!) {
            addCamera(input: $input) { id }
        }
    "#;
    let vars = Variables::from_json(json!({
        "input": { "name": "Audited", "url": "rtsp://cam-9.lan/main" }
    }));
    let request = Request::new(mutation)
        .variables(vars.clone())
        .data(falcon_api::ClientIp("198.51.100.4".parse().unwrap()));
    let resp = schema.execute(request).await;
    assert!(resp.errors.is_empty(), "errors: {:?}", resp.errors);

    let resp = schema.execute(Request::new(mutation).variables(vars)).await;
    assert!(resp.errors.is_empty(), "errors: {:?}", resp.errors);

    let entries = infra.repos.audit.list(None, None, 10, 0).await.unwrap();
    assert_eq!(entries.len(), 2);
    let with_ip = entries.iter().find(|e| e.details.is_some()).unwrap();
    assert_eq!(with_ip.action, "camera.create");
    assert_eq!(
        with_ip.details.as_ref().unwrap()["client_ip"],
        "198.51.100.4"
    );
    assert!(
        entries.iter().any(|e| e.details.is_none()),
        "a mutation without a resolved client IP omits details entirely"
    );
}
