//! Glass-to-glass latency of live view (adr/0066): from the moment a camera
//! draws a frame to the moment a browser shows it, through real RTSP, the
//! `falcon` binary and the ops UI's own player in headless Chromium.
//!
//! The camera films a clock: each frame is a barcode of the wall-clock
//! millisecond it was drawn at, encoded in real time. The browser reads the
//! barcode off the pixels it displays.
//!
//! It needs node and a browser, so it is ignored by default and run by
//! `mise run e2e:live`, which installs both.

#![cfg(unix)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use falcon_core::CameraId;
use openh264::OpenH264API;
use openh264::encoder::{Encoder, EncoderConfig, FrameRate};
use openh264::formats::YUVBuffer;
use serde::Deserialize;
use testkit::{AccessUnit, ConfigBuilder, RtspCamera, split_annex_b, synthetic_camera_config};
use tokio::sync::broadcast;

/// What the browser may lag the camera by, at the 95th percentile, for
/// low-latency HLS to be the default.
const P95_LIMIT_MS: f64 = 2_000.0;

const WIDTH: usize = 640;
const HEIGHT: usize = 368;
const FPS: u32 = 25;
/// Two seconds, what cameras ship with.
const GOP: u32 = 2 * FPS;

const USERNAME: &str = "viewer";
const PASSWORD: &str = "correct horse battery staple";

/// The low 32 bits of the wall clock's milliseconds as a barcode: 32 blocks
/// across, and the same inverted below.
fn clock_face(ms: u32) -> YUVBuffer {
    let mut yuv = vec![128u8; WIDTH * HEIGHT * 3 / 2];
    for (y, row) in yuv[..WIDTH * HEIGHT].chunks_mut(WIDTH).enumerate() {
        for (x, luma) in row.iter_mut().enumerate() {
            let bit = ms >> (31 - x * 32 / WIDTH) & 1 == 1;
            *luma = if bit == (y < HEIGHT / 2) { 235 } else { 16 };
        }
    }
    YUVBuffer::from_vec(yuv, WIDTH, HEIGHT)
}

/// Film the clock in real time until nobody can watch any more.
fn film(frames: &broadcast::Sender<Arc<AccessUnit>>) {
    let config = EncoderConfig::new()
        .skip_frames(false)
        .max_frame_rate(FrameRate::from_hz(FPS as f32));
    let mut encoder = Encoder::with_api_config(OpenH264API::from_source(), config).unwrap();
    let started = Instant::now();
    for i in 0u32.. {
        std::thread::sleep(
            (started + Duration::from_secs(1) * i / FPS).saturating_duration_since(Instant::now()),
        );
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let is_keyframe = i % GOP == 0;
        if is_keyframe {
            encoder.force_intra_frame();
        }
        let coded = encoder
            .encode(&clock_face(now.as_millis() as u32))
            .unwrap()
            .to_vec();
        let unit = AccessUnit {
            nals: split_annex_b(&coded),
            is_keyframe,
            rtp_time: i.wrapping_mul(90_000 / FPS),
        };
        // Watched by nobody between sessions.
        let _ = frames.send(Arc::new(unit));
    }
}

/// A camera filming the clock.
async fn clock_camera() -> RtspCamera {
    let (frames, mut first) = broadcast::channel(64);
    let filming = frames.clone();
    std::thread::spawn(move || film(&filming));
    let unit = first.recv().await.unwrap();
    let nal = |kind: u8| unit.nals.iter().find(|nal| nal[0] & 0x1f == kind).unwrap();
    RtspCamera::start(nal(7), nal(8), frames).await
}

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// What the page reports, as `e2e/live-latency.mjs` names it.
#[derive(Debug, Deserialize)]
struct Measured {
    first_frame_ms: f64,
    frames: u32,
    unreadable: u32,
    stalls: u32,
    p50_ms: f64,
    p95_ms: f64,
    max_ms: f64,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs node and a browser: mise run e2e:live"]
async fn live_view_lags_the_camera_by_at_most_two_seconds() {
    let (main, sub) = (clock_camera().await, clock_camera().await);
    let tmp = tempfile::tempdir().unwrap();
    let config = tmp.path().join("falcon.toml");
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .unwrap()
        .port();
    let origin = format!("http://127.0.0.1:{port}");
    let mut built = ConfigBuilder::in_memory()
        .bind(format!("127.0.0.1:{port}"))
        .public_origin(origin.parse().unwrap())
        .storage_filesystem(tmp.path().join("footage"))
        .database_url(format!(
            "sqlite://{}?mode=rwc",
            tmp.path().join("falcon.db").display()
        ))
        .build();
    built.auth.enabled = true;
    std::fs::write(&config, toml::to_string(&built).unwrap()).unwrap();

    let mut camera = synthetic_camera_config(CameraId::new());
    camera.url = main.url().parse().unwrap();
    camera.substream_url = Some(sub.url().parse().unwrap());
    camera.detection_enabled = false;
    // What a camera nobody configured is served with.
    let defaults = falcon_core::CameraSettings::default();
    camera.llhls = defaults.llhls;
    camera.part_duration_seconds = defaults.part_duration_seconds;
    let import = testkit::write_import(tmp.path().join("cameras.toml"), &[camera.clone()], None);

    let falcon = |args: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_falcon"));
        command
            .args(["--config", config.to_str().unwrap()])
            .args(args)
            .env("LIVE_LATENCY_PASSWORD", PASSWORD);
        command
    };
    for args in [
        &["config", "import", import.to_str().unwrap()][..],
        &[
            "admin",
            "create",
            USERNAME,
            "--role",
            "viewer",
            "--all-cameras",
            "--password-env",
            "LIVE_LATENCY_PASSWORD",
        ],
    ] {
        let done = falcon(args).output().unwrap();
        let stderr = String::from_utf8_lossy(&done.stderr);
        assert!(done.status.success(), "falcon {args:?}: {stderr}");
    }
    let log = std::fs::File::create(tmp.path().join("falcon.log")).unwrap();
    let _server = Server(
        falcon(&["serve"])
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    while reqwest::get(format!("{origin}/livez")).await.is_err() {
        assert!(Instant::now() < deadline, "the server did not start");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    for stream in ["sub", "main"] {
        let played = tokio::process::Command::new("node")
            .arg("e2e/live-latency.mjs")
            .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/ui"))
            .envs([
                ("ORIGIN", origin.as_str()),
                ("USERNAME", USERNAME),
                ("PASSWORD", PASSWORD),
                ("CAMERA", &camera.id.to_string()),
                ("STREAM", stream),
                ("SETTLE_MS", "5000"),
                ("MEASURE_MS", "20000"),
            ])
            .stderr(Stdio::inherit())
            .output()
            .await
            .unwrap();
        let log = || std::fs::read_to_string(tmp.path().join("falcon.log")).unwrap();
        assert!(played.status.success(), "the player failed:\n{}", log());
        let measured: Measured = serde_json::from_slice(&played.stdout).unwrap();
        println!(
            "{stream}: {} ms p50, {} ms p95, {} ms max over {} frames, {} stalls; first frame \
             after {} ms",
            measured.p50_ms,
            measured.p95_ms,
            measured.max_ms,
            measured.frames,
            measured.stalls,
            measured.first_frame_ms
        );
        assert!(
            measured.frames > 200,
            "{stream} hardly played: {measured:?}"
        );
        assert!(measured.unreadable * 100 < measured.frames, "{measured:?}");
        assert!(measured.p95_ms <= P95_LIMIT_MS, "{stream}: {measured:?}");
    }
}
