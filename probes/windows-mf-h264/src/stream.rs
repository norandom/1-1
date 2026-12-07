//! H.264 byte streams (Annex B): access units, NAL units, the SPS fields the
//! report needs; pictures in memory; the synthetic frames the test streams
//! are encoded from.

use std::path::Path;

use anyhow::{Context, Result};

/// Splits an Annex B stream before each NAL unit that starts a new picture
/// (an IDR or non-IDR slice with `first_mb_in_slice == 0`), keeping SPS,
/// PPS and access unit delimiters with the picture that follows. The same
/// rule as the app's test helper `rdp::h264::connection::tests::access_units`.
pub fn access_units(stream: &[u8]) -> Vec<&[u8]> {
    let starts: Vec<usize> = (0..stream.len().saturating_sub(3))
        .filter(|&i| stream[i..i + 3] == [0, 0, 1])
        .collect();
    let mut cuts = vec![0];
    let mut seen_slice = false;
    for &start in &starts {
        let kind = stream.get(start + 3).map_or(0, |byte| byte & 0x1f);
        let first_in_picture =
            matches!(kind, 1 | 5) && stream.get(start + 4).is_some_and(|byte| byte & 0x80 != 0);
        if (first_in_picture || matches!(kind, 7 | 9)) && seen_slice {
            let cut = if start > 0 && stream[start - 1] == 0 {
                start - 1
            } else {
                start
            };
            if cuts.last().is_some_and(|&last| cut > last) {
                cuts.push(cut);
            }
            seen_slice = false;
        }
        seen_slice |= matches!(kind, 1 | 5);
    }
    cuts.push(stream.len());
    cuts.windows(2).map(|w| &stream[w[0]..w[1]]).collect()
}

/// The NAL units of an Annex B buffer, without start codes.
pub fn nal_units(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i..i + 3] == [0, 0, 1] {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    starts
        .iter()
        .enumerate()
        .map(|(n, &start)| {
            let mut end = starts.get(n + 1).map_or(data.len(), |&next| next - 3);
            while end > start && data[end - 1] == 0 {
                end -= 1;
            }
            &data[start..end]
        })
        .collect()
}

/// NAL unit types of an access unit, for the report.
pub fn nal_types(access_unit: &[u8]) -> Vec<u8> {
    nal_units(access_unit)
        .iter()
        .filter_map(|nal| nal.first().map(|byte| byte & 0x1f))
        .collect()
}

/// Slices in an access unit.
pub fn slice_count(access_unit: &[u8]) -> usize {
    nal_types(access_unit)
        .iter()
        .filter(|kind| matches!(kind, 1 | 5))
        .count()
}

/// Whether the access unit holds an IDR slice.
pub fn is_idr(access_unit: &[u8]) -> bool {
    nal_types(access_unit).contains(&5)
}

/// The SPS fields the report needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpsInfo {
    pub profile_idc: u8,
    pub level_idc: u8,
    pub width: u32,
    pub height: u32,
    pub coded_width: u32,
    pub coded_height: u32,
    pub max_num_ref_frames: u64,
    pub pic_order_cnt_type: u64,
    pub vui: bool,
    pub max_num_reorder_frames: Option<u64>,
    pub max_dec_frame_buffering: Option<u64>,
}

impl SpsInfo {
    pub fn profile_name(&self) -> &'static str {
        match self.profile_idc {
            66 => "baseline",
            77 => "main",
            88 => "extended",
            100 => "high",
            _ => "other",
        }
    }
}

/// The first SPS of an access unit or stream.
pub fn first_sps(data: &[u8]) -> Option<SpsInfo> {
    nal_units(data)
        .into_iter()
        .find(|nal| nal.first().is_some_and(|byte| byte & 0x1f == 7))
        .and_then(parse_sps)
}

/// Reads an SPS NAL unit (header byte included). `None` for a broken one.
pub fn parse_sps(nal: &[u8]) -> Option<SpsInfo> {
    let rbsp = unescape(nal.get(1..)?);
    let mut r = Bits {
        data: &rbsp,
        bit: 0,
    };
    let profile_idc = r.read(8)? as u8;
    r.read(8)?; // constraint flags
    let level_idc = r.read(8)? as u8;
    r.ue()?; // seq_parameter_set_id
    let mut chroma_format_idc = 1;
    if matches!(
        profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        chroma_format_idc = r.ue()?;
        if chroma_format_idc == 3 {
            r.read(1)?;
        }
        r.ue()?;
        r.ue()?;
        r.read(1)?;
        if r.read(1)? == 1 {
            for i in 0..if chroma_format_idc == 3 { 12 } else { 8 } {
                if r.read(1)? == 1 {
                    let size = if i < 6 { 16 } else { 64 };
                    let (mut last, mut next) = (8i64, 8i64);
                    for _ in 0..size {
                        if next != 0 {
                            let delta = r.se()?;
                            next = (last + delta + 256) % 256;
                        }
                        last = if next == 0 { last } else { next };
                    }
                }
            }
        }
    }
    r.ue()?; // log2_max_frame_num_minus4
    let pic_order_cnt_type = r.ue()?;
    match pic_order_cnt_type {
        0 => {
            r.ue()?;
        }
        1 => {
            r.read(1)?;
            r.se()?;
            r.se()?;
            for _ in 0..r.ue()? {
                r.se()?;
            }
        }
        _ => {}
    }
    let max_num_ref_frames = r.ue()?;
    r.read(1)?; // gaps_in_frame_num_value_allowed_flag
    let width_mbs = r.ue()? + 1;
    let height_map_units = r.ue()? + 1;
    let frame_mbs_only = r.read(1)?;
    if frame_mbs_only == 0 {
        r.read(1)?;
    }
    r.read(1)?; // direct_8x8_inference_flag
    let (mut crop_left, mut crop_right, mut crop_top, mut crop_bottom) = (0, 0, 0, 0);
    if r.read(1)? == 1 {
        crop_left = r.ue()?;
        crop_right = r.ue()?;
        crop_top = r.ue()?;
        crop_bottom = r.ue()?;
    }
    let coded_width = width_mbs * 16;
    let coded_height = (2 - frame_mbs_only) * height_map_units * 16;
    let (unit_x, unit_y) = match chroma_format_idc {
        0 | 3 => (1, 2 - frame_mbs_only),
        2 => (2, 2 - frame_mbs_only),
        _ => (2, 2 * (2 - frame_mbs_only)),
    };
    let width = coded_width - unit_x * (crop_left + crop_right);
    let height = coded_height - unit_y * (crop_top + crop_bottom);

    let mut info = SpsInfo {
        profile_idc,
        level_idc,
        width: width as u32,
        height: height as u32,
        coded_width: coded_width as u32,
        coded_height: coded_height as u32,
        max_num_ref_frames,
        pic_order_cnt_type,
        vui: false,
        max_num_reorder_frames: None,
        max_dec_frame_buffering: None,
    };
    if r.read(1)? == 0 {
        return Some(info);
    }
    info.vui = true;
    if r.read(1)? == 1 && r.read(8)? == 255 {
        r.read(32)?;
    }
    if r.read(1)? == 1 {
        r.read(1)?;
    }
    if r.read(1)? == 1 {
        r.read(4)?;
        if r.read(1)? == 1 {
            r.read(24)?;
        }
    }
    if r.read(1)? == 1 {
        r.ue()?;
        r.ue()?;
    }
    if r.read(1)? == 1 {
        r.read(32)?;
        r.read(32)?;
        r.read(1)?;
    }
    let nal_hrd = r.read(1)? == 1;
    if nal_hrd {
        skip_hrd(&mut r)?;
    }
    let vcl_hrd = r.read(1)? == 1;
    if vcl_hrd {
        skip_hrd(&mut r)?;
    }
    if nal_hrd || vcl_hrd {
        r.read(1)?;
    }
    r.read(1)?; // pic_struct_present_flag
    if r.read(1)? == 1 {
        r.read(1)?;
        for _ in 0..4 {
            r.ue()?;
        }
        info.max_num_reorder_frames = Some(r.ue()?);
        info.max_dec_frame_buffering = Some(r.ue()?);
    }
    Some(info)
}

fn skip_hrd(r: &mut Bits) -> Option<()> {
    let count = r.ue()? + 1;
    r.read(8)?;
    for _ in 0..count {
        r.ue()?;
        r.ue()?;
        r.read(1)?;
    }
    r.read(20)?;
    Some(())
}

fn unescape(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut zeros = 0;
    for &byte in data {
        if zeros >= 2 && byte == 3 {
            zeros = 0;
            continue;
        }
        zeros = if byte == 0 { zeros + 1 } else { 0 };
        out.push(byte);
    }
    out
}

struct Bits<'a> {
    data: &'a [u8],
    bit: usize,
}

impl Bits<'_> {
    fn read(&mut self, n: u32) -> Option<u64> {
        let mut value = 0;
        for _ in 0..n {
            let byte = *self.data.get(self.bit / 8)?;
            value = (value << 1) | u64::from((byte >> (7 - self.bit % 8)) & 1);
            self.bit += 1;
        }
        Some(value)
    }

    fn ue(&mut self) -> Option<u64> {
        let mut zeros = 0;
        while self.read(1)? == 0 {
            zeros += 1;
            if zeros > 32 {
                return None;
            }
        }
        Some((1u64 << zeros) - 1 + self.read(zeros)?)
    }

    fn se(&mut self) -> Option<i64> {
        let code = self.ue()? as i64;
        Some(if code % 2 == 1 {
            (code + 1) / 2
        } else {
            -(code / 2)
        })
    }
}

/// A 4:2:0 picture with three planes, tightly packed.
#[derive(Clone, Debug)]
pub struct I420 {
    pub width: usize,
    pub height: usize,
    pub y: Vec<u8>,
    pub u: Vec<u8>,
    pub v: Vec<u8>,
}

/// A 4:2:0 picture with a luma plane and an interleaved CbCr plane,
/// tightly packed (the layout of NV12 without the pitch).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Nv12 {
    pub width: usize,
    pub height: usize,
    pub y: Vec<u8>,
    pub uv: Vec<u8>,
}

impl I420 {
    /// Y, then CbCr interleaved: the input layout of the Media Foundation
    /// encoder.
    pub fn to_nv12_bytes(&self) -> Vec<u8> {
        let mut out = self.y.clone();
        out.reserve(self.u.len() * 2);
        for (u, v) in self.u.iter().zip(&self.v) {
            out.push(*u);
            out.push(*v);
        }
        out
    }
}

fn hash(mut x: u32) -> u32 {
    x ^= x >> 16;
    x = x.wrapping_mul(0x7feb_352d);
    x ^= x >> 15;
    x = x.wrapping_mul(0x846c_a68b);
    x ^ (x >> 16)
}

/// Frame `index` of the synthetic test sequence at `width` x `height`
/// (both even): a gradient desktop, a terminal-like text area that scrolls
/// three rows of pixels per frame, a moving coloured box, and the frame
/// number as sixteen black or white squares in the top row, so a picture
/// shows which frame it is.
pub fn synthetic(width: usize, height: usize, index: usize) -> I420 {
    let (cw, ch) = (width / 2, height / 2);
    let mut y = vec![0u8; width * height];
    let mut u = vec![0u8; cw * ch];
    let mut v = vec![0u8; cw * ch];
    let text_right = width * 2 / 3;
    let scroll = index * 3;
    let box_size = 64.min(width / 4).max(2);
    let box_x = (index * 13) % (width - box_size).max(1);
    let box_y = (height / 3 + (index * 5) % (height / 2).max(1)).min(height - box_size);
    for row in 0..height {
        for col in 0..width {
            let mut luma = 40 + (col * 80 / width) as u32 + (row * 40 / height) as u32;
            if row < 16 && col < 16 * 16 {
                let bit = col / 16;
                luma = if (index >> bit) & 1 == 1 { 235 } else { 16 };
            } else if col < text_right && row >= 16 {
                let text_row = row + scroll;
                let line = (text_row / 16) as u32;
                let in_line = text_row % 16;
                let glyph = (col / 8) as u32;
                let in_glyph = col % 8;
                luma = 24;
                let length = hash(line.wrapping_mul(7919)) % (text_right as u32 / 8);
                if glyph < length && (2..14).contains(&in_line) && (1..7).contains(&in_glyph) {
                    let bits = hash(
                        line.wrapping_mul(2_654_435_761)
                            ^ glyph.wrapping_mul(40_503)
                            ^ in_line as u32,
                    );
                    if (bits >> (in_glyph - 1)) & 1 == 1 {
                        luma = 220;
                    }
                }
            }
            if (box_x..box_x + box_size).contains(&col) && (box_y..box_y + box_size).contains(&row)
            {
                luma = 150 + ((col - box_x + row - box_y) % 64) as u32;
            }
            y[row * width + col] = luma.min(255) as u8;
        }
    }
    for row in 0..ch {
        for col in 0..cw {
            let (full_col, full_row) = (col * 2, row * 2);
            let (mut cb, mut cr) = (98 + (col * 60 / cw) as u32, 108 + (row * 40 / ch) as u32);
            if full_col < text_right && full_row >= 16 {
                let line = ((full_row + scroll) / 16) as u32;
                (cb, cr) = match hash(line) % 5 {
                    0 => (90, 150),
                    1 => (160, 110),
                    _ => (128, 128),
                };
            }
            if full_row < 16 && full_col < 256 {
                (cb, cr) = (128, 128);
            }
            if (box_x..box_x + box_size).contains(&full_col)
                && (box_y..box_y + box_size).contains(&full_row)
            {
                (cb, cr) = (200, 70 + (index % 64) as u32);
            }
            u[row * cw + col] = cb as u8;
            v[row * cw + col] = cr as u8;
        }
    }
    I420 {
        width,
        height,
        y,
        u,
        v,
    }
}

/// Reads a `.264` file.
pub fn read(path: &Path) -> Result<Vec<u8>> {
    std::fs::read(path).with_context(|| format!("read {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn annex_b(nals: &[&[u8]]) -> Vec<u8> {
        nals.iter()
            .flat_map(|nal| [&[0u8, 0, 0, 1][..], nal].concat())
            .collect()
    }

    #[test]
    fn access_units_cut_before_each_picture_and_keep_parameter_sets() {
        let stream = annex_b(&[
            &[0x67, 1],
            &[0x68, 2],
            &[0x65, 0x88],
            &[0x41, 0x9a],
            &[0x41, 0x9b],
        ]);
        let units = access_units(&stream);
        assert_eq!(units.len(), 3);
        assert_eq!(nal_types(units[0]), vec![7, 8, 5]);
        assert_eq!(nal_types(units[1]), vec![1]);
    }

    #[test]
    fn a_second_slice_of_the_same_picture_stays_in_its_access_unit() {
        // first_mb_in_slice != 0: the first bit after the header is 0.
        let stream = annex_b(&[&[0x65, 0x88], &[0x65, 0x40], &[0x41, 0x9a]]);
        let units = access_units(&stream);
        assert_eq!(units.len(), 2);
        assert_eq!(slice_count(units[0]), 2);
    }

    #[derive(Default)]
    struct Writer {
        bits: Vec<bool>,
    }

    impl Writer {
        fn put(&mut self, value: u64, n: u32) {
            for i in (0..n).rev() {
                self.bits.push((value >> i) & 1 == 1);
            }
        }

        fn ue(&mut self, value: u64) {
            let code = value + 1;
            let len = 64 - code.leading_zeros();
            self.put(0, len - 1);
            self.put(code, len);
        }

        fn bytes(mut self) -> Vec<u8> {
            self.bits.push(true);
            while !self.bits.len().is_multiple_of(8) {
                self.bits.push(false);
            }
            self.bits
                .chunks(8)
                .map(|bits| {
                    bits.iter()
                        .fold(0u8, |byte, &bit| (byte << 1) | u8::from(bit))
                })
                .collect()
        }
    }

    #[test]
    fn a_1080p_sps_has_a_cropped_height_and_its_restriction() {
        let mut w = Writer::default();
        w.put(66, 8);
        w.put(0xc0, 8);
        w.put(40, 8);
        w.ue(0); // sps id
        w.ue(0); // log2_max_frame_num_minus4
        w.ue(2); // pic_order_cnt_type
        w.ue(1); // max_num_ref_frames
        w.put(0, 1);
        w.ue(119);
        w.ue(67);
        w.put(1, 1); // frame_mbs_only
        w.put(1, 1); // direct_8x8
        w.put(1, 1); // cropping
        w.ue(0);
        w.ue(0);
        w.ue(0);
        w.ue(4);
        w.put(1, 1); // vui
        w.put(0, 6); // aspect, overscan, signal, chroma loc, timing, nal hrd
        w.put(0, 2); // vcl hrd, pic struct
        w.put(1, 1); // bitstream_restriction
        w.put(1, 1);
        w.ue(2);
        w.ue(1);
        w.ue(16);
        w.ue(16);
        w.ue(0); // max_num_reorder_frames
        w.ue(1); // max_dec_frame_buffering
        let sps = [vec![0x67], w.bytes()].concat();
        let info = parse_sps(&sps).expect("parses");
        assert_eq!((info.coded_width, info.coded_height), (1920, 1088));
        assert_eq!((info.width, info.height), (1920, 1080));
        assert_eq!(info.max_num_reorder_frames, Some(0));
        assert_eq!(info.max_dec_frame_buffering, Some(1));
    }

    #[test]
    fn synthetic_frames_differ_and_carry_their_index() {
        let a = synthetic(64, 48, 1);
        let b = synthetic(64, 48, 2);
        assert_ne!(a.y, b.y);
        assert_eq!(a.y[0], 235);
        assert_eq!(b.y[0], 16);
        assert_eq!(a.to_nv12_bytes().len(), 64 * 48 * 3 / 2);
    }
}
