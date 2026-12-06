//! `/api/cameras/{camera_id}/recording`: a camera's recording mode,
//! schedule and retention tiers (adr/0044).
//!
//! Settings come from the config file until an admin overrides them here;
//! clearing the override returns them to the config file's. Retention reads
//! them every sweep, and a write rebuilds the camera's chain so its motion
//! gate follows the mode.

use std::sync::Arc;

use falcon_core::CameraId;
use kynos::prelude::*;

use super::cameras::{CameraPath, load_visible};
use super::record_audit;
use crate::context::ApiContext;
use crate::error::ApiError;
use crate::security::{Admin, Caller, View, principal};
use crate::types::{CameraRecording, RecordingSettings, ZoneSource};

/// The camera's effective settings: the override when set, else the config
/// file's, else, for a camera added through the API, continuous recording
/// kept forever.
async fn present(api: &ApiContext, id: CameraId) -> Result<CameraRecording, ApiError> {
    let (settings, source) = match api.repositories.cameras.get_recording(id).await? {
        Some(settings) => (settings, ZoneSource::Api),
        None => (
            api.config_recording
                .get(&id)
                .cloned()
                .unwrap_or_else(falcon_core::RecordingSettings::keep_forever),
            ZoneSource::Config,
        ),
    };
    Ok(CameraRecording {
        camera_id: id.as_uuid(),
        settings: RecordingSettings::from(&settings),
        source,
    })
}

/// Reads a camera's recording mode, schedule and retention tiers.
#[kynos::get("/cameras/{camera_id}/recording")]
pub(crate) async fn get_camera_recording(
    caller: Scoped<Caller, View>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<CameraPath>,
) -> Result<Json<CameraRecording>, ApiError> {
    let caller = principal(caller.into_inner());
    let row = load_visible(&api, &caller, path.camera_id.into()).await?;
    Ok(Json(present(&api, row.id).await?))
}

/// Replaces a camera's recording settings, overriding the config file's,
/// and rebuilds its running chain (a recording boundary).
///
/// Day windows and the quota apply to existing footage at the next
/// retention sweep: lowering them deletes footage. A mode or schedule
/// change applies to footage not yet tiered.
#[kynos::put("/cameras/{camera_id}/recording")]
pub(crate) async fn set_camera_recording(
    caller: Scoped<Caller, Admin>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<CameraPath>,
    Json(input): Json<RecordingSettings>,
) -> Result<Json<CameraRecording>, ApiError> {
    let settings = falcon_core::RecordingSettings::try_from(input).map_err(ApiError::BadRequest)?;
    falcon_core::validate_recording_settings(&settings).map_err(|e| {
        ApiError::BadRequest(
            e.message
                .as_ref()
                .map_or_else(|| e.code.to_string(), ToString::to_string),
        )
    })?;
    write(&api, caller, path.camera_id.into(), Some(settings)).await
}

/// Clears a camera's recording-settings override: its settings return to
/// the config file's.
#[kynos::delete("/cameras/{camera_id}/recording")]
pub(crate) async fn clear_camera_recording(
    caller: Scoped<Caller, Admin>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<CameraPath>,
) -> Result<Json<CameraRecording>, ApiError> {
    write(&api, caller, path.camera_id.into(), None).await
}

/// Persist (or clear) the override, rebuild the chain, audit. The audit
/// entry is written before a rebuild failure is answered: the write
/// committed, and its record must survive.
async fn write(
    api: &ApiContext,
    caller: Scoped<Caller, Admin>,
    id: CameraId,
    settings: Option<falcon_core::RecordingSettings>,
) -> Result<Json<CameraRecording>, ApiError> {
    let user = principal(caller.into_inner());
    // An admin sees every camera; a missing one is a 404 before any write.
    load_visible(api, &user, id).await?;
    api.repositories.cameras.set_recording(id, settings).await?;
    let hook = api.camera_lifecycle.camera_recording_changed(id).await;
    record_audit(
        api,
        &user,
        "camera.recording",
        "camera",
        Some(id.to_string()),
    )
    .await;
    hook.map_err(|e| {
        ApiError::CameraChain(format!(
            "camera chain failed to apply recording settings: {e}"
        ))
    })?;
    Ok(Json(present(api, id).await?))
}
