//! Annex B access units rewritten as length-prefixed samples.

use super::hevc;

// ---------------------------------------------------------------------------
// Annex-B <-> length-prefixed (AVCC/HVCC) repackaging
// ---------------------------------------------------------------------------

/// Repackage one Annex-B access unit into AVCC (4-byte big-endian
/// length-prefixed) form. Every NAL is kept — the H.264 path never filters
/// (stream/recording.md Design).
pub(super) fn annexb_to_avcc(au: &[u8]) -> Vec<u8> {
    annexb_to_length_prefixed(au, |_| true)
}

/// Repackage one Annex-B H.265 access unit into HVCC form, dropping
/// VPS/SPS/PPS (32/33/34) and AUD (35) NALs: the `hvc1` sample entry
/// promises the parameter sets live only in the `hvcC`
/// (stream/recording.md D10). Slice data is untouched.
pub(super) fn annexb_to_hvcc(au: &[u8]) -> Vec<u8> {
    annexb_to_length_prefixed(au, |nal| !hevc::is_hevc_config_nal(nal))
}

/// Walk the Annex-B start codes of one access unit and rewrite each kept NAL
/// as a 4-byte big-endian length prefix + NAL bytes. The walk is
/// codec-independent — it never interprets NAL payloads beyond the caller's
/// `keep` filter. Handles both 3- and 4-byte start codes and multi-NAL
/// access units. Empty NALs are skipped; input with no start code is treated
/// as a single NAL. Never panics (stream/recording.md: garbage in, valid
/// boxes out).
fn annexb_to_length_prefixed(au: &[u8], keep: impl Fn(&[u8]) -> bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(au.len() + 8);
    let mut nal_start = match find_start_code(au, 0) {
        Some((_, after)) => after,
        // No start code: treat the whole payload as one NAL.
        None => {
            if !au.is_empty() && keep(au) {
                out.extend_from_slice(&(au.len() as u32).to_be_bytes());
                out.extend_from_slice(au);
            }
            return out;
        }
    };
    loop {
        let (next_sc, next_nal) = match find_start_code(au, nal_start) {
            Some(x) => x,
            None => (au.len(), au.len()),
        };
        // Trim any trailing zero byte(s) belonging to the *next* 4-byte start
        // code's leading zero. RBSP trailing bits guarantee a NAL never
        // legitimately ends in 0x00, so this is safe.
        let mut end = next_sc;
        while end > nal_start && au[end - 1] == 0 {
            end -= 1;
        }
        let nal = &au[nal_start..end];
        if !nal.is_empty() && keep(nal) {
            out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
            out.extend_from_slice(nal);
        }
        if next_nal >= au.len() {
            break;
        }
        nal_start = next_nal;
    }
    out
}

/// Find the next Annex-B start code (`00 00 01`) at or after `from`,
/// returning `(start_code_index, nal_start_index)`.
fn find_start_code(data: &[u8], from: usize) -> Option<(usize, usize)> {
    let mut i = from;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            return Some((i, i + 3));
        }
        i += 1;
    }
    None
}

/// Strip a leading Annex-B start code (`00 00 01` or `00 00 00 01`) from a
/// NAL, returning the raw NAL bytes (NAL header included). Returns the input
/// unchanged if it carries no start code.
pub(super) fn strip_start_code(nal: &[u8]) -> &[u8] {
    if nal.len() >= 4 && nal[0] == 0 && nal[1] == 0 && nal[2] == 0 && nal[3] == 1 {
        &nal[4..]
    } else if nal.len() >= 3 && nal[0] == 0 && nal[1] == 0 && nal[2] == 1 {
        &nal[3..]
    } else {
        nal
    }
}
