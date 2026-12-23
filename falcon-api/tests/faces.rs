//! `/api/faces`: identities, enrollments, and the match history that
//! resolves a past match to its footage.

#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

mod support;

use bytes::Bytes;
use falcon_api::PROBLEM_BASE;
use falcon_core::{
    CameraId, EventId, FaceEnrollmentId, FaceIdentityId, FaceLabel, FaceSightingId,
    FaceSightingRow, RecordingId, ReviewItemId, SegmentId, UnassignedFace, UnassignedFaceId,
};
use falcon_db::{FaceEnrollment, FaceIdentity, FaceMatchRow};
use serde_json::{Value, json};
use support::photos::{PHOTO, embedding, enroller};
use support::{ADMIN, Harness, OPERATOR, Options, VIEWER};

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

/// Keep a face of `camera`, seen `ago` seconds ago, and return its id.
async fn keep(h: &Harness, camera: CameraId, embedding: &[f32], ago: i64) -> String {
    let face = UnassignedFace {
        id: UnassignedFaceId::new(),
        sighting_id: FaceSightingId::new(),
        camera_id: camera,
        seen_at: jiff::Timestamp::now() - jiff::SignedDuration::from_secs(ago),
        embedding: embedding.to_vec(),
    };
    let memory = &h.api.context().face_memory;
    memory
        .remember(&face, Bytes::from_static(b"\xff\xd8 a face"))
        .await
        .unwrap();
    face.id.to_string()
}

/// The ids of the kept faces, by group.
async fn groups(h: &Harness) -> Vec<Vec<String>> {
    let res = h
        .client
        .get("/api/faces/unassigned")
        .bearer(ADMIN)
        .send()
        .await;
    res.assert_status(200);
    let groups: Vec<Value> = res.json();
    groups
        .iter()
        .map(|group| {
            let faces = group["faces"].as_array().unwrap();
            faces
                .iter()
                .map(|f| f["id"].as_str().unwrap().to_owned())
                .collect()
        })
        .collect()
}

async fn assign(h: &Harness, body: Value) -> kynos::test::TestResponse {
    h.client
        .post("/api/faces/unassigned/enrollments")
        .bearer(ADMIN)
        .json(&body)
        .send()
        .await
}

/// Issue 79: faces Falcon kept are listed, alike ones together, and enroll
/// a person without any face model running. The person matches at once, and
/// no longer once the sample is removed.
#[tokio::test]
async fn a_kept_face_enrolls_a_person() {
    let h = Harness::with(Options {
        enroller: None,
        ..Options::default()
    })
    .await;
    let camera = h.camera("door").await;
    let (ann, bob) = ([1.0, 0.0, 0.0], [0.0, 1.0, 0.0]);
    let old = keep(&h, camera, &ann, 30).await;
    let other = keep(&h, camera, &bob, 20).await;
    let new = keep(&h, camera, &[0.9, 0.0, 0.1], 10).await;
    assert_eq!(
        groups(&h).await,
        [vec![new.clone(), old.clone()], vec![other.clone()]]
    );
    let image = h
        .client
        .get(&format!("/api/faces/unassigned/{new}/image"))
        .bearer(ADMIN)
        .send()
        .await;
    image.assert_status(200);
    image.assert_header("cache-control", "no-store");
    assert_eq!(&image.bytes()[..], b"\xff\xd8 a face");

    let matcher = h.api.context().matcher.clone();
    assert_eq!(matcher.match_face(&ann).await.unwrap().matched(), None);
    let res = assign(&h, json!({ "name": " Ann ", "face_ids": [old, new, new] })).await;
    res.assert_status(200);
    let person: Value = res.json();
    assert_eq!(person["name"], "Ann");
    assert_eq!(groups(&h).await, [vec![other.clone()]], "used up");
    let found = matcher.match_face(&ann).await.unwrap().matched().unwrap();
    assert_eq!(found.identity_id.to_string(), person["id"]);
    let faces = &h.infra.repos.faces;
    let enrolled = faces.list_enrollments().await.unwrap();
    assert_eq!(enrolled.len(), 2, "a face named twice is one sample");

    // An existing person gains from another face, and loses by a removal.
    assign(
        &h,
        json!({ "identity_id": person["id"], "face_ids": [other] }),
    )
    .await
    .assert_status(200);
    let found = matcher.match_face(&bob).await.unwrap().matched().unwrap();
    assert_eq!(found.identity_id.to_string(), person["id"]);
    h.client
        .delete(&format!("/api/faces/enrollments/{}", found.enrollment_id))
        .bearer(ADMIN)
        .send()
        .await
        .assert_status(204);
    assert_eq!(matcher.match_face(&bob).await.unwrap().matched(), None);
    assert!(matcher.match_face(&ann).await.unwrap().matched().is_some());

    let audit = h.infra.repos.audit.list(None, None, 50, 0).await.unwrap();
    assert_eq!(
        audit.iter().filter(|e| e.action == "face.assign").count(),
        2
    );
    h.client.assert_conformance();
}

/// A request that cannot be met in full enrolls nobody and uses no face.
#[tokio::test]
async fn an_assignment_that_cannot_be_met_changes_nothing() {
    let h = Harness::new().await;
    let camera = h.camera("door").await;
    seed(&h, camera, "Ann", 0, None).await;
    let face = keep(&h, camera, &[0.0, 1.0], 0).await;
    let gone = UnassignedFaceId::new().to_string();
    let many = vec![face.clone(); 11];
    for (body, status) in [
        (json!({ "name": "Bob", "face_ids": [] }), 400),
        (json!({ "name": "Bob", "face_ids": many }), 400),
        (json!({ "name": "  ", "face_ids": [face] }), 400),
        (json!({ "face_ids": [face] }), 400),
        (json!({ "name": "Ann", "face_ids": [face] }), 409),
        (json!({ "name": "Bob", "face_ids": [face, gone] }), 404),
        (json!({ "identity_id": gone, "face_ids": [face] }), 404),
    ] {
        let res = assign(&h, body.clone()).await;
        assert_eq!(res.status().as_u16(), status, "{body}");
    }
    let faces = &h.infra.repos.faces;
    assert_eq!(faces.list_identities(10, 0).await.unwrap().len(), 1);
    assert_eq!(faces.list_enrollments().await.unwrap().len(), 1);
    assert_eq!(groups(&h).await, [[face.clone()]]);

    for expected in [204, 404] {
        let res = h
            .client
            .delete(&format!("/api/faces/unassigned/{face}"))
            .bearer(ADMIN)
            .send()
            .await;
        assert_eq!(res.status().as_u16(), expected);
    }
    assert!(groups(&h).await.is_empty());
    h.client.assert_conformance();
}

/// adr/0074: whoever is not enrolled is for administrators to see.
#[tokio::test]
async fn kept_faces_are_for_administrators() {
    let h = Harness::new().await;
    let camera = h.camera("door").await;
    let face = keep(&h, camera, &[1.0], 0).await;
    for token in [VIEWER, OPERATOR] {
        let path = format!("/api/faces/unassigned/{face}");
        for request in [
            h.client.get("/api/faces/unassigned"),
            h.client.get(&format!("{path}/image")),
            h.client.delete(&path),
            h.client
                .post("/api/faces/unassigned/enrollments")
                .json(&json!({ "name": "Bob", "face_ids": [face] })),
        ] {
            request.bearer(token).send().await.assert_status(403);
        }
    }
    assert_eq!(groups(&h).await, [[face]]);
    h.client.assert_conformance();
}

/// Faces seen are listed for the cameras a caller may see, by label and by
/// review item, whether or not anybody was recognised.
#[tokio::test]
async fn sightings_are_listed_by_label_and_camera() {
    let h = Harness::new().await;
    let (door, yard) = (h.camera("door").await, h.camera("yard").await);
    let (ann, _) = seed(&h, door, "Ann", 0, None).await;
    let base: jiff::Timestamp = "2026-03-01T12:00:00Z".parse().unwrap();
    let mut rows = Vec::new();
    for (i, (camera_id, label, identity_id)) in [
        (door, FaceLabel::Known, Some(ann)),
        (door, FaceLabel::CantTell, None),
        (yard, FaceLabel::Unknown, None),
    ]
    .into_iter()
    .enumerate()
    {
        let row = FaceSightingRow {
            id: FaceSightingId::new(),
            camera_id,
            recording_id: None,
            segment_id: None,
            review_item_id: Some(ReviewItemId::new()),
            occurred_at: base + jiff::SignedDuration::from_secs(i as i64),
            label,
            identity_id,
            confidence: 0.6,
            bbox: [1.0, 2.0, 3.0, 4.0],
        };
        let sightings = &h.infra.repos.face_sightings;
        sightings.record(&row).await.unwrap();
        rows.push(row);
    }
    let (user, limited) = h.account("dora", falcon_db::Role::Viewer).await;
    h.grant(user, &[door]).await;
    let review_item = rows[1].review_item_id.unwrap();
    for (token, query, expected) in [
        (VIEWER, String::new(), vec![2, 1, 0]),
        (VIEWER, "?label=cant_tell".into(), vec![1]),
        (VIEWER, format!("?camera_id={yard}"), vec![2]),
        (VIEWER, format!("?review_item_id={review_item}"), vec![1]),
        (VIEWER, "?limit=1&offset=1".into(), vec![1]),
        (VIEWER, "?since=2026-03-01T12:00:02Z".into(), vec![2]),
        (&*limited, String::new(), vec![1, 0]),
        (&*limited, format!("?camera_id={yard}"), vec![]),
    ] {
        let res = h
            .client
            .get(&format!("/api/faces/sightings{query}"))
            .bearer(token)
            .send()
            .await;
        res.assert_status(200);
        let got: Vec<Value> = res.json();
        let ids: Vec<_> = got.iter().map(|s| s["id"].as_str().unwrap()).collect();
        let expected: Vec<_> = expected
            .iter()
            .map(|i: &usize| rows[*i].id.to_string())
            .collect();
        assert_eq!(ids, expected, "{query}");
        for sighting in &got {
            let known = sighting["label"] == "known";
            assert_eq!(sighting["identity_name"] == "Ann", known);
        }
    }
    h.client.assert_conformance();
}
