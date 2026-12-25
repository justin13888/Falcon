//! `/api/detections` and `/api/audio-events`: filtered, paged history and
//! acknowledgement.

#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

mod support;

use falcon_api::PROBLEM_BASE;
use falcon_core::{AudioEventRow, CameraId, DetectionEventRow, EventId};
use jiff::{SignedDuration, Timestamp};
use serde_json::Value;
use support::{Harness, OPERATOR, VIEWER};

fn detection(camera_id: CameraId, label: &str, at: Timestamp) -> DetectionEventRow {
    DetectionEventRow {
        id: EventId::new(),
        camera_id,
        recording_id: None,
        segment_id: None,
        occurred_at: at,
        label: label.into(),
        confidence: 0.8,
        bbox: [0.0, 0.0, 0.5, 0.5],
        acknowledged_at: None,
        review_item_id: None,
        plate: None,
    }
}

fn sound(camera_id: CameraId, label: &str, at: Timestamp) -> AudioEventRow {
    AudioEventRow {
        id: EventId::new(),
        camera_id,
        recording_id: None,
        segment_id: None,
        occurred_at: at,
        label: label.into(),
        confidence: 0.9,
        acknowledged_at: None,
    }
}

async fn list(h: &Harness, path: &str) -> Vec<Value> {
    let res = h.client.get(path).bearer(VIEWER).send().await;
    res.assert_status(200);
    res.json()
}

fn ids(rows: &[Value]) -> Vec<String> {
    rows.iter()
        .map(|r| r["id"].as_str().unwrap().to_owned())
        .collect()
}

/// adr/0080: the text of a plate is on its own detection and on no other.
#[tokio::test]
async fn a_plate_is_a_detection_with_its_text() {
    let h = Harness::new().await;
    let camera = h.camera("gate").await;
    let now = Timestamp::now();
    let plate = DetectionEventRow {
        plate: Some("AB12CDE".into()),
        ..detection(camera, DetectionEventRow::LICENSE_PLATE, now)
    };
    for row in [&detection(camera, "car", now), &plate] {
        h.infra.repos.detections.insert(row).await.unwrap();
    }

    let plates = list(&h, "/api/detections?label=license_plate").await;
    assert_eq!(ids(&plates), [plate.id.to_string()]);
    assert_eq!(plates[0]["plate"], "AB12CDE");
    let cars = list(&h, "/api/detections?label=car").await;
    assert_eq!(cars.len(), 1);
    assert!(cars[0]["plate"].is_null());
}

#[tokio::test]
async fn detections_filter_page_and_acknowledge() {
    let h = Harness::new().await;
    let (a, b) = (h.camera("a").await, h.camera("b").await);
    let base = Timestamp::now() - SignedDuration::from_mins(10);
    let rows = [
        detection(a, "person", base),
        detection(a, "car", base + SignedDuration::from_mins(1)),
        detection(b, "person", base + SignedDuration::from_mins(2)),
    ];
    for row in &rows {
        h.infra.repos.detections.insert(row).await.unwrap();
    }
    let id = |i: usize| rows[i].id.to_string();

    assert_eq!(
        ids(&list(&h, "/api/detections").await),
        [id(2), id(1), id(0)],
        "newest first"
    );
    assert_eq!(
        ids(&list(&h, &format!("/api/detections?camera_id={a}")).await),
        [id(1), id(0)]
    );
    assert_eq!(
        ids(&list(&h, "/api/detections?label=person").await),
        [id(2), id(0)]
    );
    let since = base + SignedDuration::from_secs(30);
    assert_eq!(
        ids(&list(&h, &format!("/api/detections?since={since}")).await),
        [id(2), id(1)]
    );
    assert_eq!(
        ids(&list(&h, "/api/detections?limit=1&offset=1").await),
        [id(1)]
    );

    h.client
        .post(&format!("/api/detections/{}/acknowledge", id(0)))
        .bearer(OPERATOR)
        .send()
        .await
        .assert_status(204);
    let open = list(&h, "/api/detections?only_unacknowledged=true").await;
    assert_eq!(ids(&open), [id(2), id(1)]);
    let all = list(&h, "/api/detections").await;
    assert!(all[2]["acknowledged_at"].is_string());

    h.client
        .post(&format!("/api/detections/{}/acknowledge", EventId::new()))
        .bearer(OPERATOR)
        .send()
        .await
        .assert_problem(404, &format!("{PROBLEM_BASE}not-found"));
    h.client.assert_conformance();
}

#[tokio::test]
async fn audio_events_filter_page_and_acknowledge() {
    let h = Harness::new().await;
    let (a, b) = (h.camera("a").await, h.camera("b").await);
    let base = Timestamp::now() - SignedDuration::from_mins(10);
    let rows = [
        sound(a, "glass_break", base),
        sound(a, "dog_bark", base + SignedDuration::from_mins(1)),
        sound(b, "glass_break", base + SignedDuration::from_mins(2)),
    ];
    for row in &rows {
        h.infra.repos.audio.insert(row).await.unwrap();
    }
    let id = |i: usize| rows[i].id.to_string();

    assert_eq!(
        ids(&list(&h, "/api/audio-events").await),
        [id(2), id(1), id(0)]
    );
    assert_eq!(
        ids(&list(
            &h,
            &format!("/api/audio-events?camera_id={b}&label=glass_break")
        )
        .await),
        [id(2)]
    );
    let until = base + SignedDuration::from_secs(90);
    assert_eq!(
        ids(&list(&h, &format!("/api/audio-events?until={until}")).await),
        [id(1), id(0)]
    );

    h.client
        .post(&format!("/api/audio-events/{}/acknowledge", id(1)))
        .bearer(OPERATOR)
        .send()
        .await
        .assert_status(204);
    let open = list(&h, "/api/audio-events?only_unacknowledged=true").await;
    assert_eq!(ids(&open), [id(2), id(0)]);
    h.client
        .post(&format!("/api/audio-events/{}/acknowledge", EventId::new()))
        .bearer(OPERATOR)
        .send()
        .await
        .assert_problem(404, &format!("{PROBLEM_BASE}not-found"));
    h.client.assert_conformance();
}

#[tokio::test]
async fn event_history_requires_a_token() {
    let h = Harness::new().await;
    for path in ["/api/detections", "/api/audio-events"] {
        h.client.get(path).send().await.assert_status(401);
    }
    h.client
        .post(&format!("/api/detections/{}/acknowledge", EventId::new()))
        .send()
        .await
        .assert_status(401);
    h.client.assert_conformance();
}
