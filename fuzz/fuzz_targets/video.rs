//! A camera's H.264 or H.265: its decoder record and its access units, read
//! as ingest reads them and then muxed.

#![no_main]

use std::hint::black_box;
use std::pin::pin;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use bytes::Bytes;
use falcon_media::{
    FrameKind, MediaFrame, Mp4SegmentMuxer, ParameterSets, SegmentMuxer, StreamParameters,
    VideoCodec, codec_info_from_init, h265, init_video_codec, nal, sps,
};
use libfuzzer_sys::fuzz_target;

/// The muxer's futures never wait.
fn ready<T>(future: impl Future<Output = T>) -> T {
    match pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(value) => value,
        Poll::Pending => unreachable!("the muxer waited"),
    }
}

fn mux(codec: VideoCodec, sets: ParameterSets, access_unit: Bytes) {
    for set in &sets.sps {
        let _ = black_box(sps::parse_video_profile(codec, set));
    }
    let params = StreamParameters {
        video_codec: Some(codec),
        sps: sets.sps,
        pps: sets.pps,
        vps: sets.vps,
        ..StreamParameters::default()
    };
    let frame = MediaFrame {
        is_keyframe: nal::access_unit_is_keyframe(codec, &access_unit),
        payload: access_unit,
        kind: FrameKind::Video(codec),
        pts: Duration::ZERO,
        dts: Duration::ZERO,
        received_at: jiff::Timestamp::UNIX_EPOCH,
    };
    let muxer = Mp4SegmentMuxer::new();
    if let Ok(init) = ready(muxer.init_segment(&params)) {
        let _ = black_box(codec_info_from_init(&init));
        let _ = black_box(init_video_codec(&init));
    }
    let _ = black_box(ready(muxer.build_segment(
        &params,
        &[frame],
        Duration::from_secs(1),
    )));
}

// The first byte picks the codec and how the rest is split: a decoder
// record, then an access unit.
fuzz_target!(|data: &[u8]| {
    let Some((&pick, data)) = data.split_first() else {
        return;
    };
    let codec = if pick & 1 == 0 {
        VideoCodec::H264
    } else {
        VideoCodec::H265
    };
    let (record, unit) = data.split_at(data.len().min(usize::from(pick >> 1)));

    let mut sets = ParameterSets::default();
    match codec {
        VideoCodec::H264 => (sets.sps, sets.pps) = nal::parse_avcc_parameter_sets(record),
        VideoCodec::H265 => {
            (sets.vps, sets.sps, sets.pps) = h265::parse_hvcc_parameter_sets(record);
        }
    }
    // As the camera sent it, and as Annex B when it is not that already.
    let raw = Bytes::copy_from_slice(unit);
    let converted = nal::avc_to_annex_b(unit).ok();
    for unit in [Some(raw), converted].into_iter().flatten() {
        let inband = nal::extract_inband_parameter_sets(codec, &unit);
        mux(codec, inband.unwrap_or_else(|| sets.clone()), unit);
    }
});
