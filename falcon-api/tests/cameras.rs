//! `/api/cameras`: each write commits, then drives the camera's chain
//! through `CameraLifecycle`; a chain that cannot start rolls its row back;
//! zones are validated exactly as the config loader validates them.

#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

mod support;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use falcon_api::{CameraLifecycle, CameraLifecycleError, PROBLEM_BASE};
use falcon_core::{CameraId, MaskConfig, ZoneConfig};
use falcon_db::Camera;
use serde_json::{Value, json};
use support::{ADMIN, Harness, Options, VIEWER};

/// Records every lifecycle call; `fail_add` and `fail_remove` simulate a
/// chain that cannot be started or torn down.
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
    fn push(&self, call: String) {
        self.calls.lock().unwrap().push(call);
    }
}

#[async_trait]
impl CameraLifecycle for RecordingLifecycle {
    async fn camera_added(&self, camera: &Camera) -> Result<(), CameraLifecycleError> {
        self.push(format!("added:{}", camera.id));
        if self.fail_add {
            return Err(CameraLifecycleError("synthetic start failure".into()));
        }
        Ok(())
    }
    async fn camera_updated(&self, camera: &Camera) -> Result<(), CameraLifecycleError> {
        self.push(format!("updated:{}:{}", camera.id, camera.name));
        Ok(())
    }
    async fn camera_removed(&self, camera_id: CameraId) -> Result<(), CameraLifecycleError> {
        self.push(format!("removed:{camera_id}"));
        if self.fail_remove {
            return Err(CameraLifecycleError("synthetic stop failure".into()));
        }
        Ok(())
    }
    async fn camera_zones_changed(&self, camera_id: CameraId) -> Result<(), CameraLifecycleError> {
        self.push(format!("zones:{camera_id}"));
        Ok(())
    }
    async fn camera_recording_changed(
        &self,
        camera_id: CameraId,
    ) -> Result<(), CameraLifecycleError> {
        self.push(format!("recording:{camera_id}"));
        Ok(())
    }
}

async fn harness(lifecycle: &Arc<RecordingLifecycle>) -> Harness {
    Harness::with(Options {
        lifecycle: lifecycle.clone(),
        ..Options::default()
    })
    .await
}

fn problem(kind: &str) -> String {
    format!("{PROBLEM_BASE}{kind}")
}

fn square() -> Value {
    json!([[0.1, 0.1], [0.9, 0.1], [0.9, 0.9], [0.1, 0.9]])
}

#[tokio::test]
async fn add_update_remove_drive_the_lifecycle_after_each_commit() {
    let lifecycle = Arc::new(RecordingLifecycle::default());
    let h = harness(&lifecycle).await;

    let res = h
        .client
        .post("/api/cameras")
        .bearer(ADMIN)
        .json(&json!({ "name": "porch", "url": "rtsp://cam.lan/main" }))
        .send()
        .await;
    res.assert_status(201);
    let camera: Value = res.json();
    let id = camera["id"].as_str().unwrap().to_owned();
    assert_eq!(camera["transport"], "tcp");
    assert_eq!(camera["state"], "disabled");
    assert_eq!(
        res.header("location"),
        Some(format!("/api/cameras/{id}").as_str())
    );

    let res = h
        .client
        .patch(&format!("/api/cameras/{id}"))
        .bearer(ADMIN)
        .json(&json!({ "name": "front porch" }))
        .send()
        .await;
    res.assert_status(200);
    assert_eq!(res.json::<Value>()["name"], "front porch");

    let res = h
        .client
        .get(&format!("/api/cameras/{id}"))
        .bearer(VIEWER)
        .send()
        .await;
    res.assert_status(200);
    assert_eq!(res.json::<Value>()["url"], "rtsp://cam.lan/main");

    h.client
        .delete(&format!("/api/cameras/{id}"))
        .bearer(ADMIN)
        .send()
        .await
        .assert_status(204);
    h.client
        .get(&format!("/api/cameras/{id}"))
        .bearer(ADMIN)
        .send()
        .await
        .assert_problem(404, &problem("not-found"));

    assert_eq!(
        lifecycle.calls(),
        [
            format!("added:{id}"),
            format!("updated:{id}:front porch"),
            format!("removed:{id}"),
        ]
    );
    let actions: Vec<String> = h
        .infra
        .repos
        .audit
        .list(None, None, 10, 0)
        .await
        .unwrap()
        .into_iter()
        .map(|a| a.action)
        .collect();
    for action in ["camera.create", "camera.update", "camera.delete"] {
        assert!(
            actions.iter().any(|a| a == action),
            "{action} in {actions:?}"
        );
    }
    h.client.assert_conformance();
}

/// A chain that cannot start is a failed request, and its row is rolled
/// back so a restart cannot resurrect a camera that never ran.
#[tokio::test]
async fn a_chain_that_cannot_start_rolls_the_camera_back() {
    let lifecycle = Arc::new(RecordingLifecycle {
        fail_add: true,
        ..RecordingLifecycle::default()
    });
    let h = harness(&lifecycle).await;
    let res = h
        .client
        .post("/api/cameras")
        .bearer(ADMIN)
        .json(&json!({ "name": "porch", "url": "rtsp://cam.lan/main" }))
        .send()
        .await;
    res.assert_problem(500, &problem("camera-chain"));
    assert!(
        res.problem()
            .detail
            .unwrap()
            .starts_with("camera chain failed to start")
    );
    assert!(h.infra.repos.cameras.list(10, 0).await.unwrap().is_empty());
    assert!(
        h.infra
            .repos
            .audit
            .list(None, None, 10, 0)
            .await
            .unwrap()
            .is_empty()
    );
    h.client.assert_conformance();
}

/// The delete committed even though the chain could not be stopped: the
/// failure is reported, and the audit record of the delete survives.
#[tokio::test]
async fn a_chain_that_cannot_stop_still_audits_the_delete() {
    let lifecycle = Arc::new(RecordingLifecycle {
        fail_remove: true,
        ..RecordingLifecycle::default()
    });
    let h = harness(&lifecycle).await;
    let id = h.camera("porch").await;
    h.client
        .delete(&format!("/api/cameras/{id}"))
        .bearer(ADMIN)
        .send()
        .await
        .assert_problem(500, &problem("camera-chain"));
    assert!(h.infra.repos.cameras.get(id).await.unwrap().is_none());
    let audit = h.infra.repos.audit.list(None, None, 10, 0).await.unwrap();
    assert_eq!(audit[0].action, "camera.delete");
    h.client.assert_conformance();
}

/// A URL the ingest cannot run is refused before anything is written.
#[tokio::test]
async fn unsupported_camera_urls_are_refused_before_any_write() {
    let lifecycle = Arc::new(RecordingLifecycle::default());
    let h = harness(&lifecycle).await;
    for (url, detail) in [
        (
            "http://cam.lan/main",
            "camera.url scheme must be rtsp or synthetic",
        ),
        (
            "not a url",
            "invalid camera url: relative URL without a base",
        ),
    ] {
        let res = h
            .client
            .post("/api/cameras")
            .bearer(ADMIN)
            .json(&json!({ "name": "x", "url": url }))
            .send()
            .await;
        res.assert_problem(400, &problem("bad-request"));
        assert_eq!(res.problem().detail.as_deref(), Some(detail));
    }
    assert!(lifecycle.calls().is_empty());
    assert!(h.infra.repos.cameras.list(10, 0).await.unwrap().is_empty());
    h.client.assert_conformance();
}

#[tokio::test]
async fn camera_writes_require_admin_and_reads_a_token() {
    let lifecycle = Arc::new(RecordingLifecycle::default());
    let h = harness(&lifecycle).await;
    let id = h.camera("porch").await;
    let body = json!({ "name": "x", "url": "rtsp://cam.lan/main" });
    h.client
        .post("/api/cameras")
        .bearer(VIEWER)
        .json(&body)
        .send()
        .await
        .assert_status(403);
    h.client
        .delete(&format!("/api/cameras/{id}"))
        .bearer(VIEWER)
        .send()
        .await
        .assert_status(403);
    h.client
        .put(&format!("/api/cameras/{id}/zones"))
        .bearer(VIEWER)
        .json(&json!({ "zones": [] }))
        .send()
        .await
        .assert_status(403);
    h.client.get("/api/cameras").send().await.assert_status(401);
    h.client
        .get("/api/cameras")
        .bearer("forged")
        .send()
        .await
        .assert_status(401);
    assert!(lifecycle.calls().is_empty());
    assert!(h.infra.repos.cameras.get_zones(id).await.unwrap().is_none());
    h.client.assert_conformance();
}

#[tokio::test]
async fn cameras_page_with_the_shared_limit_policy() {
    let lifecycle = Arc::new(RecordingLifecycle::default());
    let h = harness(&lifecycle).await;
    for i in 0..60 {
        h.camera(&format!("cam-{i:02}")).await;
    }
    let list = |query: &'static str| {
        let client = &h.client;
        async move {
            client
                .get(&format!("/api/cameras{query}"))
                .bearer(VIEWER)
                .send()
                .await
                .json::<Vec<Value>>()
        }
    };
    assert_eq!(list("").await.len(), 50, "default limit");
    assert_eq!(list("?limit=10000").await.len(), 60, "clamped, not refused");
    assert!(list("?limit=0").await.is_empty(), "zero is honoured");
    let page = list("?limit=5&offset=55").await;
    assert_eq!(page.len(), 5);
    assert_eq!(page[0]["name"], "cam-55");
    h.client.assert_conformance();
}

#[tokio::test]
async fn live_stream_names_the_hls_playlists() {
    let lifecycle = Arc::new(RecordingLifecycle::default());
    let h = harness(&lifecycle).await;
    let id = h.camera("porch").await;
    let res = h
        .client
        .get(&format!("/api/cameras/{id}/live"))
        .bearer(VIEWER)
        .send()
        .await;
    res.assert_status(200);
    let live: Value = res.json();
    assert_eq!(
        live["master_url"],
        format!("https://nvr.example/streams/{id}/master.m3u8")
    );
    assert_eq!(
        live["playlist_url"],
        format!("https://nvr.example/streams/{id}/playlist.m3u8")
    );
    h.client
        .get(&format!("/api/cameras/{}/live", CameraId::new()))
        .bearer(VIEWER)
        .send()
        .await
        .assert_problem(404, &problem("not-found"));
    h.client.assert_conformance();
}

/// The write persists as the override, rebuilds the running camera after
/// the commit, reports `zones_source: api`, and is audited.
#[tokio::test]
async fn setting_zones_persists_rebuilds_and_audits() {
    let lifecycle = Arc::new(RecordingLifecycle::default());
    let h = harness(&lifecycle).await;
    let id = h.camera("porch").await;
    let res = h
        .client
        .put(&format!("/api/cameras/{id}/zones"))
        .bearer(ADMIN)
        .json(
            &json!({ "zones": [{ "name": "driveway", "polygon": square(), "sensitivity": 0.03 }] }),
        )
        .send()
        .await;
    res.assert_status(200);
    let camera: Value = res.json();
    assert_eq!(camera["zones_source"], "api");
    assert_eq!(camera["zones"][0]["name"], "driveway");
    assert_eq!(camera["zones"][0]["polygon"][0], json!([0.1, 0.1]));

    let stored = h.infra.repos.cameras.get_zones(id).await.unwrap().unwrap();
    assert_eq!(stored[0].name, "driveway");
    assert_eq!(stored[0].polygon.len(), 4);
    assert_eq!(stored[0].sensitivity, Some(0.03));
    assert_eq!(lifecycle.calls(), [format!("zones:{id}")]);
    let audit = h.infra.repos.audit.list(None, None, 10, 0).await.unwrap();
    assert_eq!(audit[0].action, "camera.zones");
    assert_eq!(
        audit[0].resource_id.as_deref(),
        Some(id.to_string().as_str())
    );
    h.client.assert_conformance();
}

/// Without an override a camera reports the config file's zones; clearing
/// the override returns to exactly that. An explicit empty list is an
/// override of its own ("no zones").
#[tokio::test]
async fn config_zones_are_the_fallback_and_clearing_restores_them() {
    let lifecycle = Arc::new(RecordingLifecycle::default());
    let id = CameraId::new();
    let config = ZoneConfig {
        name: "config-porch".into(),
        polygon: vec![[0.0, 0.0], [1.0, 0.0], [1.0, 1.0]],
        sensitivity: None,
        ..ZoneConfig::default()
    };
    let h = Harness::with(Options {
        lifecycle: lifecycle.clone(),
        config_zones: HashMap::from([(id, vec![config])]),
        ..Options::default()
    })
    .await;
    h.infra
        .insert_camera_row(&testkit::camera_row(id, "porch"))
        .await
        .unwrap();
    let path = format!("/api/cameras/{id}/zones");

    let camera: Value = h
        .client
        .get(&format!("/api/cameras/{id}"))
        .bearer(VIEWER)
        .send()
        .await
        .json();
    assert_eq!(camera["zones_source"], "config");
    assert_eq!(camera["zones"][0]["name"], "config-porch");

    let camera: Value = h
        .client
        .put(&path)
        .bearer(ADMIN)
        .json(&json!({ "zones": [] }))
        .send()
        .await
        .json();
    assert_eq!(
        (&camera["zones_source"], &camera["zones"]),
        (&json!("api"), &json!([]))
    );
    assert_eq!(
        h.infra.repos.cameras.get_zones(id).await.unwrap(),
        Some(Vec::new())
    );

    let camera: Value = h.client.delete(&path).bearer(ADMIN).send().await.json();
    assert_eq!(camera["zones_source"], "config");
    assert_eq!(camera["zones"][0]["name"], "config-porch");
    assert!(h.infra.repos.cameras.get_zones(id).await.unwrap().is_none());
    assert_eq!(
        lifecycle.calls(),
        [format!("zones:{id}"), format!("zones:{id}")]
    );
    h.client.assert_conformance();
}

/// The config loader's rules and messages, verbatim, including the
/// empty-mask rule at the 320x180 analysis resolution. A refused write
/// persists nothing and rebuilds nothing.
#[tokio::test]
async fn invalid_zones_are_refused_with_the_config_messages() {
    let lifecycle = Arc::new(RecordingLifecycle::default());
    let h = harness(&lifecycle).await;
    let id = h.camera("porch").await;
    let path = format!("/api/cameras/{id}/zones");
    for (zones, expected) in [
        (
            json!([{ "name": "", "polygon": square() }]),
            "zone name must be non-empty",
        ),
        (
            json!([{ "name": "dup", "polygon": square() }, { "name": "dup", "polygon": square() }]),
            "zone \"dup\": duplicate zone name within the camera",
        ),
        (
            json!([{ "name": "line", "polygon": [[0.0, 0.0], [1.0, 1.0]] }]),
            "zone \"line\": polygon must have at least 3 vertices",
        ),
        (
            json!([{ "name": "off", "polygon": [[0.0, 0.0], [1.5, 0.0], [1.0, 1.0]] }]),
            "zone \"off\": polygon coordinates must be within [0.0, 1.0]",
        ),
        (
            json!([{ "name": "hot", "polygon": square(), "sensitivity": 1.5 }]),
            "zone \"hot\": sensitivity must be in (0.0, 1.0]",
        ),
        (
            json!([{ "name": "sliver", "polygon": [[0.5, 0.5], [0.5005, 0.5], [0.5, 0.5005]] }]),
            "zone \"sliver\": polygon rasterizes to an empty mask at the 320x180 analysis \
             resolution — the zone could never fire",
        ),
    ] {
        let res = h
            .client
            .put(&path)
            .bearer(ADMIN)
            .json(&json!({ "zones": zones }))
            .send()
            .await;
        res.assert_problem(400, &problem("bad-request"));
        assert_eq!(res.problem().detail.as_deref(), Some(expected));
    }
    // A vertex that is not an [x, y] pair is not a zone at all: the body
    // does not match the schema.
    let res = h
        .client
        .put(&path)
        .bearer(ADMIN)
        .json(&json!({ "zones": [{ "name": "t", "polygon": [[0.1, 0.1, 0.3], [0.9, 0.1], [0.5, 0.9]] }] }))
        .send()
        .await;
    assert!(res.status().is_client_error(), "{}", res.status());
    assert!(lifecycle.calls().is_empty());
    assert!(h.infra.repos.cameras.get_zones(id).await.unwrap().is_none());
    h.client.assert_conformance();
}

/// adr/0038: a zone's object filters round-trip; absent filters read back
/// as their defaults; an out-of-range filter is refused with the config
/// loader's message.
#[tokio::test]
async fn zone_object_filters_round_trip_and_are_validated() {
    let lifecycle = Arc::new(RecordingLifecycle::default());
    let h = harness(&lifecycle).await;
    let id = h.camera("porch").await;
    let path = format!("/api/cameras/{id}/zones");
    let res = h
        .client
        .put(&path)
        .bearer(ADMIN)
        .json(&json!({ "zones": [
            { "name": "porch", "polygon": square(), "objects": ["person"],
              "min_area": 0.02, "loitering_seconds": 3.0 },
            { "name": "street", "polygon": square() },
        ] }))
        .send()
        .await;
    res.assert_status(200);
    let camera: Value = res.json();
    let porch = &camera["zones"][0];
    assert_eq!(porch["objects"], json!(["person"]));
    assert!((porch["min_area"].as_f64().unwrap() - 0.02).abs() < 1e-6);
    assert_eq!(porch["loitering_seconds"], json!(3.0));
    let street = &camera["zones"][1];
    assert_eq!(street["objects"], json!([]));
    assert_eq!(street["min_area"], json!(0.0));
    assert_eq!(street["loitering_seconds"], json!(0.0));
    let stored = h.infra.repos.cameras.get_zones(id).await.unwrap().unwrap();
    assert_eq!(stored[0].objects, vec!["person".to_string()]);
    assert!((stored[0].loitering_seconds - 3.0).abs() < f64::EPSILON);

    let res = h
        .client
        .put(&path)
        .bearer(ADMIN)
        .json(&json!({ "zones": [
            { "name": "porch", "polygon": square(), "min_area": 1.5 },
        ] }))
        .send()
        .await;
    res.assert_status(400);
    let body: Value = res.json();
    assert_eq!(
        body["detail"],
        "zone \"porch\": min_area must be in [0.0, 1.0)"
    );
    h.client.assert_conformance();
}

/// adr/0038: masks persist as their own override, rebuild the chain, are
/// audited, fall back to the config file's when cleared, need admin, and
/// are validated with the config loader's messages.
#[tokio::test]
async fn masks_persist_rebuild_audit_and_clear_to_config() {
    let lifecycle = Arc::new(RecordingLifecycle::default());
    let id = CameraId::new();
    let config_mask = MaskConfig {
        name: "config-mask".into(),
        polygon: vec![[0.0, 0.0], [1.0, 0.0], [1.0, 1.0]],
    };
    let h = Harness::with(Options {
        lifecycle: lifecycle.clone(),
        config_masks: HashMap::from([(id, vec![config_mask])]),
        ..Options::default()
    })
    .await;
    h.infra
        .insert_camera_row(&testkit::camera_row(id, "porch"))
        .await
        .unwrap();
    let path = format!("/api/cameras/{id}/masks");

    let camera: Value = h
        .client
        .get(&format!("/api/cameras/{id}"))
        .bearer(VIEWER)
        .send()
        .await
        .json();
    assert_eq!(camera["masks_source"], "config");
    assert_eq!(camera["masks"][0]["name"], "config-mask");

    let res = h
        .client
        .put(&path)
        .bearer(ADMIN)
        .json(&json!({ "masks": [{ "name": "neighbour", "polygon": square() }] }))
        .send()
        .await;
    res.assert_status(200);
    let camera: Value = res.json();
    assert_eq!(camera["masks_source"], "api");
    assert_eq!(camera["masks"][0]["name"], "neighbour");
    assert_eq!(camera["zones_source"], "config", "masks leave zones alone");
    let stored = h.infra.repos.cameras.get_masks(id).await.unwrap().unwrap();
    assert_eq!(stored[0].name, "neighbour");
    let audit = h.infra.repos.audit.list(None, None, 10, 0).await.unwrap();
    assert_eq!(audit[0].action, "camera.masks");

    let res = h
        .client
        .put(&path)
        .bearer(ADMIN)
        .json(&json!({ "masks": [{ "name": "line", "polygon": [[0.1, 0.1], [0.9, 0.9]] }] }))
        .send()
        .await;
    res.assert_status(400);
    let body: Value = res.json();
    assert_eq!(
        body["detail"],
        "mask \"line\": polygon must have at least 3 vertices"
    );

    h.client
        .put(&path)
        .bearer(VIEWER)
        .json(&json!({ "masks": [] }))
        .send()
        .await
        .assert_status(403);

    let res = h.client.delete(&path).bearer(ADMIN).send().await;
    res.assert_status(200);
    let camera: Value = res.json();
    assert_eq!(camera["masks_source"], "config");
    assert_eq!(camera["masks"][0]["name"], "config-mask");
    assert!(h.infra.repos.cameras.get_masks(id).await.unwrap().is_none());
    assert_eq!(
        lifecycle.calls(),
        [format!("zones:{id}"), format!("zones:{id}")]
    );
    h.client
        .delete(&format!("/api/cameras/{}/masks", CameraId::new()))
        .bearer(ADMIN)
        .send()
        .await
        .assert_problem(404, &problem("not-found"));
    h.client.assert_conformance();
}

/// adr/0044: recording settings come from the config file until an admin
/// overrides them; a write is validated like the config loader's, rebuilds
/// the chain, is audited, and clearing it returns the config file's.
#[tokio::test]
async fn recording_settings_override_rebuild_audit_and_clear_to_config() {
    let lifecycle = Arc::new(RecordingLifecycle::default());
    let id = CameraId::new();
    let config = falcon_core::RecordingSettings {
        mode: falcon_core::RecordingMode::Motion,
        continuous_days: 3,
        ..falcon_core::RecordingSettings::default()
    };
    let h = Harness::with(Options {
        lifecycle: lifecycle.clone(),
        config_recording: HashMap::from([(id, config)]),
        ..Options::default()
    })
    .await;
    h.infra
        .insert_camera_row(&testkit::camera_row(id, "porch"))
        .await
        .unwrap();
    let path = format!("/api/cameras/{id}/recording");

    let got: Value = h.client.get(&path).bearer(VIEWER).send().await.json();
    assert_eq!(got["source"], "config");
    assert_eq!(got["settings"]["mode"], "motion");
    assert_eq!(got["settings"]["continuous_days"], 3);
    assert_eq!(got["settings"]["schedule"]["utc_offset"], "+00:00");

    let settings = json!({
        "mode": "events",
        "schedule": {
            "utc_offset": "-05:00",
            "windows": [{ "days": ["monday", "tuesday"], "start": "08:00", "end": "18:30", "mode": "continuous" }],
        },
        "continuous_days": 2,
        "event_days": 60,
        "quota_bytes": 1_000_000_000u64,
        "pre_roll_seconds": 5,
        "post_roll_seconds": 15,
    });
    let res = h
        .client
        .put(&path)
        .bearer(ADMIN)
        .json(&settings)
        .send()
        .await;
    res.assert_status(200);
    let got: Value = res.json();
    assert_eq!(got["source"], "api");
    assert_eq!(got["settings"], settings);
    let stored = h
        .infra
        .repos
        .cameras
        .get_recording(id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.mode, falcon_core::RecordingMode::Events);
    assert_eq!(stored.schedule.windows[0].end.minutes(), 18 * 60 + 30);
    let audit = h.infra.repos.audit.list(None, None, 10, 0).await.unwrap();
    assert_eq!(audit[0].action, "camera.recording");

    // Overlapping windows on Monday, and a time that does not parse.
    let mut overlap = settings.clone();
    overlap["schedule"]["windows"] = json!([
        { "days": ["monday"], "start": "08:00", "end": "12:00", "mode": "continuous" },
        { "days": ["monday"], "start": "11:00", "end": "13:00", "mode": "motion" },
    ]);
    let mut bad_time = settings.clone();
    bad_time["schedule"]["windows"][0]["start"] = json!("25:00");
    for body in [overlap, bad_time] {
        h.client
            .put(&path)
            .bearer(ADMIN)
            .json(&body)
            .send()
            .await
            .assert_problem(400, &problem("bad-request"));
    }
    h.client
        .put(&path)
        .bearer(VIEWER)
        .json(&settings)
        .send()
        .await
        .assert_status(403);

    let res = h.client.delete(&path).bearer(ADMIN).send().await;
    res.assert_status(200);
    let got: Value = res.json();
    assert_eq!(got["source"], "config");
    assert_eq!(got["settings"]["mode"], "motion");
    assert!(
        h.infra
            .repos
            .cameras
            .get_recording(id)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        lifecycle.calls(),
        [format!("recording:{id}"), format!("recording:{id}")]
    );

    // A camera added through the API records continuously, kept forever.
    let runtime = h.camera("runtime").await;
    let got: Value = h
        .client
        .get(&format!("/api/cameras/{runtime}/recording"))
        .bearer(ADMIN)
        .send()
        .await
        .json();
    assert_eq!(got["settings"]["mode"], "continuous");
    assert_eq!(got["settings"]["continuous_days"], 0);
    assert_eq!(got["settings"]["event_days"], 0);

    h.client
        .get(&format!("/api/cameras/{}/recording", CameraId::new()))
        .bearer(ADMIN)
        .send()
        .await
        .assert_problem(404, &problem("not-found"));
    h.client.assert_conformance();
}

#[tokio::test]
async fn zones_of_an_unknown_camera_are_not_found() {
    let lifecycle = Arc::new(RecordingLifecycle::default());
    let h = harness(&lifecycle).await;
    let path = format!("/api/cameras/{}/zones", CameraId::new());
    h.client
        .put(&path)
        .bearer(ADMIN)
        .json(&json!({ "zones": [] }))
        .send()
        .await
        .assert_problem(404, &problem("not-found"));
    h.client
        .delete(&path)
        .bearer(ADMIN)
        .send()
        .await
        .assert_problem(404, &problem("not-found"));
    assert!(lifecycle.calls().is_empty());
    h.client.assert_conformance();
}
