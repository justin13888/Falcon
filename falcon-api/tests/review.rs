//! `/api/review` (adr/0038): review items listed and filtered, their
//! detections, and the acknowledge, bookmark and false-positive lifecycle.

#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

mod support;

use falcon_api::PROBLEM_BASE;
use falcon_core::{
    CameraId, DetectionEventRow, EventId, ReviewItemId, ReviewItemRow, ReviewSeverity,
};
use jiff::{SignedDuration, Timestamp};
use serde_json::Value;
use support::{Harness, OPERATOR, VIEWER};

fn item(camera_id: CameraId, at: Timestamp, severity: ReviewSeverity) -> ReviewItemRow {
    ReviewItemRow {
        id: ReviewItemId::new(),
        camera_id,
        severity,
        started_at: at,
        ended_at: Some(at + SignedDuration::from_secs(20)),
        labels: vec!["person".into()],
        label_scores: std::collections::BTreeMap::new(),
        zones: vec!["porch".into()],
        recording_id: None,
        segment_id: None,
        acknowledged_at: None,
        bookmarked_at: None,
        false_positive_at: None,
    }
}

fn detection(
    camera_id: CameraId,
    review: Option<ReviewItemId>,
    at: Timestamp,
) -> DetectionEventRow {
    DetectionEventRow {
        id: EventId::new(),
        camera_id,
        recording_id: None,
        segment_id: None,
        occurred_at: at,
        label: "person".into(),
        confidence: 0.8,
        bbox: [0.0, 0.0, 0.5, 0.5],
        acknowledged_at: None,
        review_item_id: review,
    }
}

async fn get(h: &Harness, path: &str) -> Value {
    let res = h.client.get(path).bearer(VIEWER).send().await;
    res.assert_status(200);
    res.json()
}

fn ids(rows: &Value) -> Vec<String> {
    rows.as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn review_items_list_newest_first_and_filter() {
    let h = Harness::new().await;
    let (a, b) = (h.camera("a").await, h.camera("b").await);
    let base = Timestamp::now() - SignedDuration::from_mins(10);
    let rows = [
        item(a, base, ReviewSeverity::Alert),
        item(
            a,
            base + SignedDuration::from_mins(1),
            ReviewSeverity::Detection,
        ),
        item(
            b,
            base + SignedDuration::from_mins(2),
            ReviewSeverity::Alert,
        ),
    ];
    for row in &rows {
        h.infra.repos.reviews.upsert(row).await.unwrap();
    }
    let id = |i: usize| rows[i].id.to_string();

    let all = get(&h, "/api/review").await;
    assert_eq!(ids(&all), [id(2), id(1), id(0)], "newest first");
    assert_eq!(all[0]["severity"], "alert");
    assert_eq!(all[0]["labels"][0], "person");
    assert_eq!(all[0]["zones"][0], "porch");
    assert!(all[0]["ended_at"].is_string());
    assert_eq!(
        ids(&get(&h, &format!("/api/review?camera_id={a}")).await),
        [id(1), id(0)]
    );
    assert_eq!(
        ids(&get(&h, "/api/review?severity=alert").await),
        [id(2), id(0)]
    );
    assert_eq!(
        ids(&get(&h, "/api/review?severity=detection").await),
        [id(1)]
    );
    let since = base + SignedDuration::from_secs(30);
    assert_eq!(
        ids(&get(&h, &format!("/api/review?since={since}")).await),
        [id(2), id(1)]
    );
    assert_eq!(ids(&get(&h, "/api/review?limit=1&offset=1").await), [id(1)]);

    h.client
        .get("/api/review?severity=urgent")
        .bearer(VIEWER)
        .send()
        .await
        .assert_status(400);
    h.client.get("/api/review").send().await.assert_status(401);
    h.client.assert_conformance();
}

/// Acknowledge, bookmark and false-positive each set and clear on their
/// own, answer the item as it now stands, and filter the list.
#[tokio::test]
async fn review_marks_set_clear_and_filter_independently() {
    let h = Harness::new().await;
    let camera = h.camera("porch").await;
    let base = Timestamp::now() - SignedDuration::from_mins(10);
    let first = item(camera, base, ReviewSeverity::Alert);
    let second = item(
        camera,
        base + SignedDuration::from_mins(1),
        ReviewSeverity::Alert,
    );
    for row in [&first, &second] {
        h.infra.repos.reviews.upsert(row).await.unwrap();
    }
    let path = |mark: &str| format!("/api/review/{}/{mark}", first.id);

    for mark in ["acknowledged", "bookmarked", "false-positive"] {
        let res = h.client.put(&path(mark)).bearer(OPERATOR).send().await;
        res.assert_status(200);
        let body: Value = res.json();
        assert_eq!(body["id"], first.id.to_string());
    }
    let marked = get(&h, &format!("/api/review/{}", first.id)).await;
    for field in ["acknowledged_at", "bookmarked_at", "false_positive_at"] {
        assert!(marked[field].is_string(), "{field} set");
    }
    assert_eq!(
        ids(&get(&h, "/api/review?acknowledged=false").await),
        [second.id.to_string()]
    );
    assert_eq!(
        ids(&get(&h, "/api/review?bookmarked=true").await),
        [first.id.to_string()]
    );
    assert_eq!(
        ids(&get(&h, "/api/review?false_positive=true").await),
        [first.id.to_string()]
    );

    let res = h
        .client
        .delete(&path("bookmarked"))
        .bearer(OPERATOR)
        .send()
        .await;
    res.assert_status(200);
    let body: Value = res.json();
    assert!(body["bookmarked_at"].is_null(), "bookmark cleared");
    assert!(body["acknowledged_at"].is_string(), "acknowledgement kept");
    assert!(body["false_positive_at"].is_string(), "false positive kept");

    for mark in ["acknowledged", "false-positive"] {
        h.client
            .delete(&path(mark))
            .bearer(OPERATOR)
            .send()
            .await
            .assert_status(200);
    }
    let cleared = get(&h, &format!("/api/review/{}", first.id)).await;
    for field in ["acknowledged_at", "bookmarked_at", "false_positive_at"] {
        assert!(cleared[field].is_null(), "{field} cleared");
    }

    // The analyzer rewriting the item later never clears a reviewer's mark.
    h.client
        .put(&path("acknowledged"))
        .bearer(OPERATOR)
        .send()
        .await
        .assert_status(200);
    h.infra.repos.reviews.upsert(&first).await.unwrap();
    let kept = get(&h, &format!("/api/review/{}", first.id)).await;
    assert!(kept["acknowledged_at"].is_string());

    let ghost = ReviewItemId::new();
    for mark in ["acknowledged", "bookmarked", "false-positive"] {
        h.client
            .put(&format!("/api/review/{ghost}/{mark}"))
            .bearer(OPERATOR)
            .send()
            .await
            .assert_problem(404, &format!("{PROBLEM_BASE}not-found"));
    }
    h.client
        .get(&format!("/api/review/{ghost}"))
        .bearer(VIEWER)
        .send()
        .await
        .assert_problem(404, &format!("{PROBLEM_BASE}not-found"));
    h.client.assert_conformance();
}

/// An item lists exactly the detections reported under it, and each
/// detection names its item.
#[tokio::test]
async fn a_review_item_lists_its_detections() {
    let h = Harness::new().await;
    let camera = h.camera("porch").await;
    let at = Timestamp::now() - SignedDuration::from_mins(5);
    let row = item(camera, at, ReviewSeverity::Alert);
    h.infra.repos.reviews.upsert(&row).await.unwrap();
    let mine = detection(camera, Some(row.id), at);
    let other = detection(camera, None, at);
    for d in [&mine, &other] {
        h.infra.repos.detections.insert(d).await.unwrap();
    }
    let listed = get(&h, &format!("/api/review/{}/detections", row.id)).await;
    assert_eq!(ids(&listed), [mine.id.to_string()]);
    assert_eq!(listed[0]["review_item_id"], row.id.to_string());
    let all = get(&h, "/api/detections").await;
    assert_eq!(all.as_array().unwrap().len(), 2);
    h.client
        .get(&format!("/api/review/{}/detections", ReviewItemId::new()))
        .bearer(VIEWER)
        .send()
        .await
        .assert_problem(404, &format!("{PROBLEM_BASE}not-found"));
    h.client.assert_conformance();
}
