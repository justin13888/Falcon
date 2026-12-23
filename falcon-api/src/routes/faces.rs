//! `/api/faces`: enrolled identities, their enrollments, and the matches
//! against them.
//!
//! Every write that changes what can match refreshes the face matcher after
//! it commits, so the change applies without a restart (cv/face.md
//! freshness contract).

use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use falcon_core::{FaceEnrollmentId, FaceIdentityId};
use falcon_vision::EnrollError;
use jiff::Timestamp;
use kynos::prelude::*;
use uuid::Uuid;

use super::{Page, record_audit};
use crate::auth::CameraAccess;
use crate::context::ApiContext;
use crate::error::ApiError;
use crate::security::{Admin, Caller, View, principal};
use crate::types::{EnrollFace, FaceIdentity, FaceMatch, RenameFaceIdentity};

/// Most photos one request enrolls.
const MAX_PHOTOS: usize = 10;

/// What `/faces/identities/{identity_id}` captures.
#[derive(Debug, Schema, PathParams)]
pub(crate) struct IdentityPath {
    pub identity_id: Uuid,
}

/// What `/faces/enrollments/{enrollment_id}` captures.
#[derive(Debug, Schema, PathParams)]
pub(crate) struct EnrollmentPath {
    pub enrollment_id: Uuid,
}

/// Whose matches to list: exactly one of `camera_id` and `identity_id`.
#[derive(Debug, Default, Schema, QueryParams)]
pub(crate) struct MatchQuery {
    pub camera_id: Option<Uuid>,
    pub identity_id: Option<Uuid>,
    /// Rows to return: 50 when absent, at most 500.
    pub limit: Option<u32>,
    /// Rows to skip: 0 when absent.
    pub offset: Option<u32>,
}

/// Refresh the matcher after a committed write. Best-effort: the write
/// stands, and the periodic refresh reconciles within one interval.
async fn refresh_matcher(api: &ApiContext, trigger: &str) {
    if let Err(e) = api.matcher.refresh().await {
        tracing::warn!(error = %e, trigger, "face matcher refresh after a write failed");
    }
}

async fn identity(api: &ApiContext, id: FaceIdentityId) -> Result<FaceIdentity, ApiError> {
    api.repositories
        .faces
        .get_identity(id)
        .await?
        .map(FaceIdentity::from)
        .ok_or_else(|| ApiError::NotFound("face identity not found".into()))
}

/// Lists face identities by name.
#[kynos::get("/faces/identities")]
pub(crate) async fn list_face_identities(
    _caller: Scoped<Caller, View>,
    Inject(api): Inject<Arc<ApiContext>>,
    Query(page): Query<Page>,
) -> Result<Json<Vec<FaceIdentity>>, ApiError> {
    let rows = api
        .repositories
        .faces
        .list_identities(page.limit(), page.offset())
        .await?;
    Ok(Json(rows.into_iter().map(FaceIdentity::from).collect()))
}

/// The embedding of the one face in each photo (adr/0073).
async fn embed_photos(api: &ApiContext, photos: &[String]) -> Result<Vec<Vec<f32>>, ApiError> {
    let Some(enroller) = &api.enroller else {
        return Err(ApiError::Unavailable(
            "face recognition is off or its models are not installed".into(),
        ));
    };
    let mut embeddings = Vec::with_capacity(photos.len());
    for (photo, number) in photos.iter().zip(1..) {
        let file = STANDARD
            .decode(photo)
            .map_err(|_| ApiError::BadRequest(format!("photo {number}: not base64")))?;
        let embedding = enroller
            .embed_photo(file.into())
            .await
            .map_err(|e| match e {
                EnrollError::Model(e) => ApiError::internal("embed an enrollment photo", &e),
                e => ApiError::Unprocessable(format!("photo {number}: {e}")),
            })?;
        embeddings.push(embedding);
    }
    Ok(embeddings)
}

/// Enrolls a person from photos, into an existing identity or a new one, and
/// answers the identity they joined.
///
/// Each photo must show exactly one face. One that does not
/// answers 422 and nothing is enrolled. Only the faces' embeddings are
/// stored, never the photos. Answers 503 while face recognition is off or
/// its models are missing.
#[kynos::post("/faces/enrollments")]
pub(crate) async fn enroll_face(
    caller: Scoped<Caller, Admin>,
    Inject(api): Inject<Arc<ApiContext>>,
    Json(input): Json<EnrollFace>,
) -> Result<Json<FaceIdentity>, ApiError> {
    let user = principal(caller.into_inner());
    if input.photos.is_empty() || input.photos.len() > MAX_PHOTOS {
        return Err(ApiError::BadRequest(format!(
            "photos must hold 1 to {MAX_PHOTOS} photos"
        )));
    }
    let name = input.name.trim().to_owned();
    let existing = input.identity_id.map(FaceIdentityId::from);
    match existing {
        Some(id) => {
            identity(&api, id).await?;
        }
        None if name.is_empty() => {
            return Err(ApiError::BadRequest("name must not be empty".into()));
        }
        None => {}
    }
    // Every photo is judged before anything is written.
    let embeddings = embed_photos(&api, &input.photos).await?;
    let now = Timestamp::now();
    let identity_id = match existing {
        Some(id) => id,
        None => {
            let row = falcon_db::FaceIdentity {
                id: FaceIdentityId::new(),
                name,
                description: None,
                created_at: now,
                updated_at: now,
            };
            api.repositories.faces.create_identity(&row).await?;
            row.id
        }
    };
    for embedding in embeddings {
        api.repositories
            .faces
            .add_enrollment(&falcon_db::FaceEnrollment {
                id: FaceEnrollmentId::new(),
                identity_id,
                embedding,
                source_storage_key: None,
                created_at: now,
            })
            .await?;
    }
    refresh_matcher(&api, "enroll_face").await;
    record_audit(
        &api,
        &user,
        "face.enroll",
        "face_identity",
        Some(identity_id.to_string()),
    )
    .await;
    Ok(Json(identity(&api, identity_id).await?))
}

/// Renames a face identity and replaces its description. Its embeddings are
/// untouched, so matching is unaffected.
#[kynos::patch("/faces/identities/{identity_id}")]
pub(crate) async fn rename_face_identity(
    caller: Scoped<Caller, Admin>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<IdentityPath>,
    Json(input): Json<RenameFaceIdentity>,
) -> Result<Json<FaceIdentity>, ApiError> {
    let user = principal(caller.into_inner());
    let id = FaceIdentityId::from(path.identity_id);
    let name = input.name.trim().to_owned();
    if name.is_empty() {
        return Err(ApiError::BadRequest("name must not be empty".into()));
    }
    api.repositories
        .faces
        .rename_identity(id, name, input.description)
        .await?;
    record_audit(
        &api,
        &user,
        "face.rename",
        "face_identity",
        Some(id.to_string()),
    )
    .await;
    Ok(Json(identity(&api, id).await?))
}

/// Deletes a face identity with its enrollments and its match history.
#[kynos::delete("/faces/identities/{identity_id}")]
pub(crate) async fn delete_face_identity(
    caller: Scoped<Caller, Admin>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<IdentityPath>,
) -> Result<NoContent, ApiError> {
    let user = principal(caller.into_inner());
    let id = FaceIdentityId::from(path.identity_id);
    api.repositories.faces.delete_identity(id).await?;
    refresh_matcher(&api, "delete_face_identity").await;
    record_audit(
        &api,
        &user,
        "face.delete",
        "face_identity",
        Some(id.to_string()),
    )
    .await;
    Ok(NoContent)
}

/// Deletes one enrollment, leaving its identity in place.
///
/// This corrects future matching; it is not an erasure. The matches the
/// enrollment already produced stay listed, naming an enrollment that no
/// longer exists. Erasing a person is deleting the identity.
#[kynos::delete("/faces/enrollments/{enrollment_id}")]
pub(crate) async fn delete_face_enrollment(
    caller: Scoped<Caller, Admin>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<EnrollmentPath>,
) -> Result<NoContent, ApiError> {
    let user = principal(caller.into_inner());
    let id = FaceEnrollmentId::from(path.enrollment_id);
    api.repositories.faces.delete_enrollment(id).await?;
    refresh_matcher(&api, "delete_face_enrollment").await;
    record_audit(
        &api,
        &user,
        "face.enrollment.delete",
        "face_enrollment",
        Some(id.to_string()),
    )
    .await;
    Ok(NoContent)
}

/// Lists face matches, newest first, for one camera or one identity.
///
/// Exactly one of `camera_id` and `identity_id` is required: an unfiltered
/// scan of every match ever recorded is not offered.
#[kynos::get("/faces/matches")]
pub(crate) async fn list_face_matches(
    caller: Scoped<Caller, View>,
    Inject(api): Inject<Arc<ApiContext>>,
    Query(query): Query<MatchQuery>,
) -> Result<Json<Vec<FaceMatch>>, ApiError> {
    let page = Page {
        limit: query.limit,
        offset: query.offset,
    };
    let (limit, offset) = (page.limit(), page.offset());
    let caller = principal(caller.into_inner());
    let faces = &api.repositories.faces;
    let rows = match (query.camera_id, query.identity_id) {
        (Some(camera), None) => {
            super::require_camera(&caller, camera.into())?;
            faces
                .list_matches_for_camera(camera.into(), limit, offset)
                .await?
        }
        (None, Some(identity)) => {
            // An identity's matches span every camera: one page cannot be
            // narrowed to some cameras and stay a full page.
            if caller.cameras != CameraAccess::All {
                return Err(ApiError::Forbidden(
                    "listing by identity_id needs access to every camera; pass camera_id".into(),
                ));
            }
            faces
                .list_matches_for_identity(identity.into(), limit, offset)
                .await?
        }
        (Some(_), Some(_)) => {
            return Err(ApiError::BadRequest(
                "pass camera_id or identity_id, not both".into(),
            ));
        }
        (None, None) => {
            return Err(ApiError::BadRequest(
                "one of camera_id or identity_id is required".into(),
            ));
        }
    };
    Ok(Json(rows.into_iter().map(FaceMatch::from).collect()))
}
