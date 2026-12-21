//! Tiny H.264 SPS reader/patcher.
//!
//! - `full_range`: the VUI video_full_range_flag. ffmpeg's `format=gray`
//!   expands limited-range (16..235) luma to 0..255, so motion from
//!   limited-range streams is ×255/219 in the old ffmpeg data; we match that.
//! - `patch_num_ref_frames`: OpenH264 runs out of picture buffers
//!   ("PrefetchPic ERROR") on one camera's Main-profile stream that declares
//!   max_num_ref_frames=1; declaring 4 gives it room. The stream itself only
//!   ever references one frame, so decoding is unchanged otherwise.

/// Remove emulation-prevention bytes (00 00 03 -> 00 00).
fn unescape(b: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(b.len());
    let mut zeros = 0;
    for &x in b {
        if zeros >= 2 && x == 3 {
            zeros = 0;
            continue;
        }
        zeros = if x == 0 { zeros + 1 } else { 0 };
        out.push(x);
    }
    out
}

fn escape(b: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(b.len() + 4);
    let mut zeros = 0;
    for &x in b {
        if zeros >= 2 && x <= 3 {
            out.push(3);
            zeros = 0;
        }
        zeros = if x == 0 { zeros + 1 } else { 0 };
        out.push(x);
    }
    out
}

struct Bits<'a> {
    b: &'a [u8],
    pos: usize,
}

impl Bits<'_> {
    fn bit(&mut self) -> Option<u32> {
        let byte = *self.b.get(self.pos / 8)?;
        let v = (byte >> (7 - self.pos % 8)) & 1;
        self.pos += 1;
        Some(v as u32)
    }
    fn bits(&mut self, n: usize) -> Option<u32> {
        (0..n).try_fold(0u32, |acc, _| Some((acc << 1) | self.bit()?))
    }
    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        Some((1u32 << zeros) - 1 + self.bits(zeros)?)
    }
    fn se(&mut self) -> Option<i32> {
        let k = self.ue()?;
        Some(if k % 2 == 1 { k.div_ceil(2) as i32 } else { -((k / 2) as i32) })
    }
}

struct Parsed {
    /// bit offset (in the unescaped RBSP incl. NAL header) of max_num_ref_frames
    ref_pos: usize,
    ref_end: usize,
    num_ref: u32,
    full_range: Option<bool>,
}

fn parse(rbsp: &[u8]) -> Option<Parsed> {
    let mut r = Bits { b: rbsp, pos: 8 }; // skip NAL header byte
    let profile = r.bits(8)?;
    r.bits(16)?; // constraint flags + level
    r.ue()?; // sps id
    if [100, 110, 122, 244, 44, 83, 86, 118, 128, 138, 139, 134, 135].contains(&profile) {
        let chroma = r.ue()?;
        if chroma == 3 {
            r.bit()?;
        }
        r.ue()?;
        r.ue()?;
        r.bit()?;
        if r.bit()? == 1 {
            for i in 0..if chroma == 3 { 12 } else { 8 } {
                if r.bit()? == 1 {
                    let size = if i < 6 { 16 } else { 64 };
                    let (mut last, mut next) = (8i32, 8i32);
                    for _ in 0..size {
                        if next != 0 {
                            next = (last + r.se()? + 256) % 256;
                        }
                        last = if next == 0 { last } else { next };
                    }
                }
            }
        }
    }
    r.ue()?; // log2_max_frame_num_minus4
    match r.ue()? {
        0 => {
            r.ue()?;
        }
        1 => {
            r.bit()?;
            r.se()?;
            r.se()?;
            for _ in 0..r.ue()? {
                r.se()?;
            }
        }
        _ => {}
    }
    let ref_pos = r.pos;
    let num_ref = r.ue()?;
    let ref_end = r.pos;
    r.bit()?; // gaps
    r.ue()?;
    r.ue()?; // width, height
    if r.bit()? == 0 {
        r.bit()?; // mb_adaptive_frame_field
    }
    r.bit()?; // direct_8x8
    if r.bit()? == 1 {
        for _ in 0..4 {
            r.ue()?;
        }
    }
    let mut full_range = None;
    if r.bit()? == 1 {
        if r.bit()? == 1 && r.bits(8)? == 255 {
            r.bits(32)?; // extended SAR
        }
        if r.bit()? == 1 {
            r.bit()?; // overscan
        }
        if r.bit()? == 1 {
            r.bits(3)?;
            full_range = Some(r.bit()? == 1);
        } else {
            full_range = Some(false);
        }
    }
    Some(Parsed { ref_pos, ref_end, num_ref, full_range })
}

/// NAL with start code stripped, or None.
fn body(nal: &[u8]) -> &[u8] {
    let i = nal.iter().position(|&b| b != 0).unwrap_or(nal.len());
    if i < nal.len() && nal[i] == 1 { &nal[i + 1..] } else { nal }
}

pub fn is_sps(nal: &[u8]) -> bool {
    body(nal).first().is_some_and(|b| b & 0x1f == 7)
}

pub fn full_range(nal: &[u8]) -> Option<bool> {
    parse(&unescape(body(nal)))?.full_range
}

/// Re-encode the SPS with max_num_ref_frames = `want` if it declares fewer.
/// Returns a NAL with a 4-byte start code, or None if no change is needed.
pub fn patch_num_ref_frames(nal: &[u8], want: u32) -> Option<Vec<u8>> {
    let rbsp = unescape(body(nal));
    let p = parse(&rbsp)?;
    if p.num_ref >= want {
        return None;
    }
    // Bit vectors are simplest: prefix bits, new ue(v), suffix bits.
    let total = rbsp.len() * 8;
    let get = |i: usize| (rbsp[i / 8] >> (7 - i % 8)) & 1;
    let mut bits: Vec<u8> = (0..p.ref_pos).map(get).collect();
    let v = want + 1;
    let n = 32 - v.leading_zeros() as usize;
    bits.extend(std::iter::repeat_n(0, n - 1));
    bits.extend((0..n).rev().map(|i| ((v >> i) & 1) as u8));
    // Suffix includes the rbsp stop bit and trailing zero bits; re-align by
    // dropping the old trailing alignment and adding new.
    let mut suffix: Vec<u8> = (p.ref_end..total).map(get).collect();
    while suffix.last() == Some(&0) {
        suffix.pop();
    }
    bits.extend(suffix); // ends with the stop bit '1'
    while bits.len() % 8 != 0 {
        bits.push(0);
    }
    let bytes: Vec<u8> = bits.chunks(8).map(|c| c.iter().fold(0u8, |a, &b| (a << 1) | b)).collect();
    let mut out = vec![0, 0, 0, 1];
    out.extend(escape(&bytes));
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ue_roundtrip_patch() {
        // Baseline SPS from a 1280x720 stream (x264-ish), num_ref_frames=1.
        let sps = [0, 0, 0, 1, 0x67, 0x42, 0xc0, 0x1f, 0xda, 0x01, 0x40, 0x16, 0xe8, 0x40, 0x00, 0x00, 0x03, 0x00, 0x40, 0x00, 0x00, 0x0c, 0x83, 0xc6, 0x0c, 0xa8];
        let before = parse(&unescape(body(&sps))).unwrap();
        let patched = patch_num_ref_frames(&sps, 4).unwrap();
        let after = parse(&unescape(body(&patched))).unwrap();
        assert_eq!(after.num_ref, 4);
        assert_eq!(before.full_range, after.full_range);
    }
}
