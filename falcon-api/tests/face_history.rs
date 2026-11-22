//! The historical face-match query and the identity-management mutations
//! ([api/graphql] face surface).
//!
//! Before these existed, `faceMatches` was a subscription and nothing else:
//! rows were written to `face_matches` and were unreachable unless a client
//! had happened to be subscribed the moment a match fired. Two `FaceRepo`
//! methods that could have served them had no caller anywhere in the
//! workspace.

#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::collections::HashMap;
use std::sync::Arc;

use async_graphql::{Request, Variables};
use falcon_api::{FalconSchema, GraphQLContext};
use falcon_core::{CameraId, EventId, FaceEnrollmentId, FaceIdentityId, RecordingId, SegmentId};
use falcon_db::{FaceEnrollment, FaceIdentity, FaceMatchRow, Repositories};
use falcon_live::HlsRegistry;
use serde_json::json;
use testkit::TestInfra;
use url::Url;

async fn setup(roles: &[&str]) -> (FalconSchema, Repositories, CameraId) {
    let infra = TestInfra::new().await.unwrap();
    let camera_id = CameraId::new();
    infra
        .insert_camera_row(&testkit::camera_row(camera_id, "face-cam"))
        .await
        .unwrap();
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
        config_zones: Arc::new(HashMap::new()),
    };
    let schema = falcon_api::build_schema()
        .data(gctx)
        .data(falcon_api::test_user("op", roles))
        .finish();
    (schema, infra.repos, camera_id)
}

/// One identity with one enrollment, plus `count` matches on `camera_id`.
async fn seed(
    repos: &Repositories,
    camera_id: CameraId,
    name: &str,
    count: usize,
    footage: Option<(RecordingId, SegmentId)>,
) -> (FaceIdentityId, FaceEnrollmentId) {
    let identity = FaceIdentity {
        id: FaceIdentityId::new(),
        name: name.to_owned(),
        description: None,
        created_at: jiff::Timestamp::now(),
        updated_at: jiff::Timestamp::now(),
    };
    repos.faces.create_identity(&identity).await.unwrap();
    let enrollment = FaceEnrollment {
        id: FaceEnrollmentId::new(),
        identity_id: identity.id,
        embedding: (0..512).map(|i| i as f32 * 0.001).collect(),
        source_storage_key: None,
        created_at: jiff::Timestamp::now(),
    };
    repos.faces.add_enrollment(&enrollment).await.unwrap();
    for _ in 0..count {
        repos
            .faces
            .record_match(&FaceMatchRow {
                id: EventId::new(),
                camera_id,
                recording_id: footage.map(|f| f.0),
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

const BY_CAMERA: &str = r"
    query Q($cameraId: ID!, $limit: Int) {
        faceMatches(cameraId: $cameraId, limit: $limit) {
            id identityName similarity recordingId segmentId
        }
    }
";

/// The gap this closes: a match that already happened must be readable.
#[tokio::test]
async fn historical_matches_are_queryable_by_camera() {
    let (schema, repos, camera_id) = setup(&["user"]).await;
    seed(&repos, camera_id, "Alice", 3, None).await;

    let resp = schema
        .execute(Request::new(BY_CAMERA).variables(Variables::from_json(
            json!({ "cameraId": camera_id.to_string() }),
        )))
        .await;
    assert!(resp.errors.is_empty(), "{:?}", resp.errors);
    let data = resp.data.into_json().unwrap();
    let rows = data["faceMatches"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0]["identityName"], "Alice");
}

#[tokio::test]
async fn historical_matches_are_queryable_by_identity() {
    let (schema, repos, camera_id) = setup(&["user"]).await;
    let (identity_id, _) = seed(&repos, camera_id, "Bob", 2, None).await;

    let resp = schema
        .execute(
            Request::new(
                r"query Q($identityId: ID!) {
                    faceMatches(identityId: $identityId) { id identityName }
                }",
            )
            .variables(Variables::from_json(
                json!({ "identityId": identity_id.to_string() }),
            )),
        )
        .await;
    assert!(resp.errors.is_empty(), "{:?}", resp.errors);
    let data = resp.data.into_json().unwrap();
    assert_eq!(data["faceMatches"].as_array().unwrap().len(), 2);
}

/// The linkage a face match now carries must survive the round trip, since
/// resolving a match to its footage is the point of querying history.
#[tokio::test]
async fn a_matchs_footage_linkage_survives_the_query() {
    let (schema, repos, camera_id) = setup(&["user"]).await;
    let recording_id = RecordingId::new();
    let segment_id = SegmentId::new();
    seed(
        &repos,
        camera_id,
        "Carol",
        1,
        Some((recording_id, segment_id)),
    )
    .await;

    let resp = schema
        .execute(Request::new(BY_CAMERA).variables(Variables::from_json(
            json!({ "cameraId": camera_id.to_string() }),
        )))
        .await;
    let data = resp.data.into_json().unwrap();
    let row = &data["faceMatches"][0];
    assert_eq!(row["recordingId"], recording_id.to_string());
    assert_eq!(row["segmentId"], segment_id.to_string());
}

/// An unfiltered scan of every match ever recorded is not a query this
/// schema offers; asking for one is a client error, not an empty page.
#[tokio::test]
async fn face_matches_requires_exactly_one_filter() {
    let (schema, repos, camera_id) = setup(&["user"]).await;
    let (identity_id, _) = seed(&repos, camera_id, "Dave", 1, None).await;

    let neither = schema.execute(Request::new("{ faceMatches { id } }")).await;
    assert!(!neither.errors.is_empty(), "no filter must be rejected");

    let both = schema
        .execute(
            Request::new(
                r"query Q($c: ID!, $i: ID!) {
                    faceMatches(cameraId: $c, identityId: $i) { id }
                }",
            )
            .variables(Variables::from_json(json!({
                "c": camera_id.to_string(),
                "i": identity_id.to_string(),
            }))),
        )
        .await;
    assert!(!both.errors.is_empty(), "both filters must be rejected");
}

/// The pagination policy is uniform across the schema; a history query that
/// ignored it could return an unbounded page.
#[tokio::test]
async fn face_matches_honours_the_limit_clamp() {
    let (schema, repos, camera_id) = setup(&["user"]).await;
    seed(&repos, camera_id, "Erin", 5, None).await;

    let resp = schema
        .execute(
            Request::new(BY_CAMERA).variables(Variables::from_json(json!({
                "cameraId": camera_id.to_string(),
                "limit": 2,
            }))),
        )
        .await;
    let data = resp.data.into_json().unwrap();
    assert_eq!(data["faceMatches"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn renaming_an_identity_changes_the_name_its_matches_report() {
    let (schema, repos, camera_id) = setup(&["admin"]).await;
    let (identity_id, _) = seed(&repos, camera_id, "Old Name", 1, None).await;

    let resp = schema
        .execute(
            Request::new(
                r"mutation M($id: ID!, $name: String!) {
                    renameFaceIdentity(id: $id, name: $name) { id name }
                }",
            )
            .variables(Variables::from_json(json!({
                "id": identity_id.to_string(),
                "name": "New Name",
            }))),
        )
        .await;
    assert!(resp.errors.is_empty(), "{:?}", resp.errors);

    let listed = schema
        .execute(Request::new(BY_CAMERA).variables(Variables::from_json(
            json!({ "cameraId": camera_id.to_string() }),
        )))
        .await;
    let data = listed.data.into_json().unwrap();
    assert_eq!(data["faceMatches"][0]["identityName"], "New Name");
}

#[tokio::test]
async fn renaming_rejects_an_empty_name() {
    let (schema, repos, camera_id) = setup(&["admin"]).await;
    let (identity_id, _) = seed(&repos, camera_id, "Keep", 0, None).await;

    let resp = schema
        .execute(
            Request::new(
                r"mutation M($id: ID!, $name: String!) {
                    renameFaceIdentity(id: $id, name: $name) { id }
                }",
            )
            .variables(Variables::from_json(json!({
                "id": identity_id.to_string(),
                "name": "   ",
            }))),
        )
        .await;
    assert!(
        !resp.errors.is_empty(),
        "whitespace-only name must be rejected"
    );
}

/// Deleting one bad enrollment must not require deleting the person: the
/// identity survives, so their other enrollments keep matching.
#[tokio::test]
async fn deleting_an_enrollment_leaves_its_identity_in_place() {
    let (schema, repos, camera_id) = setup(&["admin"]).await;
    let (identity_id, enrollment_id) = seed(&repos, camera_id, "Frank", 0, None).await;

    let resp = schema
        .execute(
            Request::new(r"mutation M($id: ID!) { deleteFaceEnrollment(id: $id) }").variables(
                Variables::from_json(json!({ "id": enrollment_id.to_string() })),
            ),
        )
        .await;
    assert!(resp.errors.is_empty(), "{:?}", resp.errors);

    assert!(
        repos
            .faces
            .get_identity(identity_id)
            .await
            .unwrap()
            .is_some(),
        "the identity must outlive one of its enrollments"
    );
    assert!(
        repos
            .faces
            .list_enrollments_for_identity(identity_id)
            .await
            .unwrap()
            .is_empty()
    );
}

/// Both mutations write to the face index, so both are admin-gated like
/// every other write in the schema.
#[tokio::test]
async fn the_new_mutations_are_admin_gated() {
    let (schema, repos, camera_id) = setup(&["user"]).await;
    let (identity_id, enrollment_id) = seed(&repos, camera_id, "Grace", 0, None).await;

    let rename = schema
        .execute(
            Request::new(
                r"mutation M($id: ID!, $name: String!) {
                    renameFaceIdentity(id: $id, name: $name) { id }
                }",
            )
            .variables(Variables::from_json(json!({
                "id": identity_id.to_string(),
                "name": "x",
            }))),
        )
        .await;
    assert!(!rename.errors.is_empty(), "rename must require admin");

    let delete = schema
        .execute(
            Request::new(r"mutation M($id: ID!) { deleteFaceEnrollment(id: $id) }").variables(
                Variables::from_json(json!({ "id": enrollment_id.to_string() })),
            ),
        )
        .await;
    assert!(!delete.errors.is_empty(), "delete must require admin");
}

// --- Discovery -------------------------------------------------------------

/// The probe makes the server emit traffic on the operator's network on
/// request, so it is admin-gated: a query any authenticated user could fire
/// is a multicast amplifier pointed at the camera VLAN.
#[tokio::test]
async fn discover_cameras_is_admin_gated() {
    let (schema, _repos, _camera_id) = setup(&["user"]).await;
    let resp = schema
        .execute(Request::new("{ discoverCameras { address } }"))
        .await;
    assert!(!resp.errors.is_empty(), "discovery must require admin");
}

/// `NoDiscovery` reports unavailability rather than an empty list. An
/// operator seeing "no cameras found" goes looking at switches and VLANs;
/// they should be told the server cannot probe at all.
#[tokio::test]
async fn discovery_unavailable_is_not_reported_as_an_empty_network() {
    let (schema, _repos, _camera_id) = setup(&["admin"]).await;
    let resp = schema
        .execute(Request::new("{ discoverCameras { address } }"))
        .await;
    assert!(
        !resp.errors.is_empty(),
        "an unavailable backend must not look like an empty network"
    );
    assert!(
        resp.errors[0].message.contains("not available"),
        "{:?}",
        resp.errors
    );
}
