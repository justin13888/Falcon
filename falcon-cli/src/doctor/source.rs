//! The camera to dial, and the credentials it is dialled with.

use std::sync::Arc;

use eyre::{Result, bail};
use falcon_core::{CameraConfig, CameraId, RtspTransport};
use falcon_ingest::{CameraIngest, RetinaCameraIngest};
use url::Url;

use super::redact;

/// An RTSP ingest for `url`. Inline credentials are moved out of the URL
/// (retina refuses them there); explicit ones win over inline ones.
pub fn rtsp_ingest(
    url: &Url,
    transport: RtspTransport,
    credentials: Option<&(String, String)>,
) -> Result<Arc<dyn CameraIngest>> {
    if !matches!(url.scheme(), "rtsp" | "rtsps") {
        bail!(
            "{}: only rtsp:// and rtsps:// streams can be tested",
            url.scheme()
        );
    }
    let (clean, inline) = split_inline_credentials(url);
    let camera = CameraConfig {
        id: CameraId::new(),
        name: "doctor".to_string(),
        url: clean,
        substream_url: None,
        username: None,
        password_env: None,
        password: None,
        onvif_url: None,
        onvif_events: false,
        motion_source: falcon_core::MotionSource::Luma,
        onvif_motion_hold_seconds: 5.0,
        onvif_max_alarm_seconds: 300.0,
        transport,
        segment_duration_seconds: 2.0,
        llhls: false,
        part_duration_seconds: 0.5,
        recording: falcon_core::RecordingSettings::default(),
        motion_sensitivity: 0.02,
        motion_luma_threshold: 12,
        motion_cooldown_seconds: 10.0,
        zones: Vec::new(),
        masks: Vec::new(),
        detection_enabled: false,
        face_enabled: false,
        talkback_enabled: false,
    };
    let mut ingest = RetinaCameraIngest::new(camera.id, &camera);
    if let Some((user, password)) = credentials.cloned().or(inline) {
        ingest = ingest.with_inline_credentials(user, password);
    }
    Ok(Arc::new(ingest))
}

/// The credentials ONVIF signs in with: those the main stream uses, the
/// explicit `--user`/`--password-env` pair over `main`'s inline
/// `user:pass@`; a camera serves RTSP and ONVIF under one account.
pub(super) fn onvif_credentials(
    explicit: Option<&(String, String)>,
    main: &Url,
) -> Option<(String, String)> {
    explicit
        .cloned()
        .or_else(|| split_inline_credentials(main).1)
}

/// Move `user:pass@` out of a URL, percent-decoded: the URL holds them
/// encoded, the camera expects them as typed.
pub(super) fn split_inline_credentials(url: &Url) -> (Url, Option<(String, String)>) {
    if url.username().is_empty() && url.password().is_none() {
        return (url.clone(), None);
    }
    // Encoded bytes that are not UTF-8 are passed on as written.
    let decode = |raw: &str| redact::percent_decode(raw).unwrap_or_else(|_| raw.to_string());
    let credentials = Some((
        decode(url.username()),
        decode(url.password().unwrap_or_default()),
    ));
    let mut clean = url.clone();
    // Cannot fail for a URL with a host, which every rtsp:// URL has.
    let _ = clean.set_username("");
    let _ = clean.set_password(None);
    (clean, credentials)
}

/// `http://{host}/onvif/device_service`, the conventional device service.
pub(super) fn derive_onvif_endpoint(camera_url: &Url) -> Option<Url> {
    let host = camera_url.host_str()?;
    Url::parse(&format!("http://{host}/onvif/device_service")).ok()
}
