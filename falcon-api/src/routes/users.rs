//! `/api/users`: accounts, their camera grants and their sessions, for
//! admins (adr/0005).
//!
//! The last active admin cannot be demoted, disabled or deleted: the
//! server would be left with nobody able to administer it. Disabling an
//! account or setting its password signs it out everywhere.

use std::sync::Arc;

use falcon_core::{CameraId, UserId};
use falcon_db::{Role, User};
use jiff::Timestamp;
use kynos::prelude::*;
use uuid::Uuid;

use super::{Page, record_audit};
use crate::auth::{hash_password, normalize_username, validate_password};
use crate::context::ApiContext;
use crate::error::ApiError;
use crate::security::{Admin, Caller, principal};
use crate::types::{Account, CameraGrants, CreateAccount, UpdateAccount};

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

/// Whether `before` becoming `after` would leave no active admin.
async fn removes_last_admin(
    api: &ApiContext,
    before: &User,
    after: Option<&User>,
) -> Result<bool, ApiError> {
    let was_active_admin = before.role == Role::Admin && !before.disabled;
    let stays = after.is_some_and(|u| u.role == Role::Admin && !u.disabled);
    Ok(was_active_admin && !stays && api.repositories.users.count_active_admins().await? <= 1)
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
    let before = load(&api, path.user_id.into()).await?;
    let mut user = before.clone();
    if let Some(name) = body.display_name {
        user.display_name = Some(name).filter(|n| !n.trim().is_empty());
    }
    if let Some(role) = body.role {
        user.role = role.into();
    }
    if let Some(all) = body.all_cameras {
        user.all_cameras = all;
    }
    if let Some(disabled) = body.disabled {
        user.disabled = disabled;
    }
    let password_changed = body.password.is_some();
    if let Some(password) = body.password {
        user.password_hash = Some(new_password_hash(password).await?);
    }
    if removes_last_admin(&api, &before, Some(&user)).await? {
        return Err(ApiError::Conflict(
            "the last active admin cannot be demoted or disabled".into(),
        ));
    }
    user.updated_at = Timestamp::now();
    api.repositories.users.update(&user).await?;
    if password_changed || (user.disabled && !before.disabled) {
        api.repositories.sessions.delete_for_user(user.id).await?;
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
    if removes_last_admin(&api, &user, None).await? {
        return Err(ApiError::Conflict(
            "the last active admin cannot be deleted".into(),
        ));
    }
    api.repositories.users.delete(user.id).await?;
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
