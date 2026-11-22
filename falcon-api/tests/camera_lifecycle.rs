//! S70: the camera mutations drive the runtime camera lifecycle
//! (server/wiring.md runtime lifecycle, api/graphql.md mutation table).
//! Each mutation must call its `CameraLifecycle` hook **after** the DB write
//! commits; a failed chain start compensates by rolling the row back; an
//! unsupported URL scheme is refused before anything is written.

#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::sync::{Arc, Mutex};

use async_graphql::{Request, Variables};
use async_trait::async_trait;
use falcon_api::{CameraLifecycle, CameraLifecycleError, FalconSchema, GraphQLContext};
use falcon_core::CameraId;
use falcon_db::{Camera, Repositories};
use falcon_live::HlsRegistry;
use serde_json::json;
use testkit::TestInfra;
use url::Url;

/// Records every lifecycle call; `fail_add` simulates a chain that cannot be
/// constructed (server/wiring.md: "failure to start is a mutation error"),
/// `fail_remove` a chain that cannot be torn down after the delete committed.
#[derive(Default)]
struct RecordingLifecycle {
    calls: Mutex<Vec<String>>,
    fail_add: bool,
    fail_remove: bool,
}

impl RecordingLifecycle {
    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl CameraLifecycle for RecordingLifecycle {
    async fn camera_added(&self, camera: &Camera) -> Result<(), CameraLifecycleError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("added:{}", camera.id));
        if self.fail_add {
            return Err(CameraLifecycleError("synthetic start failure".into()));
        }
        Ok(())
    }
    async fn camera_updated(&self, camera: &Camera) -> Result<(), CameraLifecycleError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("updated:{}:{}", camera.id, camera.name));
        Ok(())
    }
    async fn camera_removed(&self, camera_id: CameraId) -> Result<(), CameraLifecycleError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("removed:{camera_id}"));
        if self.fail_remove {
            return Err(CameraLifecycleError("synthetic stop failure".into()));
        }
        Ok(())
    }
    async fn camera_zones_changed(&self, camera_id: CameraId) -> Result<(), CameraLifecycleError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("zones:{camera_id}"));
        Ok(())
    }
}

async fn setup(lifecycle: Arc<RecordingLifecycle>) -> (FalconSchema, Repositories) {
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
        camera_lifecycle: lifecycle,
        ptz: Arc::new(falcon_api::NoPtzBackend),
        discovery: Arc::new(falcon_api::NoDiscovery),
        config_zones: Arc::new(std::collections::HashMap::new()),
    };
    let schema = falcon_api::build_schema()
        .data(gctx)
        .data(falcon_api::User::dev_admin())
        .finish();
    (schema, infra.repos)
}

async fn add_camera(schema: &FalconSchema, url: &str) -> async_graphql::Response {
    let mutation = r#"
        mutation Add($input: AddCameraInput!) {
            addCamera(input: $input) { id name }
        }
    "#;
    let vars = Variables::from_json(json!({
        "input": { "name": "Front", "url": url }
    }));
    schema.execute(Request::new(mutation).variables(vars)).await
}

#[tokio::test]
async fn add_camera_calls_lifecycle_after_commit() {
    let lifecycle = Arc::new(RecordingLifecycle::default());
    let (schema, repos) = setup(lifecycle.clone()).await;

    let resp = add_camera(&schema, "synthetic://runtime/stream").await;
    assert!(resp.errors.is_empty(), "errors: {:?}", resp.errors);
    let id = resp.data.into_json().unwrap()["addCamera"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    assert_eq!(lifecycle.calls(), vec![format!("added:{id}")]);
    // The hook observed a committed row: it is still there.
    let rows = repos.cameras.list(10, 0).await.unwrap();
    assert_eq!(rows.len(), 1);
}

#[tokio::test]
async fn add_camera_with_unsupported_scheme_is_refused_before_write() {
    let lifecycle = Arc::new(RecordingLifecycle::default());
    let (schema, repos) = setup(lifecycle.clone()).await;

    let resp = add_camera(&schema, "http://cam.example/mjpeg").await;
    assert_eq!(resp.errors.len(), 1, "expected a field error");
    // BAD_REQUEST-coded with the pinned config-validation message verbatim
    // (api/graphql.md error contract).
    let code = resp.errors[0]
        .extensions
        .as_ref()
        .and_then(|ext| ext.get("code"))
        .map(|v| format!("{v}").trim_matches('"').to_string());
    assert_eq!(code.as_deref(), Some("BAD_REQUEST"), "{:?}", resp.errors[0]);
    assert_eq!(
        resp.errors[0].message, "camera.url scheme must be rtsp or synthetic",
        "{}",
        resp.errors[0].message
    );
    // Nothing written, nothing started.
    assert!(lifecycle.calls().is_empty());
    assert!(repos.cameras.list(10, 0).await.unwrap().is_empty());
}

#[tokio::test]
async fn add_camera_chain_start_failure_rolls_the_row_back() {
    let lifecycle = Arc::new(RecordingLifecycle {
        fail_add: true,
        ..RecordingLifecycle::default()
    });
    let (schema, repos) = setup(lifecycle.clone()).await;

    let resp = add_camera(&schema, "synthetic://runtime/stream").await;
    assert_eq!(resp.errors.len(), 1, "expected a field error");
    assert!(
        resp.errors[0].message.contains("synthetic start failure"),
        "{}",
        resp.errors[0].message
    );
    // The compensating delete ran: no poison row survives for the next boot.
    assert!(repos.cameras.list(10, 0).await.unwrap().is_empty());
}

#[tokio::test]
async fn update_camera_triggers_a_rebuild_with_the_new_row() {
    let lifecycle = Arc::new(RecordingLifecycle::default());
    let (schema, _repos) = setup(lifecycle.clone()).await;

    let resp = add_camera(&schema, "synthetic://runtime/stream").await;
    let id = resp.data.into_json().unwrap()["addCamera"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    let mutation = r#"
        mutation Update($input: UpdateCameraInput!) {
            updateCamera(input: $input) { id name }
        }
    "#;
    let vars = Variables::from_json(json!({
        "input": { "id": id, "name": "Renamed" }
    }));
    let resp = schema.execute(Request::new(mutation).variables(vars)).await;
    assert!(resp.errors.is_empty(), "errors: {:?}", resp.errors);

    let calls = lifecycle.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1], format!("updated:{id}:Renamed"));
}

#[tokio::test]
async fn update_camera_refuses_an_unsupported_url_scheme() {
    let lifecycle = Arc::new(RecordingLifecycle::default());
    let (schema, _repos) = setup(lifecycle.clone()).await;

    let resp = add_camera(&schema, "synthetic://runtime/stream").await;
    let id = resp.data.into_json().unwrap()["addCamera"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    let mutation = r#"
        mutation Update($input: UpdateCameraInput!) {
            updateCamera(input: $input) { id }
        }
    "#;
    let vars = Variables::from_json(json!({
        "input": { "id": id, "url": "https://cam.example/mjpeg" }
    }));
    let resp = schema.execute(Request::new(mutation).variables(vars)).await;
    assert_eq!(resp.errors.len(), 1);
    // No rebuild was attempted for a refused URL.
    assert_eq!(lifecycle.calls().len(), 1, "only the add ran");
}

/// A teardown-hook failure after the delete committed surfaces as a field
/// error, but the committed delete keeps its `camera.delete` audit row —
/// a post-commit hook error must never erase the forensic record
/// (api/graphql.md mutation table, D2).
#[tokio::test]
async fn remove_camera_hook_failure_still_audits_the_committed_delete() {
    let lifecycle = Arc::new(RecordingLifecycle {
        fail_remove: true,
        ..RecordingLifecycle::default()
    });
    let (schema, repos) = setup(lifecycle.clone()).await;

    let resp = add_camera(&schema, "synthetic://runtime/stream").await;
    let id = resp.data.into_json().unwrap()["addCamera"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    let mutation = format!(r#"mutation {{ removeCamera(id: "{id}") }}"#);
    let resp = schema.execute(Request::new(mutation)).await;
    assert_eq!(resp.errors.len(), 1, "the hook failure surfaces");
    assert!(
        resp.errors[0]
            .message
            .contains("camera chain failed to stop"),
        "{}",
        resp.errors[0].message
    );

    // The delete committed…
    assert!(repos.cameras.list(10, 0).await.unwrap().is_empty());
    // …and its audit row survived the hook failure.
    let audit = repos.audit.list(None, None, 10, 0).await.unwrap();
    let delete_rows: Vec<_> = audit
        .iter()
        .filter(|a| a.action == "camera.delete")
        .collect();
    assert_eq!(delete_rows.len(), 1, "audit: {audit:?}");
    assert_eq!(delete_rows[0].resource_id.as_deref(), Some(id.as_str()));
}

#[tokio::test]
async fn remove_camera_tears_the_chain_down() {
    let lifecycle = Arc::new(RecordingLifecycle::default());
    let (schema, repos) = setup(lifecycle.clone()).await;

    let resp = add_camera(&schema, "synthetic://runtime/stream").await;
    let id = resp.data.into_json().unwrap()["addCamera"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    let mutation = format!(r#"mutation {{ removeCamera(id: "{id}") }}"#);
    let resp = schema.execute(Request::new(mutation)).await;
    assert!(resp.errors.is_empty(), "errors: {:?}", resp.errors);

    let calls = lifecycle.calls();
    assert_eq!(calls.last().unwrap(), &format!("removed:{id}"));
    assert!(repos.cameras.list(10, 0).await.unwrap().is_empty());
}
