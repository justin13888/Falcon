//! `/api/camera-groups` (adr/0049): named, ordered sets of cameras.
//!
//! Admins write groups; anyone with `view` reads them, each listing only
//! the members the caller may see. A group with no member the caller may
//! see answers 404 to a caller restricted to its grants, as an ungranted
//! camera does (adr/0039).

use std::collections::HashSet;
use std::sync::Arc;

use falcon_core::{CameraGroupId, CameraId};
use jiff::Timestamp;
use kynos::prelude::*;
use uuid::Uuid;

use super::{PREFIX, record_audit};
use crate::auth::{CameraAccess, Principal};
use crate::context::ApiContext;
use crate::error::ApiError;
use crate::security::{Admin, Caller, View, principal};
use crate::types::{CameraGroup, CameraGroupInput};

/// The longest group name, in characters.
const MAX_NAME: usize = 64;

/// The most cameras one group holds.
pub(crate) const MAX_MEMBERS: usize = 256;

/// What `/camera-groups/{group_id}` captures.
#[derive(Debug, Schema, PathParams)]
pub(crate) struct GroupPath {
    pub group_id: Uuid,
}

fn not_found() -> ApiError {
    ApiError::NotFound("camera group not found".into())
}

/// `group` as `caller` may see it: every member for a caller who sees
/// every camera; otherwise only granted members, and nothing at all when
/// none is granted.
pub(crate) fn visible(
    caller: &Principal,
    group: falcon_db::CameraGroup,
) -> Option<falcon_db::CameraGroup> {
    match &caller.cameras {
        CameraAccess::All => Some(group),
        CameraAccess::Only(granted) => {
            let cameras: Vec<CameraId> = group
                .cameras
                .iter()
                .copied()
                .filter(|c| granted.contains(c))
                .collect();
            (!cameras.is_empty()).then_some(falcon_db::CameraGroup { cameras, ..group })
        }
    }
}

/// Group `id` as `caller` may see it, its members narrowed to the
/// caller's grants; a group the caller may not see is a 404.
pub(crate) async fn load_visible(
    api: &ApiContext,
    caller: &Principal,
    id: CameraGroupId,
) -> Result<falcon_db::CameraGroup, ApiError> {
    api.repositories
        .camera_groups
        .get(id)
        .await?
        .and_then(|g| visible(caller, g))
        .ok_or_else(not_found)
}

/// The cameras a list filtered by `group` may return to `caller`: its
/// grants, narrowed to the group's members when a group is named. `None`
/// is every camera. A group the caller may not see narrows to nothing, as
/// a `camera_id` filter naming an ungranted camera does, so a filter never
/// reveals that a group exists and never widens the caller's grants.
pub(crate) async fn camera_filter(
    api: &ApiContext,
    caller: &Principal,
    group: Option<Uuid>,
) -> Result<Option<Vec<CameraId>>, ApiError> {
    let Some(group) = group else {
        return Ok(caller.cameras.filter());
    };
    let members = api
        .repositories
        .camera_groups
        .get(group.into())
        .await?
        .and_then(|g| visible(caller, g))
        .map(|g| g.cameras)
        .unwrap_or_default();
    Ok(Some(members))
}

/// The name trimmed and checked, and the members in order with repeats
/// dropped.
fn validate(input: &CameraGroupInput) -> Result<(String, Vec<CameraId>), ApiError> {
    let name = input.name.trim();
    if name.is_empty() || name.chars().count() > MAX_NAME || name.chars().any(char::is_control) {
        return Err(ApiError::BadRequest(format!(
            "name must be 1 to {MAX_NAME} characters, none of them control characters"
        )));
    }
    if input.camera_ids.len() > MAX_MEMBERS {
        return Err(ApiError::BadRequest(format!(
            "camera_ids holds at most {MAX_MEMBERS} cameras"
        )));
    }
    let mut seen = HashSet::new();
    let cameras = input
        .camera_ids
        .iter()
        .map(|&c| CameraId::from_uuid(c))
        .filter(|c| seen.insert(*c))
        .collect();
    Ok((name.to_owned(), cameras))
}

/// Lists the camera groups the caller may see, by position, then name.
#[kynos::get("/camera-groups")]
pub(crate) async fn list_camera_groups(
    caller: Scoped<Caller, View>,
    Inject(api): Inject<Arc<ApiContext>>,
) -> Result<Json<Vec<CameraGroup>>, ApiError> {
    let caller = principal(caller.into_inner());
    let groups = api.repositories.camera_groups.list().await?;
    Ok(Json(
        groups
            .into_iter()
            .filter_map(|g| visible(&caller, g))
            .map(|g| CameraGroup::present(g, |_| true))
            .collect(),
    ))
}

/// Creates a camera group. A taken name is a 409; an unknown camera a
/// 404, and nothing is written.
#[kynos::post("/camera-groups")]
pub(crate) async fn create_camera_group(
    caller: Scoped<Caller, Admin>,
    Inject(api): Inject<Arc<ApiContext>>,
    Json(body): Json<CameraGroupInput>,
) -> Result<Created<Json<CameraGroup>>, ApiError> {
    let caller = principal(caller.into_inner());
    let (name, cameras) = validate(&body)?;
    let position = match body.position {
        Some(p) => p,
        None => api.repositories.camera_groups.next_position().await?,
    };
    let now = Timestamp::now();
    let group = falcon_db::CameraGroup {
        id: CameraGroupId::new(),
        name,
        position,
        cameras,
        created_at: now,
        updated_at: now,
    };
    api.repositories.camera_groups.create(&group).await?;
    record_audit(
        &api,
        &caller,
        "camera_group.create",
        "camera_group",
        Some(group.id.to_string()),
    )
    .await;
    let location = format!(
        "{PREFIX}{}",
        get_camera_group::relative_uri(GroupPath {
            group_id: group.id.as_uuid(),
        })
    )
    .parse::<http::Uri>()
    .map_err(|e| ApiError::internal("camera group location", &e))?;
    Ok(Created::at(
        location,
        Json(CameraGroup::present(group, |_| true)),
    ))
}

/// One camera group.
#[kynos::get("/camera-groups/{group_id}")]
pub(crate) async fn get_camera_group(
    caller: Scoped<Caller, View>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<GroupPath>,
) -> Result<Json<CameraGroup>, ApiError> {
    let caller = principal(caller.into_inner());
    let group = load_visible(&api, &caller, path.group_id.into()).await?;
    Ok(Json(CameraGroup::present(group, |_| true)))
}

/// Replaces a camera group's name, position and members. Grants on the
/// group follow its new members from the next request.
#[kynos::put("/camera-groups/{group_id}")]
pub(crate) async fn update_camera_group(
    caller: Scoped<Caller, Admin>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<GroupPath>,
    Json(body): Json<CameraGroupInput>,
) -> Result<Json<CameraGroup>, ApiError> {
    let caller = principal(caller.into_inner());
    let existing = api
        .repositories
        .camera_groups
        .get(path.group_id.into())
        .await?
        .ok_or_else(not_found)?;
    let (name, cameras) = validate(&body)?;
    let group = falcon_db::CameraGroup {
        name,
        position: body.position.unwrap_or(existing.position),
        cameras,
        updated_at: Timestamp::now(),
        ..existing
    };
    api.repositories.camera_groups.update(&group).await?;
    record_audit(
        &api,
        &caller,
        "camera_group.update",
        "camera_group",
        Some(group.id.to_string()),
    )
    .await;
    Ok(Json(CameraGroup::present(group, |_| true)))
}

/// Deletes a camera group with the grants on it. Its cameras stay.
#[kynos::delete("/camera-groups/{group_id}")]
pub(crate) async fn delete_camera_group(
    caller: Scoped<Caller, Admin>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<GroupPath>,
) -> Result<NoContent, ApiError> {
    let caller = principal(caller.into_inner());
    let id = CameraGroupId::from(path.group_id);
    api.repositories
        .camera_groups
        .delete(id)
        .await
        .map_err(|e| match e {
            falcon_db::DbError::NotFound { .. } => not_found(),
            other => other.into(),
        })?;
    record_audit(
        &api,
        &caller,
        "camera_group.delete",
        "camera_group",
        Some(id.to_string()),
    )
    .await;
    Ok(NoContent)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use falcon_db::Role;

    use super::*;
    use crate::auth::{CredentialKind, Permission};

    fn caller(cameras: CameraAccess) -> Principal {
        Principal {
            user_id: None,
            username: "v".into(),
            role: Role::Viewer,
            permissions: Permission::of_role(Role::Viewer),
            cameras,
            credential: CredentialKind::Development,
        }
    }

    fn group(cameras: Vec<CameraId>) -> falcon_db::CameraGroup {
        falcon_db::CameraGroup {
            id: CameraGroupId::new(),
            name: "g".into(),
            position: 0,
            cameras,
            created_at: Timestamp::UNIX_EPOCH,
            updated_at: Timestamp::UNIX_EPOCH,
        }
    }

    #[test]
    fn a_restricted_caller_sees_only_granted_members_and_never_an_empty_group() {
        let (a, b, c) = (CameraId::new(), CameraId::new(), CameraId::new());
        let only = caller(CameraAccess::Only([c, a].into_iter().collect()));
        let seen = visible(&only, group(vec![b, c, a])).unwrap();
        assert_eq!(seen.cameras, vec![c, a]);
        assert!(visible(&only, group(vec![b])).is_none());
        assert!(visible(&only, group(vec![])).is_none());
        let all = caller(CameraAccess::All);
        assert_eq!(visible(&all, group(vec![])).unwrap().cameras, vec![]);
        assert_eq!(visible(&all, group(vec![b])).unwrap().cameras, vec![b]);
    }

    #[test]
    fn validate_trims_bounds_and_dedups_in_order() {
        let (a, b) = (Uuid::now_v7(), Uuid::now_v7());
        let input = |name: &str, camera_ids: Vec<Uuid>| CameraGroupInput {
            name: name.into(),
            position: None,
            camera_ids,
        };
        let (name, cameras) = validate(&input("  Outside ", vec![b, a, b])).unwrap();
        assert_eq!(name, "Outside");
        assert_eq!(cameras, vec![CameraId::from(b), CameraId::from(a)]);
        assert!(validate(&input("   ", vec![])).is_err());
        assert!(validate(&input(&"x".repeat(65), vec![])).is_err());
        assert!(validate(&input("a\nb", vec![])).is_err());
        assert!(validate(&input(&"x".repeat(64), vec![])).is_ok());
        let many = (0..=MAX_MEMBERS).map(|_| Uuid::now_v7()).collect();
        assert!(validate(&input("big", many)).is_err());
    }
}
