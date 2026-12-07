//! `/api/settings`: the global runtime settings (adr/0046).
//!
//! The settings are one document, read and replaced whole under optimistic
//! concurrency: a write names the revision it read and is refused with a
//! 409 when another write landed first. A saved document is applied by
//! rebuilding the runtime in-process; a document the server cannot run is
//! rolled back and answered with a 422.

use std::sync::Arc;

use jiff::Timestamp;
use kynos::prelude::*;

use super::record_audit;
use crate::context::ApiContext;
use crate::error::ApiError;
use crate::security::{Admin, Caller, principal};
use crate::types::{Settings, UpdateSettings};

/// Reads the runtime settings and their revision.
#[kynos::get("/settings")]
pub(crate) async fn get_settings(
    _caller: Scoped<Caller, Admin>,
    Inject(api): Inject<Arc<ApiContext>>,
) -> Result<Json<Settings>, ApiError> {
    Ok(Json(Settings::new(&api.repositories.settings.get().await?)))
}

/// Replaces the runtime settings and applies them without a restart.
///
/// The write is refused with a 409 unless `revision` is the stored one. The
/// models, analysis and every camera are rebuilt on the new settings, so
/// recordings start a new segment and open event streams end; requests
/// arriving meanwhile answer 503 with `Retry-After`. Settings the server
/// cannot run, such as a model that does not load, are rolled back and
/// answered with a 422.
#[kynos::put("/settings")]
pub(crate) async fn update_settings(
    caller: Scoped<Caller, Admin>,
    Inject(api): Inject<Arc<ApiContext>>,
    Json(input): Json<UpdateSettings>,
) -> Result<Json<Settings>, ApiError> {
    let user = principal(caller.into_inner());
    let expected = input.revision;
    let settings = input.into_settings().map_err(ApiError::BadRequest)?;
    settings
        .check()
        .map_err(|e| ApiError::BadRequest(format!("settings: {e}")))?;
    let previous = api.repositories.settings.get().await?;
    if previous.revision != expected {
        return Err(stale(previous.revision));
    }
    let revision = api
        .repositories
        .settings
        .put(&settings, expected, Timestamp::now())
        .await
        .map_err(|e| match e {
            falcon_db::DbError::Conflict { .. } => stale(expected),
            other => other.into(),
        })?;
    record_audit(&api, &user, "settings.update", "settings", None).await;
    if let Err(e) = api.settings_lifecycle.settings_changed(settings).await {
        // The server runs the previous settings again; store them again
        // too, so a restart does not retry what just failed.
        if let Err(restore) = api
            .repositories
            .settings
            .put(&previous.settings, revision, Timestamp::now())
            .await
        {
            tracing::error!(error = %restore, "could not restore the previous settings");
        }
        record_audit(&api, &user, "settings.rollback", "settings", None).await;
        return Err(ApiError::Unprocessable(format!(
            "the settings could not be applied, and the previous settings run again: {e}"
        )));
    }
    Ok(Json(Settings::new(&api.repositories.settings.get().await?)))
}

fn stale(stored: i64) -> ApiError {
    ApiError::Conflict(format!(
        "the settings changed since they were read; the stored revision is {stored}. Read \
         them again and reapply the change"
    ))
}
