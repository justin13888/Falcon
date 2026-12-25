//! A generated stream, for tests and benchmarks.

use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use falcon_core::CameraId;
use falcon_media::{FrameKind, MediaFrame, StreamError, StreamParameters, VideoCodec};
use jiff::Timestamp;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tracing::{debug, instrument};

use super::{CameraIngest, FrameStream};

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
            // Full-precision seconds, guarded: `as_millis()` truncates sub-ms
            // intervals to 0 and a zero interval would still divide to `inf`.
            framerate: (self.frame_interval > Duration::ZERO)
                .then(|| 1.0 / self.frame_interval.as_secs_f32()),
            audio: None,
        };

        let (tx, rx) = mpsc::channel::<Result<MediaFrame, StreamError>>(64);
        let keyframe_every = self.keyframe_every;
        let interval = self.frame_interval;
        let total = self.total_frames;
        tokio::spawn(async move {
            let mut sequence: u32 = 0;
            while sequence < total {
                // Media time, as a camera's RTP clock gives it: a pure
                // function of the sequence, so pacing overshoot under load
                // never moves a frame's PTS (issue #108). The sleep below
                // only paces delivery.
                let pts = interval.checked_mul(sequence).unwrap_or(Duration::MAX);
                let payload = synthetic_nal(sequence);
                let frame = MediaFrame {
                    payload,
                    kind: FrameKind::Video(VideoCodec::H264),
                    pts,
                    dts: pts,
                    is_keyframe: sequence % keyframe_every == 0,
                    received_at: Timestamp::now(),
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
