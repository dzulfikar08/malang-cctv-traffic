//! MPEG-TS demux + H.264 decode (OpenH264, statically linked) + frame metrics.

use openh264::decoder::Decoder;
use openh264::formats::YUVSource;
use crate::sps;

pub const W: usize = 160;
pub const H: usize = 90;

pub struct Measure {
    /// mean |frame[i] - frame[i-1]| over all pixels and pairs, 0..255
    pub motion: f64,
    /// number of frame pairs (= decoded frames - 1), like ffmpeg's tblend count
    pub pairs: usize,
    /// One color frame (detect::FW x FH RGB) for the vehicle detector.
    pub rgb: Option<Vec<u8>>,
}

/// Extract the H.264 elementary stream (Annex B) from an MPEG-TS segment.
pub fn demux_h264(ts: &[u8]) -> Result<Vec<u8>, String> {
    let mut pmt_pid: Option<u16> = None;
    let mut video_pid: Option<u16> = None;
    let mut es = Vec::with_capacity(ts.len());
    let mut in_pes = false;
    for pkt in ts.chunks_exact(188) {
        if pkt[0] != 0x47 {
            return Err("not an MPEG-TS segment (bad sync byte)".into());
        }
        let pusi = pkt[1] & 0x40 != 0;
        let pid = (((pkt[1] & 0x1f) as u16) << 8) | pkt[2] as u16;
        let afc = (pkt[3] >> 4) & 0x3;
        let mut off = 4;
        if afc & 0x2 != 0 {
            off += 1 + pkt[4] as usize;
        }
        if afc & 0x1 == 0 || off >= 188 {
            continue;
        }
        let payload = &pkt[off..];
        if pid == 0 && pusi {
            // PAT: first program's PMT PID
            let p = &payload[1 + payload[0] as usize..];
            if p.len() >= 12 {
                pmt_pid = Some((((p[10] & 0x1f) as u16) << 8) | p[11] as u16);
            }
        } else if Some(pid) == pmt_pid && pusi && video_pid.is_none() {
            let p = &payload[1 + payload[0] as usize..];
            if p.len() < 12 {
                continue;
            }
            let section_len = ((((p[1] & 0x0f) as usize) << 8) | p[2] as usize).min(p.len() - 3);
            let info_len = (((p[10] & 0x0f) as usize) << 8) | p[11] as usize;
            let mut i = 12 + info_len;
            let end = 3 + section_len - 4; // minus CRC
            while i + 5 <= end {
                let stype = p[i];
                let epid = (((p[i + 1] & 0x1f) as u16) << 8) | p[i + 2] as u16;
                let es_len = (((p[i + 3] & 0x0f) as usize) << 8) | p[i + 4] as usize;
                if stype == 0x1b {
                    video_pid = Some(epid);
                    break;
                }
                i += 5 + es_len;
            }
        } else if Some(pid) == video_pid {
            if pusi {
                if payload.len() < 9 || payload[..3] != [0, 0, 1] {
                    in_pes = false;
                    continue;
                }
                let hdr = 9 + payload[8] as usize;
                if hdr <= payload.len() {
                    es.extend_from_slice(&payload[hdr..]);
                }
                in_pes = true;
            } else if in_pes {
                es.extend_from_slice(payload);
            }
        }
    }
    if video_pid.is_none() {
        return Err("no H.264 stream in segment".into());
    }
    Ok(es)
}

/// Box-average the luma plane down to 160x90.
fn downscale(y: &[u8], w: usize, h: usize, stride: usize) -> Vec<u8> {
    let mut out = vec![0u8; W * H];
    for oy in 0..H {
        let (y0, y1) = (oy * h / H, ((oy + 1) * h / H).max(oy * h / H + 1));
        for ox in 0..W {
            let (x0, x1) = (ox * w / W, ((ox + 1) * w / W).max(ox * w / W + 1));
            let mut sum = 0u32;
            for yy in y0..y1 {
                let row = &y[yy * stride..];
                for xx in x0..x1 {
                    sum += row[xx] as u32;
                }
            }
            let n = ((y1 - y0) * (x1 - x0)) as u32;
            out[oy * W + ox] = ((sum + n / 2) / n) as u8;
        }
    }
    out
}

pub fn measure(ts: &[u8]) -> Result<Measure, String> {
    let es = demux_h264(ts)?;
    let mut dec = Decoder::new().map_err(|e| format!("decoder: {e}"))?;
    let mut frames: Vec<Vec<u8>> = Vec::with_capacity(100);
    let mut errors = 0;
    let mut first_err = String::new();
    let mut full_range = None;
    let mut rgb = None;
    let mut push = |yuv: &openh264::decoder::DecodedYUV| {
        let (w, h) = yuv.dimensions();
        let (sy, su, sv) = yuv.strides();
        if frames.len() <= RGB_AT {
            rgb = to_rgb_half(yuv.y(), yuv.u(), yuv.v(), w, h, (sy, su, sv));
        }
        frames.push(downscale(yuv.y(), w, h, sy));
    };
    for nal in openh264::nal_units(&es) {
        let patched;
        let mut nal = nal;
        if sps::is_sps(nal) {
            full_range = full_range.or(sps::full_range(nal));
            if let Some(p) = sps::patch_num_ref_frames(nal, 4) {
                patched = p;
                nal = &patched;
            }
        }
        match dec.decode(nal) {
            Ok(Some(yuv)) => push(&yuv),
            Ok(None) => {}
            Err(e) => {
                if errors == 0 {
                    first_err = e.to_string();
                }
                errors += 1;
            }
        }
    }
    if let Ok(rest) = dec.flush_remaining() {
        rest.iter().for_each(&mut push);
    }
    // A broken decode yields a few frames and many errors; don't record it.
    if frames.len() < 2 || errors > frames.len() {
        let e: String = first_err.chars().take(80).collect();
        let msg = format!("openh264 decoded {} frames, {errors} errors ({e})", frames.len());
        return measure_ffmpeg(ts).map_err(|fe| format!("{msg}; ffmpeg fallback: {fe}"));
    }
    let full = full_range == Some(true);
    let range = if full { 1.0 } else { 255.0 / 219.0 };
    let mut m = metrics(frames, range);
    m.rgb = rgb.map(|mut px| {
        if !full {
            expand_range(&mut px);
        }
        px
    });
    Ok(m)
}

/// Frame index used for detection (about 1 s in at 15 fps, 0.5 s at 30).
const RGB_AT: usize = 14;

/// YUV 4:2:0 at exactly 2x the detector size -> detector-size RGB, sampling
/// luma at even pixels and chroma at its native resolution (BT.601).
/// Returns None for other resolutions.
fn to_rgb_half(y: &[u8], u: &[u8], v: &[u8], w: usize, h: usize, (sy, su, sv): (usize, usize, usize)) -> Option<Vec<u8>> {
    use crate::detect::{FH, FW};
    if w != FW * 2 || h != FH * 2 {
        return None;
    }
    let mut out = vec![0u8; FW * FH * 3];
    for oy in 0..FH {
        for ox in 0..FW {
            let l = y[2 * oy * sy + 2 * ox] as f32;
            let cb = u[oy * su + ox] as f32 - 128.0;
            let cr = v[oy * sv + ox] as f32 - 128.0;
            let p = (oy * FW + ox) * 3;
            out[p] = (l + 1.402 * cr).clamp(0.0, 255.0) as u8;
            out[p + 1] = (l - 0.344 * cb - 0.714 * cr).clamp(0.0, 255.0) as u8;
            out[p + 2] = (l + 1.772 * cb).clamp(0.0, 255.0) as u8;
        }
    }
    Some(out)
}

/// Limited-range (16..235) to full-range RGB, approximately.
fn expand_range(px: &mut [u8]) {
    for c in px {
        *c = ((*c as f32 - 16.0) * (255.0 / 219.0)).clamp(0.0, 255.0) as u8;
    }
}

/// Fallback for the rare stream OpenH264 can't decode (one Main-profile camera
/// exhausts its picture buffer after a few frames): let ffmpeg decode and
/// downscale, then compute the same metrics here. format=gray already does
/// the range expansion, so no extra factor.
fn measure_ffmpeg(ts: &[u8]) -> Result<Measure, String> {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let mut child = Command::new(std::env::var("FFMPEG").unwrap_or_else(|_| "ffmpeg".into()))
        .args(["-hide_banner", "-loglevel", "error", "-i", "pipe:0", "-vf"])
        .arg(format!("scale={W}:{H},format=gray"))
        .args(["-f", "rawvideo", "pipe:1"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("not available ({e})"))?;
    let mut stdin = child.stdin.take().unwrap();
    let input = ts.to_vec();
    let writer = std::thread::spawn(move || stdin.write_all(&input));
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    let _ = writer.join();
    let frames: Vec<Vec<u8>> = out.stdout.chunks_exact(W * H).map(|c| c.to_vec()).collect();
    if frames.len() < 2 {
        return Err(format!("decoded {} frames", frames.len()));
    }
    let mut m = metrics(frames, 1.0);
    m.rgb = ffmpeg_rgb(ts).ok();
    Ok(m)
}

/// One detector-size RGB frame (index RGB_AT) via ffmpeg, for the fallback path.
fn ffmpeg_rgb(ts: &[u8]) -> Result<Vec<u8>, String> {
    use crate::detect::{FH, FW};
    use std::io::Write;
    use std::process::{Command, Stdio};
    let mut child = Command::new(std::env::var("FFMPEG").unwrap_or_else(|_| "ffmpeg".into()))
        .args(["-hide_banner", "-loglevel", "error", "-i", "pipe:0", "-vf"])
        .arg(format!("select=gte(n\\,{RGB_AT}),scale={FW}:{FH}"))
        .args(["-frames:v", "1", "-pix_fmt", "rgb24", "-f", "rawvideo", "pipe:1"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    let mut stdin = child.stdin.take().unwrap();
    let input = ts.to_vec();
    let writer = std::thread::spawn(move || stdin.write_all(&input));
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    let _ = writer.join();
    if out.stdout.len() != FW * FH * 3 {
        return Err(format!("ffmpeg rgb: {} bytes", out.stdout.len()));
    }
    Ok(out.stdout)
}

fn metrics(frames: Vec<Vec<u8>>, range: f64) -> Measure {
    let mut total = 0u64;
    for pair in frames.windows(2) {
        total += pair[0].iter().zip(&pair[1]).map(|(a, b)| a.abs_diff(*b) as u64).sum::<u64>();
    }
    let pairs = frames.len() - 1;
    // ffmpeg's format=gray stretched limited-range luma (16..235) to 0..255;
    // `range` keeps motion on the same scale as the ffmpeg-era data.
    let motion = range * total as f64 / (pairs * W * H) as f64;
    Measure { motion, pairs, rgb: None }
}
