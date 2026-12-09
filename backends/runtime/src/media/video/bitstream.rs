// SPDX-FileCopyrightText: 2026 Patrick Gaskin
// SPDX-License-Identifier: GPL-3.0-or-later

//! What a decoder can tell from a frame's first bytes without decoding it.

use super::Codec;

/// Whether `frame` is one a decoder that has seen nothing yet can decode: a
/// key frame that carries what it is decoded with. For a decoder that has
/// to start over in the middle of a stream (MediaCodec, given a frame larger
/// than its input buffers, is stopped and configured again with larger
/// ones), it is the difference between feeding the frame and asking the far
/// end for another.
///
/// H.264 and H.265: an access unit with a sequence parameter set and an IDR
/// (H.265: IRAP) slice in it, which is how every encoder tested sends a key
/// frame. VP8 and VP9: the frame header's key frame flag. AV1 is never
/// one here, since its key frame is a field deep in a frame header, behind a
/// sequence header that decides how to read it; a caller that gets false
/// asks for a key frame, which costs a round trip rather than a picture.
pub fn starts_stream(codec: Codec, frame: &[u8]) -> bool {
    match codec {
        Codec::H264 => {
            let (mut sps, mut idr) = (false, false);
            for nal in nal_units(frame) {
                match nal & 0x1f {
                    7 => sps = true,
                    5 => idr = true,
                    _ => {}
                }
            }
            sps && idr
        }
        Codec::H265 => {
            let (mut sps, mut irap) = (false, false);
            for nal in nal_units(frame) {
                match (nal >> 1) & 0x3f {
                    33 => sps = true,
                    16..=21 => irap = true,
                    _ => {}
                }
            }
            sps && irap
        }
        // RFC 6386 9.1: the frame tag's lowest bit is 0 for a key frame,
        // whose start code follows the three-byte tag.
        Codec::Vp8 => frame.len() >= 10 && frame[0] & 1 == 0 && frame[3..6] == [0x9d, 0x01, 0x2a],
        // VP9's uncompressed header: frame marker (2 bits, 0b10), profile (2
        // bits, and a reserved one for profile 3), show_existing_frame, then
        // frame_type, which is 0 for a key frame.
        Codec::Vp9 => {
            let Some(&b) = frame.first() else { return false };
            if b >> 6 != 0b10 {
                return false;
            }
            let profile = (((b >> 4) & 1) << 1) | ((b >> 5) & 1);
            let at = if profile == 3 { 2 } else { 3 };
            let show_existing = (b >> at) & 1;
            let frame_type = (b >> (at - 1)) & 1;
            show_existing == 0 && frame_type == 0
        }
        Codec::Av1 => false,
    }
}

/// The first byte of each NAL unit of an Annex B stream: what follows every
/// three-byte start code (a four-byte one ends in the same three).
fn nal_units(stream: &[u8]) -> impl Iterator<Item = u8> + '_ {
    stream.windows(4).filter(|w| w[..3] == [0, 0, 1]).map(|w| w[3])
}

/// `frame` with every H.264 sequence parameter set in it saying that the
/// stream never reorders pictures, or `None` where there is nothing to change
/// (no SPS, an SPS that already says how much it reorders, or one this cannot
/// read).
///
/// What it says is a VUI `bitstream_restriction` with
/// `max_num_reorder_frames` 0 and `max_dec_frame_buffering` equal to the
/// SPS's own `max_num_ref_frames`. Without one, a decoder must assume the
/// stream may reorder as many pictures as its level's DPB holds, and is
/// allowed to hold each picture back until that many more have come in:
/// Apple's VideoToolbox writes an SPS with no VUI at all, and Qualcomm's
/// `c2.qti.avc.decoder` then gives each picture back only once the next frame
/// arrives, even when asked for `low-latency`. Moonlight rewrites the SPS
/// the same way for the same decoders.
///
/// It is only true of a stream that does not reorder, which a caller that
/// pairs every picture with the frame that made it (an RDP client, drawing
/// each frame's rectangles out of its own picture) already relies on.
pub fn h264_without_reordering(frame: &[u8]) -> Option<Vec<u8>> {
    let mut out: Option<Vec<u8>> = None;
    let mut copied = 0;
    for (start, end) in annex_b_nal_ranges(frame) {
        if frame[start] & 0x1f != 7 {
            continue;
        }
        let Some(sps) = sps_without_reordering(&frame[start..end]) else {
            continue;
        };
        let out = out.get_or_insert_with(|| Vec::with_capacity(frame.len() + 16));
        out.extend_from_slice(&frame[copied..start]);
        out.extend_from_slice(&sps);
        copied = end;
    }
    let mut out = out?;
    out.extend_from_slice(&frame[copied..]);
    Some(out)
}

/// Where each NAL unit of an Annex B stream starts (its header byte) and
/// ends, the zero bytes before the next start code left out.
fn annex_b_nal_ranges(stream: &[u8]) -> Vec<(usize, usize)> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= stream.len() {
        if stream[i] == 0 && stream[i + 1] == 0 && stream[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut ranges = Vec::with_capacity(starts.len());
    for (n, &start) in starts.iter().enumerate() {
        let mut end = starts.get(n + 1).map_or(stream.len(), |&next| next - 3);
        while end > start && stream[end - 1] == 0 {
            end -= 1;
        }
        if end > start {
            ranges.push((start, end));
        }
    }
    ranges
}

/// One SPS NAL unit (header byte included) with a `bitstream_restriction`
/// that says it does not reorder, or `None` where it says something already
/// or cannot be read.
fn sps_without_reordering(nal: &[u8]) -> Option<Vec<u8>> {
    let rbsp = unescape(&nal[1..]);
    let mut r = BitReader::new(&rbsp);
    let profile_idc = r.bits(8)?;
    r.bits(16)?; // constraint flags, level_idc
    r.ue()?; // seq_parameter_set_id
    if matches!(profile_idc, 100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135) {
        let chroma_format_idc = r.ue()?;
        if chroma_format_idc == 3 {
            r.bits(1)?; // separate_colour_plane_flag
        }
        r.ue()?; // bit_depth_luma_minus8
        r.ue()?; // bit_depth_chroma_minus8
        r.bits(1)?; // qpprime_y_zero_transform_bypass_flag
        if r.bits(1)? == 1 {
            // seq_scaling_matrix_present_flag
            for i in 0..if chroma_format_idc == 3 { 12 } else { 8 } {
                if r.bits(1)? == 1 {
                    skip_scaling_list(&mut r, if i < 6 { 16 } else { 64 })?;
                }
            }
        }
    }
    r.ue()?; // log2_max_frame_num_minus4
    match r.ue()? {
        0 => {
            r.ue()?; // log2_max_pic_order_cnt_lsb_minus4
        }
        1 => {
            r.bits(1)?; // delta_pic_order_always_zero_flag
            r.ue()?; // offset_for_non_ref_pic (se)
            r.ue()?; // offset_for_top_to_bottom_field (se)
            for _ in 0..r.ue()? {
                r.ue()?; // offset_for_ref_frame (se)
            }
        }
        _ => {}
    }
    let max_num_ref_frames = r.ue()?;
    r.bits(1)?; // gaps_in_frame_num_value_allowed_flag
    r.ue()?; // pic_width_in_mbs_minus1
    r.ue()?; // pic_height_in_map_units_minus1
    if r.bits(1)? == 0 {
        r.bits(1)?; // mb_adaptive_frame_field_flag
    }
    r.bits(1)?; // direct_8x8_inference_flag
    if r.bits(1)? == 1 {
        for _ in 0..4 {
            r.ue()?; // frame_crop_*_offset
        }
    }

    // Everything up to the flag that is set here is kept as it is; what
    // follows that flag is replaced.
    let mut w = BitWriter::default();
    if r.bits(1)? == 0 {
        w.copy(&rbsp, r.pos - 1);
        w.bit(1); // vui_parameters_present_flag
        for _ in 0..8 {
            // aspect ratio, overscan, video signal type, chroma location,
            // timing, NAL HRD, VCL HRD, pic_struct: none
            w.bit(0);
        }
    } else {
        if r.bits(1)? == 1 && r.bits(8)? == 255 {
            r.bits(32)?; // sar_width, sar_height
        }
        if r.bits(1)? == 1 {
            r.bits(1)?; // overscan_appropriate_flag
        }
        if r.bits(1)? == 1 {
            r.bits(4)?; // video_format, video_full_range_flag
            if r.bits(1)? == 1 {
                r.bits(24)?; // colour_primaries, transfer, matrix
            }
        }
        if r.bits(1)? == 1 {
            r.ue()?;
            r.ue()?; // chroma_sample_loc_type_top/bottom_field
        }
        if r.bits(1)? == 1 {
            r.bits(32)?;
            r.bits(32)?;
            r.bits(1)?; // num_units_in_tick, time_scale, fixed_frame_rate_flag
        }
        let nal_hrd = r.bits(1)? == 1;
        if nal_hrd {
            skip_hrd(&mut r)?;
        }
        let vcl_hrd = r.bits(1)? == 1;
        if vcl_hrd {
            skip_hrd(&mut r)?;
        }
        if nal_hrd || vcl_hrd {
            r.bits(1)?; // low_delay_hrd_flag
        }
        r.bits(1)?; // pic_struct_present_flag
        if r.bits(1)? == 1 {
            return None; // bitstream_restriction: the stream says already
        }
        w.copy(&rbsp, r.pos - 1);
    }
    w.bit(1); // bitstream_restriction_flag
    w.bit(1); // motion_vectors_over_pic_boundaries_flag
    w.ue(2); // max_bytes_per_pic_denom
    w.ue(1); // max_bits_per_mb_denom
    w.ue(16); // log2_max_mv_length_horizontal
    w.ue(16); // log2_max_mv_length_vertical
    w.ue(0); // max_num_reorder_frames
    w.ue(max_num_ref_frames.max(1)); // max_dec_frame_buffering
    w.bit(1); // rbsp_stop_one_bit
    while !w.len.is_multiple_of(8) {
        w.bit(0);
    }
    let mut sps = vec![nal[0]];
    escape(&w.bytes, &mut sps);
    Some(sps)
}

fn skip_scaling_list(r: &mut BitReader<'_>, size: usize) -> Option<()> {
    let (mut last, mut next) = (8i64, 8i64);
    for _ in 0..size {
        if next != 0 {
            next = (last + r.se()? + 256).rem_euclid(256);
        }
        if next != 0 {
            last = next;
        }
    }
    Some(())
}

fn skip_hrd(r: &mut BitReader<'_>) -> Option<()> {
    let cpb_cnt = r.ue()? + 1;
    r.bits(8)?; // bit_rate_scale, cpb_size_scale
    for _ in 0..cpb_cnt {
        r.ue()?;
        r.ue()?;
        r.bits(1)?; // bit_rate_value_minus1, cpb_size_value_minus1, cbr_flag
    }
    r.bits(20)?; // four delay and offset lengths
    Some(())
}

/// A NAL unit's payload with its emulation prevention bytes taken out.
fn unescape(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len());
    let mut zeros = 0;
    for &b in payload {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        out.push(b);
    }
    out
}

/// `rbsp` with emulation prevention bytes put in, onto `out`.
fn escape(rbsp: &[u8], out: &mut Vec<u8>) {
    let mut zeros = 0;
    for &b in rbsp {
        if zeros >= 2 && b <= 3 {
            out.push(3);
            zeros = 0;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        out.push(b);
    }
}

struct BitReader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> BitReader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        BitReader { bytes, pos: 0 }
    }

    fn bits(&mut self, n: u32) -> Option<u64> {
        let mut v = 0u64;
        for _ in 0..n {
            let byte = *self.bytes.get(self.pos / 8)?;
            v = (v << 1) | u64::from((byte >> (7 - self.pos % 8)) & 1);
            self.pos += 1;
        }
        Some(v)
    }

    fn ue(&mut self) -> Option<u64> {
        let mut zeros = 0;
        while self.bits(1)? == 0 {
            zeros += 1;
            if zeros > 32 {
                return None;
            }
        }
        Some((1u64 << zeros) - 1 + self.bits(zeros)?)
    }

    fn se(&mut self) -> Option<i64> {
        let k = self.ue()? as i64;
        Some(if k % 2 == 1 { (k + 1) / 2 } else { -(k / 2) })
    }
}

#[derive(Default)]
struct BitWriter {
    bytes: Vec<u8>,
    len: usize,
}

impl BitWriter {
    fn bit(&mut self, b: u8) {
        if self.len.is_multiple_of(8) {
            self.bytes.push(0);
        }
        if b != 0 {
            *self.bytes.last_mut().unwrap() |= 0x80 >> (self.len % 8);
        }
        self.len += 1;
    }

    /// The first `bits` bits of `from`.
    fn copy(&mut self, from: &[u8], bits: usize) {
        for i in 0..bits {
            self.bit((from[i / 8] >> (7 - i % 8)) & 1);
        }
    }

    fn ue(&mut self, v: u64) {
        let v = v + 1;
        let n = 64 - v.leading_zeros();
        for _ in 1..n {
            self.bit(0);
        }
        for i in (0..n).rev() {
            self.bit(((v >> i) & 1) as u8);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SC: [u8; 4] = [0, 0, 0, 1];

    fn annex_b(nals: &[&[u8]]) -> Vec<u8> {
        nals.iter().flat_map(|n| SC.iter().chain(n.iter()).copied()).collect()
    }

    #[test]
    fn an_h264_key_frame_is_one_with_its_parameter_sets() {
        // SPS (0x67), PPS (0x68), IDR slice (0x65): what TigerVNC's and
        // Windows' encoders send as a key frame.
        let key = annex_b(&[&[0x67, 0x64, 0x00, 0x28], &[0x68, 0xee, 0x3c], &[0x65, 0x88, 0x84, 0x00]]);
        assert!(starts_stream(Codec::H264, &key));
        // An IDR without the parameter sets, and a P slice (0x41) with them.
        assert!(!starts_stream(Codec::H264, &annex_b(&[&[0x65, 0x88, 0x84]])));
        let p = annex_b(&[&[0x67, 0x64, 0x00], &[0x68, 0xee], &[0x41, 0x9a, 0x00]]);
        assert!(!starts_stream(Codec::H264, &p));
        // Three-byte start codes count the same.
        let short: Vec<u8> = [&[0, 0, 1, 0x67, 0x64][..], &[0, 0, 1, 0x65, 0x88]].concat();
        assert!(starts_stream(Codec::H264, &short));
        assert!(!starts_stream(Codec::H264, &[]));
    }

    #[test]
    fn an_h265_key_frame_is_one_with_its_parameter_sets() {
        // VPS (32), SPS (33), PPS (34), IDR_W_RADL (19); the type is the six
        // bits after the forbidden bit.
        let key = annex_b(&[&[0x40, 0x01], &[0x42, 0x01], &[0x44, 0x01], &[0x26, 0x01, 0xaf]]);
        assert!(starts_stream(Codec::H265, &key));
        // TRAIL_R (1) with the parameter sets is not one.
        let trail = annex_b(&[&[0x40, 0x01], &[0x42, 0x01], &[0x44, 0x01], &[0x02, 0x01, 0xd0]]);
        assert!(!starts_stream(Codec::H265, &trail));
    }

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    }

    /// The fields of an SPS's `bitstream_restriction` this writes, read back
    /// out of the NAL unit: (max_num_reorder_frames, max_dec_frame_buffering).
    fn restriction(nal: &[u8]) -> Option<(u64, u64)> {
        // Rewriting it again finds the flag set and stops there, so the
        // fields are read by hand from the end: the last seven Exp-Golomb
        // codes and two flags before the stop bit are what was written.
        let rbsp = unescape(&nal[1..]);
        let total = rbsp.len() * 8 - rbsp.last()?.trailing_zeros() as usize - 1;
        // Try every start position until one reads exactly up to the stop bit.
        (0..total).find_map(|start| {
            let mut r = BitReader { bytes: &rbsp, pos: start };
            let fields = (r.bits(1)?, r.bits(1)?, r.ue()?, r.ue()?, r.ue()?, r.ue()?, r.ue()?, r.ue()?);
            (r.pos == total && fields.0 == 1 && fields.1 == 1 && fields.2 == 2 && fields.3 == 1)
                .then_some((fields.6, fields.7))
        })
    }

    #[test]
    fn an_h264_sps_without_a_vui_is_given_one_that_says_it_does_not_reorder() {
        // VideoToolbox's, 2248x2328 High 5.1, POC type 0, one reference
        // frame, and no VUI: what macrdp sends.
        let sps = hex("27640033ac5680234049796540");
        let frame = annex_b(&[&sps, &[0x28, 0xee, 0x3c, 0xb0], &[0x25, 0x88, 0x84]]);
        let out = h264_without_reordering(&frame).expect("rewritten");
        let ranges = annex_b_nal_ranges(&out);
        assert_eq!(ranges.len(), 3);
        let new_sps = &out[ranges[0].0..ranges[0].1];
        assert_eq!(restriction(new_sps), Some((0, 1)));
        // Everything before the VUI flag is the same bits, and the NAL units
        // after it are untouched.
        assert_eq!(new_sps[..12], sps[..12]);
        assert_eq!(&out[ranges[1].0..], &frame[frame.len() - 11..]);
        // Already restricted, so a second pass leaves it.
        assert!(h264_without_reordering(&out).is_none());
    }

    #[test]
    fn an_h264_vui_without_a_restriction_keeps_what_it_says_and_gains_one() {
        // The same SPS with a video signal type and timing info added by
        // ffmpeg's h264_metadata, which also has an emulation prevention
        // byte in it.
        let sps = hex("27640033ac568023404979659b808080a000000300200000078080");
        let out = h264_without_reordering(&annex_b(&[&sps])).expect("rewritten");
        let new_sps = &out[4..];
        assert_eq!(restriction(new_sps), Some((0, 1)));
        let (old, new) = (unescape(&sps[1..]), unescape(&new_sps[1..]));
        // 199 bits up to the restriction flag, as trace_headers counts them
        // (from the NAL header's 8).
        let keep = 199 - 8;
        let bits = |b: &[u8]| (0..keep).map(|i| (b[i / 8] >> (7 - i % 8)) & 1).collect::<Vec<_>>();
        assert_eq!(bits(&old), bits(&new));
        assert!(!new_sps.windows(3).any(|w| w[0] == 0 && w[1] == 0 && w[2] <= 2));
    }

    #[test]
    fn an_h264_frame_without_an_sps_or_with_a_restricted_one_is_left_alone() {
        assert!(h264_without_reordering(&annex_b(&[&[0x21, 0x9a, 0x00]])).is_none());
        assert!(h264_without_reordering(&[]).is_none());
        // x264's zerolatency SPS, which has bitstream_restriction already.
        let x264 = hex("6764001facb200a00b7602d40808050000030001000003003c8f183248");
        assert!(h264_without_reordering(&annex_b(&[&x264])).is_none());
        // Truncated: read as far as it goes, and left alone.
        assert!(h264_without_reordering(&annex_b(&[&[0x67, 0x64, 0x00]])).is_none());
    }

    #[test]
    fn vp8_and_vp9_say_so_in_their_first_bytes() {
        let vp8_key = [0x50, 0x42, 0x00, 0x9d, 0x01, 0x2a, 0x80, 0x07, 0x38, 0x04];
        assert!(starts_stream(Codec::Vp8, &vp8_key));
        let vp8_inter = [0x51, 0x42, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
        assert!(!starts_stream(Codec::Vp8, &vp8_inter));
        // Profile 0: 10 0 0 0 (show_existing) 0 (key) ... and 1 for inter.
        assert!(starts_stream(Codec::Vp9, &[0x82, 0x49, 0x83]));
        assert!(!starts_stream(Codec::Vp9, &[0x86, 0x00]));
        // Profile 1 (low bit set) key, and profile 3's reserved bit.
        assert!(starts_stream(Codec::Vp9, &[0xa2, 0x49]));
        assert!(starts_stream(Codec::Vp9, &[0xb0, 0x49]));
        assert!(!starts_stream(Codec::Vp9, &[0xb2, 0x49]));
        // show_existing_frame.
        assert!(!starts_stream(Codec::Vp9, &[0x88]));
        assert!(!starts_stream(Codec::Av1, &[0x12, 0x00, 0x0a]));
    }
}
