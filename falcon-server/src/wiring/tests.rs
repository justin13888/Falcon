#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use falcon_core::{
    BroadcastEventBus, EventBus, GracefulShutdown, ServerConfig, await_with_timeout,
    spawn_supervised,
};
use falcon_db::{DbError, Pool, Repositories, SystemEventSeverity};
use falcon_media::VideoCodec;
use falcon_storage::StorageError;
use falcon_vision::{
    AnalysisCapability, AudioStreamSpec, CvError, G711Law, LumaDeltaConfig, LumaDeltaGate,
};
use url::Url;

use super::WiringError;
use super::wire_api::resolve_public_origin;
use super::wire_db::record_health_events;
use super::wire_models::{analyzer_audio_frame, build_audio_rig};
use super::wire_motion::{
    MotionGateDirectory, analysis_capability_from_decoder, camera_motion, resolve_motion_zones,
    select_motion_gate,
};

/// A `SystemHealth` bus event lands as a `system_events` row with the pinned
/// severity mapping, making `GET /api/system/health-events` observe live
/// degradations.
#[tokio::test]
async fn health_recorder_persists_system_health_events() {
    use falcon_core::{Event, EventPayload, HealthStatus, SystemHealthEvent};

    let pool = Pool::connect_in_memory_for_tests().await.unwrap();
    let repos = Repositories::from_pool(pool);
    let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(16));
    let cancel = tokio_util::sync::CancellationToken::new();
    let task = tokio::spawn(record_health_events(
        bus.subscribe(),
        repos.system_events.clone(),
        cancel.clone(),
    ));

    bus.publish(Event::new(EventPayload::SystemHealth(SystemHealthEvent {
        component: "cv:persistence".into(),
        status: HealthStatus::Degraded,
        detail: Some("deferred queue overflow".into()),
    })));
    // Non-health events must be ignored, not error the loop.
    bus.publish(Event::new(EventPayload::Lagged { lost: 3 }));

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    let rows = loop {
        let rows = repos
            .system_events
            .list(None, Some("cv:persistence".into()), 10, 0)
            .await
            .unwrap();
        if !rows.is_empty() || std::time::Instant::now() > deadline {
            break rows;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    };
    cancel.cancel();
    task.await.unwrap();

    assert_eq!(rows.len(), 1, "expected exactly one persisted health row");
    let row = rows.first().unwrap();
    assert_eq!(row.severity, SystemEventSeverity::Warn);
    assert_eq!(row.message, "deferred queue overflow");
}

/// Mirrors the wiring pattern: a long-running task that dies (a retention
/// sweeper, a CV scheduler) is made again and run again, and the process keeps
/// running (adr/0054).
#[tokio::test(start_paused = true)]
async fn a_dead_supervised_task_restarts_without_tripping_the_root() {
    let shutdown = GracefulShutdown::new();
    let (restarted_tx, restarted_rx) = tokio::sync::oneshot::channel();
    let mut restarted_tx = Some(restarted_tx);
    let mut runs = 0u32;
    let handle = spawn_supervised("sweeper-like", shutdown.clone(), move || {
        runs += 1;
        if runs == 2
            && let Some(tx) = restarted_tx.take()
        {
            let _ = tx.send(());
        }
        async { Err::<(), &str>("sweeper died") }
    });
    restarted_rx.await.unwrap();
    assert!(
        !shutdown.is_shutting_down(),
        "a supervised task's death must not trip the root token"
    );
    shutdown.trigger();
    handle.await.unwrap();
}

/// Mirrors the post-serve drain: supervised tasks that honor their child
/// token unwind promptly once the root fires, so `await_with_timeout`
/// reports zero pending well inside the 30s deadline.
#[tokio::test]
async fn drain_joins_cancellation_aware_tasks_within_timeout() {
    let shutdown = GracefulShutdown::new();
    let mut handles = Vec::new();
    for _ in 0..3 {
        let token = shutdown.child_token();
        handles.push(spawn_supervised("worker", shutdown.clone(), move || {
            let token = token.clone();
            async move {
                token.cancelled().await;
            }
        }));
    }
    shutdown.trigger();
    let pending = await_with_timeout(handles, std::time::Duration::from_secs(30)).await;
    assert_eq!(pending, 0, "cancellation-aware tasks must drain in time");
}

#[test]
fn storage_failure_maps_to_wiring_error_without_fabricated_path() {
    let storage_err = StorageError::InvalidKey {
        key: "s3://oops".into(),
        reason: "bad key",
    };
    let wiring: WiringError = storage_err.into();
    assert!(matches!(wiring, WiringError::Storage(_)));
    let msg = wiring.to_string();
    assert!(msg.starts_with("failed to build storage backend:"), "{msg}");
    // The old code fabricated a file path like "storage.primary"; the
    // honest error must not pretend a config file was read.
    assert!(!msg.contains("storage.primary"), "{msg}");
    assert!(!msg.contains("read configuration file"), "{msg}");
}

/// The master key is read while the storage stack is built, so a key that
/// cannot be used fails boot before `/startupz` reports `keys` done
/// (adr/0076), instead of failing the first recording.
#[tokio::test]
async fn storage_build_reads_the_master_key() {
    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("master.key");
    let mut config = testkit::ConfigBuilder::in_memory().build();
    config.storage.encryption = falcon_core::EncryptionConfig {
        enabled: true,
        key_vault: falcon_core::KeyVaultConfig::File { path: key.clone() },
    };
    let infra = testkit::TestInfra::new().await.unwrap();

    std::fs::write(&key, [7u8; 31]).unwrap();
    let Err(err) = super::wire_storage::build_storage(&config, &infra.repos).await else {
        panic!("a 31-byte key must fail the storage build");
    };
    assert!(matches!(err, WiringError::Storage(_)), "{err}");

    std::fs::write(&key, [7u8; 32]).unwrap();
    assert!(
        super::wire_storage::build_storage(&config, &infra.repos)
            .await
            .is_ok()
    );
}

/// A master key replaced without `falcon keys rotate` does not wrap the
/// stored data keys: boot fails naming the command, rather than every read
/// of old footage failing later (adr/0052).
#[tokio::test]
async fn storage_build_refuses_a_master_key_that_does_not_wrap_the_data_keys() {
    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("master.key");
    let mut config = testkit::ConfigBuilder::in_memory().build();
    config.storage.encryption = falcon_core::EncryptionConfig {
        enabled: true,
        key_vault: falcon_core::KeyVaultConfig::File { path: key.clone() },
    };
    let infra = testkit::TestInfra::new().await.unwrap();
    std::fs::write(&key, [7u8; 32]).unwrap();
    let stack = super::wire_storage::build_storage(&config, &infra.repos)
        .await
        .unwrap();
    let chunk = falcon_storage::StorageKey::new("cameras/c/chunk").unwrap();
    stack.media.begin(&chunk).await.unwrap();
    stack
        .media
        .append(
            &chunk,
            falcon_core::CameraId::new(),
            bytes::Bytes::from_static(b"f"),
        )
        .await
        .unwrap();

    std::fs::write(&key, [8u8; 32]).unwrap();
    let Err(err) = super::wire_storage::build_storage(&config, &infra.repos).await else {
        panic!("a key that wraps no stored data key must fail the storage build");
    };
    assert!(err.to_string().contains("falcon keys rotate"), "{err}");
}

fn server_config(bind: &str, public_origin: Option<&str>) -> ServerConfig {
    ServerConfig {
        bind: bind.to_string(),
        public_origin: public_origin.map(|s| Url::parse(s).expect("valid test URL")),
        ..ServerConfig::default()
    }
}

#[test]
fn wildcard_bind_without_public_origin_errors_naming_the_key() {
    // A container binds the wildcard `0.0.0.0:3000`; with no public_origin the
    // http://{bind} fallback is unusable, so startup must refuse with a
    // message naming `server.public_origin`.
    let cfg = server_config("0.0.0.0:3000", None);
    let err = resolve_public_origin(&cfg).expect_err("wildcard bind must error");
    assert!(matches!(err, WiringError::PublicOrigin(_)));
    let msg = err.to_string();
    assert!(msg.contains("server.public_origin"), "{msg}");
    assert!(msg.contains("0.0.0.0:3000"), "{msg}");
}

#[test]
fn ipv6_wildcard_bind_without_public_origin_errors() {
    let cfg = server_config("[::]:3000", None);
    let err = resolve_public_origin(&cfg).expect_err("ipv6 wildcard bind must error");
    assert!(matches!(err, WiringError::PublicOrigin(_)));
    assert!(err.to_string().contains("server.public_origin"), "{err}");
}

#[test]
fn loopback_bind_without_public_origin_falls_back_to_http_bind() {
    let cfg = server_config("127.0.0.1:3000", None);
    let origin = resolve_public_origin(&cfg).expect("loopback fallback must succeed");
    assert_eq!(origin.as_str(), "http://127.0.0.1:3000/");
}

#[test]
fn explicit_public_origin_always_wins_even_for_wildcard_bind() {
    let cfg = server_config("0.0.0.0:3000", Some("https://falcon.example.com"));
    let origin = resolve_public_origin(&cfg).expect("explicit origin must win");
    assert_eq!(origin.as_str(), "https://falcon.example.com/");
}

/// The shared keyframe decoder is the timed CPU backend: H.264 only, so
/// an H.265 camera's motion gate fails open (adr/0013).
#[test]
fn keyframe_decoder_is_timed_openh264_with_h264_only_capability() {
    let decoder = super::wire_vision::keyframe_decoder();
    assert_eq!(decoder.name(), "openh264");
    let capability = analysis_capability_from_decoder(&decoder);
    assert_eq!(capability.backend, "openh264");
    assert_eq!(capability.codecs, vec![VideoCodec::H264]);
}

/// Stand-in for the keyframe decoder in gate-selection tests: the CPU
/// backend's capability (H.264 only).
fn cpu_capability() -> AnalysisCapability {
    AnalysisCapability {
        backend: "openh264".to_string(),
        codecs: vec![VideoCodec::H264],
    }
}

/// The capability handed to the gates mirrors `KeyframeDecoder::supports`
/// exactly: the CPU backend declares H.264 only, so an H.265 camera's gate
/// fails open instead of starving.
#[test]
fn analysis_capability_mirrors_decoder_supports() {
    let decoder: Arc<dyn falcon_vision::KeyframeDecoder> =
        Arc::new(falcon_vision::OpenH264Decoder::new());
    let cap = analysis_capability_from_decoder(&decoder);
    assert_eq!(cap.backend, "openh264");
    assert!(cap.supports(VideoCodec::H264));
    assert!(
        !cap.supports(VideoCodec::H265),
        "openh264 must not claim HEVC — that is exactly the starvation the fail-open latch guards"
    );
}

#[test]
fn motion_mode_selects_luma_delta_gate() {
    // A camera whose recording settings use motion mode gets the production
    // `LumaDeltaGate` built from the camera's thresholds.
    let cfg = testkit::synthetic_camera_config(falcon_core::CameraId::new());
    let cfg = falcon_core::CameraConfig {
        recording: falcon_core::RecordingSettings {
            mode: falcon_core::RecordingMode::Motion,
            ..falcon_core::RecordingSettings::default()
        },
        ..cfg
    };
    let selected = select_motion_gate(&cfg, &cpu_capability());
    assert_eq!(selected.gate.name(), "luma_delta");
    assert!(
        selected.luma.is_some(),
        "the concrete luma handle must exist for the decoded-keyframe feed"
    );
    assert!(selected.onvif.is_none(), "onvif_events is off by default");
}

/// With both sensors the composite leads with vision and keeps the
/// device-backed gate in hand for the moment analysis turns out to be
/// impossible.
#[test]
fn onvif_events_with_motion_mode_selects_the_composite() {
    let cfg = testkit::synthetic_camera_config(falcon_core::CameraId::new());
    let cfg = falcon_core::CameraConfig {
        recording: falcon_core::RecordingSettings {
            mode: falcon_core::RecordingMode::Motion,
            ..falcon_core::RecordingSettings::default()
        },
        onvif_events: true,
        onvif_url: Some(url::Url::parse("http://cam.lan/onvif/device_service").unwrap()),
        ..cfg
    };
    let selected = select_motion_gate(&cfg, &cpu_capability());
    assert_eq!(selected.gate.name(), "onvif_backed_luma");
    assert!(selected.luma.is_some());
    assert!(selected.onvif.is_some());
    assert!(
        camera_motion(&cfg, &cpu_capability(), false)
            .onvif_source(&cfg)
            .is_some(),
        "an opted-in camera with an endpoint must get a driver"
    );
}

/// With no visual gate to lead, the device's detector *is* the gate —
/// the shape that gives a camera Falcon cannot decode real gating
/// instead of unconditional recording.
#[test]
fn onvif_events_without_motion_mode_selects_the_onvif_gate() {
    let cfg = testkit::synthetic_camera_config(falcon_core::CameraId::new());
    let cfg = falcon_core::CameraConfig {
        onvif_events: true,
        onvif_url: Some(url::Url::parse("http://cam.lan/onvif/device_service").unwrap()),
        ..cfg
    };
    let selected = select_motion_gate(&cfg, &cpu_capability());
    assert_eq!(selected.gate.name(), "onvif_motion");
    assert!(selected.luma.is_none());
    assert!(selected.onvif.is_some());
}

/// adr/0035: one subscription serves the recording gates and the analysis
/// trigger, so a device motion edge reaches all of them.
#[test]
fn the_onvif_subscription_also_drives_the_analysis_trigger() {
    let cfg = testkit::synthetic_camera_config(falcon_core::CameraId::new());
    let cfg = falcon_core::CameraConfig {
        onvif_events: true,
        motion_source: falcon_core::MotionSource::Onvif,
        onvif_url: Some(url::Url::parse("http://cam.lan/onvif/device_service").unwrap()),
        ..cfg
    };
    let motion = camera_motion(&cfg, &cpu_capability(), true);
    let device = motion
        .device
        .clone()
        .expect("an onvif motion source gets a trigger");
    let sink = motion.onvif_sink.clone().unwrap();
    assert_eq!(device.verdict(), falcon_vision::DeviceVerdict::Unknown);
    sink.motion(true, jiff::Timestamp::now());
    assert_eq!(device.verdict(), falcon_vision::DeviceVerdict::Motion);
    sink.feed_lost();
    assert_eq!(device.verdict(), falcon_vision::DeviceVerdict::Unknown);
    assert!(motion.onvif_source(&cfg).is_some());
}

/// The camera chain takes its analyzer's device and its pull-point sink
/// from one `camera_motion`: for every source that reads the device, with
/// or without a visual gate, the analyzer's device is the one the driver
/// delivers into, so an onvif or both camera never falls back to luma
/// because its device was never fed.
#[test]
fn the_chain_hands_its_analyzer_the_device_its_driver_feeds() {
    use falcon_core::MotionSource;
    use falcon_vision::{AnalysisMotion, DeviceVerdict};
    for source in [MotionSource::Onvif, MotionSource::Both] {
        for mode in [
            falcon_core::RecordingMode::Continuous,
            falcon_core::RecordingMode::Motion,
        ] {
            let cfg = falcon_core::CameraConfig {
                recording: falcon_core::RecordingSettings {
                    mode,
                    ..falcon_core::RecordingSettings::default()
                },
                onvif_events: true,
                motion_source: source,
                onvif_url: Some(url::Url::parse("http://cam.lan/onvif/device_service").unwrap()),
                ..testkit::synthetic_camera_config(falcon_core::CameraId::new())
            };
            let motion = camera_motion(&cfg, &cpu_capability(), true);
            let analyzer = AnalysisMotion::new(cfg.motion_source, motion.device.clone());
            let device = match &analyzer {
                AnalysisMotion::Onvif(d) | AnalysisMotion::Both(d) => d.clone(),
                AnalysisMotion::Luma => panic!("{source:?} analysed as luma"),
            };
            motion
                .onvif_sink
                .as_ref()
                .unwrap()
                .motion(true, jiff::Timestamp::now());
            assert_eq!(
                device.verdict(),
                DeviceVerdict::Motion,
                "{source:?} mode={mode:?}: the driver's motion reaches the analyzer"
            );
        }
    }

    // A luma camera, or one the chain does not analyse, gets no trigger,
    // while its subscription still serves the recording gates.
    let onvif = falcon_core::CameraConfig {
        onvif_events: true,
        motion_source: MotionSource::Onvif,
        onvif_url: Some(url::Url::parse("http://cam.lan/onvif/device_service").unwrap()),
        ..testkit::synthetic_camera_config(falcon_core::CameraId::new())
    };
    let unanalysed = camera_motion(&onvif, &cpu_capability(), false);
    assert!(unanalysed.device.is_none());
    assert!(unanalysed.onvif_sink.is_some());
    let luma = falcon_core::CameraConfig {
        motion_source: MotionSource::Luma,
        ..onvif
    };
    assert!(
        camera_motion(&luma, &cpu_capability(), true)
            .device
            .is_none()
    );
}

/// No opt-in, no driver — the subscription is never opened speculatively.
#[test]
fn no_onvif_events_means_no_driver() {
    let cfg = testkit::synthetic_camera_config(falcon_core::CameraId::new());
    assert!(
        camera_motion(&cfg, &cpu_capability(), true)
            .onvif_source(&cfg)
            .is_none()
    );
}

/// `cameras.<label>.zones` reach the gate with each zone's sensitivity
/// resolved — an explicit `sensitivity` wins, an absent one inherits the
/// camera's `motion_sensitivity`.
#[test]
fn motion_zones_resolve_inherited_sensitivity() {
    let cfg = testkit::synthetic_camera_config(falcon_core::CameraId::new());
    let cfg = falcon_core::CameraConfig {
        recording: falcon_core::RecordingSettings {
            mode: falcon_core::RecordingMode::Motion,
            ..falcon_core::RecordingSettings::default()
        },
        motion_sensitivity: 0.05,
        zones: vec![
            falcon_core::ZoneConfig {
                name: "explicit".to_string(),
                polygon: vec![[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]],
                sensitivity: Some(0.015),
                ..falcon_core::ZoneConfig::default()
            },
            falcon_core::ZoneConfig {
                name: "inherits".to_string(),
                polygon: vec![[0.0, 0.0], [0.5, 0.0], [0.5, 1.0], [0.0, 1.0]],
                sensitivity: None,
                ..falcon_core::ZoneConfig::default()
            },
        ],
        ..cfg
    };
    let zones = resolve_motion_zones(&cfg);
    assert_eq!(zones.len(), 2);
    let explicit = zones.first().expect("explicit zone");
    assert_eq!(explicit.name, "explicit");
    assert!((explicit.sensitivity - 0.015).abs() < f32::EPSILON);
    let inherits = zones.get(1).expect("inheriting zone");
    assert_eq!(inherits.name, "inherits");
    assert!(
        (inherits.sensitivity - 0.05).abs() < f32::EPSILON,
        "absent zone sensitivity inherits the camera's motion_sensitivity"
    );
    assert_eq!(inherits.polygon.len(), 4);
}

#[test]
fn no_motion_mode_selects_always_record() {
    // Without motion mode the neutral gate marks every chunk as motion.
    let cfg = testkit::synthetic_camera_config(falcon_core::CameraId::new());
    let selected = select_motion_gate(&cfg, &cpu_capability());
    assert_eq!(selected.gate.name(), "always_record");
    assert!(
        selected.luma.is_none(),
        "AlwaysRecord consumes no decoded keyframes"
    );
}

/// The `MotionGateDirectory` sink routes a decoded keyframe to the right
/// camera's gate and ignores cameras with no registered gate.
#[test]
fn motion_gate_directory_routes_by_camera() {
    use falcon_vision::DecodedKeyframeSink as _;

    let dir = MotionGateDirectory::default();
    let gated = falcon_core::CameraId::new();
    let ungated = falcon_core::CameraId::new();
    let gate = Arc::new(LumaDeltaGate::new(gated, LumaDeltaConfig::default()));
    dir.insert(gated, gate);
    let image = image::DynamicImage::new_luma8(320, 180);
    // Neither call may panic; the gated camera's gate absorbs the frame,
    // the ungated camera is a no-op.
    dir.keyframe_decoded(gated, std::time::Duration::ZERO, &image);
    dir.keyframe_decoded(ungated, std::time::Duration::ZERO, &image);
    dir.remove(gated);
    dir.keyframe_decoded(gated, std::time::Duration::from_secs(2), &image);
}

/// `audio.enabled = false` (the default) wires NOTHING — no
/// classifier is selected, no frame channel exists, and (at the spawn
/// site, which is gated on this same `Option`) no analyzer task is ever
/// spawned.
#[tokio::test]
async fn audio_disabled_builds_no_rig_at_all() {
    let audio = falcon_core::AudioConfig::default();
    assert!(!audio.enabled, "audio must default off");
    let rig = build_audio_rig(&audio, &falcon_core::DetectionConfig::default())
        .await
        .expect("rig build");
    assert!(rig.is_none(), "no classifier, no channel, no task");
}

/// With audio on and no model file, the stub classifier is selected (and the
/// selection path logs the loud warning) instead of failing startup —
/// recording is never hostage to a CV asset.
#[tokio::test]
async fn audio_on_with_missing_model_selects_stub() {
    let audio = falcon_core::AudioConfig {
        enabled: true,
        model_path: std::path::PathBuf::from("/nonexistent/yamnet.onnx"),
        ..falcon_core::AudioConfig::default()
    };
    let rig = build_audio_rig(&audio, &falcon_core::DetectionConfig::default())
        .await
        .expect("missing model must not abort")
        .expect("enabled audio builds a rig");
    assert_eq!(rig.classifier.name(), "stub");
    assert_eq!(rig.classifier.classes(), &falcon_vision::AudioClass::ALL);
}

/// Scores every window as a sure alarm and records each run's batch size.
struct BatchSpyScorer {
    framing: falcon_vision::YamnetConfig,
    batches: Arc<std::sync::Mutex<Vec<usize>>>,
}

impl falcon_vision::BatchAudioScorer for BatchSpyScorer {
    fn score_batch(
        &self,
        windows: &[Vec<f32>],
    ) -> Result<Vec<falcon_vision::ClassScores>, CvError> {
        use falcon_vision::AudioClass;
        self.batches.lock().unwrap().push(windows.len());
        Ok(windows
            .iter()
            .map(|_| {
                [
                    (AudioClass::SharpSound, 0.0),
                    (AudioClass::Alarm, 0.9),
                    (AudioClass::GlassBreak, 0.0),
                    (AudioClass::Speech, 0.0),
                ]
            })
            .collect())
    }

    fn framing(&self) -> &falcon_vision::YamnetConfig {
        &self.framing
    }

    fn name(&self) -> &'static str {
        "batch-spy"
    }
}

/// adr/0020: a present model's scorer is wrapped in the cross-camera
/// batch scheduler, honouring `audio.max_batch` and handing the loader
/// `audio.confidence_threshold` and the inference tuning (adr/0012). A
/// regression back to the unbatched classifier, or to the default batch
/// size, fails here.
#[tokio::test]
async fn audio_with_model_batches_through_the_scheduler_at_max_batch() {
    use std::io::Write as _;
    let mut f = tempfile::NamedTempFile::new().unwrap();
    f.write_all(b"stand-in model bytes").unwrap();
    f.flush().unwrap();
    let audio = falcon_core::AudioConfig {
        enabled: true,
        model_path: f.path().to_path_buf(),
        max_batch: 3,
        confidence_threshold: 0.5,
        ..falcon_core::AudioConfig::default()
    };
    let detection = tuned_detection();
    let batches = Arc::new(std::sync::Mutex::new(Vec::new()));
    let loaded = Arc::new(std::sync::Mutex::new(None));
    let classifier = super::wire_models::select_audio_classifier_with(&audio, &detection, {
        let (batches, loaded) = (batches.clone(), loaded.clone());
        let model_path = audio.model_path.clone();
        move |handle, framing, tuning| {
            assert_eq!(handle.path, model_path);
            *loaded.lock().unwrap() = Some((framing.confidence_threshold, tuning.clone()));
            Ok(Arc::new(BatchSpyScorer { framing, batches }))
        }
    })
    .await
    .expect("a present model selects the scorer");
    assert_eq!(classifier.name(), "batch-spy");
    assert_eq!(*loaded.lock().unwrap(), Some((0.5, configured_tuning())));

    // One 4.8 s buffer is nine windows: three runs of three, not one of
    // nine (the default) and not nine of one (unbatched).
    let pcm = vec![0.0f32; falcon_vision::ANALYSIS_BUFFER_SAMPLES];
    let events = classifier
        .classify(falcon_core::CameraId::new(), &pcm)
        .await
        .unwrap();
    assert_eq!(events.len(), 9, "every window's alarm comes back");
    assert_eq!(*batches.lock().unwrap(), vec![3, 3, 3]);
}

struct NoPlates;

#[async_trait::async_trait]
impl falcon_vision::PlateReader for NoPlates {
    async fn read_plate(
        &self,
        _vehicle: image::RgbImage,
    ) -> Result<Option<falcon_vision::PlateRead>, falcon_vision::CvError> {
        Ok(None)
    }
    fn name(&self) -> &'static str {
        "none"
    }
}

/// adr/0080: plates are read only when turned on, with object detection to
/// find vehicles and both models installed, and never by a model whose
/// digest differs.
#[tokio::test]
async fn plates_need_the_switch_the_vehicles_and_both_models() {
    let files = [(); 2].map(|()| tempfile::NamedTempFile::new().unwrap());
    let both = falcon_core::PlateConfig {
        enabled: true,
        detector_model_path: files[0].path().to_path_buf(),
        reader_model_path: files[1].path().to_path_buf(),
        ..falcon_core::PlateConfig::default()
    };
    let off = falcon_core::PlateConfig {
        enabled: false,
        ..both.clone()
    };
    let one = falcon_core::PlateConfig {
        reader_model_path: "/nonexistent/plate-reader.onnx".into(),
        ..both.clone()
    };
    let changed = falcon_core::PlateConfig {
        reader_model_sha256: Some("0".repeat(64)),
        ..both.clone()
    };
    let select = async |plates: &falcon_core::PlateConfig, vehicles_found| {
        super::wire_models::select_plates_with(plates, vehicles_found, |detector, reader| {
            assert_eq!(detector.path, both.detector_model_path);
            assert_eq!(reader.path, both.reader_model_path);
            Ok(Arc::new(NoPlates))
        })
        .await
        .map(|stack| stack.is_some())
    };
    assert!(select(&both, true).await.unwrap());
    assert!(!select(&both, false).await.unwrap());
    assert!(!select(&off, true).await.unwrap());
    assert!(!select(&one, true).await.unwrap());
    assert!(matches!(
        select(&changed, true).await,
        Err(falcon_vision::CvError::IntegrityFailed { .. })
    ));
}

struct NoClip;

#[async_trait::async_trait]
impl falcon_vision::ClipEmbedder for NoClip {
    async fn embed_image(&self, _: bytes::Bytes) -> Result<Vec<f32>, falcon_vision::CvError> {
        Ok(vec![])
    }
    async fn embed_text(&self, _: &str) -> Result<Vec<f32>, falcon_vision::CvError> {
        Ok(vec![])
    }
    fn model_id(&self) -> &str {
        "none"
    }
}

struct Speechless;

#[async_trait::async_trait]
impl falcon_vision::Describer for Speechless {
    async fn describe(&self, _: bytes::Bytes) -> Result<Option<String>, falcon_vision::CvError> {
        Ok(None)
    }
}

/// adr/0083: events are described only when turned on with all four files
/// installed, and never on one whose digest differs.
#[tokio::test]
async fn descriptions_need_the_switch_and_all_four_files() {
    use falcon_core::DescriptionConfig;
    type Part = fn(&mut DescriptionConfig) -> (&mut std::path::PathBuf, &mut Option<String>);
    let parts: [Part; 4] = [
        |c| (&mut c.vision_model_path, &mut c.vision_model_sha256),
        |c| (&mut c.embeddings_model_path, &mut c.embeddings_model_sha256),
        |c| (&mut c.decoder_model_path, &mut c.decoder_model_sha256),
        |c| (&mut c.vocabulary_path, &mut c.vocabulary_sha256),
    ];
    let files = parts.map(|_| tempfile::NamedTempFile::new().unwrap());
    let mut all = DescriptionConfig {
        enabled: true,
        ..DescriptionConfig::default()
    };
    for (part, file) in parts.iter().zip(&files) {
        *part(&mut all).0 = file.path().to_path_buf();
    }
    let select = async |config: &DescriptionConfig| {
        super::wire_describe::select_with(config, |models| {
            assert_eq!(models.vision.path, all.vision_model_path);
            assert_eq!(models.embeddings.path, all.embeddings_model_path);
            assert_eq!(models.decoder.path, all.decoder_model_path);
            assert_eq!(models.vocabulary.path, all.vocabulary_path);
            Ok(Arc::new(Speechless))
        })
        .await
        .map(|model| model.is_some())
    };
    assert!(select(&all).await.unwrap());
    let off = DescriptionConfig {
        enabled: false,
        ..all.clone()
    };
    assert!(!select(&off).await.unwrap());
    for (i, part) in parts.iter().enumerate() {
        let (mut absent, mut changed) = (all.clone(), all.clone());
        *part(&mut absent).0 = "/nonexistent/smolvlm".into();
        *part(&mut changed).1 = Some("0".repeat(64));
        assert!(!select(&absent).await.unwrap(), "file {i} absent");
        assert!(
            matches!(
                select(&changed).await,
                Err(falcon_vision::CvError::IntegrityFailed { .. })
            ),
            "file {i} changed"
        );
    }
}

/// adr/0081: search runs only when turned on with all three files
/// installed, and never on one whose digest differs.
#[tokio::test]
async fn search_needs_the_switch_and_all_three_files() {
    let files = [(); 3].map(|()| tempfile::NamedTempFile::new().unwrap());
    let all = falcon_core::SearchConfig {
        enabled: true,
        image_model_path: files[0].path().to_path_buf(),
        text_model_path: files[1].path().to_path_buf(),
        vocabulary_path: files[2].path().to_path_buf(),
        ..falcon_core::SearchConfig::default()
    };
    let select = async |search: &falcon_core::SearchConfig| {
        super::wire_models::select_search_with(search, |image, text, vocabulary| {
            assert_eq!(image.path, all.image_model_path);
            assert_eq!(text.path, all.text_model_path);
            assert_eq!(vocabulary.path, all.vocabulary_path);
            Ok(Arc::new(NoClip))
        })
        .await
        .map(|clip| clip.is_some())
    };
    assert!(select(&all).await.unwrap());
    let off = falcon_core::SearchConfig {
        enabled: false,
        ..all.clone()
    };
    assert!(!select(&off).await.unwrap());
    for file in 0..3 {
        let (mut absent, mut changed) = (all.clone(), all.clone());
        let nowhere = std::path::PathBuf::from("/nonexistent/clip");
        let digest = Some("0".repeat(64));
        match file {
            0 => {
                absent.image_model_path = nowhere;
                changed.image_model_sha256 = digest;
            }
            1 => {
                absent.text_model_path = nowhere;
                changed.text_model_sha256 = digest;
            }
            _ => {
                absent.vocabulary_path = nowhere;
                changed.vocabulary_sha256 = digest;
            }
        }
        assert!(!select(&absent).await.unwrap(), "file {file} absent");
        assert!(
            matches!(
                select(&changed).await,
                Err(falcon_vision::CvError::IntegrityFailed { .. })
            ),
            "file {file} changed"
        );
    }
}

/// A `[detection]` with every inference setting away from its default.
fn tuned_detection() -> falcon_core::DetectionConfig {
    falcon_core::DetectionConfig {
        execution_provider: falcon_core::ExecutionProvider::Openvino,
        openvino_device: "GPU".to_string(),
        inference_threads: 3,
        ..falcon_core::DetectionConfig::default()
    }
}

/// The session tuning [`tuned_detection`] configures.
fn configured_tuning() -> falcon_vision::SessionTuning {
    falcon_vision::SessionTuning {
        provider: falcon_core::ExecutionProvider::Openvino,
        openvino_device: "GPU".to_string(),
        intra_threads: 3,
    }
}

/// The face detector runs on the provider and thread budget configured for
/// inference (adr/0012), and scores against its own threshold.
#[tokio::test]
async fn the_face_detector_session_uses_the_detection_tuning() {
    let model = tempfile::NamedTempFile::new().unwrap();
    let face = falcon_core::FaceConfig {
        enabled: true,
        detector_model_path: model.path().to_path_buf(),
        detector_model_sha256: None,
        detector_confidence: 0.625,
        ..falcon_core::FaceConfig::default()
    };
    let detection = tuned_detection();
    let mut loaded = None;
    super::wire_models::select_face_detector_with(
        &face,
        &detection,
        |handle, confidence, tuning| {
            loaded = Some((handle.path.clone(), confidence, tuning.clone()));
            Ok((
                Arc::new(falcon_vision::StubFaceDetector { faces: vec![] }),
                falcon_vision::FaceDetectorFamily::Scrfd,
            ))
        },
    )
    .await
    .expect("a present model is loaded")
    .expect("a present model selects a detector");
    assert_eq!(
        loaded,
        Some((model.path().to_path_buf(), 0.625, configured_tuning()))
    );
}

/// The face embedder runs on the same provider and thread budget (adr/0012).
#[tokio::test]
async fn the_face_embedder_session_uses_the_detection_tuning() {
    let model = tempfile::NamedTempFile::new().unwrap();
    let face = falcon_core::FaceConfig {
        enabled: true,
        embedder_model_path: model.path().to_path_buf(),
        embedder_model_sha256: None,
        ..falcon_core::FaceConfig::default()
    };
    let mut loaded = None;
    super::wire_models::select_face_embedder_with(&face, &tuned_detection(), |handle, tuning| {
        loaded = Some((handle.path.clone(), tuning.clone()));
        Ok(Arc::new(falcon_vision::StubFaceEmbedder::zeros(4)))
    })
    .await
    .expect("a present model is loaded")
    .expect("a present model selects an embedder");
    assert_eq!(
        loaded,
        Some((model.path().to_path_buf(), configured_tuning()))
    );
}

/// The memory `face` configures over `infra`, under a fixed master key.
fn face_memory(
    infra: &testkit::TestInfra,
    face: &falcon_core::FaceConfig,
) -> Arc<crate::face_memory::SealedFaces> {
    crate::face_memory::SealedFaces::new(
        infra.repos.unassigned_faces.clone(),
        testkit::envelope_over(
            Some([7; 32]),
            Arc::new(falcon_storage::MemoryDekStore::default()),
        ),
        falcon_core::WallClock::shared(),
        face,
    )
}

/// adr/0074: `face.match_threshold`, `match_margin` and `unknown_threshold`
/// decide what one frame says, each in its own place.
#[tokio::test]
async fn the_face_settings_reach_the_matcher() {
    use falcon_core::{FaceEnrollment, FaceEnrollmentId, FaceIdentity, FaceIdentityId};
    use falcon_vision::FaceVerdict;

    let infra = testkit::TestInfra::new().await.unwrap();
    let now = jiff::Timestamp::now();
    let mut ids = Vec::new();
    for (name, embedding) in [("Alice", [1.0, 0.0, 0.0]), ("Bob", [0.0, 1.0, 0.0])] {
        let id = FaceIdentityId::new();
        let person = FaceIdentity {
            id,
            name: name.into(),
            description: None,
            created_at: now,
            updated_at: now,
        };
        let sample = FaceEnrollment {
            id: FaceEnrollmentId::new(),
            identity_id: id,
            embedding: embedding.to_vec(),
            source_storage_key: None,
            created_at: now,
        };
        infra.repos.faces.create_identity(&person).await.unwrap();
        infra.repos.faces.add_enrollment(&sample).await.unwrap();
        ids.push(id);
    }
    let mut settings = falcon_core::RuntimeSettings::default();
    settings.detection.enabled = false;
    settings.face.enabled = false;
    settings.face.match_threshold = 0.7;
    settings.face.match_margin = 0.25;
    settings.face.unknown_threshold = 0.1;
    let memory = face_memory(&infra, &settings.face);
    let matcher = super::wire_models::select(&settings, &infra.repos, &memory)
        .await
        .unwrap()
        .face_matcher;

    // How alike each face is to Alice and to Bob, and what that makes it.
    for (alice, bob, expected) in [
        (0.75, 0.45, "Alice"),
        (0.75, 0.55, "unsure"), // no clear lead
        (0.65, 0.0, "unsure"),  // not alike enough
        (0.15, 0.0, "unsure"),  // not unlike enough
        (0.05, 0.0, "stranger"),
    ] {
        let rest = (1.0_f32 - alice * alice - bob * bob).sqrt();
        let verdict = match matcher.match_face(&[alice, bob, rest]).await.unwrap() {
            FaceVerdict::Match(found) if Some(&found.identity_id) == ids.first() => "Alice",
            FaceVerdict::Match(_) => "Bob",
            FaceVerdict::Unsure => "unsure",
            FaceVerdict::Stranger => "stranger",
        };
        assert_eq!(verdict, expected, "{alice} {bob}");
    }
}

/// adr/0074: what a face must be like, how many frames must agree and
/// whether it is remembered are the settings', for live faces.
#[tokio::test]
async fn the_face_settings_reach_live_faces() {
    use falcon_core::{CameraId, FaceConfig, FaceSightingId, UnassignedFace, UnassignedFaceId};
    use falcon_vision::{FaceRules, StubFaceDetector, StubFaceEmbedder};

    let infra = testkit::TestInfra::new().await.unwrap();
    let camera_id: CameraId = infra.insert_camera("porch").await.unwrap();
    let stack = |memory_enabled| {
        let face = FaceConfig {
            min_face_size: 51,
            min_sharpness: 12.5,
            recognition_confidence: 0.75,
            match_frames: 5,
            memory_enabled,
            ..FaceConfig::default()
        };
        super::wire_models::Models::assemble(
            None,
            Some(Arc::new(StubFaceDetector { faces: vec![] })),
            Some(Arc::new(StubFaceEmbedder::zeros(4))),
            Arc::new(infra.repos.clone()),
            &face,
            &face_memory(&infra, &face),
        )
        .faces
        .unwrap()
    };

    let off = stack(false);
    assert_eq!(
        off.rules,
        FaceRules {
            min_size: 51.0,
            min_sharpness: 12.5,
            min_confidence: 0.75,
            match_frames: 5,
        }
    );
    assert!(off.memory.is_none(), "opt-in");

    let face = UnassignedFace {
        id: UnassignedFaceId::new(),
        sighting_id: FaceSightingId::new(),
        camera_id,
        seen_at: jiff::Timestamp::now(),
        embedding: vec![0.5; 4],
    };
    let memory = stack(true).memory.expect("turned on");
    memory
        .remember(&face, bytes::Bytes::from_static(b"jpeg"))
        .await
        .unwrap();
    let kept = &infra.repos.unassigned_faces;
    let kept = kept.list(jiff::Timestamp::MIN).await.unwrap();
    assert_eq!(kept.iter().map(|k| k.id).collect::<Vec<_>>(), [face.id]);
}

/// With a face model missing nothing can be embedded, so enrollment is off
/// (the API answers 503) instead of finding no face in every photo.
#[tokio::test]
async fn a_missing_face_model_leaves_no_enroller() {
    let infra = testkit::TestInfra::new().await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut settings = falcon_core::RuntimeSettings::default();
    settings.detection.enabled = false;
    settings.face.enabled = true;
    settings.face.detector_model_path = dir.path().join("detector.onnx");
    settings.face.embedder_model_path = dir.path().join("embedder.onnx");
    let memory = face_memory(&infra, &settings.face);
    let models = super::wire_models::select(&settings, &infra.repos, &memory)
        .await
        .unwrap();
    assert!(models.faces.is_none());
    assert!(models.face_enroller.is_none());
}

/// With both face models present the server enrolls, through the very models
/// live matching runs on (adr/0073); with either one alone it does neither.
#[tokio::test]
async fn both_face_models_give_an_enroller_that_shares_them() {
    use falcon_vision::{
        BoundingBox, FaceDetection, FaceDetector, FaceEmbedder, StubFaceDetector, StubFaceEmbedder,
    };

    let infra = testkit::TestInfra::new().await.unwrap();
    let detector: Arc<dyn FaceDetector> = Arc::new(StubFaceDetector {
        faces: vec![FaceDetection {
            bbox: BoundingBox {
                xmin: 0.0,
                ymin: 0.0,
                xmax: 100.0,
                ymax: 100.0,
            },
            confidence: 0.9,
            landmarks: Some([
                [30.0, 40.0],
                [70.0, 40.0],
                [50.0, 60.0],
                [35.0, 80.0],
                [65.0, 80.0],
            ]),
        }],
    });
    let embedder: Arc<dyn FaceEmbedder> = Arc::new(StubFaceEmbedder::one_hot(4, 2));
    let face = falcon_core::FaceConfig::default();
    let memory = face_memory(&infra, &face);
    let assemble = |detector, embedder| {
        super::wire_models::Models::assemble(
            None,
            detector,
            embedder,
            Arc::new(infra.repos.clone()),
            &face,
            &memory,
        )
    };

    let models = assemble(Some(detector.clone()), Some(embedder.clone()));
    let stack = models.faces.expect("both models give a face stack");
    assert!(Arc::ptr_eq(&stack.detector, &detector));
    assert!(Arc::ptr_eq(&stack.embedder, &embedder));
    let enroller = models.face_enroller.expect("both models give an enroller");
    // The one face is the supplied detector's, the vector the embedder's.
    let mut photo = std::io::Cursor::new(Vec::new());
    image::RgbImage::new(100, 100)
        .write_to(&mut photo, image::ImageFormat::Png)
        .unwrap();
    let embedding = enroller
        .embed_photo(photo.into_inner().into())
        .await
        .unwrap();
    assert_eq!(embedding, vec![0.0, 0.0, 1.0, 0.0]);

    for (detector, embedder) in [(Some(detector), None), (None, Some(embedder))] {
        let models = assemble(detector, embedder);
        assert!(models.faces.is_none());
        assert!(models.face_enroller.is_none());
    }
}

/// An integrity failure aborts startup — a wrong-hash model must never
/// silently degrade to the stub.
#[tokio::test]
async fn audio_integrity_failure_aborts() {
    use std::io::Write as _;
    let mut f = tempfile::NamedTempFile::new().unwrap();
    f.write_all(b"not a real model").unwrap();
    f.flush().unwrap();
    let audio = falcon_core::AudioConfig {
        enabled: true,
        model_path: f.path().to_path_buf(),
        model_sha256: Some("00".repeat(32)),
        ..falcon_core::AudioConfig::default()
    };
    let err = build_audio_rig(&audio, &falcon_core::DetectionConfig::default())
        .await
        .expect_err("must abort");
    assert!(matches!(err, CvError::IntegrityFailed { .. }));
}

/// The analyzer's trigger path — `MotionGateDirectory` as `RecordingTrigger` —
/// forces exactly the target camera's gate open; a camera with no registered
/// gate (AlwaysRecord) is a no-op.
#[tokio::test]
async fn recording_trigger_forces_only_the_target_gate() {
    use falcon_media::{FrameKind, MediaFrame, MotionDecision, MotionGate as _, VideoCodec};
    use falcon_vision::RecordingTrigger as _;

    let dir = MotionGateDirectory::default();
    let (gated, other) = (falcon_core::CameraId::new(), falcon_core::CameraId::new());
    let gate = Arc::new(LumaDeltaGate::new(gated, LumaDeltaConfig::default()));
    let other_gate = Arc::new(LumaDeltaGate::new(other, LumaDeltaConfig::default()));
    dir.insert(gated, gate.clone());
    dir.insert(other, other_gate.clone());

    let armed = jiff::Timestamp::now();
    dir.force_open(gated, armed, std::time::Duration::from_secs(30));
    // An unregistered camera never panics the trigger path.
    dir.force_open(
        falcon_core::CameraId::new(),
        armed,
        std::time::Duration::from_secs(30),
    );

    let frame = MediaFrame {
        payload: bytes::Bytes::from_static(b"f"),
        kind: FrameKind::Video(VideoCodec::H264),
        pts: std::time::Duration::ZERO,
        dts: std::time::Duration::ZERO,
        is_keyframe: false,
        received_at: armed,
    };
    assert_eq!(
        gate.decide(&frame).await.unwrap(),
        MotionDecision::Record,
        "the triggered camera records a visually static frame"
    );
    assert_eq!(
        other_gate.decide(&frame).await.unwrap(),
        MotionDecision::Skip,
        "a neighbor camera's gate is untouched"
    );
}

/// One-second chunks of a lagging recorder: which of the chunks starting
/// `chunks` seconds after `t0` the recorder marks as motion, when it
/// decides every 100 ms frame they hold only after `gate`'s windows have
/// long since elapsed on the wall clock. A chunk is marked when any frame in
/// it is, as the recorder marks one (adr/0066).
async fn lagging_chunk_marks(
    gate: &dyn falcon_media::MotionGate,
    codec: VideoCodec,
    t0: jiff::Timestamp,
    chunks: std::ops::Range<i64>,
) -> Vec<(i64, bool)> {
    use falcon_media::{FrameKind, MediaFrame, MotionDecision};
    tokio::time::advance(std::time::Duration::from_secs(120)).await;
    let mut marks = Vec::new();
    for chunk in chunks {
        let mut marked = false;
        for tenth in 0..10 {
            let at = t0
                + jiff::SignedDuration::from_secs(chunk)
                + jiff::SignedDuration::from_millis(tenth * 100);
            let frame = MediaFrame {
                payload: bytes::Bytes::from_static(b"f"),
                kind: FrameKind::Video(codec),
                pts: std::time::Duration::ZERO,
                dts: std::time::Duration::ZERO,
                is_keyframe: false,
                received_at: at,
            };
            marked |= gate.decide(&frame).await.unwrap() == MotionDecision::Record;
        }
        marks.push((chunk, marked));
    }
    marks
}

/// #110 at the wiring level: an H.265 camera on a CPU host gates on its
/// device through the composite, and a recorder lagging far past the
/// cooldown still marks every chunk that arrived during the device's motion
/// plus its cooldown, and none before or after it.
#[tokio::test(start_paused = true)]
async fn a_lagging_recorder_marks_every_chunk_of_device_motion_and_cooldown() {
    let cfg = falcon_core::CameraConfig {
        recording: falcon_core::RecordingSettings {
            mode: falcon_core::RecordingMode::Motion,
            ..falcon_core::RecordingSettings::default()
        },
        onvif_events: true,
        onvif_url: Some(url::Url::parse("http://cam.lan/onvif/device_service").unwrap()),
        motion_cooldown_seconds: 5.0,
        ..testkit::synthetic_camera_config(falcon_core::CameraId::new())
    };
    let motion = camera_motion(&cfg, &cpu_capability(), false);
    let sink = motion.onvif_sink.clone().unwrap();
    let t0 = jiff::Timestamp::now();
    sink.feed_restored();
    sink.motion(true, t0);
    tokio::time::advance(std::time::Duration::from_secs(3)).await;
    sink.motion(false, t0 + jiff::SignedDuration::from_secs(3));

    let marks = lagging_chunk_marks(&*motion.selected.gate, VideoCodec::H265, t0, -3..12).await;
    let expected: Vec<(i64, bool)> = (-3..12).map(|c| (c, (0..8).contains(&c))).collect();
    assert_eq!(
        marks, expected,
        "motion [0s, 3s) plus a 5s cooldown marks exactly chunks 0..8"
    );
}

/// The audio trigger's window, through the same directory the analyzer
/// drives, marks every chunk that arrived inside it for a lagging recorder.
#[tokio::test(start_paused = true)]
async fn a_lagging_recorder_marks_every_chunk_of_a_sound_triggered_window() {
    use falcon_vision::RecordingTrigger as _;
    let cfg = falcon_core::CameraConfig {
        recording: falcon_core::RecordingSettings {
            mode: falcon_core::RecordingMode::Motion,
            ..falcon_core::RecordingSettings::default()
        },
        ..testkit::synthetic_camera_config(falcon_core::CameraId::new())
    };
    let selected = select_motion_gate(&cfg, &cpu_capability());
    let dir = MotionGateDirectory::default();
    dir.insert(cfg.id, selected.luma.clone().unwrap());
    let t0 = jiff::Timestamp::now();
    dir.force_open(cfg.id, t0, std::time::Duration::from_secs(5));

    let marks = lagging_chunk_marks(&*selected.gate, VideoCodec::H264, t0, -3..9).await;
    let expected: Vec<(i64, bool)> = (-3..9).map(|c| (c, (0..5).contains(&c))).collect();
    assert_eq!(
        marks, expected,
        "a 5s window from the sound marks exactly chunks 0..5"
    );
}

/// The tee-notice → analyzer-frame mapping carries codec parameters
/// faithfully and skips what the analyzer cannot decode.
#[test]
fn analyzer_frame_mapping_covers_the_supported_codecs() {
    use falcon_media::{AudioCodec, AudioParameters, PcmLaw, StreamParameters};

    let notice = |audio: Option<AudioParameters>| falcon_ingest::AudioFrameNotice {
        camera_id: falcon_core::CameraId::new(),
        payload: bytes::Bytes::from_static(b"au"),
        pts: std::time::Duration::ZERO,
        received_at: jiff::Timestamp::now(),
        params: Arc::new(StreamParameters {
            audio,
            ..StreamParameters::default()
        }),
    };
    let aac = AudioParameters {
        codec: AudioCodec::Aac,
        sample_rate: 16_000,
        channels: 1,
        audio_specific_config: bytes::Bytes::from_static(&[0x14, 0x08]),
        frame_length: Some(1024),
        law: None,
    };
    let mapped = analyzer_audio_frame(notice(Some(aac))).expect("aac maps");
    assert!(matches!(
        mapped.spec,
        AudioStreamSpec::Aac { ref audio_specific_config }
            if audio_specific_config.as_ref() == [0x14, 0x08]
    ));

    let g711 = AudioParameters {
        codec: AudioCodec::Pcm,
        sample_rate: 8_000,
        channels: 1,
        audio_specific_config: bytes::Bytes::new(),
        frame_length: None,
        law: Some(PcmLaw::Alaw),
    };
    let mapped = analyzer_audio_frame(notice(Some(g711))).expect("g711 maps");
    assert!(matches!(
        mapped.spec,
        AudioStreamSpec::G711 { law: G711Law::Alaw }
    ));

    // No audio params (defensive) and Opus (never SETUP) are skipped.
    assert!(analyzer_audio_frame(notice(None)).is_none());
    let opus = AudioParameters {
        codec: AudioCodec::Opus,
        sample_rate: 48_000,
        channels: 2,
        audio_specific_config: bytes::Bytes::new(),
        frame_length: None,
        law: None,
    };
    assert!(analyzer_audio_frame(notice(Some(opus))).is_none());
}

#[test]
fn database_failure_maps_to_wiring_error() {
    let db_err = DbError::NotFound {
        entity: "camera",
        id: "abc".into(),
    };
    let wiring: WiringError = db_err.into();
    assert!(matches!(wiring, WiringError::Database(_)));
    assert!(
        wiring
            .to_string()
            .starts_with("failed to initialise database:"),
        "{wiring}"
    );
}

/// adr/0063: what the storage stack writes and deletes reaches a configured
/// replica through the outbox, and a replica taken out of the configuration
/// is owed nothing more.
#[tokio::test]
async fn writes_reach_a_replica_through_the_outbox() {
    use falcon_core::StorageBackendConfig;
    use falcon_storage::{ContentType, StorageKey};

    let dir = tempfile::tempdir().unwrap();
    let mut config = testkit::ConfigBuilder::in_memory()
        .storage_filesystem(dir.path().join("segments"))
        .build();
    let replica = dir.path().join("replica");
    config.storage.replicas = vec![StorageBackendConfig::Filesystem {
        root: replica.clone(),
    }];
    let target = format!("fs:{}", replica.display());
    let repos = Repositories::from_pool(Pool::connect_in_memory_for_tests().await.unwrap());
    let stack = super::wire_storage::build_storage(&config, &repos)
        .await
        .unwrap();
    let key = StorageKey::new("cameras/c/a.chunk").unwrap();
    let body = bytes::Bytes::from_static(b"footage");
    stack
        .storage
        .put(&key, body, ContentType::octet_stream())
        .await
        .unwrap();
    assert_eq!(repos.replication.status(&target).await.unwrap().copies, 1);

    let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(16));
    let shutdown = GracefulShutdown::new();
    let handles = super::wire_storage::spawn_replicators(
        stack.replicas,
        &stack.media,
        &repos,
        &bus,
        &falcon_core::WallClock::shared(),
        &shutdown,
    );
    assert_eq!(handles.len(), 1);
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while repos.replication.status(&target).await.unwrap().copies > 0 {
        assert!(tokio::time::Instant::now() < deadline, "never replicated");
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(replica.join("cameras/c/a.chunk").exists());
    shutdown.trigger();
    assert_eq!(
        falcon_core::await_with_timeout(handles, std::time::Duration::from_secs(10)).await,
        0
    );

    stack.storage.delete(&key).await.unwrap();
    assert_eq!(repos.replication.status(&target).await.unwrap().deletes, 1);
    config.storage.replicas.clear();
    super::wire_storage::build_storage(&config, &repos)
        .await
        .unwrap();
    assert_eq!(repos.replication.status(&target).await.unwrap().deletes, 0);
}

/// Issue #72: a server whose primary store belongs to another installation
/// starts, records to its fallback, writes nothing to the primary, and
/// reports the store on the bus until it is adopted.
#[tokio::test]
async fn a_foreign_primary_store_is_reported_and_left_alone() {
    use falcon_core::{EventPayload, HealthStatus, StorageBackendConfig};
    use falcon_record::RecordError;
    use falcon_storage::{ContentType, StorageKey, StoreStatus};
    use futures::StreamExt as _;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("segments");
    let mut config = testkit::ConfigBuilder::in_memory()
        .storage_filesystem(&root)
        .build();
    let build = |config: falcon_core::FalconConfig| async move {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let repos = Repositories::from_pool(pool);
        let stack = super::wire_storage::build_storage(&config, &repos).await;
        (stack.unwrap(), repos)
    };
    let key = StorageKey::new("cameras/c/a.chunk").unwrap();
    let body = bytes::Bytes::from_static(b"footage");
    let (theirs, _) = build(config.clone()).await;
    let octets = ContentType::octet_stream;
    theirs
        .storage
        .put(&key, body.clone(), octets())
        .await
        .unwrap();

    let (alone, repos) = build(config.clone()).await;
    let refused = alone.storage.put(&key, body.clone(), octets()).await;
    assert!(matches!(refused, Err(StorageError::StoreRefused { .. })));
    let refused = alone.storage.delete(&key).await;
    assert!(matches!(refused, Err(StorageError::StoreRefused { .. })));
    let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(16));
    let stores = alone.media.identities();
    let retention =
        super::wire_record::retention_sweeper(&config, &alone.storage, stores, &repos, &None, &bus);
    let refused =
        |e: &RecordError| matches!(e, RecordError::Storage(StorageError::StoreRefused { .. }));
    let swept = retention.sweep_once().await.unwrap_err();
    assert!(refused(&swept), "{swept}");
    let orphans = super::wire_record::orphan_sweeper(&config, &alone.storage, stores, &repos);
    let swept = orphans.sweep_once().await.unwrap_err();
    assert!(refused(&swept), "{swept}");

    config.storage.fallbacks = vec![StorageBackendConfig::Filesystem {
        root: dir.path().join("fallback"),
    }];
    let (ours, _) = build(config).await;
    let written = StorageKey::new("cameras/c/b.chunk").unwrap();
    ours.storage.put(&written, body, octets()).await.unwrap();
    assert!(!root.join("cameras/c/b.chunk").exists());
    assert!(dir.path().join("fallback/cameras/c/b.chunk").exists());
    assert!(root.join("cameras/c/a.chunk").exists());

    let mut events = bus.subscribe();
    let shutdown = GracefulShutdown::new();
    let stores = ours.media.identities();
    let monitor = super::wire_storage::spawn_store_monitor(stores, &bus, &shutdown).unwrap();
    let mut health = async || {
        let event = events.next().await.unwrap();
        let EventPayload::SystemHealth(health) = &event.payload else {
            panic!("a health event, got {event:?}");
        };
        assert_eq!(health.component, "storage:identity");
        health.status
    };
    assert_eq!(health().await, HealthStatus::Degraded);
    let primary = stores.iter().next().unwrap();
    assert!(matches!(primary.status(), StoreStatus::Refused(_)));

    primary.adopt().await.unwrap();
    // Only this step runs on the paused clock: a real database's thread
    // would let it jump ahead.
    tokio::time::pause();
    tokio::time::advance(std::time::Duration::from_secs(60)).await;
    tokio::time::resume();
    let recovered = tokio::time::timeout(std::time::Duration::from_secs(5), health()).await;
    assert_eq!(recovered.unwrap(), HealthStatus::Up);
    shutdown.trigger();
    await_with_timeout(vec![monitor], std::time::Duration::from_secs(5)).await;
}

/// How many chunks one eviction check wired from `config` deletes, of the
/// single one stored.
async fn chunks_evicted(config: &falcon_core::FalconConfig) -> usize {
    use falcon_db::{Chunk, ChunkState, ChunkTier};
    use jiff::Timestamp;

    let pool = Pool::connect_in_memory_for_tests().await.unwrap();
    let repos = Repositories::from_pool(pool);
    let camera = testkit::camera_row(falcon_core::CameraId::new(), "yard");
    repos.cameras.create(&camera).await.unwrap();
    let start = Timestamp::now();
    let recording = repos.recordings.start(camera.id, start).await.unwrap();
    let chunk = Chunk {
        storage_key: "cameras/c/a.chunk".into(),
        recording_id: recording.id,
        camera_id: camera.id,
        started_at: start,
        ended_at: start,
        size_bytes: 0,
        state: ChunkState::Open,
        motion: false,
        tier: ChunkTier::Pending,
    };
    repos.chunks.open(&chunk).await.unwrap();
    repos
        .chunks
        .seal(&chunk.storage_key, start, 100, false)
        .await
        .unwrap();

    let stack = super::wire_storage::build_storage(config, &repos)
        .await
        .unwrap();
    let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(16));
    let sweeper = super::wire_record::retention_sweeper(
        config,
        &stack.storage,
        stack.media.identities(),
        &repos,
        &super::wire_storage::disk_monitor(config),
        &bus,
    );
    sweeper.evict_if_pressured().await.unwrap()
}

/// Issue #74: eviction runs for a disk unless it is turned off, and for a
/// store quota whenever one is set; object storage without one keeps all.
#[tokio::test]
async fn eviction_follows_the_limits_configured() {
    for (disk, disk_evict_enabled, store_quota_bytes, evicted) in [
        (true, true, 0, 1),
        (true, false, 0, 0),
        (true, false, 1, 1),
        (false, true, 0, 0),
        (false, true, 1, 1),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut builder = testkit::ConfigBuilder::in_memory();
        if disk {
            builder = builder.storage_filesystem(dir.path().join("segments"));
        }
        let mut config = builder.build();
        // More than any disk has free.
        config.storage.disk_min_free_bytes = u64::MAX;
        config.storage.disk_evict_enabled = disk_evict_enabled;
        config.storage.store_quota_bytes = store_quota_bytes;

        assert_eq!(
            chunks_evicted(&config).await,
            evicted,
            "disk {disk}, evicting it {disk_evict_enabled}, quota {store_quota_bytes}"
        );
    }
}

/// Issue #74: a full fallback or replica disk takes no footage from the
/// primary, however little that frees there.
#[tokio::test]
#[cfg(target_os = "linux")]
async fn a_full_secondary_disk_evicts_nothing() {
    // `statvfs` reports no space on procfs, whatever is deleted.
    let full = falcon_core::StorageBackendConfig::Filesystem {
        root: "/proc".into(),
    };
    for primary_disk in [true, false] {
        for (fallbacks, replicas) in [(vec![full.clone()], vec![]), (vec![], vec![full.clone()])] {
            let dir = tempfile::tempdir().unwrap();
            let mut builder = testkit::ConfigBuilder::in_memory();
            if primary_disk {
                builder = builder.storage_filesystem(dir.path().join("segments"));
            }
            let mut config = builder.build();
            config.storage.disk_min_free_bytes = 1;
            config.storage.fallbacks = fallbacks;
            config.storage.replicas = replicas;
            assert_eq!(
                chunks_evicted(&config).await,
                0,
                "primary on a disk {primary_disk}, fallbacks {:?}, replicas {:?}",
                config.storage.fallbacks,
                config.storage.replicas
            );
        }
    }
}

/// Issue #36: the sweeper the server runs deletes stills too, not footage
/// alone.
#[tokio::test]
async fn the_servers_retention_deletes_an_expired_still() {
    use falcon_core::{RecordingSettings, StillId, StillKind, StillRow, StillStore as _};
    use falcon_storage::StorageKey;

    let infra = testkit::TestInfra::new().await.unwrap();
    let repos = &infra.repos;
    let camera_id = infra.insert_camera("front").await.unwrap();
    let keep_a_day = RecordingSettings {
        continuous_days: 1,
        event_days: 1,
        ..RecordingSettings::default()
    };
    repos
        .cameras
        .set_recording(camera_id, Some(keep_a_day))
        .await
        .unwrap();
    let stills = crate::stills::MediaStills::new(infra.media.clone(), repos.stills.clone());
    let store = async |hours: i64| {
        let id = StillId::new();
        let at = jiff::Timestamp::now() - jiff::SignedDuration::from_hours(hours);
        let still = StillRow {
            id,
            camera_id,
            kind: StillKind::Snapshot,
            review_item_id: None,
            label: None,
            started_at: at,
            ended_at: at,
            width: 4,
            height: 4,
            tiles: None,
            storage_key: StillRow::key(camera_id, id),
            size_bytes: 4,
        };
        let jpeg = bytes::Bytes::from_static(b"jpeg");
        stills.put(&still, jpeg).await.unwrap();
        still
    };
    let (expired, recent) = (store(48).await, store(1).await);

    let config = testkit::ConfigBuilder::in_memory().build();
    let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(16));
    let stores = infra.media.identities();
    let sweeper =
        super::wire_record::retention_sweeper(&config, &infra.storage, stores, repos, &None, &bus);
    let report = sweeper.sweep_once().await.unwrap();

    assert_eq!(report.stills, 1);
    for (still, kept) in [(&expired, false), (&recent, true)] {
        let row = repos.stills.get(still.id).await.unwrap();
        assert_eq!(row.is_some(), kept);
        let key = StorageKey::new(still.storage_key.clone()).unwrap();
        let object = infra.storage.head(&key).await.unwrap();
        assert_eq!(object.is_some(), kept);
    }
}

/// adr/0070: the wired sweeper judges what analysis wrote through its port,
/// so a row no footage was stored for does not stay for good. Nor does a
/// licence plate (adr/0080).
#[tokio::test]
async fn the_sweeper_deletes_activity_and_plates_without_footage() {
    use falcon_core::{ActivityBucketRow, CameraId, DetectionEventRow, DetectionSink, EventId};

    let config = testkit::ConfigBuilder::in_memory().build();
    let repos = Repositories::from_pool(Pool::connect_in_memory_for_tests().await.unwrap());
    let stack = super::wire_storage::build_storage(&config, &repos)
        .await
        .unwrap();
    let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(16));
    let started_at = jiff::Timestamp::now() - jiff::SignedDuration::from_hours(1);
    repos
        .record_activity(&ActivityBucketRow {
            camera_id: CameraId::new(),
            started_at,
            motion_area: 0.5,
            labels: Vec::new(),
        })
        .await
        .unwrap();
    repos
        .insert_detection(&DetectionEventRow {
            id: EventId::new(),
            camera_id: CameraId::new(),
            recording_id: None,
            segment_id: None,
            occurred_at: started_at,
            label: DetectionEventRow::LICENSE_PLATE.into(),
            confidence: 0.9,
            bbox: [0.0; 4],
            acknowledged_at: None,
            review_item_id: None,
            plate: Some("AB12CDE".into()),
        })
        .await
        .unwrap();
    let sweeper = super::wire_record::retention_sweeper(
        &config,
        &stack.storage,
        stack.media.identities(),
        &repos,
        &None,
        &bus,
    );
    let report = sweeper.sweep_once().await.unwrap();
    assert_eq!((report.activity, report.plates), (1, 1));
}
