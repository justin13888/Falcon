//! What a player is served for a recording whose session opened between
//! keyframes: the recorder, the muxer and the VOD playlist together (#138).

#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use falcon_ingest::FrameStream;
use falcon_live::{FragmentCache, RecordedHls, fragment_samples};
use falcon_media::{AlwaysRecord, FrameKind, MediaFrame, Mp4SegmentMuxer, VideoCodec};
use falcon_record::{Recorder, RecorderConfig};
use jiff::{SignedDuration, Timestamp};
use tokio_util::sync::CancellationToken;

/// Frame `n` of the camera in #138: 15 fps with a keyframe every 2 s, joined
/// 25 frames before one.
fn frame(base: Timestamp, n: u64) -> MediaFrame {
    let pts = Duration::from_millis(n * 1000 / 15);
    let is_keyframe = n % 30 == 25;
    let nal: &[u8] = if is_keyframe {
        &[0, 0, 0, 1, 0x65, 0x88]
    } else {
        &[0, 0, 0, 1, 0x41, 0x9a]
    };
    MediaFrame {
        payload: Bytes::from_static(nal),
        kind: FrameKind::Video(VideoCodec::H264),
        pts,
        dts: pts,
        is_keyframe,
        received_at: base + SignedDuration::try_from(pts).unwrap(),
    }
}

/// The first segment is listed as long as the video in it that a player can
/// show, which starts where the playlist does.
#[tokio::test]
async fn the_first_segment_is_listed_as_long_as_what_plays_of_it() {
    let infra = testkit::TestInfra::with_capacity(64).await.unwrap();
    let camera_id = infra.insert_camera("joined late").await.unwrap();
    let recorder = Recorder::new(
        RecorderConfig::defaults_for_camera(camera_id),
        infra.media.clone(),
        Arc::new(Mp4SegmentMuxer::new()),
        Arc::new(AlwaysRecord),
        infra.repos.segments.clone(),
        infra.repos.chunks.clone(),
        infra.repos.recordings.clone(),
        infra.bus.clone(),
    );
    let base = Timestamp::now();
    let params = falcon_media::StreamParameters {
        video_codec: Some(VideoCodec::H264),
        sps: vec![Bytes::from_static(&[0, 0, 0, 1, 0x67, 0x42, 0xc0, 0x1f])],
        pps: vec![Bytes::from_static(&[0, 0, 0, 1, 0x68, 0xce, 0x3c, 0x80])],
        ..falcon_media::StreamParameters::default()
    };
    let frames: FrameStream = Box::pin(futures::stream::iter(
        (0..150).map(move |n| Ok(frame(base, n))),
    ));
    let recording = recorder
        .run(params, frames, CancellationToken::new())
        .await
        .unwrap();

    let recorded = RecordedHls::new(
        camera_id,
        infra.media.clone(),
        infra.repos.segments.clone(),
        infra.repos.recordings.clone(),
        Arc::new(FragmentCache::new(1 << 20)),
    );
    let minute = SignedDuration::from_mins(1);
    let playlist = recorded
        .vod_playlist(base - minute, base + minute)
        .await
        .unwrap();
    let listed: Vec<f64> = playlist
        .lines()
        .filter_map(|l| l.strip_prefix("#EXTINF:")?.strip_suffix(",")?.parse().ok())
        .collect();

    let init = recorded.init_bytes_for(recording).await.unwrap().unwrap();
    let first = recorded.segment_bytes(recording, 0).await.unwrap().unwrap();
    let samples = fragment_samples(&init, &first).unwrap();
    // What a browser buffers: nothing decodes before a sync sample.
    let seconds = |ticks: u32| f64::from(ticks) / 90_000.0;
    let skipped: u32 = (samples.iter().take_while(|s| !s.sync))
        .map(|s| s.duration)
        .sum();
    let all: u32 = samples.iter().map(|s| s.duration).sum();
    assert!(
        seconds(skipped) < 0.002 && (listed[0] - seconds(all - skipped)).abs() < 0.002,
        "segment 0 is listed as {} s; its video plays from {:.3} s for {:.3} s\n{playlist}",
        listed[0],
        seconds(skipped),
        seconds(all - skipped),
    );
}
