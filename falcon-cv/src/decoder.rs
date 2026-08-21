//! Keyframe -> decoded image conversion: the decode-backend seam.
//!
//! Camera ingest emits H.264 NAL access units in Annex-B form, but detection
//! runs on RGB pixels. Two production backends implement [`KeyframeDecoder`]
//! (cv/pipeline.md D6): [`OpenH264Decoder`] (CPU) and [`nvdec::NvdecDecoder`]
//! (GPU). Which one runs is decided **once at startup** by
//! [`backend::select_decode_backend`] from the `decode.backend` config key
//! plus the [`nvdec::NvdecProbe`] capability probe — never per keyframe.
//!
//! Licensing note (cv/pipeline.md D4): the `openh264` crate compiles the codec
//! **from vendored source** (BSD-2-Clause) via the `source` feature. Cisco's
//! royalty-free H.264 patent grant covers only Cisco's *prebuilt* OpenH264
//! binaries, so it does **not** attach to this source build — any H.264
//! patent-royalty exposure rests with the deployer, not with distributing this
//! code. No MPEG-LA fee is paid by, or owed for, building from source here.

pub mod backend;
pub mod nvdec;
#[cfg(test)]
mod tests;

use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use image::DynamicImage;

use crate::error::CvError;

#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait KeyframeDecoder: Send + Sync + 'static {
    /// Decode a single Annex-B NAL access unit into an RGB image.
    async fn decode(&self, keyframe: &[u8]) -> Result<DynamicImage, CvError>;

    /// Stable name for metrics.
    fn name(&self) -> &'static str;
}

/// Wraps any [`KeyframeDecoder`] and records `falcon_cv_decode_seconds`
/// (histogram, `backend` label = the inner decoder's [`name`]) around every
/// decode call — the per-keyframe decode wall time pinned in the
/// core/observability.md catalog. [`backend::select_decode_backend`] wraps
/// the selected production backend with this exactly once, so the metric is
/// emitted identically for the CPU and NVDEC paths.
///
/// [`name`]: KeyframeDecoder::name
pub struct TimedDecoder {
    inner: Arc<dyn KeyframeDecoder>,
}

impl std::fmt::Debug for TimedDecoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TimedDecoder")
            .field("inner", &self.inner.name())
            .finish()
    }
}

impl TimedDecoder {
    #[must_use]
    pub fn new(inner: Arc<dyn KeyframeDecoder>) -> Self {
        Self { inner }
    }
}

/// Record one `falcon_cv_decode_seconds` sample. Factored out of
/// [`TimedDecoder::decode`] so the emission is unit-testable synchronously
/// under a thread-local debugging recorder (the async path hops threads).
fn record_decode_seconds(backend: &'static str, elapsed: std::time::Duration) {
    metrics::histogram!("falcon_cv_decode_seconds", "backend" => backend)
        .record(elapsed.as_secs_f64());
}

#[async_trait]
impl KeyframeDecoder for TimedDecoder {
    async fn decode(&self, keyframe: &[u8]) -> Result<DynamicImage, CvError> {
        let start = Instant::now();
        let result = self.inner.decode(keyframe).await;
        record_decode_seconds(self.inner.name(), start.elapsed());
        result
    }

    fn name(&self) -> &'static str {
        self.inner.name()
    }
}

/// Production keyframe decoder backed by the in-process `openh264` codec.
///
/// Each call decodes a **self-contained** Annex-B access unit: the in-band
/// SPS/PPS parameter sets followed by the IDR slice (cv/pipeline.md A1). A
/// fresh `openh264` decoder is created per call so decoding is stateless and
/// safe to share across interleaved cameras — no decoder state leaks from one
/// camera's keyframe into another's.
#[derive(Debug, Default, Clone)]
pub struct OpenH264Decoder {
    _private: (),
}

impl OpenH264Decoder {
    #[must_use]
    pub fn new() -> Self {
        Self { _private: () }
    }

    /// Synchronous decode of one Annex-B access unit to an RGB image. Runs on a
    /// blocking thread via [`decode`](Self::decode); factored out so it is
    /// directly unit-testable without a runtime.
    fn decode_blocking(packet: &[u8]) -> Result<DynamicImage, CvError> {
        use openh264::formats::YUVSource as _;

        let mut decoder = openh264::decoder::Decoder::new()
            .map_err(|_| CvError::NalDecode("openh264 decoder init failed"))?;

        let yuv = decoder
            .decode(packet)
            .map_err(|_| CvError::NalDecode("openh264 decode failed"))?
            .ok_or(CvError::NalDecode(
                "openh264 produced no frame from keyframe access unit",
            ))?;

        let (width, height) = yuv.dimensions();
        if width == 0 || height == 0 {
            return Err(CvError::NalDecode("decoded frame has zero dimension"));
        }

        let mut rgb = vec![0u8; width * height * 3];
        yuv.write_rgb8(&mut rgb);

        let (w, h) = (
            u32::try_from(width).map_err(|_| CvError::NalDecode("frame width overflows u32"))?,
            u32::try_from(height).map_err(|_| CvError::NalDecode("frame height overflows u32"))?,
        );
        let buffer = image::RgbImage::from_raw(w, h, rgb)
            .ok_or(CvError::NalDecode("rgb buffer size mismatch"))?;
        Ok(DynamicImage::ImageRgb8(buffer))
    }
}

#[async_trait]
impl KeyframeDecoder for OpenH264Decoder {
    async fn decode(&self, keyframe: &[u8]) -> Result<DynamicImage, CvError> {
        // Decoding is CPU-bound; keep it off the async worker. Copy the packet
        // so the owned bytes can move into the blocking task.
        let packet = keyframe.to_vec();
        tokio::task::spawn_blocking(move || Self::decode_blocking(&packet))
            .await
            .map_err(|e| CvError::Scheduler(format!("keyframe decode task panicked: {e}")))?
    }

    fn name(&self) -> &'static str {
        "openh264"
    }
}

/// Always returns a fixed solid-colour test image. Useful for unit tests of
/// the detection pipeline that don't care about the actual frame pixels.
///
/// Test double only: gated behind `test`/`mocks` so it can never be wired as a
/// production decoder (cv/pipeline.md; server/wiring.md matrix). Production is
/// always [`OpenH264Decoder`].
#[cfg(any(test, feature = "mocks"))]
#[derive(Debug, Clone)]
pub struct ConstantDecoder {
    image: DynamicImage,
}

#[cfg(any(test, feature = "mocks"))]
impl ConstantDecoder {
    #[must_use]
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            image: DynamicImage::new_rgb8(width, height),
        }
    }
}

#[cfg(any(test, feature = "mocks"))]
impl Default for ConstantDecoder {
    fn default() -> Self {
        Self::new(640, 480)
    }
}

#[cfg(any(test, feature = "mocks"))]
#[async_trait]
impl KeyframeDecoder for ConstantDecoder {
    async fn decode(&self, _keyframe: &[u8]) -> Result<DynamicImage, CvError> {
        Ok(self.image.clone())
    }
    fn name(&self) -> &'static str {
        "constant"
    }
}
