//! `/api/cameras/check`: try a camera before it is added (adr/0078).

use std::sync::Arc;

use falcon_core::CameraPassword;
use kynos::prelude::*;

use super::validate::{parse_transport, refuse_userinfo, validate_camera_url};
use crate::camera_check::{CameraCheckError, CameraCheckTarget};
use crate::context::ApiContext;
use crate::error::ApiError;
use crate::routes::record_audit;
use crate::security::{Admin, Caller, principal};
use crate::types::{CameraCheck, CheckCamera};

/// Checks a camera without adding it: the stages and checks of `falcon
/// camera doctor`, inference excepted.
///
/// It answers once the check is done, which takes up to 90 seconds; ending
/// the request ends the check. A camera that fails its checks is a 200 whose
/// `verdict` is `fail`. One camera is checked at a time, and a second request
/// is a 409. Admin-only, because it makes the server connect to any address.
#[kynos::post("/camera-checks")]
pub(crate) async fn check_camera(
    caller: Scoped<Caller, Admin>,
    Inject(api): Inject<Arc<ApiContext>>,
    Json(input): Json<CheckCamera>,
) -> Result<Json<CameraCheck>, ApiError> {
    let user = principal(caller.into_inner());
    let target = check_target(input)?;
    record_audit(&api, &user, "camera.check", "camera", None).await;
    match api.camera_checker.check(target).await {
        Ok(check) => Ok(Json(check)),
        Err(e @ CameraCheckError::Busy) => Err(ApiError::Conflict(e.to_string())),
        Err(e @ (CameraCheckError::Unavailable | CameraCheckError::TimedOut)) => {
            Err(ApiError::Unavailable(e.to_string()))
        }
        Err(CameraCheckError::Failed(why)) => Err(ApiError::internal("check a camera", &why)),
    }
}

/// `input` as the checker takes it, refusing what adding the camera would.
fn check_target(input: CheckCamera) -> Result<CameraCheckTarget, ApiError> {
    let CheckCamera {
        url,
        substream_url,
        onvif_url,
        transport,
        credentials,
    } = input;
    let url = validate_camera_url(&url)?;
    let optional = |field: &str, value: Option<String>, schemes: &[&str]| -> Result<_, ApiError> {
        let Some(value) = value.filter(|v| !v.is_empty()) else {
            return Ok(None);
        };
        let url = url::Url::parse(&value)
            .map_err(|e| ApiError::BadRequest(format!("{field}: invalid url: {e}")))?;
        refuse_scheme(field, &url, schemes)?;
        refuse_userinfo(field, &url)?;
        Ok(Some(url))
    };
    refuse_scheme("url", &url, &["rtsp"])?;
    Ok(CameraCheckTarget {
        substream_url: optional("substream_url", substream_url, &["rtsp"])?,
        onvif_url: optional("onvif_url", onvif_url, &["http", "https"])?,
        url,
        transport: parse_transport(transport.as_deref().unwrap_or("tcp"))?,
        credentials: credentials.map(|c| (c.username, CameraPassword::new(c.password))),
    })
}

/// Refuse a URL the check cannot open.
fn refuse_scheme(field: &str, url: &url::Url, schemes: &[&str]) -> Result<(), ApiError> {
    if schemes.contains(&url.scheme()) {
        return Ok(());
    }
    Err(ApiError::BadRequest(format!(
        "{field}: only {} URLs can be checked",
        schemes.join(" and ")
    )))
}
