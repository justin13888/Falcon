//! Integration tests for the GraphQL schema.

#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::sync::Arc;

use async_graphql::{Request, Variables};
use falcon_api::{ApiState, GraphQLContext, api_router, build_schema};
use falcon_core::{BroadcastEventBus, EventBus};
use falcon_db::{Pool, Repositories};
use falcon_stream::HlsRegistry;
use serde_json::json;
use url::Url;

async fn make_state() -> (ApiState, Arc<dyn EventBus>) {
    let pool = Pool::connect_in_memory_for_tests().await.unwrap();
    let repos = Repositories::from_pool(pool);
    let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(64));
    let matcher = Arc::new(falcon_cv::CosineFaceMatcher::new(repos.faces.clone(), 0.9));
    let gctx = GraphQLContext {
        repositories: repos,
        event_bus: bus.clone(),
        hls_registry: HlsRegistry::new(),
        public_origin: Url::parse("http://localhost:3000").unwrap(),
        matcher,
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
    (state, bus)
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
