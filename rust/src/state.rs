//! Per-camera state between rounds (state/<camera_id>.bin): the last segment's
//! media sequence number and hash, to detect a stream that stopped advancing.
//! Layout: "CCS1", seq u64 LE, hash u64 LE, then a legacy byte (0) -- older
//! files also carried background frames after it; they are ignored.

use std::fs;
use std::path::{Path, PathBuf};

const MAGIC: &[u8; 4] = b"CCS1";

pub struct CamState {
    pub last_seq: Option<u64>,
    pub last_hash: Option<u64>,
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
        match fs::read(path(root, id)) {
            Ok(b) if b.len() >= 20 && &b[..4] == MAGIC => {
                let rd = |i: usize| u64::from_le_bytes(b[i..i + 8].try_into().unwrap());
                CamState { last_seq: Some(rd(4)), last_hash: Some(rd(12)) }
            }
            _ => CamState { last_seq: None, last_hash: None },
        }
    }

    pub fn set(&mut self, seq: u64, hash: u64) {
        self.last_seq = Some(seq);
        self.last_hash = Some(hash);
    }

    pub fn save(&self, root: &Path, id: &str) -> std::io::Result<()> {
        let p = path(root, id);
        fs::create_dir_all(p.parent().unwrap())?;
        let mut b = Vec::with_capacity(21);
        b.extend_from_slice(MAGIC);
        b.extend_from_slice(&self.last_seq.unwrap_or(0).to_le_bytes());
        b.extend_from_slice(&self.last_hash.unwrap_or(0).to_le_bytes());
        b.push(0);
        let tmp = p.with_extension("tmp");
        fs::write(&tmp, b)?;
        fs::rename(tmp, p)
    }
}
