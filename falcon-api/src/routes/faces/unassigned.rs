//! `/api/faces/unassigned`: the kept faces of people not recognised, and
//! enrolling somebody from them (adr/0074). For administrators only, as
//! these are people who never enrolled.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use falcon_core::{FaceEnrollmentId, FaceIdentityId, UnassignedFaceId};
use falcon_vision::cosine_similarity;
use jiff::Timestamp;
use kynos::extract::body::binary::Binary;
use kynos::prelude::*;
use kynos::response::headers::WithHeaders;
use uuid::Uuid;

use super::{identity, refresh_matcher};
use crate::context::ApiContext;
use crate::error::ApiError;
use crate::routes::record_audit;
use crate::routes::stills::{ImageCaching, Jpeg};
use crate::security::{Admin, Caller, principal};
use crate::types::{AssignFaces, FaceIdentity, UnassignedFace, UnassignedFaceGroup};

/// Most faces one request assigns.
const MAX_FACES: usize = 10;

/// What `/faces/unassigned/{face_id}` captures.
#[derive(Debug, Schema, PathParams)]
pub(crate) struct UnassignedFacePath {
    pub face_id: Uuid,
}

fn not_found() -> ApiError {
    ApiError::NotFound("unassigned face not found".into())
}

async fn kept(api: &ApiContext) -> Result<Vec<falcon_core::UnassignedFace>, ApiError> {
    api.face_memory
        .list()
        .await
        .map_err(|e| ApiError::internal("read the unassigned faces", &e))
}

/// Put `faces` alike into groups: each joins the first group whose first
/// face is at least `threshold` similar to it, or starts one. The order of
/// `faces` is kept, within groups and among their first faces.
fn grouped(
    faces: Vec<falcon_core::UnassignedFace>,
    threshold: f32,
) -> Vec<Vec<falcon_core::UnassignedFace>> {
    let mut groups: Vec<Vec<falcon_core::UnassignedFace>> = Vec::new();
    for face in faces {
        let alike = groups.iter_mut().find(|group| {
            group.first().is_some_and(|first| {
                cosine_similarity(&first.embedding, &face.embedding) >= threshold
            })
        });
        match alike {
            Some(group) => group.push(face),
            None => groups.push(vec![face]),
        }
    }
    groups
}

/// Lists the kept faces of people who were not recognised, those that look
/// alike together. The groups are a suggestion: look at the images before
/// enrolling somebody from them.
///
/// Empty unless `face.memory_enabled` is set.
#[kynos::get("/faces/unassigned")]
pub(crate) async fn list_unassigned_faces(
    _caller: Scoped<Caller, Admin>,
    Inject(api): Inject<Arc<ApiContext>>,
) -> Result<Json<Vec<UnassignedFaceGroup>>, ApiError> {
    let faces = kept(&api).await?;
    let settings = api.repositories.settings.get().await?.settings;
    let threshold = settings.face.match_threshold;
    // Up to a thousand faces, each compared with every group.
    let groups = tokio::task::spawn_blocking(move || grouped(faces, threshold))
        .await
        .map_err(|e| ApiError::internal("group the unassigned faces", &e))?;
    Ok(Json(
        groups
            .into_iter()
            .map(|faces| UnassignedFaceGroup {
                faces: faces.into_iter().map(UnassignedFace::from).collect(),
            })
            .collect(),
    ))
}

/// The JPEG of a kept face, cropped and turned upright.
#[kynos::get("/faces/unassigned/{face_id}/image")]
pub(crate) async fn unassigned_face_image(
    _caller: Scoped<Caller, Admin>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<UnassignedFacePath>,
) -> Result<WithHeaders<Binary<Jpeg>, ImageCaching>, ApiError> {
    let jpeg = api
        .face_memory
        .thumbnail(UnassignedFaceId::from(path.face_id))
        .await
        .map_err(|e| ApiError::internal("read an unassigned face", &e))?
        .ok_or_else(not_found)?;
    Ok(WithHeaders::new(
        Binary::new(jpeg),
        ImageCaching {
            // A copy would outlive the face's retention.
            cache_control: "no-store".into(),
        },
    ))
}

/// Deletes a kept face without enrolling anybody. The sighting it came from
/// stays.
#[kynos::delete("/faces/unassigned/{face_id}")]
pub(crate) async fn delete_unassigned_face(
    caller: Scoped<Caller, Admin>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<UnassignedFacePath>,
) -> Result<NoContent, ApiError> {
    let user = principal(caller.into_inner());
    let id = UnassignedFaceId::from(path.face_id);
    if !api.repositories.unassigned_faces.delete(id).await? {
        return Err(not_found());
    }
    record_audit(
        &api,
        &user,
        "face.unassigned.delete",
        "unassigned_face",
        Some(id.to_string()),
    )
    .await;
    Ok(NoContent)
}

/// Enrolls a person from kept faces, into an existing identity or a new one,
/// and answers the identity they joined.
///
/// The faces' stored embeddings become enrollments, so the person is matched
/// from their next sighting on, and the kept faces are deleted. With any of
/// the faces gone it answers 404 and nobody is enrolled. Past sightings keep
/// their labels.
#[kynos::post("/faces/unassigned/enrollments")]
pub(crate) async fn assign_faces(
    caller: Scoped<Caller, Admin>,
    Inject(api): Inject<Arc<ApiContext>>,
    Json(input): Json<AssignFaces>,
) -> Result<Json<FaceIdentity>, ApiError> {
    let user = principal(caller.into_inner());
    if input.face_ids.is_empty() || input.face_ids.len() > MAX_FACES {
        return Err(ApiError::BadRequest(format!(
            "face_ids must name 1 to {MAX_FACES} faces"
        )));
    }
    let now = Timestamp::now();
    let (identity_id, created) = match input.identity_id.map(FaceIdentityId::from) {
        Some(id) => {
            identity(&api, id).await?;
            (id, None)
        }
        None => {
            let name = input.name.unwrap_or_default().trim().to_owned();
            if name.is_empty() {
                return Err(ApiError::BadRequest(
                    "a new identity needs a name; pass name or identity_id".into(),
                ));
            }
            let created = falcon_db::FaceIdentity {
                id: FaceIdentityId::new(),
                name,
                description: None,
                created_at: now,
                updated_at: now,
            };
            (created.id, Some(created))
        }
    };
    let mut embeddings: HashMap<_, _> = kept(&api)
        .await?
        .into_iter()
        .map(|face| (face.id, face.embedding))
        .collect();
    // Naming a face twice is naming it once.
    let chosen: Vec<UnassignedFaceId> = BTreeSet::from_iter(input.face_ids)
        .into_iter()
        .map(Into::into)
        .collect();
    let enrollments = chosen
        .iter()
        .map(|id| {
            Ok(falcon_db::FaceEnrollment {
                id: FaceEnrollmentId::new(),
                identity_id,
                embedding: embeddings.remove(id).ok_or_else(not_found)?,
                source_storage_key: None,
                created_at: now,
            })
        })
        .collect::<Result<Vec<_>, ApiError>>()?;
    api.repositories
        .faces
        .enroll(created.as_ref(), &enrollments, &chosen)
        .await?;
    refresh_matcher(&api, "assign_faces").await;
    record_audit(
        &api,
        &user,
        "face.assign",
        "face_identity",
        Some(identity_id.to_string()),
    )
    .await;
    Ok(Json(identity(&api, identity_id).await?))
}

#[cfg(test)]
#[allow(clippy::indexing_slicing)]
mod tests {
    use falcon_core::{CameraId, FaceSightingId};
    use proptest::prelude::*;

    use super::*;

    fn face(embedding: Vec<f32>) -> falcon_core::UnassignedFace {
        falcon_core::UnassignedFace {
            id: UnassignedFaceId::new(),
            sighting_id: FaceSightingId::new(),
            camera_id: CameraId::new(),
            seen_at: Timestamp::now(),
            embedding,
        }
    }

    proptest! {
        /// Every face is in one group, alike its first face, and no two
        /// groups begin with faces that belong together.
        #[test]
        fn groups_hold_every_face_once_with_its_likes(
            embeddings in prop::collection::vec(prop::collection::vec(-1.0f32..1.0, 3), 0..30),
            threshold in 0.1f32..0.95,
        ) {
            let faces: Vec<_> = embeddings.into_iter().map(face).collect();
            let groups = grouped(faces.clone(), threshold);
            let mut ids: Vec<_> = groups.iter().flatten().map(|f| f.id).collect();
            let mut all: Vec<_> = faces.iter().map(|f| f.id).collect();
            ids.sort();
            all.sort();
            prop_assert_eq!(ids, all);
            let firsts: Vec<_> = groups.iter().filter_map(|g| g.first()).collect();
            prop_assert_eq!(firsts.len(), groups.len());
            for (i, group) in groups.iter().enumerate() {
                let alike = |a: &falcon_core::UnassignedFace, b: &falcon_core::UnassignedFace| {
                    cosine_similarity(&a.embedding, &b.embedding) >= threshold
                };
                for member in group.iter().skip(1) {
                    prop_assert!(alike(firsts[i], member));
                }
                for earlier in &firsts[..i] {
                    prop_assert!(!alike(earlier, firsts[i]));
                }
            }
        }
    }
}
