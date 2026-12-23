//! `cpu-budget`: the release gate of adr/0011-cpu-only-analysis.pkl.
//!
//! Eight cameras, each a looped 1080p main stream plus a 640x360 substream
//! served by mediamtx, recorded and analysed by a falcon pinned to four
//! cores with `taskset`. After a warm-up the scenario measures a window and
//! fails unless recording has no gaps, analysis lag p95 is under 2 s, the
//! process uses at most 70% of its four cores, the record path drops no
//! keyframe and no frame, and no camera's analysis rate is lowered
//! (adr/0062): shedding spends less CPU and answers sooner, so a build that
//! cannot sustain the configured rate would otherwise pass.
//!
//! `--cpu-quota PERCENT` additionally caps falcon with a cgroup CPU quota
//! (`systemd-run --user --scope -p CPUQuota=`), to emulate cores slower
//! than the host's; the CPU budget is then a share of the quota.
//!
//! Needs `ffmpeg`, `mediamtx` and `taskset` on `PATH` (and `systemd-run`
//! with a quota), and a YOLO ONNX model in `FALCON_BENCH_YOLO_MODEL`.
//! Missing any of them fails the scenario: a gate that skips proves nothing.

use std::collections::HashMap;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::json;

use super::{Args, Server, YOLO_MODEL_ENV, free_port, metric_sum, resolve_yolo_model};

/// Cameras in the budget, each with a main stream and a substream.
pub(crate) const CAMERAS: usize = 8;
/// The cores falcon is pinned to.
pub(crate) const PINNED_CPUS: &str = "0-3";
const PINNED_CORES: f64 = 4.0;
/// Budgets (adr/0011).
pub(crate) const MAX_CPU_FRACTION: f64 = 0.70;
pub(crate) const MAX_LAG_P95_SECONDS: f64 = 2.0;
/// A hole between consecutive segments longer than this is a gap.
pub(crate) const GAP_TOLERANCE_SECONDS: f64 = 0.5;
/// Clip length; long enough that loop points are rare in a window.
const CLIP_SECONDS: u32 = 60;
const CLIP_FPS: u32 = 15;
/// Frames between keyframes: one GOP is 2 s.
const CLIP_GOP_FRAMES: u32 = CLIP_FPS * 2;
pub(crate) const GOP_SECONDS: f64 = CLIP_GOP_FRAMES as f64 / CLIP_FPS as f64;
/// The cameras' segment target, three quarters of a GOP: a segment closes
/// at the first keyframe past it, so each keyframe starts one.
const SEGMENT_TARGET_SECONDS: f32 = 1.5;
/// Analysis and recording settle before the window opens.
const WARMUP: Duration = Duration::from_secs(15);
/// How often the window reads the shed steps. A lowered rate takes five
/// windows of 3 s to rise again (adr/0062), so none goes unseen.
const SHED_POLL: Duration = Duration::from_secs(5);
const SHED_STEPS: &str = "falcon_vision_analysis_shed_steps";

/// One recorded segment: its start and length.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Span {
    pub(crate) start: jiff::Timestamp,
    pub(crate) seconds: f64,
}

/// Holes longer than `tolerance` between consecutive spans, in seconds.
pub(crate) fn gaps(spans: &mut [Span], tolerance: f64) -> Vec<f64> {
    spans.sort_by_key(|s| s.start);
    spans
        .windows(2)
        .filter_map(|w| {
            let [a, b] = w else { return None };
            let end = a.start.as_millisecond() as f64 / 1000.0 + a.seconds;
            let hole = b.start.as_millisecond() as f64 / 1000.0 - end;
            (hole > tolerance).then_some(hole)
        })
        .collect()
}

/// Keyframes the recorder never received, from its segments. A segment
/// closes at the first keyframe past a target shorter than one GOP, so
/// each keyframe starts a segment and one spanning `n` GOPs is missing
/// `n - 1`.
pub(crate) fn missing_keyframes(spans: &[Span], gop_seconds: f64) -> usize {
    spans
        .iter()
        .map(|s| {
            // A quarter GOP of slack for timestamp jitter.
            let gops = (s.seconds / gop_seconds + 0.25).floor() as usize;
            gops.saturating_sub(1)
        })
        .sum()
}

/// The CPU falcon may use, in cores: the pinned cores, or less under a
/// cgroup quota of `quota_percent` of one core.
pub(crate) fn capacity_cores(quota_percent: Option<u32>) -> f64 {
    quota_percent.map_or(PINNED_CORES, |q| (f64::from(q) / 100.0).min(PINNED_CORES))
}

/// The command falcon runs under: pinned with `taskset`, inside a
/// transient systemd scope with a CPU quota when one is set. Both exec in
/// place, so the spawned PID is falcon's own and its `/proc` CPU counters
/// are falcon's.
pub(crate) fn pinned_command(cpus: &str, quota_percent: Option<u32>) -> Vec<String> {
    let mut argv = Vec::new();
    if let Some(q) = quota_percent {
        argv.extend(["systemd-run", "--user", "--scope", "--quiet", "-p"].map(String::from));
        argv.push(format!("CPUQuota={q}%"));
    }
    argv.extend(["taskset".to_string(), "-c".to_string(), cpus.to_string()]);
    argv
}

/// The `quantile` of a summary `family`, taking the largest across label
/// sets. `None` before any observation.
pub(crate) fn summary_quantile(exposition: &str, family: &str, quantile: &str) -> Option<f64> {
    let needle = format!("quantile=\"{quantile}\"");
    exposition
        .lines()
        .filter(|l| l.starts_with(&format!("{family}{{")) && l.contains(&needle))
        .filter_map(|l| l.rsplit(' ').next()?.parse::<f64>().ok())
        .filter(|v| v.is_finite())
        .reduce(f64::max)
}

/// The largest value of a gauge `family` across label sets. `None` when no
/// series of it exists, so a renamed gauge cannot read as 0.
pub(crate) fn gauge_max(exposition: &str, family: &str) -> Option<f64> {
    exposition
        .lines()
        .filter(|l| l.starts_with(&format!("{family}{{")))
        .filter_map(|l| l.rsplit(' ').next()?.parse::<f64>().ok())
        .reduce(f64::max)
}

/// What the window measured.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Measured {
    pub(crate) cpu_fraction: f64,
    pub(crate) lag_p95_seconds: Option<f64>,
    pub(crate) gaps: usize,
    pub(crate) cameras_recording: usize,
    /// Keyframes that never started a segment ([`missing_keyframes`]).
    pub(crate) keyframes_missing: usize,
    /// Frames the record path counted and discarded: skipped by a motion
    /// gate, or malformed at ingest.
    pub(crate) frames_dropped: f64,
    pub(crate) frames_analysed: f64,
    /// The most steps any camera's analysis rate was lowered by (adr/0062);
    /// `None` when it was not reported.
    pub(crate) shed_steps: Option<f64>,
}

/// Every budget the measurement breaks; empty when it passes.
pub(crate) fn violations(m: &Measured) -> Vec<String> {
    let mut out = Vec::new();
    if m.cpu_fraction > MAX_CPU_FRACTION {
        out.push(format!(
            "CPU {:.1}% of the pinned capacity exceeds {:.0}%",
            m.cpu_fraction * 100.0,
            MAX_CPU_FRACTION * 100.0
        ));
    }
    match m.lag_p95_seconds {
        Some(lag) if lag < MAX_LAG_P95_SECONDS => {}
        Some(lag) => out.push(format!(
            "analysis lag p95 {lag:.2}s is not under {MAX_LAG_P95_SECONDS}s"
        )),
        None => out.push("no analysis lag was observed: nothing was analysed".into()),
    }
    if m.frames_analysed <= 0.0 {
        out.push("no frame was analysed".into());
    }
    match m.shed_steps {
        Some(steps) if steps <= 0.0 => {}
        Some(steps) => out.push(format!(
            "a camera's analysis rate was lowered {steps:.0} steps below the configured one"
        )),
        None => out.push("no analysis shed steps were reported".into()),
    }
    if m.gaps > 0 {
        out.push(format!("{} recording gaps", m.gaps));
    }
    if m.cameras_recording < CAMERAS {
        out.push(format!(
            "only {} of {CAMERAS} cameras recorded in the window",
            m.cameras_recording
        ));
    }
    if m.keyframes_missing > 0 {
        out.push(format!(
            "{} keyframes never reached the recorder",
            m.keyframes_missing
        ));
    }
    if m.frames_dropped > 0.0 {
        out.push(format!(
            "{} frames dropped on the record path",
            m.frames_dropped
        ));
    }
    out
}

/// Kills its children on drop, so a failed run leaves no publishers behind.
struct Fleet(Vec<Child>);

impl Drop for Fleet {
    fn drop(&mut self) {
        for child in &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn require(tool: &str) -> Result<(), String> {
    Command::new(tool)
        .arg(if tool == "mediamtx" { "--help" } else { "-V" })
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|_| ())
        .map_err(|e| format!("`{tool}` is required on PATH: {e}"))
}

/// A static scene with one moving box, so motion regions stay small, the
/// way a real yard looks.
fn encode_clip(path: &Path, width: u32, height: u32) -> Result<(), String> {
    let (bw, bh) = (width / 10, height / 3);
    let graph = format!(
        "color=c=0x406040:s={width}x{height}:r={CLIP_FPS}[bg];\
         color=c=white:s={bw}x{bh}:r={CLIP_FPS}[box];\
         [bg][box]overlay=x='mod(t*{speed},{range})':y={y}:shortest=1",
        speed = width / 8,
        range = width - bw,
        y = height / 3,
    );
    let status = Command::new("ffmpeg")
        .args(["-y", "-loglevel", "error", "-filter_complex", &graph])
        .args(["-t", &CLIP_SECONDS.to_string()])
        .args(["-c:v", "libx264", "-preset", "veryfast", "-bf", "0"])
        .args(["-g", &CLIP_GOP_FRAMES.to_string(), "-pix_fmt", "yuv420p"])
        .arg(path)
        .status()
        .map_err(|e| format!("ffmpeg: {e}"))?;
    status
        .success()
        .then_some(())
        .ok_or_else(|| format!("ffmpeg failed to encode {}", path.display()))
}

fn start_mediamtx(dir: &Path, port: u16) -> Result<Child, String> {
    let config = dir.join("mediamtx.yml");
    std::fs::write(
        &config,
        format!(
            "logLevel: error\nrtspAddress: 127.0.0.1:{port}\nrtspTransports: [tcp]\n\
             rtmp: no\nhls: no\nwebrtc: no\nsrt: no\nmoq: no\napi: no\n\
             paths:\n  all_others:\n"
        ),
    )
    .map_err(|e| format!("write mediamtx.yml: {e}"))?;
    let log = std::fs::File::create(dir.join("mediamtx.log"))
        .map_err(|e| format!("create mediamtx.log: {e}"))?;
    Command::new("mediamtx")
        .arg(&config)
        .stdout(Stdio::null())
        .stderr(log)
        .spawn()
        .map_err(|e| format!("start mediamtx: {e}"))
}

fn publish(clip: &Path, url: &str) -> Result<Child, String> {
    Command::new("ffmpeg")
        .args(["-loglevel", "error", "-re", "-stream_loop", "-1", "-i"])
        .arg(clip)
        .args(["-c", "copy", "-f", "rtsp", "-rtsp_transport", "tcp", url])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("start publisher {url}: {e}"))
}

async fn segment_spans(
    db: &Path,
    since: jiff::Timestamp,
) -> Result<HashMap<String, Vec<Span>>, String> {
    let mut conn = super::sqlite_connect(db)
        .await
        .map_err(|e| format!("open database: {e}"))?;
    let rows: Vec<(String, String, f64)> =
        sqlx::query_as("SELECT camera_id, started_at, duration_seconds FROM segments")
            .fetch_all(&mut conn)
            .await
            .map_err(|e| format!("read segments: {e}"))?;
    let mut by_camera: HashMap<String, Vec<Span>> = HashMap::new();
    for (camera, started, seconds) in rows {
        let start: jiff::Timestamp = started
            .parse()
            .map_err(|e| format!("segment start `{started}`: {e}"))?;
        if start >= since {
            by_camera
                .entry(camera)
                .or_default()
                .push(Span { start, seconds });
        }
    }
    Ok(by_camera)
}

/// Run the scenario. `Err` is a setup failure; a run that breaks a budget
/// is `Ok` with `"pass": false`.
pub(crate) async fn run(args: &Args, data_dir: &Path) -> Result<serde_json::Value, String> {
    let model = resolve_yolo_model(std::env::var_os(YOLO_MODEL_ENV))?;
    for tool in ["ffmpeg", "mediamtx", "taskset"] {
        require(tool)?;
    }
    if args.cpu_quota.is_some() {
        require("systemd-run")?;
    }
    let pinned = pinned_command(PINNED_CPUS, args.cpu_quota);
    let dir = data_dir.join("cpu-budget");
    std::fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    let main_clip = dir.join("main-1080p.mp4");
    let sub_clip = dir.join("sub-360p.mp4");
    encode_clip(&main_clip, 1920, 1080)?;
    encode_clip(&sub_clip, 640, 360)?;

    let port = free_port();
    let mut fleet = Fleet(vec![start_mediamtx(&dir, port)?]);
    tokio::time::sleep(Duration::from_secs(1)).await;
    let mut cameras = Vec::new();
    for i in 0..CAMERAS {
        let main = format!("rtsp://127.0.0.1:{port}/cam{i}");
        let sub = format!("rtsp://127.0.0.1:{port}/cam{i}_sub");
        fleet.0.push(publish(&main_clip, &main)?);
        fleet.0.push(publish(&sub_clip, &sub)?);
        let mut cam = testkit::synthetic_camera_config(falcon_core::CameraId::new());
        cam.url = url::Url::parse(&main).map_err(|e| e.to_string())?;
        cam.substream_url = Some(url::Url::parse(&sub).map_err(|e| e.to_string())?);
        cam.detection_enabled = true;
        cam.face_enabled = false;
        // Under one GOP, so every keyframe the recorder receives cuts a
        // segment whatever the timestamp jitter ([`missing_keyframes`]).
        cam.segment_duration_seconds = SEGMENT_TARGET_SECONDS;
        cameras.push(cam);
    }
    tokio::time::sleep(Duration::from_secs(2)).await;
    // A fixture that died in setup would read as a falcon failure.
    if let Some(i) = fleet
        .0
        .iter_mut()
        .position(|c| !matches!(c.try_wait(), Ok(None)))
    {
        return Err(format!(
            "{} exited during setup (see {})",
            if i == 0 {
                "mediamtx"
            } else {
                "an ffmpeg publisher"
            },
            dir.join("mediamtx.log").display()
        ));
    }

    let mut server = Server::launch(args, &dir, cameras, Some(&model), Some(pinned.as_slice()));
    server.wait_ready().await;
    tokio::time::sleep(WARMUP).await;
    let capacity = capacity_cores(args.cpu_quota);
    eprintln!(
        "cpu-budget: {CAMERAS} cameras (1080p + 360p substream) pinned to cpus {PINNED_CPUS} \
         ({capacity} cores of capacity), measuring {}s…",
        args.duration
    );

    let since = jiff::Timestamp::now();
    let before = server.scrape_metrics().await;
    let cpu_start = server.cpu_ticks();
    let wall = Instant::now();
    let mut shed_steps = gauge_max(&before, SHED_STEPS);
    let window = Duration::from_secs(args.duration);
    while let Some(left) = window.checked_sub(wall.elapsed()).filter(|d| !d.is_zero()) {
        tokio::time::sleep(left.min(SHED_POLL)).await;
        let steps = gauge_max(&server.scrape_metrics().await, SHED_STEPS);
        shed_steps = shed_steps.into_iter().chain(steps).reduce(f64::max);
    }
    let elapsed = wall.elapsed().as_secs_f64();
    let cpu_ticks = server.cpu_ticks().saturating_sub(cpu_start);
    let after = server.scrape_metrics().await;
    let peak_rss = server.peak_rss_bytes();
    server.sigterm();
    server.wait_exit();
    drop(fleet);

    let delta = |family: &str| metric_sum(&after, family) - metric_sum(&before, family);
    let mut spans = segment_spans(&dir.join("falcon.sqlite"), since).await?;
    let gap_list: Vec<f64> = spans
        .values_mut()
        .flat_map(|s| gaps(s, GAP_TOLERANCE_SECONDS))
        .collect();
    // Linux USER_HZ is 100 ticks a second.
    let cpu_seconds = cpu_ticks as f64 / 100.0;
    let measured = Measured {
        cpu_fraction: cpu_seconds / elapsed / capacity,
        lag_p95_seconds: summary_quantile(&after, "falcon_vision_analysis_lag_seconds", "0.95"),
        gaps: gap_list.len(),
        cameras_recording: spans.values().filter(|s| !s.is_empty()).count(),
        keyframes_missing: spans
            .values()
            .map(|s| missing_keyframes(s, GOP_SECONDS))
            .sum(),
        // The recorder drops no frame on a gate verdict (adr/0044): only
        // invalid frames are dropped on the record path.
        frames_dropped: delta("falcon_ingest_invalid_frames_total"),
        frames_analysed: delta("falcon_vision_frames_analysed_total"),
        shed_steps,
    };
    let failures = violations(&measured);
    let report = json!({
        "pass": failures.is_empty(),
        "failures": failures,
        "model_path": model.display().to_string(),
        "cameras": CAMERAS,
        "pinned_cpus": PINNED_CPUS,
        "cpu_quota_percent": args.cpu_quota,
        "capacity_cores": capacity,
        "elapsed_seconds": elapsed,
        "cpu_percent_of_pinned": measured.cpu_fraction * 100.0,
        "analysis_lag_p95_seconds": measured.lag_p95_seconds,
        "analysis_lag_p99_seconds":
            summary_quantile(&after, "falcon_vision_analysis_lag_seconds", "0.99"),
        "recording_gaps": gap_list,
        "cameras_recording": measured.cameras_recording,
        "record_keyframes_missing": measured.keyframes_missing,
        "record_frames_dropped": measured.frames_dropped,
        // The analysis tee's ring, not the record path: informational.
        "analysis_keyframes_lagged": delta("falcon_keyframes_lagged_total"),
        "frames_analysed_per_second": measured.frames_analysed / elapsed,
        "analysis_shed_steps_max": measured.shed_steps,
        "frames_shed": delta("falcon_vision_frames_shed_total"),
        "access_units_dropped": delta("falcon_vision_access_units_dropped_total"),
        "regions_inferred": delta("falcon_vision_inference_regions_total"),
        "inference_p95_seconds":
            summary_quantile(&after, "falcon_vision_inference_seconds", "0.95"),
        "detection_events": delta("falcon_cv_detection_events_total"),
        "peak_rss_bytes": peak_rss,
    });
    eprintln!(
        "cpu-budget: {} — cpu {:.1}%, lag p95 {:?}s, {} gaps",
        if failures.is_empty() { "PASS" } else { "FAIL" },
        measured.cpu_fraction * 100.0,
        measured.lag_p95_seconds,
        measured.gaps
    );
    Ok(report)
}

#[cfg(test)]
mod tests;
