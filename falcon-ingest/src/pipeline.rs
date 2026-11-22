//! Stream pipeline: connects a [`CameraIngest`](crate::ingest::CameraIngest)
//! to the [`Recorder`](crate::recorder::Recorder) and the
//! [`KeyframeBroadcaster`] in one place.
//!
//! In practice the supervisor opens the ingest and hands the stream to the
//! recorder; this module exists for the tee-to-broadcaster path that the
//! supervisor uses to fan out keyframes to the CV pipeline.

use std::sync::Arc;

use bytes::Bytes;
use futures::{Stream, StreamExt as _};
use jiff::Timestamp;
use tracing::debug;

use crate::ingest::FrameStream;
use crate::keyframe::{KeyframeBroadcaster, KeyframeNotice};
use falcon_media::StreamError;
use falcon_media::{FrameKind, MediaFrame, StreamParameters};

/// One coded audio access unit republished off the recording path for the
/// sound-event classification consumer ([cv/audio](../../docs/cv/audio.md);
/// [stream/recording](../../docs/stream/recording.md) "Audio track" — audio
/// *content* analysis rides a separate tee). Mirrors [`KeyframeNotice`]:
/// the payload rides as reference-counted `Bytes` and `params` carries the
/// session's [`falcon_media::AudioParameters`] for the consumer's decoder setup.
#[derive(Debug, Clone)]
pub struct AudioFrameNotice {
    pub camera_id: falcon_core::CameraId,
    /// One coded audio frame, exactly as ingest delivered it.
    pub payload: Bytes,
    /// Presentation timestamp — the same origin as video (ingest.md "Audio
    /// demux"), so consumers can correlate a sound with footage by PTS.
    pub pts: std::time::Duration,
    pub received_at: Timestamp,
    /// Stream parameters at subscription time; `params.audio` is `Some` for
    /// every session that demuxed an audio stream.
    pub params: Arc<StreamParameters>,
}

/// Wrap a frame stream so every audio frame is republished to `tx` before
/// being yielded to the caller (typically the recorder).
///
/// The hand-off is **non-blocking by construction** (`try_send`): a full or
/// closed channel drops the notice with a debug log and the recording path
/// proceeds untouched — analysis is best-effort, recording is the product
/// (cv/audio.md D3). Video frames pass through unexamined.
pub fn tee_audio(
    camera_id: falcon_core::CameraId,
    params: Arc<StreamParameters>,
    tx: tokio::sync::mpsc::Sender<AudioFrameNotice>,
    mut frames: FrameStream,
) -> impl Stream<Item = Result<MediaFrame, StreamError>> + Send {
    async_stream::stream! {
        while let Some(item) = frames.next().await {
            if let Ok(ref frame) = item
                && matches!(frame.kind, FrameKind::Audio(_))
            {
                let notice = AudioFrameNotice {
                    camera_id,
                    payload: frame.payload.clone(),
                    pts: frame.pts,
                    received_at: frame.received_at,
                    params: params.clone(),
                };
                if let Err(e) = tx.try_send(notice) {
                    // Analyzer slow or gone: drop this frame's copy. The
                    // analyzer classifies whole 4.8s buffers, so a dropped
                    // frame delays a buffer, never corrupts recording.
                    debug!(camera_id = %camera_id, error = %e,
                        "audio tee channel full/closed; dropping analysis copy");
                }
            }
            yield item;
        }
    }
}

/// Wrap a frame stream so every keyframe is republished on `broadcaster`
/// before being yielded to the caller (typically the recorder).
pub fn tee_keyframes(
    camera_id: falcon_core::CameraId,
    params: Arc<StreamParameters>,
    broadcaster: Arc<KeyframeBroadcaster>,
    mut frames: FrameStream,
) -> impl Stream<Item = Result<MediaFrame, StreamError>> + Send {
    async_stream::stream! {
        while let Some(item) = frames.next().await {
            if let Ok(ref frame) = item {
                if frame.is_keyframe {
                    if let FrameKind::Video(codec) = frame.kind {
                        broadcaster.publish(KeyframeNotice {
                            camera_id,
                            codec,
                            payload: frame.payload.clone(),
                            pts: frame.pts,
                            received_at: frame.received_at,
                            params: params.clone(),
                        });
                    }
                }
            }
            yield item;
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use std::time::Duration;

    use futures::StreamExt as _;
    use tokio::time::timeout;

    use super::*;
    use crate::ingest::{CameraIngest, SyntheticCameraIngest};

    fn audio_frame(pts_ms: u64) -> MediaFrame {
        MediaFrame {
            payload: Bytes::from_static(b"aac-au"),
            kind: FrameKind::Audio(falcon_media::AudioCodec::Aac),
            pts: Duration::from_millis(pts_ms),
            dts: Duration::from_millis(pts_ms),
            is_keyframe: false,
            received_at: jiff::Timestamp::now(),
        }
    }

    fn video_frame(pts_ms: u64) -> MediaFrame {
        MediaFrame {
            payload: Bytes::from_static(b"\x00\x00\x00\x01\x65video"),
            kind: FrameKind::Video(falcon_media::VideoCodec::H264),
            pts: Duration::from_millis(pts_ms),
            dts: Duration::from_millis(pts_ms),
            is_keyframe: true,
            received_at: jiff::Timestamp::now(),
        }
    }

    /// S68: the audio tee republishes every audio frame (payload, PTS, and
    /// session params intact) while passing ALL frames through to the
    /// recorder untouched; video frames never reach the audio channel.
    #[tokio::test]
    async fn audio_tee_republishes_audio_frames_and_passes_everything_through() {
        let camera_id = falcon_core::CameraId::new();
        let frames: Vec<Result<MediaFrame, StreamError>> = vec![
            Ok(video_frame(0)),
            Ok(audio_frame(10)),
            Ok(audio_frame(20)),
            Ok(video_frame(30)),
        ];
        let stream: FrameStream = Box::pin(futures::stream::iter(frames));
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let params = Arc::new(StreamParameters::default());
        let mut teed = Box::pin(tee_audio(camera_id, params, tx, stream));
        let mut passed = 0;
        while let Some(f) = teed.next().await {
            assert!(f.is_ok());
            passed += 1;
        }
        assert_eq!(passed, 4, "every frame passes through to the recorder");

        let mut notices = Vec::new();
        while let Ok(n) = rx.try_recv() {
            notices.push(n);
        }
        assert_eq!(notices.len(), 2, "only the audio frames are republished");
        assert_eq!(notices[0].camera_id, camera_id);
        assert_eq!(notices[0].payload, Bytes::from_static(b"aac-au"));
        assert_eq!(notices[0].pts, Duration::from_millis(10));
        assert_eq!(notices[1].pts, Duration::from_millis(20));
    }

    /// cv/audio.md D3: a full (or closed) analyzer channel never blocks or
    /// alters the recording path — frames still flow, the analysis copy is
    /// dropped.
    #[tokio::test]
    async fn audio_tee_never_blocks_recording_on_a_full_channel() {
        let camera_id = falcon_core::CameraId::new();
        let frames: Vec<Result<MediaFrame, StreamError>> =
            (0..10).map(|i| Ok(audio_frame(i * 10))).collect();
        let stream: FrameStream = Box::pin(futures::stream::iter(frames));
        // Capacity 1 with no consumer: after the first notice the channel is
        // permanently full.
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        let mut teed = Box::pin(tee_audio(
            camera_id,
            Arc::new(StreamParameters::default()),
            tx,
            stream,
        ));
        let mut passed = 0;
        while let Some(f) = teed.next().await {
            assert!(f.is_ok());
            passed += 1;
        }
        assert_eq!(passed, 10, "recording sees every frame regardless");
        drop(rx);
    }

    #[tokio::test]
    async fn tee_republishes_keyframes() {
        let camera_id = falcon_core::CameraId::new();
        let ingest = SyntheticCameraIngest::new(camera_id)
            .with_frame_interval(Duration::from_millis(1))
            .with_keyframe_every(5)
            .with_total_frames(20);
        let (params, stream) = ingest.start().await.unwrap();
        let broadcaster = Arc::new(KeyframeBroadcaster::new(32));
        let mut sub = broadcaster.subscribe();
        let mut teed = Box::pin(tee_keyframes(
            camera_id,
            Arc::new(params),
            broadcaster.clone(),
            stream,
        ));
        let mut frames_seen = 0;
        while let Some(_f) = teed.next().await {
            frames_seen += 1;
        }
        let mut keys = 0;
        while let Ok(Some(_n)) = timeout(Duration::from_millis(20), sub.next()).await {
            keys += 1;
        }
        assert!(frames_seen > 0);
        assert!((4..=5).contains(&keys), "expected ~4 keyframes, saw {keys}");
    }
}
