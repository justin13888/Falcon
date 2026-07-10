//! Segment muxer trait + implementations.
//!
//! A muxer turns a sequence of Annex-B framed access units into the bytes
//! that go to storage and to the HLS server.
//!
//! - [`ConcatSegmentMuxer`] is the test / placeholder impl that simply
//!   concatenates NALs. It produces predictable output for tests but is
//!   not a playable HLS segment.
//! - The production fMP4 implementation muxes in-process (no `ffmpeg`, no
//!   external process; see stream/recording.md D3); the trait is what the
//!   rest of the pipeline depends on, so swapping in the real muxer is a
//!   one-line change in `wiring.rs`.

use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;

use crate::error::StreamError;
use crate::frame::{MediaFrame, StreamParameters};

/// Build a serializable segment payload from an ordered batch of frames.
#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait SegmentMuxer: Send + Sync + 'static {
    /// Build an initialization segment (fMP4 init or equivalent) from the
    /// stream parameters. Some implementations may return an empty `Bytes`
    /// if the wire format doesn't need a separate init.
    async fn init_segment(&self, params: &StreamParameters) -> Result<Bytes, StreamError>;

    /// Build a media segment from a batch of frames. The recorder calls
    /// this once per ~2-second window of video, cut on keyframe boundary.
    /// `duration` is the wall-clock duration the segment covers.
    async fn build_segment(
        &self,
        params: &StreamParameters,
        frames: &[MediaFrame],
        duration: Duration,
    ) -> Result<Bytes, StreamError>;

    /// `content-type` the muxer's segments should be served as.
    fn content_type(&self) -> &'static str;

    /// Stable name for metric labels (e.g. `concat`, `ffmpeg-fmp4`).
    fn name(&self) -> &'static str;
}

/// Test / placeholder muxer that emits Annex-B NALs back to back.
///
/// The output is not a valid container; the recorder only uses this in
/// tests where the storage round-trip and indexing logic are what matter.
#[derive(Debug, Clone, Default)]
pub struct ConcatSegmentMuxer;

impl ConcatSegmentMuxer {
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl SegmentMuxer for ConcatSegmentMuxer {
    async fn init_segment(&self, params: &StreamParameters) -> Result<Bytes, StreamError> {
        // Init segment = SPS + PPS (+VPS) concatenated.
        let mut buf = Vec::with_capacity(
            estimate_size(&params.sps) + estimate_size(&params.pps) + estimate_size(&params.vps),
        );
        for nal in &params.vps {
            buf.extend_from_slice(nal);
        }
        for nal in &params.sps {
            buf.extend_from_slice(nal);
        }
        for nal in &params.pps {
            buf.extend_from_slice(nal);
        }
        Ok(Bytes::from(buf))
    }

    async fn build_segment(
        &self,
        _params: &StreamParameters,
        frames: &[MediaFrame],
        _duration: Duration,
    ) -> Result<Bytes, StreamError> {
        let total: usize = frames.iter().map(|f| f.payload.len()).sum();
        let mut buf = Vec::with_capacity(total);
        for frame in frames {
            buf.extend_from_slice(&frame.payload);
        }
        Ok(Bytes::from(buf))
    }

    fn content_type(&self) -> &'static str {
        "video/iso.segment"
    }

    fn name(&self) -> &'static str {
        "concat"
    }
}

fn estimate_size(nals: &[Bytes]) -> usize {
    nals.iter().map(|n| n.len()).sum()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::time::Duration;

    use chrono::Utc;

    use super::*;
    use crate::frame::{FrameKind, VideoCodec};

    fn frame(payload: &[u8], is_key: bool) -> MediaFrame {
        MediaFrame {
            payload: Bytes::copy_from_slice(payload),
            kind: FrameKind::Video(VideoCodec::H264),
            pts: Duration::ZERO,
            dts: Duration::ZERO,
            is_keyframe: is_key,
            received_at: Utc::now(),
        }
    }

    #[tokio::test]
    async fn init_segment_concatenates_sps_pps() {
        let muxer = ConcatSegmentMuxer;
        let params = StreamParameters {
            video_codec: Some(VideoCodec::H264),
            sps: vec![Bytes::from_static(&[1, 2, 3])],
            pps: vec![Bytes::from_static(&[4, 5])],
            vps: vec![],
            width: None,
            height: None,
            framerate: None,
        };
        let init = muxer.init_segment(&params).await.unwrap();
        assert_eq!(init.as_ref(), &[1, 2, 3, 4, 5]);
    }

    #[tokio::test]
    async fn build_segment_concatenates_frames() {
        let muxer = ConcatSegmentMuxer;
        let params = StreamParameters::default();
        let frames = [frame(&[10, 20], true), frame(&[30, 40, 50], false)];
        let seg = muxer
            .build_segment(&params, &frames, Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(seg.as_ref(), &[10, 20, 30, 40, 50]);
    }
}
