//! `/api/camera-groups` (adr/0049): group CRUD, member lists filtered
//! through the caller's grants, grants on a group that follow its current
//! members, and the group filter on review and event lists.

#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

mod support;

use falcon_api::PROBLEM_BASE;
use falcon_core::{
    AudioEventRow, CameraGroupId, CameraId, DetectionEventRow, EventId, ReviewItemId,
    ReviewItemRow, ReviewSeverity,
};
use falcon_db::Role;
use jiff::Timestamp;
use serde_json::{Value, json};
use support::{ADMIN, Harness, VIEWER};

fn problem(slug: &str) -> String {
    format!("{PROBLEM_BASE}{slug}")
}

/// Create a group as the admin and return it.
async fn create(h: &Harness, name: &str, cameras: &[CameraId]) -> Value {
    let res = h
        .client
        .post("/api/camera-groups")
        .bearer(ADMIN)
        .json(&json!({ "name": name, "camera_ids": cameras }))
        .send()
        .await;
    res.assert_status(201);
    res.json()
}

async fn put_members(h: &Harness, group: &Value, cameras: &[CameraId]) {
    h.client
        .put(&format!(
            "/api/camera-groups/{}",
            group["id"].as_str().unwrap()
        ))
        .bearer(ADMIN)
        .json(&json!({ "name": group["name"], "camera_ids": cameras }))
        .send()
        .await
        .assert_status(200);
}

/// The cameras `token` may list.
async fn cameras(h: &Harness, token: &str) -> Vec<String> {
    let rows: Vec<Value> = h
        .client
        .get("/api/cameras")
        .bearer(token)
        .send()
        .await
        .json();
    let mut ids: Vec<String> = rows
        .iter()
        .map(|c| c["id"].as_str().unwrap().to_owned())
        .collect();
    ids.sort();
    ids
}

fn sorted(cameras: &[CameraId]) -> Vec<String> {
    let mut ids: Vec<String> = cameras.iter().map(ToString::to_string).collect();
    ids.sort();
    ids
}

#[tokio::test]
async fn admins_create_read_replace_and_delete_groups() {
    let h = Harness::new().await;
    let (a, b, c) = (
        h.camera("a").await,
        h.camera("b").await,
        h.camera("c").await,
    );
    let res = h
        .client
        .post("/api/camera-groups")
        .bearer(ADMIN)
        .json(&json!({ "name": "  Outside ", "camera_ids": [c, a, c] }))
        .send()
        .await;
    res.assert_status(201);
    let outside: Value = res.json();
    let id = outside["id"].as_str().unwrap().to_owned();
    assert_eq!(
        res.header("location"),
        Some(format!("/api/camera-groups/{id}").as_str())
    );
    assert_eq!(outside["name"], "Outside");
    assert_eq!(outside["position"], 0);
    // Members keep their order; a repeat is dropped.
    assert_eq!(outside["camera_ids"], json!([c, a]));
    // An unplaced group goes after the others.
    let garage = create(&h, "Garage", &[b]).await;
    assert_eq!(garage["position"], 1);

    let listed: Vec<Value> = h
        .client
        .get("/api/camera-groups")
        .bearer(VIEWER)
        .send()
        .await
        .json();
    let names: Vec<&str> = listed.iter().map(|g| g["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["Outside", "Garage"]);

    let path = format!("/api/camera-groups/{id}");
    let res = h
        .client
        .put(&path)
        .bearer(ADMIN)
        .json(&json!({ "name": "Yard", "position": 5, "camera_ids": [b] }))
        .send()
        .await;
    res.assert_status(200);
    let got: Value = h.client.get(&path).bearer(VIEWER).send().await.json();
    assert_eq!(got["name"], "Yard");
    assert_eq!(got["position"], 5);
    assert_eq!(got["camera_ids"], json!([b]));
    // An absent position leaves it where it is.
    h.client
        .put(&path)
        .bearer(ADMIN)
        .json(&json!({ "name": "Yard", "camera_ids": [] }))
        .send()
        .await
        .assert_status(200);
    let got: Value = h.client.get(&path).bearer(VIEWER).send().await.json();
    assert_eq!(got["position"], 5);
    assert_eq!(got["camera_ids"], json!([]));

    h.client
        .delete(&path)
        .bearer(ADMIN)
        .send()
        .await
        .assert_status(204);
    h.client
        .get(&path)
        .bearer(ADMIN)
        .send()
        .await
        .assert_problem(404, &problem("not-found"));
    h.client
        .delete(&path)
        .bearer(ADMIN)
        .send()
        .await
        .assert_problem(404, &problem("not-found"));
    // The cameras stay.
    assert_eq!(cameras(&h, ADMIN).await.len(), 3);
    h.client.assert_conformance();
}

#[tokio::test]
async fn group_writes_are_checked() {
    let h = Harness::new().await;
    let a = h.camera("a").await;
    create(&h, "Outside", &[a]).await;
    let post = |body: Value, token: &'static str| {
        let h = &h;
        async move {
            h.client
                .post("/api/camera-groups")
                .bearer(token)
                .json(&body)
                .send()
                .await
        }
    };
    post(json!({ "name": "Outside", "camera_ids": [] }), ADMIN)
        .await
        .assert_problem(409, &problem("conflict"));
    post(
        json!({ "name": "Inside", "camera_ids": [CameraId::new()] }),
        ADMIN,
    )
    .await
    .assert_problem(404, &problem("not-found"));
    post(json!({ "name": " ", "camera_ids": [] }), ADMIN)
        .await
        .assert_problem(400, &problem("bad-request"));
    post(json!({ "name": "Inside", "camera_ids": [a] }), VIEWER)
        .await
        .assert_status(403);
    let groups: Vec<Value> = h
        .client
        .get("/api/camera-groups")
        .bearer(ADMIN)
        .send()
        .await
        .json();
    assert_eq!(groups.len(), 1, "a refused write stores nothing");
    h.client
        .put(&format!("/api/camera-groups/{}", CameraGroupId::new()))
        .bearer(ADMIN)
        .json(&json!({ "name": "Missing", "camera_ids": [] }))
        .send()
        .await
        .assert_problem(404, &problem("not-found"));
    h.client.assert_conformance();
}

/// A restricted caller sees a group only with the members it may see, and
/// a group with none of them not at all.
#[tokio::test]
async fn member_lists_are_filtered_through_grants() {
    let h = Harness::new().await;
    let (mine, theirs) = (h.camera("mine").await, h.camera("theirs").await);
    let mixed = create(&h, "Mixed", &[theirs, mine]).await;
    let hidden = create(&h, "Hidden", &[theirs]).await;
    let empty = create(&h, "Empty", &[]).await;
    let (id, token) = h.account("gina", Role::Viewer).await;
    h.grant(id, &[mine]).await;

    let listed: Vec<Value> = h
        .client
        .get("/api/camera-groups")
        .bearer(&token)
        .send()
        .await
        .json();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["id"], mixed["id"]);
    assert_eq!(listed[0]["camera_ids"], json!([mine]));
    for group in [&hidden, &empty] {
        h.client
            .get(&format!(
                "/api/camera-groups/{}",
                group["id"].as_str().unwrap()
            ))
            .bearer(&token)
            .send()
            .await
            .assert_problem(404, &problem("not-found"));
    }
    // Admins and accounts with every camera see every group whole.
    let all: Vec<Value> = h
        .client
        .get("/api/camera-groups")
        .bearer(VIEWER)
        .send()
        .await
        .json();
    assert_eq!(all.len(), 3);
    h.client.assert_conformance();
}

/// A grant on a group allows exactly the group's current members: a
/// camera added to it is granted at the next request, one removed from it
/// or deleted is withdrawn, and a non-member is never reachable.
#[tokio::test]
async fn a_group_grant_follows_the_groups_current_members() {
    let h = Harness::new().await;
    let (a, b, c) = (
        h.camera("a").await,
        h.camera("b").await,
        h.camera("c").await,
    );
    let group = create(&h, "Outside", &[a]).await;
    let group_id = group["id"].as_str().unwrap().to_owned();
    let (id, token) = h.account("sam", Role::Viewer).await;
    let grants = format!("/api/users/{id}/camera-groups");
    let res = h
        .client
        .put(&grants)
        .bearer(ADMIN)
        .json(&json!({ "group_ids": [group_id, group_id] }))
        .send()
        .await;
    res.assert_status(200);
    assert_eq!(res.json::<Value>()["group_ids"], json!([group_id]));
    let got: Value = h.client.get(&grants).bearer(ADMIN).send().await.json();
    assert_eq!(got["group_ids"], json!([group_id]));

    assert_eq!(cameras(&h, &token).await, sorted(&[a]));
    let status = |camera: CameraId| {
        let (h, token) = (&h, token.clone());
        async move {
            h.client
                .get(&format!("/api/cameras/{camera}"))
                .bearer(&token)
                .send()
                .await
                .status()
                .as_u16()
        }
    };
    assert_eq!(status(a).await, 200);
    assert_eq!(status(b).await, 404);

    put_members(&h, &group, &[a, b]).await;
    assert_eq!(cameras(&h, &token).await, sorted(&[a, b]));
    let me: Value = h.client.get("/api/me").bearer(&token).send().await.json();
    let mut seen: Vec<String> = serde_json::from_value(me["cameras"].clone()).unwrap();
    seen.sort();
    assert_eq!(seen, sorted(&[a, b]));

    put_members(&h, &group, &[b]).await;
    assert_eq!(cameras(&h, &token).await, sorted(&[b]));
    assert_eq!(status(a).await, 404);

    // A camera grant and a group grant add up; neither widens the other.
    h.grant(id, &[c]).await;
    assert_eq!(cameras(&h, &token).await, sorted(&[b, c]));

    // Deleting a member camera drops its membership.
    h.client
        .delete(&format!("/api/cameras/{b}"))
        .bearer(ADMIN)
        .send()
        .await
        .assert_status(204);
    let now: Value = h
        .client
        .get(&format!("/api/camera-groups/{group_id}"))
        .bearer(ADMIN)
        .send()
        .await
        .json();
    assert_eq!(now["camera_ids"], json!([]));
    assert_eq!(cameras(&h, &token).await, sorted(&[c]));

    // Deleting the group drops the grant on it.
    put_members(&h, &group, &[a]).await;
    assert_eq!(cameras(&h, &token).await, sorted(&[a, c]));
    h.client
        .delete(&format!("/api/camera-groups/{group_id}"))
        .bearer(ADMIN)
        .send()
        .await
        .assert_status(204);
    assert_eq!(cameras(&h, &token).await, sorted(&[c]));
    let got: Value = h.client.get(&grants).bearer(ADMIN).send().await.json();
    assert_eq!(got["group_ids"], json!([]));
    h.client.assert_conformance();
}

#[tokio::test]
async fn group_grants_are_admin_only_and_checked() {
    let h = Harness::new().await;
    let (id, _) = h.account("sam", Role::Viewer).await;
    let grants = format!("/api/users/{id}/camera-groups");
    h.client
        .put(&grants)
        .bearer(ADMIN)
        .json(&json!({ "group_ids": [CameraGroupId::new()] }))
        .send()
        .await
        .assert_problem(404, &problem("not-found"));
    h.client
        .get(&grants)
        .bearer(VIEWER)
        .send()
        .await
        .assert_status(403);
    h.client
        .put(&format!(
            "/api/users/{}/camera-groups",
            falcon_core::UserId::new()
        ))
        .bearer(ADMIN)
        .json(&json!({ "group_ids": [] }))
        .send()
        .await
        .assert_problem(404, &problem("not-found"));
    let audit: Vec<Value> = h
        .client
        .get("/api/audit-log")
        .bearer(ADMIN)
        .send()
        .await
        .json();
    assert!(
        audit.iter().all(|e| e["action"] != "user.group_grants"),
        "a refused write is not audited"
    );
    h.client.assert_conformance();
}

// --- Group filters -----------------------------------------------------------

fn review_item(camera_id: CameraId) -> ReviewItemRow {
    ReviewItemRow {
        id: ReviewItemId::new(),
        camera_id,
        severity: ReviewSeverity::Alert,
        started_at: Timestamp::now(),
        ended_at: None,
        labels: vec!["person".into()],
        label_scores: std::collections::BTreeMap::new(),
        zones: vec![],
        recording_id: None,
        segment_id: None,
        acknowledged_at: None,
        bookmarked_at: None,
        false_positive_at: None,
    }
}

fn detection(camera_id: CameraId) -> DetectionEventRow {
    DetectionEventRow {
        id: EventId::new(),
        camera_id,
        recording_id: None,
        segment_id: None,
        occurred_at: Timestamp::now(),
        label: "person".into(),
        confidence: 0.8,
        bbox: [0.0, 0.0, 0.5, 0.5],
        acknowledged_at: None,
        review_item_id: None,
        plate: None,
    }
}

fn sound(camera_id: CameraId) -> AudioEventRow {
    AudioEventRow {
        id: EventId::new(),
        camera_id,
        recording_id: None,
        segment_id: None,
        occurred_at: Timestamp::now(),
        label: "glass_break".into(),
        confidence: 0.9,
        acknowledged_at: None,
    }
}

/// The cameras of the rows `path` lists to `token`, sorted.
async fn listed_cameras(h: &Harness, token: &str, path: &str) -> Vec<String> {
    let res = h.client.get(path).bearer(token).send().await;
    res.assert_status(200);
    let rows: Vec<Value> = res.json();
    let mut cameras: Vec<String> = rows
        .iter()
        .map(|r| r["camera_id"].as_str().unwrap().to_owned())
        .collect();
    cameras.sort();
    cameras
}

/// `group_id` narrows review items, detections and sound events to the
/// group's members, within the caller's grants: it never reaches a member
/// the caller is not granted, and a group the caller may not see, or an
/// unknown one, matches nothing.
#[tokio::test]
async fn review_and_event_lists_filter_by_group_within_grants() {
    let h = Harness::new().await;
    let (a, b, c) = (
        h.camera("a").await,
        h.camera("b").await,
        h.camera("c").await,
    );
    let repos = &h.infra.repos;
    for camera in [a, b, c] {
        repos.reviews.upsert(&review_item(camera)).await.unwrap();
        repos.detections.insert(&detection(camera)).await.unwrap();
        repos.audio.insert(&sound(camera)).await.unwrap();
    }
    let ab = create(&h, "AB", &[a, b]).await;
    let only_c = create(&h, "C", &[c]).await;
    let empty = create(&h, "Empty", &[]).await;
    let (ab, only_c, empty) = (
        ab["id"].as_str().unwrap().to_owned(),
        only_c["id"].as_str().unwrap().to_owned(),
        empty["id"].as_str().unwrap().to_owned(),
    );
    let (id, token) = h.account("gina", Role::Viewer).await;
    h.grant(id, &[a, c]).await;

    for list in ["/api/review", "/api/detections", "/api/audio-events"] {
        // A caller with every camera gets the whole group.
        assert_eq!(
            listed_cameras(&h, VIEWER, &format!("{list}?group_id={ab}")).await,
            sorted(&[a, b]),
            "{list}"
        );
        assert!(
            listed_cameras(&h, VIEWER, &format!("{list}?group_id={empty}"))
                .await
                .is_empty(),
            "{list}"
        );
        // A restricted caller gets only the members it is granted.
        assert_eq!(
            listed_cameras(&h, &token, &format!("{list}?group_id={ab}")).await,
            sorted(&[a]),
            "{list}"
        );
        assert_eq!(
            listed_cameras(&h, &token, &format!("{list}?group_id={only_c}")).await,
            sorted(&[c]),
            "{list}"
        );
        // The group and camera filters both apply.
        assert!(
            listed_cameras(&h, &token, &format!("{list}?group_id={ab}&camera_id={c}"))
                .await
                .is_empty(),
            "{list}"
        );
        // An unknown group matches nothing rather than everything.
        let unknown = CameraGroupId::new();
        assert!(
            listed_cameras(&h, &token, &format!("{list}?group_id={unknown}"))
                .await
                .is_empty(),
            "{list}"
        );
    }

    // A group with no member the caller may see matches nothing.
    put_members(&h, &json!({ "id": only_c, "name": "C" }), &[b]).await;
    for list in ["/api/review", "/api/detections", "/api/audio-events"] {
        assert!(
            listed_cameras(&h, &token, &format!("{list}?group_id={only_c}"))
                .await
                .is_empty(),
            "{list}"
        );
    }
    h.client.assert_conformance();
}
