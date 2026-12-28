//! Drift guards: the shipped bootstrap example AND a fully-live fixture
//! must always pass `falcon config-validate`, and the shipped camera import
//! example AND a fully-live import fixture must always parse as a
//! `falcon config import` file (adr/0046).
//!
//! The example is the config the compose stack mounts verbatim, so a key that
//! drifts from `FalconConfig` (or a cross-field combination the validator
//! rejects) breaks the documented deployment. `deny_unknown_fields` makes any
//! stray key fail here rather than in an operator's boot log.
//!
//! The example alone is NOT enough as a drift guard, though: it ships with
//! the whole camera block, `onvif_url`, and the zones commented out for
//! operator ergonomics, so parsing it proves nothing about `CameraConfig`
//! or `ZoneConfig` drift. The second test parses an embedded fixture with
//! **every section live** — a camera with zones, credentials, and
//! `onvif_url`, `[ingest]`,
//! storage fallbacks/replicas, and every documented optional key — so a
//! renamed or removed field in any of those structs fails here.

#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::Path;
use std::process::Command;

fn assert_config_validates(config_path: &Path) {
    let output = Command::new(env!("CARGO_BIN_EXE_falcon"))
        .args(["--config", config_path.to_str().unwrap(), "config-validate"])
        // Encryption uses the env key vault; the validator requires the
        // variable to be non-empty at validation time.
        .env("FALCON_MASTER_KEY", "drift-guard-placeholder")
        .output()
        .expect("run falcon config-validate");

    assert!(
        output.status.success(),
        "config-validate failed for {}:\nstdout: {}\nstderr: {}",
        config_path.display(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

#[test]
fn example_config_passes_config_validate() {
    let example = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root")
        .join("deploy/falcon.example.toml");
    assert!(example.exists(), "missing {}", example.display());
    assert_config_validates(&example);
}

/// Every optional surface the example keeps commented out, live at once.
/// Field-for-field the documented configuration surface: if a struct field
/// is renamed or removed, `deny_unknown_fields` fails this fixture.
const LIVE_FIXTURE: &str = r#"
[server]
bind = "0.0.0.0:3000"
ops_bind = "0.0.0.0:9464"
public_origin = "http://localhost:3000"
cors_allow_origins = ["http://localhost:5173"]
enable_ui = true
trusted_proxies = ["10.0.0.0/8", "192.0.2.1"]

[observability]
log_filter = "info,falcon=debug"
log_json = true
otlp_endpoint = "http://otel-collector:4317"
service_name = "falcon"
trace_sample_ratio = 0.5

[database]
url = "sqlite://data/falcon.sqlite?mode=rwc"
max_connections = 16
auto_migrate = true
wal_autocheckpoint_pages = 1000
journal_size_limit_bytes = 67108864
checkpoint_on_shutdown = true

[cluster]
replicas = 1
lease_ttl = "15s"
advertise_host = "10.0.0.5"

[storage]
fallback_budget = "10s"
disk_min_free_bytes = 1073741824
fsync_on_write = false
orphan_sweep_enabled = true
orphan_grace = "1h"
orphan_sweep_interval = "6h"
orphan_max_delete_per_sweep = 100
disk_evict_enabled = true
evict_horizon = "1h"
disk_evict_hysteresis_bytes = 536870912
store_quota_bytes = 0

[storage.primary]
kind = "filesystem"
root = "data/segments"

[[storage.fallbacks]]
kind = "memory"

[[storage.replicas]]
kind = "s3"
bucket = "falcon-replica"
region = "us-east-1"
prefix = "site-a/"
endpoint = "http://minio:9000"
access_key_id = "falcon"
secret_key_env = "FALCON_REPLICA_SECRET"

[storage.snapshots]
enabled = true
interval = "1h"
keep = 24

[storage.encryption]
enabled = true

[storage.encryption.key_vault]
source = "env"
var = "FALCON_MASTER_KEY"

[auth]
enabled = true
session_ttl = "720h"
login_max_failures = 5
login_window = "15m"
local_accounts = false
issuer = "https://auth.example.com/realms/falcon"
client_id = "falcon"
oidc_session_ttl = "24h"
audience = "falcon-api"
roles_claim = "roles"
jwks_cache_ttl = "10m"
clock_skew = "30s"

[auth.client_key]
source = "file"
path = "/secrets/oidc-key"
"#;

/// Every section `falcon config import` reads, live at once: the runtime
/// settings and a camera with zones, credentials and `onvif_url`.
const IMPORT_FIXTURE: &str = r#"
[ingest]
connect_timeout = "10s"
read_timeout = "30s"
max_consecutive_invalid_frames = 30

[detection]
enabled = true
analysis_fps = 5.0
analysis_lag_threshold = "1s"
analysis_fps_floor = 1.0
model_path = "models/yolo11n-320-int8.onnx"
input_size = 320
execution_provider = "auto"
openvino_device = "AUTO"
inference_threads = 0
max_batch = 4
max_regions_per_frame = 3
motion_frame_height = 100
motion_contrast_normalization = true
motion_calibration = "1s"
motion_lightswitch_fraction = 0.6
motion_static_time = "10s"
motion_min_frames = 2
model_sha256 = "0000000000000000000000000000000000000000000000000000000000000000"
confidence_threshold = 0.45
event_debounce = "10s"
decode_failure_threshold = 10
write_retry_capacity = 512
write_retry_max_age = "5m"

[face]
enabled = true
detector_model_path = "models/retinaface.onnx"
detector_model_sha256 = "0000000000000000000000000000000000000000000000000000000000000000"
embedder_model_path = "models/arcface.onnx"
embedder_model_sha256 = "0000000000000000000000000000000000000000000000000000000000000000"
match_threshold = 0.55
match_margin = 0.1
unknown_threshold = 0.3
match_frames = 3
min_face_size = 40
min_sharpness = 30.0
recognition_confidence = 0.65
memory_enabled = true
memory_retention = "7d"
memory_max_faces = 500
detector_confidence = 0.7

[plates]
enabled = true
detector_model_path = "models/plate-detector.onnx"
detector_model_sha256 = "0000000000000000000000000000000000000000000000000000000000000000"
reader_model_path = "models/plate-reader.onnx"
reader_model_sha256 = "0000000000000000000000000000000000000000000000000000000000000000"
min_confidence = 0.9
match_frames = 3

[search]
enabled = true
image_model_path = "models/clip-image.onnx"
image_model_sha256 = "0000000000000000000000000000000000000000000000000000000000000000"
text_model_path = "models/clip-text.onnx"
text_model_sha256 = "0000000000000000000000000000000000000000000000000000000000000000"
vocabulary_path = "models/clip-vocabulary.txt"
vocabulary_sha256 = "0000000000000000000000000000000000000000000000000000000000000000"

[descriptions]
enabled = true
vision_model_path = "models/smolvlm-vision.onnx"
vision_model_sha256 = "0000000000000000000000000000000000000000000000000000000000000000"
embeddings_model_path = "models/smolvlm-embeddings.onnx"
embeddings_model_sha256 = "0000000000000000000000000000000000000000000000000000000000000000"
decoder_model_path = "models/smolvlm-decoder.onnx"
decoder_model_sha256 = "0000000000000000000000000000000000000000000000000000000000000000"
vocabulary_path = "models/smolvlm-vocabulary.json"
vocabulary_sha256 = "0000000000000000000000000000000000000000000000000000000000000000"

[audio]
enabled = true
model_path = "models/yamnet.onnx"
model_sha256 = "0000000000000000000000000000000000000000000000000000000000000000"
confidence_threshold = 0.6
max_batch = 9
event_debounce = "30s"
trigger_recording = true
trigger_classes = ["sharp_sound", "alarm", "glass_break"]
trigger_cooldown = "30s"

[cameras.front_door]
id = "0192f7b8-7c80-7000-8000-000000000001"
name = "Front door"
url = "rtsp://cam.lan:8554/stream"
substream_url = "rtsp://cam.lan:8554/substream"
username = "viewer"
password_env = "FALCON_CAM_FRONT_PASSWORD"
onvif_url = "http://cam.lan/onvif/device_service"
onvif_events = true
motion_source = "both"
onvif_motion_hold_seconds = 5.0
onvif_max_alarm_seconds = 300.0
transport = "udp"
segment_duration_seconds = 2.0
llhls = true
part_duration_seconds = 0.5
motion_sensitivity = 0.02
motion_luma_threshold = 12
motion_cooldown_seconds = 10.0
detection_enabled = true
face_enabled = true
talkback_enabled = true

[cameras.front_door.recording]
mode = "motion"
continuous_days = 14
event_days = 60
quota_bytes = 536870912000
pre_roll_seconds = 10
post_roll_seconds = 10

[cameras.front_door.recording.schedule]
utc_offset = "-05:00"

[[cameras.front_door.recording.schedule.windows]]
days = ["monday", "tuesday", "wednesday", "thursday", "friday"]
start = "08:00"
end = "18:00"
mode = "continuous"

[[cameras.front_door.zones]]
name = "porch"
polygon = [[0.05, 0.55], [0.95, 0.55], [0.95, 0.98], [0.05, 0.98]]
sensitivity = 0.015

[[cameras.front_door.zones]]
name = "driveway"
polygon = [[0.1, 0.1], [0.9, 0.1], [0.9, 0.9], [0.1, 0.9]]
"#;

#[test]
fn fully_live_fixture_passes_config_validate() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("falcon-live.toml");
    std::fs::write(&path, LIVE_FIXTURE).unwrap();
    assert_config_validates(&path);
}

/// The live fixture with an S3 `[storage.primary]` (issue #101): HA
/// deployments need it, and a tagged-enum backend from the file must replace
/// the default filesystem primary wholesale rather than inherit its `root`.
#[test]
fn s3_primary_fixture_passes_config_validate() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("falcon-s3-primary.toml");
    let s3 = LIVE_FIXTURE.replace(
        "[storage.primary]\nkind = \"filesystem\"\nroot = \"data/segments\"\n",
        "[storage.primary]\nkind = \"s3\"\nbucket = \"falcon\"\nregion = \"us-east-1\"\n\
         endpoint = \"http://minio:9000\"\naccess_key_id = \"falcon\"\n\
         secret_key_env = \"FALCON_S3_SECRET\"\n",
    );
    assert_ne!(s3, LIVE_FIXTURE, "the fixture must contain the primary");
    std::fs::write(&path, s3).unwrap();
    assert_config_validates(&path);
}

/// The shipped import example parses and passes every camera rule.
#[test]
fn example_import_parses() {
    let example = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root")
        .join("deploy/cameras.example.toml");
    falcon_core::ConfigImport::load(&example)
        .unwrap_or_else(|e| panic!("{}: {e}", example.display()));
}

#[test]
fn fully_live_import_fixture_parses() {
    let import = falcon_core::ConfigImport::from_toml_str(IMPORT_FIXTURE).unwrap();
    assert!(import.has_settings());
    assert_eq!(import.cameras["front_door"].zones.len(), 2);
}

/// Negative control: the guard only means something if a stray key in a
/// deep section actually fails: a typoed camera key must be refused by
/// `deny_unknown_fields`, not silently ignored.
#[test]
fn unknown_camera_key_fails_the_import() {
    let bad = IMPORT_FIXTURE.replace("motion_cooldown_seconds", "motion_cooldwn_seconds");
    assert_ne!(bad, IMPORT_FIXTURE, "the fixture must contain the key");
    assert!(falcon_core::ConfigImport::from_toml_str(&bad).is_err());
}

/// An old single-file configuration fails `config-validate` naming the
/// import, and imports as it is.
#[test]
fn a_legacy_single_file_points_at_the_import() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("falcon-legacy.toml");
    let legacy = format!("{LIVE_FIXTURE}\n{IMPORT_FIXTURE}");
    std::fs::write(&path, &legacy).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_falcon"))
        .args(["--config", path.to_str().unwrap(), "config-validate"])
        .env("FALCON_MASTER_KEY", "drift-guard-placeholder")
        .output()
        .expect("run falcon config-validate");
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("falcon config import"), "{stderr}");
    falcon_core::ConfigImport::from_toml_str(&legacy).unwrap();
}
