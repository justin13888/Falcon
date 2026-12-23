//! `/api/users`: accounts, their camera grants and their sessions, for
//! admins (adr/0005).
//!
//! The last active admin cannot be demoted, disabled or deleted: the
//! server would be left with nobody able to administer it. Disabling an
//! account or setting its password signs it out everywhere.

use std::sync::Arc;

use falcon_core::{CameraGroupId, CameraId, UserId};
use falcon_db::{AdminGuarded, User, UserChanges};
use jiff::Timestamp;
use kynos::prelude::*;
use uuid::Uuid;

use super::{Page, record_audit};
use crate::auth::{hash_password, normalize_username, validate_password};
use crate::context::ApiContext;
use crate::error::ApiError;
use crate::security::{Admin, Caller, principal};
use crate::types::{Account, CameraGrants, CameraGroupGrants, CreateAccount, UpdateAccount};

/// What `/users/{user_id}` captures.
#[derive(Debug, Schema, PathParams)]
pub(crate) struct UserPath {
    pub user_id: Uuid,
}

/// The `Location` of an account.
pub(crate) fn location(id: UserId) -> Result<http::Uri, ApiError> {
    format!(
        "{}{}",
        super::PREFIX,
        get_user::relative_uri(UserPath {
            user_id: id.as_uuid(),
        })
    )
    .parse::<http::Uri>()
    .map_err(|e| ApiError::internal("user location", &e))
}

async fn load(api: &ApiContext, id: UserId) -> Result<User, ApiError> {
    api.repositories
        .users
        .get(id)
        .await?
        .ok_or_else(|| ApiError::NotFound("user not found".into()))
}

/// Hash a password an admin or the owner chose, after checking its length.
pub(crate) async fn new_password_hash(password: String) -> Result<String, ApiError> {
    validate_password(&password).map_err(|e| ApiError::BadRequest(e.to_string()))?;
    hash_password(password)
        .await
        .map_err(|e| ApiError::internal("hashing a password", &e))
}

/// Lists accounts, ordered by username.
#[kynos::get("/users")]
pub(crate) async fn list_users(
    _caller: Scoped<Caller, Admin>,
    Inject(api): Inject<Arc<ApiContext>>,
    Query(page): Query<Page>,
) -> Result<Json<Vec<Account>>, ApiError> {
    let rows = api
        .repositories
        .users
        .list(page.limit(), page.offset())
        .await?;
    Ok(Json(rows.into_iter().map(Account::from).collect()))
}

/// Creates a local account that signs in with a password.
#[kynos::post("/users")]
pub(crate) async fn create_user(
    caller: Scoped<Caller, Admin>,
    Inject(api): Inject<Arc<ApiContext>>,
    Json(body): Json<CreateAccount>,
) -> Result<Created<Json<Account>>, ApiError> {
    let caller = principal(caller.into_inner());
    let username =
        normalize_username(&body.username).map_err(|m| ApiError::BadRequest(m.into()))?;
    let hash = new_password_hash(body.password).await?;
    let now = Timestamp::now();
    let user = User {
        id: UserId::new(),
        username,
        display_name: body.display_name,
        password_hash: Some(hash),
        role: body.role.into(),
        all_cameras: body.all_cameras.unwrap_or(false),
        disabled: false,
        oidc: None,
        created_at: now,
        updated_at: now,
    };
    api.repositories.users.create(&user).await?;
    record_audit(
        &api,
        &caller,
        "user.create",
        "user",
        Some(user.id.to_string()),
    )
    .await;
    Ok(Created::at(location(user.id)?, Json(Account::from(user))))
}

/// Reads one account.
#[kynos::get("/users/{user_id}")]
pub(crate) async fn get_user(
    _caller: Scoped<Caller, Admin>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<UserPath>,
) -> Result<Json<Account>, ApiError> {
    Ok(Json(Account::from(load(&api, path.user_id.into()).await?)))
}

/// Changes an account's name, role, camera scope, password or whether it
/// is disabled.
#[kynos::patch("/users/{user_id}")]
pub(crate) async fn update_user(
    caller: Scoped<Caller, Admin>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<UserPath>,
    Json(body): Json<UpdateAccount>,
) -> Result<Json<Account>, ApiError> {
    let caller = principal(caller.into_inner());
    // A missing account is a 404 before the body is judged.
    let id = load(&api, path.user_id.into()).await?.id;
    // Only the fields the body names are written, so a concurrent change
    // to any other one (the owner's password, another admin's disable)
    // survives this update.
    let changes = UserChanges {
        display_name: body
            .display_name
            .map(|name| Some(name).filter(|n| !n.trim().is_empty())),
        password_hash: match body.password {
            Some(password) => Some(new_password_hash(password).await?),
            None => None,
        },
        role: body.role.map(Into::into),
        all_cameras: body.all_cameras,
        disabled: body.disabled,
    };
    let user = match api
        .repositories
        .users
        .update_keeping_an_admin(id, &changes, Timestamp::now())
        .await?
    {
        AdminGuarded::Written(user) => user,
        AdminGuarded::LastAdmin => {
            return Err(ApiError::Conflict(
                "the last active admin cannot be demoted or disabled".into(),
            ));
        }
    };
    // Revoked on every disable, not only a transition from enabled read
    // earlier: that read may be stale, and revoking twice is harmless.
    if changes.password_hash.is_some() || changes.disabled == Some(true) {
        api.repositories.sessions.delete_for_user(id).await?;
    }
    record_audit(
        &api,
        &caller,
        "user.update",
        "user",
        Some(user.id.to_string()),
    )
    .await;
    Ok(Json(Account::from(user)))
}

/// Deletes an account with its grants, sessions and API tokens.
#[kynos::delete("/users/{user_id}")]
pub(crate) async fn delete_user(
    caller: Scoped<Caller, Admin>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<UserPath>,
) -> Result<NoContent, ApiError> {
    let caller = principal(caller.into_inner());
    let user = load(&api, path.user_id.into()).await?;
    if api
        .repositories
        .users
        .delete_keeping_an_admin(user.id)
        .await?
        == AdminGuarded::LastAdmin
    {
        return Err(ApiError::Conflict(
            "the last active admin cannot be deleted".into(),
        ));
    }
    record_audit(
        &api,
        &caller,
        "user.delete",
        "user",
        Some(user.id.to_string()),
    )
    .await;
    Ok(NoContent)
}

/// The cameras an account is granted. An admin, or an account with
/// `all_cameras`, sees every camera whatever this holds.
#[kynos::get("/users/{user_id}/cameras")]
pub(crate) async fn get_user_cameras(
    _caller: Scoped<Caller, Admin>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<UserPath>,
) -> Result<Json<CameraGrants>, ApiError> {
    let user = load(&api, path.user_id.into()).await?;
    let ids = api.repositories.grants.list_for_user(user.id).await?;
    Ok(Json(CameraGrants {
        camera_ids: ids.into_iter().map(|c| c.as_uuid()).collect(),
    }))
}

/// Replaces the cameras an account is granted. An unknown camera is a 404
/// and changes nothing.
#[kynos::put("/users/{user_id}/cameras")]
pub(crate) async fn set_user_cameras(
    caller: Scoped<Caller, Admin>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<UserPath>,
    Json(body): Json<CameraGrants>,
) -> Result<Json<CameraGrants>, ApiError> {
    let caller = principal(caller.into_inner());
    let user = load(&api, path.user_id.into()).await?;
    let mut cameras: Vec<CameraId> = body.camera_ids.into_iter().map(CameraId::from).collect();
    cameras.sort();
    cameras.dedup();
    api.repositories.grants.replace(user.id, &cameras).await?;
    record_audit(
        &api,
        &caller,
        "user.grants",
        "user",
        Some(user.id.to_string()),
    )
    .await;
    Ok(Json(CameraGrants {
        camera_ids: cameras.into_iter().map(|c| c.as_uuid()).collect(),
    }))
}

/// The camera groups an account is granted. It sees their members as they
/// are at each request, alongside its camera grants (adr/0049).
#[kynos::get("/users/{user_id}/camera-groups")]
pub(crate) async fn get_user_camera_groups(
    _caller: Scoped<Caller, Admin>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<UserPath>,
) -> Result<Json<CameraGroupGrants>, ApiError> {
    let user = load(&api, path.user_id.into()).await?;
    let ids = api
        .repositories
        .grants
        .list_groups_for_user(user.id)
        .await?;
    Ok(Json(CameraGroupGrants {
        group_ids: ids.into_iter().map(|g| g.as_uuid()).collect(),
    }))
}

/// Replaces the camera groups an account is granted. An unknown group is
/// a 404 and changes nothing.
#[kynos::put("/users/{user_id}/camera-groups")]
pub(crate) async fn set_user_camera_groups(
    caller: Scoped<Caller, Admin>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<UserPath>,
    Json(body): Json<CameraGroupGrants>,
) -> Result<Json<CameraGroupGrants>, ApiError> {
    let caller = principal(caller.into_inner());
    let user = load(&api, path.user_id.into()).await?;
    let mut groups: Vec<CameraGroupId> = body
        .group_ids
        .into_iter()
        .map(CameraGroupId::from)
        .collect();
    groups.sort();
    groups.dedup();
    api.repositories
        .grants
        .replace_groups(user.id, &groups)
        .await?;
    record_audit(
        &api,
        &caller,
        "user.group_grants",
        "user",
        Some(user.id.to_string()),
    )
    .await;
    Ok(Json(CameraGroupGrants {
        group_ids: groups.into_iter().map(|g| g.as_uuid()).collect(),
    }))
}

/// Signs an account out everywhere: every session it holds ends. Its API
/// tokens are left; revoke those by deleting them.
#[kynos::delete("/users/{user_id}/sessions")]
pub(crate) async fn revoke_user_sessions(
    caller: Scoped<Caller, Admin>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<UserPath>,
) -> Result<NoContent, ApiError> {
    let caller = principal(caller.into_inner());
    let user = load(&api, path.user_id.into()).await?;
    api.repositories.sessions.delete_for_user(user.id).await?;
    record_audit(
        &api,
        &caller,
        "user.sessions_revoke",
        "user",
        Some(user.id.to_string()),
    )
    .await;
    Ok(NoContent)
}
