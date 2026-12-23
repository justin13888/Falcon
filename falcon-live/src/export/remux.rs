//! fMP4 fragments to one progressive MP4 (adr/0042).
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
//! of each. A later recording on another timescale is rescaled into the
//! clip track's.
//!
//! A timelapse keeps the first recording's video track only, and of it only
//! the keyframes; see `timelapse.rs`.

mod fragment;
mod parse;
/// Also the footage generator and demuxer the exporter's tests use.
#[cfg(test)]
pub(crate) mod tests;
mod timelapse;
mod write;

use std::collections::HashMap;

use bytes::Bytes;
use falcon_core::Timelapse;
use jiff::Timestamp;

pub use fragment::{FragmentError, FragmentSample, fragment_samples};
use fragment::{Sample, parse_fragment};
pub(crate) use parse::Init;
use parse::InitTrack;
use write::{ftyp, moov, mp4_time};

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

/// Converts a later recording's ticks into its output track's timescale.
///
/// Durations carry the remainder: the running total is always the exact
/// total floored, so a long recording never drifts by more than a tick.
#[derive(Debug, Clone, Copy)]
struct Rescale {
    from: u32,
    to: u32,
    /// Ticks seen so far, in `from`.
    seen: u128,
    /// Ticks given out so far, in `to`.
    given: u128,
}

impl Rescale {
    fn new(from: u32, to: u32) -> Self {
        Self {
            from,
            to,
            seen: 0,
            given: 0,
        }
    }

    /// The next sample's duration, `ticks` in `from`, in `to`.
    fn duration(&mut self, ticks: u32) -> u32 {
        self.seen += u128::from(ticks);
        let total = self.seen * u128::from(self.to) / u128::from(self.from).max(1);
        let out = total.saturating_sub(self.given);
        self.given = total;
        u32::try_from(out).unwrap_or(u32::MAX)
    }

    /// A composition offset, rounded toward zero.
    fn offset(&self, cto: i32) -> i32 {
        let scaled = i128::from(cto) * i128::from(self.to) / i128::from(self.from).max(1);
        i32::try_from(scaled).unwrap_or(if cto < 0 { i32::MIN } else { i32::MAX })
    }
}

/// How one track of the current recording feeds an output track.
#[derive(Debug)]
struct TrackMap {
    out: usize,
    /// This init's entry index → output entry.
    entries: Vec<u32>,
    /// Set when this recording's timescale is not the output track's.
    rescale: Option<Rescale>,
}

/// The current recording's mapping onto the output tracks.
#[derive(Debug, Default)]
struct RecordingMap {
    /// Track id → how it feeds an output track.
    tracks: HashMap<u32, TrackMap>,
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
    timelapse: Option<Timelapse>,
}

impl ClipBuilder {
    /// A builder of a clip, or of a `timelapse`.
    pub(crate) fn new(timelapse: Option<Timelapse>) -> Self {
        Self {
            timelapse,
            ..Self::default()
        }
    }

    /// Start a recording whose fragments follow. The first recording's
    /// tracks are the clip's tracks; a later recording contributes to a
    /// track with the same id and handler, and its other tracks are dropped.
    /// A contributing track on another timescale (audio whose sample rate
    /// changed) has its durations and offsets rescaled to the clip track's.
    /// A timelapse has one track, the first video track recorded.
    pub(crate) fn begin_recording(&mut self, init: &Init) {
        self.align();
        let first = self.tracks.is_empty();
        let mut map = RecordingMap {
            defaults: init.defaults.clone(),
            ..RecordingMap::default()
        };
        for t in &init.tracks {
            let out =
                if self.timelapse.is_some() && (&t.handler != b"vide" || !map.tracks.is_empty()) {
                    None
                } else if first {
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
            let rescale = (t.timescale != track.init.timescale)
                .then(|| Rescale::new(t.timescale, track.init.timescale));
            map.tracks.insert(
                t.id,
                TrackMap {
                    out,
                    entries: indices,
                    rescale,
                },
            );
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
        let map = self.current.as_mut().ok_or(RemuxError::NoInit)?;
        let runs = parse_fragment(data, &map.defaults)?;
        // Resolve every run before adding any, so a refused fragment leaves
        // the tables as they were.
        for run in &runs {
            if let Some(t) = map.tracks.get(&run.track_id) {
                entry_of(&t.entries, run.description_index)?;
            }
        }
        for mut run in runs {
            let Some(t) = map.tracks.get_mut(&run.track_id) else {
                continue;
            };
            let entry = entry_of(&t.entries, run.description_index)?;
            let Some(track) = self.tracks.get_mut(t.out) else {
                continue;
            };
            if let Some(scale) = &mut t.rescale {
                for s in &mut run.samples {
                    s.duration = scale.duration(s.duration);
                    s.cto = scale.offset(s.cto);
                }
            }
            track.start_ns.get_or_insert(self.recording_start_ns);
            if self.timelapse.is_some() {
                timelapse::add_keyframes(track, &mut self.chunks, fragment, &run, entry);
                continue;
            }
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
    pub(crate) fn finish(mut self, created: Timestamp) -> Option<ClipLayout> {
        if let (Some(t), Some(track)) = (self.timelapse, self.tracks.first_mut()) {
            timelapse::retime(track, &mut self.chunks, t);
        }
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
