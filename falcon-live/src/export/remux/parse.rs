//! Reading the fMP4 Falcon stores: an init segment's tracks, and a
//! fragment's sample runs (ISO/IEC 14496-12).
//!
//! Total over arbitrary bytes: every length is checked, so a corrupt
//! fragment is an error, never a panic or a read past the end.

use std::collections::HashMap;

use super::RemuxError;

/// One box: its type, its body and where the box started in its parent.
#[derive(Debug, Clone, Copy)]
pub(super) struct Mp4Box<'a> {
    pub(super) kind: [u8; 4],
    pub(super) body: &'a [u8],
    /// Offset of the box's first header byte within the parsed slice.
    pub(super) start: usize,
    /// Offset of the body's first byte within the parsed slice.
    pub(super) body_start: usize,
}

/// The boxes laid end to end in `data`.
pub(super) fn boxes(data: &[u8]) -> Result<Vec<Mp4Box<'_>>, RemuxError> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < data.len() {
        let mut r = Reader::new(data, pos);
        let size32 = r.u32()?;
        let kind = r.fourcc()?;
        let (header, size) = match size32 {
            // Extends to the end of the enclosing data.
            0 => (8usize, data.len() - pos),
            1 => {
                let large = usize::try_from(r.u64()?).map_err(|_| malformed("box size"))?;
                (16, large)
            }
            n => (8, usize::try_from(n).map_err(|_| malformed("box size"))?),
        };
        let end = pos.checked_add(size).ok_or_else(|| malformed("box size"))?;
        if size < header || end > data.len() {
            return Err(malformed("box size"));
        }
        let body_start = pos + header;
        out.push(Mp4Box {
            kind,
            body: data.get(body_start..end).ok_or_else(|| malformed("box"))?,
            start: pos,
            body_start,
        });
        pos = end;
    }
    Ok(out)
}

/// The first child of `kind` among the boxes in `data`.
pub(super) fn child<'a>(data: &'a [u8], kind: &[u8; 4]) -> Result<Option<Mp4Box<'a>>, RemuxError> {
    Ok(boxes(data)?.into_iter().find(|b| &b.kind == kind))
}

fn require<'a>(data: &'a [u8], kind: &'static [u8; 4]) -> Result<Mp4Box<'a>, RemuxError> {
    child(data, kind)?.ok_or(RemuxError::Malformed(box_name(kind)))
}

fn box_name(kind: &'static [u8; 4]) -> &'static str {
    std::str::from_utf8(kind).unwrap_or("box")
}

pub(super) fn malformed(what: &'static str) -> RemuxError {
    RemuxError::Malformed(what)
}

/// A big-endian cursor over a box body.
pub(super) struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    pub(super) fn new(data: &'a [u8], pos: usize) -> Self {
        Self { data, pos }
    }

    pub(super) fn take(&mut self, n: usize) -> Result<&'a [u8], RemuxError> {
        let end = self.pos.checked_add(n).ok_or_else(|| malformed("length"))?;
        let bytes = self
            .data
            .get(self.pos..end)
            .ok_or_else(|| malformed("truncated box"))?;
        self.pos = end;
        Ok(bytes)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], RemuxError> {
        let mut out = [0u8; N];
        out.copy_from_slice(self.take(N)?);
        Ok(out)
    }

    pub(super) fn u16(&mut self) -> Result<u16, RemuxError> {
        Ok(u16::from_be_bytes(self.array()?))
    }

    pub(super) fn u32(&mut self) -> Result<u32, RemuxError> {
        Ok(u32::from_be_bytes(self.array()?))
    }

    pub(super) fn i32(&mut self) -> Result<i32, RemuxError> {
        Ok(i32::from_be_bytes(self.array()?))
    }

    pub(super) fn u64(&mut self) -> Result<u64, RemuxError> {
        Ok(u64::from_be_bytes(self.array()?))
    }

    pub(super) fn fourcc(&mut self) -> Result<[u8; 4], RemuxError> {
        self.array()
    }

    /// A full box's version and 24-bit flags.
    pub(super) fn version_flags(&mut self) -> Result<(u8, u32), RemuxError> {
        let word = self.u32()?;
        Ok(((word >> 24) as u8, word & 0x00ff_ffff))
    }
}

/// The `tkhd` fields a progressive file keeps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TrackHeader {
    pub(crate) flags: u32,
    pub(crate) layer: u16,
    pub(crate) alternate_group: u16,
    pub(crate) volume: u16,
    pub(crate) matrix: [u8; 36],
    /// 16.16 fixed point, as stored.
    pub(crate) width: u32,
    pub(crate) height: u32,
}

/// One track of an init segment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InitTrack {
    pub(crate) id: u32,
    pub(crate) header: TrackHeader,
    pub(crate) timescale: u32,
    pub(crate) language: u16,
    /// The whole `hdlr` box.
    pub(crate) hdlr: Vec<u8>,
    pub(crate) handler: [u8; 4],
    /// Every `minf` child but `stbl` (the media header and `dinf`), whole.
    pub(crate) minf_rest: Vec<u8>,
    /// The `stsd` sample entries, each a whole box.
    pub(crate) entries: Vec<Vec<u8>>,
}

/// A track's fragment defaults (`trex`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct TrackDefaults {
    pub(crate) description_index: u32,
    pub(crate) duration: u32,
    pub(crate) size: u32,
    pub(crate) flags: u32,
}

/// A parsed init segment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Init {
    pub(crate) tracks: Vec<InitTrack>,
    pub(crate) defaults: HashMap<u32, TrackDefaults>,
}

impl Init {
    /// Parse `ftyp + moov`.
    pub(crate) fn parse(data: &[u8]) -> Result<Self, RemuxError> {
        let moov = require(data, b"moov")?;
        let mut tracks = Vec::new();
        let mut defaults = HashMap::new();
        for b in boxes(moov.body)? {
            match &b.kind {
                b"trak" => tracks.push(parse_trak(b.body)?),
                b"mvex" => {
                    for trex in boxes(b.body)?.into_iter().filter(|c| &c.kind == b"trex") {
                        let mut r = Reader::new(trex.body, 0);
                        r.version_flags()?;
                        let id = r.u32()?;
                        defaults.insert(
                            id,
                            TrackDefaults {
                                description_index: r.u32()?,
                                duration: r.u32()?,
                                size: r.u32()?,
                                flags: r.u32()?,
                            },
                        );
                    }
                }
                _ => {}
            }
        }
        if tracks.is_empty() {
            return Err(malformed("trak"));
        }
        Ok(Self { tracks, defaults })
    }
}

fn parse_trak(data: &[u8]) -> Result<InitTrack, RemuxError> {
    let (id, header) = parse_tkhd(require(data, b"tkhd")?.body)?;
    let mdia = require(data, b"mdia")?;
    let (timescale, language) = parse_mdhd(require(mdia.body, b"mdhd")?.body)?;
    if timescale == 0 {
        return Err(malformed("mdhd timescale"));
    }
    let hdlr = require(mdia.body, b"hdlr")?;
    let handler = {
        let mut r = Reader::new(hdlr.body, 0);
        r.version_flags()?;
        r.u32()?; // pre_defined
        r.fourcc()?
    };
    let hdlr_whole = whole(mdia.body, &hdlr)?;
    let minf = require(mdia.body, b"minf")?;
    let mut minf_rest = Vec::new();
    let mut entries = Vec::new();
    for b in boxes(minf.body)? {
        if &b.kind == b"stbl" {
            let stsd = require(b.body, b"stsd")?;
            let mut r = Reader::new(stsd.body, 0);
            r.version_flags()?;
            let count = r.u32()?;
            let listed = boxes(stsd.body.get(8..).ok_or_else(|| malformed("stsd"))?)?;
            if listed.len() != count as usize {
                return Err(malformed("stsd entry count"));
            }
            let base = stsd.body.get(8..).ok_or_else(|| malformed("stsd"))?;
            for e in &listed {
                entries.push(whole(base, e)?.to_vec());
            }
        } else {
            minf_rest.extend_from_slice(whole(minf.body, &b)?);
        }
    }
    if entries.is_empty() {
        return Err(malformed("stsd"));
    }
    Ok(InitTrack {
        id,
        header,
        timescale,
        language,
        hdlr: hdlr_whole.to_vec(),
        handler,
        minf_rest,
        entries,
    })
}

/// A child box's bytes, header included, from the slice it was parsed in.
fn whole<'a>(parent: &'a [u8], b: &Mp4Box<'_>) -> Result<&'a [u8], RemuxError> {
    parent
        .get(b.start..b.body_start + b.body.len())
        .ok_or_else(|| malformed("box"))
}

fn parse_tkhd(body: &[u8]) -> Result<(u32, TrackHeader), RemuxError> {
    let mut r = Reader::new(body, 0);
    let (version, flags) = r.version_flags()?;
    // creation and modification time
    r.take(if version == 1 { 16 } else { 8 })?;
    let id = r.u32()?;
    r.u32()?; // reserved
    r.take(if version == 1 { 8 } else { 4 })?; // duration
    r.take(8)?; // reserved
    let layer = r.u16()?;
    let alternate_group = r.u16()?;
    let volume = r.u16()?;
    r.u16()?; // reserved
    let mut matrix = [0u8; 36];
    matrix.copy_from_slice(r.take(36)?);
    let width = r.u32()?;
    let height = r.u32()?;
    Ok((
        id,
        TrackHeader {
            flags,
            layer,
            alternate_group,
            volume,
            matrix,
            width,
            height,
        },
    ))
}

fn parse_mdhd(body: &[u8]) -> Result<(u32, u16), RemuxError> {
    let mut r = Reader::new(body, 0);
    let (version, _) = r.version_flags()?;
    r.take(if version == 1 { 16 } else { 8 })?;
    let timescale = r.u32()?;
    r.take(if version == 1 { 8 } else { 4 })?;
    let language = r.u16()?;
    Ok((timescale, language))
}

/// One sample of a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Sample {
    pub(crate) duration: u32,
    pub(crate) size: u32,
    /// Composition offset: presentation minus decode time.
    pub(crate) cto: i32,
    pub(crate) sync: bool,
}

/// One `trun`: samples of one track stored contiguously in a fragment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Run {
    pub(crate) track_id: u32,
    /// 1-based index into the track's sample entries.
    pub(crate) description_index: u32,
    /// Offset of the first sample's first byte within the fragment.
    pub(crate) offset: u64,
    /// Sum of the samples' sizes.
    pub(crate) len: u64,
    pub(crate) samples: Vec<Sample>,
}

/// `sample_is_non_sync_sample` in a sample-flags word.
const NON_SYNC: u32 = 0x0001_0000;

/// Every run of every `moof` in `fragment`, in file order. Each run's bytes
/// are checked to lie inside one of the fragment's `mdat` bodies.
pub(crate) fn parse_fragment(
    fragment: &[u8],
    defaults: &HashMap<u32, TrackDefaults>,
) -> Result<Vec<Run>, RemuxError> {
    let top = boxes(fragment)?;
    let mdats: Vec<(u64, u64)> = top
        .iter()
        .filter(|b| &b.kind == b"mdat")
        .map(|b| (b.body_start as u64, (b.body_start + b.body.len()) as u64))
        .collect();
    let mut runs = Vec::new();
    for moof in top.iter().filter(|b| &b.kind == b"moof") {
        let moof_start = moof.start as u64;
        // Where a traf's data begins when its tfhd names no base: the moof
        // for the first traf, the end of the previous traf's data after
        // that (ISO/IEC 14496-12 8.8.7.1).
        let mut implicit_base = moof_start;
        for traf in boxes(moof.body)?.into_iter().filter(|b| &b.kind == b"traf") {
            let traf_runs = parse_traf(traf.body, moof_start, implicit_base, defaults)?;
            if let Some(last) = traf_runs.last() {
                implicit_base = last.offset + last.len;
            }
            runs.extend(traf_runs);
        }
    }
    for run in &runs {
        let end = run
            .offset
            .checked_add(run.len)
            .ok_or_else(|| malformed("trun"))?;
        if !mdats.iter().any(|&(s, e)| run.offset >= s && end <= e) {
            return Err(malformed("trun data outside mdat"));
        }
    }
    Ok(runs)
}

fn parse_traf(
    traf: &[u8],
    moof_start: u64,
    implicit_base: u64,
    defaults: &HashMap<u32, TrackDefaults>,
) -> Result<Vec<Run>, RemuxError> {
    let tfhd = require(traf, b"tfhd")?;
    let mut r = Reader::new(tfhd.body, 0);
    let (_, flags) = r.version_flags()?;
    let track_id = r.u32()?;
    let trex = defaults.get(&track_id).copied().unwrap_or_default();
    let base = if flags & 0x01 != 0 {
        r.u64()?
    } else if flags & 0x02_0000 != 0 {
        moof_start
    } else {
        implicit_base
    };
    let description_index = if flags & 0x02 != 0 {
        r.u32()?
    } else {
        trex.description_index
    };
    let default_duration = if flags & 0x08 != 0 {
        r.u32()?
    } else {
        trex.duration
    };
    let default_size = if flags & 0x10 != 0 {
        r.u32()?
    } else {
        trex.size
    };
    let default_flags = if flags & 0x20 != 0 {
        r.u32()?
    } else {
        trex.flags
    };

    let mut runs = Vec::new();
    // A trun without a data offset continues where the previous one ended.
    let mut next = base;
    for trun in boxes(traf)?.into_iter().filter(|b| &b.kind == b"trun") {
        let mut r = Reader::new(trun.body, 0);
        let (version, tflags) = r.version_flags()?;
        let count = r.u32()?;
        let offset = if tflags & 0x01 != 0 {
            let rel = i64::from(r.i32()?);
            base.checked_add_signed(rel)
                .ok_or_else(|| malformed("trun data offset"))?
        } else {
            next
        };
        let first_flags = if tflags & 0x04 != 0 {
            Some(r.u32()?)
        } else {
            None
        };
        // Each sample is at most 16 bytes; a count the box cannot hold is
        // corrupt, and is refused before anything is allocated for it.
        if (count as usize) > trun.body.len() {
            return Err(malformed("trun sample count"));
        }
        let mut samples = Vec::with_capacity(count as usize);
        let mut len = 0u64;
        for i in 0..count {
            let duration = if tflags & 0x100 != 0 {
                r.u32()?
            } else {
                default_duration
            };
            let size = if tflags & 0x200 != 0 {
                r.u32()?
            } else {
                default_size
            };
            let sample_flags = if tflags & 0x400 != 0 {
                r.u32()?
            } else if i == 0 {
                first_flags.unwrap_or(default_flags)
            } else {
                default_flags
            };
            let cto = if tflags & 0x800 != 0 {
                let raw = r.u32()?;
                if version == 0 {
                    i32::try_from(raw).map_err(|_| malformed("composition offset"))?
                } else {
                    raw as i32
                }
            } else {
                0
            };
            len += u64::from(size);
            samples.push(Sample {
                duration,
                size,
                cto,
                sync: sample_flags & NON_SYNC == 0,
            });
        }
        next = offset.checked_add(len).ok_or_else(|| malformed("trun"))?;
        if !samples.is_empty() {
            runs.push(Run {
                track_id,
                description_index,
                offset,
                len,
                samples,
            });
        }
    }
    Ok(runs)
}
