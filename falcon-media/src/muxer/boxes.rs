//! ISO BMFF box framing shared by the init and media segments.

// ---------------------------------------------------------------------------
// Box-writing helpers
// ---------------------------------------------------------------------------

/// Open a box: writes a placeholder size and the 4-byte type, returning the
/// index of the size field for [`close_box`] to patch.
pub(super) fn open_box(buf: &mut Vec<u8>, box_type: &[u8; 4]) -> usize {
    let pos = buf.len();
    buf.extend_from_slice(&[0, 0, 0, 0]); // size placeholder
    buf.extend_from_slice(box_type);
    pos
}

/// Patch a box's size field with the number of bytes written since [`open_box`].
pub(super) fn close_box(buf: &mut [u8], start: usize) {
    let size = (buf.len() - start) as u32;
    buf[start..start + 4].copy_from_slice(&size.to_be_bytes());
}

/// Write a FullBox (version 0, flags 0) whose body is exactly `body`.
pub(super) fn write_full_box_with(buf: &mut Vec<u8>, box_type: &[u8; 4], body: &[u8]) {
    let start = open_box(buf, box_type);
    buf.extend_from_slice(&[0, 0, 0, 0]); // version + flags
    buf.extend_from_slice(body);
    close_box(buf, start);
}

pub(super) fn write_unity_matrix(buf: &mut Vec<u8>) {
    const M: [u32; 9] = [0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000];
    for v in M {
        buf.extend_from_slice(&v.to_be_bytes());
    }
}
