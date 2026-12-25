//! A muxer that only concatenates, for tests of what surrounds one.

use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;

use super::SegmentMuxer;
use crate::error::StreamError;
use crate::frame::{MediaFrame, StreamParameters};

// ===========================================================================
// ConcatSegmentMuxer — test fixture (stream/recording.md)
// ===========================================================================

/// Test fixture that emits Annex-B NALs back to back.
///
/// The output is not a valid container, so it declares an honest
/// `application/octet-stream` content type. Only used where the storage
/// round-trip / indexing logic is what matters, never in production.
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
        "application/octet-stream"
    }

    fn name(&self) -> &'static str {
        "concat"
    }
}

fn estimate_size(nals: &[Bytes]) -> usize {
    nals.iter().map(|n| n.len()).sum()
}
