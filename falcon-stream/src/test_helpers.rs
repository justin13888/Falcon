//! Test-only helpers shared across unit tests in this crate.
//!
//! Not part of the public API; gated behind `#[cfg(test)]` so it's only
//! compiled into the test binary.

#![cfg(test)]
#![allow(clippy::unwrap_used)]

use falcon_core::{CameraId, CameraState};
use falcon_db::{Camera, CameraRepo};
use jiff::Timestamp;

/// Real H.265 parameter sets for ingest tests, captured from an x265 encode
/// of a 320x240 test pattern (`ffmpeg -f lavfi -i testsrc2=size=320x240 -c:v
/// libx265 -f hevc`). Bare NALs, no start codes. Checked in as constants so
/// tests stay hermetic and the bytes are honest — hand-typed "parameter sets"
/// would not survive a real parser.
pub(crate) mod h265 {
    /// Video Parameter Set (`nal_unit_type` 32).
    pub(crate) const VPS: [u8; 24] = [
        0x40, 0x01, 0x0c, 0x01, 0xff, 0xff, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00,
        0x03, 0x00, 0x00, 0x03, 0x00, 0x3c, 0x95, 0x98, 0x09,
    ];
    /// Sequence Parameter Set (`nal_unit_type` 33).
    pub(crate) const SPS: [u8; 42] = [
        0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00,
        0x03, 0x00, 0x3c, 0xa0, 0x0a, 0x08, 0x0f, 0x16, 0x59, 0x59, 0xa4, 0x93, 0x2b, 0xc0, 0x5a,
        0x02, 0x00, 0x00, 0x03, 0x00, 0x02, 0x00, 0x00, 0x03, 0x00, 0x32, 0x10,
    ];
    /// Picture Parameter Set (`nal_unit_type` 34).
    pub(crate) const PPS: [u8; 7] = [0x44, 0x01, 0xc1, 0x72, 0xb4, 0x62, 0x40];
    /// First bytes of the matching IDR_N_LP slice (`nal_unit_type` 20).
    pub(crate) const IDR_HEAD: [u8; 8] = [0x28, 0x01, 0xaf, 0x1d, 0x20, 0xbc, 0x2c, 0xb2];
}

pub(crate) async fn insert_camera<R: CameraRepo>(repo: &R, id: CameraId) {
    let cam = Camera {
        id,
        name: format!("camera-{id}"),
        url: "synthetic://".into(),
        transport: "tcp".into(),
        state: CameraState::Healthy,
        state_detail: None,
        created_at: Timestamp::now(),
        updated_at: Timestamp::now(),
    };
    repo.create(&cam).await.unwrap();
}
