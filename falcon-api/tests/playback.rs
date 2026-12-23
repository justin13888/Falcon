//! Recordings, segments and `GET /api/cameras/{id}/timeline`: footage
//! grouped by recording, the gaps between it, and paging by segment; and
//! `GET /api/cameras/{id}/activity`: where the activity is.

#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

mod support;

use falcon_api::PROBLEM_BASE;
use falcon_core::{ActivityBucketRow, CameraId, RecordingId, SegmentId};
use falcon_db::{Chunk, ChunkState, Segment};
use jiff::{SignedDuration, Timestamp};
use serde_json::{Value, json};
use support::{Harness, VIEWER};

async fn seed_segment(
    h: &Harness,
    camera_id: CameraId,
    recording_id: RecordingId,
    sequence: u64,
    started_at: Timestamp,
) {
    // One fragment per chunk: the index row needs its chunk's row.
    let storage_key = format!("cameras/{camera_id}/{recording_id}/{sequence:08}.chunk");
    h.infra
        .repos
        .chunks
        .open(&Chunk {
            storage_key: storage_key.clone(),
            recording_id,
            camera_id,
            started_at,
            ended_at: started_at,
            size_bytes: 0,
            state: ChunkState::Open,
            motion: false,
            tier: falcon_db::ChunkTier::Pending,
        })
        .await
        .unwrap();
    h.infra
        .repos
        .segments
        .insert(&Segment {
            id: SegmentId::new(),
            recording_id,
            camera_id,
            sequence,
            started_at,
            duration_seconds: 2.0,
            size_bytes: 1_024,
            storage_key,
            byte_offset: 0,
            content_type: "video/iso.segment".into(),
            is_keyframe_aligned: true,
        })
        .await
        .unwrap();
}

async fn timeline(h: &Harness, camera: CameraId, query: &Value) -> Value {
    let res = h
        .client
        .get(&format!(
            "/api/cameras/{camera}/timeline?{}",
            query_string(query)
        ))
        .bearer(VIEWER)
        .send()
        .await;
    res.assert_status(200);
    res.json()
}

/// `{"a": 1, "b": "x"}` as `a=1&b=x`. The values here need no escaping:
/// `Z`-suffixed RFC 3339 instants and integers.
fn query_string(query: &Value) -> String {
    query
        .as_object()
        .unwrap()
        .iter()
        .map(|(k, v)| match v {
            Value::String(s) => format!("{k}={s}"),
            other => format!("{k}={other}"),
        })
        .collect::<Vec<_>>()
        .join("&")
}

fn at(value: &Value) -> Timestamp {
    value.as_str().unwrap().parse().unwrap()
}

/// Within 2 ms, for the millisecond rounding in gap arithmetic.
fn assert_near(actual: &Value, expected: Timestamp) {
    let skew = at(actual).duration_since(expected).abs();
    assert!(
        skew <= SignedDuration::from_millis(2),
        "{actual} vs {expected}"
    );
}

fn sequences(recording: &Value) -> Vec<u64> {
    recording["segments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["sequence"].as_u64().unwrap())
        .collect()
}

/// One group per recording in chronological order, each carrying its
/// recording's boundaries and its segments in sequence order; contiguous
/// footage has no gaps.
#[tokio::test]
async fn timeline_groups_recordings_and_exposes_boundaries() {
    let h = Harness::new().await;
    let cid = h.camera("playback").await;
    let base = Timestamp::now();
    let rec_a = h.infra.repos.recordings.start(cid, base).await.unwrap();
    let rec_b = h
        .infra
        .repos
        .recordings
        .start(cid, base + SignedDuration::from_secs(4))
        .await
        .unwrap();
    for (rec, seq, offset) in [
        (rec_a.id, 0, 0),
        (rec_a.id, 1, 2),
        (rec_b.id, 0, 4),
        (rec_b.id, 1, 6),
    ] {
        seed_segment(&h, cid, rec, seq, base + SignedDuration::from_secs(offset)).await;
    }

    let data = timeline(
        &h,
        cid,
        &json!({ "from": base, "to": base + SignedDuration::from_secs(8) }),
    )
    .await;
    assert_eq!(data["camera_id"], cid.to_string());
    assert_eq!(data["segment_count"], 4);
    assert_eq!(data["has_more"], false);
    let recordings = data["recordings"].as_array().unwrap();
    assert_eq!(recordings.len(), 2);
    assert_eq!(recordings[0]["recording_id"], rec_a.id.to_string());
    assert_eq!(recordings[1]["recording_id"], rec_b.id.to_string());
    assert_eq!(recordings[0]["status"], "active");
    for rec in recordings {
        assert_eq!(sequences(rec), [0, 1]);
    }
    assert_eq!(data["gaps"], json!([]));
    let url = data["vod_playlist_url"].as_str().unwrap();
    assert!(url.starts_with(&format!(
        "https://nvr.example/streams/{cid}/vod.m3u8?start="
    )));
    assert!(url.contains("&end="));
    let (_, token) = url.rsplit_once("&token=").unwrap();
    let key = &h.api.context().auth.settings().stream_key;
    key.verify(token, cid, Timestamp::now()).unwrap();
    assert!(!url.contains('+'), "Z-suffixed RFC 3339, no + in the query");
    h.client.assert_conformance();
}

/// Deleted or never-recorded time inside and after the footage surfaces as
/// gaps with wall-clock bounds.
#[tokio::test]
async fn timeline_reports_gaps_for_missing_ranges() {
    let h = Harness::new().await;
    let cid = h.camera("playback").await;
    let base = Timestamp::now();
    let rec = h.infra.repos.recordings.start(cid, base).await.unwrap();
    seed_segment(&h, cid, rec.id, 0, base).await;
    seed_segment(&h, cid, rec.id, 5, base + SignedDuration::from_secs(10)).await;

    let data = timeline(
        &h,
        cid,
        &json!({ "from": base, "to": base + SignedDuration::from_secs(20) }),
    )
    .await;
    let gaps = data["gaps"].as_array().unwrap();
    assert_eq!(gaps.len(), 2, "one mid-window gap, one trailing gap");
    assert_near(&gaps[0]["from"], base + SignedDuration::from_secs(2));
    assert_near(&gaps[0]["to"], base + SignedDuration::from_secs(10));
    assert!((gaps[0]["duration_seconds"].as_f64().unwrap() - 8.0).abs() < 0.01);
    assert_near(&gaps[1]["from"], base + SignedDuration::from_secs(12));
    assert_near(&gaps[1]["to"], base + SignedDuration::from_secs(20));
    h.client.assert_conformance();
}

/// An empty window is an answer, not an error: one gap spanning it.
#[tokio::test]
async fn timeline_over_an_empty_window_is_one_full_gap() {
    let h = Harness::new().await;
    let cid = h.camera("playback").await;
    let from = Timestamp::now() - SignedDuration::from_hours(24 * 30);
    let to = from + SignedDuration::from_hours(1);
    let data = timeline(&h, cid, &json!({ "from": from, "to": to })).await;
    assert_eq!(data["segment_count"], 0);
    assert_eq!(data["recordings"], json!([]));
    let gaps = data["gaps"].as_array().unwrap();
    assert_eq!(gaps.len(), 1);
    assert_near(&gaps[0]["from"], from);
    assert_near(&gaps[0]["to"], to);
    h.client.assert_conformance();
}

#[tokio::test]
async fn timeline_rejects_an_inverted_or_missing_range() {
    let h = Harness::new().await;
    let cid = h.camera("playback").await;
    let t = Timestamp::now();
    let res = h
        .client
        .get(&format!(
            "/api/cameras/{cid}/timeline?{}",
            query_string(&json!({ "from": t, "to": t }))
        ))
        .bearer(VIEWER)
        .send()
        .await;
    res.assert_problem(400, &format!("{PROBLEM_BASE}bad-request"));
    assert_eq!(
        res.problem().detail.as_deref(),
        Some("invalid range: from must be before to")
    );
    let res = h
        .client
        .get(&format!("/api/cameras/{cid}/timeline"))
        .bearer(VIEWER)
        .send()
        .await;
    assert!(res.status().is_client_error(), "{}", res.status());
    h.client.assert_conformance();
}

/// `limit` pages the window's segments, `offset` advances, `has_more`
/// flags a full page, and an empty later page has no gaps (it proves
/// nothing about the window).
#[tokio::test]
async fn timeline_pages_by_segment() {
    let h = Harness::new().await;
    let cid = h.camera("playback").await;
    let base = Timestamp::now();
    let rec = h.infra.repos.recordings.start(cid, base).await.unwrap();
    for i in 0..5_i64 {
        seed_segment(
            &h,
            cid,
            rec.id,
            i.unsigned_abs(),
            base + SignedDuration::from_secs(2 * i),
        )
        .await;
    }
    let to = base + SignedDuration::from_secs(60);
    let page = |limit: u32, offset: u32| json!({ "from": base, "to": to, "limit": limit, "offset": offset });

    let data = timeline(&h, cid, &page(2, 0)).await;
    assert_eq!(
        (data["segment_count"].as_u64(), data["has_more"].as_bool()),
        (Some(2), Some(true))
    );
    assert_eq!(sequences(&data["recordings"][0]), [0, 1]);

    let data = timeline(&h, cid, &page(2, 4)).await;
    assert_eq!(
        (data["segment_count"].as_u64(), data["has_more"].as_bool()),
        (Some(1), Some(false))
    );
    assert_eq!(sequences(&data["recordings"][0]), [4]);

    let data = timeline(&h, cid, &page(2, 50)).await;
    assert_eq!(data["segment_count"], 0);
    assert_eq!(data["gaps"], json!([]));
    h.client.assert_conformance();
}

/// A camera's recordings, one recording, and its segments in sequence
/// order, paged; storage keys stay server-side.
#[tokio::test]
async fn recordings_and_segments_are_listed() {
    let h = Harness::new().await;
    let cid = h.camera("playback").await;
    let base = Timestamp::now();
    let rec = h.infra.repos.recordings.start(cid, base).await.unwrap();
    for i in 0..3_i64 {
        seed_segment(
            &h,
            cid,
            rec.id,
            i.unsigned_abs(),
            base + SignedDuration::from_secs(2 * i),
        )
        .await;
    }

    let res = h
        .client
        .get(&format!("/api/cameras/{cid}/recordings"))
        .bearer(VIEWER)
        .send()
        .await;
    res.assert_status(200);
    let recordings: Vec<Value> = res.json();
    assert_eq!(recordings.len(), 1);
    assert_eq!(recordings[0]["id"], rec.id.to_string());

    let res = h
        .client
        .get(&format!("/api/recordings/{}", rec.id))
        .bearer(VIEWER)
        .send()
        .await;
    res.assert_status(200);
    assert_eq!(res.json::<Value>()["camera_id"], cid.to_string());
    h.client
        .get(&format!("/api/recordings/{}", RecordingId::new()))
        .bearer(VIEWER)
        .send()
        .await
        .assert_problem(404, &format!("{PROBLEM_BASE}not-found"));

    let res = h
        .client
        .get(&format!(
            "/api/recordings/{}/segments?limit=2&offset=1",
            rec.id
        ))
        .bearer(VIEWER)
        .send()
        .await;
    res.assert_status(200);
    let segments: Vec<Value> = res.json();
    let seqs: Vec<_> = segments
        .iter()
        .map(|s| s["sequence"].as_u64().unwrap())
        .collect();
    assert_eq!(seqs, [1, 2]);
    assert!(segments[0].get("storage_key").is_none());
    h.client.assert_conformance();
}

/// The activity of a range, in stored buckets and downsampled: each bucket
/// keeps the most activity in it and every label, and one nothing was
/// analysed in is left out.
#[tokio::test]
async fn activity_is_downsampled_to_the_resolution_asked_for() {
    let h = Harness::new().await;
    let cid = h.camera("playback").await;
    let base: Timestamp = "2026-12-07T12:00:00Z".parse().unwrap();
    let after = |seconds| base + SignedDuration::from_secs(seconds);
    for (seconds, motion_area, labels) in [
        (0, 0.0, vec![]),
        (10, 0.75, vec!["person"]),
        (50, 0.25, vec!["car"]),
        (180, 0.5, vec![]),
    ] {
        h.infra
            .repos
            .activity
            .upsert(&ActivityBucketRow {
                camera_id: cid,
                started_at: after(seconds),
                motion_area,
                labels: labels.into_iter().map(str::to_owned).collect(),
            })
            .await
            .unwrap();
    }
    let activity = async |query: Value| {
        let res = h
            .client
            .get(&format!(
                "/api/cameras/{cid}/activity?{}",
                query_string(&query)
            ))
            .bearer(VIEWER)
            .send()
            .await;
        res.assert_status(200);
        res.json::<Value>()
    };

    // Asked from within the first bucket, for 55 seconds: whole minutes.
    let data = activity(json!({ "from": after(20), "to": after(240), "resolution": 55 })).await;
    assert_eq!(data["camera_id"], cid.to_string());
    assert_eq!(at(&data["from"]), after(20));
    assert_eq!(data["bucket_seconds"], 60);
    assert_eq!(
        data["buckets"],
        json!([
            { "started_at": base, "motion_area": 0.75, "labels": ["car", "person"] },
            { "started_at": after(180), "motion_area": 0.5, "labels": [] },
        ])
    );

    let data = activity(json!({ "from": base, "to": after(180) })).await;
    assert_eq!(data["bucket_seconds"], 10);
    let starts: Vec<_> = data["buckets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| at(&b["started_at"]))
        .collect();
    assert_eq!(starts, [base, after(10), after(50)]);
    h.client.assert_conformance();
}

#[tokio::test]
async fn activity_rejects_an_inverted_range_and_too_many_buckets() {
    let h = Harness::new().await;
    let cid = h.camera("playback").await;
    let from = Timestamp::now();
    for query in [
        json!({ "from": from, "to": from }),
        json!({ "from": from, "to": from + SignedDuration::from_hours(24), "resolution": 10 }),
    ] {
        h.client
            .get(&format!(
                "/api/cameras/{cid}/activity?{}",
                query_string(&query)
            ))
            .bearer(VIEWER)
            .send()
            .await
            .assert_problem(400, &format!("{PROBLEM_BASE}bad-request"));
    }
    h.client.assert_conformance();
}
