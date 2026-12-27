//! Real H.264 test streams, encoded in-process with `openh264` so the
//! analysis tests decode genuine P-frames rather than fixture keyframes.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use openh264::OpenH264API;
use openh264::encoder::{Encoder, EncoderConfig};
use openh264::formats::YUVBuffer;

/// A grey background with a bright `side` x `side` square whose top-left
/// corner is `square(i)` in frame `i`; `None` draws no square. The first
/// access unit is a keyframe with its parameter sets in-band.
pub fn moving_square_stream(
    width: usize,
    height: usize,
    frames: usize,
    side: usize,
    square: impl Fn(usize) -> Option<(usize, usize)>,
) -> Vec<Vec<u8>> {
    let config = EncoderConfig::new().skip_frames(false);
    let mut encoder = Encoder::with_api_config(OpenH264API::from_source(), config).unwrap();
    (0..frames)
        .map(|i| {
            let mut yuv = vec![128u8; width * height * 3 / 2];
            for (row, line) in yuv[..width * height].chunks_mut(width).enumerate() {
                // A static texture so the background encodes like a scene.
                for (col, px) in line.iter_mut().enumerate() {
                    *px = 60 + ((row / 8 + col / 8) % 2) as u8 * 40;
                }
            }
            if let Some((x, y)) = square(i) {
                for row in y..(y + side).min(height) {
                    for col in x..(x + side).min(width) {
                        yuv[row * width + col] = 235;
                    }
                }
            }
            let buffer = YUVBuffer::from_vec(yuv, width, height);
            encoder.encode(&buffer).unwrap().to_vec()
        })
        .collect()
}
