//! Frames and playlist reading for the live path's tests.

#![allow(clippy::unwrap_used)]

use std::time::Duration;

use bytes::Bytes;
use falcon_media::fixtures::h265;
use falcon_media::{FrameKind, MediaFrame, StreamParameters, VideoCodec};
use jiff::Timestamp;

fn annexb(nal: &[u8]) -> Bytes {
    [&[0, 0, 0, 1], nal].concat().into()
}

pub(crate) fn params() -> StreamParameters {
    StreamParameters {
        video_codec: Some(VideoCodec::H265),
        vps: vec![annexb(&h265::VPS)],
        sps: vec![annexb(&h265::SPS)],
        pps: vec![annexb(&h265::PPS)],
        ..StreamParameters::default()
    }
}

/// A frame `ms` after a fixed instant, on both clocks.
pub(crate) fn video(ms: u64, is_keyframe: bool) -> MediaFrame {
    let base: Timestamp = "2026-01-01T00:00:00Z".parse().unwrap();
    let at = Duration::from_millis(ms);
    // An IDR slice, or one that refers to it.
    let nal = if is_keyframe {
        [0x28, 1, 0xaf]
    } else {
        [0x02, 1, 0xaf]
    };
    MediaFrame {
        payload: annexb(&nal),
        kind: FrameKind::Video(VideoCodec::H265),
        pts: at,
        dts: at,
        is_keyframe,
        received_at: base + at,
    }
}

/// The number a playlist's tag carries.
pub(crate) fn tag(playlist: &str, name: &str) -> u64 {
    playlist
        .lines()
        .find_map(|line| line.strip_prefix(name))
        .unwrap()
        .parse()
        .unwrap()
}
