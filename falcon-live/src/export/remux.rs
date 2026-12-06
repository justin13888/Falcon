//! fMP4 fragments to one progressive MP4 (adr/0041).
//!
//! A [`ClipBuilder`] is fed each recording's init segment and then its
//! fragments, in media order. It keeps only the sample tables; the samples'
//! bytes stay where they are stored. [`ClipBuilder::finish`] lays the file
//! out as `ftyp + moov + mdat`, every sample's offset fixed, and returns the
//! header bytes together with the list of byte runs the `mdat` is made of,
//! so a download can copy them out of the fragments in order.
//!
//! Each `trun` becomes one chunk. Samples play back to back: gaps between
//! fragments are closed up. At each recording boundary every track that is
//! behind the longest is stretched by its last sample's duration, so audio
//! and video stay aligned across recordings that carried different amounts
//! of each.

mod parse;
/// Also the footage generator and demuxer the exporter's tests use.
#[cfg(test)]
pub(crate) mod tests;

use std::collections::HashMap;

use bytes::Bytes;
use jiff::Timestamp;

pub(crate) use parse::Init;
use parse::{InitTrack, Sample, TrackHeader, parse_fragment};

/// Why fragments could not be remuxed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum RemuxError {
    /// The bytes are not the fMP4 they claim to be; names the box.
    #[error("malformed fMP4: {0}")]
    Malformed(&'static str),
    /// A fragment was added before any init segment.
    #[error("a fragment was added before its recording's init segment")]
    NoInit,
}

/// Movie timescale: milliseconds.
const MOVIE_TIMESCALE: u32 = 1000;
/// Seconds from 1904-01-01 (the MP4 epoch) to 1970-01-01.
const MP4_EPOCH_OFFSET: i64 = 2_082_844_800;
const NANOS: u128 = 1_000_000_000;

/// One run of the `mdat`: `len` bytes at `offset` in fragment `fragment`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ChunkRef {
    /// The caller's index of the fragment, as passed to
    /// [`ClipBuilder::add_fragment`].
    pub(crate) fragment: usize,
    pub(crate) offset: u64,
    pub(crate) len: u64,
}

/// The laid-out file: the bytes up to the `mdat` payload, then the payload's
/// runs in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ClipLayout {
    /// `ftyp + moov` and the `mdat` header.
    pub(crate) header: Bytes,
    pub(crate) chunks: Vec<ChunkRef>,
    /// Where each chunk starts in the file, parallel to `chunks`.
    pub(crate) starts: Vec<u64>,
    /// The whole file's length.
    pub(crate) len: u64,
}

impl ClipLayout {
    /// The chunk holding file offset `at`, when `at` is in the payload.
    pub(crate) fn chunk_at(&self, at: u64) -> Option<(usize, u64)> {
        if at < self.header.len() as u64 || at >= self.len {
            return None;
        }
        let i = self.starts.partition_point(|&s| s <= at).checked_sub(1)?;
        let start = *self.starts.get(i)?;
        Some((i, at - start))
    }
}

/// One output track.
#[derive(Debug)]
struct Track {
    init: InitTrack,
    /// Distinct sample entries across recordings, in first-seen order.
    entries: Vec<Vec<u8>>,
    samples: Vec<Sample>,
    /// `(chunk index in the file, samples in it, 1-based entry index)`.
    chunks: Vec<(usize, u32, u32)>,
    /// Movie time at which the track's first sample plays, in nanoseconds.
    start_ns: Option<u128>,
    /// Sum of sample durations, in the track's timescale.
    media_ticks: u64,
}

impl Track {
    fn end_ns(&self) -> Option<u128> {
        self.start_ns
            .map(|s| s + u128::from(self.media_ticks) * NANOS / u128::from(self.init.timescale))
    }
}

/// The current recording's mapping onto the output tracks.
#[derive(Debug, Default)]
struct RecordingMap {
    /// Track id → (output track, this init's entry index → output entry).
    tracks: HashMap<u32, (usize, Vec<u32>)>,
    defaults: HashMap<u32, parse::TrackDefaults>,
}

/// Accumulates sample tables; see the module docs.
#[derive(Debug, Default)]
pub(crate) struct ClipBuilder {
    tracks: Vec<Track>,
    current: Option<RecordingMap>,
    chunks: Vec<ChunkRef>,
    /// Movie time the current recording started at, in nanoseconds.
    recording_start_ns: u128,
}

impl ClipBuilder {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Start a recording whose fragments follow. The first recording's
    /// tracks are the clip's tracks; a later recording contributes to a
    /// track with the same id and handler, and its other tracks are dropped.
    pub(crate) fn begin_recording(&mut self, init: &Init) {
        self.align();
        let first = self.tracks.is_empty() && self.current.is_none();
        let mut map = RecordingMap {
            defaults: init.defaults.clone(),
            ..RecordingMap::default()
        };
        for t in &init.tracks {
            let out = if first {
                self.tracks.push(Track {
                    init: t.clone(),
                    entries: Vec::new(),
                    samples: Vec::new(),
                    chunks: Vec::new(),
                    start_ns: None,
                    media_ticks: 0,
                });
                Some(self.tracks.len() - 1)
            } else {
                self.tracks
                    .iter()
                    .position(|o| o.init.id == t.id && o.init.handler == t.handler)
            };
            let Some(out) = out else { continue };
            let Some(track) = self.tracks.get_mut(out) else {
                continue;
            };
            let indices = t
                .entries
                .iter()
                .map(|e| {
                    let at = match track.entries.iter().position(|x| x == e) {
                        Some(at) => at,
                        None => {
                            track.entries.push(e.clone());
                            track.entries.len() - 1
                        }
                    };
                    u32::try_from(at + 1).unwrap_or(u32::MAX)
                })
                .collect();
            map.tracks.insert(t.id, (out, indices));
        }
        self.current = Some(map);
    }

    /// Stretch every track that is behind the longest, so the next
    /// recording starts at the same movie time on every track.
    fn align(&mut self) {
        let Some(end) = self.tracks.iter().filter_map(Track::end_ns).max() else {
            return;
        };
        for t in &mut self.tracks {
            let (Some(track_end), Some(last)) = (t.end_ns(), t.samples.last_mut()) else {
                continue;
            };
            let behind = end.saturating_sub(track_end);
            let ticks = behind * u128::from(t.init.timescale) / NANOS;
            let ticks = u32::try_from(ticks).unwrap_or(u32::MAX);
            last.duration = last.duration.saturating_add(ticks);
            t.media_ticks += u64::from(ticks);
        }
        self.recording_start_ns = end;
    }

    /// Add the runs of fragment `fragment` of the current recording.
    ///
    /// # Errors
    ///
    /// When no recording was begun, or `data` is not a fragment of it. A
    /// refused fragment adds nothing.
    pub(crate) fn add_fragment(&mut self, fragment: usize, data: &[u8]) -> Result<(), RemuxError> {
        let map = self.current.as_ref().ok_or(RemuxError::NoInit)?;
        let runs = parse_fragment(data, &map.defaults)?;
        // Resolve every run before adding any, so a refused fragment leaves
        // the tables as they were.
        for run in &runs {
            if let Some((_, indices)) = map.tracks.get(&run.track_id) {
                entry_of(indices, run.description_index)?;
            }
        }
        for run in runs {
            let Some((out, indices)) = map.tracks.get(&run.track_id) else {
                continue;
            };
            let entry = entry_of(indices, run.description_index)?;
            let Some(track) = self.tracks.get_mut(*out) else {
                continue;
            };
            track.start_ns.get_or_insert(self.recording_start_ns);
            let count = u32::try_from(run.samples.len()).unwrap_or(u32::MAX);
            track.chunks.push((self.chunks.len(), count, entry));
            track.media_ticks += run
                .samples
                .iter()
                .map(|s| u64::from(s.duration))
                .sum::<u64>();
            track.samples.extend_from_slice(&run.samples);
            self.chunks.push(ChunkRef {
                fragment,
                offset: run.offset,
                len: run.len,
            });
        }
        Ok(())
    }

    /// Lay the file out. `None` when no sample was added.
    pub(crate) fn finish(self, created: Timestamp) -> Option<ClipLayout> {
        let tracks: Vec<&Track> = self
            .tracks
            .iter()
            .filter(|t| !t.samples.is_empty())
            .collect();
        if tracks.is_empty() {
            return None;
        }
        let payload: u64 = self.chunks.iter().map(|c| c.len).sum();
        let created = mp4_time(created);

        // The moov's size does not depend on the offsets it holds, only on
        // whether they are 32 or 64 bits wide: measure, then write for real.
        let ftyp = ftyp(&tracks);
        let measured = moov(&tracks, &vec![0; self.chunks.len()], false, created).len() as u64;
        let large_mdat = payload + 8 > u64::from(u32::MAX);
        let mdat_header: u64 = if large_mdat { 16 } else { 8 };
        let co64 = ftyp.len() as u64 + measured + mdat_header + payload > u64::from(u32::MAX);
        let moov_len = moov(&tracks, &vec![0; self.chunks.len()], co64, created).len() as u64;
        let data_start = ftyp.len() as u64 + moov_len + mdat_header;
        let mut starts = Vec::with_capacity(self.chunks.len());
        let mut at = data_start;
        for c in &self.chunks {
            starts.push(at);
            at += c.len;
        }
        let mut header = ftyp;
        header.extend_from_slice(&moov(&tracks, &starts, co64, created));
        if large_mdat {
            header.extend_from_slice(&1u32.to_be_bytes());
            header.extend_from_slice(b"mdat");
            header.extend_from_slice(&(payload + 16).to_be_bytes());
        } else {
            header.extend_from_slice(&u32::try_from(payload + 8).unwrap_or(0).to_be_bytes());
            header.extend_from_slice(b"mdat");
        }
        debug_assert_eq!(header.len() as u64, data_start);
        Some(ClipLayout {
            header: Bytes::from(header),
            chunks: self.chunks,
            starts,
            len: at,
        })
    }
}

/// The output entry a run's 1-based sample description index names.
fn entry_of(indices: &[u32], description_index: u32) -> Result<u32, RemuxError> {
    usize::try_from(description_index)
        .ok()
        .and_then(|i| i.checked_sub(1))
        .and_then(|i| indices.get(i))
        .copied()
        .ok_or(RemuxError::Malformed("sample description index"))
}

/// Seconds since 1904-01-01, the MP4 epoch.
fn mp4_time(t: Timestamp) -> u64 {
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

fn ftyp(tracks: &[&Track]) -> Vec<u8> {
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

fn moov(tracks: &[&Track], starts: &[u64], co64: bool, created: u64) -> Vec<u8> {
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
