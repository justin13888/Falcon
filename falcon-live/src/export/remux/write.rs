//! Writing a laid-out clip's `ftyp` and `moov` (ISO/IEC 14496-12): every
//! box version 1 where a duration or time can pass 32 bits.

use jiff::Timestamp;

use super::parse::TrackHeader;
use super::{MOVIE_TIMESCALE, NANOS, Track};

/// Seconds from 1904-01-01 (the MP4 epoch) to 1970-01-01.
const MP4_EPOCH_OFFSET: i64 = 2_082_844_800;

/// Seconds since 1904-01-01, the MP4 epoch.
pub(super) fn mp4_time(t: Timestamp) -> u64 {
    u64::try_from(t.as_second().saturating_add(MP4_EPOCH_OFFSET)).unwrap_or(0)
}

fn open(buf: &mut Vec<u8>, kind: &[u8; 4]) -> usize {
    let at = buf.len();
    buf.extend_from_slice(&[0, 0, 0, 0]);
    buf.extend_from_slice(kind);
    at
}

fn close(buf: &mut [u8], at: usize) {
    let size = u32::try_from(buf.len() - at).unwrap_or(u32::MAX);
    if let Some(field) = buf.get_mut(at..at + 4) {
        field.copy_from_slice(&size.to_be_bytes());
    }
}

fn full(buf: &mut Vec<u8>, kind: &[u8; 4], version: u8, flags: u32) -> usize {
    let at = open(buf, kind);
    buf.extend_from_slice(&((u32::from(version) << 24) | (flags & 0x00ff_ffff)).to_be_bytes());
    at
}

pub(super) fn ftyp(tracks: &[&Track]) -> Vec<u8> {
    let mut buf = Vec::new();
    let at = open(&mut buf, b"ftyp");
    buf.extend_from_slice(b"isom");
    buf.extend_from_slice(&512u32.to_be_bytes());
    buf.extend_from_slice(b"isom");
    buf.extend_from_slice(b"iso2");
    let avc = tracks
        .iter()
        .flat_map(|t| &t.entries)
        .any(|e| e.get(4..8) == Some(b"avc1"));
    if avc {
        buf.extend_from_slice(b"avc1");
    }
    buf.extend_from_slice(b"mp41");
    close(&mut buf, at);
    buf
}

/// Ticks of `timescale` converted to milliseconds.
fn to_movie(ticks: u64, timescale: u32) -> u64 {
    u64::try_from(u128::from(ticks) * u128::from(MOVIE_TIMESCALE) / u128::from(timescale))
        .unwrap_or(u64::MAX)
}

pub(super) fn moov(tracks: &[&Track], starts: &[u64], co64: bool, created: u64) -> Vec<u8> {
    let mut buf = Vec::new();
    let at = open(&mut buf, b"moov");
    let durations: Vec<u64> = tracks
        .iter()
        .map(|t| {
            let start = t.start_ns.unwrap_or(0) * u128::from(MOVIE_TIMESCALE) / NANOS;
            u64::try_from(start)
                .unwrap_or(u64::MAX)
                .saturating_add(to_movie(t.media_ticks, t.init.timescale))
        })
        .collect();
    let next_id = tracks
        .iter()
        .map(|t| t.init.id)
        .max()
        .unwrap_or(0)
        .saturating_add(1);

    let mvhd = full(&mut buf, b"mvhd", 1, 0);
    buf.extend_from_slice(&created.to_be_bytes());
    buf.extend_from_slice(&created.to_be_bytes());
    buf.extend_from_slice(&MOVIE_TIMESCALE.to_be_bytes());
    buf.extend_from_slice(&durations.iter().copied().max().unwrap_or(0).to_be_bytes());
    buf.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // rate 1.0
    buf.extend_from_slice(&0x0100u16.to_be_bytes()); // volume 1.0
    buf.extend_from_slice(&[0u8; 10]); // reserved
    buf.extend_from_slice(&UNITY_MATRIX);
    buf.extend_from_slice(&[0u8; 24]); // pre_defined
    buf.extend_from_slice(&next_id.to_be_bytes());
    close(&mut buf, mvhd);

    for (t, duration) in tracks.iter().zip(durations) {
        trak(&mut buf, t, duration, starts, co64, created);
    }
    close(&mut buf, at);
    buf
}

const UNITY_MATRIX: [u8; 36] = [
    0x00, 0x01, 0x00, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, //
    0, 0, 0, 0, 0x00, 0x01, 0x00, 0x00, 0, 0, 0, 0, //
    0, 0, 0, 0, 0, 0, 0, 0, 0x40, 0x00, 0x00, 0x00,
];

fn trak(buf: &mut Vec<u8>, t: &Track, duration: u64, starts: &[u64], co64: bool, created: u64) {
    let at = open(buf, b"trak");
    tkhd(buf, t.init.id, &t.init.header, duration, created);
    let start_ms = u64::try_from(t.start_ns.unwrap_or(0) * u128::from(MOVIE_TIMESCALE) / NANOS)
        .unwrap_or(u64::MAX);
    if start_ms > 0 {
        // An empty edit, then the media from its start: the track begins
        // `start_ms` into the movie.
        let edts = open(buf, b"edts");
        let elst = full(buf, b"elst", 1, 0);
        buf.extend_from_slice(&2u32.to_be_bytes());
        buf.extend_from_slice(&start_ms.to_be_bytes());
        buf.extend_from_slice(&(-1i64).to_be_bytes());
        buf.extend_from_slice(&0x0001_0000u32.to_be_bytes());
        buf.extend_from_slice(&duration.saturating_sub(start_ms).to_be_bytes());
        buf.extend_from_slice(&0i64.to_be_bytes());
        buf.extend_from_slice(&0x0001_0000u32.to_be_bytes());
        close(buf, elst);
        close(buf, edts);
    }
    let mdia = open(buf, b"mdia");
    let mdhd = full(buf, b"mdhd", 1, 0);
    buf.extend_from_slice(&created.to_be_bytes());
    buf.extend_from_slice(&created.to_be_bytes());
    buf.extend_from_slice(&t.init.timescale.to_be_bytes());
    buf.extend_from_slice(&t.media_ticks.to_be_bytes());
    buf.extend_from_slice(&t.init.language.to_be_bytes());
    buf.extend_from_slice(&0u16.to_be_bytes());
    close(buf, mdhd);
    buf.extend_from_slice(&t.init.hdlr);
    let minf = open(buf, b"minf");
    buf.extend_from_slice(&t.init.minf_rest);
    stbl(buf, t, starts, co64);
    close(buf, minf);
    close(buf, mdia);
    close(buf, at);
}

fn tkhd(buf: &mut Vec<u8>, id: u32, h: &TrackHeader, duration: u64, created: u64) {
    // Enabled, in the movie and in the preview, whatever the init said.
    let at = full(buf, b"tkhd", 1, h.flags | 0x7);
    buf.extend_from_slice(&created.to_be_bytes());
    buf.extend_from_slice(&created.to_be_bytes());
    buf.extend_from_slice(&id.to_be_bytes());
    buf.extend_from_slice(&0u32.to_be_bytes());
    buf.extend_from_slice(&duration.to_be_bytes());
    buf.extend_from_slice(&[0u8; 8]);
    buf.extend_from_slice(&h.layer.to_be_bytes());
    buf.extend_from_slice(&h.alternate_group.to_be_bytes());
    buf.extend_from_slice(&h.volume.to_be_bytes());
    buf.extend_from_slice(&0u16.to_be_bytes());
    buf.extend_from_slice(&h.matrix);
    buf.extend_from_slice(&h.width.to_be_bytes());
    buf.extend_from_slice(&h.height.to_be_bytes());
    close(buf, at);
}

/// Run-length pairs of consecutive equal values.
fn runs_of<T: PartialEq + Copy>(values: impl Iterator<Item = T>) -> Vec<(u32, T)> {
    let mut out: Vec<(u32, T)> = Vec::new();
    for v in values {
        match out.last_mut() {
            Some((n, last)) if *last == v => *n += 1,
            _ => out.push((1, v)),
        }
    }
    out
}

fn len32(n: usize) -> [u8; 4] {
    u32::try_from(n).unwrap_or(u32::MAX).to_be_bytes()
}

fn stbl(buf: &mut Vec<u8>, t: &Track, starts: &[u64], co64: bool) {
    let at = open(buf, b"stbl");

    let stsd = full(buf, b"stsd", 0, 0);
    buf.extend_from_slice(&len32(t.entries.len()));
    for e in &t.entries {
        buf.extend_from_slice(e);
    }
    close(buf, stsd);

    let stts = runs_of(t.samples.iter().map(|s| s.duration));
    let b = full(buf, b"stts", 0, 0);
    buf.extend_from_slice(&len32(stts.len()));
    for (n, d) in stts {
        buf.extend_from_slice(&n.to_be_bytes());
        buf.extend_from_slice(&d.to_be_bytes());
    }
    close(buf, b);

    if t.samples.iter().any(|s| s.cto != 0) {
        let ctts = runs_of(t.samples.iter().map(|s| s.cto));
        let version = u8::from(t.samples.iter().any(|s| s.cto < 0));
        let b = full(buf, b"ctts", version, 0);
        buf.extend_from_slice(&len32(ctts.len()));
        for (n, o) in ctts {
            buf.extend_from_slice(&n.to_be_bytes());
            buf.extend_from_slice(&o.to_be_bytes());
        }
        close(buf, b);
    }

    if t.samples.iter().any(|s| !s.sync) {
        let sync: Vec<u32> = (1u32..)
            .zip(&t.samples)
            .filter(|(_, s)| s.sync)
            .map(|(i, _)| i)
            .collect();
        let b = full(buf, b"stss", 0, 0);
        buf.extend_from_slice(&len32(sync.len()));
        for i in sync {
            buf.extend_from_slice(&i.to_be_bytes());
        }
        close(buf, b);
    }

    // stsc: a row wherever samples-per-chunk or the entry changes.
    let b = full(buf, b"stsc", 0, 0);
    let mut rows: Vec<(u32, u32, u32)> = Vec::new();
    for (first_chunk, &(_, count, entry)) in (1u32..).zip(&t.chunks) {
        if rows
            .last()
            .is_none_or(|&(_, c, e)| c != count || e != entry)
        {
            rows.push((first_chunk, count, entry));
        }
    }
    buf.extend_from_slice(&len32(rows.len()));
    for (first, count, entry) in rows {
        buf.extend_from_slice(&first.to_be_bytes());
        buf.extend_from_slice(&count.to_be_bytes());
        buf.extend_from_slice(&entry.to_be_bytes());
    }
    close(buf, b);

    let b = full(buf, b"stsz", 0, 0);
    let uniform = t
        .samples
        .first()
        .map(|s| s.size)
        .filter(|&first| t.samples.iter().all(|s| s.size == first));
    buf.extend_from_slice(&uniform.unwrap_or(0).to_be_bytes());
    buf.extend_from_slice(&len32(t.samples.len()));
    if uniform.is_none() {
        for s in &t.samples {
            buf.extend_from_slice(&s.size.to_be_bytes());
        }
    }
    close(buf, b);

    let b = full(buf, if co64 { b"co64" } else { b"stco" }, 0, 0);
    buf.extend_from_slice(&len32(t.chunks.len()));
    for &(chunk, _, _) in &t.chunks {
        let offset = starts.get(chunk).copied().unwrap_or(0);
        if co64 {
            buf.extend_from_slice(&offset.to_be_bytes());
        } else {
            buf.extend_from_slice(&u32::try_from(offset).unwrap_or(0).to_be_bytes());
        }
    }
    close(buf, b);

    close(buf, at);
}
