//! The recorder composed with the production motion gate: analysis that
//! falls behind the recorder must still mark the footage it judges (#31).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use falcon_core::{EventPayload, SegmentWrittenEvent};
use falcon_ingest::{CameraIngest as _, FrameStream, SyntheticCameraIngest};
use falcon_media::{ConcatSegmentMuxer, FrameKind, MediaFrame, VideoCodec};
use falcon_record::{Recorder, RecorderConfig};
use falcon_vision::{LumaDeltaConfig, LumaDeltaGate};
use futures::StreamExt as _;
use image::{DynamicImage, GrayImage};
use jiff::{SignedDuration, Timestamp};
use tokio_util::sync::CancellationToken;

/// Frame `n` of a 100 fps camera with a keyframe every fourth frame, the
/// host receiving it exactly `pts` after `base`.
fn frame(base: Timestamp, n: u64) -> MediaFrame {
    let pts = Duration::from_millis(n * 10);
    MediaFrame {
        payload: Bytes::from(n.to_be_bytes().to_vec()),
        kind: FrameKind::Video(VideoCodec::H264),
        pts,
        dts: pts,
        is_keyframe: n.is_multiple_of(4),
        received_at: base + SignedDuration::try_from(pts).unwrap(),
    }
}

/// A still scene at the analysis resolution.
fn still() -> DynamicImage {
    DynamicImage::ImageLuma8(GrayImage::from_pixel(320, 180, image::Luma([100])))
}

/// The same scene with a subject in it.
fn subject() -> DynamicImage {
    DynamicImage::ImageLuma8(GrayImage::from_fn(320, 180, |x, y| {
        if (40..120).contains(&x) && (40..120).contains(&y) {
            image::Luma([230])
        } else {
            image::Luma([100])
        }
    }))
}

/// #31 (b): analysis stalls just as motion starts and catches up only after
/// the recorder has sealed the chunk the motion started in. That chunk is
/// still marked as having motion, so motion-mode retention keeps the onset;
/// the chunk before it is not.
#[tokio::test]
async fn a_stalled_analysis_does_not_lose_the_motion_onset() {
    let infra = testkit::TestInfra::with_capacity(1024).await.unwrap();
    let camera_id = infra.insert_camera("gated").await.unwrap();
    let gate = Arc::new(LumaDeltaGate::new(camera_id, LumaDeltaConfig::default()));
    // 40 ms segments (one GOP) sealed into 200 ms chunks: chunk `c` holds
    // segments `5c..5c+4`, media `[200c, 200c+200)` ms.
    let recorder = Recorder::new(
        RecorderConfig {
            target_segment_duration: Duration::from_millis(40),
            max_segment_duration: Duration::from_millis(200),
            chunk_duration: Duration::from_millis(200),
            ..RecorderConfig::defaults_for_camera(camera_id)
        },
        infra.media.clone(),
        Arc::new(ConcatSegmentMuxer),
        gate.clone(),
        infra.repos.segments.clone(),
        infra.repos.chunks.clone(),
        infra.repos.recordings.clone(),
        infra.bus.clone(),
    );
    let mut written = infra.bus.subscribe();
    let (params, _) = SyntheticCameraIngest::new(camera_id).start().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Result<MediaFrame, _>>(256);
    let frames: FrameStream = Box::pin(futures::stream::poll_fn(move |cx| rx.poll_recv(cx)));
    let run =
        tokio::spawn(async move { recorder.run(params, frames, CancellationToken::new()).await });

    let base = Timestamp::now();
    // 0-400 ms: analysis keeps up with a still scene.
    for n in 0..40 {
        let f = frame(base, n);
        if f.is_keyframe {
            gate.observe_keyframe(f.pts, &still());
        }
        tx.send(Ok(f)).await.unwrap();
    }
    // 400-800 ms: a subject walks in, and analysis stalls.
    for n in 40..80 {
        tx.send(Ok(frame(base, n))).await.unwrap();
    }
    // The recorder moves on without analysis: the chunk holding 400-600 ms
    // is sealed once segment 15 is written.
    let sealed_onset = tokio::time::timeout(Duration::from_secs(30), async {
        while let Some(evt) = written.next().await {
            if let EventPayload::SegmentWritten(SegmentWrittenEvent { sequence, .. }) = evt.payload
                && sequence >= 15
            {
                return;
            }
        }
    })
    .await;
    assert!(sealed_onset.is_ok(), "the recorder stalled with analysis");
    // Analysis catches up: the subject was there from the 400 ms keyframe.
    for n in (40..80).step_by(4) {
        gate.observe_keyframe(frame(base, n).pts, &subject());
    }
    // 800-1200 ms: analysis is live again.
    for n in 80..120 {
        let f = frame(base, n);
        if f.is_keyframe {
            gate.observe_keyframe(f.pts, &subject());
        }
        tx.send(Ok(f)).await.unwrap();
    }
    drop(tx);
    let recording_id = run.await.unwrap().unwrap();

    let segments = infra
        .repos
        .segments
        .list_for_recording(recording_id, u32::MAX, 0)
        .await
        .unwrap();
    let chunk_of = |sequence: u64| {
        let key = segments
            .iter()
            .find(|s| s.sequence == sequence)
            .unwrap()
            .storage_key
            .clone();
        let chunks = infra.repos.chunks.clone();
        async move { chunks.get(&key).await.unwrap().unwrap() }
    };
    assert!(
        chunk_of(10).await.motion,
        "the chunk the motion started in is marked"
    );
    assert!(
        !chunk_of(9).await.motion,
        "the still chunk before the onset is not"
    );
}
