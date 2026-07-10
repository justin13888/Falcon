//! Camera ingest trait + implementations.
//!
//! The trait is the only contract the recorder / CV pipeline see; concrete
//! implementations are picked at startup by `falcon-server` based on the
//! camera's URL scheme. Test code uses [`SyntheticCameraIngest`].

use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use chrono::Utc;
use falcon_core::CameraId;
use futures::Stream;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tracing::{debug, instrument};

use crate::error::StreamError;
use crate::frame::{FrameKind, MediaFrame, StreamParameters, VideoCodec};

/// Stream of media frames from a single camera. Returned by
/// [`CameraIngest::start`].
pub type FrameStream =
    std::pin::Pin<Box<dyn Stream<Item = Result<MediaFrame, StreamError>> + Send>>;

/// Source of media for one camera.
///
/// Implementations are typically constructed lazily: the constructor records
/// the URL + credentials and `start` opens the actual connection. This lets
/// the supervisor restart a misbehaving camera without re-resolving config.
#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait CameraIngest: Send + Sync + 'static {
    /// The camera this ingest is bound to. Returned for tracing context.
    fn camera_id(&self) -> CameraId;

    /// Open the source and return its parameters (codecs, resolution) plus
    /// a stream of frames. The stream ends when the upstream disconnects.
    async fn start(&self) -> Result<(StreamParameters, FrameStream), StreamError>;
}

// ---------------------------------------------------------------------------
// Synthetic camera ingest (used for tests + dev-noauth runs).
// ---------------------------------------------------------------------------

/// In-memory ingest that emits a configurable cadence of synthetic NALs.
///
/// Each emitted "frame" is 11 bytes: the 4-byte Annex-B start code
/// `0x00000001`, the ASCII bytes `NAL`, then the 4-byte big-endian sequence
/// number (see `synthetic_nal`); every Nth frame is marked as a keyframe
/// (the recorder cuts segments on those).
#[derive(Debug, Clone)]
pub struct SyntheticCameraIngest {
    camera_id: CameraId,
    keyframe_every: u32,
    frame_interval: Duration,
    total_frames: u32,
    width: u32,
    height: u32,
}

impl SyntheticCameraIngest {
    #[must_use]
    pub fn new(camera_id: CameraId) -> Self {
        Self {
            camera_id,
            keyframe_every: 30,
            frame_interval: Duration::from_millis(33),
            total_frames: u32::MAX,
            width: 640,
            height: 480,
        }
    }

    /// One keyframe every `n` frames.
    #[must_use]
    pub fn with_keyframe_every(mut self, n: u32) -> Self {
        self.keyframe_every = n.max(1);
        self
    }

    /// Time between emitted frames.
    #[must_use]
    pub fn with_frame_interval(mut self, dur: Duration) -> Self {
        self.frame_interval = dur;
        self
    }

    /// Stop after `n` frames. Useful in tests so the stream is finite.
    #[must_use]
    pub fn with_total_frames(mut self, n: u32) -> Self {
        self.total_frames = n;
        self
    }
}

#[async_trait]
impl CameraIngest for SyntheticCameraIngest {
    fn camera_id(&self) -> CameraId {
        self.camera_id
    }

    #[instrument(skip(self), fields(camera_id = %self.camera_id))]
    async fn start(&self) -> Result<(StreamParameters, FrameStream), StreamError> {
        debug!("starting synthetic camera ingest");
        let params = StreamParameters {
            video_codec: Some(VideoCodec::H264),
            sps: vec![Bytes::from_static(&[
                0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0x00, 0x1f,
            ])],
            pps: vec![Bytes::from_static(&[
                0x00, 0x00, 0x00, 0x01, 0x68, 0xce, 0x3c, 0x80,
            ])],
            vps: Vec::new(),
            width: Some(self.width),
            height: Some(self.height),
            framerate: Some(1000.0 / self.frame_interval.as_millis() as f32),
        };

        let (tx, rx) = mpsc::channel::<Result<MediaFrame, StreamError>>(64);
        let keyframe_every = self.keyframe_every;
        let interval = self.frame_interval;
        let total = self.total_frames;
        tokio::spawn(async move {
            let mut sequence: u32 = 0;
            let start = std::time::Instant::now();
            while sequence < total {
                let now = std::time::Instant::now();
                let pts = now.saturating_duration_since(start);
                let payload = synthetic_nal(sequence);
                let frame = MediaFrame {
                    payload,
                    kind: FrameKind::Video(VideoCodec::H264),
                    pts,
                    dts: pts,
                    is_keyframe: sequence % keyframe_every == 0,
                    received_at: Utc::now(),
                };
                if tx.send(Ok(frame)).await.is_err() {
                    break;
                }
                sequence = sequence.saturating_add(1);
                tokio::time::sleep(interval).await;
            }
        });

        let stream = ReceiverStream::new(rx);
        Ok((params, Box::pin(stream)))
    }
}

fn synthetic_nal(sequence: u32) -> Bytes {
    let mut buf = Vec::with_capacity(16);
    buf.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]); // Annex-B start code
    buf.extend_from_slice(b"NAL");
    buf.extend_from_slice(&sequence.to_be_bytes());
    Bytes::from(buf)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::time::Duration;

    use futures::StreamExt as _;

    use super::*;

    #[tokio::test]
    async fn synthetic_emits_finite_frames() {
        let ingest = SyntheticCameraIngest::new(CameraId::new())
            .with_frame_interval(Duration::from_millis(1))
            .with_total_frames(10);
        let (params, mut stream) = ingest.start().await.unwrap();
        assert_eq!(params.video_codec, Some(VideoCodec::H264));
        let mut seen = 0;
        while let Some(Ok(f)) = stream.next().await {
            assert!(matches!(f.kind, FrameKind::Video(VideoCodec::H264)));
            seen += 1;
        }
        assert_eq!(seen, 10);
    }

    #[tokio::test]
    async fn keyframes_at_expected_cadence() {
        let ingest = SyntheticCameraIngest::new(CameraId::new())
            .with_frame_interval(Duration::from_millis(1))
            .with_keyframe_every(5)
            .with_total_frames(20);
        let (_, mut stream) = ingest.start().await.unwrap();
        let mut keyframes = 0u32;
        while let Some(Ok(f)) = stream.next().await {
            if f.is_keyframe {
                keyframes += 1;
            }
        }
        // Frames 0, 5, 10, 15 => 4 keyframes.
        assert_eq!(keyframes, 4);
    }
}
