//! Keyframe -> decoded image conversion.
//!
//! Camera ingest emits H.264 / H.265 NAL access units in Annex-B form, but
//! detection runs on RGB pixels. A real implementation would feed the NAL
//! through an H.264 decoder (e.g. `openh264` or `ffmpeg`). For tests we
//! provide a stub that always returns a fixed image.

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

/// Always returns a fixed solid-colour test image. Useful for unit tests of
/// the detection pipeline that don't care about the actual frame pixels.
#[derive(Debug, Clone)]
pub struct ConstantDecoder {
    image: DynamicImage,
}

impl ConstantDecoder {
    #[must_use]
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            image: DynamicImage::new_rgb8(width, height),
        }
    }
}

impl Default for ConstantDecoder {
    fn default() -> Self {
        Self::new(640, 480)
    }
}

#[async_trait]
impl KeyframeDecoder for ConstantDecoder {
    async fn decode(&self, _keyframe: &[u8]) -> Result<DynamicImage, CvError> {
        Ok(self.image.clone())
    }
    fn name(&self) -> &'static str {
        "constant"
    }
}
