//! Reading the fMP4 Falcon stores: the box walker and an init segment's
//! tracks (ISO/IEC 14496-12); a fragment's runs are in `fragment.rs`.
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

pub(super) fn require<'a>(
    data: &'a [u8],
    kind: &'static [u8; 4],
) -> Result<Mp4Box<'a>, RemuxError> {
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
