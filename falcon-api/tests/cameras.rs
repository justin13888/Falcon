//! `/api/cameras`: each write commits, then drives the camera's chain
//! through `CameraLifecycle`; a chain that cannot start leaves the camera
//! stored; zones are validated exactly as the loader validates them; the
//! whole configuration, credentials sealed, lives in the database
//! (adr/0046).

#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

mod support;

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use falcon_api::{
    CameraCheck, CameraCheckError, CameraCheckId, CameraCheckResult, CameraCheckStatus,
    CameraCheckTarget, CameraChecker, CameraLifecycle, CameraLifecycleError, CheckedStream,
    PROBLEM_BASE,
};
use falcon_core::CameraId;
use falcon_db::DbError;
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
    async fn camera_changed(&self, camera_id: CameraId) -> Result<(), CameraLifecycleError> {
        self.push(format!("changed:{camera_id}"));
        if self.fail_add {
            return Err(CameraLifecycleError("synthetic start failure".into()));
        }
        Ok(())
    }
    async fn camera_removed(&self, camera_id: CameraId) -> Result<(), CameraLifecycleError> {
        self.push(format!("removed:{camera_id}"));
        if self.fail_remove {
            return Err(CameraLifecycleError("synthetic stop failure".into()));
        }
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
            format!("changed:{id}"),
            format!("changed:{id}"),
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

/// A chain that cannot start does not fail the write: the camera stays
/// stored and audited, and the reconciler retries it when it next changes
/// (adr/0046).
#[tokio::test]
async fn a_chain_that_cannot_start_leaves_the_camera_stored() {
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
    res.assert_status(201);
    assert_eq!(h.infra.repos.cameras.list(10, 0).await.unwrap().len(), 1);
    let audit = h.infra.repos.audit.list(None, None, 10, 0).await.unwrap();
    assert_eq!(audit[0].action, "camera.create");
    h.client.assert_conformance();
}

/// The delete committed even though the chain could not be stopped: the
/// delete answers, and its audit record survives.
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
        .assert_status(204);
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
    let live = |query: &'static str| {
        let request = h.client.get(&format!("/api/cameras/{id}/live{query}"));
        async move { request.bearer(VIEWER).send().await }
    };
    let assert_serves = |res: &kynos::test::TestResponse, stream: &str| {
        res.assert_status(200);
        let live: Value = res.json();
        assert_eq!(live["stream"], stream);
        for (field, file) in [("master_url", "master"), ("playlist_url", "playlist")] {
            assert_eq!(
                live[field],
                format!(
                    "https://nvr.example/streams/{id}/live/{stream}/{file}.m3u8?token={}",
                    live["token"].as_str().unwrap()
                )
            );
        }
    };
    // Without a substream the main stream is all there is.
    assert_serves(&live("").await, "main");
    assert_serves(&live("?stream=main").await, "main");
    live("?stream=sub")
        .await
        .assert_problem(404, &problem("not-found"));

    h.client
        .patch(&format!("/api/cameras/{id}"))
        .bearer(ADMIN)
        .json(&json!({ "settings": { "substream_url": "rtsp://10.0.0.5/sub" } }))
        .send()
        .await
        .assert_status(200);
    assert_serves(&live("").await, "sub");
    assert_serves(&live("?stream=sub").await, "sub");
    assert_serves(&live("?stream=main").await, "main");
    h.client
        .get(&format!("/api/cameras/{}/live", CameraId::new()))
        .bearer(VIEWER)
        .send()
        .await
        .assert_problem(404, &problem("not-found"));
    h.client.assert_conformance();
}

/// The write persists, rebuilds the running camera after the commit, and
/// is audited.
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
    assert_eq!(camera["zones"][0]["name"], "driveway");
    assert_eq!(camera["zones"][0]["polygon"][0], json!([0.1, 0.1]));

    let stored = h.infra.repos.cameras.get_zones(id).await.unwrap().unwrap();
    assert_eq!(stored[0].name, "driveway");
    assert_eq!(stored[0].polygon.len(), 4);
    assert_eq!(stored[0].sensitivity, Some(0.03));
    assert_eq!(lifecycle.calls(), [format!("changed:{id}")]);
    let audit = h.infra.repos.audit.list(None, None, 10, 0).await.unwrap();
    assert_eq!(audit[0].action, "camera.zones");
    assert_eq!(
        audit[0].resource_id.as_deref(),
        Some(id.to_string().as_str())
    );
    h.client.assert_conformance();
}

/// Clearing a camera's zones and setting an empty list are the same
/// thing: no zones, stored as NULL (adr/0047).
#[tokio::test]
async fn clearing_zones_leaves_none() {
    let lifecycle = Arc::new(RecordingLifecycle::default());
    let h = harness(&lifecycle).await;
    let id = h.camera("porch").await;
    let path = format!("/api/cameras/{id}/zones");
    let camera: Value = h
        .client
        .put(&path)
        .bearer(ADMIN)
        .json(&json!({ "zones": [{ "name": "porch", "polygon": square() }] }))
        .send()
        .await
        .json();
    assert_eq!(camera["zones"][0]["name"], "porch");

    let camera: Value = h.client.delete(&path).bearer(ADMIN).send().await.json();
    assert_eq!(camera["zones"], json!([]));
    assert!(h.infra.repos.cameras.get_zones(id).await.unwrap().is_none());

    let camera: Value = h
        .client
        .put(&path)
        .bearer(ADMIN)
        .json(&json!({ "zones": [] }))
        .send()
        .await
        .json();
    assert_eq!(camera["zones"], json!([]));
    assert!(h.infra.repos.cameras.get_zones(id).await.unwrap().is_none());
    assert_eq!(lifecycle.calls().len(), 3);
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

/// adr/0047: a zone's object filters round-trip; absent filters read back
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

/// adr/0047: masks persist, rebuild the chain, are audited, clear to none,
/// need admin, and are validated with the loader's messages.
#[tokio::test]
async fn masks_persist_rebuild_audit_and_clear() {
    let lifecycle = Arc::new(RecordingLifecycle::default());
    let h = harness(&lifecycle).await;
    let id = h.camera("porch").await;
    let path = format!("/api/cameras/{id}/masks");

    let res = h
        .client
        .put(&path)
        .bearer(ADMIN)
        .json(&json!({ "masks": [{ "name": "neighbour", "polygon": square() }] }))
        .send()
        .await;
    res.assert_status(200);
    let camera: Value = res.json();
    assert_eq!(camera["masks"][0]["name"], "neighbour");
    assert_eq!(camera["zones"], json!([]), "masks leave zones alone");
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
    assert_eq!(camera["masks"], json!([]));
    assert!(h.infra.repos.cameras.get_masks(id).await.unwrap().is_none());
    assert_eq!(
        lifecycle.calls(),
        [format!("changed:{id}"), format!("changed:{id}")]
    );
    h.client
        .delete(&format!("/api/cameras/{}/masks", CameraId::new()))
        .bearer(ADMIN)
        .send()
        .await
        .assert_problem(404, &problem("not-found"));
    h.client.assert_conformance();
}

/// adr/0066, adr/0046: a camera's recording settings live on its row; a
/// camera without any records continuously and keeps footage forever. A
/// write is validated like the import's, bumps the camera's revision,
/// drives the reconciler, is audited, and clearing it returns the default.
#[tokio::test]
async fn recording_settings_store_rebuild_audit_and_clear_to_the_default() {
    let lifecycle = Arc::new(RecordingLifecycle::default());
    let h = harness(&lifecycle).await;
    let id = CameraId::new();
    h.infra
        .insert_camera_row(&testkit::camera_row(id, "porch"))
        .await
        .unwrap();
    let path = format!("/api/cameras/{id}/recording");
    let revision = |h: &Harness| {
        let repos = h.infra.repos.clone();
        async move {
            repos
                .cameras
                .get_record(id)
                .await
                .unwrap()
                .unwrap()
                .config_revision
        }
    };
    let before = revision(&h).await;

    let got: Value = h.client.get(&path).bearer(VIEWER).send().await.json();
    assert_eq!(got["stored"], false);
    assert_eq!(got["settings"]["mode"], "continuous");
    assert_eq!(got["settings"]["continuous_days"], 0);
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
    assert_eq!(got["stored"], true);
    assert_eq!(got["settings"], settings);
    assert!(
        revision(&h).await > before,
        "a recording write bumps the revision"
    );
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
    assert_eq!(got["stored"], false);
    assert_eq!(got["settings"]["mode"], "continuous");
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
        [format!("changed:{id}"), format!("changed:{id}")]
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

/// adr/0046: a camera's settings and credentials are written through the
/// API; the password is sealed under the master key, never stored or
/// answered in clear.
#[tokio::test]
async fn settings_and_credentials_are_stored_and_the_password_is_sealed() {
    let lifecycle = Arc::new(RecordingLifecycle::default());
    let h = harness(&lifecycle).await;
    let res = h
        .client
        .post("/api/cameras")
        .bearer(ADMIN)
        .json(&json!({
            "name": "gate",
            "url": "rtsp://cam.lan/main",
            "transport": "udp",
            "settings": {
                "substream_url": "rtsp://cam.lan/sub",
                "segment_duration_seconds": 4.0,
                "llhls": true,
            },
            "credentials": { "username": "viewer", "password": "hunter2-secret" },
        }))
        .send()
        .await;
    res.assert_status(201);
    let camera: Value = res.json();
    assert!(
        !camera.to_string().contains("hunter2-secret"),
        "the password is never answered"
    );
    assert_eq!(camera["has_credentials"], true);
    assert_eq!(camera["transport"], "udp");
    assert_eq!(camera["settings"]["substream_url"], "rtsp://cam.lan/sub");
    assert_eq!(camera["settings"]["segment_duration_seconds"], 4.0);
    assert_eq!(
        camera["settings"]["part_duration_seconds"], 0.5,
        "a default"
    );
    let id: CameraId = camera["id"].as_str().unwrap().parse().unwrap();

    let record = h.infra.repos.cameras.get_record(id).await.unwrap().unwrap();
    assert!(record.settings.llhls);
    let sealed = record.credentials_sealed.unwrap();
    assert!(
        !sealed.windows(14).any(|w| w == b"hunter2-secret"),
        "the password is not stored in clear"
    );
    let opened = h.credentials.open(id, &sealed).await.unwrap();
    assert_eq!(opened.username, "viewer");
    assert_eq!(opened.password.expose(), "hunter2-secret");

    // A settings patch keeps what it does not name; clearing credentials
    // removes them.
    let camera: Value = h
        .client
        .patch(&format!("/api/cameras/{id}"))
        .bearer(ADMIN)
        .json(
            &json!({ "settings": { "segment_duration_seconds": 6.0 }, "clear_credentials": true }),
        )
        .send()
        .await
        .json();
    assert_eq!(camera["settings"]["segment_duration_seconds"], 6.0);
    assert_eq!(camera["settings"]["substream_url"], "rtsp://cam.lan/sub");
    assert_eq!(camera["has_credentials"], false);
    let record = h.infra.repos.cameras.get_record(id).await.unwrap().unwrap();
    assert!(record.credentials_sealed.is_none());
    assert_eq!(record.config_revision, 2);
    assert_eq!(
        lifecycle.calls(),
        [format!("changed:{id}"), format!("changed:{id}")]
    );
    h.client.assert_conformance();
}

/// A key vault that, the first time the key is read, writes a camera's
/// zones behind the API's back: a concurrent `PUT zones` landing between a
/// `PATCH`'s read of the camera and its write.
struct InterleavingVault {
    zones_write: Mutex<Option<(Arc<dyn falcon_db::CameraRepo>, CameraId)>>,
}

#[async_trait]
impl falcon_storage::KeyVault for InterleavingVault {
    async fn current_key(
        &self,
    ) -> Result<falcon_storage::SecretKey, falcon_storage::EncryptionError> {
        let pending = self.zones_write.lock().unwrap().take();
        if let Some((cameras, id)) = pending {
            let zone = falcon_core::ZoneConfig {
                name: "drive".into(),
                polygon: vec![[0.1, 0.1], [0.9, 0.1], [0.9, 0.9]],
                ..falcon_core::ZoneConfig::default()
            };
            cameras.set_zones(id, Some(vec![zone])).await.unwrap();
        }
        falcon_storage::SecretKey::from_slice(&[7; 32])
    }
}

/// A `PATCH` never silently undoes a configuration write that lands
/// between its read and its write: it applies itself again to what that
/// write left, so both changes stand.
#[tokio::test]
async fn a_patch_keeps_a_zones_write_that_lands_while_it_runs() {
    let lifecycle = Arc::new(RecordingLifecycle::default());
    let vault = Arc::new(InterleavingVault {
        zones_write: Mutex::new(None),
    });
    let h = Harness::with(Options {
        lifecycle: lifecycle.clone(),
        key_vault: Some(vault.clone()),
        ..Options::default()
    })
    .await;
    let id = h.camera("gate").await;
    *vault.zones_write.lock().unwrap() = Some((h.infra.repos.cameras.clone(), id));

    let camera: Value = h
        .client
        .patch(&format!("/api/cameras/{id}"))
        .bearer(ADMIN)
        .json(&json!({ "name": "front gate",
                       "credentials": { "username": "u", "password": "p" } }))
        .send()
        .await
        .json();
    assert_eq!(camera["name"], "front gate");
    assert_eq!(camera["has_credentials"], true);

    let record = h.infra.repos.cameras.get_record(id).await.unwrap().unwrap();
    assert_eq!(record.camera.name, "front gate");
    assert!(record.credentials_sealed.is_some());
    assert_eq!(
        record.zones.len(),
        1,
        "the zones written while the patch ran survive it"
    );
    h.client.assert_conformance();
}

/// The camera store, except that a concurrent `PUT zones` lands before
/// every `update_record`: each write the API makes names a revision that
/// has just moved on, so every attempt loses the race.
struct AlwaysRacedCameras {
    inner: Arc<dyn falcon_db::CameraRepo>,
    attempts: Arc<AtomicU32>,
}

#[async_trait]
impl falcon_db::CameraRepo for AlwaysRacedCameras {
    async fn create_record(&self, record: &falcon_db::CameraRecord) -> Result<(), DbError> {
        self.inner.create_record(record).await
    }
    async fn update_record(&self, record: &falcon_db::CameraRecord) -> Result<i64, DbError> {
        self.attempts.fetch_add(1, Ordering::SeqCst);
        let zone = falcon_core::ZoneConfig {
            name: "drive".into(),
            polygon: vec![[0.1, 0.1], [0.9, 0.1], [0.9, 0.9]],
            ..falcon_core::ZoneConfig::default()
        };
        self.inner
            .set_zones(record.camera.id, Some(vec![zone]))
            .await?;
        self.inner.update_record(record).await
    }
    async fn get_record(&self, id: CameraId) -> Result<Option<falcon_db::CameraRecord>, DbError> {
        self.inner.get_record(id).await
    }
    async fn config_revisions(&self) -> Result<Vec<(CameraId, i64)>, DbError> {
        self.inner.config_revisions().await
    }
    async fn create(&self, camera: &falcon_db::Camera) -> Result<(), DbError> {
        self.inner.create(camera).await
    }
    async fn update(&self, camera: &falcon_db::Camera) -> Result<(), DbError> {
        self.inner.update(camera).await
    }
    async fn delete(&self, id: CameraId) -> Result<(), DbError> {
        self.inner.delete(id).await
    }
    async fn get(&self, id: CameraId) -> Result<Option<falcon_db::Camera>, DbError> {
        self.inner.get(id).await
    }
    async fn list(&self, limit: u32, offset: u32) -> Result<Vec<falcon_db::Camera>, DbError> {
        self.inner.list(limit, offset).await
    }
    async fn set_state(
        &self,
        id: CameraId,
        state: falcon_core::CameraState,
        detail: Option<String>,
    ) -> Result<bool, DbError> {
        self.inner.set_state(id, state, detail).await
    }
    async fn get_zones(
        &self,
        id: CameraId,
    ) -> Result<Option<Vec<falcon_core::ZoneConfig>>, DbError> {
        self.inner.get_zones(id).await
    }
    async fn set_zones(
        &self,
        id: CameraId,
        zones: Option<Vec<falcon_core::ZoneConfig>>,
    ) -> Result<(), DbError> {
        self.inner.set_zones(id, zones).await
    }
    async fn get_masks(
        &self,
        id: CameraId,
    ) -> Result<Option<Vec<falcon_core::MaskConfig>>, DbError> {
        self.inner.get_masks(id).await
    }
    async fn set_masks(
        &self,
        id: CameraId,
        masks: Option<Vec<falcon_core::MaskConfig>>,
    ) -> Result<(), DbError> {
        self.inner.set_masks(id, masks).await
    }
    async fn get_recording(
        &self,
        id: CameraId,
    ) -> Result<Option<falcon_core::RecordingSettings>, DbError> {
        self.inner.get_recording(id).await
    }
    async fn set_recording(
        &self,
        id: CameraId,
        settings: Option<falcon_core::RecordingSettings>,
    ) -> Result<(), DbError> {
        self.inner.set_recording(id, settings).await
    }
}

/// A `PATCH` that loses the revision race on every attempt gives up after
/// its last one with a 409: nothing of it is written, audited or applied,
/// the configuration writes that beat it stand, and the answer does not
/// echo the credentials it was sent.
#[tokio::test]
async fn a_patch_that_loses_every_revision_race_is_a_conflict() {
    let lifecycle = Arc::new(RecordingLifecycle::default());
    let attempts = Arc::new(AtomicU32::new(0));
    let counted = attempts.clone();
    let h = Harness::with(Options {
        lifecycle: lifecycle.clone(),
        cameras: Some(Box::new(move |inner| {
            Arc::new(AlwaysRacedCameras {
                inner,
                attempts: counted,
            })
        })),
        ..Options::default()
    })
    .await;
    let id = h.camera("gate").await;
    let before = h.infra.repos.cameras.get_record(id).await.unwrap().unwrap();

    let res = h
        .client
        .patch(&format!("/api/cameras/{id}"))
        .bearer(ADMIN)
        .json(&json!({ "name": "front gate",
                       "url": "rtsp://cam.lan/moved",
                       "credentials": { "username": "racer", "password": "hunter2-secret" } }))
        .send()
        .await;
    res.assert_problem(409, &problem("conflict"));
    let body = res.text();
    assert!(
        !body.contains("hunter2-secret") && !body.contains("racer"),
        "the conflict echoes no credentials: {body}"
    );
    assert_eq!(
        attempts.load(Ordering::SeqCst),
        3,
        "the patch re-applies itself until its attempts run out"
    );

    let after = h.infra.repos.cameras.get_record(id).await.unwrap().unwrap();
    assert_eq!(
        after.camera.name, before.camera.name,
        "the name is unchanged"
    );
    assert_eq!(after.camera.url, before.camera.url, "the URL is unchanged");
    assert_eq!(after.credentials_sealed, None, "no credentials are stored");
    assert_eq!(after.zones.len(), 1, "the writes that won stand");
    assert_eq!(
        after.config_revision,
        before.config_revision + 3,
        "only the three racing writes moved the revision"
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
    assert!(
        !actions.iter().any(|a| a == "camera.update"),
        "a refused patch is not audited: {actions:?}"
    );
    assert!(
        lifecycle.calls().is_empty(),
        "a refused patch is not applied"
    );
    h.client.assert_conformance();
}

/// Credentials never ride in a URL, settings are checked with the
/// camera's own rules, and nothing is written when either is refused.
#[tokio::test]
async fn bad_settings_and_credentials_in_urls_are_refused() {
    let lifecycle = Arc::new(RecordingLifecycle::default());
    let h = harness(&lifecycle).await;
    for (body, detail) in [
        (
            json!({ "name": "x", "url": "rtsp://admin:pw@cam.lan/main" }),
            "camera.url must not carry credentials; send them as `credentials`",
        ),
        (
            json!({ "name": "x", "url": "rtsp://cam.lan/main",
                    "settings": { "substream_url": "rtsp://admin:pw@cam.lan/sub" } }),
            "settings.substream_url must not carry credentials; send them as `credentials`",
        ),
        (
            json!({ "name": "x", "url": "rtsp://cam.lan/main", "transport": "http" }),
            "camera.transport must be tcp or udp",
        ),
    ] {
        let res = h
            .client
            .post("/api/cameras")
            .bearer(ADMIN)
            .json(&body)
            .send()
            .await;
        res.assert_problem(400, &problem("bad-request"));
        assert_eq!(res.problem().detail.as_deref(), Some(detail));
    }
    h.client
        .post("/api/cameras")
        .bearer(ADMIN)
        .json(&json!({ "name": "x", "url": "rtsp://cam.lan/main",
                       "settings": { "segment_duration_seconds": 600.0 } }))
        .send()
        .await
        .assert_problem(400, &problem("bad-request"));
    assert!(lifecycle.calls().is_empty());
    assert!(h.infra.repos.cameras.list(10, 0).await.unwrap().is_empty());
    h.client.assert_conformance();
}

/// Without a readable master key, credentials cannot be sealed, so a write
/// carrying them is refused and nothing is stored; anonymous cameras still
/// work.
#[tokio::test]
async fn credentials_need_the_master_key() {
    let lifecycle = Arc::new(RecordingLifecycle::default());
    let h = Harness::with(Options {
        lifecycle: lifecycle.clone(),
        master_key: None,
        ..Options::default()
    })
    .await;
    h.client
        .post("/api/cameras")
        .bearer(ADMIN)
        .json(&json!({ "name": "x", "url": "rtsp://cam.lan/main",
                       "credentials": { "username": "u", "password": "p" } }))
        .send()
        .await
        .assert_problem(503, &problem("unavailable"));
    assert!(h.infra.repos.cameras.list(10, 0).await.unwrap().is_empty());
    h.client
        .post("/api/cameras")
        .bearer(ADMIN)
        .json(&json!({ "name": "x", "url": "rtsp://cam.lan/main" }))
        .send()
        .await
        .assert_status(201);
    h.client.assert_conformance();
}

/// Issue 104: a row stored before credentials moved to the sealed field
/// (migration 0016) may hold them in a URL. No answer ever carries them:
/// every stored URL is answered with its userinfo stripped, even one that
/// no longer parses.
#[tokio::test]
async fn credentials_stored_in_a_url_are_never_answered() {
    const STORED_ONVIF: &str = "http://admin:hunter2@cam.lan/onvif/device_service";
    const ANSWERED_ONVIF: &str = "http://cam.lan/onvif/device_service";
    let lifecycle = Arc::new(RecordingLifecycle::default());
    let h = harness(&lifecycle).await;
    // (name, stored url, stored substream, answered url, answered substream)
    let cases = [
        (
            "both",
            "rtsp://admin:hunter2@cam.lan/main",
            Some("rtsp://admin:hunter2@cam.lan/sub"),
            "rtsp://cam.lan/main",
            Some("rtsp://cam.lan/sub"),
        ),
        (
            "user-only",
            "rtsp://hunter2@cam.lan/main",
            None,
            "rtsp://cam.lan/main",
            None,
        ),
        (
            "unparsable",
            "rtsp://admin:hunter2@cam.lan:99999/main",
            None,
            "rtsp://cam.lan:99999/main",
            None,
        ),
    ];
    let mut ids = Vec::new();
    for (name, url, substream, _, _) in cases {
        let mut cfg = testkit::synthetic_camera_config(CameraId::new());
        cfg.name = name.to_owned();
        cfg.substream_url = substream.map(|s| url::Url::parse(s).unwrap());
        // The ONVIF URL rides along on every case; `onvif_events` stays off.
        cfg.onvif_url = Some(url::Url::parse(STORED_ONVIF).unwrap());
        let mut record = testkit::camera_record(&cfg);
        record.camera.url = url.to_owned();
        h.infra.repos.cameras.create_record(&record).await.unwrap();
        ids.push(cfg.id);
    }

    let res = h.client.get("/api/cameras").bearer(VIEWER).send().await;
    res.assert_status(200);
    let list: Value = res.json();
    assert!(
        !list.to_string().contains("hunter2"),
        "the list answers no stored credentials: {list}"
    );
    for ((_, _, _, url, substream), id) in cases.into_iter().zip(ids) {
        let res = h
            .client
            .get(&format!("/api/cameras/{id}"))
            .bearer(VIEWER)
            .send()
            .await;
        res.assert_status(200);
        let camera: Value = res.json();
        assert!(
            !camera.to_string().contains("hunter2"),
            "a camera answers no stored credentials: {camera}"
        );
        assert_eq!(camera["url"], url);
        assert_eq!(camera["settings"]["substream_url"], json!(substream));
        assert_eq!(camera["settings"]["onvif_url"], ANSWERED_ONVIF);
    }
    h.client.assert_conformance();
}

/// Issue 104's recovery: a camera stored with credentials in its URL is
/// fixed by the existing `PATCH`, the URL without them and the credentials
/// sealed. A `PATCH` that leaves the URL alone is refused without echoing
/// it, and no answer on the way carries the credentials.
#[tokio::test]
async fn a_camera_with_credentials_in_its_url_is_fixed_by_a_patch() {
    let lifecycle = Arc::new(RecordingLifecycle::default());
    let h = harness(&lifecycle).await;
    let cfg = testkit::synthetic_camera_config(CameraId::new());
    let mut record = testkit::camera_record(&cfg);
    record.camera.url = "rtsp://admin:hunter2@cam.lan/main".into();
    h.infra.repos.cameras.create_record(&record).await.unwrap();
    let id = cfg.id;
    let revision = h
        .infra
        .repos
        .cameras
        .get_record(id)
        .await
        .unwrap()
        .unwrap()
        .config_revision;

    let res = h
        .client
        .patch(&format!("/api/cameras/{id}"))
        .bearer(ADMIN)
        .json(&json!({ "name": "porch" }))
        .send()
        .await;
    res.assert_problem(400, &problem("bad-request"));
    let detail = res.problem().detail.unwrap();
    assert_eq!(
        detail,
        "camera.url must not carry credentials; send them as `credentials`"
    );
    assert!(!detail.contains("hunter2"));
    let stored = h.infra.repos.cameras.get_record(id).await.unwrap().unwrap();
    assert_eq!(stored.config_revision, revision, "unwritten");
    assert_eq!(stored.camera.url, record.camera.url);
    assert!(lifecycle.calls().is_empty());

    let res = h
        .client
        .patch(&format!("/api/cameras/{id}"))
        .bearer(ADMIN)
        .json(&json!({ "url": "rtsp://cam.lan/main",
                       "credentials": { "username": "admin", "password": "hunter2" } }))
        .send()
        .await;
    res.assert_status(200);
    let camera: Value = res.json();
    assert!(!camera.to_string().contains("hunter2"), "{camera}");
    assert_eq!(camera["url"], "rtsp://cam.lan/main");
    assert_eq!(camera["has_credentials"], true);
    assert_eq!(lifecycle.calls(), [format!("changed:{id}")]);

    let stored = h.infra.repos.cameras.get_record(id).await.unwrap().unwrap();
    assert_eq!(stored.camera.url, "rtsp://cam.lan/main");
    let opened = h
        .credentials
        .open(id, &stored.credentials_sealed.unwrap())
        .await
        .unwrap();
    assert_eq!(opened.username, "admin");
    assert_eq!(opened.password.expose(), "hunter2");

    let res = h.client.get("/api/cameras").bearer(VIEWER).send().await;
    res.assert_status(200);
    assert!(!res.json::<Value>().to_string().contains("hunter2"));
    h.client.assert_conformance();
}

/// Records what it was asked to check, and answers as told.
struct FakeChecker {
    asked: Mutex<Vec<String>>,
    answer: Result<CameraCheck, CameraCheckError>,
}

#[async_trait]
impl CameraChecker for FakeChecker {
    async fn check(&self, target: CameraCheckTarget) -> Result<CameraCheck, CameraCheckError> {
        let (user, password) = target.credentials.unwrap();
        self.asked.lock().unwrap().push(format!(
            "{} {:?} {:?} {:?} {user}:{}",
            target.url,
            target.substream_url.map(String::from),
            target.onvif_url.map(String::from),
            target.transport,
            password.expose(),
        ));
        self.answer.clone()
    }
}

fn failed_check() -> CameraCheck {
    let unreachable = CheckedStream {
        reachable: false,
        codec: None,
        width: None,
        height: None,
        framerate: None,
        keyframe_interval_seconds: None,
    };
    CameraCheck {
        verdict: CameraCheckStatus::Fail,
        checks: vec![CameraCheckResult {
            id: CameraCheckId::RtspMain,
            status: CameraCheckStatus::Fail,
            codes: vec!["rtsp_main_failed".into()],
            detail: Some("connection refused".into()),
        }],
        main: unreachable,
        substream: None,
    }
}

async fn checking(answer: Result<CameraCheck, CameraCheckError>) -> (Harness, Arc<FakeChecker>) {
    let checker = Arc::new(FakeChecker {
        asked: Mutex::default(),
        answer,
    });
    let h = Harness::with(Options {
        camera_checker: checker.clone(),
        ..Options::default()
    })
    .await;
    (h, checker)
}

fn check_body() -> Value {
    json!({
        "url": "rtsp://cam.lan/main",
        "substream_url": "rtsp://cam.lan/sub",
        "onvif_url": "",
        "credentials": { "username": "admin", "password": "s3cret" },
    })
}

/// A camera that fails its checks is an answer. The check is audited, and
/// stores no camera.
#[tokio::test]
async fn a_camera_check_answers_with_every_check_and_stores_nothing() {
    let (h, checker) = checking(Ok(failed_check())).await;
    let res = h
        .client
        .post("/api/camera-checks")
        .bearer(ADMIN)
        .json(&check_body())
        .send()
        .await;
    res.assert_status(200);
    let check: Value = res.json();
    assert_eq!(check["verdict"], "fail");
    assert_eq!(check["checks"][0]["id"], "rtsp_main");
    assert_eq!(check["main"]["reachable"], false);
    assert_eq!(
        *checker.asked.lock().unwrap(),
        [r#"rtsp://cam.lan/main Some("rtsp://cam.lan/sub") None Tcp admin:s3cret"#]
    );
    let cameras = h.infra.repos.cameras.list(10, 0).await.unwrap();
    assert!(cameras.is_empty());
    let audit = h.infra.repos.audit.list(None, None, 10, 0).await.unwrap();
    assert_eq!(audit[0].action, "camera.check");
    assert!(!format!("{audit:?}").contains("s3cret"));
    h.client.assert_conformance();
}

/// The check makes the server open connections, so only an admin may ask,
/// and only for what a camera is reached by.
#[tokio::test]
async fn camera_checks_are_refused_before_anything_is_opened() {
    let (h, checker) = checking(Ok(failed_check())).await;
    for token in [VIEWER, support::OPERATOR] {
        h.client
            .post("/api/camera-checks")
            .bearer(token)
            .json(&check_body())
            .send()
            .await
            .assert_status(403);
    }
    for (field, value) in [
        ("url", "synthetic://cam/stream"),
        ("url", "http://cam.lan/main"),
        ("url", "rtsp://admin:s3cret@cam.lan/main"),
        ("substream_url", "file:///etc/passwd"),
        ("substream_url", "rtsp://admin:s3cret@cam.lan/sub"),
        ("onvif_url", "ftp://cam.lan/onvif"),
        ("onvif_url", "not a url"),
        ("transport", "sctp"),
    ] {
        let mut body = check_body();
        body[field] = value.into();
        h.client
            .post("/api/camera-checks")
            .bearer(ADMIN)
            .json(&body)
            .send()
            .await
            .assert_problem(400, &problem("bad-request"));
    }
    assert!(checker.asked.lock().unwrap().is_empty());
    h.client.assert_conformance();
}

#[tokio::test]
async fn a_camera_check_that_cannot_run_says_why() {
    for (error, status, kind) in [
        (CameraCheckError::Busy, 409, "conflict"),
        (CameraCheckError::TimedOut, 503, "unavailable"),
        (CameraCheckError::Unavailable, 503, "unavailable"),
        (
            CameraCheckError::Failed("/tmp is full".into()),
            500,
            "internal",
        ),
    ] {
        let (h, _) = checking(Err(error)).await;
        let res = h
            .client
            .post("/api/camera-checks")
            .bearer(ADMIN)
            .json(&check_body())
            .send()
            .await;
        assert!(!res.text().contains("/tmp"));
        res.assert_problem(status, &problem(kind));
        h.client.assert_conformance();
    }
}

/// A name in use is a 409 that says so, on add and on rename, and nothing
/// is stored or applied. A camera may be renamed to the name it has, a name
/// that differs in case is another name, and a removed camera's is free.
#[tokio::test]
async fn a_name_in_use_is_refused_on_add_and_rename() {
    let lifecycle = Arc::new(RecordingLifecycle::default());
    let h = harness(&lifecycle).await;
    let porch = h.camera("porch").await;
    let gate = h.camera("gate").await;
    let add = async |name: &str| {
        h.client
            .post("/api/cameras")
            .bearer(ADMIN)
            .json(&json!({ "name": name, "url": "rtsp://cam.lan/main" }))
            .send()
            .await
    };
    let rename = async |name: &str| {
        h.client
            .patch(&format!("/api/cameras/{gate}"))
            .bearer(ADMIN)
            .json(&json!({ "name": name }))
            .send()
            .await
    };

    for res in [add("porch").await, rename("porch").await] {
        res.assert_problem(409, &problem("conflict"));
        assert_eq!(
            res.json::<Value>()["detail"],
            "another camera is named \"porch\"; choose another name"
        );
    }
    assert!(lifecycle.calls().is_empty(), "{:?}", lifecycle.calls());
    let stored = h.infra.repos.cameras.list(10, 0).await.unwrap();
    let names: Vec<_> = stored.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["gate", "porch"]);

    rename("gate").await.assert_status(200);
    add("Porch").await.assert_status(201);
    h.client
        .delete(&format!("/api/cameras/{porch}"))
        .bearer(ADMIN)
        .send()
        .await
        .assert_status(204);
    rename("porch").await.assert_status(200);
    h.client.assert_conformance();
}
