//! Rate shedding against the recording it must not touch (adr/0062).

#![allow(clippy::unwrap_used)]

use std::time::{Duration, Instant};

use bytes::Bytes;
use falcon_ingest::{CameraIngest as _, FrameStream, SyntheticCameraIngest};
use falcon_media::ConcatSegmentMuxer;
use falcon_record::{Recorder, RecorderConfig};
use jiff::Timestamp;

use super::units::unit_from_frame;
use super::*;
use falcon_media::{FrameKind, MediaFrame, VideoCodec};
use falcon_vision::AnalysisFeed;

/// A real 64x64 H.264 keyframe, parameter sets in-band.
const KEYFRAME: &[u8] =
    include_bytes!("../../../../falcon-vision/tests/fixtures/keyframe_64x64.h264");
const DELAY: Duration = Duration::from_secs(1);

/// Takes [`DELAY`] over every batch.
struct SlowDetector;

impl BatchDetector for SlowDetector {
    fn detect_batch(
        &self,
        crops: &[image::RgbImage],
    ) -> Result<Vec<Vec<falcon_vision::Detection>>, CvError> {
        std::thread::sleep(DELAY);
        Ok(vec![Vec::new(); crops.len()])
    }
    fn input_size(&self) -> u32 {
        64
    }
    fn name(&self) -> &'static str {
        "slow"
    }
}

#[tokio::test]
async fn the_settings_reach_the_analyzer() {
    let infra = testkit::TestInfra::new().await.unwrap();
    let mut rig = test_rig(Arc::new(SlowDetector), &infra);
    let cfg = testkit::synthetic_camera_config(CameraId::new());
    // The settings' defaults are the analyzer's own.
    assert_eq!(
        format!("{:?}", rig.analyzer_config(&cfg, None).shedding),
        format!("{:?}", SheddingConfig::default())
    );
    rig.detection.analysis_fps_floor = 2.5;
    rig.detection.analysis_lag_threshold = Duration::from_millis(700);
    let shedding = rig.analyzer_config(&cfg, None).shedding;
    assert!((shedding.min_fps - 2.5).abs() < f32::EPSILON);
    assert_eq!(shedding.lag_threshold, Duration::from_millis(700));
}

/// One stream feeds the recorder and, through the analysis feed, an
/// analyzer whose detector is far too slow. The analyzer sheds; the
/// recording holds the whole stream, end to end, and the stream never
/// waited for analysis.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_detector_leaves_no_gap_in_the_recording() {
    let infra = testkit::TestInfra::with_capacity(1024).await.unwrap();
    let camera = infra.insert_camera("busy").await.unwrap();
    let rig = test_rig(Arc::new(SlowDetector), &infra);
    let mut cfg = testkit::synthetic_camera_config(camera);
    cfg.onvif_url = Some(url::Url::parse("http://cam.lan/onvif/device_service").unwrap());
    cfg.onvif_events = true;
    cfg.motion_source = falcon_core::MotionSource::Onvif;
    // The device reports motion throughout, so every sampled frame is
    // inferred.
    let device = device_motion(&cfg).unwrap();
    device.record_at(true, Instant::now());
    let mut config = rig.analyzer_config(&cfg, Some(device));
    config.shedding.lag_threshold = Duration::from_millis(200);
    config.shedding.window = Duration::from_millis(500);

    let stats = falcon_core::CameraStats::new();
    let meter = stats.track(camera);
    let cancel = CancellationToken::new();
    let (mut feed, rx) = AnalysisFeed::channel(camera, ANALYSIS_FEED_CAPACITY);
    let mut analyzer = rig.restartable_analyzer(camera, config, rx, &meter, &cancel);
    let analyzer = tokio::spawn(analyzer().unwrap());
    let signal = rig.health.component(format!("cv:camera:{camera}"));

    let recorder = Recorder::new(
        RecorderConfig {
            target_segment_duration: Duration::from_millis(200),
            max_segment_duration: Duration::from_secs(2),
            chunk_duration: Duration::from_secs(1),
            ..RecorderConfig::defaults_for_camera(camera)
        },
        infra.media.clone(),
        Arc::new(ConcatSegmentMuxer),
        Arc::new(falcon_media::AlwaysRecord),
        infra.repos.segments.clone(),
        infra.repos.chunks.clone(),
        infra.repos.recordings.clone(),
        infra.bus.clone(),
    )
    .with_meter(meter.clone());
    let (params, _) = SyntheticCameraIngest::new(camera).start().await.unwrap();
    let (tx, mut frames) = tokio::sync::mpsc::channel(256);
    let frames: FrameStream = Box::pin(futures::stream::poll_fn(move |cx| frames.poll_recv(cx)));
    let recording =
        tokio::spawn(async move { recorder.run(params, frames, CancellationToken::new()).await });

    // 50 fps, until the rate has been lowered and a second more.
    let started = Instant::now();
    let (mut last, mut longest_pause) = (Duration::ZERO, Duration::ZERO);
    let mut shed_at = None;
    while shed_at.is_none_or(|at: Duration| last < at + DELAY) {
        let pts = started.elapsed();
        assert!(pts < Duration::from_secs(30), "the rate was never lowered");
        longest_pause = longest_pause.max(pts.saturating_sub(last));
        last = pts;
        let frame = MediaFrame {
            payload: Bytes::from_static(KEYFRAME),
            kind: FrameKind::Video(VideoCodec::H264),
            pts,
            dts: pts,
            is_keyframe: true,
            received_at: Timestamp::now(),
        };
        tx.send(Ok(frame.clone())).await.unwrap();
        feed.push(unit_from_frame(frame).unwrap());
        if shed_at.is_none() && signal.is_degraded() {
            let rate = stats.snapshot(camera).unwrap().analysis_rate.unwrap();
            assert!(rate.shed_steps > 0, "{rate:?}");
            shed_at = Some(pts);
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    drop(tx);
    let recording = recording.await.unwrap().unwrap();
    cancel.cancel();
    analyzer.await.unwrap();

    assert!(
        longest_pause < DELAY / 2,
        "the stream waited {longest_pause:?} for analysis"
    );
    assert_eq!(
        stats.snapshot(camera).unwrap().gaps,
        falcon_core::GapSummary::default()
    );
    let mut segments = infra
        .repos
        .segments
        .list_for_recording(recording, u32::MAX, 0)
        .await
        .unwrap();
    segments.sort_by_key(|s| s.sequence);
    assert!(
        segments
            .iter()
            .enumerate()
            .all(|(i, s)| s.sequence == i as u64),
        "a segment is missing"
    );
    let recorded: f64 = segments.iter().map(|s| s.duration_seconds).sum();
    assert!(
        (recorded - last.as_secs_f64()).abs() < 0.2,
        "recorded {recorded} s of {last:?}"
    );
}
