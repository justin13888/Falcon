//! The coded picture size, read from an H.264 sequence parameter set.

/// Best-effort H.264 SPS width/height parse (baseline/main/high without a
/// scaling matrix). Returns `None` on anything it cannot parse — the caller
/// falls back to the stream parameters, so garbage input never panics.
pub(super) fn parse_sps_dimensions(sps: &[u8]) -> Option<(u32, u32)> {
    // sps[0] is the NAL header; the SPS RBSP follows. Remove emulation
    // prevention bytes across the RBSP before bit-reading.
    if sps.len() < 4 {
        return None;
    }
    let rbsp = remove_emulation_prevention(&sps[1..]);
    let mut r = BitReader::new(&rbsp);

    let profile_idc = r.u(8)? as u8;
    let _constraint = r.u(8)?; // constraint_set flags + reserved
    let _level_idc = r.u(8)?;
    let _sps_id = r.ue()?;

    let mut chroma_format_idc = 1u32;
    if matches!(
        profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        chroma_format_idc = r.ue()?;
        if chroma_format_idc == 3 {
            r.u(1)?; // separate_colour_plane_flag
        }
        r.ue()?; // bit_depth_luma_minus8
        r.ue()?; // bit_depth_chroma_minus8
        r.u(1)?; // qpprime_y_zero_transform_bypass_flag
        if r.u(1)? == 1 {
            // seq_scaling_matrix_present — bail rather than mis-skip lists.
            return None;
        }
    }

    r.ue()?; // log2_max_frame_num_minus4
    let pic_order_cnt_type = r.ue()?;
    if pic_order_cnt_type == 0 {
        r.ue()?; // log2_max_pic_order_cnt_lsb_minus4
    } else if pic_order_cnt_type == 1 {
        r.u(1)?; // delta_pic_order_always_zero_flag
        r.se()?; // offset_for_non_ref_pic
        r.se()?; // offset_for_top_to_bottom_field
        let n = r.ue()?;
        for _ in 0..n {
            r.se()?;
        }
    }
    r.ue()?; // max_num_ref_frames
    r.u(1)?; // gaps_in_frame_num_value_allowed_flag
    let pic_width_in_mbs_minus1 = r.ue()?;
    let pic_height_in_map_units_minus1 = r.ue()?;
    let frame_mbs_only_flag = r.u(1)?;
    if frame_mbs_only_flag == 0 {
        r.u(1)?; // mb_adaptive_frame_field_flag
    }
    r.u(1)?; // direct_8x8_inference_flag
    let (mut crop_l, mut crop_r, mut crop_t, mut crop_b) = (0u32, 0u32, 0u32, 0u32);
    if r.u(1)? == 1 {
        crop_l = r.ue()?;
        crop_r = r.ue()?;
        crop_t = r.ue()?;
        crop_b = r.ue()?;
    }

    let width_mbs = pic_width_in_mbs_minus1 + 1;
    let height_map = pic_height_in_map_units_minus1 + 1;
    let width = width_mbs.checked_mul(16)?;
    let height = height_map.checked_mul((2 - frame_mbs_only_flag) * 16)?;

    // Chroma subsampling for the crop units.
    let (sub_w, sub_h) = match chroma_format_idc {
        0 => (1, 1), // monochrome
        1 => (2, 2), // 4:2:0
        2 => (2, 1), // 4:2:2
        _ => (1, 1), // 4:4:4
    };
    let crop_unit_x = if chroma_format_idc == 0 { 1 } else { sub_w };
    let crop_unit_y = if chroma_format_idc == 0 {
        2 - frame_mbs_only_flag
    } else {
        sub_h * (2 - frame_mbs_only_flag)
    };
    let width = width.checked_sub(crop_l.checked_add(crop_r)?.checked_mul(crop_unit_x)?)?;
    let height = height.checked_sub(crop_t.checked_add(crop_b)?.checked_mul(crop_unit_y)?)?;
    Some((width, height))
}

/// Remove emulation-prevention bytes (`00 00 03` -> `00 00`) from an RBSP.
/// H.264 and H.265 share the byte pattern, so one routine serves both.
pub(super) fn remove_emulation_prevention(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut zeros = 0usize;
    let mut i = 0;
    while i < data.len() {
        let b = data[i];
        if zeros >= 2 && b == 3 && i + 1 < data.len() && data[i + 1] <= 3 {
            // Skip the emulation_prevention_three_byte.
            zeros = 0;
            i += 1;
            continue;
        }
        out.push(b);
        zeros = if b == 0 { zeros + 1 } else { 0 };
        i += 1;
    }
    out
}

/// Minimal MSB-first bit reader over a byte slice. Every read is bounds
/// checked and returns `None` past the end, keeping the SPS parser total.
pub(super) struct BitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl<'a> BitReader<'a> {
    pub(super) fn new(data: &'a [u8]) -> Self {
        Self { data, bit_pos: 0 }
    }

    pub(super) fn u(&mut self, n: u32) -> Option<u32> {
        let mut v = 0u32;
        for _ in 0..n {
            let byte = self.data.get(self.bit_pos / 8)?;
            let bit = (byte >> (7 - (self.bit_pos % 8))) & 1;
            v = (v << 1) | u32::from(bit);
            self.bit_pos += 1;
        }
        Some(v)
    }

    /// Unsigned Exp-Golomb.
    pub(super) fn ue(&mut self) -> Option<u32> {
        let mut leading_zeros = 0u32;
        while self.u(1)? == 0 {
            leading_zeros += 1;
            if leading_zeros > 31 {
                return None;
            }
        }
        if leading_zeros == 0 {
            return Some(0);
        }
        let rest = self.u(leading_zeros)?;
        Some((1u32 << leading_zeros) - 1 + rest)
    }

    /// Signed Exp-Golomb.
    fn se(&mut self) -> Option<i32> {
        let k = self.ue()?;
        let sign = if k % 2 == 0 { -1i64 } else { 1i64 };
        Some((sign * ((k as i64 + 1) / 2)) as i32)
    }
}
