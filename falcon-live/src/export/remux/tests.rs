//! The remuxer against fMP4 from the production muxer, checked by a demuxer
//! written here from ISO/IEC 14496-12 alone: it shares no code with the
//! remuxer, so a bug the two share cannot hide.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::num::NonZeroU32;
use std::time::Duration;

use bytes::{BufMut as _, Bytes, BytesMut};
use falcon_media::{
    AudioCodec, AudioParameters, FrameKind, MediaFrame, Mp4SegmentMuxer, PcmLaw, SegmentMuxer,
    StreamParameters, VideoCodec,
};
use proptest::prelude::*;

use super::*;

// ---------------------------------------------------------------------------
// An independent demuxer
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
struct DSample {
    data: Vec<u8>,
    duration: u32,
    cto: i32,
    sync: bool,
    /// 1-based sample entry.
    entry: u32,
}

#[derive(Debug, Clone)]
struct DTrack {
    id: u32,
    handler: [u8; 4],
    timescale: u32,
    mdhd_duration: u64,
    tkhd_duration: u64,
    entries: Vec<Vec<u8>>,
    /// The empty edit's length in movie ticks, when the track starts late.
    empty_edit: u64,
    samples: Vec<DSample>,
}

#[derive(Debug)]
struct Demuxed {
    movie_timescale: u32,
    movie_duration: u64,
    tracks: Vec<DTrack>,
}

fn be32(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(b[at..at + 4].try_into().unwrap())
}

fn be64(b: &[u8], at: usize) -> u64 {
    u64::from_be_bytes(b[at..at + 8].try_into().unwrap())
}

/// `(type, body start, body end)` of each box in `b[from..to]`, asserting
/// they tile it exactly.
fn walk(b: &[u8], from: usize, to: usize) -> Vec<([u8; 4], usize, usize)> {
    let mut out = Vec::new();
    let mut at = from;
    while at < to {
        let size = be32(b, at) as usize;
        let kind: [u8; 4] = b[at + 4..at + 8].try_into().unwrap();
        let (header, size) = if size == 1 {
            (16, usize::try_from(be64(b, at + 8)).unwrap())
        } else {
            (8, size)
        };
        assert!(size >= header, "box {kind:?} smaller than its header");
        assert!(at + size <= to, "box {kind:?} overruns its parent");
        out.push((kind, at + header, at + size));
        at += size;
    }
    assert_eq!(at, to, "boxes do not tile their parent");
    out
}

fn find(b: &[u8], from: usize, to: usize, kind: &[u8; 4]) -> Option<(usize, usize)> {
    walk(b, from, to)
        .into_iter()
        .find(|(k, _, _)| k == kind)
        .map(|(_, s, e)| (s, e))
}

fn req(b: &[u8], from: usize, to: usize, kind: &[u8; 4]) -> (usize, usize) {
    find(b, from, to, kind).unwrap_or_else(|| panic!("missing {}", String::from_utf8_lossy(kind)))
}

/// Demux a progressive MP4, asserting its structure on the way: `ftyp`,
/// `moov`, `mdat` and nothing else; every table's count agrees; every
/// sample lies in the `mdat` payload; and the samples tile the payload
/// exactly, with no byte unclaimed or claimed twice.
fn demux(b: &[u8]) -> Demuxed {
    let top = walk(b, 0, b.len());
    let kinds: Vec<[u8; 4]> = top.iter().map(|t| t.0).collect();
    assert_eq!(
        kinds,
        vec![*b"ftyp", *b"moov", *b"mdat"],
        "top-level layout"
    );
    let (_, moov_s, moov_e) = top[1];
    let (_, mdat_s, mdat_e) = top[2];

    let (mvhd_s, _) = req(b, moov_s, moov_e, b"mvhd");
    assert_eq!(b[mvhd_s], 1, "mvhd version");
    let movie_timescale = be32(b, mvhd_s + 20);
    let movie_duration = be64(b, mvhd_s + 24);

    let mut claimed: Vec<(usize, usize)> = Vec::new();
    let mut tracks = Vec::new();
    for (kind, ts, te) in walk(b, moov_s, moov_e) {
        if &kind != b"trak" {
            continue;
        }
        let (tkhd, _) = req(b, ts, te, b"tkhd");
        assert_eq!(b[tkhd], 1, "tkhd version");
        assert_eq!(
            be32(b, tkhd) & 0x7,
            0x7,
            "track enabled, in movie, in preview"
        );
        let id = be32(b, tkhd + 20);
        let tkhd_duration = be64(b, tkhd + 28);
        let empty_edit = find(b, ts, te, b"edts").map_or(0, |(es, ee)| {
            let (elst, _) = req(b, es, ee, b"elst");
            assert_eq!(b[elst], 1, "elst version");
            assert_eq!(be32(b, elst + 4), 2, "an empty edit and the media");
            assert_eq!(be64(b, elst + 16), u64::MAX, "first edit is empty");
            assert_eq!(be64(b, elst + 36), 0, "media starts at its start");
            be64(b, elst + 8)
        });
        let (ms, me) = req(b, ts, te, b"mdia");
        let (mdhd, _) = req(b, ms, me, b"mdhd");
        assert_eq!(b[mdhd], 1, "mdhd version");
        let timescale = be32(b, mdhd + 20);
        let mdhd_duration = be64(b, mdhd + 24);
        let (hdlr, _) = req(b, ms, me, b"hdlr");
        let handler: [u8; 4] = b[hdlr + 8..hdlr + 12].try_into().unwrap();
        let (ns, ne) = req(b, ms, me, b"minf");
        let (ss, se) = req(b, ns, ne, b"stbl");

        let (stsd, stsd_e) = req(b, ss, se, b"stsd");
        let entry_count = be32(b, stsd + 4) as usize;
        let entries: Vec<Vec<u8>> = walk(b, stsd + 8, stsd_e)
            .into_iter()
            .map(|(_, s, e)| b[s - 8..e].to_vec())
            .collect();
        assert_eq!(entries.len(), entry_count, "stsd entry_count");

        let (stts, _) = req(b, ss, se, b"stts");
        let mut durations = Vec::new();
        for i in 0..be32(b, stts + 4) as usize {
            let at = stts + 8 + i * 8;
            durations.extend(std::iter::repeat_n(be32(b, at + 4), be32(b, at) as usize));
        }
        let n = durations.len();

        let ctos: Vec<i32> = find(b, ss, se, b"ctts").map_or(vec![0; n], |(c, _)| {
            let mut v = Vec::new();
            for i in 0..be32(b, c + 4) as usize {
                let at = c + 8 + i * 8;
                v.extend(std::iter::repeat_n(
                    be32(b, at + 4) as i32,
                    be32(b, at) as usize,
                ));
            }
            v
        });
        assert_eq!(ctos.len(), n, "ctts covers every sample");

        let sync: Vec<bool> = find(b, ss, se, b"stss").map_or(vec![true; n], |(s, _)| {
            let mut v = vec![false; n];
            for i in 0..be32(b, s + 4) as usize {
                let number = be32(b, s + 8 + i * 4) as usize;
                assert!((1..=n).contains(&number), "stss names a sample that exists");
                v[number - 1] = true;
            }
            v
        });

        let (stsz, _) = req(b, ss, se, b"stsz");
        let uniform = be32(b, stsz + 4);
        assert_eq!(be32(b, stsz + 8) as usize, n, "stsz sample_count");
        let sizes: Vec<u32> = if uniform == 0 {
            (0..n).map(|i| be32(b, stsz + 12 + i * 4)).collect()
        } else {
            vec![uniform; n]
        };

        let offsets: Vec<u64> = if let Some((c, _)) = find(b, ss, se, b"co64") {
            (0..be32(b, c + 4) as usize)
                .map(|i| be64(b, c + 8 + i * 8))
                .collect()
        } else {
            let (c, _) = req(b, ss, se, b"stco");
            (0..be32(b, c + 4) as usize)
                .map(|i| u64::from(be32(b, c + 8 + i * 4)))
                .collect()
        };

        let (stsc, _) = req(b, ss, se, b"stsc");
        let rows: Vec<(u32, u32, u32)> = (0..be32(b, stsc + 4) as usize)
            .map(|i| {
                let at = stsc + 8 + i * 12;
                (be32(b, at), be32(b, at + 4), be32(b, at + 8))
            })
            .collect();
        assert_eq!(rows.first().map(|r| r.0), Some(1), "stsc starts at chunk 1");

        let mut samples = Vec::with_capacity(n);
        for (chunk, &offset) in offsets.iter().enumerate() {
            let number = u32::try_from(chunk + 1).unwrap();
            let &(_, per_chunk, entry) = rows.iter().rev().find(|r| r.0 <= number).unwrap();
            assert!(
                (1..=entry_count as u32).contains(&entry),
                "stsc names a sample entry that exists"
            );
            let mut at = usize::try_from(offset).unwrap();
            for _ in 0..per_chunk {
                let i = samples.len();
                assert!(i < n, "stsc describes more samples than stsz");
                let size = sizes[i] as usize;
                assert!(at >= mdat_s && at + size <= mdat_e, "sample inside mdat");
                claimed.push((at, at + size));
                samples.push(DSample {
                    data: b[at..at + size].to_vec(),
                    duration: durations[i],
                    cto: ctos[i],
                    sync: sync[i],
                    entry,
                });
                at += size;
            }
        }
        assert_eq!(samples.len(), n, "stsc describes every sample");
        assert_eq!(
            mdhd_duration,
            samples.iter().map(|s| u64::from(s.duration)).sum::<u64>(),
            "mdhd duration is the sum of sample durations"
        );
        tracks.push(DTrack {
            id,
            handler,
            timescale,
            mdhd_duration,
            tkhd_duration,
            entries,
            empty_edit,
            samples,
        });
    }
    claimed.sort_unstable();
    let mut at = mdat_s;
    for (s, e) in claimed {
        assert_eq!(s, at, "mdat bytes claimed by no sample, or by two");
        at = e;
    }
    assert_eq!(at, mdat_e, "mdat tail claimed by no sample");
    Demuxed {
        movie_timescale,
        movie_duration,
        tracks,
    }
}

/// Every NAL in a video sample is 4-byte length prefixed and they fill it.
fn assert_length_prefixed(sample: &[u8]) {
    let mut at = 0;
    while at < sample.len() {
        let len = be32(sample, at) as usize;
        assert!(len > 0 && at + 4 + len <= sample.len(), "NAL length");
        at += 4 + len;
    }
    assert_eq!(at, sample.len());
}

// ---------------------------------------------------------------------------
// Footage from the production muxer
// ---------------------------------------------------------------------------

fn annexb(header: u8, body: &[u8]) -> Bytes {
    let mut buf = BytesMut::with_capacity(5 + body.len());
    buf.put_u32(1);
    buf.put_u8(header);
    buf.put_slice(body);
    buf.freeze()
}

fn params(sps_tail: u8, audio: bool, sample_rate: u32) -> StreamParameters {
    StreamParameters {
        video_codec: Some(VideoCodec::H264),
        sps: vec![annexb(0x67, &[0x42, 0x00, 0x1f, sps_tail])],
        pps: vec![annexb(0x68, &[0xce, 0x3c, 0x80])],
        vps: Vec::new(),
        width: Some(1280),
        height: Some(720),
        framerate: Some(30.0),
        audio: audio.then(|| AudioParameters {
            codec: AudioCodec::Pcm,
            sample_rate,
            channels: 1,
            audio_specific_config: Bytes::new(),
            frame_length: None,
            law: Some(PcmLaw::Ulaw),
        }),
    }
}

/// A frame at least this long is a keyframe wherever it is in its fragment.
const KEYFRAME_SIZE: usize = 100;

/// One fragment's worth of footage: video frames 33 ms apart, each `sizes`
/// long, a keyframe first and at every [`KEYFRAME_SIZE`]; and, with audio,
/// 20 ms of G.711 per 20 ms of the first `audio_ms`, at the recording's
/// `audio_rate`.
#[derive(Debug, Clone)]
pub(crate) struct Fragment {
    sizes: Vec<usize>,
    /// The first frame is no keyframe, as when the recorder cuts at its
    /// maximum length before one arrives.
    mid_gop: bool,
    audio_ms: u64,
}

/// One recording: its parameter sets and its fragments.
#[derive(Debug, Clone)]
pub(crate) struct Recording {
    sps_tail: u8,
    audio: bool,
    /// The audio sample rate, which is the audio track's timescale.
    audio_rate: u32,
    fragments: Vec<Fragment>,
}

/// What the muxer was given for one track, to compare the demuxed samples
/// against.
#[derive(Debug, Default, Clone)]
struct Expected {
    video: Vec<(Vec<u8>, bool)>,
    audio: Vec<Vec<u8>>,
}

pub(crate) struct Footage {
    pub(crate) inits: Vec<Bytes>,
    /// `(recording, fragment bytes)` in media order.
    pub(crate) fragments: Vec<(usize, Bytes)>,
    /// Video frames in each fragment, parallel to `fragments`.
    video_frames: Vec<usize>,
    expected: Expected,
}

fn record(recordings: &[Recording]) -> Footage {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(recorded(recordings))
}

/// Run `recordings` through the production muxer.
pub(crate) async fn recorded(recordings: &[Recording]) -> Footage {
    let muxer = Mp4SegmentMuxer::new();
    let mut inits = Vec::new();
    let mut fragments = Vec::new();
    let mut video_frames = Vec::new();
    let mut expected = Expected::default();
    let mut frame_no = 0u64;
    for (r, rec) in recordings.iter().enumerate() {
        let p = params(rec.sps_tail, rec.audio, rec.audio_rate);
        inits.push(muxer.init_segment(&p).await.unwrap());
        // Each recording restarts its clock, as a new ingest session does.
        let mut t = 0u64;
        for frag in &rec.fragments {
            let mut frames = Vec::new();
            let start_ms = t;
            for (i, &size) in frag.sizes.iter().enumerate() {
                let key = (i == 0 && !frag.mid_gop) || size >= KEYFRAME_SIZE;
                // No zero byte: Annex-B parsing would read zeros as a
                // start code or trailing padding and change the NALs.
                let body: Vec<u8> = (0..size)
                    .map(|j| ((frame_no as usize + j) % 255 + 1) as u8)
                    .collect();
                frame_no += 1;
                let payload = annexb(if key { 0x65 } else { 0x41 }, &body);
                let mut avcc = u32::try_from(size + 1).unwrap().to_be_bytes().to_vec();
                avcc.extend_from_slice(&payload[4..]);
                expected.video.push((avcc, key));
                let pts = Duration::from_millis(t);
                frames.push(MediaFrame {
                    payload,
                    kind: FrameKind::Video(VideoCodec::H264),
                    pts,
                    dts: pts,
                    is_keyframe: key,
                    received_at: jiff::Timestamp::now(),
                });
                t += 33;
            }
            if rec.audio {
                let mut a = 0;
                while a < frag.audio_ms {
                    // One byte per sample: 20 ms is a fiftieth of the rate.
                    let len = usize::try_from(rec.audio_rate / 50).unwrap();
                    let payload: Bytes = vec![(a / 20) as u8; len].into();
                    expected.audio.push(payload.to_vec());
                    let at = Duration::from_millis(start_ms + a);
                    frames.push(MediaFrame {
                        payload,
                        kind: FrameKind::Audio(AudioCodec::Pcm),
                        pts: at,
                        dts: at,
                        is_keyframe: true,
                        received_at: jiff::Timestamp::now(),
                    });
                    a += 20;
                }
                frames.sort_by_key(|f| f.dts);
            }
            let span = Duration::from_millis(t - start_ms);
            let bytes = muxer.build_segment(&p, &frames, span).await.unwrap();
            fragments.push((r, bytes));
            video_frames.push(frag.sizes.len());
        }
    }
    Footage {
        inits,
        fragments,
        video_frames,
        expected,
    }
}

/// Remux `footage` and assemble the file the way a download does: the
/// header, then each chunk's bytes copied out of its fragment.
fn export(footage: &Footage) -> Vec<u8> {
    export_as(footage, None)
}

/// [`export`], as a `timelapse`.
fn export_as(footage: &Footage, timelapse: Option<Timelapse>) -> Vec<u8> {
    try_export_as(footage, timelapse).expect("something to lay out")
}

/// [`export_as`], or `None` when nothing was laid out.
fn try_export_as(footage: &Footage, timelapse: Option<Timelapse>) -> Option<Vec<u8>> {
    let mut builder = ClipBuilder::new(timelapse);
    let mut current = None;
    for (i, (r, bytes)) in footage.fragments.iter().enumerate() {
        if current != Some(*r) {
            builder.begin_recording(&Init::parse(&footage.inits[*r]).unwrap());
            current = Some(*r);
        }
        builder.add_fragment(i, bytes).unwrap();
    }
    let layout = builder.finish(jiff::Timestamp::UNIX_EPOCH)?;
    let mut file = layout.header.to_vec();
    for (c, start) in layout.chunks.iter().zip(&layout.starts) {
        assert_eq!(*start, file.len() as u64, "chunk starts where the file is");
        let frag = &footage.fragments[c.fragment].1;
        file.extend_from_slice(&frag[c.offset as usize..(c.offset + c.len) as usize]);
    }
    assert_eq!(file.len() as u64, layout.len);
    Some(file)
}

fn video(d: &Demuxed) -> &DTrack {
    d.tracks.iter().find(|t| &t.handler == b"vide").unwrap()
}

fn audio(d: &Demuxed) -> Option<&DTrack> {
    d.tracks.iter().find(|t| &t.handler == b"soun")
}

fn one(sizes: &[usize]) -> Recording {
    video_only(&[sizes])
}

/// A video-only recording with one fragment per entry of `fragments`, each
/// the frame sizes it holds.
pub(crate) fn video_only(fragments: &[&[usize]]) -> Recording {
    Recording {
        sps_tail: 0,
        audio: false,
        audio_rate: 8000,
        fragments: fragments
            .iter()
            .map(|sizes| Fragment {
                sizes: sizes.to_vec(),
                mid_gop: false,
                audio_ms: 0,
            })
            .collect(),
    }
}

/// Assert `file` is a well-formed progressive MP4 holding exactly the
/// video samples of `footage`'s fragments `kept`, in order.
pub(crate) fn assert_holds(file: &[u8], footage: &Footage, kept: &[usize]) {
    let d = demux(file);
    let got: Vec<Vec<u8>> = video(&d).samples.iter().map(|s| s.data.clone()).collect();
    // Frames are numbered across all fragments; pick the kept ones.
    let mut want = Vec::new();
    let mut at = 0;
    for (i, &frames) in footage.video_frames.iter().enumerate() {
        if kept.contains(&i) {
            want.extend(
                footage.expected.video[at..at + frames]
                    .iter()
                    .map(|(d, _)| d.clone()),
            );
        }
        at += frames;
    }
    assert_eq!(got, want);
}

/// How long each frame of the footage lasts.
const FRAME_MS: u64 = 33;

impl Footage {
    /// The video frames before the first keyframe, which no timelapse can
    /// show.
    fn lead_in(&self) -> usize {
        let video = &self.expected.video;
        video.iter().take_while(|(_, key)| !key).count()
    }

    /// Each keyframe's sample bytes and when it was recorded, in
    /// milliseconds of footage after the first keyframe.
    fn keyframes(&self) -> Vec<(u64, Vec<u8>)> {
        (0u64..)
            .zip(&self.expected.video[self.lead_in()..])
            .filter(|(_, (_, key))| *key)
            .map(|(i, (data, _))| (i * FRAME_MS, data.clone()))
            .collect()
    }
}

pub(crate) fn speed(times: u32) -> Timelapse {
    Timelapse::Speed(NonZeroU32::new(times).unwrap())
}

fn seconds(s: u32) -> Timelapse {
    Timelapse::Seconds(NonZeroU32::new(s).unwrap())
}

/// Assert `file` is a timelapse of `footage`: one video track of sync
/// samples alone, each a recorded keyframe byte for byte, whose timestamps
/// rise by at least a 25th of a second. Returns each frame's data and its
/// start and duration in milliseconds.
fn timelapse_frames(file: &[u8], footage: &Footage) -> Vec<(Vec<u8>, u64, u64)> {
    let d = demux(file);
    assert_eq!(d.tracks.len(), 1, "no audio");
    let v = video(&d);
    assert_eq!(v.timescale, 1000);
    assert_eq!(v.empty_edit, 0);
    assert_eq!(d.movie_duration, v.mdhd_duration);
    let keyframes = footage.keyframes();
    let mut at = 0u64;
    let mut frames = Vec::new();
    for s in &v.samples {
        assert!(s.sync, "sync samples only");
        assert_eq!(s.cto, 0);
        assert!(s.duration >= 40, "at most 25 fps: {} ms", s.duration);
        assert!(keyframes.iter().any(|(_, data)| *data == s.data));
        let duration = u64::from(s.duration);
        frames.push((s.data.clone(), at, duration));
        at += duration;
    }
    frames
}

/// Assert `file` is a timelapse showing every keyframe of `footage`.
pub(crate) fn assert_shows_every_keyframe(file: &[u8], footage: &Footage) {
    let got: Vec<Vec<u8>> = timelapse_frames(file, footage)
        .into_iter()
        .map(|(data, ..)| data)
        .collect();
    let want: Vec<Vec<u8>> = footage.keyframes().into_iter().map(|(_, d)| d).collect();
    assert_eq!(got, want);
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn one_fragment_becomes_a_progressive_mp4_with_the_same_samples() {
    let footage = record(&[one(&[40, 10, 12, 9])]);
    let d = demux(&export(&footage));
    assert_eq!(d.movie_timescale, 1000);
    assert_eq!(d.tracks.len(), 1);
    let v = video(&d);
    assert_eq!(v.id, 1);
    assert_eq!(v.timescale, 90_000);
    let got: Vec<(Vec<u8>, bool)> = v.samples.iter().map(|s| (s.data.clone(), s.sync)).collect();
    assert_eq!(got, footage.expected.video);
    for s in &v.samples {
        assert_length_prefixed(&s.data);
        assert_eq!(s.duration, 33 * 90, "33 ms at 90 kHz");
        assert_eq!(s.entry, 1);
    }
    assert_eq!(v.entries.len(), 1);
    assert_eq!(&v.entries[0][4..8], b"avc1");
    // 4 samples of 33 ms.
    assert_eq!(d.movie_duration, 132);
    assert_eq!(v.tkhd_duration, 132);
    assert_eq!(v.mdhd_duration, 4 * 33 * 90);
}

#[test]
fn fragments_play_back_to_back_and_every_keyframe_is_a_sync_sample() {
    let rec = Recording {
        sps_tail: 0,
        audio: false,
        audio_rate: 8000,
        fragments: vec![
            Fragment {
                sizes: vec![30, 5, 5],
                mid_gop: false,
                audio_ms: 0,
            },
            Fragment {
                sizes: vec![31, 6],
                mid_gop: false,
                audio_ms: 0,
            },
        ],
    };
    let footage = record(&[rec]);
    let d = demux(&export(&footage));
    let v = video(&d);
    let sync: Vec<bool> = v.samples.iter().map(|s| s.sync).collect();
    assert_eq!(sync, vec![true, false, false, true, false]);
    assert_eq!(
        v.samples.iter().map(|s| s.data.clone()).collect::<Vec<_>>(),
        footage
            .expected
            .video
            .iter()
            .map(|(d, _)| d.clone())
            .collect::<Vec<_>>()
    );
}

#[test]
fn a_new_codec_configuration_adds_a_sample_entry() {
    let footage = record(&[
        one(&[20, 3]),
        one(&[21, 4]),
        Recording {
            sps_tail: 7,
            ..one(&[22])
        },
    ]);
    let d = demux(&export(&footage));
    let v = video(&d);
    // Two recordings share an init byte for byte; the third does not.
    assert_eq!(v.entries.len(), 2);
    let entries: Vec<u32> = v.samples.iter().map(|s| s.entry).collect();
    assert_eq!(entries, vec![1, 1, 1, 1, 2]);
}

#[test]
fn audio_is_kept_and_realigned_at_each_recording_boundary() {
    // The first recording's audio covers 60 ms of its 99 ms of video; the
    // second's covers all of it.
    let rec = |audio_ms| Recording {
        sps_tail: 0,
        audio: true,
        audio_rate: 8000,
        fragments: vec![Fragment {
            sizes: vec![20, 4, 4],
            mid_gop: false,
            audio_ms,
        }],
    };
    let footage = record(&[rec(60), rec(100)]);
    let d = demux(&export(&footage));
    let v = video(&d);
    let a = audio(&d).expect("audio track");
    assert_eq!(a.timescale, 8000);
    assert_eq!(
        a.samples.iter().map(|s| s.data.clone()).collect::<Vec<_>>(),
        footage.expected.audio
    );
    // At the boundary both tracks have played the first recording's video
    // length, 99 ms: three audio samples of 20 ms stretched to 99 ms.
    let first_audio: u64 = a.samples[..3].iter().map(|s| u64::from(s.duration)).sum();
    let first_video: u64 = v.samples[..3].iter().map(|s| u64::from(s.duration)).sum();
    assert_eq!(first_video * 8000 / 90_000, first_audio);
    assert_eq!(a.empty_edit, 0);
}

#[test]
fn a_later_recording_at_another_sample_rate_is_rescaled_to_the_tracks_timescale() {
    // The muxer sets the audio timescale to the sample rate, so the second
    // recording's 20 ms samples are 320 ticks of a 16 kHz clock.
    let rec = |audio_rate| Recording {
        sps_tail: 0,
        audio: true,
        audio_rate,
        fragments: vec![Fragment {
            sizes: vec![20, 4, 4],
            mid_gop: false,
            audio_ms: 100,
        }],
    };
    let footage = record(&[rec(8000), rec(16_000)]);
    let d = demux(&export(&footage));
    let a = audio(&d).expect("audio track");
    assert_eq!(a.timescale, 8000, "the first recording's timescale");
    assert_eq!(
        a.samples.iter().map(|s| s.data.clone()).collect::<Vec<_>>(),
        footage.expected.audio
    );
    // Each recording's own sample entry, so a decoder sees its rate.
    assert_eq!(a.entries.len(), 2);
    let later = &a.samples[5..];
    assert_eq!(later.len(), 5);
    for s in later {
        assert_eq!(s.entry, 2);
        assert_eq!(s.duration, 160, "20 ms in the track's 8 kHz clock");
    }
    // The second recording's audio starts where its video does.
    let v = video(&d);
    let first_video: u64 = v.samples[..3].iter().map(|s| u64::from(s.duration)).sum();
    let first_audio: u64 = a.samples[..5].iter().map(|s| u64::from(s.duration)).sum();
    assert_eq!(first_video * 8000 / 90_000, first_audio);
}

#[test]
fn rescaling_carries_the_remainder_so_no_time_is_lost() {
    // 3 ticks of a 7 Hz clock each, into 5 Hz: 15/7 ticks a sample. Each
    // rounds down, but the running total never drifts by a whole tick.
    let mut scale = Rescale::new(7, 5);
    let mut total = 0u64;
    for n in 1..=70u64 {
        total += u64::from(scale.duration(3));
        assert_eq!(total, n * 3 * 5 / 7);
    }
    assert_eq!(Rescale::new(7, 5).offset(7), 5);
    assert_eq!(Rescale::new(7, 5).offset(-7), -5);
}

#[test]
fn a_track_that_starts_in_a_later_recording_is_dropped() {
    let mut second = one(&[20, 4]);
    second.audio = true;
    second.fragments[0].audio_ms = 40;
    let footage = record(&[one(&[20, 4]), second]);
    let d = demux(&export(&footage));
    assert!(audio(&d).is_none(), "tracks are the first recording's");
    assert_eq!(video(&d).samples.len(), 4);
}

#[test]
fn an_audio_track_with_no_samples_in_its_first_recording_starts_late() {
    // The track exists from the first recording but carries no samples
    // until the second: an empty edit holds its start.
    let mut first = one(&[20, 4, 4]);
    first.audio = true;
    let mut second = one(&[20, 4]);
    second.audio = true;
    second.fragments[0].audio_ms = 40;
    let footage = record(&[first, second]);
    let d = demux(&export(&footage));
    let a = audio(&d).expect("audio track");
    // The first recording's video lasted 99 ms.
    assert_eq!(a.empty_edit, 99);
    assert_eq!(a.tkhd_duration, 99 + a.mdhd_duration * 1000 / 8000);
}

#[test]
fn a_fragment_before_any_init_is_refused() {
    let footage = record(&[one(&[10])]);
    let mut builder = ClipBuilder::new(None);
    assert_eq!(
        builder.add_fragment(0, &footage.fragments[0].1),
        Err(RemuxError::NoInit)
    );
    assert!(builder.finish(jiff::Timestamp::UNIX_EPOCH).is_none());
}

#[test]
fn a_run_pointing_outside_its_mdat_is_refused_and_adds_nothing() {
    let footage = record(&[one(&[10, 3])]);
    let mut bad = footage.fragments[0].1.to_vec();
    // Truncate the mdat's payload while keeping the moof that names it.
    let mdat = bad.windows(4).position(|w| w == b"mdat").unwrap() - 4;
    let short = u32::try_from(bad.len() - mdat - 3).unwrap();
    bad[mdat..mdat + 4].copy_from_slice(&short.to_be_bytes());
    bad.truncate(bad.len() - 3);
    let mut builder = ClipBuilder::new(None);
    builder.begin_recording(&Init::parse(&footage.inits[0]).unwrap());
    assert!(matches!(
        builder.add_fragment(0, &bad),
        Err(RemuxError::Malformed(_))
    ));
    assert!(builder.finish(jiff::Timestamp::UNIX_EPOCH).is_none());
}

#[test]
fn fragment_samples_locates_every_sample_of_a_recorded_fragment() {
    let footage = record(&[video_only(&[&[10, 3, 7], &[5, 9]])]);
    let mut got = Vec::new();
    for (_, fragment) in &footage.fragments {
        for sample in fragment_samples(&footage.inits[0], fragment).unwrap() {
            assert_eq!(sample.track_id, 1);
            assert!(sample.duration > 0);
            got.push((fragment[sample.range].to_vec(), sample.sync));
        }
    }
    assert_eq!(got, footage.expected.video);
}

#[test]
fn fragment_samples_refuses_a_run_outside_its_mdat_and_a_missing_init() {
    let footage = record(&[one(&[10, 3])]);
    let mut bad = footage.fragments[0].1.to_vec();
    let mdat = bad.windows(4).position(|w| w == b"mdat").unwrap() - 4;
    let short = u32::try_from(bad.len() - mdat - 3).unwrap();
    bad[mdat..mdat + 4].copy_from_slice(&short.to_be_bytes());
    bad.truncate(bad.len() - 3);
    assert!(fragment_samples(&footage.inits[0], &bad).is_err());
    assert!(fragment_samples(&[], &footage.fragments[0].1).is_err());
}

#[test]
fn chunk_at_maps_file_offsets_to_chunks() {
    let footage = record(&[one(&[10, 3]), one(&[11])]);
    let mut builder = ClipBuilder::new(None);
    for (i, (r, bytes)) in footage.fragments.iter().enumerate() {
        builder.begin_recording(&Init::parse(&footage.inits[*r]).unwrap());
        builder.add_fragment(i, bytes).unwrap();
    }
    let layout = builder.finish(jiff::Timestamp::UNIX_EPOCH).unwrap();
    let header = layout.header.len() as u64;
    assert_eq!(layout.chunk_at(0), None);
    assert_eq!(layout.chunk_at(header - 1), None);
    assert_eq!(layout.chunk_at(header), Some((0, 0)));
    let second = layout.starts[1];
    assert_eq!(layout.chunk_at(second - 1), Some((0, second - 1 - header)));
    assert_eq!(layout.chunk_at(second), Some((1, 0)));
    assert_eq!(layout.chunk_at(layout.len - 1).map(|c| c.0), Some(1));
    assert_eq!(layout.chunk_at(layout.len), None);
}

#[test]
fn the_creation_time_is_the_clips_start_in_the_mp4_epoch() {
    let footage = record(&[one(&[10])]);
    let mut builder = ClipBuilder::new(None);
    builder.begin_recording(&Init::parse(&footage.inits[0]).unwrap());
    builder.add_fragment(0, &footage.fragments[0].1).unwrap();
    let layout = builder
        .finish(jiff::Timestamp::from_second(1).unwrap())
        .unwrap();
    let mvhd = layout.header.windows(4).position(|w| w == b"mvhd").unwrap() + 4;
    assert_eq!(be64(&layout.header, mvhd + 4), 2_082_844_801);
}

/// `n` fragments of `frames` frames each, about `frames` × 33 ms apart.
fn evenly(n: usize, frames: usize) -> Footage {
    let sizes = vec![9; frames];
    record(&[video_only(&vec![&sizes[..]; n])])
}

#[test]
fn a_timelapse_plays_every_keyframe_at_the_speed_asked() {
    // A keyframe every 990 ms: 198 ms apart at 5 times the speed.
    let footage = evenly(10, 30);
    let file = export_as(&footage, Some(speed(5)));
    assert_shows_every_keyframe(&file, &footage);
    for (i, (_, start, duration)) in (0u64..).zip(timelapse_frames(&file, &footage)) {
        assert_eq!((start, duration), (i * 200, 200));
    }
}

#[test]
fn a_keyframe_inside_a_fragment_is_shown_and_the_audio_left_out() {
    let footage = record(&[Recording {
        sps_tail: 0,
        audio: true,
        audio_rate: 8000,
        fragments: vec![Fragment {
            sizes: vec![20, 4, 4, 100, 5, 5, 101],
            mid_gop: false,
            audio_ms: 200,
        }],
    }]);
    assert_eq!(footage.keyframes().len(), 3);
    let file = export_as(&footage, Some(speed(2)));
    assert_shows_every_keyframe(&file, &footage);
}

#[test]
fn a_timelapse_over_the_rate_cap_leaves_keyframes_out() {
    // Every frame a keyframe, 33 ms apart: 60 fps at twice the speed.
    let footage = evenly(100, 1);
    let frames = timelapse_frames(&export_as(&footage, Some(speed(2))), &footage);
    // 3.3 s of footage in 1.65 s holds 41 frames at 25 fps.
    assert_eq!(frames.len(), 41);
    assert!(frames.iter().all(|&(_, _, duration)| duration == 40));
}

#[test]
fn keyframes_that_arrive_unevenly_near_the_cap_are_not_dropped() {
    // 957 and 1023 ms apart in turn: about 25 fps at 25 times the speed.
    let (short, long) = ([9; 29], [9; 31]);
    let fragments: Vec<&[usize]> = (0..20)
        .map(|i| if i % 2 == 0 { &short[..] } else { &long[..] })
        .collect();
    let footage = record(&[video_only(&fragments)]);
    let file = export_as(&footage, Some(speed(25)));
    assert_shows_every_keyframe(&file, &footage);
}

#[test]
fn a_target_duration_is_met_exactly_and_never_slows_footage_down() {
    let footage = evenly(10, 30);
    let length = |t| {
        let frames = timelapse_frames(&export_as(&footage, Some(t)), &footage);
        frames.iter().map(|&(_, _, d)| d).sum::<u64>()
    };
    assert_eq!(length(seconds(2)), 2000);
    assert_eq!(length(seconds(9)), 9000);
    // 9.9 s of footage, to the nearest 25th of a second.
    assert_eq!(length(seconds(100)), 9920);
    // Too fast to show more than one frame, which still shows for a while.
    assert_eq!(length(speed(21_600)), 40);
}

#[test]
fn a_timelapse_spans_recordings_and_their_codec_configurations() {
    let footage = record(&[
        video_only(&[&[20; 10], &[21; 10]]),
        Recording {
            sps_tail: 7,
            ..video_only(&[&[22; 10], &[23; 10]])
        },
    ]);
    let file = export_as(&footage, Some(speed(3)));
    assert_shows_every_keyframe(&file, &footage);
    let d = demux(&file);
    let entries: Vec<u32> = video(&d).samples.iter().map(|s| s.entry).collect();
    assert_eq!(entries, [1, 1, 2, 2]);
}

#[test]
fn a_timelapse_leaves_out_what_comes_before_the_first_keyframe() {
    // Ten frames before the first keyframe, then keyframes 330 ms apart,
    // the last of them held through a fragment that has none.
    let mut rec = video_only(&[&[9; 10], &[10; 10], &[11; 10], &[12; 10]]);
    rec.fragments[0].mid_gop = true;
    rec.fragments[3].mid_gop = true;
    let footage = record(&[rec]);
    assert_eq!(footage.lead_in(), 10);
    let shown: Vec<Vec<u8>> = [10, 20]
        .map(|i| footage.expected.video[i].0.clone())
        .to_vec();

    let frames = timelapse_frames(&export_as(&footage, Some(speed(3))), &footage);
    // 330 ms and 660 ms at three times the speed, on 40 ms slots: 990 ms of
    // footage, not the 1320 ms recorded.
    let want: Vec<(Vec<u8>, u64, u64)> =
        vec![(shown[0].clone(), 0, 120), (shown[1].clone(), 120, 200)];
    assert_eq!(frames, want);
}

#[test]
fn video_with_no_keyframe_has_no_timelapse() {
    let mut rec = video_only(&[&[9; 10], &[10; 10]]);
    for f in &mut rec.fragments {
        f.mid_gop = true;
    }
    let footage = record(&[rec]);
    for t in [speed(2), seconds(1)] {
        assert_eq!(try_export_as(&footage, Some(t)), None);
    }
}

#[test]
fn footage_with_no_video_has_no_timelapse() {
    let footage = record(&[one(&[20, 4])]);
    let mut init = Init::parse(&footage.inits[0]).unwrap();
    init.tracks[0].handler = *b"soun";
    let mut builder = ClipBuilder::new(Some(speed(2)));
    builder.begin_recording(&init);
    builder.add_fragment(0, &footage.fragments[0].1).unwrap();
    assert!(builder.finish(jiff::Timestamp::UNIX_EPOCH).is_none());
}

fn timelapse_strategy() -> impl Strategy<Value = Timelapse> {
    prop_oneof![(1u32..200).prop_map(speed), (1u32..4).prop_map(seconds)]
}

fn recording_strategy() -> impl Strategy<Value = Recording> {
    (
        0u8..3,
        any::<bool>(),
        prop_oneof![Just(8000u32), Just(16_000u32)],
        prop::collection::vec(
            (
                prop::collection::vec(prop_oneof![4 => 1usize..64, 1 => 100usize..120], 1..8),
                prop::bool::weighted(0.3),
                0u64..300,
            )
                .prop_map(|(sizes, mid_gop, audio_ms)| Fragment {
                    sizes,
                    mid_gop,
                    audio_ms,
                }),
            1..4,
        ),
    )
        .prop_map(|(sps_tail, audio, audio_rate, fragments)| Recording {
            sps_tail,
            audio,
            audio_rate,
            fragments,
        })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// Whatever the footage, the clip demuxes, tiles its mdat exactly, and
    /// holds every video sample the muxer was given, in order, with its
    /// keyframe flag.
    #[test]
    fn every_export_demuxes_to_the_samples_recorded(
        recordings in prop::collection::vec(recording_strategy(), 1..4)
    ) {
        let footage = record(&recordings);
        let d = demux(&export(&footage));
        let v = video(&d);
        let got: Vec<(Vec<u8>, bool)> =
            v.samples.iter().map(|s| (s.data.clone(), s.sync)).collect();
        prop_assert_eq!(got, footage.expected.video.clone());
        for s in &v.samples {
            assert_length_prefixed(&s.data);
        }
        // Movie duration is the longest track's end.
        let longest = d
            .tracks
            .iter()
            .map(|t| t.tkhd_duration)
            .max()
            .unwrap();
        prop_assert_eq!(d.movie_duration, longest);
        if let Some(a) = audio(&d) {
            // Audio comes only from recordings whose tracks match the
            // first's, so it is a prefix-preserving subsequence; with audio
            // in the first recording it is all of it.
            if recordings[0].audio {
                let got: Vec<Vec<u8>> = a.samples.iter().map(|s| s.data.clone()).collect();
                prop_assert_eq!(got, footage.expected.audio.clone());
            }
        }
    }

    /// Whatever the footage and speed, a timelapse holds only recorded
    /// keyframes, in order from the first, at most 25 a second, each within
    /// half a frame of its sped-up time, and lasts as long as asked. Time
    /// counts from the first keyframe; without one there is no timelapse.
    #[test]
    fn every_timelapse_shows_keyframes_at_their_sped_up_time(
        recordings in prop::collection::vec(recording_strategy(), 1..4),
        timelapse in timelapse_strategy(),
    ) {
        let footage = record(&recordings);
        let keyframes = footage.keyframes();
        let Some(file) = try_export_as(&footage, Some(timelapse)) else {
            prop_assert!(keyframes.is_empty());
            return Ok(());
        };
        let frames = timelapse_frames(&file, &footage);
        let shown = footage.expected.video.len() - footage.lead_in();
        let recorded = shown as f64 * FRAME_MS as f64;
        let factor = match timelapse {
            Timelapse::Speed(s) => f64::from(s.get()),
            Timelapse::Seconds(s) => (recorded / (f64::from(s.get()) * 1000.0)).max(1.0),
        };
        prop_assert_eq!(&frames[0].0, &keyframes[0].1);
        let mut rest = keyframes.iter();
        for (data, start, _) in &frames {
            prop_assert!(
                rest.any(|(at, d)| d == data
                    && (*at as f64 / factor - *start as f64).abs() <= 20.001),
                "a frame at {} ms shows no later keyframe recorded then", start
            );
        }
        let length: u64 = frames.iter().map(|&(_, _, d)| d).sum();
        prop_assert!(length == 40 || (length as f64 - recorded / factor).abs() <= 20.001);
    }

    /// Arbitrary bytes are refused, never a panic.
    #[test]
    fn arbitrary_bytes_never_panic(bytes in prop::collection::vec(any::<u8>(), 0..512)) {
        let _ = Init::parse(&bytes);
        let mut builder = ClipBuilder::new(None);
        let footage_init = Init {
            tracks: Vec::new(),
            defaults: std::collections::HashMap::new(),
        };
        builder.begin_recording(&footage_init);
        let _ = builder.add_fragment(0, &bytes);
    }

    /// A real fragment cut short anywhere is refused or parsed, never a
    /// panic, and never yields a run past the bytes that remain.
    #[test]
    fn truncated_fragments_never_panic(cut in 0usize..400) {
        let footage = record(&[one(&[40, 10, 12])]);
        let frag = &footage.fragments[0].1;
        let cut = cut.min(frag.len());
        let init = Init::parse(&footage.inits[0]).unwrap();
        if let Ok(runs) = fragment::parse_fragment(&frag[..cut], &init.defaults) {
            for r in runs {
                prop_assert!(r.offset + r.len <= cut as u64);
            }
        }
    }
}
