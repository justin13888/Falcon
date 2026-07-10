//! Keyframe -> decoded image conversion.
//!
//! Camera ingest emits H.264 NAL access units in Annex-B form, but detection
//! runs on RGB pixels. [`OpenH264Decoder`] is the production decoder: it feeds
//! a complete keyframe access unit (SPS + PPS + IDR) through the `openh264`
//! crate and converts the resulting I420 frame to an RGB [`DynamicImage`].
//!
//! Licensing note (cv/pipeline.md D4): the `openh264` crate compiles the codec
//! **from vendored source** (BSD-2-Clause) via the `source` feature. Cisco's
//! royalty-free H.264 patent grant covers only Cisco's *prebuilt* OpenH264
//! binaries, so it does **not** attach to this source build — any H.264
//! patent-royalty exposure rests with the deployer, not with distributing this
//! code. No MPEG-LA fee is paid by, or owed for, building from source here.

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

#[cfg(test)]
mod tests {
    use super::*;

    /// A 64x64 baseline-profile H.264 IDR access unit (SPS + PPS + SEI + IDR),
    /// Annex-B framed. Provenance is checked into
    /// `tests/fixtures/keyframe_64x64.h264` (see that dir); generated with
    /// ffmpeg `testsrc` so the frame is a coloured pattern, not a flat fill.
    const KEYFRAME_64X64: &[u8] = include_bytes!("../tests/fixtures/keyframe_64x64.h264");

    #[test]
    fn decodes_keyframe_to_expected_dimensions() {
        let image = OpenH264Decoder::decode_blocking(KEYFRAME_64X64).expect("decode keyframe");
        assert_eq!(image.width(), 64);
        assert_eq!(image.height(), 64);
    }

    #[test]
    fn decoded_pixels_are_not_constant() {
        let image = OpenH264Decoder::decode_blocking(KEYFRAME_64X64).expect("decode keyframe");
        let rgb = image.to_rgb8();
        let samples: Vec<f64> = rgb.pixels().flat_map(|p| p.0).map(f64::from).collect();
        let mean = samples.iter().sum::<f64>() / samples.len() as f64;
        let variance =
            samples.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / samples.len() as f64;
        assert!(
            variance > 1.0,
            "decoded frame should carry image detail, got variance {variance}"
        );
    }

    #[tokio::test]
    async fn async_decode_matches_blocking() {
        let decoder = OpenH264Decoder::new();
        assert_eq!(decoder.name(), "openh264");
        let image = decoder.decode(KEYFRAME_64X64).await.expect("async decode");
        assert_eq!((image.width(), image.height()), (64, 64));
    }

    #[tokio::test]
    async fn garbage_input_maps_to_nal_decode_error() {
        let decoder = OpenH264Decoder::new();
        let err = decoder
            .decode(&[0x00, 0x00, 0x00, 0x01, 0xff, 0xde, 0xad, 0xbe, 0xef])
            .await
            .expect_err("garbage NAL should fail");
        assert!(matches!(err, CvError::NalDecode(_)), "got {err:?}");
    }
}
