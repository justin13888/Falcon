//! A camera's zones and privacy masks.

use std::sync::Arc;

use falcon_core::{CameraId, MaskConfig, ZoneConfig};
use kynos::prelude::*;

use super::validate::{validate_masks, validate_zones};
use super::{CameraPath, apply, load};
use crate::context::ApiContext;
use crate::error::ApiError;
use crate::routes::record_audit;
use crate::security::{Admin, Caller, principal};
use crate::types::{Camera, SetMasks, SetZones};

/// Replaces a camera's motion zones and applies them to the running camera
/// (a recording boundary).
///
/// Validation is the loader's: the same rules and messages, including the
/// empty-mask rasterization error at the 320x180 analysis resolution.
#[kynos::put("/cameras/{camera_id}/zones")]
pub(crate) async fn set_camera_zones(
    caller: Scoped<Caller, Admin>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<CameraPath>,
    Json(input): Json<SetZones>,
) -> Result<Json<Camera>, ApiError> {
    let zones: Vec<ZoneConfig> = input.zones.into_iter().map(ZoneConfig::from).collect();
    write_zones(&api, caller, path.camera_id.into(), zones).await
}

/// Removes a camera's zones: motion anywhere in the frame counts.
#[kynos::delete("/cameras/{camera_id}/zones")]
pub(crate) async fn clear_camera_zones(
    caller: Scoped<Caller, Admin>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<CameraPath>,
) -> Result<Json<Camera>, ApiError> {
    write_zones(&api, caller, path.camera_id.into(), Vec::new()).await
}

/// Persist the zones, audit, apply. The audit entry is written before the
/// camera is applied: the write committed, and its record must survive.
async fn write_zones(
    api: &ApiContext,
    caller: Scoped<Caller, Admin>,
    id: CameraId,
    zones: Vec<ZoneConfig>,
) -> Result<Json<Camera>, ApiError> {
    let user = principal(caller.into_inner());
    load(api, id).await?;
    validate_zones(&zones)?;
    let zones = (!zones.is_empty()).then_some(zones);
    api.repositories.cameras.set_zones(id, zones).await?;
    record_audit(api, &user, "camera.zones", "camera", Some(id.to_string())).await;
    Ok(Json(apply(api, id).await?))
}

/// Replaces a camera's analysis masks and applies them to the running
/// camera (a recording boundary). Masked pixels never reach motion
/// detection or inference; recorded footage is not masked (adr/0047).
#[kynos::put("/cameras/{camera_id}/masks")]
pub(crate) async fn set_camera_masks(
    caller: Scoped<Caller, Admin>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<CameraPath>,
    Json(input): Json<SetMasks>,
) -> Result<Json<Camera>, ApiError> {
    let masks: Vec<MaskConfig> = input.masks.into_iter().map(MaskConfig::from).collect();
    write_masks(&api, caller, path.camera_id.into(), masks).await
}

/// Removes a camera's masks: analysis sees the whole frame.
#[kynos::delete("/cameras/{camera_id}/masks")]
pub(crate) async fn clear_camera_masks(
    caller: Scoped<Caller, Admin>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<CameraPath>,
) -> Result<Json<Camera>, ApiError> {
    write_masks(&api, caller, path.camera_id.into(), Vec::new()).await
}

/// [`write_zones`] for masks.
async fn write_masks(
    api: &ApiContext,
    caller: Scoped<Caller, Admin>,
    id: CameraId,
    masks: Vec<MaskConfig>,
) -> Result<Json<Camera>, ApiError> {
    let user = principal(caller.into_inner());
    load(api, id).await?;
    validate_masks(&masks)?;
    let masks = (!masks.is_empty()).then_some(masks);
    api.repositories.cameras.set_masks(id, masks).await?;
    record_audit(api, &user, "camera.masks", "camera", Some(id.to_string())).await;
    Ok(Json(apply(api, id).await?))
}
