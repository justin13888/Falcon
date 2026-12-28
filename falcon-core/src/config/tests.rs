use figment::Jail;

use super::camera::validate_camera_config;
use super::*;
use crate::ids::CameraId;
use crate::recording::RecordingSettings;
use std::time::Duration;
use url::Url;

// All tests that touch `FalconConfig::load` go through `Jail::expect_with`
// so they share the same global lock and never see leaked `FALCON_*` env
// vars from sibling tests.

#[test]
fn defaults_validate_and_have_sensible_shape() {
    Jail::expect_with(|_jail| {
        let cfg = FalconConfig::default();
        cfg.validate()
            .map_err(|e| figment::Error::from(e.to_string()))?;
        assert_eq!(cfg.server.bind, "127.0.0.1:3000");
        assert_eq!(cfg.server.ops_bind, "127.0.0.1:9464");
        assert!(cfg.storage.fallback_budget.as_secs() == 10);
        Ok(())
    });
}

/// The ops listener is separate (adr/0076): naming the main bind again is
/// a load error, while two ephemeral `:0` binds are two fresh ports.
#[test]
fn ops_bind_must_differ_from_the_main_bind() {
    let mut server = ServerConfig {
        bind: "0.0.0.0:3000".to_string(),
        ops_bind: "0.0.0.0:3000".to_string(),
        ..ServerConfig::default()
    };
    let err = server.validate().unwrap_err();
    assert!(err.to_string().contains("server.ops_bind"), "{err}");
    server.ops_bind = "0.0.0.0:3001".to_string();
    assert!(server.validate().is_ok());
    server.bind = "127.0.0.1:0".to_string();
    server.ops_bind = "127.0.0.1:0".to_string();
    assert!(server.validate().is_ok());
}

/// The WAL checkpoint policy is a pinned durability contract, not an
/// incidental default: `1000` reproduces SQLite's implicit auto-checkpoint,
/// `journal_size_limit_bytes` caps a `-wal` that would otherwise never shrink,
/// and shutdown truncates.
#[test]
fn database_checkpoint_defaults_are_pinned() {
    let db = DatabaseConfig::default();
    assert_eq!(db.wal_autocheckpoint_pages, 1000);
    assert_eq!(db.journal_size_limit_bytes, 67_108_864);
    assert!(db.checkpoint_on_shutdown);
}

/// Out-of-range checkpoint tuning must fail at load, not silently clamp.
#[test]
fn database_checkpoint_bounds_are_validated() {
    let cfg = DatabaseConfig {
        wal_autocheckpoint_pages: 1_000_001,
        ..DatabaseConfig::default()
    };
    assert!(cfg.validate().is_err());
}

/// A camera nobody configured is served as LL-HLS (adr/0068).
#[test]
fn llhls_is_on_unless_a_camera_turns_it_off() {
    Jail::expect_with(|jail| {
        jail.create_file(
            "config.toml",
            r#"
                    [auth]
                    enabled = false
                    [cameras.front]
                    id = "11111111-1111-1111-1111-111111111111"
                    name = "front"
                    url = "rtsp://example/stream"
                    segment_duration_seconds = 2.0
                    detection_enabled = false
                    face_enabled = false
                "#,
        )?;
        let cfg = ConfigImport::load(Path::new("config.toml"))
            .map_err(|e| figment::Error::from(e.to_string()))?;
        let camera = &cfg.cameras["front"];
        assert!(camera.llhls, "llhls must default on");
        assert!(
            (camera.part_duration_seconds - 0.5).abs() < f32::EPSILON,
            "the part target keeps its pinned default"
        );
        Ok(())
    });
}

/// The struct every cross-field test starts from.
fn sample_camera() -> CameraConfig {
    CameraConfig {
        id: CameraId::new(),
        name: "x".into(),
        url: Url::parse("rtsp://example/stream").unwrap(),
        substream_url: None,
        username: None,
        password_env: None,
        password: None,
        onvif_url: None,
        onvif_events: false,
        motion_source: MotionSource::Luma,
        onvif_motion_hold_seconds: 5.0,
        onvif_max_alarm_seconds: 300.0,
        transport: RtspTransport::Tcp,
        segment_duration_seconds: 2.0,
        llhls: false,
        part_duration_seconds: 0.5,
        recording: RecordingSettings::default(),
        motion_sensitivity: 0.02,
        motion_luma_threshold: 12,
        motion_cooldown_seconds: 10.0,
        zones: Vec::new(),
        masks: Vec::new(),
        detection_enabled: false,
        face_enabled: false,
        talkback_enabled: false,
    }
}

/// The two cross-field rules between playlists and segments must fail at load rather
/// than produce a playlist that promises what the recorder cannot cut, or
/// a subscription with nowhere to connect.
#[test]
fn camera_cross_field_rules_are_enforced() {
    let base = sample_camera();

    let mut too_long = base.clone();
    too_long.part_duration_seconds = 3.0;
    assert!(
        validate_camera_config(&too_long).is_err(),
        "a part longer than its segment must be refused"
    );

    let mut events_without_url = base.clone();
    events_without_url.onvif_events = true;
    events_without_url.onvif_url = None;
    assert!(
        validate_camera_config(&events_without_url).is_err(),
        "onvif_events without onvif_url must be refused"
    );

    let mut bad_recording = base.clone();
    bad_recording.recording.event_days = 3651;
    assert_eq!(
        validate_camera_config(&bad_recording)
            .unwrap_err()
            .code
            .as_ref(),
        "recording_days_out_of_range",
        "a camera's recording settings are validated with it"
    );

    assert!(validate_camera_config(&base).is_ok());
}

/// A substream follows the main URL's scheme rules: rtsp, or synthetic
/// with only the known parameters.
#[test]
fn substream_url_scheme_is_validated() {
    let mut camera = sample_camera();
    camera.substream_url = Some(Url::parse("rtsp://cam.lan/sub").unwrap());
    assert!(validate_camera_config(&camera).is_ok());

    camera.substream_url = Some(Url::parse("synthetic://sub/stream?fps=5").unwrap());
    assert!(validate_camera_config(&camera).is_ok());

    camera.substream_url = Some(Url::parse("synthetic://sub/stream?speed=5").unwrap());
    assert!(
        validate_camera_config(&camera).is_err(),
        "an unknown synthetic parameter must be refused on the substream too"
    );

    camera.substream_url = Some(Url::parse("http://cam.lan/sub").unwrap());
    assert!(validate_camera_config(&camera).is_err());
}

/// The analysis defaults are the CPU-first ones (adr/0011, adr/0012):
/// 5 fps substream sampling, the pinned detector run at 320 pixels
/// (adr/0055; INT8 is issue 116), OpenVINO when
/// available, every core but one for inference.
#[test]
fn detection_defaults_are_cpu_first() {
    let detection = DetectionConfig::default();
    assert!((detection.analysis_fps - 5.0).abs() < f32::EPSILON);
    assert_eq!(detection.input_size, 320);
    assert_eq!(detection.model_path, PathBuf::from("models/yolo11n.onnx"));
    assert_eq!(detection.execution_provider, ExecutionProvider::Auto);
    assert_eq!(detection.inference_threads, 0);
    assert!(detection.validate().is_ok());
}

/// The face defaults are the pinned SCRFD and ArcFace pair (adr/0055)
/// at SCRFD's own 0.5 score threshold.
#[test]
fn face_defaults_are_the_pinned_scrfd_pair() {
    let face = FaceConfig::default();
    assert!(face.enabled);
    assert_eq!(
        face.detector_model_path,
        PathBuf::from("models/scrfd-500m.onnx")
    );
    assert_eq!(
        face.embedder_model_path,
        PathBuf::from("models/arcface-mbf.onnx")
    );
    assert!((face.detector_confidence - 0.5).abs() < f32::EPSILON);
    assert!((face.match_threshold - 0.55).abs() < f32::EPSILON);
    assert!(face.validate().is_ok());
}

/// adr/0074: naming takes several frames and a margin unless configured
/// otherwise, and settings stored before these keys gain the defaults.
#[test]
fn face_rules_default_and_have_bounds() {
    let stored: FaceConfig = serde_json::from_str(r#"{"match_threshold": 0.2}"#).unwrap();
    assert_eq!(
        stored,
        FaceConfig {
            match_threshold: 0.2,
            ..FaceConfig::default()
        }
    );
    assert!(stored.validate().is_ok());
    assert_eq!(stored.match_frames, 3);
    assert!(stored.match_margin > 0.0);
    assert!(!stored.memory_enabled, "keeping faces is opt-in");
    assert_eq!(stored.memory_retention, Duration::from_secs(7 * 86_400));
    for broken in [
        r#"{"match_frames": 0}"#,
        r#"{"match_frames": 21}"#,
        r#"{"match_margin": 1.5}"#,
        r#"{"unknown_threshold": -0.1}"#,
        r#"{"min_sharpness": -1.0}"#,
        r#"{"recognition_confidence": 1.1}"#,
        r#"{"memory_retention": "59m"}"#,
        r#"{"memory_retention": "91d"}"#,
        r#"{"memory_max_faces": 0}"#,
        r#"{"memory_max_faces": 1001}"#,
    ] {
        let config: FaceConfig = serde_json::from_str(broken).unwrap();
        assert!(config.validate().is_err(), "{broken}");
    }
}

#[test]
fn inference_threads_leave_one_core_for_the_runtime() {
    let auto = DetectionConfig::default();
    assert_eq!(auto.resolved_inference_threads(4), 3);
    assert_eq!(auto.resolved_inference_threads(1), 1);
    assert_eq!(auto.resolved_inference_threads(0), 1);
    let pinned = DetectionConfig {
        inference_threads: 2,
        ..DetectionConfig::default()
    };
    assert_eq!(pinned.resolved_inference_threads(16), 2);
}

#[test]
fn detection_bounds_are_validated() {
    for bad in [
        DetectionConfig {
            input_size: 330,
            ..DetectionConfig::default()
        },
        DetectionConfig {
            analysis_fps: 0.0,
            ..DetectionConfig::default()
        },
        DetectionConfig {
            max_batch: 0,
            ..DetectionConfig::default()
        },
        DetectionConfig {
            openvino_device: String::new(),
            ..DetectionConfig::default()
        },
    ] {
        assert!(bad.validate().is_err(), "{bad:?} must be refused");
    }
}

/// The motion knobs (adr/0058) accept their documented bounds and
/// nothing past them.
#[test]
fn motion_knobs_are_bounded() {
    type Set = fn(&mut DetectionConfig);
    let accepted: [Set; 10] = [
        |c| c.motion_frame_height = 50,
        |c| c.motion_frame_height = 720,
        |c| c.motion_calibration = Duration::ZERO,
        |c| c.motion_calibration = Duration::from_secs(60),
        |c| c.motion_lightswitch_fraction = 0.1,
        |c| c.motion_lightswitch_fraction = 1.0,
        |c| c.motion_static_time = Duration::from_secs(1),
        |c| c.motion_static_time = Duration::from_secs(3600),
        |c| c.motion_min_frames = 1,
        |c| c.motion_min_frames = 30,
    ];
    let refused: [Set; 9] = [
        |c| c.motion_frame_height = 49,
        |c| c.motion_frame_height = 721,
        |c| c.motion_calibration = Duration::from_millis(60_001),
        |c| c.motion_lightswitch_fraction = 0.09,
        |c| c.motion_lightswitch_fraction = 1.01,
        |c| c.motion_static_time = Duration::from_millis(999),
        |c| c.motion_static_time = Duration::from_millis(3_600_001),
        |c| c.motion_min_frames = 0,
        |c| c.motion_min_frames = 31,
    ];
    let valid = |set: &Set| {
        let mut config = DetectionConfig::default();
        set(&mut config);
        config.validate().is_ok()
    };
    for (i, set) in accepted.iter().enumerate() {
        assert!(valid(set), "accepted case {i}");
    }
    for (i, set) in refused.iter().enumerate() {
        assert!(!valid(set), "refused case {i}");
    }
}

/// The rate-shedding knobs (adr/0062) accept their documented bounds and
/// nothing past them; a floor above the rate is allowed, and turns
/// shedding off.
#[test]
fn shedding_knobs_are_bounded() {
    let config = |millis, fps_floor| DetectionConfig {
        analysis_lag_threshold: Duration::from_millis(millis),
        analysis_fps_floor: fps_floor,
        ..DetectionConfig::default()
    };
    for (millis, fps_floor) in [(100, 0.5), (10_000, 30.0)] {
        let config = config(millis, fps_floor);
        assert!(config.validate().is_ok(), "{millis} ms, {fps_floor} fps");
    }
    for (millis, fps_floor) in [(99, 1.0), (10_001, 1.0), (1_000, 0.49), (1_000, 30.1)] {
        let config = config(millis, fps_floor);
        assert!(config.validate().is_err(), "{millis} ms, {fps_floor} fps");
    }
}

/// A review gap below the one-second review tick would close the open
/// item on every analysed frame, one item per frame rather than per
/// activity, so it is refused at load (adr/0047).
#[test]
fn review_gap_is_at_least_one_second() {
    for (gap, ok) in [
        (Duration::ZERO, false),
        (Duration::from_millis(999), false),
        (Duration::from_secs(1), true),
        (Duration::from_secs(30), true),
    ] {
        let cfg = DetectionConfig {
            review_gap: gap,
            ..DetectionConfig::default()
        };
        assert_eq!(cfg.validate().is_ok(), ok, "{gap:?}");
    }
    Jail::expect_with(|jail| {
        jail.create_file(
            "config.toml",
            r#"
                    [detection]
                    review_gap = "0s"
                "#,
        )?;
        let err = ConfigImport::load(Path::new("config.toml")).unwrap_err();
        assert!(err.to_string().contains("review_gap"), "{err}");
        Ok(())
    });
}

#[test]
fn execution_provider_parses_lowercase() {
    Jail::expect_with(|jail| {
        jail.create_file(
            "config.toml",
            r#"
                    [auth]
                    enabled = false
                    [detection]
                    execution_provider = "openvino"
                    openvino_device = "GPU"
                "#,
        )?;
        let cfg = ConfigImport::load(Path::new("config.toml"))
            .map_err(|e| figment::Error::from(e.to_string()))?;
        assert_eq!(
            cfg.detection.as_ref().unwrap().execution_provider,
            ExecutionProvider::Openvino
        );
        assert_eq!(cfg.detection.as_ref().unwrap().openvino_device, "GPU");
        Ok(())
    });
}

/// The `[audio]` defaults are the pinned ones — off by default, 30s
/// debounce/cooldown, and the three non-speech trigger classes.
#[test]
fn audio_defaults_are_pinned() {
    let audio = AudioConfig::default();
    assert!(!audio.enabled, "audio must be off by default");
    assert_eq!(audio.model_path, PathBuf::from("models/yamnet.onnx"));
    assert!((audio.confidence_threshold - 0.60).abs() < f32::EPSILON);
    assert_eq!(audio.event_debounce, Duration::from_secs(30));
    assert!(audio.trigger_recording);
    assert_eq!(
        audio.trigger_classes,
        vec!["sharp_sound", "alarm", "glass_break"],
        "speech must not trigger recording by default"
    );
    assert_eq!(audio.trigger_cooldown, Duration::from_secs(30));
    assert_eq!(audio.max_batch, 9, "one camera's 4.8 s buffer per batch");
    assert!(audio.validate().is_ok());
}

#[test]
fn audio_batch_bounds_are_validated() {
    for (max_batch, ok) in [(0, false), (1, true), (64, true), (65, false)] {
        let audio = AudioConfig {
            max_batch,
            ..AudioConfig::default()
        };
        assert_eq!(audio.validate().is_ok(), ok, "max_batch = {max_batch}");
    }
}

/// A misspelled trigger class is a load error, not a silently dead trigger.
#[test]
fn audio_rejects_unknown_trigger_class() {
    let audio = AudioConfig {
        trigger_classes: vec!["glass_brake".to_string()],
        ..AudioConfig::default()
    };
    let err = audio.validate().expect_err("must reject unknown class");
    assert!(err.to_string().contains("glass_brake"));
}

#[test]
fn toml_round_trip_with_camera() {
    Jail::expect_with(|jail| {
        // Encryption is enabled below, so the referenced key must be
        // present. The var name is deliberately *not* `FALCON_`-prefixed:
        // figment's `Env::prefixed("FALCON_")` provider would otherwise try
        // to parse it as a config key and trip `deny_unknown_fields`.
        jail.set_env(
            "TEST_MASTER_KEY",
            "dGVzdC1tYXN0ZXIta2V5LTMyLWJ5dGVzLXBhZA==",
        );
        jail.create_file(
            "config.toml",
            r#"
                    [server]
                    bind = "127.0.0.1:8081"
                    enable_ui = false

                    [auth]
                    enabled = false

                    [storage.primary]
                    kind = "filesystem"
                    root = "/var/lib/falcon/segments"

                    [storage]
                    fallback_budget = "8s"

                    [storage.encryption]
                    enabled = true
                    [storage.encryption.key_vault]
                    source = "env"
                    var = "TEST_MASTER_KEY"

                    [cameras.front_door]
                    id = "0192f7b8-7c80-7000-8000-000000000001"
                    name = "Front door"
                    url = "rtsp://cam-1.lan:554/h264/main"
                    segment_duration_seconds = 2.0
                    recording = { continuous_days = 30 }
                    detection_enabled = true
                    face_enabled = true
                "#,
        )?;
        // An old single-file configuration: the bootstrap loader refuses
        // its camera, naming the import, and the import reads the
        // camera while ignoring the bootstrap sections (adr/0046).
        let err = FalconConfig::load(Some(Path::new("config.toml"))).unwrap_err();
        assert!(
            matches!(&err, ConfigError::MovedToDatabase { section } if section == "cameras"),
            "{err:?}"
        );
        assert!(err.to_string().contains("falcon config import"), "{err}");
        let import = ConfigImport::load(Path::new("config.toml")).unwrap();
        assert!(!import.has_settings());
        assert_eq!(import.cameras.len(), 1);
        let cam = &import.cameras["front_door"];
        assert_eq!(cam.name, "Front door");
        assert_eq!(cam.url.scheme(), "rtsp");
        assert_eq!(cam.recording.continuous_days, 30);

        // Without the camera, the same file is a valid bootstrap file.
        let bootstrap = std::fs::read_to_string("config.toml")
            .unwrap()
            .split("[cameras.front_door]")
            .next()
            .unwrap()
            .to_owned();
        jail.create_file("config.toml", &bootstrap)?;
        let cfg = FalconConfig::load(Some(Path::new("config.toml"))).unwrap();
        assert_eq!(cfg.server.bind, "127.0.0.1:8081");
        assert!(!cfg.server.enable_ui);
        assert_eq!(cfg.storage.fallback_budget, Duration::from_secs(8));
        assert!(cfg.storage.encryption.enabled);
        Ok(())
    });
}

/// Every section that moved into the database is a pointed error in
/// the bootstrap file and in the environment (adr/0046).
#[test]
fn moved_sections_are_refused_with_the_import_named() {
    for section in MOVED_TO_DATABASE {
        Jail::expect_with(|jail| {
            jail.create_file("config.toml", &format!("[{section}]\n"))?;
            let err = FalconConfig::load(Some(Path::new("config.toml"))).unwrap_err();
            assert!(
                matches!(&err, ConfigError::MovedToDatabase { section: s } if s == section),
                "{section}: {err:?}"
            );
            Ok(())
        });
    }
    Jail::expect_with(|jail| {
        jail.set_env("FALCON_DETECTION__ENABLED", "false");
        let err = FalconConfig::load(None).unwrap_err();
        assert!(
            matches!(&err, ConfigError::MovedToDatabase { section } if section == "detection"),
            "{err:?}"
        );
        assert!(err.to_string().contains("FALCON_DETECTION__"), "{err}");
        Ok(())
    });
}

/// An import replaces the settings sections it carries and keeps the
/// rest; a broken section is refused before anything is written.
#[test]
fn an_import_lays_its_sections_over_the_stored_settings() {
    let import = ConfigImport::from_toml_str(
        r#"
                [detection]
                enabled = false
                [ingest]
                read_timeout = "45s"
            "#,
    )
    .unwrap();
    assert!(import.has_settings());
    let mut stored = RuntimeSettings::default();
    stored.audio.enabled = true;
    stored.face.match_threshold = 0.7;
    let merged = import.apply_to(stored.clone());
    assert!(!merged.detection.enabled);
    assert_eq!(
        merged.detection.analysis_fps, 5.0,
        "a section's own defaults"
    );
    assert_eq!(merged.ingest.read_timeout, Duration::from_secs(45));
    assert_eq!(merged.audio, stored.audio, "an absent section is kept");
    assert_eq!(merged.face, stored.face);

    assert!(ConfigImport::from_toml_str("[ingest]\nconnect_timeout = \"0s\"\n").is_err());
    assert!(ConfigImport::from_toml_str("[mqtt]\nhost = \"x\"\n").is_err());
    assert!(ConfigImport::from_toml_str("").unwrap().cameras.is_empty());
}

/// A camera that names only its identity imports with exactly the
/// settings an API-added camera gets (adr/0046).
#[test]
fn a_bare_imported_camera_takes_the_camera_defaults() {
    let import = ConfigImport::from_toml_str(
        r#"
                [cameras.bare]
                id = "0192f7b8-7c80-7000-8000-0000000000c1"
                name = "Bare"
                url = "rtsp://bare.lan/main"
            "#,
    )
    .unwrap();
    assert_eq!(import.cameras["bare"].settings(), CameraSettings::default());
}

/// Chunks default to a minute spooled under `data/spool`; a length below
/// one 2 s fragment or above five minutes is refused at load.
#[test]
fn chunk_duration_defaults_to_a_minute_and_is_bounded() {
    let defaults = StorageConfig::default();
    assert_eq!(defaults.chunk_duration, Duration::from_secs(60));
    assert_eq!(defaults.spool_dir, PathBuf::from("data/spool"));
    for (secs, ok) in [(1, false), (2, true), (300, true), (301, false)] {
        let cfg = StorageConfig {
            chunk_duration: Duration::from_secs(secs),
            ..StorageConfig::default()
        };
        assert_eq!(cfg.validate().is_ok(), ok, "{secs}s");
    }
    Jail::expect_with(|jail| {
        jail.create_file(
            "config.toml",
            r#"
                    [storage]
                    chunk_duration = "1s"
                "#,
        )?;
        let err = FalconConfig::load(Some(Path::new("config.toml"))).unwrap_err();
        assert!(err.to_string().contains("chunk_duration"), "{err}");
        Ok(())
    });
}

/// Eviction keeps an hour of recording free and no store quota is set
/// unless asked for (adr/0066).
#[test]
fn eviction_settings_default_to_an_hour_and_no_quota() {
    let defaults = StorageConfig::default();
    assert!(defaults.disk_evict_enabled);
    assert_eq!(defaults.evict_horizon, Duration::from_secs(3600));
    assert_eq!(defaults.store_quota_bytes, 0);
    Jail::expect_with(|jail| {
        jail.create_file(
            "config.toml",
            "[storage]\nevict_horizon = \"0s\"\nstore_quota_bytes = 5",
        )?;
        let storage = FalconConfig::load(Some(Path::new("config.toml")))
            .unwrap()
            .storage;
        assert_eq!(storage.evict_horizon, Duration::ZERO);
        assert_eq!(storage.store_quota_bytes, 5);
        Ok(())
    });
}

/// Snapshots are hourly unless set; one a second, or keeping none, is
/// refused at load.
#[test]
fn snapshot_settings_are_bounded() {
    let defaults = StorageConfig::default().snapshots;
    assert!(defaults.enabled);
    assert_eq!(
        (defaults.interval, defaults.keep),
        (Duration::from_secs(3600), 24)
    );
    for (setting, ok) in [
        ("interval = \"1m\"", true),
        ("interval = \"59s\"", false),
        ("keep = 1", true),
        ("keep = 0", false),
    ] {
        Jail::expect_with(|jail| {
            jail.create_file("config.toml", &format!("[storage.snapshots]\n{setting}"))?;
            let loaded = FalconConfig::load(Some(Path::new("config.toml")));
            assert_eq!(loaded.is_ok(), ok, "{setting}: {:?}", loaded.err());
            Ok(())
        });
    }
}

/// A spool directory that equals, contains or sits inside a filesystem
/// storage root, or that contains the database or the key file, is
/// refused at load; the defaults and a sibling directory are accepted.
#[test]
fn spool_dir_must_not_overlap_storage_the_database_or_the_key() {
    let with = |spool: &str, edit: &dyn Fn(&mut FalconConfig)| {
        let mut cfg = FalconConfig::default();
        cfg.storage.spool_dir = PathBuf::from(spool);
        edit(&mut cfg);
        cfg.check_spool_dir()
    };
    let none = |_: &mut FalconConfig| {};
    assert!(FalconConfig::default().check_spool_dir().is_ok());
    assert!(with("data/other", &none).is_ok());
    for spool in [
        "data/segments",
        "./data/segments/",
        "data/segments/spool",
        "data",
        "data/x/../segments",
    ] {
        let err = with(spool, &none).expect_err(spool);
        assert!(err.to_string().contains("spool_dir"), "{spool}: {err}");
    }
    let replica = |cfg: &mut FalconConfig| {
        cfg.storage.primary = StorageBackendConfig::Filesystem {
            root: PathBuf::from("/srv/primary"),
        };
        cfg.storage.replicas.push(StorageBackendConfig::Filesystem {
            root: PathBuf::from("/srv/replica"),
        });
        cfg.database.url = "sqlite:///srv/db/falcon.sqlite?mode=rwc".into();
    };
    assert!(with("/srv/spool", &replica).is_ok());
    assert!(with("/srv/replica/open", &replica).is_err());
    assert!(with("/srv/db", &replica).is_err(), "contains the database");
    let key_file = |cfg: &mut FalconConfig| {
        cfg.storage.encryption.key_vault = KeyVaultConfig::File {
            path: PathBuf::from("data/spool/master.key"),
        };
    };
    assert!(with("data/spool", &key_file).is_err(), "contains the key");
    let memory = |cfg: &mut FalconConfig| cfg.storage.primary = StorageBackendConfig::Memory;
    assert!(with("data", &memory).is_ok(), "a memory spool uses no dir");
    Jail::expect_with(|jail| {
        jail.create_file(
            "config.toml",
            r#"
                    [storage]
                    spool_dir = "data"
                "#,
        )?;
        let err = FalconConfig::load(Some(Path::new("config.toml"))).unwrap_err();
        assert!(err.to_string().contains("spool_dir"), "{err}");
        Ok(())
    });
}

#[test]
fn env_var_override_wins_over_toml() {
    Jail::expect_with(|jail| {
        jail.create_file(
            "config.toml",
            r#"
                    [server]
                    bind = "127.0.0.1:8081"

                    [auth]
                    enabled = false
                "#,
        )?;
        jail.set_env("FALCON_SERVER__BIND", "0.0.0.0:9090");
        let cfg = FalconConfig::load(Some(Path::new("config.toml"))).unwrap();
        assert_eq!(cfg.server.bind, "0.0.0.0:9090");
        Ok(())
    });
}

fn assert_s3_primary(cfg: &FalconConfig, want_bucket: &str) {
    match &cfg.storage.primary {
        StorageBackendConfig::S3 { bucket, region, .. } => {
            assert_eq!(bucket, want_bucket);
            assert_eq!(region, "us-east-1");
        }
        other => panic!("expected an S3 primary, got {other:?}"),
    }
}

/// Issue #101: a tagged-enum backend from the file replaces the default
/// filesystem primary wholesale; the default `root` must not be merged
/// into the S3 variant (which `deny_unknown_fields` refuses).
#[test]
fn toml_s3_primary_replaces_the_default_backend() {
    Jail::expect_with(|jail| {
        jail.create_file(
            "config.toml",
            r#"
                    [storage.primary]
                    kind = "s3"
                    bucket = "falcon"
                    region = "us-east-1"
                    access_key_id = "falcon"
                    secret_key_env = "S3_SECRET_KEY"
                "#,
        )?;
        let cfg = FalconConfig::load(Some(Path::new("config.toml")))
            .expect("an S3 primary from TOML must load");
        assert_s3_primary(&cfg, "falcon");
        Ok(())
    });
}

/// Issue #101, env layer: `FALCON_STORAGE__PRIMARY__KIND=s3` with no file
/// replaces the default filesystem primary wholesale.
#[test]
fn env_s3_primary_replaces_the_default_backend() {
    Jail::expect_with(|jail| {
        jail.set_env("FALCON_STORAGE__PRIMARY__KIND", "s3");
        jail.set_env("FALCON_STORAGE__PRIMARY__BUCKET", "falcon");
        jail.set_env("FALCON_STORAGE__PRIMARY__REGION", "us-east-1");
        let cfg = FalconConfig::load(None).expect("an S3 primary from env must load");
        assert_s3_primary(&cfg, "falcon");
        Ok(())
    });
}

/// A higher layer that names a different variant replaces the lower
/// layer's backend wholesale: env switching the file's filesystem primary
/// to S3 must not inherit the file's `root`.
#[test]
fn env_kind_switch_replaces_the_file_backend() {
    Jail::expect_with(|jail| {
        jail.create_file(
            "config.toml",
            r#"
                    [storage.primary]
                    kind = "filesystem"
                    root = "/var/lib/falcon/segments"
                "#,
        )?;
        jail.set_env("FALCON_STORAGE__PRIMARY__KIND", "s3");
        jail.set_env("FALCON_STORAGE__PRIMARY__BUCKET", "falcon");
        jail.set_env("FALCON_STORAGE__PRIMARY__REGION", "us-east-1");
        let cfg = FalconConfig::load(Some(Path::new("config.toml")))
            .expect("an env variant switch must load");
        assert_s3_primary(&cfg, "falcon");
        Ok(())
    });
}

/// Without a variant switch, layers still merge key by key: env can
/// override one field of the file's S3 primary and keep the rest.
#[test]
fn env_field_override_keeps_the_file_variant_fields() {
    Jail::expect_with(|jail| {
        jail.create_file(
            "config.toml",
            r#"
                    [storage.primary]
                    kind = "s3"
                    bucket = "falcon"
                    region = "us-east-1"
                    prefix = "site-a/"
                "#,
        )?;
        jail.set_env("FALCON_STORAGE__PRIMARY__KIND", "s3");
        jail.set_env("FALCON_STORAGE__PRIMARY__BUCKET", "other");
        let cfg = FalconConfig::load(Some(Path::new("config.toml"))).unwrap();
        assert_s3_primary(&cfg, "other");
        match &cfg.storage.primary {
            StorageBackendConfig::S3 { prefix, .. } => assert_eq!(prefix, "site-a/"),
            other => panic!("expected an S3 primary, got {other:?}"),
        }
        Ok(())
    });
}

/// A layer that names no variant still merges into the one below it:
/// overriding only the default filesystem primary's `root` keeps it a
/// filesystem primary.
#[test]
fn tagless_env_field_merges_into_the_default_backend() {
    Jail::expect_with(|jail| {
        jail.set_env("FALCON_STORAGE__PRIMARY__ROOT", "/srv/segments");
        let cfg = FalconConfig::load(None).unwrap();
        match &cfg.storage.primary {
            StorageBackendConfig::Filesystem { root } => {
                assert_eq!(root, Path::new("/srv/segments"));
            }
            other => panic!("expected a filesystem primary, got {other:?}"),
        }
        Ok(())
    });
}

/// The key vault is the other tagged enum with a non-empty default
/// (`source = "env"`, `var = "FALCON_MASTER_KEY"`): a file vault from
/// TOML must not inherit the default `var`.
#[test]
fn toml_file_key_vault_replaces_the_default_vault() {
    Jail::expect_with(|jail| {
        jail.create_file("master.key", "0123456789abcdef0123456789abcdef")?;
        jail.create_file(
            "config.toml",
            r#"
                    [storage.encryption]
                    enabled = true
                    [storage.encryption.key_vault]
                    source = "file"
                    path = "master.key"
                "#,
        )?;
        let cfg = FalconConfig::load(Some(Path::new("config.toml")))
            .expect("a file key vault from TOML must load");
        match &cfg.storage.encryption.key_vault {
            KeyVaultConfig::File { path } => assert_eq!(path, Path::new("master.key")),
            other => panic!("expected a file key vault, got {other:?}"),
        }
        Ok(())
    });
}

/// The defaults stay a figment layer, pruned only where a higher layer
/// switches a tagged enum's variant, so with no file and no env nothing
/// is pruned: an empty load equals `FalconConfig::default()`.
#[test]
fn an_empty_load_equals_the_defaults() {
    Jail::expect_with(|_jail| {
        let cfg = FalconConfig::load(None).unwrap();
        assert_eq!(
            serde_json::to_value(&cfg).unwrap(),
            serde_json::to_value(FalconConfig::default()).unwrap()
        );
        Ok(())
    });
}

/// A load error inside a replaced tagged-enum section still names the
/// TOML file: the S3 primary from the file is merged over a pruned
/// defaults layer, and its unknown field is attributed to the file.
#[test]
fn unknown_field_in_a_toml_s3_primary_names_the_file() {
    Jail::expect_with(|jail| {
        jail.create_file(
            "config.toml",
            r#"
                    [storage.primary]
                    kind = "s3"
                    bucket = "falcon"
                    region = "us-east-1"
                    buckett = "typo"
                "#,
        )?;
        let err = FalconConfig::load(Some(Path::new("config.toml"))).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("buckett"), "{msg}");
        assert!(msg.contains("config.toml"), "{msg}");
        Ok(())
    });
}

/// An error in a layer whose tagged-enum key was pruned still names that
/// layer: `Pruned` passes the file's metadata through, so a bad key the
/// file sets elsewhere is attributed to the TOML file.
#[test]
fn error_in_a_pruned_toml_layer_names_the_file() {
    Jail::expect_with(|jail| {
        jail.create_file(
            "config.toml",
            r#"
                    [server]
                    bind = ["not", "a", "string"]
                    [storage.primary]
                    kind = "filesystem"
                    root = "/var/lib/falcon/segments"
                "#,
        )?;
        jail.set_env("FALCON_STORAGE__PRIMARY__KIND", "s3");
        jail.set_env("FALCON_STORAGE__PRIMARY__BUCKET", "falcon");
        jail.set_env("FALCON_STORAGE__PRIMARY__REGION", "us-east-1");
        let err = FalconConfig::load(Some(Path::new("config.toml"))).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("server.bind"), "{msg}");
        assert!(msg.contains("config.toml"), "{msg}");
        Ok(())
    });
}

/// `FALCON_CONFIG` and `FALCON_MASTER_KEY` share the config env prefix but
/// are not config keys (the CLI config path and the default encryption key
/// vault var). Loading must ignore them instead of tripping
/// `deny_unknown_fields` — the documented compose deployment sets both.
#[test]
fn reserved_falcon_env_vars_do_not_break_load() {
    Jail::expect_with(|jail| {
        jail.create_file(
            "config.toml",
            r#"
                    [auth]
                    enabled = false
                "#,
        )?;
        jail.set_env("FALCON_CONFIG", "/etc/falcon/config.toml");
        jail.set_env("FALCON_MASTER_KEY", "c2VjcmV0LW1hc3Rlci1rZXktbWF0ZXJpYWw=");
        let cfg = FalconConfig::load(Some(Path::new("config.toml"))).unwrap();
        assert!(!cfg.auth.enabled);
        Ok(())
    });
}

#[test]
fn rejects_invalid_camera_url() {
    Jail::expect_with(|jail| {
        jail.create_file(
            "config.toml",
            r#"
                    [auth]
                    enabled = false

                    [cameras.bad]
                    id = "0192f7b8-7c80-7000-8000-000000000002"
                    name = "x"
                    url = "ftp://nope/"
                    segment_duration_seconds = 2.0
                    detection_enabled = false
                    face_enabled = false
                "#,
        )?;
        let err = ConfigImport::load(Path::new("config.toml")).unwrap_err();
        assert!(matches!(err, ConfigError::Validation(_)));
        Ok(())
    });
}

/// The motion-gate keys are optional with the documented defaults — an
/// existing config without them keeps loading, and the defaults match the
/// pinned gate thresholds.
#[test]
fn motion_keys_default_to_documented_values() {
    Jail::expect_with(|jail| {
        jail.create_file(
            "config.toml",
            r#"
                    [auth]
                    enabled = false

                    [cameras.cam]
                    id = "0192f7b8-7c80-7000-8000-000000000010"
                    name = "cam"
                    url = "synthetic://test/stream"
                    segment_duration_seconds = 2.0
                    recording = { mode = "motion" }
                    detection_enabled = false
                    face_enabled = false
                "#,
        )?;
        let cfg = ConfigImport::load(Path::new("config.toml")).unwrap();
        let cam = cfg.cameras.get("cam").unwrap();
        assert!((cam.motion_sensitivity - 0.02).abs() < f32::EPSILON);
        assert_eq!(cam.motion_luma_threshold, 12);
        assert!((cam.motion_cooldown_seconds - 10.0).abs() < f64::EPSILON);
        assert_eq!(cam.motion_source, MotionSource::Luma);
        assert!((cam.onvif_motion_hold_seconds - 5.0).abs() < f64::EPSILON);
        assert!((cam.onvif_max_alarm_seconds - 300.0).abs() < f64::EPSILON);
        Ok(())
    });
}

/// adr/0035: the device-motion keys parse from TOML, and a device source
/// without the event subscription it reads is a load error rather than a
/// camera that is silently never analysed.
#[test]
fn motion_source_parses_and_requires_onvif_events() {
    Jail::expect_with(|jail| {
        let camera = |extra: &str| {
            format!(
                r#"
                    [auth]
                    enabled = false

                    [cameras.cam]
                    id = "0192f7b8-7c80-7000-8000-000000000012"
                    name = "cam"
                    url = "synthetic://test/stream"
                    onvif_url = "http://cam.lan/onvif/device_service"
                    segment_duration_seconds = 2.0
                    detection_enabled = true
                    face_enabled = false
                    {extra}
                "#
            )
        };
        jail.create_file(
            "config.toml",
            &camera(
                "onvif_events = true\nmotion_source = \"onvif\"\n\
                 onvif_motion_hold_seconds = 2.5\nonvif_max_alarm_seconds = 0",
            ),
        )?;
        let cfg = ConfigImport::load(Path::new("config.toml")).unwrap();
        let cam = cfg.cameras.get("cam").unwrap();
        assert_eq!(cam.motion_source, MotionSource::Onvif);
        assert!((cam.onvif_motion_hold_seconds - 2.5).abs() < f64::EPSILON);
        assert!(cam.onvif_max_alarm_seconds.abs() < f64::EPSILON);

        jail.create_file("config.toml", &camera("motion_source = \"both\""))?;
        assert!(matches!(
            ConfigImport::load(Path::new("config.toml")).unwrap_err(),
            ConfigError::Validation(_)
        ));

        jail.create_file(
            "config.toml",
            &camera("onvif_events = true\nonvif_max_alarm_seconds = -1.0"),
        )?;
        assert!(matches!(
            ConfigImport::load(Path::new("config.toml")).unwrap_err(),
            ConfigError::Validation(_)
        ));
        Ok(())
    });
}

#[test]
fn only_device_sources_use_onvif() {
    assert!(!MotionSource::Luma.uses_onvif());
    assert!(MotionSource::Onvif.uses_onvif());
    assert!(MotionSource::Both.uses_onvif());
}

/// Out-of-range motion keys are load errors, not silently clamped —
/// `motion_sensitivity` must be in `(0.0, 1.0]` (0 would mean "every keyframe
/// is motion") and `motion_luma_threshold` in `[1, 255]`.
#[test]
fn out_of_range_motion_keys_are_rejected() {
    Jail::expect_with(|jail| {
        jail.create_file(
            "config.toml",
            r#"
                    [auth]
                    enabled = false

                    [cameras.cam]
                    id = "0192f7b8-7c80-7000-8000-000000000011"
                    name = "cam"
                    url = "synthetic://test/stream"
                    segment_duration_seconds = 2.0
                    recording = { mode = "motion" }
                    motion_sensitivity = 0.0
                    detection_enabled = false
                    face_enabled = false
                "#,
        )?;
        let err = ConfigImport::load(Path::new("config.toml")).unwrap_err();
        assert!(matches!(err, ConfigError::Validation(_)));
        Ok(())
    });
}

/// A camera used by the zone tests below; `motion` mode with two
/// documented-shape zones.
fn zoned_camera_toml(zones: &str) -> String {
    format!(
        r#"
                [auth]
                enabled = false

                [cameras.driveway]
                id = "0192f7b8-7c80-7000-8000-000000000020"
                name = "Driveway"
                url = "synthetic://test/stream"
                segment_duration_seconds = 2.0
                recording = {{ mode = "motion" }}
                detection_enabled = false
                face_enabled = false
                {zones}
            "#
    )
}

/// The documented `[[cameras.X.zones]]` shape parses — `name` + `polygon` +
/// optional `sensitivity`, with an absent sensitivity inheriting
/// `motion_sensitivity` (represented as `None` until wiring resolves it).
#[test]
fn zones_parse_with_documented_shape() {
    Jail::expect_with(|jail| {
        jail.create_file(
            "config.toml",
            &zoned_camera_toml(
                r#"
                    [[cameras.driveway.zones]]
                    name = "driveway"
                    polygon = [[0.05, 0.55], [0.95, 0.55], [0.95, 0.98], [0.05, 0.98]]
                    sensitivity = 0.015

                    [[cameras.driveway.zones]]
                    name = "front-door"
                    polygon = [[0.40, 0.20], [0.62, 0.20], [0.62, 0.70], [0.40, 0.70]]
                    "#,
            ),
        )?;
        let cfg = ConfigImport::load(Path::new("config.toml")).unwrap();
        let cam = &cfg.cameras["driveway"];
        assert_eq!(cam.zones.len(), 2);
        assert_eq!(cam.zones[0].name, "driveway");
        assert_eq!(cam.zones[0].polygon.len(), 4);
        assert!((cam.zones[0].sensitivity.unwrap() - 0.015).abs() < f32::EPSILON);
        assert_eq!(cam.zones[1].name, "front-door");
        assert!(
            cam.zones[1].sensitivity.is_none(),
            "absent sensitivity inherits motion_sensitivity at wiring time"
        );
        Ok(())
    });
}

/// An absent `zones` key stays the empty list — the implicit whole-frame zone;
/// existing zoneless configs keep loading unchanged.
#[test]
fn absent_zones_default_to_empty() {
    Jail::expect_with(|jail| {
        jail.create_file("config.toml", &zoned_camera_toml(""))?;
        let cfg = ConfigImport::load(Path::new("config.toml")).unwrap();
        assert!(cfg.cameras["driveway"].zones.is_empty());
        Ok(())
    });
}

/// Degenerate (< 3 vertices), out-of-range, bad-sensitivity, duplicate-name,
/// and empty-name zones are load errors with messages naming the camera and
/// the zone — never silently dead zones.
#[test]
fn invalid_zones_are_load_errors_with_pinned_messages() {
    let cases = [
        (
            r#"
                [[cameras.driveway.zones]]
                name = "gate"
                polygon = [[0.1, 0.1], [0.9, 0.9]]
                "#,
            "zone \"gate\": polygon must have at least 3 vertices",
        ),
        (
            r#"
                [[cameras.driveway.zones]]
                name = "gate"
                polygon = [[0.1, 0.1], [1.2, 0.1], [0.5, 0.9]]
                "#,
            "zone \"gate\": polygon coordinates must be within [0.0, 1.0]",
        ),
        (
            r#"
                [[cameras.driveway.zones]]
                name = "gate"
                polygon = [[0.1, 0.1], [0.9, 0.1], [0.5, 0.9]]
                sensitivity = 0.0
                "#,
            "zone \"gate\": sensitivity must be in (0.0, 1.0]",
        ),
        (
            r#"
                [[cameras.driveway.zones]]
                name = "gate"
                polygon = [[0.1, 0.1], [0.9, 0.1], [0.5, 0.9]]

                [[cameras.driveway.zones]]
                name = "gate"
                polygon = [[0.2, 0.2], [0.8, 0.2], [0.5, 0.8]]
                "#,
            "zone \"gate\": duplicate zone name within the camera",
        ),
        (
            r#"
                [[cameras.driveway.zones]]
                name = ""
                polygon = [[0.1, 0.1], [0.9, 0.1], [0.5, 0.9]]
                "#,
            "zone name must be non-empty",
        ),
    ];
    for (zones, expected) in cases {
        Jail::expect_with(|jail| {
            jail.create_file("config.toml", &zoned_camera_toml(zones))?;
            let err = ConfigImport::load(Path::new("config.toml")).unwrap_err();
            assert!(matches!(err, ConfigError::Validation(_)), "{err:?}");
            let msg = err.to_string();
            assert!(msg.contains(expected), "expected {expected:?} in {msg:?}");
            assert!(
                msg.contains("cameras.driveway"),
                "message must name the camera: {msg:?}"
            );
            Ok(())
        });
    }
}

/// A polygon that rasterizes to an empty mask at the 320x180 analysis
/// resolution — too small or too degenerate to contain any pixel center — is a
/// load error naming the camera and zone, not a silently dead zone.
#[test]
fn sub_pixel_zone_is_a_load_error() {
    Jail::expect_with(|jail| {
        jail.create_file(
            "config.toml",
            &zoned_camera_toml(
                r#"
                    [[cameras.driveway.zones]]
                    name = "sliver"
                    polygon = [[0.5, 0.5], [0.5005, 0.5], [0.5, 0.5005]]
                    "#,
            ),
        )?;
        let err = ConfigImport::load(Path::new("config.toml")).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains(
                "zone \"sliver\": polygon rasterizes to an empty mask at the 320x180 \
                 analysis resolution"
            ),
            "{msg:?}"
        );
        assert!(msg.contains("cameras.driveway"), "{msg:?}");
        Ok(())
    });
}

/// A misspelled zone key trips `deny_unknown_fields` like every other
/// section.
#[test]
fn unknown_zone_key_is_rejected() {
    Jail::expect_with(|jail| {
        jail.create_file(
            "config.toml",
            &zoned_camera_toml(
                r#"
                    [[cameras.driveway.zones]]
                    name = "gate"
                    points = [[0.1, 0.1], [0.9, 0.1], [0.5, 0.9]]
                    "#,
            ),
        )?;
        assert!(ConfigImport::load(Path::new("config.toml")).is_err());
        Ok(())
    });
}

/// adr/0047: a zone's object filters and a camera's masks parse from the
/// documented shape, and absent filters count everything.
#[test]
fn zone_filters_and_masks_parse() {
    Jail::expect_with(|jail| {
        jail.create_file(
            "config.toml",
            &zoned_camera_toml(
                r#"
                    [[cameras.driveway.zones]]
                    name = "porch"
                    polygon = [[0.1, 0.1], [0.9, 0.1], [0.5, 0.9]]
                    objects = ["person"]
                    min_area = 0.01
                    loitering_seconds = 5.0

                    [[cameras.driveway.zones]]
                    name = "street"
                    polygon = [[0.1, 0.1], [0.9, 0.1], [0.5, 0.9]]

                    [[cameras.driveway.masks]]
                    name = "neighbour"
                    polygon = [[0.0, 0.0], [0.2, 0.0], [0.2, 0.2]]
                    "#,
            ),
        )?;
        let cfg = ConfigImport::load(Path::new("config.toml")).unwrap();
        let cam = &cfg.cameras["driveway"];
        let porch = &cam.zones[0];
        assert_eq!(porch.objects, vec!["person".to_string()]);
        assert!((porch.min_area - 0.01).abs() < f32::EPSILON);
        assert!((porch.loitering_seconds - 5.0).abs() < f64::EPSILON);
        assert!(porch.counts_label("person") && !porch.counts_label("car"));
        let street = &cam.zones[1];
        assert!(street.objects.is_empty() && street.counts_label("car"));
        assert!(street.min_area == 0.0 && street.loitering_seconds == 0.0);
        assert_eq!(cam.masks.len(), 1);
        assert_eq!(cam.masks[0].name, "neighbour");
        Ok(())
    });
}

/// adr/0047: out-of-range filters and broken masks are load errors
/// naming the zone or mask.
#[test]
fn invalid_zone_filters_and_masks_are_load_errors() {
    let tri = "polygon = [[0.1, 0.1], [0.9, 0.1], [0.5, 0.9]]";
    let cases = [
        (
            format!("[[cameras.driveway.zones]]\nname = \"z\"\n{tri}\nmin_area = 1.0"),
            "zone \"z\": min_area must be in [0.0, 1.0)",
        ),
        (
            format!("[[cameras.driveway.zones]]\nname = \"z\"\n{tri}\nmin_area = -0.1"),
            "zone \"z\": min_area must be in [0.0, 1.0)",
        ),
        (
            format!("[[cameras.driveway.zones]]\nname = \"z\"\n{tri}\nloitering_seconds = -1.0"),
            "zone \"z\": loitering_seconds must be in [0, 86400]",
        ),
        (
            format!("[[cameras.driveway.zones]]\nname = \"z\"\n{tri}\nobjects = [\"\"]"),
            "zone \"z\": object labels must be non-empty",
        ),
        (
            "[[cameras.driveway.masks]]\nname = \"m\"\npolygon = [[0.1, 0.1], [0.9, 0.9]]"
                .to_string(),
            "mask \"m\": polygon must have at least 3 vertices",
        ),
        (
            format!(
                "[[cameras.driveway.masks]]\nname = \"m\"\n{tri}\n\
                 [[cameras.driveway.masks]]\nname = \"m\"\n{tri}"
            ),
            "mask \"m\": duplicate mask name within the camera",
        ),
        (
            format!("[[cameras.driveway.masks]]\nname = \"\"\n{tri}"),
            "mask name must be non-empty",
        ),
        (
            "[[cameras.driveway.masks]]\nname = \"m\"\n\
             polygon = [[0.5, 0.5], [0.5005, 0.5], [0.5, 0.5005]]"
                .to_string(),
            "mask \"m\": polygon rasterizes to an empty mask",
        ),
    ];
    for (toml, expected) in cases {
        Jail::expect_with(|jail| {
            jail.create_file("config.toml", &zoned_camera_toml(&toml))?;
            let err = ConfigImport::load(Path::new("config.toml")).unwrap_err();
            assert!(err.to_string().contains(expected), "{expected}: {err}");
            Ok(())
        });
    }
}

/// A zone and a mask may share a name: they are different kinds.
#[test]
fn zone_and_mask_names_are_independent() {
    let tri = vec![[0.1, 0.1], [0.9, 0.1], [0.5, 0.9]];
    let zone = ZoneConfig {
        name: "a".into(),
        polygon: tri.clone(),
        ..ZoneConfig::default()
    };
    let mask = MaskConfig {
        name: "a".into(),
        polygon: tri,
    };
    assert!(validate_camera_zones(&[zone]).is_ok());
    assert!(validate_camera_masks(&[mask]).is_ok());
}

/// `http`/`https` were dropped from the accepted camera schemes: no HTTP
/// ingest exists, and such URLs once silently recorded a synthetic test
/// pattern.
#[test]
fn rejects_http_camera_url() {
    Jail::expect_with(|jail| {
        jail.create_file(
            "config.toml",
            r#"
                    [auth]
                    enabled = false

                    [cameras.bad]
                    id = "0192f7b8-7c80-7000-8000-000000000003"
                    name = "x"
                    url = "https://cam.example/mjpeg"
                    segment_duration_seconds = 2.0
                    detection_enabled = false
                    face_enabled = false
                "#,
        )?;
        let err = ConfigImport::load(Path::new("config.toml")).unwrap_err();
        assert!(matches!(err, ConfigError::Validation(_)));
        assert!(
            err.to_string()
                .contains("camera.url scheme must be rtsp or synthetic"),
            "{err}"
        );
        Ok(())
    });
}

#[test]
fn synthetic_camera_url_round_trips_with_parameters() {
    Jail::expect_with(|jail| {
        jail.create_file(
            "config.toml",
            r#"
                    [auth]
                    enabled = false

                    [cameras.bench]
                    id = "0192f7b8-7c80-7000-8000-000000000004"
                    name = "bench"
                    url = "synthetic://cam/stream?fps=12&keyframe_every=24"
                    segment_duration_seconds = 2.0
                    detection_enabled = false
                    face_enabled = false
                "#,
        )?;
        let cfg = ConfigImport::load(Path::new("config.toml")).unwrap();
        let cam = &cfg.cameras["bench"];
        assert_eq!(cam.url.scheme(), "synthetic");
        assert_eq!(cam.url.query(), Some("fps=12&keyframe_every=24"));
        Ok(())
    });
}

#[test]
fn rejects_unknown_or_out_of_range_synthetic_parameters() {
    for url in [
        "synthetic://cam?fps=0",
        "synthetic://cam?fps=1000",
        "synthetic://cam?keyframe_every=abc",
        "synthetic://cam?color=blue",
    ] {
        let camera = CameraConfig {
            id: CameraId::new(),
            name: "x".into(),
            url: Url::parse(url).unwrap(),
            substream_url: None,
            username: None,
            password_env: None,
            password: None,
            onvif_url: None,
            onvif_events: false,
            motion_source: MotionSource::Luma,
            onvif_motion_hold_seconds: 5.0,
            onvif_max_alarm_seconds: 300.0,
            transport: RtspTransport::Tcp,
            segment_duration_seconds: 2.0,
            llhls: false,
            part_duration_seconds: 0.5,
            recording: RecordingSettings::default(),
            motion_sensitivity: 0.02,
            motion_luma_threshold: 12,
            motion_cooldown_seconds: 10.0,
            zones: Vec::new(),
            masks: Vec::new(),
            detection_enabled: false,
            face_enabled: false,
            talkback_enabled: false,
        };
        assert!(camera.validate().is_err(), "{url} must be rejected");
    }
}

/// The optional ONVIF device-service endpoint parses from TOML and defaults to
/// absent — ONVIF is opt-in per camera.
#[test]
fn onvif_url_parses_and_defaults_to_absent() {
    Jail::expect_with(|jail| {
        jail.create_file(
            "config.toml",
            r#"
                    [auth]
                    enabled = false

                    [cameras.front]
                    id = "0192f7b8-7c80-7000-8000-000000000021"
                    name = "Front"
                    url = "rtsp://cam.lan/main"
                    onvif_url = "http://cam.lan/onvif/device_service"
                    segment_duration_seconds = 2.0
                    detection_enabled = false
                    face_enabled = false

                    [cameras.back]
                    id = "0192f7b8-7c80-7000-8000-000000000022"
                    name = "Back"
                    url = "rtsp://cam2.lan/main"
                    segment_duration_seconds = 2.0
                    detection_enabled = false
                    face_enabled = false
                "#,
        )?;
        let cfg = ConfigImport::load(Path::new("config.toml")).unwrap();
        assert_eq!(
            cfg.cameras["front"].onvif_url.as_ref().unwrap().as_str(),
            "http://cam.lan/onvif/device_service"
        );
        assert!(
            cfg.cameras["back"].onvif_url.is_none(),
            "absent onvif_url means no ONVIF endpoint"
        );
        Ok(())
    });
}

/// A non-HTTP(S) `onvif_url` is a load error with the pinned message — ONVIF
/// device services speak SOAP over HTTP(S) only.
#[test]
fn onvif_url_rejects_non_http_schemes() {
    let mut camera = CameraConfig {
        id: CameraId::new(),
        name: "x".into(),
        url: Url::parse("rtsp://cam.lan/main").unwrap(),
        substream_url: None,
        username: None,
        password_env: None,
        password: None,
        onvif_url: Some(Url::parse("rtsp://cam.lan/onvif").unwrap()),
        onvif_events: false,
        motion_source: MotionSource::Luma,
        onvif_motion_hold_seconds: 5.0,
        onvif_max_alarm_seconds: 300.0,
        transport: RtspTransport::Tcp,
        segment_duration_seconds: 2.0,
        llhls: false,
        part_duration_seconds: 0.5,
        recording: RecordingSettings::default(),
        motion_sensitivity: 0.02,
        motion_luma_threshold: 12,
        motion_cooldown_seconds: 10.0,
        zones: Vec::new(),
        masks: Vec::new(),
        detection_enabled: false,
        face_enabled: false,
        talkback_enabled: false,
    };
    let err = camera.validate().unwrap_err();
    assert!(
        err.to_string()
            .contains("camera.onvif_url scheme must be http or https"),
        "{err}"
    );
    camera.onvif_url = Some(Url::parse("https://cam.lan/onvif/device_service").unwrap());
    camera.validate().unwrap();
}

/// A unit multiplier that overflows `u64` seconds must surface as a clean
/// `ConfigError::Parse` (the malformed-duration path), never as an
/// arithmetic overflow panic/wrap.
#[test]
fn absurd_duration_multiplier_is_clean_parse_error() {
    Jail::expect_with(|jail| {
        // 1e19 fits in u64, but * 60 does not.
        jail.create_file(
            "config.toml",
            r#"
                    [storage]
                    fallback_budget = "10000000000000000000m"
                "#,
        )?;
        let err = FalconConfig::load(Some(Path::new("config.toml"))).unwrap_err();
        assert!(
            matches!(err, ConfigError::Parse(_)),
            "expected parse error, got {err:?}"
        );
        Ok(())
    });
}

/// `[decode]` is gone with hardware decode (adr/0013): a config that
/// still carries it is a load error, never a silently ignored section.
#[test]
fn removed_decode_section_is_a_load_error() {
    Jail::expect_with(|jail| {
        jail.create_file(
            "config.toml",
            r#"
                    [auth]
                    enabled = false

                    [decode]
                    backend = "cpu"
                "#,
        )?;
        let err = FalconConfig::load(Some(Path::new("config.toml"))).unwrap_err();
        assert!(matches!(err, ConfigError::Parse(_)), "got {err:?}");
        Ok(())
    });
}

/// `[mqtt]` is gone with the Home Assistant publisher (adr/0003): a
/// config that still carries it is a load error, never ignored.
#[test]
fn removed_mqtt_section_is_a_load_error() {
    Jail::expect_with(|jail| {
        jail.create_file(
            "config.toml",
            r#"
                    [auth]
                    enabled = false

                    [mqtt]
                    enabled = true
                    host = "broker.local"
                "#,
        )?;
        let err = FalconConfig::load(Some(Path::new("config.toml"))).unwrap_err();
        assert!(matches!(err, ConfigError::Parse(_)), "got {err:?}");
        Ok(())
    });
}

/// `server.enable_playground` is gone: a
/// config that still sets it is a load error, never ignored.
#[test]
fn removed_enable_playground_key_is_a_load_error() {
    Jail::expect_with(|jail| {
        jail.create_file(
            "config.toml",
            r#"
                    [auth]
                    enabled = false

                    [server]
                    enable_playground = true
                "#,
        )?;
        let err = FalconConfig::load(Some(Path::new("config.toml"))).unwrap_err();
        assert!(matches!(err, ConfigError::Parse(_)), "got {err:?}");
        Ok(())
    });
}

#[test]
fn missing_path_returns_friendly_error() {
    Jail::expect_with(|_| {
        let err = FalconConfig::load(Some(Path::new("/nope/does-not-exist.toml"))).unwrap_err();
        assert!(matches!(err, ConfigError::Read { .. }));
        Ok(())
    });
}

#[test]
fn encryption_enabled_with_missing_key_errors_at_load() {
    Jail::expect_with(|jail| {
        // Encryption enabled, but the referenced env var is never set, so
        // the key is missing and `load` must reject the config. The var
        // name avoids the `FALCON_` prefix so figment's env provider does
        // not treat it as a config key.
        jail.create_file(
            "config.toml",
            r#"
                    [auth]
                    enabled = false

                    [storage.encryption]
                    enabled = true
                    [storage.encryption.key_vault]
                    source = "env"
                    var = "TEST_MASTER_KEY_ABSENT"
                "#,
        )?;
        let err = FalconConfig::load(Some(Path::new("config.toml"))).unwrap_err();
        assert!(
            matches!(err, ConfigError::Validation(_)),
            "expected validation error, got {err:?}"
        );
        let msg = err.to_string();
        assert!(
            msg.contains("TEST_MASTER_KEY_ABSENT"),
            "message should name the missing env var, got: {msg}"
        );

        // Setting the env var to an empty value is still rejected.
        jail.set_env("TEST_MASTER_KEY_ABSENT", "");
        let err = FalconConfig::load(Some(Path::new("config.toml"))).unwrap_err();
        assert!(
            matches!(err, ConfigError::Validation(_)),
            "empty env var must error, got {err:?}"
        );

        // A non-empty value loads cleanly.
        jail.set_env("TEST_MASTER_KEY_ABSENT", "not-empty");
        let cfg = FalconConfig::load(Some(Path::new("config.toml"))).unwrap();
        assert!(cfg.storage.encryption.enabled);
        Ok(())
    });
}

#[test]
fn trusted_proxies_parse_cidrs_and_bare_addresses() {
    let entries = vec![
        "127.0.0.1".to_string(),
        "10.0.0.0/8".to_string(),
        "::1".to_string(),
        "fd00::/8".to_string(),
    ];
    let nets = parse_trusted_proxies(&entries).unwrap();
    assert_eq!(nets.len(), 4);
    // A bare address is a host network: /32 for IPv4, /128 for IPv6.
    assert_eq!(nets[0].prefix_len(), 32);
    assert_eq!(nets[2].prefix_len(), 128);
    assert!(nets[1].contains(&"10.1.2.3".parse::<std::net::IpAddr>().unwrap()));
}

#[test]
fn unparseable_trusted_proxy_entry_is_a_startup_validation_error() {
    Jail::expect_with(|jail| {
        jail.create_file(
            "config.toml",
            r#"
                    [auth]
                    enabled = false

                    [server]
                    trusted_proxies = ["127.0.0.1/32", "not-a-cidr"]
                "#,
        )?;
        let err = FalconConfig::load(Some(Path::new("config.toml"))).unwrap_err();
        assert!(
            matches!(err, ConfigError::Validation(_)),
            "expected validation error, got {err:?}"
        );
        assert!(
            err.to_string().contains("not-a-cidr"),
            "error must name the offending entry, got: {err}"
        );
        Ok(())
    });
}

/// The error `[auth]` with `keys` is refused with, or `None` if it loads.
fn auth_refusal(keys: &str) -> Option<String> {
    let mut refusal = None;
    Jail::expect_with(|jail| {
        jail.create_file("config.toml", &format!("[auth]\n{keys}\n"))?;
        refusal = FalconConfig::load(Some(Path::new("config.toml")))
            .err()
            .map(|e| {
                assert!(matches!(e, ConfigError::Validation(_)), "{e:?}");
                e.to_string()
            });
        Ok(())
    });
    refusal
}

const ISSUER: &str = r#"issuer = "https://auth.example.com""#;
const CLIENT: &str = r#"client_id = "falcon""#;
const KEY: &str = r#"client_key = { source = "file", path = "/secrets/oidc-key" }"#;
const SECRET: &str = r#"client_secret = { source = "env", var = "OIDC_SECRET" }"#;

/// Half an OIDC configuration is refused at load, naming the keys: an
/// issuer without an audience would accept any client's token.
#[test]
fn half_an_oidc_configuration_is_refused_at_load() {
    for (keys, named) in [
        (vec![r#"audience = "falcon""#], "set auth.issuer too"),
        (vec![CLIENT, KEY], "set auth.issuer too"),
        (vec![ISSUER], "auth.issuer needs auth.client_id"),
        (vec![ISSUER, CLIENT], "auth.client_id needs a credential"),
        (vec![ISSUER, CLIENT, KEY, SECRET], "one of them"),
        (
            vec![ISSUER, r#"audience = "falcon""#, SECRET],
            "neither without auth.client_id",
        ),
        (vec!["local_accounts = false"], "the only way in"),
        (
            vec!["local_accounts = false", ISSUER, r#"audience = "falcon""#],
            "the only way in",
        ),
        (vec![r#"oidc_session_ttl = "0s""#], "auth.oidc_session_ttl"),
    ] {
        let refusal = auth_refusal(&keys.join("\n")).unwrap_or_default();
        assert!(refusal.contains(named), "{keys:?}: {refusal}");
    }
    for keys in [
        vec![ISSUER, r#"audience = "falcon""#],
        vec![ISSUER, CLIENT, KEY],
        vec![ISSUER, CLIENT, SECRET, "local_accounts = false"],
    ] {
        assert_eq!(auth_refusal(&keys.join("\n")), None, "{keys:?}");
    }
}

/// The client id stands in for an audience nobody named, and the key the
/// browser used to sign in with is still accepted.
#[test]
fn oidc_client_configuration_loads() {
    Jail::expect_with(|jail| {
        jail.create_file(
            "config.toml",
            &format!("[auth]\n{ISSUER}\n{CLIENT}\n{KEY}\nbrowser_client_id = \"falcon-web\"\n"),
        )?;
        let auth = FalconConfig::load(Some(Path::new("config.toml")))
            .unwrap()
            .auth;
        assert!(auth.oidc_sign_in() && auth.local_accounts);
        assert_eq!(auth.token_audience(), Some("falcon"));
        assert_eq!(auth.oidc_session_ttl, Duration::from_secs(86_400));
        assert_eq!(auth.browser_client_id.as_deref(), Some("falcon-web"));
        // The environment may name the other source.
        jail.set_env("FALCON_AUTH__CLIENT_KEY__SOURCE", "env");
        jail.set_env("FALCON_AUTH__CLIENT_KEY__VAR", "OIDC_CLIENT_KEY");
        let auth = FalconConfig::load(Some(Path::new("config.toml")))
            .unwrap()
            .auth;
        assert_eq!(
            auth.client_key,
            Some(SecretSource::Env {
                var: "OIDC_CLIENT_KEY".into()
            })
        );
        Ok(())
    });
}

#[test]
fn a_client_credential_is_read_from_its_source() {
    Jail::expect_with(|jail| {
        jail.create_file("key", " secret\n")?;
        jail.create_file("blank", "\n")?;
        jail.set_env("OIDC_SECRET", "from-env");
        let file = |path: &str| SecretSource::File { path: path.into() }.read();
        let env = |var: &str| SecretSource::Env { var: var.into() }.read();
        assert_eq!(file("key").unwrap(), "secret");
        assert_eq!(env("OIDC_SECRET").unwrap(), "from-env");
        assert!(file("blank").unwrap_err().contains("blank is empty"));
        assert!(file("gone").unwrap_err().contains("the file gone"));
        assert!(env("OIDC_GONE").unwrap_err().contains("OIDC_GONE"));
        Ok(())
    });
}

/// Local accounts need no identity provider (adr/0005): a default
/// config with auth enabled loads, with OIDC off and the pinned session
/// and login-limit defaults.
#[test]
fn auth_enabled_without_oidc_loads_with_local_defaults() {
    Jail::expect_with(|jail| {
        jail.create_file("config.toml", "[auth]\nenabled = true\n")?;
        let cfg = FalconConfig::load(Some(Path::new("config.toml"))).unwrap();
        assert!(cfg.auth.enabled && !cfg.auth.oidc_enabled());
        assert_eq!(cfg.auth.session_ttl, Duration::from_secs(30 * 86_400));
        assert_eq!(cfg.auth.login_max_failures, 5);
        assert_eq!(cfg.auth.login_window, Duration::from_secs(900));
        assert_eq!(cfg.auth.roles_claim, "roles");
        Ok(())
    });
}

#[test]
fn zero_session_ttl_errors_at_load() {
    Jail::expect_with(|jail| {
        jail.create_file("config.toml", "[auth]\nsession_ttl = \"0s\"\n")?;
        let err = FalconConfig::load(Some(Path::new("config.toml"))).unwrap_err();
        assert!(err.to_string().contains("auth.session_ttl"), "{err}");
        Ok(())
    });
}
