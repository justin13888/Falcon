//! Integration tests for the `playbackTimeline` query (api/graphql.md
//! "Historical playback", S69): recording grouping, gap derivation, the
//! shared pagination policy, and the VOD playlist URL.

#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::sync::Arc;

use async_graphql::{Request, Variables};
use falcon_api::{FalconSchema, GraphQLContext, build_schema};
use falcon_core::{CameraId, RecordingId, SegmentId};
use falcon_db::{Camera, Repositories, Segment};
use falcon_live::HlsRegistry;
use jiff::{SignedDuration, Timestamp};
use serde_json::{Value, json};
use testkit::TestInfra;
use url::Url;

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

async fn seed_camera(repos: &Repositories) -> CameraId {
    let now = Timestamp::now();
    let cam = Camera {
        id: CameraId::new(),
        name: "playback-cam".into(),
        url: "rtsp://cam.lan/main".into(),
        transport: "tcp".into(),
        state: falcon_core::CameraState::Disabled,
        state_detail: None,
        created_at: now,
        updated_at: now,
    };
    repos.cameras.create(&cam).await.unwrap();
    cam.id
}

async fn seed_segment(
    repos: &Repositories,
    camera_id: CameraId,
    recording_id: RecordingId,
    sequence: u64,
    started_at: Timestamp,
) {
    let seg = Segment {
        id: SegmentId::new(),
        recording_id,
        camera_id,
        sequence,
        started_at,
        duration_seconds: 2.0,
        size_bytes: 1_024,
        storage_key: format!("cameras/{camera_id}/recording-{recording_id}/seg-{sequence:08}.m4s"),
        content_type: "video/iso.segment".into(),
        is_keyframe_aligned: true,
    };
    repos.segments.insert(&seg).await.unwrap();
}

const QUERY: &str = r"
    query Timeline($cameraId: ID!, $from: DateTime!, $to: DateTime!,
                   $limit: Int, $offset: Int) {
        playbackTimeline(cameraId: $cameraId, from: $from, to: $to,
                         limit: $limit, offset: $offset) {
            cameraId
            from
            to
            segmentCount
            hasMore
            vodPlaylistUrl
            recordings {
                recordingId
                startedAt
                endedAt
                status
                segments { segmentId sequence startedAt durationSeconds sizeBytes isKeyframeAligned }
            }
            gaps { from to durationSeconds }
        }
    }
";

async fn run_timeline(schema: &FalconSchema, vars: Value) -> Value {
    let resp = schema
        .execute(Request::new(QUERY).variables(Variables::from_json(vars)))
        .await;
    assert!(resp.errors.is_empty(), "errors: {:?}", resp.errors);
    resp.data.into_json().unwrap()["playbackTimeline"].clone()
}

fn rfc3339(t: Timestamp) -> String {
    format!("{:.3}", t)
}

/// Assert a returned DateTime scalar names the expected instant (comparing
/// instants, not strings — the scalar's serialization format is not pinned),
/// with 2 ms slack for millisecond rounding in gap arithmetic.
fn assert_time_eq(actual: &Value, expected: Timestamp) {
    let t: Timestamp = actual.as_str().unwrap().parse().unwrap();
    assert!(
        t.duration_since(expected).as_millis().abs() <= 2,
        "expected {expected}, got {t}"
    );
}

/// Two recordings inside the window: grouped in chronological order, each
/// carrying its recording row's boundaries, segments in sequence order, and
/// no gaps when footage is contiguous.
#[tokio::test]
async fn timeline_groups_recordings_and_exposes_boundaries() {
    let (schema, repos) = setup().await;
    let cid = seed_camera(&repos).await;
    let base = Timestamp::now();

    let rec_a = repos.recordings.start(cid, base).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    let rec_b = repos
        .recordings
        .start(cid, base + SignedDuration::from_secs(4))
        .await
        .unwrap();
    // rec_a: 0..2 at base+0s/+2s; rec_b: 0..2 at base+4s/+6s — contiguous.
    seed_segment(&repos, cid, rec_a.id, 0, base).await;
    seed_segment(
        &repos,
        cid,
        rec_a.id,
        1,
        base + SignedDuration::from_secs(2),
    )
    .await;
    seed_segment(
        &repos,
        cid,
        rec_b.id,
        0,
        base + SignedDuration::from_secs(4),
    )
    .await;
    seed_segment(
        &repos,
        cid,
        rec_b.id,
        1,
        base + SignedDuration::from_secs(6),
    )
    .await;

    let data = run_timeline(
        &schema,
        json!({
            "cameraId": cid.to_string(),
            "from": rfc3339(base),
            "to": rfc3339(base + SignedDuration::from_secs(8)),
        }),
    )
    .await;

    assert_eq!(data["cameraId"], cid.to_string());
    assert_eq!(data["segmentCount"], 4);
    assert_eq!(data["hasMore"], false);
    let recordings = data["recordings"].as_array().unwrap();
    assert_eq!(recordings.len(), 2, "one group per recording");
    assert_eq!(recordings[0]["recordingId"], rec_a.id.to_string());
    assert_eq!(recordings[1]["recordingId"], rec_b.id.to_string());
    assert_eq!(recordings[0]["status"], "ACTIVE");
    for rec in recordings {
        let seqs: Vec<u64> = rec["segments"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["sequence"].as_u64().unwrap())
            .collect();
        assert_eq!(seqs, vec![0, 1], "segments in sequence order");
    }
    assert_eq!(
        data["gaps"].as_array().unwrap().len(),
        0,
        "contiguous footage has no gaps"
    );
    let url = data["vodPlaylistUrl"].as_str().unwrap();
    assert!(url.starts_with(&format!(
        "http://localhost:3000/streams/{cid}/vod.m3u8?start="
    )));
    assert!(url.contains("&end="));
    assert!(!url.contains('+'), "Z-suffixed RFC 3339, no + in the query");
}

/// A retention-deleted middle plus a window extending past the last segment:
/// the missing time surfaces as untyped gaps with wall-clock bounds.
#[tokio::test]
async fn timeline_reports_gaps_for_deleted_and_unrecorded_ranges() {
    let (schema, repos) = setup().await;
    let cid = seed_camera(&repos).await;
    let base = Timestamp::now();
    let rec = repos.recordings.start(cid, base).await.unwrap();
    // Footage at +0s..2s and +10s..12s; [2s,10s) was deleted / never
    // recorded, and the window runs to +20s (trailing gap).
    seed_segment(&repos, cid, rec.id, 0, base).await;
    seed_segment(&repos, cid, rec.id, 5, base + SignedDuration::from_secs(10)).await;

    let data = run_timeline(
        &schema,
        json!({
            "cameraId": cid.to_string(),
            "from": rfc3339(base),
            "to": rfc3339(base + SignedDuration::from_secs(20)),
        }),
    )
    .await;

    let gaps = data["gaps"].as_array().unwrap();
    assert_eq!(gaps.len(), 2, "one mid-window gap, one trailing gap");
    assert_time_eq(&gaps[0]["from"], base + SignedDuration::from_secs(2));
    assert_time_eq(&gaps[0]["to"], base + SignedDuration::from_secs(10));
    assert!((gaps[0]["durationSeconds"].as_f64().unwrap() - 8.0).abs() < 0.01);
    assert_time_eq(&gaps[1]["from"], base + SignedDuration::from_secs(12));
    assert_time_eq(&gaps[1]["to"], base + SignedDuration::from_secs(20));
}

/// A window with zero segments is a valid answer: no recordings and a single
/// gap spanning the entire window — never an error.
#[tokio::test]
async fn timeline_over_empty_window_is_one_full_gap() {
    let (schema, repos) = setup().await;
    let cid = seed_camera(&repos).await;
    let from = Timestamp::now() - SignedDuration::from_hours(24 * 30);
    let to = from + SignedDuration::from_hours(1);

    let data = run_timeline(
        &schema,
        json!({
            "cameraId": cid.to_string(),
            "from": rfc3339(from),
            "to": rfc3339(to),
        }),
    )
    .await;

    assert_eq!(data["segmentCount"], 0);
    assert_eq!(data["recordings"].as_array().unwrap().len(), 0);
    let gaps = data["gaps"].as_array().unwrap();
    assert_eq!(gaps.len(), 1);
    assert_time_eq(&gaps[0]["from"], from);
    assert_time_eq(&gaps[0]["to"], to);
}

/// `from >= to` is refused with the pinned message.
#[tokio::test]
async fn timeline_rejects_inverted_range() {
    let (schema, repos) = setup().await;
    let cid = seed_camera(&repos).await;
    let t = Timestamp::now();
    let resp = schema
        .execute(Request::new(QUERY).variables(Variables::from_json(json!({
            "cameraId": cid.to_string(),
            "from": rfc3339(t),
            "to": rfc3339(t),
        }))))
        .await;
    assert_eq!(resp.errors.len(), 1);
    // Machine-classifiable (api/graphql.md error contract): `BAD_REQUEST`
    // code, pinned message verbatim (no `bad request:` prefix).
    let code = resp.errors[0]
        .extensions
        .as_ref()
        .and_then(|ext| ext.get("code"))
        .map(|v| format!("{v}").trim_matches('"').to_string());
    assert_eq!(code.as_deref(), Some("BAD_REQUEST"), "{:?}", resp.errors[0]);
    assert_eq!(
        resp.errors[0].message, "invalid range: from must be before to",
        "got: {}",
        resp.errors[0].message
    );
}

/// Pagination reuses the shared `clamp_limit`/`resolve_offset` policy over
/// the window's segment rows: `limit` pages, `offset` advances, `hasMore`
/// signals a full page — and an empty later page carries no gaps (it proves
/// nothing about the window).
#[tokio::test]
async fn timeline_paginates_with_shared_policy() {
    let (schema, repos) = setup().await;
    let cid = seed_camera(&repos).await;
    let base = Timestamp::now();
    let rec = repos.recordings.start(cid, base).await.unwrap();
    for i in 0..5u64 {
        seed_segment(
            &repos,
            cid,
            rec.id,
            i,
            base + SignedDuration::from_secs(2 * i as i64),
        )
        .await;
    }
    let vars = |limit: u32, offset: u32| {
        json!({
            "cameraId": cid.to_string(),
            "from": rfc3339(base),
            "to": rfc3339(base + SignedDuration::from_secs(60)),
            "limit": limit,
            "offset": offset,
        })
    };

    let page = run_timeline(&schema, vars(2, 0)).await;
    assert_eq!(page["segmentCount"], 2);
    assert_eq!(page["hasMore"], true);
    let seqs: Vec<u64> = page["recordings"][0]["segments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["sequence"].as_u64().unwrap())
        .collect();
    assert_eq!(seqs, vec![0, 1]);

    let page = run_timeline(&schema, vars(2, 4)).await;
    assert_eq!(page["segmentCount"], 1);
    assert_eq!(page["hasMore"], false);
    let seqs: Vec<u64> = page["recordings"][0]["segments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["sequence"].as_u64().unwrap())
        .collect();
    assert_eq!(seqs, vec![4]);

    // Offset beyond the data: empty page, no fabricated whole-window gap.
    let page = run_timeline(&schema, vars(2, 50)).await;
    assert_eq!(page["segmentCount"], 0);
    assert_eq!(page["hasMore"], false);
    assert_eq!(page["gaps"].as_array().unwrap().len(), 0);
}
