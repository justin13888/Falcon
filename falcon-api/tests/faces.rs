//! `/api/faces`: identities, enrollments, and the match history that
//! resolves a past match to its footage.

#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

mod support;

use falcon_api::PROBLEM_BASE;
use falcon_core::{CameraId, EventId, FaceEnrollmentId, FaceIdentityId, RecordingId, SegmentId};
use falcon_db::{FaceEnrollment, FaceIdentity, FaceMatchRow};
use serde_json::{Value, json};
use support::photos::{PHOTO, embedding, enroller};
use support::{ADMIN, Harness, Options, VIEWER};

/// One identity with one enrollment, plus `count` matches on `camera_id`.
async fn seed(
    h: &Harness,
    camera_id: CameraId,
    name: &str,
    count: usize,
    footage: Option<(RecordingId, SegmentId)>,
) -> (FaceIdentityId, FaceEnrollmentId) {
    let now = jiff::Timestamp::now();
    let identity = FaceIdentity {
        id: FaceIdentityId::new(),
        name: name.to_owned(),
        description: None,
        created_at: now,
        updated_at: now,
    };
    let faces = &h.infra.repos.faces;
    faces.create_identity(&identity).await.unwrap();
    let enrollment = FaceEnrollment {
        id: FaceEnrollmentId::new(),
        identity_id: identity.id,
        embedding: embedding(),
        source_storage_key: None,
        created_at: now,
    };
    faces.add_enrollment(&enrollment).await.unwrap();
    for _ in 0..count {
        faces
            .record_match(&FaceMatchRow {
                id: EventId::new(),
                camera_id,
                recording_id: footage.map(|f| f.0),
                review_item_id: None,
                segment_id: footage.map(|f| f.1),
                identity_id: identity.id,
                enrollment_id: enrollment.id,
                occurred_at: jiff::Timestamp::now(),
                similarity: 0.87,
                bbox: [0.1, 0.1, 0.4, 0.4],
                acknowledged_at: None,
            })
            .await
            .unwrap();
    }
    (identity.id, enrollment.id)
}

async fn matches(h: &Harness, query: &str) -> Vec<Value> {
    let res = h
        .client
        .get(&format!("/api/faces/matches?{query}"))
        .bearer(VIEWER)
        .send()
        .await;
    res.assert_status(200);
    res.json()
}

#[tokio::test]
async fn match_history_is_queryable_by_camera_and_by_identity() {
    let h = Harness::new().await;
    let camera = h.camera("door").await;
    let footage = (RecordingId::new(), SegmentId::new());
    let (identity, _) = seed(&h, camera, "alice", 3, Some(footage)).await;
    seed(&h, camera, "bob", 2, None).await;

    assert_eq!(matches(&h, &format!("camera_id={camera}")).await.len(), 5);
    let by_identity = matches(&h, &format!("identity_id={identity}")).await;
    assert_eq!(by_identity.len(), 3);
    // Resolving a match to its footage is the point of the history.
    assert_eq!(by_identity[0]["identity_name"], "alice");
    assert_eq!(by_identity[0]["recording_id"], footage.0.to_string());
    assert_eq!(by_identity[0]["segment_id"], footage.1.to_string());
    assert_eq!(
        matches(&h, &format!("camera_id={camera}&limit=2"))
            .await
            .len(),
        2
    );
    h.client.assert_conformance();
}

/// An unfiltered scan of every match ever recorded is not offered.
#[tokio::test]
async fn match_history_requires_exactly_one_filter() {
    let h = Harness::new().await;
    let camera = h.camera("door").await;
    let (identity, _) = seed(&h, camera, "alice", 1, None).await;
    for query in [
        String::new(),
        format!("camera_id={camera}&identity_id={identity}"),
    ] {
        h.client
            .get(&format!("/api/faces/matches?{query}"))
            .bearer(VIEWER)
            .send()
            .await
            .assert_problem(400, &format!("{PROBLEM_BASE}bad-request"));
    }
    h.client.assert_conformance();
}

#[tokio::test]
async fn enrolling_creates_or_joins_an_identity_and_is_audited() {
    let h = Harness::new().await;
    let res = h
        .client
        .post("/api/faces/enrollments")
        .bearer(ADMIN)
        .json(&json!({ "name": "carol", "photos": [PHOTO] }))
        .send()
        .await;
    res.assert_status(200);
    let identity: Value = res.json();
    assert_eq!(identity["name"], "carol");
    let id = identity["id"].as_str().unwrap().to_owned();

    let res = h
        .client
        .post("/api/faces/enrollments")
        .bearer(ADMIN)
        .json(&json!({ "identity_id": id, "name": "ignored", "photos": [PHOTO] }))
        .send()
        .await;
    res.assert_status(200);
    assert_eq!(res.json::<Value>()["id"], id.as_str());

    let identities: Vec<Value> = h
        .client
        .get("/api/faces/identities")
        .bearer(VIEWER)
        .send()
        .await
        .json();
    assert_eq!(identities.len(), 1);

    h.client
        .post("/api/faces/enrollments")
        .bearer(ADMIN)
        .json(&json!({ "identity_id": FaceIdentityId::new(), "name": "x", "photos": [PHOTO] }))
        .send()
        .await
        .assert_problem(404, &format!("{PROBLEM_BASE}not-found"));
    let id: FaceIdentityId = id.parse().unwrap();
    let stored = h
        .infra
        .repos
        .faces
        .list_enrollments_for_identity(id)
        .await
        .unwrap();
    assert_eq!(stored.len(), 2);
    for enrollment in stored {
        assert_eq!(enrollment.embedding, embedding());
        assert_eq!(enrollment.source_storage_key, None, "no photo is kept");
    }
    let audit = h.infra.repos.audit.list(None, None, 10, 0).await.unwrap();
    assert_eq!(audit.len(), 2);
    assert!(audit.iter().all(|a| a.action == "face.enroll"));
    h.client.assert_conformance();
}

/// An enrollment request by the admin.
async fn enroll(h: &Harness, body: Value) -> kynos::test::TestResponse {
    h.client
        .post("/api/faces/enrollments")
        .bearer(ADMIN)
        .json(&body)
        .send()
        .await
}

/// Nobody was created or enrolled, and nothing was audited.
async fn assert_nothing_enrolled(h: &Harness) {
    let faces = &h.infra.repos.faces;
    assert!(faces.list_identities(10, 0).await.unwrap().is_empty());
    assert!(faces.list_enrollments().await.unwrap().is_empty());
    let audit = h.infra.repos.audit.list(None, None, 10, 0).await.unwrap();
    assert!(audit.is_empty());
}

#[tokio::test]
async fn several_photos_enroll_one_person_together() {
    let h = Harness::new().await;
    let res = enroll(&h, json!({ "name": " carol ", "photos": [PHOTO, PHOTO] })).await;
    res.assert_status(200);
    assert_eq!(res.json::<Value>()["name"], "carol");
    let stored = h.infra.repos.faces.list_enrollments().await.unwrap();
    assert_eq!(stored.len(), 2);
    assert_eq!(stored[0].identity_id, stored[1].identity_id);
    h.client.assert_conformance();
}

/// A taken name is a conflict, not a second person or more photos of the
/// first, and leaves no enrollment behind.
#[tokio::test]
async fn a_taken_name_enrolls_nobody() {
    let h = Harness::new().await;
    seed(&h, h.camera("door").await, "carol", 0, None).await;
    enroll(&h, json!({ "name": "carol", "photos": [PHOTO, PHOTO] }))
        .await
        .assert_problem(409, &format!("{PROBLEM_BASE}conflict"));
    let faces = &h.infra.repos.faces;
    assert_eq!(faces.list_identities(10, 0).await.unwrap().len(), 1);
    assert_eq!(faces.list_enrollments().await.unwrap().len(), 1);
    h.client.assert_conformance();
}

/// A photo without exactly one face is refused by its number, and the good
/// photo before it is not enrolled either.
#[tokio::test]
async fn a_photo_of_no_face_or_several_refuses_the_whole_request() {
    for (faces, detail) in [
        (0, "photo 2: no face was found"),
        (
            2,
            "photo 2: 2 faces were found; crop the photo to the one to enroll",
        ),
    ] {
        let h = Harness::with(Options {
            enroller: Some(enroller(&[1, faces])),
            ..Options::default()
        })
        .await;
        let res = enroll(&h, json!({ "name": "carol", "photos": [PHOTO, PHOTO] })).await;
        res.assert_problem(422, &format!("{PROBLEM_BASE}unprocessable"));
        assert_eq!(res.problem().detail.as_deref(), Some(detail));
        assert_nothing_enrolled(&h).await;
        h.client.assert_conformance();
    }
}

#[tokio::test]
async fn an_unreadable_photo_is_refused() {
    let h = Harness::new().await;
    let res = enroll(
        &h,
        json!({ "name": "carol", "photos": ["bm90IGEgcGhvdG8="] }),
    )
    .await;
    res.assert_problem(422, &format!("{PROBLEM_BASE}unprocessable"));
    assert_eq!(
        res.problem().detail.as_deref(),
        Some("photo 1: not a readable JPEG or PNG image")
    );
    for body in [
        json!({ "name": "carol", "photos": ["not base64!"] }),
        json!({ "name": "carol", "photos": [] }),
        json!({ "name": "carol", "photos": vec![PHOTO; 11] }),
        json!({ "name": "  ", "photos": [PHOTO] }),
    ] {
        enroll(&h, body)
            .await
            .assert_problem(400, &format!("{PROBLEM_BASE}bad-request"));
    }
    assert_nothing_enrolled(&h).await;
    h.client.assert_conformance();
}

/// The embedding input is gone: a request that still sends one is refused,
/// not enrolled from it.
#[tokio::test]
async fn an_embedding_is_not_accepted() {
    let h = Harness::new().await;
    let status = enroll(&h, json!({ "name": "carol", "embedding": embedding() }))
        .await
        .status();
    assert!((400..500).contains(&status.as_u16()), "{status}");
    assert_nothing_enrolled(&h).await;
}

#[tokio::test]
async fn enrolling_without_the_face_models_is_unavailable() {
    let h = Harness::with(Options {
        enroller: None,
        ..Options::default()
    })
    .await;
    enroll(&h, json!({ "name": "carol", "photos": [PHOTO] }))
        .await
        .assert_problem(503, &format!("{PROBLEM_BASE}unavailable"));
    assert_nothing_enrolled(&h).await;
    h.client.assert_conformance();
}

#[tokio::test]
async fn renaming_changes_the_name_matches_report_and_refuses_blank() {
    let h = Harness::new().await;
    let camera = h.camera("door").await;
    let (identity, _) = seed(&h, camera, "alice", 1, None).await;
    let path = format!("/api/faces/identities/{identity}");

    let res = h
        .client
        .patch(&path)
        .bearer(ADMIN)
        .json(&json!({ "name": "  Alice Smith  ", "description": "neighbour" }))
        .send()
        .await;
    res.assert_status(200);
    assert_eq!(res.json::<Value>()["name"], "Alice Smith");
    let history = matches(&h, &format!("identity_id={identity}")).await;
    assert_eq!(history[0]["identity_name"], "Alice Smith");

    let res = h
        .client
        .patch(&path)
        .bearer(ADMIN)
        .json(&json!({ "name": "   " }))
        .send()
        .await;
    res.assert_problem(400, &format!("{PROBLEM_BASE}bad-request"));
    assert_eq!(
        res.problem().detail.as_deref(),
        Some("name must not be empty")
    );
    h.client.assert_conformance();
}

/// Deleting one bad enrollment leaves the person, and their history, in
/// place; deleting the identity erases both.
#[tokio::test]
async fn deleting_an_enrollment_keeps_the_identity_and_deleting_it_erases() {
    let h = Harness::new().await;
    let camera = h.camera("door").await;
    let (identity, enrollment) = seed(&h, camera, "alice", 2, None).await;

    h.client
        .delete(&format!("/api/faces/enrollments/{enrollment}"))
        .bearer(ADMIN)
        .send()
        .await
        .assert_status(204);
    assert!(
        h.infra
            .repos
            .faces
            .get_identity(identity)
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(
        matches(&h, &format!("identity_id={identity}")).await.len(),
        2
    );

    h.client
        .delete(&format!("/api/faces/identities/{identity}"))
        .bearer(ADMIN)
        .send()
        .await
        .assert_status(204);
    assert!(
        h.infra
            .repos
            .faces
            .get_identity(identity)
            .await
            .unwrap()
            .is_none()
    );
    assert!(matches(&h, &format!("camera_id={camera}")).await.is_empty());
    let actions: Vec<_> = h
        .infra
        .repos
        .audit
        .list(None, None, 10, 0)
        .await
        .unwrap()
        .into_iter()
        .map(|a| a.action)
        .collect();
    assert!(actions.contains(&"face.enrollment.delete".to_owned()));
    assert!(actions.contains(&"face.delete".to_owned()));
    h.client.assert_conformance();
}

/// Every write to the face index is admin-gated.
#[tokio::test]
async fn face_writes_require_admin() {
    let h = Harness::new().await;
    let camera = h.camera("door").await;
    let (identity, enrollment) = seed(&h, camera, "alice", 0, None).await;
    let c = &h.client;
    for res in [
        c.post("/api/faces/enrollments")
            .bearer(VIEWER)
            .json(&json!({ "name": "x", "photos": [PHOTO] }))
            .send()
            .await,
        c.patch(&format!("/api/faces/identities/{identity}"))
            .bearer(VIEWER)
            .json(&json!({ "name": "x" }))
            .send()
            .await,
        c.delete(&format!("/api/faces/identities/{identity}"))
            .bearer(VIEWER)
            .send()
            .await,
        c.delete(&format!("/api/faces/enrollments/{enrollment}"))
            .bearer(VIEWER)
            .send()
            .await,
    ] {
        res.assert_status(403);
    }
    assert_eq!(
        h.infra
            .repos
            .faces
            .get_identity(identity)
            .await
            .unwrap()
            .unwrap()
            .name,
        "alice"
    );
    h.client.assert_conformance();
}
