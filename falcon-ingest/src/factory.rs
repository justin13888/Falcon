//! Ingest selection: which [`CameraIngest`] a camera's configuration builds.
//! Used by the server's camera chains; the camera doctor builds its RTSP
//! ingest directly, since it takes only `rtsp://` URLs.

use std::sync::Arc;

use falcon_core::{CameraConfig, CameraMeter};
use url::Url;

use crate::ingest::{CameraIngest, RetinaCameraIngest, SyntheticCameraIngest};

/// A camera URL whose scheme no ingest implements. Config validation accepts
/// only `rtsp://` and `synthetic://`, so reaching this is defensive.
#[derive(Debug, thiserror::Error)]
#[error(
    "unsupported camera URL scheme `{0}` reached wiring; config validation accepts only \
     rtsp:// and synthetic:// (docs/reference/configuration.md)"
)]
pub struct UnsupportedCameraScheme(pub String);

/// Which ingest implementation a camera's URL selects. Pure so the scheme
/// dispatch is unit-testable without opening any connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IngestKind {
    /// Production RTSP ingest (`rtsp://`).
    Retina,
    /// Synthetic test-pattern ingest, selected only by an explicit
    /// `synthetic://` URL (dev/test/bench configs).
    Synthetic,
}

pub fn select_ingest_kind(url: &Url) -> Result<IngestKind, UnsupportedCameraScheme> {
    match url.scheme() {
        "rtsp" => Ok(IngestKind::Retina),
        "synthetic" => Ok(IngestKind::Synthetic),
        other => Err(UnsupportedCameraScheme(other.to_owned())),
    }
}

/// Cadence of a `synthetic://` camera. Without parameters: keyframe every 30
/// frames at a frame interval of `segment_duration / 30`, i.e. exactly one
/// keyframe (and one segment cut) per target segment duration. `?fps=`
/// overrides the frame interval to `1/fps`; `?keyframe_every=` overrides the
/// keyframe cadence. Both were range-checked at config load, so unparsable
/// values here keep the defaults defensively.
pub fn synthetic_cadence(cam_cfg: &CameraConfig) -> (u32, std::time::Duration) {
    let mut keyframe_every = 30u32;
    let mut frame_interval =
        std::time::Duration::from_secs_f64(f64::from(cam_cfg.segment_duration_seconds) / 30.0);
    for (key, value) in cam_cfg.url.query_pairs() {
        match (key.as_ref(), value.parse::<u32>()) {
            ("fps", Ok(fps)) if fps > 0 => {
                frame_interval = std::time::Duration::from_secs_f64(1.0 / f64::from(fps));
            }
            ("keyframe_every", Ok(n)) if n > 0 => keyframe_every = n,
            _ => {}
        }
    }
    (keyframe_every, frame_interval)
}

/// The concrete ingest [`construct_camera_ingest`] built — kept typed (not
/// yet erased to `dyn CameraIngest`) so tests can assert the wiring reached
/// the constructed value (e.g. the audio flag on the Retina ingest) rather
/// than merely observing that dispatch compiled.
#[derive(Debug)]
pub enum BuiltCameraIngest {
    Retina(RetinaCameraIngest),
    Synthetic(SyntheticCameraIngest),
}

impl BuiltCameraIngest {
    /// Type-erased, telling `meter` of the camera's clock where it has one.
    #[must_use]
    pub fn metered(self, meter: Arc<CameraMeter>) -> Arc<dyn CameraIngest> {
        match self {
            Self::Retina(ingest) => Arc::new(ingest.with_meter(meter)),
            Self::Synthetic(ingest) => Arc::new(ingest),
        }
    }
}

/// Build the camera's ingest per the selection matrix. `rtsp://` cameras get
/// the production `RetinaCameraIngest`; `synthetic://` cameras get the
/// `SyntheticCameraIngest` with [`synthetic_cadence`]; anything else is a
/// defensive error (unreachable past config validation). `audio_enabled` wires
/// `audio.enabled` to `RetinaCameraIngest::with_audio`: with the subsystem off
/// (the default) no audio stream is ever SETUP — ingest audio stays off end to
/// end.
pub fn construct_camera_ingest(
    cam_cfg: &CameraConfig,
    ingest_cfg: &falcon_core::IngestConfig,
    audio_enabled: bool,
) -> Result<BuiltCameraIngest, UnsupportedCameraScheme> {
    Ok(match select_ingest_kind(&cam_cfg.url)? {
        IngestKind::Retina => BuiltCameraIngest::Retina(
            RetinaCameraIngest::new(cam_cfg.id, cam_cfg)
                .with_ingest_config(ingest_cfg.clone())
                .with_audio(audio_enabled),
        ),
        IngestKind::Synthetic => {
            let (keyframe_every, frame_interval) = synthetic_cadence(cam_cfg);
            BuiltCameraIngest::Synthetic(
                SyntheticCameraIngest::new(cam_cfg.id)
                    .with_keyframe_every(keyframe_every)
                    .with_frame_interval(frame_interval),
            )
        }
    })
}

/// [`construct_camera_ingest`], type-erased for the supervised chain.
pub fn build_camera_ingest(
    cam_cfg: &CameraConfig,
    ingest_cfg: &falcon_core::IngestConfig,
    audio_enabled: bool,
) -> Result<Arc<dyn CameraIngest>, UnsupportedCameraScheme> {
    Ok(
        match construct_camera_ingest(cam_cfg, ingest_cfg, audio_enabled)? {
            BuiltCameraIngest::Retina(ingest) => Arc::new(ingest),
            BuiltCameraIngest::Synthetic(ingest) => Arc::new(ingest),
        },
    )
}

/// The ingest for a camera's substream, or `None` when it has no
/// `substream_url` (adr/0011). Same credentials and transport as the main
/// stream; audio is never set up on it.
pub fn build_substream_ingest(
    cam_cfg: &CameraConfig,
    ingest_cfg: &falcon_core::IngestConfig,
) -> Result<Option<Arc<dyn CameraIngest>>, UnsupportedCameraScheme> {
    let Some(url) = &cam_cfg.substream_url else {
        return Ok(None);
    };
    let sub = CameraConfig {
        url: url.clone(),
        substream_url: None,
        ..cam_cfg.clone()
    };
    build_camera_ingest(&sub, ingest_cfg, false).map(Some)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use falcon_core::{CameraId, RtspTransport};

    use super::*;

    /// A `synthetic://` camera with the default cadence.
    fn camera() -> CameraConfig {
        let id = CameraId::new();
        CameraConfig {
            id,
            name: format!("synthetic-{id}"),
            url: Url::parse("synthetic://test-pattern/stream").unwrap(),
            substream_url: None,
            username: None,
            password_env: None,
            password: None,
            onvif_url: None,
            onvif_events: false,
            motion_source: falcon_core::MotionSource::Luma,
            onvif_motion_hold_seconds: 5.0,
            onvif_max_alarm_seconds: 300.0,
            transport: RtspTransport::Tcp,
            segment_duration_seconds: 2.0,
            llhls: false,
            part_duration_seconds: 0.5,
            recording: falcon_core::RecordingSettings::default(),
            motion_sensitivity: 0.02,
            motion_luma_threshold: 12,
            motion_cooldown_seconds: 10.0,
            zones: Vec::new(),
            masks: Vec::new(),
            detection_enabled: true,
            face_enabled: true,
            talkback_enabled: false,
        }
    }

    #[test]
    fn substream_ingest_exists_only_with_a_substream_url() {
        let ingest_cfg = falcon_core::IngestConfig::default();
        let mut cam = camera();
        assert!(build_substream_ingest(&cam, &ingest_cfg).unwrap().is_none());
        cam.substream_url = Some(Url::parse("synthetic://test-pattern/sub").unwrap());
        let sub = build_substream_ingest(&cam, &ingest_cfg).unwrap().unwrap();
        assert_eq!(sub.camera_id(), cam.id);
    }

    /// `audio.enabled` reaches
    /// `RetinaCameraIngest::with_audio` through the wiring's own dispatch
    /// (`construct_camera_ingest`) — asserted on the constructed concrete
    /// ingest for both flag values — and stays off by default.
    #[test]
    fn camera_ingest_wires_the_audio_flag() {
        let mut cfg = camera();
        cfg.url = Url::parse("rtsp://cam.example/stream").unwrap();
        let ingest_cfg = falcon_core::IngestConfig::default();
        // The direct constructor defaults off; the wiring's flag is what
        // flips it.
        let direct = RetinaCameraIngest::new(cfg.id, &cfg).with_ingest_config(ingest_cfg.clone());
        assert!(!direct.audio_enabled());
        for enabled in [false, true] {
            let built = construct_camera_ingest(&cfg, &ingest_cfg, enabled).unwrap();
            match built {
                BuiltCameraIngest::Retina(ingest) => {
                    assert_eq!(
                        ingest.audio_enabled(),
                        enabled,
                        "the wiring must pass audio.enabled through"
                    );
                }
                BuiltCameraIngest::Synthetic(_) => panic!("rtsp:// must build the Retina ingest"),
            }
        }
        // The synthetic ingest carries no audio path; the dispatch still
        // selects it for synthetic:// regardless of the flag.
        let synthetic_cfg = camera();
        assert!(matches!(
            construct_camera_ingest(&synthetic_cfg, &ingest_cfg, true).unwrap(),
            BuiltCameraIngest::Synthetic(_)
        ));
    }

    #[test]
    fn rtsp_scheme_selects_retina_ingest() {
        // `cameras.*.url` with an `rtsp://` scheme selects the production
        // ingest.
        let url = Url::parse("rtsp://cam.example/stream").unwrap();
        assert_eq!(select_ingest_kind(&url).unwrap(), IngestKind::Retina);
    }

    #[test]
    fn synthetic_scheme_selects_synthetic_ingest() {
        // Only the explicit `synthetic://` scheme selects the test-pattern
        // generator.
        let url = Url::parse("synthetic://cam/stream").unwrap();
        assert_eq!(select_ingest_kind(&url).unwrap(), IngestKind::Synthetic);
    }

    #[test]
    fn unknown_schemes_are_wiring_errors() {
        // No silent fallback: a scheme config validation would reject must be
        // a defensive error here too, never a synthetic ingest.
        for u in ["http://cam.example/mjpeg", "https://cam.example/mjpeg"] {
            let url = Url::parse(u).unwrap();
            assert!(
                matches!(select_ingest_kind(&url), Err(UnsupportedCameraScheme(_))),
                "{u}"
            );
        }
    }

    #[test]
    fn synthetic_cadence_defaults_are_one_keyframe_per_segment() {
        let cam = camera();
        let (keyframe_every, interval) = synthetic_cadence(&cam);
        assert_eq!(keyframe_every, 30);
        // 2 s segments / 30 frames ≈ 66.7 ms per frame.
        assert_eq!(interval, std::time::Duration::from_secs_f64(2.0 / 30.0));
    }

    #[test]
    fn synthetic_cadence_reads_url_parameters() {
        let mut cam = camera();
        cam.url = Url::parse("synthetic://cam/stream?fps=10&keyframe_every=5").unwrap();
        let (keyframe_every, interval) = synthetic_cadence(&cam);
        assert_eq!(keyframe_every, 5);
        assert_eq!(interval, std::time::Duration::from_secs_f64(0.1));
    }
}
