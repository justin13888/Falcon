//! Read one member out of a zip archive held in memory.
//!
//! Just enough of the format for a pinned upstream archive: the central
//! directory locates the member, which is stored or deflated. Zip64,
//! encryption and multi-disk archives are refused. The archive's own digest
//! is verified before this runs and the member's after, so this parser is
//! never the integrity check.

use std::io::Read as _;

use eyre::{Result, bail, ensure, eyre};

const EOCD_SIGNATURE: u32 = 0x0605_4b50;
const CENTRAL_SIGNATURE: u32 = 0x0201_4b50;
const LOCAL_SIGNATURE: u32 = 0x0403_4b50;
/// End-of-central-directory record without its comment.
const EOCD_LEN: usize = 22;
const CENTRAL_LEN: usize = 46;
const LOCAL_LEN: usize = 30;
const STORED: u16 = 0;
const DEFLATED: u16 = 8;

/// The bytes of `member` in `archive`, at most `limit` of them.
///
/// # Errors
///
/// A malformed or unsupported archive, a member it does not hold, or one
/// that inflates to other than its recorded size or past `limit`.
pub(super) fn extract(archive: &[u8], member: &str, limit: u64) -> Result<Vec<u8>> {
    let eocd = find_eocd(archive)?;
    let entries = u16_at(archive, eocd + 10)?;
    let mut at = u32_at(archive, eocd + 16)? as usize;
    for _ in 0..entries {
        ensure!(
            u32_at(archive, at)? == CENTRAL_SIGNATURE,
            "zip central directory is corrupt"
        );
        let flags = u16_at(archive, at + 8)?;
        let method = u16_at(archive, at + 10)?;
        let compressed = u32_at(archive, at + 20)?;
        let size = u32_at(archive, at + 24)?;
        let name_len = usize::from(u16_at(archive, at + 28)?);
        let extra_len = usize::from(u16_at(archive, at + 30)?);
        let comment_len = usize::from(u16_at(archive, at + 32)?);
        let local = u32_at(archive, at + 42)? as usize;
        let name = slice(archive, at + CENTRAL_LEN, name_len)?;
        at += CENTRAL_LEN + name_len + extra_len + comment_len;
        if name != member.as_bytes() {
            continue;
        }
        ensure!(flags & 1 == 0, "zip member `{member}` is encrypted");
        ensure!(
            compressed != u32::MAX && size != u32::MAX && local != u32::MAX as usize,
            "zip member `{member}` needs Zip64, which is not supported"
        );
        ensure!(
            u64::from(size) <= limit,
            "zip member `{member}` is {size} bytes, over the pinned {limit}"
        );
        return read_member(archive, local, method, compressed as usize, size as usize)
            .map_err(|e| e.wrap_err(format!("zip member `{member}`")));
    }
    bail!("zip archive holds no `{member}`")
}

fn read_member(
    archive: &[u8],
    local: usize,
    method: u16,
    compressed: usize,
    size: usize,
) -> Result<Vec<u8>> {
    ensure!(
        u32_at(archive, local)? == LOCAL_SIGNATURE,
        "local header is corrupt"
    );
    let name_len = usize::from(u16_at(archive, local + 26)?);
    let extra_len = usize::from(u16_at(archive, local + 28)?);
    let data = slice(
        archive,
        local + LOCAL_LEN + name_len + extra_len,
        compressed,
    )?;
    let bytes = match method {
        STORED => data.to_vec(),
        DEFLATED => {
            let mut out = Vec::with_capacity(size);
            // One byte past the recorded size, so a member that inflates
            // longer than its header says is caught rather than truncated.
            flate2::read::DeflateDecoder::new(data)
                .take(size as u64 + 1)
                .read_to_end(&mut out)?;
            out
        }
        other => bail!("compression method {other} is not supported"),
    };
    ensure!(
        bytes.len() == size,
        "inflated to {} bytes, not the recorded {size}",
        bytes.len()
    );
    Ok(bytes)
}

/// The end-of-central-directory record, searched backwards over the
/// longest possible archive comment.
fn find_eocd(archive: &[u8]) -> Result<usize> {
    let last = archive
        .len()
        .checked_sub(EOCD_LEN)
        .ok_or_else(|| eyre!("not a zip archive: too short"))?;
    let first = last.saturating_sub(usize::from(u16::MAX));
    (first..=last)
        .rev()
        .find(|&at| u32_at(archive, at).is_ok_and(|sig| sig == EOCD_SIGNATURE))
        .ok_or_else(|| eyre!("not a zip archive: no end of central directory"))
        .and_then(|at| {
            ensure!(
                u16_at(archive, at + 4)? == 0 && u16_at(archive, at + 6)? == 0,
                "multi-disk zip archives are not supported"
            );
            Ok(at)
        })
}

fn slice(bytes: &[u8], at: usize, len: usize) -> Result<&[u8]> {
    at.checked_add(len)
        .and_then(|end| bytes.get(at..end))
        .ok_or_else(|| eyre!("zip archive is truncated"))
}

fn u16_at(bytes: &[u8], at: usize) -> Result<u16> {
    Ok(u16::from_le_bytes(slice(bytes, at, 2)?.try_into()?))
}

fn u32_at(bytes: &[u8], at: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(slice(bytes, at, 4)?.try_into()?))
}
