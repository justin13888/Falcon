//! S77: the GraphQL zone mutations (api/graphql.md zone surface) — admin
//! gating, validation reusing falcon-core's pinned messages (empty-mask rule
//! at the 320x180 analysis resolution included), the `zones_json`
//! persistence + config-fallback precedence rule, the lifecycle rebuild
//! hook, and audit logging.

#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_graphql::{Request, Variables};
use async_trait::async_trait;
use falcon_api::{CameraLifecycle, CameraLifecycleError, FalconSchema, GraphQLContext};
use falcon_core::{CameraId, ZoneConfig};
use falcon_db::{Camera, Repositories};
use falcon_live::HlsRegistry;
use serde_json::json;
use testkit::TestInfra;
use url::Url;

/// Records lifecycle calls; `fail_zones` simulates a chain that cannot be
/// rebuilt after the zone write committed.
#[derive(Default)]
struct RecordingLifecycle {
    calls: Mutex<Vec<String>>,
    fail_zones: bool,
}

impl RecordingLifecycle {
    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl CameraLifecycle for RecordingLifecycle {
    async fn camera_added(&self, _camera: &Camera) -> Result<(), CameraLifecycleError> {
        Ok(())
    }
    async fn camera_updated(&self, _camera: &Camera) -> Result<(), CameraLifecycleError> {
        Ok(())
    }
    async fn camera_removed(&self, _camera_id: CameraId) -> Result<(), CameraLifecycleError> {
        Ok(())
    }
    async fn camera_zones_changed(&self, camera_id: CameraId) -> Result<(), CameraLifecycleError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("zones:{camera_id}"));
        if self.fail_zones {
            return Err(CameraLifecycleError("synthetic rebuild failure".into()));
        }
        Ok(())
    }
}

/// Schema over a fresh infra with one camera row, the given lifecycle stub,
/// and `config_zones` carrying one config-file zone for that camera.
async fn setup(
    lifecycle: Arc<RecordingLifecycle>,
    roles: &[&str],
) -> (FalconSchema, Repositories, CameraId) {
    let infra = TestInfra::new().await.unwrap();
    let camera_id = CameraId::new();
    infra
        .insert_camera_row(&testkit::camera_row(camera_id, "zoned-cam"))
        .await
        .unwrap();
    let config_zones = HashMap::from([(
        camera_id,
        vec![ZoneConfig {
            name: "config-porch".to_string(),
            polygon: vec![[0.05, 0.55], [0.95, 0.55], [0.95, 0.98], [0.05, 0.98]],
            sensitivity: Some(0.015),
        }],
    )]);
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
        config_zones: Arc::new(config_zones),
    };
    let schema = falcon_api::build_schema()
        .data(gctx)
        .data(falcon_api::test_user("op", roles))
        .finish();
    (schema, infra.repos, camera_id)
}

const SET_ZONES: &str = r#"
    mutation Set($input: SetCameraZonesInput!) {
        setCameraZones(input: $input) {
            id
            zones { name polygon sensitivity }
            zonesSource
        }
    }
"#;

fn set_zones_vars(camera_id: CameraId, zones: serde_json::Value) -> Variables {
    Variables::from_json(json!({ "input": { "cameraId": camera_id.to_string(), "zones": zones } }))
}

fn valid_zone_json() -> serde_json::Value {
    json!([{
        "name": "driveway",
        "polygon": [[0.1, 0.1], [0.9, 0.1], [0.9, 0.9], [0.1, 0.9]],
        "sensitivity": 0.03
    }])
}

fn error_code(resp: &async_graphql::Response) -> Option<String> {
    resp.errors.first().and_then(|e| {
        e.extensions
            .as_ref()
            .and_then(|ext| ext.get("code"))
            .map(|v| format!("{v}").trim_matches('"').to_string())
    })
}

#[tokio::test]
async fn zone_mutations_require_admin() {
    let lifecycle = Arc::new(RecordingLifecycle::default());
    let (schema, repos, cid) = setup(lifecycle.clone(), &["viewer"]).await;

    let resp = schema
        .execute(Request::new(SET_ZONES).variables(set_zones_vars(cid, valid_zone_json())))
        .await;
    assert_eq!(error_code(&resp).as_deref(), Some("FORBIDDEN"));

    let resp = schema
        .execute(Request::new(format!(
            r#"mutation {{ clearCameraZones(cameraId: "{cid}") {{ id }} }}"#
        )))
        .await;
    assert_eq!(error_code(&resp).as_deref(), Some("FORBIDDEN"));

    assert!(lifecycle.calls().is_empty());
    assert!(
        repos.cameras.get_zones(cid).await.unwrap().is_none(),
        "nothing may be written"
    );
}

#[tokio::test]
async fn unknown_camera_is_not_found() {
    let lifecycle = Arc::new(RecordingLifecycle::default());
    let (schema, _repos, _cid) = setup(lifecycle.clone(), &["admin"]).await;
    let ghost = CameraId::new();
    let resp = schema
        .execute(Request::new(SET_ZONES).variables(set_zones_vars(ghost, valid_zone_json())))
        .await;
    assert_eq!(error_code(&resp).as_deref(), Some("NOT_FOUND"));
    let resp = schema
        .execute(Request::new(format!(
            r#"mutation {{ clearCameraZones(cameraId: "{ghost}") {{ id }} }}"#
        )))
        .await;
    assert_eq!(error_code(&resp).as_deref(), Some("NOT_FOUND"));
    assert!(lifecycle.calls().is_empty());
}

/// Happy path: the write persists as the `zones_json` override, the running
/// camera is rebuilt through the lifecycle hook AFTER the commit, the
/// response reports the new zones with `zonesSource: MUTATION`, and the
/// mutation is audited as `camera.zones`.
#[tokio::test]
async fn set_camera_zones_persists_rebuilds_and_audits() {
    let lifecycle = Arc::new(RecordingLifecycle::default());
    let (schema, repos, cid) = setup(lifecycle.clone(), &["admin"]).await;

    let resp = schema
        .execute(Request::new(SET_ZONES).variables(set_zones_vars(cid, valid_zone_json())))
        .await;
    assert!(resp.errors.is_empty(), "{:?}", resp.errors);
    let data = resp.data.into_json().unwrap();
    assert_eq!(data["setCameraZones"]["zonesSource"], "MUTATION");
    assert_eq!(data["setCameraZones"]["zones"][0]["name"], "driveway");
    assert_eq!(
        data["setCameraZones"]["zones"][0]["polygon"][0],
        json!([0.1, 0.1])
    );

    // Persisted: the repo carries the override with the wire values.
    let stored = repos.cameras.get_zones(cid).await.unwrap().unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].name, "driveway");
    assert_eq!(stored[0].polygon.len(), 4);
    assert_eq!(stored[0].sensitivity, Some(0.03));

    // The lifecycle hook observed the committed write.
    assert_eq!(lifecycle.calls(), vec![format!("zones:{cid}")]);

    // Audited with the pinned action.
    let audit = repos.audit.list(None, None, 10, 0).await.unwrap();
    assert_eq!(audit.len(), 1);
    assert_eq!(audit[0].action, "camera.zones");
    assert_eq!(audit[0].resource, "camera");
    assert_eq!(
        audit[0].resource_id.as_deref(),
        Some(cid.to_string().as_str())
    );
}

/// Without an override, `Camera.zones` reports the config file's zones with
/// `zonesSource: CONFIG`; `clearCameraZones` returns to exactly that state.
#[tokio::test]
async fn config_zones_are_the_fallback_and_clear_restores_them() {
    let lifecycle = Arc::new(RecordingLifecycle::default());
    let (schema, repos, cid) = setup(lifecycle.clone(), &["admin"]).await;

    // Fresh camera: config-managed.
    let resp = schema
        .execute(Request::new(format!(
            r#"query {{ camera(id: "{cid}") {{ zones {{ name sensitivity }} zonesSource }} }}"#
        )))
        .await;
    assert!(resp.errors.is_empty(), "{:?}", resp.errors);
    let data = resp.data.into_json().unwrap();
    assert_eq!(data["camera"]["zonesSource"], "CONFIG");
    assert_eq!(data["camera"]["zones"][0]["name"], "config-porch");

    // Override, then clear: back to the config zones.
    schema
        .execute(Request::new(SET_ZONES).variables(set_zones_vars(cid, valid_zone_json())))
        .await;
    let resp = schema
        .execute(Request::new(format!(
            r#"mutation {{ clearCameraZones(cameraId: "{cid}") {{ zones {{ name }} zonesSource }} }}"#
        )))
        .await;
    assert!(resp.errors.is_empty(), "{:?}", resp.errors);
    let data = resp.data.into_json().unwrap();
    assert_eq!(data["clearCameraZones"]["zonesSource"], "CONFIG");
    assert_eq!(data["clearCameraZones"]["zones"][0]["name"], "config-porch");
    assert!(repos.cameras.get_zones(cid).await.unwrap().is_none());
    assert_eq!(
        lifecycle.calls(),
        vec![format!("zones:{cid}"), format!("zones:{cid}")]
    );
}

/// An explicit empty list is a legal override — "no zones" (the implicit
/// whole-frame zone), distinct from config-managed.
#[tokio::test]
async fn empty_zone_list_is_a_legal_override() {
    let lifecycle = Arc::new(RecordingLifecycle::default());
    let (schema, repos, cid) = setup(lifecycle, &["admin"]).await;
    let resp = schema
        .execute(Request::new(SET_ZONES).variables(set_zones_vars(cid, json!([]))))
        .await;
    assert!(resp.errors.is_empty(), "{:?}", resp.errors);
    let data = resp.data.into_json().unwrap();
    assert_eq!(data["setCameraZones"]["zonesSource"], "MUTATION");
    assert_eq!(data["setCameraZones"]["zones"], json!([]));
    assert_eq!(
        repos.cameras.get_zones(cid).await.unwrap(),
        Some(Vec::new())
    );
}

/// Validation reuses falcon-core's zone rules verbatim: the same pinned
/// messages a config file gets, including the empty-mask rasterization rule
/// at the 320x180 analysis resolution. Nothing is persisted and no rebuild
/// runs for a refused write.
#[tokio::test]
async fn invalid_zones_surface_the_pinned_config_messages() {
    let lifecycle = Arc::new(RecordingLifecycle::default());
    let (schema, repos, cid) = setup(lifecycle.clone(), &["admin"]).await;

    let square = json!([[0.1, 0.1], [0.9, 0.1], [0.9, 0.9], [0.1, 0.9]]);
    for (zones, expected) in [
        (
            json!([{ "name": "", "polygon": square }]),
            "zone name must be non-empty".to_string(),
        ),
        (
            json!([
                { "name": "dup", "polygon": square },
                { "name": "dup", "polygon": square }
            ]),
            "zone \"dup\": duplicate zone name within the camera".to_string(),
        ),
        (
            json!([{ "name": "line", "polygon": [[0.0, 0.0], [1.0, 1.0]] }]),
            "zone \"line\": polygon must have at least 3 vertices".to_string(),
        ),
        (
            json!([{ "name": "off", "polygon": [[0.0, 0.0], [1.5, 0.0], [1.0, 1.0]] }]),
            "zone \"off\": polygon coordinates must be within [0.0, 1.0]".to_string(),
        ),
        (
            json!([{ "name": "hot", "polygon": square, "sensitivity": 1.5 }]),
            "zone \"hot\": sensitivity must be in (0.0, 1.0]".to_string(),
        ),
        (
            // A sub-pixel sliver rasterizes to an empty mask at 320x180 —
            // the load-error rule, applied to the wire.
            json!([{ "name": "sliver", "polygon": [[0.5, 0.5], [0.5005, 0.5], [0.5, 0.5005]] }]),
            "zone \"sliver\": polygon rasterizes to an empty mask at the 320x180 analysis \
             resolution — the zone could never fire"
                .to_string(),
        ),
        (
            // The wire-only failure mode: the GraphQL list type cannot pin
            // pairs, so the resolver must.
            json!([{ "name": "triple", "polygon": [[0.1, 0.1, 0.3], [0.9, 0.1], [0.5, 0.9]] }]),
            "zone \"triple\": polygon vertices must be [x, y] pairs".to_string(),
        ),
    ] {
        let resp = schema
            .execute(Request::new(SET_ZONES).variables(set_zones_vars(cid, zones.clone())))
            .await;
        assert_eq!(resp.errors.len(), 1, "{zones}");
        // The error is machine-classifiable (api/graphql.md error contract):
        // `extensions.code = BAD_REQUEST` with the pinned message verbatim —
        // no `bad request:` Display prefix.
        assert_eq!(
            error_code(&resp).as_deref(),
            Some("BAD_REQUEST"),
            "{zones}: {:?}",
            resp.errors[0]
        );
        assert_eq!(
            resp.errors[0].message, expected,
            "{zones}: got {:?}, want {expected}",
            resp.errors[0].message
        );
    }
    assert!(
        lifecycle.calls().is_empty(),
        "no rebuild for refused writes"
    );
    assert!(
        repos.cameras.get_zones(cid).await.unwrap().is_none(),
        "no refused write may persist"
    );
}

/// A rebuild failure after the commit surfaces as a field error — the zones
/// are already persisted (the next restart applies them), mirroring
/// `updateCamera`'s contract.
#[tokio::test]
async fn rebuild_failure_surfaces_but_zones_stay_persisted() {
    let lifecycle = Arc::new(RecordingLifecycle {
        fail_zones: true,
        ..RecordingLifecycle::default()
    });
    let (schema, repos, cid) = setup(lifecycle, &["admin"]).await;
    let resp = schema
        .execute(Request::new(SET_ZONES).variables(set_zones_vars(cid, valid_zone_json())))
        .await;
    assert_eq!(resp.errors.len(), 1);
    assert!(
        resp.errors[0]
            .message
            .contains("camera chain failed to apply zones"),
        "{}",
        resp.errors[0].message
    );
    assert!(
        repos.cameras.get_zones(cid).await.unwrap().is_some(),
        "the committed write stays"
    );
    // The committed write is audited even though the rebuild hook failed:
    // a post-commit hook error must never erase the forensic record.
    let audit = repos.audit.list(None, None, 10, 0).await.unwrap();
    assert_eq!(audit.len(), 1, "audit row must survive the hook failure");
    assert_eq!(audit[0].action, "camera.zones");
}
