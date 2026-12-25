//! `/api/review` (adr/0038): review items listed and filtered, their
//! detections, and the acknowledge, bookmark and false-positive lifecycle;
//! searched and counted by what was in them, with reviewed state per user
//! (adr/0069).

#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

mod support;

use std::collections::BTreeMap;

use falcon_api::{AuthSettings, PROBLEM_BASE};
use falcon_core::{
    CameraGroupId, CameraId, DetectionEventRow, EventId, FaceEnrollmentId, FaceIdentity,
    FaceIdentityId, FaceLabel, FaceMatchRow, FaceSightingId, FaceSightingRow, ReviewItemId,
    ReviewItemRow, ReviewSeverity, StillId, StillKind, StillRow,
};
use falcon_db::{CameraGroup, Role};
use jiff::{SignedDuration, Timestamp};
use serde_json::Value;
use support::{Harness, OPERATOR, Options, VIEWER};

fn item(camera_id: CameraId, at: Timestamp, severity: ReviewSeverity) -> ReviewItemRow {
    ReviewItemRow {
        id: ReviewItemId::new(),
        camera_id,
        severity,
        started_at: at,
        ended_at: Some(at + SignedDuration::from_secs(20)),
        labels: vec!["person".into()],
        label_scores: BTreeMap::new(),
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
        plate: None,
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

/// The ids of a search's items, following every page.
async fn search(h: &Harness, token: &str, query: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut cursor = String::new();
    loop {
        // First, since a parameter that does not repeat takes its first value.
        let path = format!("/api/review/search?{cursor}{query}");
        let res = h.client.get(&path).bearer(token).send().await;
        res.assert_status(200);
        let page: Value = res.json();
        found.extend(
            page["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| r["item"]["id"].as_str().unwrap().to_owned()),
        );
        match page["next_cursor"].as_str() {
            Some(next) => cursor = format!("cursor={next}&"),
            None => return found,
        }
    }
}

async fn group(h: &Harness, name: &str, cameras: &[CameraId]) -> CameraGroupId {
    let now = Timestamp::now();
    let group = CameraGroup {
        id: CameraGroupId::new(),
        name: name.into(),
        position: 0,
        cameras: cameras.to_vec(),
        created_at: now,
        updated_at: now,
    };
    h.infra.repos.camera_groups.create(&group).await.unwrap();
    group.id
}

/// Each filter reaches the search over HTTP and narrows it, a repeated one
/// passes on any of its values, and the pages join up without a repeat.
#[tokio::test]
async fn search_filters_by_what_was_in_an_item() {
    let h = Harness::new().await;
    let (a, b) = (h.camera("a").await, h.camera("b").await);
    let base: Timestamp = "2026-03-01T12:00:00Z".parse().unwrap();
    let person = ReviewItemRow {
        label_scores: BTreeMap::from([("person".into(), 0.9)]),
        ..item(a, base, ReviewSeverity::Alert)
    };
    let both = ReviewItemRow {
        labels: vec!["car".into(), "person".into()],
        label_scores: BTreeMap::from([("car".into(), 0.9), ("person".into(), 0.5)]),
        zones: vec!["yard, back".into()],
        ..item(
            b,
            base + SignedDuration::from_mins(1),
            ReviewSeverity::Detection,
        )
    };
    let dog = ReviewItemRow {
        labels: vec!["dog".into()],
        zones: Vec::new(),
        ..item(
            b,
            base + SignedDuration::from_hours(24),
            ReviewSeverity::Alert,
        )
    };
    for row in [&person, &both, &dog] {
        h.infra.repos.reviews.upsert(row).await.unwrap();
    }
    let who = FaceIdentity {
        id: FaceIdentityId::new(),
        name: "Ada".into(),
        description: None,
        created_at: base,
        updated_at: base,
    };
    let faces = &h.infra.repos.faces;
    faces.create_identity(&who).await.unwrap();
    faces
        .record_match(&FaceMatchRow {
            id: EventId::new(),
            camera_id: b,
            recording_id: None,
            segment_id: None,
            review_item_id: Some(both.id),
            identity_id: who.id,
            enrollment_id: FaceEnrollmentId::new(),
            occurred_at: base,
            similarity: 0.8,
            bbox: [0.0; 4],
            acknowledged_at: None,
        })
        .await
        .unwrap();
    for (row, label, identity_id) in [
        (&both, FaceLabel::Known, Some(who.id)),
        (&both, FaceLabel::CantTell, None),
        (&person, FaceLabel::Unknown, None),
    ] {
        let sighting = FaceSightingRow {
            id: FaceSightingId::new(),
            camera_id: row.camera_id,
            recording_id: None,
            segment_id: None,
            review_item_id: Some(row.id),
            occurred_at: base,
            label,
            identity_id,
            confidence: 0.8,
            bbox: [0.0; 4],
        };
        let sightings = &h.infra.repos.face_sightings;
        sightings.record(&sighting).await.unwrap();
    }
    for (row, mark) in [(&person, "bookmarked"), (&dog, "false-positive")] {
        h.client
            .put(&format!("/api/review/{}/{mark}", row.id))
            .bearer(OPERATOR)
            .send()
            .await
            .assert_status(200);
    }
    let (ga, gb) = (group(&h, "ga", &[a]).await, group(&h, "gb", &[b]).await);

    let [person, both, dog] = [person, both, dog].map(|row| row.id.to_string());
    for (query, expected) in [
        (String::new(), vec![&dog, &both, &person]),
        ("limit=1".into(), vec![&dog, &both, &person]),
        ("limit=0".into(), vec![&dog, &both, &person]),
        (format!("camera_id={a}"), vec![&person]),
        (
            format!("camera_id={a}&camera_id={b}"),
            vec![&dog, &both, &person],
        ),
        (format!("group_id={gb}"), vec![&dog, &both]),
        (
            format!("group_id={ga}&group_id={gb}"),
            vec![&dog, &both, &person],
        ),
        (format!("group_id={ga}&camera_id={b}"), vec![]),
        ("label=person".into(), vec![&both, &person]),
        ("label=person&label=dog".into(), vec![&dog, &both, &person]),
        ("min_score=0.8".into(), vec![&both, &person]),
        ("label=person&min_score=0.8".into(), vec![&person]),
        ("zone=yard%2C+back".into(), vec![&both]),
        (
            "zone=porch&zone=yard%2C%20back".into(),
            vec![&both, &person],
        ),
        (format!("identity_id={}", who.id), vec![&both]),
        (format!("identity_id={}", FaceIdentityId::new()), vec![]),
        ("face=known".into(), vec![&both]),
        ("face=unknown&face=cant_tell".into(), vec![&both, &person]),
        ("face=unknown&label=car".into(), vec![]),
        ("severity=alert".into(), vec![&dog, &person]),
        ("bookmarked=true".into(), vec![&person]),
        ("false_positive=false".into(), vec![&both, &person]),
        ("since=2026-03-01T12:01:00Z".into(), vec![&dog, &both]),
        ("until=2026-03-01T12:01:00Z".into(), vec![&person]),
        ("label=person&severity=detection".into(), vec![&both]),
    ] {
        assert_eq!(
            search(&h, VIEWER, &query).await,
            expected.into_iter().cloned().collect::<Vec<_>>(),
            "{query}"
        );
    }

    let page = get(&h, "/api/review/search?label=car").await;
    assert_eq!(page["items"][0]["item"]["label_scores"]["person"], 0.5);
    assert!(page["next_cursor"].is_null());

    let days = get(&h, "/api/review/summary?label=person&label=dog").await;
    assert_eq!(
        days,
        serde_json::json!([
            { "day": "2026-03-02", "alerts": 1, "detections": 0 },
            { "day": "2026-03-01", "alerts": 1, "detections": 1 },
        ])
    );
    let days = get(&h, "/api/review/summary?utc_offset_minutes=720").await;
    assert_eq!(
        days[1]["day"], "2026-03-02",
        "noon UTC is the next day twelve hours east"
    );

    for bad in [
        "search?cursor=nonsense",
        "search?min_score=2",
        "search?camera_id=front",
        "summary?utc_offset_minutes=2000",
        "summary?severity=urgent",
    ] {
        h.client
            .get(&format!("/api/review/{bad}"))
            .bearer(VIEWER)
            .send()
            .await
            .assert_status(400);
    }
    h.client.assert_conformance();
}

/// Items that arrive while a client pages neither repeat nor hide any.
#[tokio::test]
async fn a_search_page_follows_the_last_whatever_arrives() {
    let h = Harness::new().await;
    let camera = h.camera("a").await;
    let base = Timestamp::now() - SignedDuration::from_mins(60);
    // All at once, so only their ids order them.
    let mut rows: Vec<_> = (0..5)
        .map(|_| item(camera, base, ReviewSeverity::Alert))
        .collect();
    for row in &rows {
        h.infra.repos.reviews.upsert(row).await.unwrap();
    }
    rows.sort_by_key(|r| std::cmp::Reverse(r.id.to_string()));
    let first = get(&h, "/api/review/search?limit=2").await;
    let newer = item(
        camera,
        base + SignedDuration::from_mins(1),
        ReviewSeverity::Alert,
    );
    h.infra.repos.reviews.upsert(&newer).await.unwrap();
    let cursor = first["next_cursor"].as_str().unwrap();
    let rest = search(&h, VIEWER, &format!("limit=2&cursor={cursor}")).await;
    assert_eq!(
        rest,
        rows[2..]
            .iter()
            .map(|r| r.id.to_string())
            .collect::<Vec<_>>()
    );
    h.client.assert_conformance();
}

/// A caller finds, counts and marks only items of cameras they are granted,
/// whichever way they name another's.
#[tokio::test]
async fn search_never_leaves_the_callers_grants() {
    let h = Harness::new().await;
    let (mine, theirs) = (h.camera("mine").await, h.camera("theirs").await);
    let (user, token) = h.account("nadia", Role::Viewer).await;
    h.grant(user, &[mine]).await;
    let at: Timestamp = "2026-03-01T12:00:00Z".parse().unwrap();
    let my_item = item(mine, at, ReviewSeverity::Alert);
    let their_item = item(theirs, at, ReviewSeverity::Alert);
    for row in [&my_item, &their_item] {
        h.infra.repos.reviews.upsert(row).await.unwrap();
    }
    let mixed = group(&h, "mixed", &[mine, theirs]).await;
    let hidden = group(&h, "hidden", &[theirs]).await;
    let my_id = my_item.id.to_string();
    for (query, expected) in [
        (String::new(), 1),
        ("label=person&zone=porch".into(), 1),
        (format!("camera_id={theirs}"), 0),
        (format!("camera_id={mine}&camera_id={theirs}"), 1),
        (format!("group_id={mixed}"), 1),
        (format!("group_id={hidden}"), 0),
        (format!("group_id={hidden}&camera_id={theirs}"), 0),
        (format!("group_id={mixed}&camera_id={theirs}"), 0),
        ("reviewed=false".into(), 1),
        // A cursor just past their item leaks nothing either.
        (
            format!(
                "cursor={}_{}",
                (at + SignedDuration::from_secs(1)).as_nanosecond(),
                their_item.id
            ),
            1,
        ),
    ] {
        assert_eq!(
            search(&h, &token, &query).await,
            vec![my_id.clone(); expected],
            "{query}"
        );
        if query.starts_with("cursor") {
            continue;
        }
        let res = h
            .client
            .get(&format!("/api/review/summary?{query}"))
            .bearer(&token)
            .send()
            .await;
        res.assert_status(200);
        let days: Vec<Value> = res.json();
        let counted: u64 = days.iter().map(|d| d["alerts"].as_u64().unwrap()).sum();
        assert_eq!(counted, expected as u64, "{query}");
    }
    let path = format!("/api/review/{}/reviewed", their_item.id);
    for res in [
        h.client.put(&path).bearer(&token).send().await,
        h.client.delete(&path).bearer(&token).send().await,
    ] {
        res.assert_problem(404, &format!("{PROBLEM_BASE}not-found"));
    }
    for path in ["/api/review/search", "/api/review/summary"] {
        h.client.get(path).send().await.assert_status(401);
    }
    h.client.assert_conformance();
}

/// A viewer keeps their own reviewed mark, which neither another user nor
/// the shared acknowledgement sees.
#[tokio::test]
async fn reviewed_is_each_users_own() {
    let h = Harness::new().await;
    let camera = h.camera("a").await;
    let row = item(camera, Timestamp::now(), ReviewSeverity::Alert);
    h.infra.repos.reviews.upsert(&row).await.unwrap();
    let id = row.id.to_string();
    let path = format!("/api/review/{id}/reviewed");

    let res = h.client.put(&path).bearer(VIEWER).send().await;
    res.assert_status(200);
    let marked: Value = res.json();
    assert_eq!(marked["item"]["id"], id);
    assert!(marked["item"]["acknowledged_at"].is_null());
    assert!(marked["reviewed_at"].is_string());

    let listed = get(&h, "/api/review/search").await;
    assert_eq!(listed["items"][0]["reviewed_at"], marked["reviewed_at"]);
    let mine = std::slice::from_ref(&id);
    assert_eq!(search(&h, VIEWER, "reviewed=true").await, mine);
    assert!(search(&h, VIEWER, "reviewed=false").await.is_empty());
    assert!(search(&h, OPERATOR, "reviewed=true").await.is_empty());
    assert_eq!(search(&h, OPERATOR, "reviewed=false").await, mine);

    let res = h.client.delete(&path).bearer(VIEWER).send().await;
    res.assert_status(200);
    assert!(res.json::<Value>()["reviewed_at"].is_null());
    assert_eq!(search(&h, VIEWER, "reviewed=false").await, mine);

    h.client
        .put(&format!("/api/review/{}/reviewed", ReviewItemId::new()))
        .bearer(VIEWER)
        .send()
        .await
        .assert_problem(404, &format!("{PROBLEM_BASE}not-found"));
    h.client.assert_conformance();
}

/// Without authentication the caller has no account to keep a mark for:
/// setting or clearing one is refused, and every item is unreviewed.
#[tokio::test]
async fn a_caller_without_an_account_has_no_reviewed_mark() {
    let h = Harness::with(Options {
        settings: AuthSettings {
            enforced: false,
            ..AuthSettings::default()
        },
        ..Options::default()
    })
    .await;
    let camera = h.camera("a").await;
    let row = item(camera, Timestamp::now(), ReviewSeverity::Alert);
    h.infra.repos.reviews.upsert(&row).await.unwrap();
    let path = format!("/api/review/{}/reviewed", row.id);
    for res in [
        h.client.put(&path).bearer("anything").send().await,
        h.client.delete(&path).bearer("anything").send().await,
    ] {
        res.assert_problem(403, &format!("{PROBLEM_BASE}forbidden"));
    }
    let all = [row.id.to_string()];
    assert_eq!(search(&h, "anything", "reviewed=false").await, all);
    assert!(search(&h, "anything", "reviewed=true").await.is_empty());
    h.client.assert_conformance();
}

/// adr/0083: an item carries its description wherever the API answers it,
/// for those who may see its camera, and none before it has one.
#[tokio::test]
async fn an_item_carries_its_description() {
    let h = Harness::new().await;
    let camera = h.camera("porch").await;
    let at = Timestamp::now() - SignedDuration::from_mins(10);
    let (told, untold) = (
        item(camera, at, ReviewSeverity::Alert),
        item(
            camera,
            at - SignedDuration::from_mins(1),
            ReviewSeverity::Alert,
        ),
    );
    for row in [&told, &untold] {
        h.infra.repos.reviews.upsert(row).await.unwrap();
    }
    let id = StillId::new();
    let still = StillRow {
        id,
        camera_id: camera,
        kind: StillKind::Thumbnail,
        review_item_id: Some(told.id),
        label: Some("person".into()),
        started_at: at,
        ended_at: at,
        width: 320,
        height: 180,
        tiles: None,
        storage_key: StillRow::key(camera, id),
        size_bytes: 9,
    };
    h.infra.repos.stills.insert(&still).await.unwrap();
    let text = "A person holding a parcel.";
    let put = h.infra.repos.descriptions.put(id, Some(text.into()));
    assert!(put.await.unwrap());

    let listed = get(&h, "/api/review").await;
    assert_eq!(listed[0]["description"], text);
    assert!(listed[1]["description"].is_null());
    let found = get(&h, "/api/review/search").await;
    assert_eq!(found["items"][0]["item"]["description"], text);
    assert!(found["items"][1]["item"]["description"].is_null());
    let one = format!("/api/review/{}", told.id);
    assert_eq!(get(&h, &one).await["description"], text);
    let marked = h
        .client
        .put(&format!("{one}/bookmarked"))
        .bearer(OPERATOR)
        .send()
        .await;
    marked.assert_status(200);
    assert_eq!(marked.json::<Value>()["description"], text);
    let reviewed = h
        .client
        .put(&format!("{one}/reviewed"))
        .bearer(VIEWER)
        .send()
        .await;
    reviewed.assert_status(200);
    assert_eq!(reviewed.json::<Value>()["item"]["description"], text);

    let (_, guest) = h.account("guest", Role::Viewer).await;
    let res = h.client.get(&one).bearer(&guest).send().await;
    res.assert_status(404);
    h.client.assert_conformance();
}
