//! Retention holds over HTTP (adr/0064): who may hold, see and release
//! footage, what a hold covers, and what refuses to delete it.

#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

mod support;

use falcon_api::PROBLEM_BASE;
use falcon_core::{CameraId, ClipRange, ExportId, ReviewItemId, ReviewItemRow, ReviewSeverity};
use falcon_db::Role;
use jiff::{SignedDuration, Timestamp};
use serde_json::{Value, json};
use support::{ADMIN, Harness, OPERATOR, VIEWER};

const FROM: &str = "2027-01-15T08:00:00Z";
const TO: &str = "2027-01-15T09:30:00Z";

async fn hold_range(h: &Harness, camera: CameraId, token: &str) -> Value {
    let res = h
        .client
        .post(&format!("/api/cameras/{camera}/holds"))
        .bearer(token)
        .json(&json!({ "from": FROM, "to": TO }))
        .send()
        .await;
    res.assert_status(201);
    let hold: Value = res.json();
    res.assert_header(
        "location",
        &format!("/api/holds/{}", hold["id"].as_str().unwrap()),
    );
    hold
}

async fn list(h: &Harness, query: &str, token: &str) -> Vec<Value> {
    let res = h
        .client
        .get(&format!("/api/holds{query}"))
        .bearer(token)
        .send()
        .await;
    res.assert_status(200);
    res.json()
}

async fn item(h: &Harness, camera_id: CameraId, ended_at: Option<Timestamp>) -> ReviewItemRow {
    let row = ReviewItemRow {
        id: ReviewItemId::new(),
        camera_id,
        severity: ReviewSeverity::Alert,
        started_at: FROM.parse().unwrap(),
        ended_at,
        labels: vec!["person".into()],
        label_scores: std::collections::BTreeMap::new(),
        zones: Vec::new(),
        recording_id: None,
        segment_id: None,
        acknowledged_at: None,
        bookmarked_at: None,
        false_positive_at: None,
    };
    h.infra.repos.reviews.upsert(&row).await.unwrap();
    row
}

#[tokio::test]
async fn a_range_is_held_listed_and_released() {
    let h = Harness::new().await;
    let (front, back) = (h.camera("front").await, h.camera("back").await);
    let hold = hold_range(&h, front, OPERATOR).await;
    assert_eq!(hold["camera_id"], front.to_string());
    assert!(hold["review_item_id"].is_null());
    assert_eq!((&hold["from"], &hold["to"]), (&json!(FROM), &json!(TO)));
    let olivia = h.infra.repos.users.get_by_username("olivia").await.unwrap();
    assert_eq!(hold["created_by"], format!("user:{}", olivia.unwrap().id));
    let other = hold_range(&h, back, ADMIN).await;

    assert_eq!(list(&h, "", VIEWER).await, [other.clone(), hold.clone()]);
    assert_eq!(
        list(&h, "?limit=1&offset=1", VIEWER).await,
        std::slice::from_ref(&hold)
    );
    let of_front = format!("?camera_id={front}");
    assert_eq!(
        list(&h, &of_front, VIEWER).await,
        std::slice::from_ref(&hold)
    );
    let path = format!("/api/holds/{}", hold["id"].as_str().unwrap());
    let res = h.client.get(&path).bearer(VIEWER).send().await;
    res.assert_status(200);
    assert_eq!(res.json::<Value>(), hold);

    // Any operator may release it, not only whoever created it.
    let path = format!("/api/holds/{}", other["id"].as_str().unwrap());
    let delete = || h.client.delete(&path).bearer(OPERATOR).send();
    delete().await.assert_status(204);
    assert_eq!(list(&h, "", VIEWER).await, [hold]);
    delete()
        .await
        .assert_problem(404, &format!("{PROBLEM_BASE}not-found"));

    let audit = h.infra.repos.audit.list(None, None, 10, 0).await.unwrap();
    let mut actions: Vec<_> = audit.iter().map(|e| e.action.as_str()).collect();
    actions.sort_unstable();
    assert_eq!(actions, ["hold.create", "hold.create", "hold.delete"]);
    h.client.assert_conformance();
}

/// A held item's span is the item's, as it stands at each read.
#[tokio::test]
async fn a_review_item_is_held_for_as_long_as_it_lasts() {
    let h = Harness::new().await;
    let camera = h.camera("front").await;
    let mut row = item(&h, camera, None).await;
    hold_range(&h, camera, OPERATOR).await;
    let res = h
        .client
        .post(&format!("/api/review/{}/holds", row.id))
        .bearer(OPERATOR)
        .send()
        .await;
    res.assert_status(201);
    let hold: Value = res.json();
    assert_eq!(hold["review_item_id"], row.id.to_string());
    assert_eq!(hold["camera_id"], camera.to_string());
    assert_eq!(hold["from"], FROM);
    assert!(hold["to"].is_null(), "still open");

    row.ended_at = Some(TO.parse().unwrap());
    h.infra.repos.reviews.upsert(&row).await.unwrap();
    let listed = list(&h, &format!("?review_item_id={}", row.id), VIEWER).await;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["id"], hold["id"]);
    assert_eq!(listed[0]["to"], TO);

    h.client
        .post(&format!("/api/review/{}/holds", ReviewItemId::new()))
        .bearer(OPERATOR)
        .send()
        .await
        .assert_status(404);
    h.client.assert_conformance();
}

#[tokio::test]
async fn a_range_must_run_forwards() {
    let h = Harness::new().await;
    let camera = h.camera("front").await;
    for (from, to) in [(TO, FROM), (FROM, FROM)] {
        h.client
            .post(&format!("/api/cameras/{camera}/holds"))
            .bearer(OPERATOR)
            .json(&json!({ "from": from, "to": to }))
            .send()
            .await
            .assert_problem(400, &format!("{PROBLEM_BASE}bad-request"));
    }
    // An account that sees every camera learns there is no such one.
    h.client
        .post(&format!("/api/cameras/{}/holds", CameraId::new()))
        .bearer(OPERATOR)
        .json(&json!({ "from": FROM, "to": TO }))
        .send()
        .await
        .assert_status(404);
    assert!(list(&h, "", ADMIN).await.is_empty());
}

/// A viewer reads holds and changes none.
#[tokio::test]
async fn creating_and_deleting_a_hold_needs_operate() {
    let h = Harness::new().await;
    let camera = h.camera("front").await;
    let row = item(&h, camera, None).await;
    let hold = hold_range(&h, camera, OPERATOR).await;
    let range = format!("/api/cameras/{camera}/holds");
    h.client
        .post(&range)
        .bearer(VIEWER)
        .json(&json!({ "from": FROM, "to": TO }))
        .send()
        .await
        .assert_status(403);
    h.client
        .post(&format!("/api/review/{}/holds", row.id))
        .bearer(VIEWER)
        .send()
        .await
        .assert_status(403);
    h.client
        .delete(&format!("/api/holds/{}", hold["id"].as_str().unwrap()))
        .bearer(VIEWER)
        .send()
        .await
        .assert_status(403);
    assert_eq!(list(&h, "", VIEWER).await, [hold]);
}

/// An operator without the camera cannot hold, see or release its footage.
#[tokio::test]
async fn holds_stay_within_the_callers_cameras() {
    let h = Harness::new().await;
    let (front, back) = (h.camera("front").await, h.camera("back").await);
    let row = item(&h, back, None).await;
    let hidden = hold_range(&h, back, ADMIN).await;
    let (id, token) = h.account("nina", Role::Operator).await;
    h.grant(id, &[front]).await;

    h.client
        .post(&format!("/api/cameras/{back}/holds"))
        .bearer(&token)
        .json(&json!({ "from": FROM, "to": TO }))
        .send()
        .await
        .assert_status(404);
    h.client
        .post(&format!("/api/review/{}/holds", row.id))
        .bearer(&token)
        .send()
        .await
        .assert_status(404);
    let path = format!("/api/holds/{}", hidden["id"].as_str().unwrap());
    h.client
        .get(&path)
        .bearer(&token)
        .send()
        .await
        .assert_status(404);
    h.client
        .delete(&path)
        .bearer(&token)
        .send()
        .await
        .assert_status(404);
    assert!(
        list(&h, &format!("?camera_id={back}"), &token)
            .await
            .is_empty()
    );
    let own = hold_range(&h, front, &token).await;
    assert_eq!(list(&h, "", &token).await, [own]);
    assert_eq!(list(&h, "", ADMIN).await.len(), 2);
}

/// Deleting a camera deletes its footage, so a hold on any of it, a running
/// export's included, refuses that until it is gone.
#[tokio::test]
async fn a_camera_with_held_footage_cannot_be_deleted() {
    let h = Harness::new().await;
    let camera = h.camera("front").await;
    let hold = hold_range(&h, camera, OPERATOR).await;
    let export = ExportId::new();
    let range = ClipRange {
        camera_id: camera,
        from: FROM.parse().unwrap(),
        to: TO.parse().unwrap(),
    };
    let lease = Timestamp::now() + SignedDuration::from_mins(10);
    h.infra
        .repos
        .holds
        .hold_export(export, range, "user:a", lease)
        .await
        .unwrap();
    assert_eq!(
        list(&h, "", ADMIN).await,
        std::slice::from_ref(&hold),
        "not a person's"
    );

    let path = format!("/api/cameras/{camera}");
    let delete = || h.client.delete(&path).bearer(ADMIN).send();
    let res = delete().await;
    res.assert_problem(409, &format!("{PROBLEM_BASE}conflict"));
    let detail = res.problem().detail.unwrap();
    assert!(detail.contains("retention hold"), "{detail}");

    h.client
        .delete(&format!("/api/holds/{}", hold["id"].as_str().unwrap()))
        .bearer(OPERATOR)
        .send()
        .await
        .assert_status(204);
    delete().await.assert_status(409);
    h.infra.repos.holds.release_export(export).await.unwrap();
    delete().await.assert_status(204);
    h.client.assert_conformance();
}
