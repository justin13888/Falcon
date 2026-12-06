//! `/api/cameras`: the cameras Falcon records, their zones and live streams.
//!
//! Every write commits to the database first and then drives the camera's
//! running chain through [`CameraLifecycle`](crate::CameraLifecycle), so a
//! change takes effect without a restart (server/wiring.md).

use std::sync::Arc;

use falcon_core::{CameraId, CameraState as CoreCameraState, MaskConfig, ZoneConfig};
use jiff::Timestamp;
use kynos::prelude::*;
use uuid::Uuid;

use super::{Page, record_audit};
use crate::auth::{CameraAccess, Principal};
use crate::context::ApiContext;
use crate::error::ApiError;
use crate::security::{Admin, Caller, View, principal};
use crate::types::{
    AddCamera, Camera, CameraMask, CameraRegions, CameraZone, LiveStream, SetMasks, SetZones,
    UpdateCamera, ZoneSource,
};

/// What `/cameras/{camera_id}` captures.
#[derive(Debug, Schema, PathParams)]
pub(crate) struct CameraPath {
    pub camera_id: Uuid,
}

/// Refuse a camera URL the ingest cannot run before anything is written: the
/// lifecycle hook builds the ingest from it right after the write, so a bad
/// scheme would poison a row the server could never start.
fn validate_camera_url(url: &str) -> Result<(), ApiError> {
    let parsed = url::Url::parse(url)
        .map_err(|e| ApiError::BadRequest(format!("invalid camera url: {e}")))?;
    match parsed.scheme() {
        "rtsp" | "synthetic" => Ok(()),
        _ => Err(ApiError::BadRequest(
            "camera.url scheme must be rtsp or synthetic".into(),
        )),
    }
}

/// Run exactly the config loader's zone validation, with its messages: a
/// polygon refused in `falcon.toml` is refused identically here
/// (stream/recording.md, configuration.md zone rasterization rule).
fn validate_zones(zones: &[ZoneConfig]) -> Result<(), ApiError> {
    falcon_core::validate_camera_zones(zones).map_err(|e| {
        ApiError::BadRequest(
            e.message
                .as_ref()
                .map_or_else(|| e.code.to_string(), ToString::to_string),
        )
    })
}

/// The same validation for masks (adr/0038).
fn validate_masks(masks: &[MaskConfig]) -> Result<(), ApiError> {
    falcon_core::validate_camera_masks(masks).map_err(|e| {
        ApiError::BadRequest(
            e.message
                .as_ref()
                .map_or_else(|| e.code.to_string(), ToString::to_string),
        )
    })
}

/// Present a camera row with its effective zones and masks: the API
/// override when one is set, else the config file's, else none.
pub(super) async fn present(api: &ApiContext, row: falcon_db::Camera) -> Result<Camera, ApiError> {
    let (zones, zones_source) = match api.repositories.cameras.get_zones(row.id).await? {
        Some(zones) => (
            zones.iter().map(CameraZone::from).collect(),
            ZoneSource::Api,
        ),
        None => (
            api.config_zones
                .get(&row.id)
                .map(|zones| zones.iter().map(CameraZone::from).collect())
                .unwrap_or_default(),
            ZoneSource::Config,
        ),
    };
    let (masks, masks_source) = match api.repositories.cameras.get_masks(row.id).await? {
        Some(masks) => (
            masks.iter().map(CameraMask::from).collect(),
            ZoneSource::Api,
        ),
        None => (
            api.config_masks
                .get(&row.id)
                .map(|masks| masks.iter().map(CameraMask::from).collect())
                .unwrap_or_default(),
            ZoneSource::Config,
        ),
    };
    Ok(Camera::new(
        row,
        CameraRegions {
            zones,
            zones_source,
            masks,
            masks_source,
        },
    ))
}

async fn load(api: &ApiContext, id: CameraId) -> Result<falcon_db::Camera, ApiError> {
    api.repositories
        .cameras
        .get(id)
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
    load(api, id).await
}

/// Lists the cameras the caller may see, ordered by name.
#[kynos::get("/cameras")]
pub(crate) async fn list_cameras(
    caller: Scoped<Caller, View>,
    Inject(api): Inject<Arc<ApiContext>>,
    Query(page): Query<Page>,
) -> Result<Json<Vec<Camera>>, ApiError> {
    let caller = principal(caller.into_inner());
    let rows = match &caller.cameras {
        CameraAccess::All => {
            api.repositories
                .cameras
                .list(page.limit(), page.offset())
                .await?
        }
        // A grant set is a handful of cameras: read each and page in memory.
        CameraAccess::Only(granted) => {
            let mut rows = Vec::with_capacity(granted.len());
            for id in granted {
                if let Some(row) = api.repositories.cameras.get(*id).await? {
                    rows.push(row);
                }
            }
            rows.sort_by(|a, b| a.name.cmp(&b.name));
            rows.into_iter()
                .skip(page.offset() as usize)
                .take(page.limit() as usize)
                .collect()
        }
    };
    let mut cameras = Vec::with_capacity(rows.len());
    for row in rows {
        cameras.push(present(&api, row).await?);
    }
    Ok(Json(cameras))
}

/// Adds a camera and starts recording it.
///
/// If its chain cannot start, the camera is removed again and the request
/// fails, so a restart cannot resurrect a camera that never ran.
#[kynos::post("/cameras")]
pub(crate) async fn add_camera(
    caller: Scoped<Caller, Admin>,
    Inject(api): Inject<Arc<ApiContext>>,
    Json(input): Json<AddCamera>,
) -> Result<Created<Json<Camera>>, ApiError> {
    let user = principal(caller.into_inner());
    validate_camera_url(&input.url)?;
    let now = Timestamp::now();
    let row = falcon_db::Camera {
        id: CameraId::new(),
        name: input.name,
        url: input.url,
        transport: input.transport.unwrap_or_else(|| "tcp".to_owned()),
        state: CoreCameraState::Disabled,
        state_detail: None,
        created_at: now,
        updated_at: now,
    };
    api.repositories.cameras.create(&row).await?;
    if let Err(e) = api.camera_lifecycle.camera_added(&row).await {
        if let Err(del) = api.repositories.cameras.delete(row.id).await {
            tracing::warn!(camera_id = %row.id, error = %del,
                "failed to roll back camera row after chain start failure");
        }
        return Err(ApiError::CameraChain(format!(
            "camera chain failed to start: {e}"
        )));
    }
    record_audit(
        &api,
        &user,
        "camera.create",
        "camera",
        Some(row.id.to_string()),
    )
    .await;
    tracing::info!(camera_id = %row.id, "camera added");
    // `relative_uri` is relative to the group, so the prefix is added here.
    let location = format!(
        "{}{}",
        super::PREFIX,
        get_camera::relative_uri(CameraPath {
            camera_id: row.id.as_uuid(),
        })
    )
    .parse::<http::Uri>()
    .map_err(|e| ApiError::internal("camera location", &e))?;
    Ok(Created::at(location, Json(present(&api, row).await?)))
}

/// Reads one camera.
#[kynos::get("/cameras/{camera_id}")]
pub(crate) async fn get_camera(
    caller: Scoped<Caller, View>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<CameraPath>,
) -> Result<Json<Camera>, ApiError> {
    let caller = principal(caller.into_inner());
    let row = load_visible(&api, &caller, path.camera_id.into()).await?;
    Ok(Json(present(&api, row).await?))
}

/// Changes a camera's name or URL, and rebuilds its running chain.
///
/// The change is committed and audited even when the rebuild fails; the
/// next restart rebuilds from the committed row.
#[kynos::patch("/cameras/{camera_id}")]
pub(crate) async fn update_camera(
    caller: Scoped<Caller, Admin>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<CameraPath>,
    Json(input): Json<UpdateCamera>,
) -> Result<Json<Camera>, ApiError> {
    let user = principal(caller.into_inner());
    let id = CameraId::from(path.camera_id);
    let mut row = load(&api, id).await?;
    if let Some(name) = input.name {
        row.name = name;
    }
    if let Some(url) = input.url {
        validate_camera_url(&url)?;
        row.url = url;
    }
    row.updated_at = Timestamp::now();
    api.repositories.cameras.update(&row).await?;
    let hook = api.camera_lifecycle.camera_updated(&row).await;
    record_audit(&api, &user, "camera.update", "camera", Some(id.to_string())).await;
    hook.map_err(|e| ApiError::CameraChain(format!("camera chain failed to rebuild: {e}")))?;
    Ok(Json(present(&api, row).await?))
}

/// Removes a camera and stops its chain. Recorded footage stays until
/// retention removes it.
#[kynos::delete("/cameras/{camera_id}")]
pub(crate) async fn remove_camera(
    caller: Scoped<Caller, Admin>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<CameraPath>,
) -> Result<NoContent, ApiError> {
    let user = principal(caller.into_inner());
    let id = CameraId::from(path.camera_id);
    api.repositories.cameras.delete(id).await?;
    let hook = api.camera_lifecycle.camera_removed(id).await;
    record_audit(&api, &user, "camera.delete", "camera", Some(id.to_string())).await;
    hook.map_err(|e| ApiError::CameraChain(format!("camera chain failed to stop: {e}")))?;
    Ok(NoContent)
}

/// Replaces a camera's motion zones, overriding the config file's, and
/// applies them to the running camera (a recording boundary).
///
/// Validation is the config loader's: the same rules and messages,
/// including the empty-mask rasterization error at the 320x180 analysis
/// resolution.
#[kynos::put("/cameras/{camera_id}/zones")]
pub(crate) async fn set_camera_zones(
    caller: Scoped<Caller, Admin>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<CameraPath>,
    Json(input): Json<SetZones>,
) -> Result<Json<Camera>, ApiError> {
    let zones: Vec<ZoneConfig> = input.zones.into_iter().map(ZoneConfig::from).collect();
    write_zones(&api, caller, path.camera_id.into(), Some(zones)).await
}

/// Clears a camera's zone override: its zones return to the config file's,
/// or none.
#[kynos::delete("/cameras/{camera_id}/zones")]
pub(crate) async fn clear_camera_zones(
    caller: Scoped<Caller, Admin>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<CameraPath>,
) -> Result<Json<Camera>, ApiError> {
    write_zones(&api, caller, path.camera_id.into(), None).await
}

/// Persist (or clear) the override, rebuild the chain, audit. The audit
/// entry is written before a rebuild failure is answered: the write
/// committed, and its record must survive.
async fn write_zones(
    api: &ApiContext,
    caller: Scoped<Caller, Admin>,
    id: CameraId,
    zones: Option<Vec<ZoneConfig>>,
) -> Result<Json<Camera>, ApiError> {
    let user = principal(caller.into_inner());
    load(api, id).await?;
    if let Some(zones) = &zones {
        validate_zones(zones)?;
    }
    api.repositories.cameras.set_zones(id, zones).await?;
    let hook = api.camera_lifecycle.camera_zones_changed(id).await;
    record_audit(api, &user, "camera.zones", "camera", Some(id.to_string())).await;
    hook.map_err(|e| ApiError::CameraChain(format!("camera chain failed to apply zones: {e}")))?;
    let row = load(api, id).await?;
    Ok(Json(present(api, row).await?))
}

/// Replaces a camera's analysis masks, overriding the config file's, and
/// applies them to the running camera (a recording boundary). Masked pixels
/// never reach motion detection or inference; recorded footage is not
/// masked (adr/0038).
#[kynos::put("/cameras/{camera_id}/masks")]
pub(crate) async fn set_camera_masks(
    caller: Scoped<Caller, Admin>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<CameraPath>,
    Json(input): Json<SetMasks>,
) -> Result<Json<Camera>, ApiError> {
    let masks: Vec<MaskConfig> = input.masks.into_iter().map(MaskConfig::from).collect();
    write_masks(&api, caller, path.camera_id.into(), Some(masks)).await
}

/// Clears a camera's mask override: its masks return to the config file's,
/// or none.
#[kynos::delete("/cameras/{camera_id}/masks")]
pub(crate) async fn clear_camera_masks(
    caller: Scoped<Caller, Admin>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<CameraPath>,
) -> Result<Json<Camera>, ApiError> {
    write_masks(&api, caller, path.camera_id.into(), None).await
}

/// [`write_zones`] for masks.
async fn write_masks(
    api: &ApiContext,
    caller: Scoped<Caller, Admin>,
    id: CameraId,
    masks: Option<Vec<MaskConfig>>,
) -> Result<Json<Camera>, ApiError> {
    let user = principal(caller.into_inner());
    load(api, id).await?;
    if let Some(masks) = &masks {
        validate_masks(masks)?;
    }
    api.repositories.cameras.set_masks(id, masks).await?;
    let hook = api.camera_lifecycle.camera_zones_changed(id).await;
    record_audit(api, &user, "camera.masks", "camera", Some(id.to_string())).await;
    hook.map_err(|e| ApiError::CameraChain(format!("camera chain failed to apply masks: {e}")))?;
    let row = load(api, id).await?;
    Ok(Json(present(api, row).await?))
}

/// Where a camera's live HLS stream is served.
#[kynos::get("/cameras/{camera_id}/live")]
pub(crate) async fn live_stream(
    caller: Scoped<Caller, View>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<CameraPath>,
) -> Result<Json<LiveStream>, ApiError> {
    let caller = principal(caller.into_inner());
    let id = CameraId::from(path.camera_id);
    load_visible(&api, &caller, id).await?;
    let origin = api.public_origin.as_str().trim_end_matches('/');
    Ok(Json(LiveStream {
        camera_id: path.camera_id,
        master_url: format!("{origin}/streams/{id}/master.m3u8"),
        playlist_url: format!("{origin}/streams/{id}/playlist.m3u8"),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn camera_url_schemes_are_restricted() {
        assert!(validate_camera_url("rtsp://cam/stream").is_ok());
        assert!(validate_camera_url("synthetic://x/y").is_ok());
        assert!(matches!(
            validate_camera_url("http://cam/stream"),
            Err(ApiError::BadRequest(m)) if m == "camera.url scheme must be rtsp or synthetic"
        ));
        assert!(matches!(
            validate_camera_url("not a url"),
            Err(ApiError::BadRequest(m)) if m.starts_with("invalid camera url")
        ));
    }
}
