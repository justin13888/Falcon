//! Checks on a camera a client sends, before anything is stored.

use falcon_core::{
    CameraConfig, CameraIdentity, CameraPassword, MaskConfig, RtspTransport, ZoneConfig,
};
use falcon_db::CameraRecord;
use kynos::prelude::*;

use crate::error::ApiError;

/// Refuse a URL that carries credentials: they belong in the sealed
/// `credentials`, never in a column read back in clear (adr/0046).
pub(super) fn refuse_userinfo(field: &str, url: &url::Url) -> Result<(), ApiError> {
    if url.username().is_empty() && url.password().is_none() {
        Ok(())
    } else {
        Err(ApiError::BadRequest(format!(
            "{field} must not carry credentials; send them as `credentials`"
        )))
    }
}

/// Refuse a camera URL the ingest cannot run before anything is written.
pub(super) fn validate_camera_url(url: &str) -> Result<url::Url, ApiError> {
    let parsed = url::Url::parse(url)
        .map_err(|e| ApiError::BadRequest(format!("invalid camera url: {e}")))?;
    match parsed.scheme() {
        "rtsp" | "synthetic" => {}
        _ => {
            return Err(ApiError::BadRequest(
                "camera.url scheme must be rtsp or synthetic".into(),
            ));
        }
    }
    refuse_userinfo("camera.url", &parsed)?;
    Ok(parsed)
}

pub(super) fn parse_transport(transport: &str) -> Result<RtspTransport, ApiError> {
    match transport {
        "tcp" => Ok(RtspTransport::Tcp),
        "udp" => Ok(RtspTransport::Udp),
        _ => Err(ApiError::BadRequest(
            "camera.transport must be tcp or udp".into(),
        )),
    }
}

/// A zone or mask rule's failure as the 400 it answers, its message the
/// rule's.
macro_rules! rule_error {
    ($e:expr) => {
        ApiError::BadRequest(
            $e.message
                .as_ref()
                .map_or_else(|| $e.code.to_string(), ToString::to_string),
        )
    };
}

/// Run exactly the loader's zone validation, with its messages.
pub(super) fn validate_zones(zones: &[ZoneConfig]) -> Result<(), ApiError> {
    falcon_core::validate_camera_zones(zones).map_err(|e| rule_error!(e))
}

/// The same validation for masks (adr/0038).
pub(super) fn validate_masks(masks: &[MaskConfig]) -> Result<(), ApiError> {
    falcon_core::validate_camera_masks(masks).map_err(|e| rule_error!(e))
}

/// Check a record as the reconciler will run it: every range and
/// cross-field rule of the camera, and no credentials inside any URL.
pub(super) fn validate_record(record: &CameraRecord) -> Result<(), ApiError> {
    let url = validate_camera_url(&record.camera.url)?;
    let transport = parse_transport(&record.camera.transport)?;
    for (field, url) in [
        ("settings.substream_url", &record.settings.substream_url),
        ("settings.onvif_url", &record.settings.onvif_url),
    ] {
        if let Some(url) = url {
            refuse_userinfo(field, url)?;
        }
    }
    let mut cfg = CameraConfig::from_parts(
        CameraIdentity {
            id: record.camera.id,
            name: record.camera.name.clone(),
            url,
            transport,
        },
        record.settings.clone(),
        record.zones.clone(),
        record.masks.clone(),
    );
    if record.credentials_sealed.is_some() {
        cfg.username = Some(String::new());
        cfg.password = Some(CameraPassword::new(String::new()));
    }
    cfg.check()
        .map_err(|e| ApiError::BadRequest(format!("camera settings: {e}")))
}
