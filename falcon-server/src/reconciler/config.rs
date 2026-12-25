//! A stored camera, as the configuration its chain runs on.

use falcon_core::{CameraConfig, CameraIdentity, RecordingSettings, RtspTransport};
use falcon_db::CameraRecord;
use falcon_storage::CredentialSealer;
use url::Url;

/// Assemble what a stored camera runs with: its columns, its settings, and
/// its credentials opened with the master key, and its stored recording
/// settings (`None` records continuously and keeps footage forever).
///
/// # Errors
///
/// Why the camera cannot run, worded for its `state_detail`.
pub(crate) async fn camera_config(
    record: &CameraRecord,
    recording: Option<RecordingSettings>,
    sealer: &CredentialSealer,
) -> Result<CameraConfig, String> {
    let row = &record.camera;
    // The stored URL is never echoed: a row written before migration 0016
    // may carry credentials in it (issue 104).
    let url = Url::parse(&row.url).map_err(|e| format!("invalid camera url: {e}"))?;
    for (field, url) in [
        ("camera.url", Some(&url)),
        (
            "settings.substream_url",
            record.settings.substream_url.as_ref(),
        ),
        ("settings.onvif_url", record.settings.onvif_url.as_ref()),
    ] {
        if let Some(url) = url
            && (!url.username().is_empty() || url.password().is_some())
        {
            return Err(format!(
                "{field} must not carry credentials; set it without them and send them as \
                 `credentials`"
            ));
        }
    }
    let transport = match row.transport.as_str() {
        "tcp" => RtspTransport::Tcp,
        "udp" => RtspTransport::Udp,
        other => return Err(format!("unknown transport `{other}`")),
    };
    let mut cfg = CameraConfig::from_parts(
        CameraIdentity {
            id: row.id,
            name: row.name.clone(),
            url,
            transport,
        },
        record.settings.clone(),
        record.zones.clone(),
        record.masks.clone(),
    );
    cfg.recording = recording.unwrap_or_else(RecordingSettings::keep_forever);
    if let Some(sealed) = &record.credentials_sealed {
        let credentials = sealer.open(row.id, sealed).await.map_err(|e| {
            format!("the camera's credentials cannot be opened with the master key: {e}")
        })?;
        cfg.username = Some(credentials.username);
        cfg.password = Some(credentials.password);
    }
    cfg.check()
        .map_err(|e| format!("invalid camera configuration: {e}"))?;
    Ok(cfg)
}
