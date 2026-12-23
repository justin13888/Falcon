//! The persistent per-camera substream decoder and the sampler that picks
//! which decoded frames analysis sees (adr/0011).
//!
//! Unlike [`crate::OpenH264Decoder`], which builds a decoder for every
//! self-contained keyframe, a [`SubstreamDecoder`] lives as long as the
//! camera's analysis and is fed every access unit in decode order: a P-frame
//! only decodes against the frames before it. Decoding every access unit is
//! the price of continuous analysis; converting and analysing only the
//! sampled ones is what keeps it affordable.

use std::time::Duration;

use openh264::formats::YUVSource as _;

use falcon_core::CameraId;
use tracing::warn;

use super::frame::YuvFrame;
use crate::error::CvError;

/// An `openh264` decoder held across access units.
pub struct SubstreamDecoder {
    inner: openh264::decoder::Decoder,
}

impl std::fmt::Debug for SubstreamDecoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SubstreamDecoder").finish_non_exhaustive()
    }
}

impl SubstreamDecoder {
    /// # Errors
    ///
    /// [`CvError::NalDecode`] when the codec cannot be initialised.
    pub fn new() -> Result<Self, CvError> {
        Ok(Self {
            inner: openh264::decoder::Decoder::new()
                .map_err(|_| CvError::NalDecode("openh264 decoder init failed"))?,
        })
    }

    /// Feed one Annex-B access unit. Returns the picture it completed when
    /// `keep` is set; with `keep` unset the access unit still advances the
    /// decoder's reference state but no planes are copied out.
    ///
    /// # Errors
    ///
    /// [`CvError::NalDecode`] when the bitstream is corrupt. The decoder
    /// stays usable: the next keyframe resynchronises it.
    pub fn decode(
        &mut self,
        access_unit: &[u8],
        pts: Duration,
        keep: bool,
    ) -> Result<Option<YuvFrame>, CvError> {
        let decoded = self
            .inner
            .decode(access_unit)
            .map_err(|_| CvError::NalDecode("openh264 decode failed"))?;
        let Some(yuv) = decoded else {
            return Ok(None);
        };
        if !keep {
            return Ok(None);
        }
        let (width, height) = yuv.dimensions();
        let (y_stride, u_stride, v_stride) = yuv.strides();
        let (cw, ch) = (width.div_ceil(2), height.div_ceil(2));
        let y = copy_plane(yuv.y(), y_stride, width, height)?;
        let u = copy_plane(yuv.u(), u_stride, cw, ch)?;
        let v = copy_plane(yuv.v(), v_stride, cw, ch)?;
        let (w, h) = (
            u32::try_from(width).map_err(|_| CvError::NalDecode("frame width overflows u32"))?,
            u32::try_from(height).map_err(|_| CvError::NalDecode("frame height overflows u32"))?,
        );
        YuvFrame::from_planes(w, h, y, u, v, pts).map(Some)
    }
}

/// Copy a strided plane into a packed one.
fn copy_plane(src: &[u8], stride: usize, width: usize, height: usize) -> Result<Vec<u8>, CvError> {
    let mut out = Vec::with_capacity(width * height);
    for row in 0..height {
        let start = row * stride;
        let line = src
            .get(start..start + width)
            .ok_or(CvError::NalDecode("decoded plane shorter than its stride"))?;
        out.extend_from_slice(line);
    }
    Ok(out)
}

/// Picks frames at a target rate from a stream's presentation timestamps.
///
/// Admits the first frame, then the first frame at or after each multiple
/// of the interval. A timestamp that runs backwards (a reconnect restarts
/// the stream clock) restarts the schedule rather than starving it.
#[derive(Debug, Clone)]
pub struct FrameSampler {
    interval: Duration,
    next_due: Option<Duration>,
    last_pts: Option<Duration>,
}

impl FrameSampler {
    /// A sampler admitting `fps` frames a second. A non-positive or
    /// non-finite rate admits every frame.
    #[must_use]
    pub fn new(fps: f32) -> Self {
        let interval = if fps.is_finite() && fps > 0.0 {
            Duration::from_secs_f64(1.0 / f64::from(fps))
        } else {
            Duration::ZERO
        };
        Self {
            interval,
            next_due: None,
            last_pts: None,
        }
    }

    /// Sample at `fps` from here on: the next frame is due one new interval
    /// after the last one was, so changing the rate admits no extra frame.
    pub fn set_fps(&mut self, fps: f32) {
        let old = std::mem::replace(&mut self.interval, Self::new(fps).interval);
        self.next_due = self
            .next_due
            .map(|due| (due + self.interval).saturating_sub(old));
    }

    /// Whether the frame at `pts` is analysed.
    pub fn admit(&mut self, pts: Duration) -> bool {
        if self.last_pts.is_some_and(|last| pts < last) {
            self.next_due = None;
        }
        self.last_pts = Some(pts);
        // Cameras stamp frames with jitter, and a source at exactly the
        // target rate would otherwise lose every frame that lands a little
        // early. A quarter interval of slack admits it.
        let slack = self.interval / 4;
        match self.next_due {
            Some(due) if pts + slack < due => false,
            Some(due) => {
                let next = due + self.interval;
                // The schedule stays on its grid, so slack never raises the
                // long-run rate above the target; a gap longer than one
                // interval schedules from this frame, never a burst of
                // catch-up admissions.
                self.next_due = Some(if next <= pts {
                    pts + self.interval
                } else {
                    next
                });
                true
            }
            None => {
                self.next_due = Some(pts + self.interval);
                true
            }
        }
    }
}

/// What [`decode_blocking`] feeds access units to.
pub(crate) trait AccessUnitDecoder: Send + 'static {
    fn decode(
        &mut self,
        access_unit: &[u8],
        pts: Duration,
        keep: bool,
    ) -> Result<Option<YuvFrame>, CvError>;
}

impl AccessUnitDecoder for SubstreamDecoder {
    fn decode(
        &mut self,
        access_unit: &[u8],
        pts: Duration,
        keep: bool,
    ) -> Result<Option<YuvFrame>, CvError> {
        SubstreamDecoder::decode(self, access_unit, pts, keep)
    }
}

/// Decode one access unit on a blocking thread, handing the decoder back.
/// A decoder that panics is replaced by `rebuild`, so the camera resumes
/// at its next keyframe instead of losing analysis; the access unit counts
/// as a decode failure. Panics unwind in every profile (adr/0054).
pub(crate) async fn decode_blocking<D: AccessUnitDecoder>(
    camera_id: CameraId,
    mut decoder: Box<D>,
    access_unit: bytes::Bytes,
    pts: Duration,
    keep: bool,
    rebuild: impl FnOnce() -> Option<Box<D>>,
) -> (Option<Box<D>>, Result<Option<YuvFrame>, CvError>) {
    let decoded = tokio::task::spawn_blocking(move || {
        let out = decoder.decode(&access_unit, pts, keep);
        (decoder, out)
    })
    .await;
    match decoded {
        Ok((decoder, out)) => (Some(decoder), out),
        Err(e) => {
            warn!(camera_id = %camera_id, error = %e, "substream decoder panicked; rebuilding");
            (rebuild(), Err(CvError::NalDecode("decoder panicked")))
        }
    }
}

#[cfg(test)]
mod tests;
