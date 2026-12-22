//! Per-camera state between rounds (state/<camera_id>.bin):
//! last segment seq + hash (stale-stream detection) and a ring of the last
//! RING middle frames, whose per-pixel median is the empty-road background.

use crate::decode::{H, W};
use std::fs;
use std::path::{Path, PathBuf};

/// 24 rounds x 15 min = 6 h (sampling 05:00-24:00, so overnight the ring
/// spans the gap). A vehicle has to stand on the same pixel for
/// more than half of that before the median absorbs it into the background.
const RING: usize = 24;
const MIN_HISTORY: usize = 6;
const MAGIC: &[u8; 4] = b"CCS1";
/// Pixel counts as "covered" when it differs this much (0..255) from the
/// background after correcting for an overall brightness change.
const DIFF_THRESHOLD: i16 = 18;
/// OSD overlays (date/time top, camera name bottom) are excluded.
const ROI_TOP: usize = H / 10;
const ROI_BOTTOM: usize = H - H / 10;

pub struct CamState {
    pub last_seq: Option<u64>,
    pub last_hash: Option<u64>,
    frames: Vec<Vec<u8>>, // oldest first
}

/// FNV-1a 64: only used to notice the exact same segment bytes twice.
pub fn hash(b: &[u8]) -> u64 {
    b.iter().fold(0xcbf29ce484222325u64, |h, &x| (h ^ x as u64).wrapping_mul(0x100000001b3))
}

fn path(root: &Path, id: &str) -> PathBuf {
    root.join("state").join(format!("{id}.bin"))
}

impl CamState {
    pub fn load(root: &Path, id: &str) -> Self {
        let empty = CamState { last_seq: None, last_hash: None, frames: vec![] };
        let Ok(b) = fs::read(path(root, id)) else { return empty };
        if b.len() < 21 || &b[..4] != MAGIC {
            return empty;
        }
        let rd = |i: usize| u64::from_le_bytes(b[i..i + 8].try_into().unwrap());
        let n = b[20] as usize;
        let body = &b[21..];
        if body.len() != n * W * H {
            return empty;
        }
        CamState {
            last_seq: Some(rd(4)),
            last_hash: Some(rd(12)),
            frames: body.chunks_exact(W * H).map(|c| c.to_vec()).collect(),
        }
    }

    pub fn push(&mut self, seq: u64, hash: u64, frame: Vec<u8>) {
        self.last_seq = Some(seq);
        self.last_hash = Some(hash);
        self.frames.push(frame);
        if self.frames.len() > RING {
            self.frames.drain(..self.frames.len() - RING);
        }
    }

    pub fn save(&self, root: &Path, id: &str) -> std::io::Result<()> {
        let p = path(root, id);
        fs::create_dir_all(p.parent().unwrap())?;
        let mut b = Vec::with_capacity(21 + self.frames.len() * W * H);
        b.extend_from_slice(MAGIC);
        b.extend_from_slice(&self.last_seq.unwrap_or(0).to_le_bytes());
        b.extend_from_slice(&self.last_hash.unwrap_or(0).to_le_bytes());
        b.push(self.frames.len() as u8);
        for f in &self.frames {
            b.extend_from_slice(f);
        }
        let tmp = p.with_extension("tmp");
        fs::write(&tmp, b)?;
        fs::rename(tmp, p)
    }

    /// Per-pixel median of the stored frames, once there is enough history.
    pub fn background(&self) -> Option<Vec<u8>> {
        if self.frames.len() < MIN_HISTORY {
            return None;
        }
        let mut col = Vec::with_capacity(self.frames.len());
        Some(
            (0..W * H)
                .map(|i| {
                    col.clear();
                    col.extend(self.frames.iter().map(|f| f[i]));
                    col.sort_unstable();
                    col[col.len() / 2]
                })
                .collect(),
        )
    }

    /// % of the picture (OSD bands excluded) covered by something that is not
    /// in the background: vehicles, moving or standing still.
    pub fn occupancy(&self, frame: &[u8]) -> Option<f64> {
        let bg = self.background()?;
        let roi = ROI_TOP * W..ROI_BOTTOM * W;
        // Overall brightness shift (clouds, dusk, auto exposure): the median
        // difference, since most of the picture is still background.
        let mut d: Vec<i16> = roi.clone().map(|i| frame[i] as i16 - bg[i] as i16).collect();
        let mut sorted = d.clone();
        sorted.sort_unstable();
        let shift = sorted[sorted.len() / 2];
        let covered = d.iter_mut().filter(|v| (**v - shift).abs() > DIFF_THRESHOLD).count();
        Some(100.0 * covered as f64 / roi.len() as f64)
    }
}
