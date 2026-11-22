//! Schema-level tests for the pagination policy (api/graphql.md Design):
//! every list field defaults to 50 rows and clamps a larger `limit` to the
//! hard cap of 500 (never an error), with an `offset` that pages the result.

#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::sync::Arc;

use async_graphql::Request;
use falcon_api::{FalconSchema, GraphQLContext, build_schema};
use falcon_core::{CameraId, EventId};
use falcon_db::{Camera, Repositories, Segment, SystemEventRow, SystemEventSeverity};
use falcon_live::HlsRegistry;
use jiff::Timestamp;
use testkit::TestInfra;
use url::Url;

/// Build a schema over a fresh in-memory DB, returning both the schema and the
/// repositories so tests can seed rows directly.
async fn setup() -> (FalconSchema, Repositories) {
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
    let schema = build_schema()
        .data(gctx)
        .data(falcon_api::User::dev_admin())
        .finish();
    (schema, infra.repos)
}

fn make_camera(name: &str) -> Camera {
    let now = Timestamp::now();
    Camera {
        id: CameraId::new(),
        name: name.into(),
        url: "rtsp://cam.lan/main".into(),
        transport: "tcp".into(),
        state: falcon_core::CameraState::Disabled,
        state_detail: None,
        created_at: now,
        updated_at: now,
    }
}

async fn count(schema: &FalconSchema, query: &str, field: &str) -> usize {
    let resp = schema.execute(Request::new(query)).await;
    assert!(resp.errors.is_empty(), "errors: {:?}", resp.errors);
    let data = resp.data.into_json().unwrap();
    data[field].as_array().unwrap().len()
}

#[tokio::test]
async fn cameras_defaults_to_50_and_clamps_to_500() {
    let (schema, repos) = setup().await;
    // 501 rows: enough to observe both the default page (50) and the cap (500).
    for i in 0..501 {
        repos
            .cameras
            .create(&make_camera(&format!("cam-{i:04}")))
            .await
            .unwrap();
    }

    // No `limit` -> default 50.
    assert_eq!(count(&schema, "{ cameras { id } }", "cameras").await, 50);
    // A huge `limit` clamps to the hard cap 500 (not an error, not the full 501).
    assert_eq!(
        count(&schema, "{ cameras(limit: 9999) { id } }", "cameras").await,
        500
    );
    // A small `limit` is honoured verbatim.
    assert_eq!(
        count(&schema, "{ cameras(limit: 10) { id } }", "cameras").await,
        10
    );
}

#[tokio::test]
async fn cameras_offset_pages_the_result() {
    let (schema, repos) = setup().await;
    for i in 0..6 {
        repos
            .cameras
            .create(&make_camera(&format!("cam-{i:04}")))
            .await
            .unwrap();
    }
    let resp = schema
        .execute(Request::new("{ cameras(limit: 2, offset: 2) { name } }"))
        .await;
    assert!(resp.errors.is_empty(), "errors: {:?}", resp.errors);
    let data = resp.data.into_json().unwrap();
    let names: Vec<&str> = data["cameras"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["cam-0002", "cam-0003"]);
}

#[tokio::test]
async fn segments_paginate_by_recording() {
    let (schema, repos) = setup().await;
    let cam = make_camera("front");
    repos.cameras.create(&cam).await.unwrap();
    let rec = repos
        .recordings
        .start(cam.id, Timestamp::now())
        .await
        .unwrap();

    for seq in 0..3u64 {
        let seg = Segment {
            id: falcon_core::SegmentId::new(),
            recording_id: rec.id,
            camera_id: cam.id,
            sequence: seq,
            started_at: Timestamp::now() + jiff::SignedDuration::from_secs(seq as i64),
            duration_seconds: 2.0,
            size_bytes: 1024,
            storage_key: format!("{}/{seq:08}.m4s", cam.id),
            content_type: "video/iso.segment".into(),
            is_keyframe_aligned: true,
        };
        repos.segments.insert(&seg).await.unwrap();
    }

    let rid = rec.id.to_string();
    // First page: sequences 0,1.
    let q = format!(r#"{{ segments(recordingId: "{rid}", limit: 2, offset: 0) {{ sequence }} }}"#);
    let resp = schema.execute(Request::new(q)).await;
    assert!(resp.errors.is_empty(), "errors: {:?}", resp.errors);
    let data = resp.data.into_json().unwrap();
    let seqs: Vec<i64> = data["segments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["sequence"].as_i64().unwrap())
        .collect();
    assert_eq!(seqs, vec![0, 1]);

    // Second page: sequence 2 only.
    let q = format!(r#"{{ segments(recordingId: "{rid}", limit: 2, offset: 2) {{ sequence }} }}"#);
    let resp = schema.execute(Request::new(q)).await;
    assert!(resp.errors.is_empty(), "errors: {:?}", resp.errors);
    let data = resp.data.into_json().unwrap();
    let seqs: Vec<i64> = data["segments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["sequence"].as_i64().unwrap())
        .collect();
    assert_eq!(seqs, vec![2]);
}

#[tokio::test]
async fn system_health_defaults_to_50_not_the_old_fixed_32() {
    let (schema, repos) = setup().await;
    for i in 0..60 {
        let evt = SystemEventRow {
            id: EventId::new(),
            occurred_at: Timestamp::now() + jiff::SignedDuration::from_millis(i),
            component: "supervisor".into(),
            severity: SystemEventSeverity::Info,
            message: format!("m{i}"),
            details: None,
        };
        repos.system_events.record(&evt).await.unwrap();
    }
    // Default is now 50 (V4: was hardcoded 32).
    assert_eq!(
        count(&schema, "{ systemHealth { status } }", "systemHealth").await,
        50
    );
    // A huge limit clamps to the cap 500 (here bounded by the 60 rows present).
    assert_eq!(
        count(
            &schema,
            "{ systemHealth(limit: 9999) { status } }",
            "systemHealth"
        )
        .await,
        60
    );
}
