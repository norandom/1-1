//! Rewrites H.264 sequence parameter sets so a decoder outputs every picture
//! at once (requirement 6.2). Moved from the spike `spike/h264-hw-decode`
//! (`probes/gst-h264-decode/src/sps.rs`).
//!
//! RDP streams never reorder pictures: each AVC420 bitmap stream carries one
//! picture that must be shown now. An SPS without VUI `bitstream_restriction`
//! leaves a decoder to assume reordering, and GStreamer's H.264 base decoder
//! (`vah264dec`) holds a picture back while its DPB is full of reference
//! frames: with a one-frame DPB, as Cisco's encoder declares (the spike), or
//! with as many frames as references, as x264 declares (`max_num_ref_frames`
//! = `max_dec_frame_buffering` = 3; found in task 10). This sets
//! `max_num_reorder_frames = 0` and `max_dec_frame_buffering` to at least
//! one more than `max_num_ref_frames`, leaving every other field as sent.
//! GStreamer sizes its DPB from that field, also above the level's limit.

/// Even without references, a one-frame DPB holds a picture back.
/// Measured with GStreamer 1.28.2 on Intel and AMD.
const MIN_BUFFERING: u64 = 2;

/// Returns `data` (Annex B) with every SPS rewritten, or `None` when nothing
/// changed or no SPS could be parsed (the caller then passes `data` on as it
/// is). NAL units are rejoined with four-byte start codes.
pub fn rewrite_annex_b(data: &[u8]) -> Option<Vec<u8>> {
    let nals = split_annex_b(data);
    if !nals
        .iter()
        .any(|&(start, end)| end > start && data[start] & 0x1f == 7)
    {
        return None;
    }
    let mut out = Vec::with_capacity(data.len() + 16);
    let mut changed = false;
    for (start, end) in nals {
        out.extend_from_slice(&[0, 0, 0, 1]);
        let nal = &data[start..end];
        if !nal.is_empty()
            && nal[0] & 0x1f == 7
            && let Some(rewritten) = rewrite_sps(nal)
        {
            out.extend_from_slice(&rewritten);
            changed = true;
            continue;
        }
        out.extend_from_slice(nal);
    }
    changed.then_some(out)
}

/// (start, end) of each NAL unit's bytes after its start code.
fn split_annex_b(data: &[u8]) -> Vec<(usize, usize)> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    starts
        .iter()
        .enumerate()
        .map(|(k, &start)| {
            let mut end = starts.get(k + 1).map_or(data.len(), |&next| next - 3);
            // A four-byte start code leaves a zero before the next one.
            while end > start && data[end - 1] == 0 {
                end -= 1;
            }
            (start, end)
        })
        .collect()
}

/// The SPS NAL unit `nal` (header byte included) with immediate output, or
/// `None` when it already has it or does not parse.
fn rewrite_sps(nal: &[u8]) -> Option<Vec<u8>> {
    let rbsp = unescape(&nal[1..]);
    let mut r = Reader {
        data: &rbsp,
        bit: 0,
    };
    let mut w = Writer::default();

    let profile_idc = r.copy(&mut w, 8)?;
    r.copy(&mut w, 16)?; // constraint flags, level_idc
    r.copy_ue(&mut w)?; // seq_parameter_set_id
    if matches!(
        profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        let chroma_format_idc = r.copy_ue(&mut w)?;
        if chroma_format_idc == 3 {
            r.copy(&mut w, 1)?;
        }
        r.copy_ue(&mut w)?;
        r.copy_ue(&mut w)?;
        r.copy(&mut w, 1)?;
        if r.copy(&mut w, 1)? == 1 {
            for i in 0..if chroma_format_idc == 3 { 12 } else { 8 } {
                if r.copy(&mut w, 1)? == 1 {
                    let size = if i < 6 { 16 } else { 64 };
                    let (mut last, mut next) = (8i64, 8i64);
                    for _ in 0..size {
                        if next != 0 {
                            let delta = r.copy_se(&mut w)?;
                            next = (last + delta + 256) % 256;
                        }
                        last = if next == 0 { last } else { next };
                    }
                }
            }
        }
    }
    r.copy_ue(&mut w)?; // log2_max_frame_num_minus4
    match r.copy_ue(&mut w)? {
        0 => {
            r.copy_ue(&mut w)?;
        }
        1 => {
            r.copy(&mut w, 1)?;
            r.copy_se(&mut w)?;
            r.copy_se(&mut w)?;
            for _ in 0..r.copy_ue(&mut w)? {
                r.copy_se(&mut w)?;
            }
        }
        _ => {}
    }
    let max_num_ref_frames = r.copy_ue(&mut w)?;
    let wanted = buffering_for(max_num_ref_frames);
    r.copy(&mut w, 1)?; // gaps_in_frame_num_value_allowed_flag
    r.copy_ue(&mut w)?;
    r.copy_ue(&mut w)?;
    if r.copy(&mut w, 1)? == 0 {
        r.copy(&mut w, 1)?;
    }
    r.copy(&mut w, 1)?; // direct_8x8_inference_flag
    if r.copy(&mut w, 1)? == 1 {
        for _ in 0..4 {
            r.copy_ue(&mut w)?;
        }
    }

    // vui_parameters_present_flag
    if r.read(1)? == 0 {
        w.put(1, 1);
        // aspect, overscan, video signal, chroma loc, timing, nal hrd, vcl hrd, pic struct: absent.
        w.put(0, 8);
    } else {
        w.put(1, 1);
        if r.copy(&mut w, 1)? == 1 && r.copy(&mut w, 8)? == 255 {
            r.copy(&mut w, 32)?;
        }
        if r.copy(&mut w, 1)? == 1 {
            r.copy(&mut w, 1)?;
        }
        if r.copy(&mut w, 1)? == 1 {
            r.copy(&mut w, 4)?;
            if r.copy(&mut w, 1)? == 1 {
                r.copy(&mut w, 24)?;
            }
        }
        if r.copy(&mut w, 1)? == 1 {
            r.copy_ue(&mut w)?;
            r.copy_ue(&mut w)?;
        }
        if r.copy(&mut w, 1)? == 1 {
            r.copy(&mut w, 32)?;
            r.copy(&mut w, 32)?;
            r.copy(&mut w, 1)?;
        }
        let nal_hrd = r.copy(&mut w, 1)? == 1;
        if nal_hrd {
            copy_hrd(&mut r, &mut w)?;
        }
        let vcl_hrd = r.copy(&mut w, 1)? == 1;
        if vcl_hrd {
            copy_hrd(&mut r, &mut w)?;
        }
        if nal_hrd || vcl_hrd {
            r.copy(&mut w, 1)?;
        }
        r.copy(&mut w, 1)?; // pic_struct_present_flag
        if r.read(1)? == 1 {
            // An existing restriction: keep its motion-vector limits, replace the two counts.
            w.put(1, 1);
            r.copy(&mut w, 1)?;
            for _ in 0..4 {
                r.copy_ue(&mut w)?;
            }
            let reorder = r.read_ue()?;
            let buffering = r.read_ue()?;
            if reorder == 0 && buffering >= wanted {
                return None; // already immediate output
            }
            w.put_ue(0);
            w.put_ue(buffering.max(wanted));
            return Some(finish(nal[0], w));
        }
    }
    // bitstream_restriction_flag and its fields.
    w.put(1, 1);
    w.put(1, 1); // motion_vectors_over_pic_boundaries_flag
    w.put_ue(2); // max_bytes_per_pic_denom (spec default)
    w.put_ue(1); // max_bits_per_mb_denom (spec default)
    w.put_ue(16); // log2_max_mv_length_horizontal (spec default)
    w.put_ue(16); // log2_max_mv_length_vertical (spec default)
    w.put_ue(0); // max_num_reorder_frames
    w.put_ue(wanted); // max_dec_frame_buffering
    Some(finish(nal[0], w))
}

/// The `max_dec_frame_buffering` that makes a decoder output at once: one
/// frame more than the references, and at least `MIN_BUFFERING`.
fn buffering_for(max_num_ref_frames: u64) -> u64 {
    (max_num_ref_frames + 1).max(MIN_BUFFERING)
}

fn copy_hrd(r: &mut Reader, w: &mut Writer) -> Option<()> {
    let count = r.copy_ue(w)? + 1;
    r.copy(w, 8)?;
    for _ in 0..count {
        r.copy_ue(w)?;
        r.copy_ue(w)?;
        r.copy(w, 1)?;
    }
    r.copy(w, 20)?;
    Some(())
}

fn finish(header: u8, mut w: Writer) -> Vec<u8> {
    w.put(1, 1); // rbsp_stop_one_bit
    while !w.bits.is_multiple_of(8) {
        w.put(0, 1);
    }
    let mut out = vec![header];
    out.extend(escape(&w.bytes));
    out
}

/// Removes emulation prevention bytes (`00 00 03` → `00 00`).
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

/// Inserts emulation prevention bytes where two zeros precede a byte <= 3.
fn escape(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 4);
    let mut zeros = 0;
    for &byte in data {
        if zeros >= 2 && byte <= 3 {
            out.push(3);
            zeros = 0;
        }
        zeros = if byte == 0 { zeros + 1 } else { 0 };
        out.push(byte);
    }
    out
}

struct Reader<'a> {
    data: &'a [u8],
    bit: usize,
}

impl Reader<'_> {
    fn read(&mut self, n: u32) -> Option<u64> {
        let mut value = 0;
        for _ in 0..n {
            let byte = *self.data.get(self.bit / 8)?;
            value = value << 1 | u64::from(byte >> (7 - self.bit % 8) & 1);
            self.bit += 1;
        }
        Some(value)
    }

    fn read_ue(&mut self) -> Option<u64> {
        let mut zeros = 0;
        while self.read(1)? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        Some((1 << zeros) - 1 + self.read(zeros)?)
    }

    fn copy(&mut self, w: &mut Writer, n: u32) -> Option<u64> {
        let value = self.read(n)?;
        w.put(value, n);
        Some(value)
    }

    fn copy_ue(&mut self, w: &mut Writer) -> Option<u64> {
        let value = self.read_ue()?;
        w.put_ue(value);
        Some(value)
    }

    fn copy_se(&mut self, w: &mut Writer) -> Option<i64> {
        let code = self.copy_ue(w)? as i64;
        Some(if code % 2 == 1 {
            (code + 1) / 2
        } else {
            -(code / 2)
        })
    }
}

#[derive(Default)]
struct Writer {
    bytes: Vec<u8>,
    bits: usize,
}

impl Writer {
    fn put(&mut self, value: u64, n: u32) {
        for i in (0..n).rev() {
            if self.bits.is_multiple_of(8) {
                self.bytes.push(0);
            }
            let bit = (value >> i & 1) as u8;
            if let Some(last) = self.bytes.last_mut() {
                *last |= bit << (7 - self.bits % 8);
            }
            self.bits += 1;
        }
    }

    fn put_ue(&mut self, value: u64) {
        let code = value + 1;
        let length = 64 - code.leading_zeros();
        self.put(0, length - 1);
        self.put(code, length);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(text: &str) -> Vec<u8> {
        (0..text.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
            .collect()
    }

    fn annex_b(nals: &[&[u8]]) -> Vec<u8> {
        nals.iter()
            .flat_map(|nal| [&[0, 0, 0, 1][..], nal].concat())
            .collect()
    }

    // SPS NAL units of real encoders (header byte included), taken from the
    // streams the decoder is tested with; the fields in the comments are
    // ffmpeg's `trace_headers` reading of each.

    /// Cisco's encoder (GStreamer `openh264enc`), baseline 1920×1080:
    /// one reference frame, restriction with reorder 0 and buffering 1.
    const OPENH264_BASELINE: &str = "6742c02a8c680780227e5807844235";
    /// ffmpeg `h264_vaapi`, main 1920×1080: timing info, emulation
    /// prevention bytes, restriction with reorder 0 and buffering 1.
    const FFMPEG_VAAPI_MAIN: &str = "674d4c2a95a01e0089f9701688000003000800000303c478402150";
    /// x264, high 1920×1080: three reference frames, reorder 0, buffering 3
    /// (`vah264dec` held its pictures back until rewritten).
    const X264_HIGH: &str = "6764002aacb200f0044fcb8088000003000800000303c078c19240";
    /// GStreamer `vah264lpenc`, high 1920×1080: three reference frames,
    /// reorder 0, buffering 4.
    const VAH264LPENC_HIGH: &str =
        "2764002aac24a401e0089f97ff0001000110000003001000000789da08042580";
    /// `OPENH264_BASELINE` cut before its VUI (`vui_parameters_present_flag`
    /// 0), as an encoder that writes no VUI sends it.
    const WITHOUT_VUI: &str = "6742c02a8c680780227e54";

    /// Whether an SPS already outputs at once: a second rewrite leaves it
    /// alone only when it has reorder 0 and buffering above its references
    /// and at least 2.
    fn is_immediate(sps: &[u8]) -> bool {
        rewrite_sps(sps).is_none()
    }

    // Expected bytes checked with ffmpeg's `trace_headers`: against the
    // input, only `max_dec_frame_buffering` changes (1 to 2, 3 to 4), or the
    // VUI with the restriction is added.

    #[test]
    fn a_one_frame_dpb_is_raised_to_two_with_no_reordering() {
        let rewritten = rewrite_sps(&hex(OPENH264_BASELINE)).expect("rewritten");
        assert_eq!(rewritten, hex("6742c02a8c680780227e5807844237"));
        assert!(is_immediate(&rewritten));
    }

    #[test]
    fn timing_info_and_emulation_prevention_survive_the_rewrite() {
        let rewritten = rewrite_sps(&hex(FFMPEG_VAAPI_MAIN)).expect("rewritten");
        assert_eq!(
            rewritten,
            hex("674d4c2a95a01e0089f9701688000003000800000303c478402170")
        );
        assert!(is_immediate(&rewritten));
    }

    #[test]
    fn an_sps_without_vui_gets_a_restriction() {
        let rewritten = rewrite_sps(&hex(WITHOUT_VUI)).expect("rewritten");
        assert_eq!(rewritten, hex("6742c02a8c680780227e5806d0442370"));
        assert!(is_immediate(&rewritten));
    }

    #[test]
    fn a_dpb_as_large_as_the_references_gets_one_frame_more() {
        let rewritten = rewrite_sps(&hex(X264_HIGH)).expect("rewritten");
        assert_eq!(
            rewritten,
            hex("6764002aacb200f0044fcb8088000003000800000303c078c192c0")
        );
        assert!(is_immediate(&rewritten));
    }

    #[test]
    fn an_sps_that_already_outputs_at_once_is_left_alone() {
        assert_eq!(rewrite_sps(&hex(VAH264LPENC_HIGH)), None);
        let unit = annex_b(&[
            &hex(VAH264LPENC_HIGH),
            &[0x68, 0xeb, 0xe3, 0xcb],
            &[0x65, 0x88],
        ]);
        assert_eq!(rewrite_annex_b(&unit), None);
    }

    #[test]
    fn the_buffering_is_one_frame_more_than_the_references_and_at_least_two() {
        let wanted: Vec<u64> = (0..5).map(buffering_for).collect();
        assert_eq!(wanted, [2, 2, 3, 4, 5]);
    }

    #[test]
    fn only_the_sps_changes_in_an_access_unit() {
        let (pps, slice) = (&[0x68, 0xce, 0x3c, 0x80][..], &[0x65, 0x88, 0x84, 0x00][..]);
        // Three-byte start codes in, four-byte ones out; a slice that ends
        // in zero bytes loses them as trailing padding.
        let mut unit = vec![0, 0, 1];
        unit.extend(hex(OPENH264_BASELINE));
        unit.extend([0, 0, 1]);
        unit.extend(pps);
        unit.extend([0, 0, 0, 1]);
        unit.extend(slice);
        let rewritten = rewrite_annex_b(&unit).expect("rewritten");
        assert_eq!(
            rewritten,
            annex_b(&[&hex("6742c02a8c680780227e5807844237"), pps, &slice[..3]])
        );
        assert_eq!(
            rewrite_annex_b(&rewritten),
            None,
            "a second pass changes nothing"
        );
    }

    #[test]
    fn units_without_an_sps_or_with_a_broken_one_pass_unchanged() {
        assert_eq!(rewrite_annex_b(&annex_b(&[&[0x65, 0x88, 0x84]])), None);
        assert_eq!(rewrite_annex_b(&[]), None);
        // An SPS cut short does not parse: it is not rewritten.
        let broken = hex(&OPENH264_BASELINE[..12]);
        assert_eq!(rewrite_sps(&broken), None);
        assert_eq!(rewrite_annex_b(&annex_b(&[&broken, &[0x65, 0x88]])), None);
    }

    #[test]
    fn emulation_prevention_round_trips() {
        let raw = [0, 0, 0, 0, 0, 1, 0, 0, 2, 0, 0, 3, 0, 0, 4];
        let escaped = escape(&raw);
        assert_eq!(
            escaped,
            [0, 0, 3, 0, 0, 3, 0, 1, 0, 0, 3, 2, 0, 0, 3, 3, 0, 0, 4]
        );
        assert_eq!(unescape(&escaped), raw);
    }

    #[test]
    fn exp_golomb_codes_round_trip() {
        let mut w = Writer::default();
        for value in [0, 1, 2, 3, 7, 16, 255, 65_535] {
            w.put_ue(value);
        }
        let mut r = Reader {
            data: &w.bytes,
            bit: 0,
        };
        for value in [0, 1, 2, 3, 7, 16, 255, 65_535] {
            assert_eq!(r.read_ue(), Some(value));
        }
    }
}
