use super::*;

/// What GET returns, PUT accepts back unchanged: the defaults survive
/// the wire, floats and durations included.
#[test]
fn the_wire_form_round_trips_the_settings() {
    let mut settings = RuntimeSettings::default();
    settings.ingest.read_timeout = Duration::from_millis(1_250);
    settings.detection.confidence_threshold = 0.45;
    settings.detection.analysis_lag_threshold = Duration::from_millis(1_500);
    settings.detection.analysis_fps_floor = 0.7;
    settings.audio.enabled = true;
    settings.plates = PlateConfig {
        enabled: true,
        detector_model_path: "find.onnx".into(),
        detector_model_sha256: Some("a1".into()),
        reader_model_path: "read.onnx".into(),
        reader_model_sha256: Some("b2".into()),
        min_confidence: 0.85,
        match_frames: 4,
    };
    settings.search = SearchConfig {
        enabled: true,
        image_model_path: "see.onnx".into(),
        image_model_sha256: Some("c3".into()),
        text_model_path: "say.onnx".into(),
        text_model_sha256: Some("d4".into()),
        vocabulary_path: "words.txt".into(),
        vocabulary_sha256: Some("e5".into()),
    };
    settings.descriptions = DescriptionConfig {
        enabled: true,
        vision_model_path: "look.onnx".into(),
        vision_model_sha256: Some("f6".into()),
        embeddings_model_path: "tokens.onnx".into(),
        embeddings_model_sha256: Some("a7".into()),
        decoder_model_path: "write.onnx".into(),
        decoder_model_sha256: Some("b8".into()),
        vocabulary_path: "words.json".into(),
        vocabulary_sha256: Some("c9".into()),
    };
    settings.detection.motion_frame_height = 180;
    settings.detection.motion_contrast_normalization = false;
    settings.detection.motion_calibration = Duration::from_millis(2_500);
    settings.detection.motion_lightswitch_fraction = 0.7;
    settings.detection.motion_static_time = Duration::from_secs(45);
    settings.detection.motion_min_frames = 4;
    let shown = Settings::new(&falcon_db::StoredSettings {
        settings: settings.clone(),
        revision: 3,
        updated_at: None,
    });
    assert_eq!(shown.detection.confidence_threshold, 0.45);
    assert_eq!(shown.ingest.read_timeout_seconds, 1.25);
    let back = UpdateSettings {
        revision: shown.revision,
        ingest: shown.ingest,
        detection: shown.detection,
        face: shown.face,
        plates: shown.plates,
        search: shown.search,
        descriptions: shown.descriptions,
        audio: shown.audio,
    }
    .into_settings()
    .unwrap();
    assert_eq!(back, settings);
}

#[test]
fn durations_round_to_the_millisecond_and_refuse_nonsense() {
    assert_eq!(duration("x", 1.2344).unwrap(), Duration::from_millis(1_234));
    assert_eq!(duration("x", 0.0).unwrap(), Duration::ZERO);
    for bad in [-1.0, f64::NAN, f64::INFINITY, 1.0e12] {
        let err = duration("ingest.read_timeout_seconds", bad).unwrap_err();
        assert!(err.contains("ingest.read_timeout_seconds"), "{err}");
    }
}
