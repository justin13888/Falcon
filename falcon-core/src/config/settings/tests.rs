use std::time::Duration;

use proptest::prelude::*;

use super::*;
use crate::config::CameraPassword;

fn identity() -> CameraIdentity {
    CameraIdentity {
        id: CameraId::new(),
        name: "porch".into(),
        url: Url::parse("rtsp://cam.lan/main").unwrap(),
        transport: RtspTransport::Udp,
    }
}

#[test]
fn default_runtime_settings_pass_every_rule() {
    RuntimeSettings::default().check().unwrap();
}

#[test]
fn runtime_settings_round_trip_through_their_stored_json() {
    let mut settings = RuntimeSettings::default();
    settings.detection.enabled = false;
    settings.detection.analysis_fps = 2.5;
    settings.audio.enabled = true;
    settings.ingest.read_timeout = Duration::from_millis(1500);
    let json = serde_json::to_string(&settings).unwrap();
    let back: RuntimeSettings = serde_json::from_str(&json).unwrap();
    assert_eq!(back, settings);
}

#[test]
fn an_empty_document_is_the_defaults_and_a_stray_key_is_refused() {
    let empty: RuntimeSettings = serde_json::from_str("{}").unwrap();
    assert_eq!(empty, RuntimeSettings::default());
    let partial: RuntimeSettings =
        serde_json::from_str(r#"{"detection":{"enabled":false}}"#).unwrap();
    assert!(!partial.detection.enabled);
    assert_eq!(partial.detection.analysis_fps, 5.0);
    assert!(serde_json::from_str::<RuntimeSettings>(r#"{"cameras":{}}"#).is_err());
    assert!(serde_json::from_str::<RuntimeSettings>(r#"{"detection":{"enable":true}}"#).is_err());
}

#[test]
fn zero_ingest_bounds_are_refused() {
    let mut settings = RuntimeSettings::default();
    settings.ingest.connect_timeout = Duration::ZERO;
    let err = settings.check().unwrap_err();
    assert!(err.to_string().contains("non-zero"), "{err}");
    let mut settings = RuntimeSettings::default();
    settings.ingest.max_consecutive_invalid_frames = 0;
    assert!(settings.check().is_err());
}

#[test]
fn out_of_range_section_fields_are_refused() {
    let mut settings = RuntimeSettings::default();
    settings.detection.input_size = 330;
    assert!(settings.check().is_err());
    let mut settings = RuntimeSettings::default();
    settings.audio.trigger_classes = vec!["doorbell".into()];
    assert!(settings.check().is_err());
    for (min_confidence, match_frames) in [(1.1, 3), (-0.1, 3), (0.9, 0), (0.9, 21)] {
        let mut settings = RuntimeSettings::default();
        settings.plates.min_confidence = min_confidence;
        settings.plates.match_frames = match_frames;
        assert!(settings.check().is_err(), "{min_confidence} {match_frames}");
    }
}

/// adr/0080: nobody's plate is read until someone asks for it, and settings
/// stored before there were plates stay off.
#[test]
fn plates_are_off_until_turned_on() {
    let stored: RuntimeSettings = serde_json::from_str(r#"{"audio":{"enabled":true}}"#).unwrap();
    assert!(!stored.plates.enabled);
    assert_eq!(stored.plates, crate::PlateConfig::default());
}

/// adr/0081: no picture is embedded until someone asks for it, and settings
/// stored before there was a search stay off.
#[test]
fn search_is_off_until_turned_on() {
    let stored: RuntimeSettings = serde_json::from_str(r#"{"audio":{"enabled":true}}"#).unwrap();
    assert!(!stored.search.enabled);
    assert_eq!(stored.search, crate::SearchConfig::default());
}

/// adr/0083: nothing is described until someone asks for it, and settings
/// stored before there were descriptions stay off.
#[test]
fn descriptions_are_off_until_turned_on() {
    let stored: RuntimeSettings = serde_json::from_str(r#"{"audio":{"enabled":true}}"#).unwrap();
    assert!(!stored.descriptions.enabled);
    assert_eq!(stored.descriptions, crate::DescriptionConfig::default());
}

/// adr/0046 pins what a camera that names no settings runs with.
#[test]
fn camera_settings_defaults_are_pinned() {
    let d = CameraSettings::default();
    assert_eq!(d.segment_duration_seconds, 2.0);
    assert!(d.detection_enabled && d.face_enabled);
    assert!(!d.talkback_enabled);
    assert_eq!(d.motion_source, MotionSource::Luma);
    assert!(d.llhls);
    assert!(d.substream_url.is_none() && d.onvif_url.is_none());
    d.validate().unwrap();
    let empty: CameraSettings = serde_json::from_str("{}").unwrap();
    assert_eq!(empty, d);
    assert!(serde_json::from_str::<CameraSettings>(r#"{"password_env":"X"}"#).is_err());
}

#[test]
fn an_assembled_camera_with_default_settings_validates() {
    let cfg = CameraConfig::from_parts(identity(), CameraSettings::default(), vec![], vec![]);
    cfg.validate().unwrap();
    assert!(cfg.password.is_none() && cfg.username.is_none());
    assert_eq!(cfg.identity(), identity_with(cfg.id));
}

fn identity_with(id: CameraId) -> CameraIdentity {
    CameraIdentity { id, ..identity() }
}

#[test]
fn a_password_is_redacted_and_never_serialized() {
    let mut cfg = CameraConfig::from_parts(identity(), CameraSettings::default(), vec![], vec![]);
    cfg.username = Some("admin".into());
    cfg.password = Some(CameraPassword::new("hunter2"));
    cfg.validate().unwrap();
    assert!(!format!("{cfg:?}").contains("hunter2"));
    assert!(!serde_json::to_string(&cfg).unwrap().contains("hunter2"));
    assert_eq!(cfg.password.as_ref().unwrap().expose(), "hunter2");
}

fn arb_settings() -> impl Strategy<Value = CameraSettings> {
    (
        (any::<bool>(), any::<bool>(), any::<bool>()),
        (any::<bool>(), any::<bool>(), 1u8..=255),
        (1.0f32..=60.0, 0.1f32..=4.0, 0.001f32..=1.0),
        (0.0f64..=3600.0, 0.0f64..=86400.0, 0.0f64..=3600.0),
        prop_oneof![
            Just(MotionSource::Luma),
            Just(MotionSource::Onvif),
            Just(MotionSource::Both)
        ],
        proptest::option::of(Just(Url::parse("rtsp://cam.lan/sub").unwrap())),
    )
        .prop_map(
            |(
                (onvif_events, llhls, detection_enabled),
                (face_enabled, talkback_enabled, motion_luma_threshold),
                (segment, part, sensitivity),
                (hold, max_alarm, cooldown),
                motion_source,
                substream_url,
            )| CameraSettings {
                substream_url,
                onvif_url: onvif_events.then(|| Url::parse("http://cam.lan/onvif").unwrap()),
                onvif_events,
                motion_source,
                onvif_motion_hold_seconds: hold,
                onvif_max_alarm_seconds: max_alarm,
                segment_duration_seconds: segment,
                llhls,
                part_duration_seconds: part,
                motion_sensitivity: sensitivity,
                motion_luma_threshold,
                motion_cooldown_seconds: cooldown,
                detection_enabled,
                face_enabled,
                talkback_enabled,
            },
        )
}

proptest! {
    /// Splitting a camera into what the database holds and assembling it
    /// back loses nothing: the stored settings document is exactly the
    /// assembled camera's settings, and survives its JSON column.
    #[test]
    fn settings_survive_assembly_and_storage(settings in arb_settings()) {
        let cfg = CameraConfig::from_parts(identity(), settings.clone(), vec![], vec![]);
        prop_assert_eq!(cfg.settings(), settings.clone());
        let json = serde_json::to_string(&settings).unwrap();
        let stored: CameraSettings = serde_json::from_str(&json).unwrap();
        prop_assert_eq!(stored, settings);
    }
}
