//! S75: the GraphQL PTZ surface (api/graphql.md "PTZ", D9) against a stub
//! [`PtzBackend`] — admin gating, the pinned validation messages
//! (out-of-range refused, never clamped), the `NOT_FOUND` contract for
//! unknown / non-PTZ cameras, the exact backend-call mapping of every
//! mutation, audit logging, and `Camera.ptzSupported`.

#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_graphql::Request;
use async_trait::async_trait;
use falcon_api::{FalconSchema, GraphQLContext, PtzBackend, PtzCommandError};
use falcon_core::CameraId;
use falcon_db::Repositories;
use falcon_ingest::{PtzPreset, PtzVector};
use falcon_live::HlsRegistry;
use testkit::TestInfra;
use url::Url;

/// Records every backend call; behavior is switchable between accepting
/// commands, refusing them as unsupported, and failing them device-side.
#[derive(Default)]
struct StubPtz {
    calls: Mutex<Vec<String>>,
    supported: bool,
    device_error: bool,
}

impl StubPtz {
    fn accepting() -> Self {
        Self {
            supported: true,
            ..Self::default()
        }
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    fn outcome(&self) -> Result<(), PtzCommandError> {
        if !self.supported {
            return Err(PtzCommandError::NotSupported(
                "no ONVIF endpoint configured".into(),
            ));
        }
        if self.device_error {
            return Err(PtzCommandError::Device("simulated device fault".into()));
        }
        Ok(())
    }

    fn record(&self, call: String) {
        self.calls.lock().unwrap().push(call);
    }
}

fn fmt_vector(v: &PtzVector) -> String {
    let pan_tilt = v
        .pan_tilt
        .map_or("none".to_string(), |pt| format!("({},{})", pt.x, pt.y));
    let zoom = v.zoom.map_or("none".to_string(), |z| z.to_string());
    format!("pt={pan_tilt} zoom={zoom}")
}

#[async_trait]
impl PtzBackend for StubPtz {
    async fn supports(&self, _camera_id: CameraId) -> bool {
        self.supported
    }

    async fn continuous_move(
        &self,
        _camera_id: CameraId,
        velocity: PtzVector,
        timeout: Option<Duration>,
    ) -> Result<(), PtzCommandError> {
        self.record(format!(
            "continuous_move {} timeout={:?}",
            fmt_vector(&velocity),
            timeout
        ));
        self.outcome()
    }

    async fn stop(
        &self,
        _camera_id: CameraId,
        pan_tilt: bool,
        zoom: bool,
    ) -> Result<(), PtzCommandError> {
        self.record(format!("stop pan_tilt={pan_tilt} zoom={zoom}"));
        self.outcome()
    }

    async fn absolute_move(
        &self,
        _camera_id: CameraId,
        position: PtzVector,
        speed: Option<PtzVector>,
    ) -> Result<(), PtzCommandError> {
        self.record(format!(
            "absolute_move {} speed={}",
            fmt_vector(&position),
            speed.map_or("none".to_string(), |s| fmt_vector(&s)),
        ));
        self.outcome()
    }

    async fn relative_move(
        &self,
        _camera_id: CameraId,
        translation: PtzVector,
        speed: Option<PtzVector>,
    ) -> Result<(), PtzCommandError> {
        self.record(format!(
            "relative_move {} speed={}",
            fmt_vector(&translation),
            speed.map_or("none".to_string(), |s| fmt_vector(&s)),
        ));
        self.outcome()
    }

    async fn goto_preset(
        &self,
        _camera_id: CameraId,
        preset_token: &str,
    ) -> Result<(), PtzCommandError> {
        self.record(format!("goto_preset {preset_token}"));
        self.outcome()
    }

    async fn presets(&self, _camera_id: CameraId) -> Result<Vec<PtzPreset>, PtzCommandError> {
        self.record("presets".to_string());
        self.outcome()?;
        Ok(vec![
            PtzPreset {
                token: "1".into(),
                name: Some("Door".into()),
            },
            PtzPreset {
                token: "2".into(),
                name: None,
            },
        ])
    }
}

/// Schema over a fresh in-memory infra with one camera row and the given
/// stub backend + user roles.
async fn setup(ptz: Arc<StubPtz>, roles: &[&str]) -> (FalconSchema, Repositories, CameraId) {
    let infra = TestInfra::new().await.unwrap();
    let camera_id = CameraId::new();
    infra
        .insert_camera_row(&testkit::camera_row(camera_id, "ptz-cam"))
        .await
        .unwrap();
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
        ptz,
        discovery: Arc::new(falcon_api::NoDiscovery),
        config_zones: Arc::new(std::collections::HashMap::new()),
    };
    let schema = falcon_api::build_schema()
        .data(gctx)
        .data(falcon_api::test_user("op", roles))
        .finish();
    (schema, infra.repos, camera_id)
}

fn error_code(resp: &async_graphql::Response) -> Option<String> {
    resp.errors.first().and_then(|e| {
        e.extensions
            .as_ref()
            .and_then(|ext| ext.get("code"))
            .map(|v| format!("{v}").trim_matches('"').to_string())
    })
}

/// Every PTZ mutation is admin-gated: a plain user gets `FORBIDDEN` and the
/// backend is never called.
#[tokio::test]
async fn ptz_mutations_require_admin() {
    let stub = Arc::new(StubPtz::accepting());
    let (schema, _repos, cid) = setup(stub.clone(), &["viewer"]).await;
    for mutation in [
        format!(
            r#"mutation {{ ptzContinuousMove(input: {{ cameraId: "{cid}", pan: 0.5, tilt: 0.0 }}) }}"#
        ),
        format!(r#"mutation {{ ptzStop(input: {{ cameraId: "{cid}" }}) }}"#),
        format!(r#"mutation {{ ptzAbsoluteMove(input: {{ cameraId: "{cid}", zoom: 0.5 }}) }}"#),
        format!(
            r#"mutation {{ ptzRelativeMove(input: {{ cameraId: "{cid}", pan: 0.1, tilt: 0.1 }}) }}"#
        ),
        format!(r#"mutation {{ ptzGotoPreset(cameraId: "{cid}", presetToken: "1") }}"#),
    ] {
        let resp = schema.execute(Request::new(&mutation)).await;
        assert_eq!(resp.errors.len(), 1, "{mutation}");
        assert_eq!(
            error_code(&resp).as_deref(),
            Some("FORBIDDEN"),
            "{mutation}: {}",
            resp.errors[0].message
        );
    }
    assert!(stub.calls().is_empty(), "no command may reach the backend");
}

/// `ptzPresets` needs a user (not admin) per the pinned query table.
#[tokio::test]
async fn ptz_presets_lists_device_presets_for_plain_users() {
    let stub = Arc::new(StubPtz::accepting());
    let (schema, _repos, cid) = setup(stub.clone(), &["viewer"]).await;
    let resp = schema
        .execute(Request::new(format!(
            r#"query {{ ptzPresets(cameraId: "{cid}") {{ token name }} }}"#
        )))
        .await;
    assert!(resp.errors.is_empty(), "{:?}", resp.errors);
    let data = resp.data.into_json().unwrap();
    assert_eq!(data["ptzPresets"][0]["token"], "1");
    assert_eq!(data["ptzPresets"][0]["name"], "Door");
    assert_eq!(data["ptzPresets"][1]["token"], "2");
    assert!(data["ptzPresets"][1]["name"].is_null());
    assert_eq!(stub.calls(), vec!["presets".to_string()]);
}

/// An unknown `cameraId` is `NOT_FOUND` before the backend is consulted.
#[tokio::test]
async fn unknown_camera_is_not_found() {
    let stub = Arc::new(StubPtz::accepting());
    let (schema, _repos, _cid) = setup(stub.clone(), &["admin"]).await;
    let ghost = CameraId::new();
    let resp = schema
        .execute(Request::new(format!(
            r#"mutation {{ ptzStop(input: {{ cameraId: "{ghost}" }}) }}"#
        )))
        .await;
    assert_eq!(error_code(&resp).as_deref(), Some("NOT_FOUND"));
    assert!(resp.errors[0].message.contains("camera not found"));
    assert!(stub.calls().is_empty());
}

/// A camera without PTZ capability (no ONVIF endpoint / no PTZ service) is a
/// clear `NOT_FOUND` field error — never a timeout (api/graphql.md PTZ).
#[tokio::test]
async fn non_ptz_camera_reports_capability_absent_and_refuses_clearly() {
    let stub = Arc::new(StubPtz::default()); // supported = false
    let (schema, _repos, cid) = setup(stub.clone(), &["admin"]).await;

    // The capability is reported absent…
    let resp = schema
        .execute(Request::new(format!(
            r#"query {{ camera(id: "{cid}") {{ ptzSupported }} }}"#
        )))
        .await;
    assert!(resp.errors.is_empty(), "{:?}", resp.errors);
    assert_eq!(
        resp.data.into_json().unwrap()["camera"]["ptzSupported"],
        false
    );

    // …and a command is refused with NOT_FOUND and a useful message.
    let resp = schema
        .execute(Request::new(format!(
            r#"mutation {{ ptzGotoPreset(cameraId: "{cid}", presetToken: "1") }}"#
        )))
        .await;
    assert_eq!(error_code(&resp).as_deref(), Some("NOT_FOUND"));
    assert!(
        resp.errors[0].message.contains("no PTZ capability"),
        "{}",
        resp.errors[0].message
    );
}

/// `Camera.ptzSupported` is true when the backend has an endpoint for the
/// camera, on both the single and list queries.
#[tokio::test]
async fn ptz_supported_reflects_the_backend() {
    let stub = Arc::new(StubPtz::accepting());
    let (schema, _repos, _cid) = setup(stub, &["viewer"]).await;
    let resp = schema
        .execute(Request::new("query { cameras { ptzSupported } }"))
        .await;
    assert!(resp.errors.is_empty(), "{:?}", resp.errors);
    assert_eq!(
        resp.data.into_json().unwrap()["cameras"][0]["ptzSupported"],
        true
    );
}

/// Each mutation translates its arguments onto exactly one backend call with
/// the ONVIF vector semantics preserved (omitted axis = leave alone), and
/// writes its pinned audit action.
#[tokio::test]
async fn mutations_map_onto_backend_calls_and_audit() {
    let stub = Arc::new(StubPtz::accepting());
    let (schema, repos, cid) = setup(stub.clone(), &["admin"]).await;

    for (mutation, expected_call) in [
        (
            format!(
                r#"mutation {{ ptzContinuousMove(input: {{ cameraId: "{cid}", pan: 0.5, tilt: -0.25, zoom: 0.1, timeoutSeconds: 2.0 }}) }}"#
            ),
            "continuous_move pt=(0.5,-0.25) zoom=0.1 timeout=Some(2s)".to_string(),
        ),
        (
            format!(r#"mutation {{ ptzStop(input: {{ cameraId: "{cid}", zoom: false }}) }}"#),
            "stop pan_tilt=true zoom=false".to_string(),
        ),
        (
            format!(
                r#"mutation {{ ptzAbsoluteMove(input: {{ cameraId: "{cid}", pan: 0.0, tilt: 1.0, zoom: 0.5, speed: 0.8 }}) }}"#
            ),
            "absolute_move pt=(0,1) zoom=0.5 speed=pt=(0.8,0.8) zoom=0.8".to_string(),
        ),
        (
            format!(
                r#"mutation {{ ptzRelativeMove(input: {{ cameraId: "{cid}", zoom: -0.2 }}) }}"#
            ),
            "relative_move pt=none zoom=-0.2 speed=none".to_string(),
        ),
        (
            format!(r#"mutation {{ ptzGotoPreset(cameraId: "{cid}", presetToken: "preset-7") }}"#),
            "goto_preset preset-7".to_string(),
        ),
    ] {
        let resp = schema.execute(Request::new(&mutation)).await;
        assert!(resp.errors.is_empty(), "{mutation}: {:?}", resp.errors);
        assert_eq!(stub.calls().last().unwrap(), &expected_call, "{mutation}");
    }
    assert_eq!(stub.calls().len(), 5);

    // Audit entries: three ptz.move, one ptz.stop, one ptz.preset, all on
    // resource `camera` with this camera's id.
    let audit = repos.audit.list(None, None, 50, 0).await.unwrap();
    let mut actions: Vec<&str> = audit.iter().map(|a| a.action.as_str()).collect();
    actions.sort_unstable();
    assert_eq!(
        actions,
        vec!["ptz.move", "ptz.move", "ptz.move", "ptz.preset", "ptz.stop"]
    );
    for entry in &audit {
        assert_eq!(entry.resource, "camera");
        assert_eq!(entry.resource_id.as_deref(), Some(cid.to_string().as_str()));
    }
}

/// Out-of-range and malformed vectors are refused with the pinned
/// `BadRequest` messages — and never reach the backend (refused, not
/// clamped; api/graphql.md PTZ).
#[tokio::test]
async fn invalid_inputs_are_refused_with_pinned_messages() {
    let stub = Arc::new(StubPtz::accepting());
    let (schema, _repos, cid) = setup(stub.clone(), &["admin"]).await;

    for (mutation, expected) in [
        (
            format!(
                r#"mutation {{ ptzContinuousMove(input: {{ cameraId: "{cid}", pan: 1.5, tilt: 0.0 }}) }}"#
            ),
            "ptz: pan out of range",
        ),
        (
            format!(
                r#"mutation {{ ptzContinuousMove(input: {{ cameraId: "{cid}", pan: 0.0, tilt: -1.01 }}) }}"#
            ),
            "ptz: tilt out of range",
        ),
        (
            // Absolute zoom is a position: [0.0, 1.0], so a legal velocity
            // value like -0.5 is out of range here.
            format!(
                r#"mutation {{ ptzAbsoluteMove(input: {{ cameraId: "{cid}", zoom: -0.5 }}) }}"#
            ),
            "ptz: zoom out of range",
        ),
        (
            format!(
                r#"mutation {{ ptzContinuousMove(input: {{ cameraId: "{cid}", pan: 0.5 }}) }}"#
            ),
            "ptz: pan and tilt must be supplied together",
        ),
        (
            format!(r#"mutation {{ ptzRelativeMove(input: {{ cameraId: "{cid}" }}) }}"#),
            "ptz: at least one of pan, tilt, zoom must be set",
        ),
        (
            format!(
                r#"mutation {{ ptzRelativeMove(input: {{ cameraId: "{cid}", zoom: 0.1, speed: 0.0 }}) }}"#
            ),
            "ptz: speed out of range",
        ),
        (
            format!(
                r#"mutation {{ ptzContinuousMove(input: {{ cameraId: "{cid}", zoom: 0.1, timeoutSeconds: -1.0 }}) }}"#
            ),
            "ptz: timeoutSeconds out of range",
        ),
    ] {
        let resp = schema.execute(Request::new(&mutation)).await;
        assert_eq!(resp.errors.len(), 1, "{mutation}");
        // Machine-classifiable (api/graphql.md error contract): the code is
        // `BAD_REQUEST` and the message is the pinned string verbatim.
        assert_eq!(
            error_code(&resp).as_deref(),
            Some("BAD_REQUEST"),
            "{mutation}: {:?}",
            resp.errors[0]
        );
        assert_eq!(
            resp.errors[0].message, expected,
            "{mutation}: got {:?}, want {expected}",
            resp.errors[0].message
        );
    }
    assert!(
        stub.calls().is_empty(),
        "refused inputs must never reach the backend: {:?}",
        stub.calls()
    );
}

/// A device-side rejection surfaces as a 500-class internal field error, not
/// `NOT_FOUND` — the camera *has* PTZ, the command failed.
#[tokio::test]
async fn device_rejection_is_an_internal_error() {
    let stub = Arc::new(StubPtz {
        supported: true,
        device_error: true,
        ..StubPtz::default()
    });
    let (schema, _repos, cid) = setup(stub, &["admin"]).await;
    let resp = schema
        .execute(Request::new(format!(
            r#"mutation {{ ptzStop(input: {{ cameraId: "{cid}" }}) }}"#
        )))
        .await;
    assert_eq!(resp.errors.len(), 1);
    assert_ne!(error_code(&resp).as_deref(), Some("NOT_FOUND"));
    assert!(
        resp.errors[0].message.contains("simulated device fault"),
        "{}",
        resp.errors[0].message
    );
}
