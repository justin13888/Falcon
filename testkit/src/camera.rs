//! Camera and frame fixtures: a [`Camera`] DB-row builder, synthetic H.264
//! Annex-B access units with a controlled keyframe cadence, and a preconfigured
//! [`SyntheticCameraIngest`]. Serves recorder / muxer / keyframe-tee / decoder
//! tests that need realistic frame bytes without a live camera.

use std::time::Duration;

use bytes::Bytes;
use falcon_core::{CameraId, CameraState};
use falcon_db::Camera;
use falcon_ingest::SyntheticCameraIngest;
use falcon_media::{FrameKind, MediaFrame, StreamParameters, VideoCodec};
use jiff::Timestamp;

/// H.264 Annex-B start code (`0x00000001`).
const START_CODE: [u8; 4] = [0x00, 0x00, 0x00, 0x01];
/// IDR slice NAL header byte (nal_ref_idc = 3, nal_unit_type = 5). Marks a
/// keyframe: `stream::access_unit_is_keyframe` recognises it.
const NAL_IDR: u8 = 0x65;
/// Non-IDR coded slice NAL header byte (nal_ref_idc = 2, nal_unit_type = 1).
const NAL_NON_IDR: u8 = 0x41;
/// SPS NAL header byte (nal_unit_type = 7).
const NAL_SPS: u8 = 0x67;
/// PPS NAL header byte (nal_unit_type = 8).
const NAL_PPS: u8 = 0x68;

fn annexb_nal(header: u8, body: &[u8]) -> Bytes {
    let mut buf = Vec::with_capacity(START_CODE.len() + 1 + body.len());
    buf.extend_from_slice(&START_CODE);
    buf.push(header);
    buf.extend_from_slice(body);
    Bytes::from(buf)
}

/// An Annex-B IDR (keyframe) access unit carrying `body` as slice payload.
#[must_use]
pub fn idr_access_unit(body: &[u8]) -> Bytes {
    annexb_nal(NAL_IDR, body)
}

/// An Annex-B non-IDR (delta / P-slice) access unit carrying `body`.
#[must_use]
pub fn non_idr_access_unit(body: &[u8]) -> Bytes {
    annexb_nal(NAL_NON_IDR, body)
}

/// A minimal Annex-B SPS NAL.
#[must_use]
pub fn sps() -> Bytes {
    annexb_nal(NAL_SPS, &[0x42, 0x00, 0x1f])
}

/// A minimal Annex-B PPS NAL.
#[must_use]
pub fn pps() -> Bytes {
    annexb_nal(NAL_PPS, &[0xce, 0x3c, 0x80])
}

/// [`StreamParameters`] carrying the fixture SPS/PPS, for muxer/init-segment
/// tests.
#[must_use]
pub fn stream_parameters() -> StreamParameters {
    StreamParameters {
        video_codec: Some(VideoCodec::H264),
        sps: vec![sps()],
        pps: vec![pps()],
        vps: Vec::new(),
        width: Some(1280),
        height: Some(720),
        framerate: Some(30.0),
        audio: None,
    }
}

/// A single [`MediaFrame`] carrying an Annex-B access unit; `keyframe` selects
/// an IDR or a delta slice and sets the `is_keyframe` flag to match.
#[must_use]
pub fn media_frame(sequence: u32, keyframe: bool) -> MediaFrame {
    let body = sequence.to_be_bytes();
    let payload = if keyframe {
        idr_access_unit(&body)
    } else {
        non_idr_access_unit(&body)
    };
    let pts = Duration::from_millis(u64::from(sequence) * 33);
    MediaFrame {
        payload,
        kind: FrameKind::Video(VideoCodec::H264),
        pts,
        dts: pts,
        is_keyframe: keyframe,
        received_at: Timestamp::now(),
    }
}

/// `count` access units with a keyframe every `keyframe_every` frames (frame 0
/// is always a keyframe). Panics if `keyframe_every` is zero.
#[must_use]
pub fn access_units(count: u32, keyframe_every: u32) -> Vec<MediaFrame> {
    assert!(keyframe_every > 0, "keyframe_every must be non-zero");
    (0..count)
        .map(|seq| media_frame(seq, seq % keyframe_every == 0))
        .collect()
}

/// A [`SyntheticCameraIngest`] preconfigured with a fast frame interval, a
/// keyframe every 10 frames, and 80 total frames — the cadence the recorder
/// end-to-end test drives.
#[must_use]
pub fn synthetic_ingest(camera_id: CameraId) -> SyntheticCameraIngest {
    SyntheticCameraIngest::new(camera_id)
        .with_frame_interval(Duration::from_millis(2))
        .with_keyframe_every(10)
        .with_total_frames(80)
}

/// A healthy [`Camera`] DB row with the given id and display name. Its
/// timestamps are `Timestamp::now()` and its URL is a `synthetic://` placeholder.
#[must_use]
pub fn camera_row(id: CameraId, name: impl Into<String>) -> Camera {
    let now = Timestamp::now();
    Camera {
        id,
        name: name.into(),
        url: "synthetic://test".into(),
        transport: "tcp".into(),
        state: CameraState::Healthy,
        state_detail: None,
        created_at: now,
        updated_at: now,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn access_units_have_the_requested_keyframe_cadence() {
        let frames = access_units(10, 5);
        assert_eq!(frames.len(), 10);
        let keyframes: Vec<usize> = frames
            .iter()
            .enumerate()
            .filter(|(_, f)| f.is_keyframe)
            .map(|(i, _)| i)
            .collect();
        assert_eq!(keyframes, vec![0, 5]);
    }

    #[test]
    fn idr_and_delta_units_carry_the_right_nal_header() {
        // Byte 4 is the NAL header (after the 4-byte start code).
        assert_eq!(idr_access_unit(b"x")[4], NAL_IDR);
        assert_eq!(non_idr_access_unit(b"x")[4], NAL_NON_IDR);
    }

    #[test]
    fn stream_parameters_expose_sps_pps() {
        let params = stream_parameters();
        assert_eq!(params.sps.len(), 1);
        assert_eq!(params.pps.len(), 1);
        assert_eq!(params.video_codec, Some(VideoCodec::H264));
    }

    #[test]
    fn camera_row_is_healthy() {
        let cam = camera_row(CameraId::new(), "front");
        assert_eq!(cam.name, "front");
        assert_eq!(cam.state, CameraState::Healthy);
    }
}
