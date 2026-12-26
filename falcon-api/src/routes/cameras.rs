//! `/api/cameras`: the cameras Falcon records, their settings, zones and
//! live streams.
//!
//! A camera's whole configuration lives in the database (adr/0046). Every
//! write commits first and then asks the server's reconciler, through
//! [`CameraLifecycle`](crate::CameraLifecycle), to make the running camera
//! match, so a change takes effect without a restart. A camera whose chain
//! cannot start stays stored, marked unhealthy with the reason.

mod check;
mod geometry;
mod live;
mod validate;

use std::sync::Arc;

use falcon_core::{CameraId, CameraPassword, CameraState as CoreCameraState};
use falcon_db::{CameraRecord, DbError};
use falcon_storage::CameraCredentials;
use jiff::Timestamp;
use kynos::prelude::*;
use uuid::Uuid;

use super::{Page, record_audit};
use crate::auth::{CameraAccess, Principal};
use crate::context::ApiContext;
use crate::error::ApiError;
use crate::security::{Admin, Caller, View, principal};
use crate::types::{AddCamera, Camera, CameraCredentialsInput, UpdateCamera};

pub(crate) use check::check_camera;
pub(crate) use geometry::{
    clear_camera_masks, clear_camera_zones, set_camera_masks, set_camera_zones,
};
pub(super) use live::issue_stream_token;
pub(crate) use live::{live_stream, renew_stream_token};
use validate::validate_record;

/// What `/cameras/{camera_id}` captures.
#[derive(Debug, Schema, PathParams)]
pub(crate) struct CameraPath {
    pub camera_id: Uuid,
}

/// Seal `input` for `camera`, refusing the write when the master key
/// cannot be read.
async fn seal(
    api: &ApiContext,
    camera: CameraId,
    input: CameraCredentialsInput,
) -> Result<Vec<u8>, ApiError> {
    if input.username.is_empty() {
        return Err(ApiError::BadRequest(
            "credentials.username must not be empty".into(),
        ));
    }
    api.credentials.check_key().await.map_err(|e| {
        ApiError::Unavailable(format!(
            "camera credentials are sealed under the master key, which cannot be read: {e}. \
             Configure storage.encryption.key_vault"
        ))
    })?;
    let credentials = CameraCredentials {
        username: input.username,
        password: CameraPassword::new(input.password),
    };
    api.credentials
        .seal(camera, &credentials)
        .await
        .map_err(|e| ApiError::internal("seal camera credentials", &e))
}

async fn load(api: &ApiContext, id: CameraId) -> Result<CameraRecord, ApiError> {
    api.repositories
        .cameras
        .get_record(id)
        .await?
        .ok_or_else(|| ApiError::NotFound("camera not found".into()))
}

/// A camera the caller may see; any other is a 404, so a camera's existence
/// does not leak past its grants.
pub(crate) async fn load_visible(
    api: &ApiContext,
    caller: &Principal,
    id: CameraId,
) -> Result<falcon_db::Camera, ApiError> {
    if !caller.cameras.allows(id) {
        return Err(ApiError::NotFound("camera not found".into()));
    }
    Ok(load(api, id).await?.camera)
}

/// Apply the committed camera, then read it back with the state applying
/// left. A chain that could not start is not the request's failure: the
/// camera is stored, unhealthy, with the reason in `state_detail`.
async fn apply(api: &ApiContext, id: CameraId) -> Result<Camera, ApiError> {
    if let Err(e) = api.camera_lifecycle.camera_changed(id).await {
        tracing::warn!(camera_id = %id, error = %e, "camera stored but its chain did not start");
    }
    Ok(Camera::new(load(api, id).await?))
}

/// One page of the cameras the caller may see, ordered by name.
pub(super) async fn visible_page(
    api: &ApiContext,
    caller: &Principal,
    page: &Page,
) -> Result<Vec<falcon_db::Camera>, ApiError> {
    match &caller.cameras {
        CameraAccess::All => Ok(api
            .repositories
            .cameras
            .list(page.limit(), page.offset())
            .await?),
        // A grant set is a handful of cameras: read each and page in memory.
        CameraAccess::Only(granted) => {
            let mut rows = Vec::with_capacity(granted.len());
            for id in granted {
                if let Some(row) = api.repositories.cameras.get(*id).await? {
                    rows.push(row);
                }
            }
            rows.sort_by(|a, b| a.name.cmp(&b.name));
            Ok(rows
                .into_iter()
                .skip(page.offset() as usize)
                .take(page.limit() as usize)
                .collect())
        }
    }
}

/// Lists the cameras the caller may see, ordered by name.
#[kynos::get("/cameras")]
pub(crate) async fn list_cameras(
    caller: Scoped<Caller, View>,
    Inject(api): Inject<Arc<ApiContext>>,
    Query(page): Query<Page>,
) -> Result<Json<Vec<Camera>>, ApiError> {
    let caller = principal(caller.into_inner());
    let rows = visible_page(&api, &caller, &page).await?;
    let mut cameras = Vec::with_capacity(rows.len());
    for row in rows {
        // A camera deleted between the list and the read is skipped.
        if let Some(record) = api.repositories.cameras.get_record(row.id).await? {
            cameras.push(Camera::new(record));
        }
    }
    Ok(Json(cameras))
}

/// Adds a camera and starts recording it.
///
/// Absent settings take their defaults. A name another camera has is a 409.
/// A camera whose chain cannot start is still added, unhealthy, and retried
/// when it is next changed.
#[kynos::post("/cameras")]
pub(crate) async fn add_camera(
    caller: Scoped<Caller, Admin>,
    Inject(api): Inject<Arc<ApiContext>>,
    Json(input): Json<AddCamera>,
) -> Result<Created<Json<Camera>>, ApiError> {
    let user = principal(caller.into_inner());
    let AddCamera {
        name,
        url,
        transport,
        settings,
        credentials,
    } = input;
    let now = Timestamp::now();
    let id = CameraId::new();
    let settings = settings
        .unwrap_or_default()
        .apply(falcon_core::CameraSettings::default())
        .map_err(ApiError::BadRequest)?;
    let mut record = CameraRecord {
        camera: falcon_db::Camera {
            id,
            name,
            url,
            transport: transport.unwrap_or_else(|| "tcp".to_owned()),
            state: CoreCameraState::Disabled,
            state_detail: None,
            created_at: now,
            updated_at: now,
        },
        settings,
        zones: Vec::new(),
        masks: Vec::new(),
        credentials_sealed: None,
        config_revision: 0,
    };
    if credentials.is_some() {
        // Validated as it will run before the key is touched.
        record.credentials_sealed = Some(Vec::new());
    }
    validate_record(&record)?;
    if let Some(credentials) = credentials {
        record.credentials_sealed = Some(seal(&api, id, credentials).await?);
    }
    api.repositories.cameras.create_record(&record).await?;
    record_audit(&api, &user, "camera.create", "camera", Some(id.to_string())).await;
    tracing::info!(camera_id = %id, "camera added");
    let camera = apply(&api, id).await?;
    // `relative_uri` is relative to the group, so the prefix is added here.
    let location = format!(
        "{}{}",
        super::PREFIX,
        get_camera::relative_uri(CameraPath {
            camera_id: id.as_uuid(),
        })
    )
    .parse::<http::Uri>()
    .map_err(|e| ApiError::internal("camera location", &e))?;
    Ok(Created::at(location, Json(camera)))
}

/// Reads one camera.
#[kynos::get("/cameras/{camera_id}")]
pub(crate) async fn get_camera(
    caller: Scoped<Caller, View>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<CameraPath>,
) -> Result<Json<Camera>, ApiError> {
    let caller = principal(caller.into_inner());
    let id = CameraId::from(path.camera_id);
    if !caller.cameras.allows(id) {
        return Err(ApiError::NotFound("camera not found".into()));
    }
    Ok(Json(Camera::new(load(&api, id).await?)))
}

/// Changes a camera, and rebuilds its running chain on the result.
///
/// Absent fields keep their value. A name another camera has is a 409. The
/// change is committed and audited even when the rebuild fails; the camera
/// is then unhealthy with the reason.
#[kynos::patch("/cameras/{camera_id}")]
pub(crate) async fn update_camera(
    caller: Scoped<Caller, Admin>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<CameraPath>,
    Json(input): Json<UpdateCamera>,
) -> Result<Json<Camera>, ApiError> {
    let user = principal(caller.into_inner());
    let id = CameraId::from(path.camera_id);
    let UpdateCamera {
        name,
        url,
        transport,
        settings,
        credentials,
        clear_credentials,
    } = input;
    let clear_credentials = clear_credentials.unwrap_or(false);
    if clear_credentials && credentials.is_some() {
        return Err(ApiError::BadRequest(
            "send either credentials or clear_credentials, not both".into(),
        ));
    }
    let mut sealed = None;
    let mut attempt = 1;
    loop {
        let mut record = load(&api, id).await?;
        if let Some(name) = &name {
            record.camera.name.clone_from(name);
        }
        if let Some(url) = &url {
            record.camera.url.clone_from(url);
        }
        if let Some(transport) = &transport {
            record.camera.transport.clone_from(transport);
        }
        if let Some(patch) = &settings {
            record.settings = patch
                .clone()
                .apply(record.settings)
                .map_err(ApiError::BadRequest)?;
        }
        if clear_credentials {
            record.credentials_sealed = None;
        } else if credentials.is_some() && record.credentials_sealed.is_none() {
            record.credentials_sealed = Some(Vec::new());
        }
        validate_record(&record)?;
        if let Some(credentials) = &credentials {
            if sealed.is_none() {
                sealed = Some(seal(&api, id, credentials.clone()).await?);
            }
            record.credentials_sealed.clone_from(&sealed);
        }
        // The write names the revision the record was read at, so a zones,
        // masks, credentials or import write in between is never undone:
        // the patch is applied again to what that write left.
        match api.repositories.cameras.update_record(&record).await {
            Ok(_) => break,
            Err(DbError::Conflict { .. }) if attempt < PATCH_ATTEMPTS => attempt += 1,
            Err(e) => return Err(e.into()),
        }
    }
    record_audit(&api, &user, "camera.update", "camera", Some(id.to_string())).await;
    Ok(Json(apply(&api, id).await?))
}

/// How many times `PATCH /cameras/{id}` re-reads and re-applies itself when
/// another configuration write lands between its read and its write, before
/// it answers 409.
const PATCH_ATTEMPTS: u32 = 3;

/// Removes a camera and stops its chain. Its recorded footage is deleted
/// with it, so a camera with footage under a hold, or being exported, is a
/// 409.
#[kynos::delete("/cameras/{camera_id}")]
pub(crate) async fn remove_camera(
    caller: Scoped<Caller, Admin>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<CameraPath>,
) -> Result<NoContent, ApiError> {
    let user = principal(caller.into_inner());
    let id = CameraId::from(path.camera_id);
    api.repositories.cameras.delete(id).await?;
    record_audit(&api, &user, "camera.delete", "camera", Some(id.to_string())).await;
    if let Err(e) = api.camera_lifecycle.camera_removed(id).await {
        tracing::warn!(camera_id = %id, error = %e, "camera deleted but its chain did not stop");
    }
    Ok(NoContent)
}

#[cfg(test)]
mod tests;
