//! The caller, the build, discovery, camera and storage health, health
//! history and the audit log.

#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

mod support;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use falcon_api::{
    DiscoveredDeviceInfo, DiscoveryBackend, DiscoveryError, PROBLEM_BASE, StorageDisks,
};
use falcon_core::{
    BuildInfo, CameraId, ClockTime, EventId, HoldId, RecordingMode, RecordingSchedule,
    RecordingSettings, ScheduleWindow, Weekday,
};
use falcon_db::{
    Chunk, ChunkState, ChunkTier, DbError, Hold, MockCameraRepo, Role, SystemEventRow,
    SystemEventSeverity,
};
use falcon_storage::DiskMonitor;
use jiff::{SignedDuration, Timestamp};
use serde_json::Value;
use support::{ADMIN, Harness, OPERATOR, Options, VIEWER};

#[tokio::test]
async fn me_is_the_verified_caller() {
    let h = Harness::new().await;
    let res = h.client.get("/api/me").bearer(ADMIN).send().await;
    res.assert_status(200);
    let me: Value = res.json();
    assert_eq!(me["id"], h.admin_id.unwrap().to_string());
    assert_eq!(me["username"], "alice");
    assert_eq!(me["role"], "admin");
    assert_eq!(
        me["permissions"],
        serde_json::json!(["view", "operate", "admin"])
    );
    assert_eq!(me["all_cameras"], true);
    assert_eq!(me["credential"], "session");
    h.client.get("/api/me").send().await.assert_status(401);
    h.client.assert_conformance();
}

/// AGPL section 13: the source offer must not demand credentials.
#[tokio::test]
async fn version_is_unauthenticated_and_names_the_source() {
    let h = Harness::new().await;
    let res = h.client.get("/version").send().await;
    res.assert_status(200);
    let body: Value = res.json();
    let build = BuildInfo::current();
    assert_eq!(body["version"], build.version);
    assert_eq!(body["license"], "AGPL-3.0-only");
    assert_eq!(body["source_url"], build.source_url);
    h.client.assert_conformance();
}

/// Records the listening window it was asked for.
#[derive(Default)]
struct FakeDiscovery {
    windows: Mutex<Vec<Duration>>,
}

#[async_trait]
impl DiscoveryBackend for FakeDiscovery {
    async fn discover(
        &self,
        timeout: Duration,
    ) -> Result<Vec<DiscoveredDeviceInfo>, DiscoveryError> {
        self.windows.lock().unwrap().push(timeout);
        Ok(vec![DiscoveredDeviceInfo {
            endpoint_reference: Some("urn:uuid:cam-1".into()),
            address: "192.0.2.10".into(),
            device_url: Some("http://192.0.2.10/onvif/device_service".into()),
            scopes: vec!["onvif://www.onvif.org/name/Porch".into()],
        }])
    }
}

/// Discovery makes the server multicast on the operator's network, so it
/// is admin-only; its window defaults to 4 s and is clamped to 1..=30.
#[tokio::test]
async fn discovery_is_admin_only_and_clamps_its_window() {
    let backend = Arc::new(FakeDiscovery::default());
    let h = Harness::with(Options {
        discovery: backend.clone(),
        ..Options::default()
    })
    .await;
    h.client
        .post("/api/discovery")
        .bearer(VIEWER)
        .send()
        .await
        .assert_status(403);
    assert!(backend.windows.lock().unwrap().is_empty());

    let res = h.client.post("/api/discovery").bearer(ADMIN).send().await;
    res.assert_status(200);
    let found: Vec<Value> = res.json();
    assert_eq!(found[0]["address"], "192.0.2.10");
    assert_eq!(found[0]["endpoint_reference"], "urn:uuid:cam-1");
    for query in ["?timeout_seconds=0", "?timeout_seconds=600"] {
        h.client
            .post(&format!("/api/discovery{query}"))
            .bearer(ADMIN)
            .send()
            .await
            .assert_status(200);
    }
    assert_eq!(
        *backend.windows.lock().unwrap(),
        [
            Duration::from_secs(4),
            Duration::from_secs(1),
            Duration::from_secs(30)
        ]
    );
    h.client.assert_conformance();
}

/// A server that cannot probe says so, rather than reporting an empty
/// network an operator would go debugging.
#[tokio::test]
async fn discovery_unavailable_is_not_an_empty_network() {
    let h = Harness::new().await;
    h.client
        .post("/api/discovery")
        .bearer(ADMIN)
        .send()
        .await
        .assert_problem(503, &format!("{PROBLEM_BASE}unavailable"));
    h.client.assert_conformance();
}

#[tokio::test]
async fn health_history_pages_newest_first() {
    let h = Harness::new().await;
    let base = jiff::Timestamp::now();
    for i in 0..60_i64 {
        h.infra
            .repos
            .system_events
            .record(&SystemEventRow {
                id: EventId::new(),
                occurred_at: base + jiff::SignedDuration::from_secs(i),
                component: format!("c{i:02}"),
                severity: SystemEventSeverity::Info,
                message: "up".into(),
                details: None,
            })
            .await
            .unwrap();
    }
    let res = h
        .client
        .get("/api/system/health-events")
        .bearer(VIEWER)
        .send()
        .await;
    res.assert_status(200);
    let rows: Vec<Value> = res.json();
    assert_eq!(rows.len(), 50, "the shared default page");
    assert_eq!(rows[0]["component"], "c59");
    h.client.assert_conformance();
}

async fn read(h: &Harness, path: &str, token: &str) -> Value {
    let res = h.client.get(path).bearer(token).send().await;
    res.assert_status(200);
    res.json()
}

/// Every measurement of a running camera is reported, and a camera this
/// server does not run is listed with none.
#[tokio::test]
async fn camera_health_reports_every_measurement() {
    let h = Harness::new().await;
    let porch = h.camera("porch").await;
    let shed = h.camera("shed").await;
    let meter = h.api.context().camera_stats.track(porch);
    let start = Timestamp::now() - SignedDuration::from_secs(62);
    meter.footage(start, Duration::from_secs(2));
    meter.footage(
        start + SignedDuration::from_secs(60),
        Duration::from_secs(2),
    );
    meter.decoded(Duration::from_millis(250));
    meter.inferred(Duration::from_millis(40));
    meter.session_started();
    // Rates cover whole seconds only, so feed the camera until one passes.
    meter.camera_clock(Some(jiff::SignedDuration::from_millis(-1_500)));
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let cameras = loop {
        meter.frame(1_000, true);
        let cameras = read(&h, "/api/system/camera-health", VIEWER).await;
        if cameras[0]["fps"].as_f64().is_some_and(|fps| fps > 0.0) {
            break cameras;
        }
        assert!(std::time::Instant::now() < deadline, "no rate: {cameras}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };

    let camera = &cameras[0];
    assert_eq!(camera["camera_id"], porch.to_string());
    assert_eq!(camera["name"], "porch");
    assert_eq!(camera["state"], "healthy");
    let number = |v: &Value| v.as_f64().unwrap();
    // Every frame is 1,000 bytes, so the two rates agree.
    let per_frame = number(&camera["bitrate_bps"]) / number(&camera["fps"]);
    assert!((per_frame - 8_000.0).abs() < 1e-6, "{per_frame}");
    assert_eq!(camera["gaps"]["count"], 1);
    assert!((number(&camera["gaps"]["total_seconds"]) - 58.0).abs() < 1e-6);
    assert_eq!(camera["gaps"]["ongoing"], false);
    assert!(camera["last_footage_at"].is_string());
    assert!(camera["measured_since"].is_string());
    for (metric, seconds) in [("decoder_lag", 0.25), ("inference_latency", 0.04)] {
        for statistic in ["mean_seconds", "p95_seconds"] {
            let value = number(&camera[metric][statistic]);
            assert!((value - seconds).abs() < 1e-9, "{metric}.{statistic}");
        }
    }

    assert!(camera["analysis_rate"].is_null(), "no analyzer runs");
    assert_eq!(camera["clock_offset_seconds"], -1.5);

    let idle = &cameras[1];
    assert_eq!(idle["camera_id"], shed.to_string());
    for metric in [
        "measured_since",
        "bitrate_bps",
        "fps",
        "gaps",
        "last_footage_at",
        "decoder_lag",
        "inference_latency",
        "analysis_rate",
        "clock_offset_seconds",
    ] {
        assert!(idle[metric].is_null(), "{metric}: {}", idle[metric]);
    }
    h.client.assert_conformance();
}

/// A camera whose analysis rate is lowered reads so, reads the configured
/// rate once it is restored, and null once its analyzer stopped (adr/0062).
#[tokio::test]
async fn camera_health_follows_the_analysis_rate() {
    let h = Harness::new().await;
    let porch = h.camera("porch").await;
    let meter = h.api.context().camera_stats.track(porch);
    let rate = |fps, shed_steps| falcon_core::AnalysisRate { fps, shed_steps };
    for (metered, wire) in [
        (
            Some(rate(0.7, 2)),
            serde_json::json!({ "fps": 0.7, "shed_steps": 2 }),
        ),
        (
            Some(rate(5.0, 0)),
            serde_json::json!({ "fps": 5.0, "shed_steps": 0 }),
        ),
        (None, Value::Null),
    ] {
        meter.analysis_rate(metered);
        let cameras = read(&h, "/api/system/camera-health", VIEWER).await;
        assert_eq!(cameras[0]["analysis_rate"], wire);
    }
    h.client.assert_conformance();
}

/// A caller sees the health of the cameras granted to it and no others.
#[tokio::test]
async fn camera_health_is_limited_to_granted_cameras() {
    let h = Harness::new().await;
    let porch = h.camera("porch").await;
    h.camera("shed").await;
    let (guest, token) = h.account("guest", Role::Viewer).await;
    let ids = |cameras: Value| -> Vec<String> {
        let cameras = cameras.as_array().unwrap();
        cameras
            .iter()
            .map(|c| c["camera_id"].as_str().unwrap().to_owned())
            .collect()
    };
    let path = "/api/system/camera-health";
    assert!(ids(read(&h, path, &token).await).is_empty());
    h.grant(guest, &[porch]).await;
    assert_eq!(ids(read(&h, path, &token).await), [porch.to_string()]);
    assert_eq!(ids(read(&h, path, ADMIN).await).len(), 2);
    h.client.get(path).send().await.assert_status(401);
    h.client.assert_conformance();
}

/// A sealed chunk of `bytes` that ended `hours` ago.
async fn footage(h: &Harness, camera: CameraId, tier: ChunkTier, hours: i64, bytes: u64) {
    let repos = &h.infra.repos;
    let ended_at = Timestamp::now() - SignedDuration::from_hours(hours);
    let recording = repos.recordings.start(camera, ended_at).await.unwrap();
    let chunk = Chunk {
        storage_key: format!("cameras/{camera}/{}.chunk", recording.id),
        recording_id: recording.id,
        camera_id: camera,
        started_at: ended_at,
        ended_at,
        size_bytes: 0,
        state: ChunkState::Open,
        motion: false,
        tier: ChunkTier::Pending,
    };
    repos.chunks.open(&chunk).await.unwrap();
    let key = &chunk.storage_key;
    repos
        .chunks
        .seal(key, ended_at, bytes, false)
        .await
        .unwrap();
    repos.chunks.set_tier(key, tier).await.unwrap();
}

/// A camera created ten days ago that keeps footage forever under `quota`.
async fn old_camera(h: &Harness, name: &str, quota_bytes: u64) -> CameraId {
    let id = CameraId::new();
    let mut row = testkit::camera_row(id, name);
    row.created_at -= SignedDuration::from_hours(240);
    h.infra.insert_camera_row(&row).await.unwrap();
    let settings = RecordingSettings {
        quota_bytes,
        ..RecordingSettings::keep_forever()
    };
    let cameras = &h.infra.repos.cameras;
    cameras.set_recording(id, Some(settings)).await.unwrap();
    id
}

/// Usage and growth come from tiered footage, growth only from the day
/// ending an hour ago, and each camera's quota is forecast from them.
#[tokio::test]
async fn storage_health_forecasts_each_quota() {
    let h = Harness::new().await;
    let filling = old_camera(&h, "a-filling", 1_000).await;
    footage(&h, filling, ChunkTier::Continuous, 100, 500).await;
    footage(&h, filling, ChunkTier::Continuous, 5, 60).await;
    footage(&h, filling, ChunkTier::Event, 6, 40).await;
    // Neither undecided footage nor footage about to go is kept.
    footage(&h, filling, ChunkTier::Pending, 5, 7).await;
    footage(&h, filling, ChunkTier::Discard, 5, 7).await;
    let full = old_camera(&h, "b-full", 100).await;
    footage(&h, full, ChunkTier::Continuous, 0, 100).await;
    let idle = old_camera(&h, "c-idle", 100).await;
    let new = h.camera("d-new").await;

    let before = Timestamp::now();
    let health = read(&h, "/api/system/storage-health", ADMIN).await;
    assert_eq!(health["disks"], serde_json::json!([]));
    assert!(health["min_free_bytes"].is_null());
    assert!(health["disk_forecast"].is_null());
    let cameras = health["cameras"].as_array().unwrap();
    let ids: Vec<_> = cameras.iter().map(|c| c["camera_id"].clone()).collect();
    assert_eq!(ids, [filling, full, idle, new].map(|id| id.to_string()));

    // 600 kept, 100 of it in the day: 1,000 is four days away.
    assert_eq!(cameras[0]["kept_bytes"], 600);
    assert_eq!(cameras[0]["quota_bytes"], 1_000);
    assert!((cameras[0]["bytes_per_day"].as_f64().unwrap() - 100.0).abs() < 1e-6);
    assert_eq!(cameras[0]["quota_forecast"]["outcome"], "fills");
    let fills_at: Timestamp = cameras[0]["quota_forecast"]["fills_at"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let off = fills_at.duration_since(before + SignedDuration::from_hours(96));
    assert!(off.abs() < SignedDuration::from_secs(60), "{off:?}");

    // Full whatever its growth, which its quota hides: it holds minutes.
    assert_eq!(cameras[1]["kept_bytes"], 100);
    assert!(cameras[1]["bytes_per_day"].is_null());
    assert_eq!(cameras[1]["quota_forecast"]["outcome"], "full");
    assert_eq!(cameras[2]["quota_forecast"]["outcome"], "stable");
    assert!(cameras[2]["quota_forecast"]["fills_at"].is_null());
    // No quota, and too new to have a rate.
    for field in ["quota_bytes", "bytes_per_day", "quota_forecast"] {
        assert!(cameras[3][field].is_null(), "{field}");
    }
    h.client.assert_conformance();
}

/// Growth the footage held cannot vouch for is unknown, never a lower
/// figure: a day whose start was deleted reads like one that never was.
#[tokio::test]
async fn growth_is_unknown_once_retention_may_have_cut_the_day_short() {
    use ChunkTier::{Continuous, Event};
    let h = Harness::new().await;
    // Trimmed to ten hours, then given a larger quota.
    let raised = old_camera(&h, "a-raised", 1_000_000).await;
    footage(&h, raised, Continuous, 10, 50).await;
    footage(&h, raised, Continuous, 5, 50).await;
    // The quota takes continuous footage first, so old events prove
    // nothing about it.
    let events_left = old_camera(&h, "b-events-left", 1_000_000).await;
    footage(&h, events_left, Event, 100, 50).await;
    footage(&h, events_left, Continuous, 5, 50).await;
    // Old continuous footage proves neither was cut.
    let whole = old_camera(&h, "c-whole", 1_000_000).await;
    footage(&h, whole, Continuous, 100, 50).await;
    footage(&h, whole, Event, 5, 50).await;
    // A one-day window expires the first hour of the measured day.
    let one_day = old_camera(&h, "d-one-day", 1_000_000).await;
    footage(&h, one_day, Continuous, 24, 50).await;

    let health = read(&h, "/api/system/storage-health", ADMIN).await;
    for (camera, growth) in [(0, None), (1, None), (2, Some(50.0)), (3, Some(50.0))] {
        let camera = &health["cameras"][camera];
        let name = &camera["name"];
        assert_eq!(camera["bytes_per_day"].as_f64(), growth, "{name}");
        let outcome = &camera["quota_forecast"]["outcome"];
        let expected = if growth.is_some() {
            "stable"
        } else {
            "unknown"
        };
        assert_eq!(outcome, expected, "{name}");
    }
    h.client.assert_conformance();
}

/// Keep forever what `mode` keeps, or `window` in its place on Mondays.
async fn record(h: &Harness, camera: CameraId, mode: RecordingMode, window: Option<RecordingMode>) {
    let windows = window.map(|mode| ScheduleWindow {
        days: vec![Weekday::Monday],
        start: ClockTime::from_minutes(0).unwrap(),
        end: ClockTime::END_OF_DAY,
        mode,
    });
    let settings = RecordingSettings {
        mode,
        schedule: RecordingSchedule {
            windows: windows.into_iter().collect(),
            ..RecordingSchedule::default()
        },
        quota_bytes: 1_000_000,
        ..RecordingSettings::keep_forever()
    };
    let cameras = &h.infra.repos.cameras;
    cameras.set_recording(camera, Some(settings)).await.unwrap();
}

/// The quota and eviction take events last, so old events with nothing
/// continuous beside them may be all that is left of a day: its growth is
/// unknown, unless the camera keeps events only (adr/0086).
#[tokio::test]
async fn growth_is_unknown_once_only_events_remain() {
    use RecordingMode::{Continuous, Events, Motion};
    let h = Harness::new().await;
    let cases = [
        ("a-continuous", Continuous, None, None),
        ("b-motion", Motion, None, None),
        ("c-events", Events, None, Some(50.0)),
        ("d-events-but-mondays", Events, Some(Motion), None),
        ("e-continuous-but-mondays", Continuous, Some(Events), None),
        ("f-events-throughout", Events, Some(Events), Some(50.0)),
    ];
    for (name, mode, window, _) in cases {
        let camera = old_camera(&h, name, 0).await;
        record(&h, camera, mode, window).await;
        footage(&h, camera, ChunkTier::Event, 100, 50).await;
        footage(&h, camera, ChunkTier::Event, 5, 50).await;
    }

    let health = read(&h, "/api/system/storage-health", ADMIN).await;
    for (i, (name, _, _, growth)) in cases.into_iter().enumerate() {
        let camera = &health["cameras"][i];
        assert_eq!(camera["name"], name);
        assert_eq!(camera["bytes_per_day"].as_f64(), growth, "{name}");
        let known = growth.is_some();
        let outcome = if known { "stable" } else { "unknown" };
        assert_eq!(camera["quota_forecast"]["outcome"], outcome, "{name}");
    }
    h.client.assert_conformance();
}

/// Hold what `camera` recorded around `hours` ago.
async fn hold(h: &Harness, camera: CameraId, hours: i64) {
    let at = Timestamp::now() - SignedDuration::from_hours(hours);
    let minute = SignedDuration::from_mins(1);
    let hold = Hold {
        id: HoldId::new(),
        camera_id: camera,
        review_item_id: None,
        from: at - minute,
        to: Some(at + minute),
        created_by: "user:a".into(),
        created_at: Timestamp::now(),
    };
    h.infra.repos.holds.create(&hold).await.unwrap();
}

/// Held footage counts towards the quota, whatever its tier, and is warned
/// about once it alone exceeds it.
#[tokio::test]
async fn held_footage_counts_and_warns_past_the_quota() {
    use ChunkTier::{Continuous, Discard, Event, Pending};
    let h = Harness::new().await;
    let over = old_camera(&h, "a-over", 100).await;
    footage(&h, over, Continuous, 100, 60).await;
    footage(&h, over, Discard, 100, 41).await;
    // Neither tiered yet nor held: not counted, and not held.
    footage(&h, over, Pending, 100, 7).await;
    footage(&h, over, Discard, 50, 7).await;
    hold(&h, over, 100).await;
    let exact = old_camera(&h, "b-exact", 100).await;
    footage(&h, exact, Event, 100, 100).await;
    hold(&h, exact, 100).await;
    let free = old_camera(&h, "c-free", 100).await;
    footage(&h, free, Continuous, 100, 200).await;
    let unlimited = old_camera(&h, "d-unlimited", 0).await;
    footage(&h, unlimited, Continuous, 100, 200).await;
    hold(&h, unlimited, 100).await;

    let health = read(&h, "/api/system/storage-health", ADMIN).await;
    for (i, kept, held, warnings) in [
        (0, 101, 101, serde_json::json!(["held_exceeds_quota"])),
        (1, 100, 100, serde_json::json!([])),
        (2, 200, 0, serde_json::json!([])),
        (3, 200, 200, serde_json::json!([])),
    ] {
        let camera = &health["cameras"][i];
        let name = &camera["name"];
        assert_eq!(camera["kept_bytes"], kept, "{name}");
        assert_eq!(camera["held_bytes"], held, "{name}");
        assert_eq!(camera["warnings"], warnings, "{name}");
    }
    for i in 0..3 {
        let forecast = &health["cameras"][i]["quota_forecast"];
        assert_eq!(forecast["outcome"], "full");
    }
    h.client.assert_conformance();
}

/// A held chunk outlives what the quota deleted around it, so it never
/// proves a day whole; on its own it does not hide that nothing is recorded.
#[tokio::test]
async fn held_footage_is_no_evidence_of_growth() {
    use ChunkTier::{Continuous, Event};
    let h = Harness::new().await;
    let trimmed = old_camera(&h, "a-trimmed", 1_000_000).await;
    footage(&h, trimmed, Continuous, 100, 50).await;
    footage(&h, trimmed, Continuous, 5, 50).await;
    hold(&h, trimmed, 100).await;
    // Nothing continuous is kept any more; the events are.
    let events = old_camera(&h, "b-events", 1_000_000).await;
    record(&h, events, RecordingMode::Events, None).await;
    footage(&h, events, Continuous, 200, 50).await;
    hold(&h, events, 200).await;
    footage(&h, events, Event, 100, 50).await;
    footage(&h, events, Event, 5, 50).await;
    // Continuous footage is recorded, and all but the held chunk deleted.
    let wiped = old_camera(&h, "c-wiped", 1_000_000).await;
    footage(&h, wiped, Continuous, 200, 50).await;
    hold(&h, wiped, 200).await;
    footage(&h, wiped, Event, 100, 50).await;
    // A held event alone reads as no footage does.
    let clip = old_camera(&h, "d-clip", 1_000_000).await;
    footage(&h, clip, Event, 100, 50).await;
    hold(&h, clip, 100).await;

    let health = read(&h, "/api/system/storage-health", ADMIN).await;
    for (camera, growth) in [(0, None), (1, Some(50.0)), (2, None), (3, Some(0.0))] {
        let camera = &health["cameras"][camera];
        assert_eq!(
            camera["bytes_per_day"].as_f64(),
            growth,
            "{}",
            camera["name"]
        );
    }
}

/// Retention skips a camera whose recording settings it cannot read, so its
/// new footage never gets a tier and never goes: all of it counts, towards
/// the disk too.
#[tokio::test]
async fn unreadable_recording_settings_keep_all_footage() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let rows = Arc::new(Mutex::new(Vec::new()));
    let listed = rows.clone();
    let h = Harness::with(Options {
        disks: Some(StorageDisks {
            monitor: Arc::new(DiskMonitor::new(vec![root.clone()], 1)),
            primary: Some(root),
        }),
        cameras: Some(Box::new(|_| {
            let mut cameras = MockCameraRepo::new();
            cameras
                .expect_list()
                .returning(move |_, _| Ok(listed.lock().unwrap().clone()));
            cameras.expect_get_recording().returning(|_| {
                Err(DbError::InvalidRow {
                    entity: "camera",
                    source: "not json".into(),
                })
            });
            Arc::new(cameras)
        })),
        ..Options::default()
    })
    .await;
    let camera = old_camera(&h, "broken", 1).await;
    *rows.lock().unwrap() = h.infra.repos.cameras.list(10, 0).await.unwrap();
    footage(&h, camera, ChunkTier::Continuous, 100, 500).await;
    // Far more than any disk holds in a year.
    let day = 1 << 60;
    footage(&h, camera, ChunkTier::Pending, 5, day).await;

    let health = read(&h, "/api/system/storage-health", ADMIN).await;
    let camera = &health["cameras"][0];
    assert_eq!(camera["name"], "broken");
    assert_eq!(camera["kept_bytes"], day + 500);
    assert!(camera["quota_bytes"].is_null());
    #[allow(clippy::cast_precision_loss)]
    let expected = day as f64;
    let growth = camera["bytes_per_day"].as_f64().unwrap();
    assert!((growth / expected - 1.0).abs() < 1e-6, "{growth}");
    assert_eq!(health["disk_forecast"]["outcome"], "fills");

    // Eviction spares no camera for its settings, and takes events last:
    // old events do not vouch for what was beside them.
    let evicted = old_camera(&h, "evicted", 1).await;
    *rows.lock().unwrap() = h.infra.repos.cameras.list(10, 0).await.unwrap();
    footage(&h, evicted, ChunkTier::Event, 100, 50).await;
    footage(&h, evicted, ChunkTier::Pending, 5, 50).await;
    let health = read(&h, "/api/system/storage-health", ADMIN).await;
    assert_eq!(health["cameras"][1]["name"], "evicted");
    assert!(health["cameras"][1]["bytes_per_day"].is_null());
    h.client.assert_conformance();
}

/// Each storage root's space is reported, and the primary's filling is
/// forecast: unknown while a camera has no history, full below the
/// watermark.
#[tokio::test]
async fn storage_health_reports_disks_and_their_forecast() {
    let dir = tempfile::tempdir().unwrap();
    let (primary, replica) = (dir.path().join("primary"), dir.path().join("replica"));
    let harness = |watermark, primary_root| {
        let roots = vec![primary.clone(), replica.clone()];
        Harness::with(Options {
            disks: Some(StorageDisks {
                monitor: Arc::new(DiskMonitor::new(roots, watermark)),
                primary: primary_root,
            }),
            ..Options::default()
        })
    };

    let h = harness(1, Some(primary.clone())).await;
    let health = read(&h, "/api/system/storage-health", ADMIN).await;
    assert_eq!(health["min_free_bytes"], 1);
    for (disk, root) in [(0, &primary), (1, &replica)] {
        let disk = &health["disks"][disk];
        assert_eq!(disk["path"], root.display().to_string());
        assert!(disk["error"].is_null());
        assert!(disk["total_bytes"].as_u64().unwrap() > 0);
        assert!(disk["available_bytes"].as_u64() <= disk["total_bytes"].as_u64());
    }
    assert_eq!(health["disk_forecast"]["outcome"], "stable");
    h.camera("new").await;
    let health = read(&h, "/api/system/storage-health", ADMIN).await;
    assert_eq!(health["disk_forecast"]["outcome"], "unknown");
    h.client.assert_conformance();

    let h = harness(u64::MAX, Some(primary.clone())).await;
    let health = read(&h, "/api/system/storage-health", ADMIN).await;
    assert_eq!(health["disk_forecast"]["outcome"], "full");
    h.client.assert_conformance();

    // Footage goes to object storage; the disks are fallbacks or replicas,
    // on which eviction keeps no room free.
    let h = harness(1, None).await;
    let health = read(&h, "/api/system/storage-health", ADMIN).await;
    assert_eq!(health["disks"].as_array().unwrap().len(), 2);
    assert!(health["min_free_bytes"].is_null());
    assert!(health["disk_forecast"].is_null());
    h.client.assert_conformance();
}

/// It names host paths and counts every camera's footage.
#[tokio::test]
async fn storage_health_is_admin_only() {
    let h = Harness::new().await;
    for token in [VIEWER, OPERATOR] {
        h.client
            .get("/api/system/storage-health")
            .bearer(token)
            .send()
            .await
            .assert_status(403);
    }
    h.client.assert_conformance();
}

/// The audit log is admin-only and names who did what.
#[tokio::test]
async fn audit_log_is_admin_only() {
    let h = Harness::new().await;
    let camera = h.camera("porch").await;
    h.client
        .delete(&format!("/api/cameras/{camera}"))
        .bearer(ADMIN)
        .send()
        .await
        .assert_status(204);
    h.client
        .get("/api/audit-log")
        .bearer(VIEWER)
        .send()
        .await
        .assert_status(403);
    let res = h.client.get("/api/audit-log").bearer(ADMIN).send().await;
    res.assert_status(200);
    let entries: Vec<Value> = res.json();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["actor"], format!("user:{}", h.admin_id.unwrap()));
    assert_eq!(entries[0]["action"], "camera.delete");
    h.client.assert_conformance();
}
