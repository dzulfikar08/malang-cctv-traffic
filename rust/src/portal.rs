//! HTTP access to cctv.malangkota.go.id (and the ingest POST).

use std::io::Read;
use std::time::Duration;

const BASE: &str = "https://cctv.malangkota.go.id";
const PAGE: &str = "https://cctv.malangkota.go.id/sebaran-cctv";
pub const UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36";
const MAX_SEGMENT_BYTES: u64 = 1_500_000;

pub struct Portal {
    agent: ureq::Agent,
}

fn agent(global_timeout: u64) -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(10)))
        .timeout_global(Some(Duration::from_secs(global_timeout)))
        .http_status_as_error(false)
        .user_agent(UA)
        .build()
        .into()
}

impl Portal {
    pub fn new() -> Self {
        Portal { agent: agent(25) }
    }

    fn get(&self, url: &str, limit: u64) -> Result<Vec<u8>, String> {
        let resp = self
            .agent
            .get(url)
            .header("Referer", PAGE)
            .header("Accept", "*/*")
            .call()
            .map_err(|e| e.to_string())?;
        let status = resp.status().as_u16();
        if status != 200 {
            return Err(format!("HTTP {status}"));
        }
        let mut buf = Vec::new();
        resp.into_body()
            .into_reader()
            .take(limit)
            .read_to_end(&mut buf)
            .map_err(|e| e.to_string())?;
        Ok(buf)
    }

    /// GET with one retry on network errors / 5xx (the portal is flaky: TLS
    /// handshake timeouts are common). A 404 means the stream is down right now.
    fn get_retry(&self, url: &str, limit: u64) -> Result<Vec<u8>, String> {
        match self.get(url, limit) {
            Err(e) if !e.starts_with("HTTP 4") => {
                std::thread::sleep(Duration::from_secs(3));
                self.get(url, limit).map_err(|e2| format!("{e2} (retry; first: {e})"))
            }
            r => r,
        }
    }

    /// The WAF 403s every path until the session has NANCY_TOKEN cookies.
    pub fn warm_up(&self, tries: u32) -> Result<(), String> {
        let mut err = String::new();
        for i in 0..tries {
            match self.get(PAGE, 4_000_000) {
                Ok(_) => return Ok(()),
                Err(e) => {
                    eprintln!("warm-up {}/{tries} failed: {e}", i + 1);
                    err = e;
                    if i + 1 < tries {
                        std::thread::sleep(Duration::from_secs(15 * (i as u64 + 1)));
                    }
                }
            }
        }
        Err(err)
    }

    /// Newest finished segment: (media sequence number, bytes).
    /// The last playlist entry may still be written, so take the one before it.
    pub fn newest_segment(&self, stream_id: &str) -> Result<(u64, Vec<u8>), String> {
        let pl = self
            .get_retry(&format!("{BASE}/cctv-stream/streams/{stream_id}.m3u8"), 64_000)
            .map_err(|e| format!("playlist: {e}"))?;
        let pl = String::from_utf8_lossy(&pl);
        let (seq, seg) = pick_segment(&pl)?;
        let url = if seg.starts_with("http") { seg } else { format!("{BASE}/cctv-stream/streams/{seg}") };
        let data = self.get_retry(&url, MAX_SEGMENT_BYTES).map_err(|e| format!("segment: {e}"))?;
        if data.len() < 1000 {
            return Err(format!("segment too small ({} B)", data.len()));
        }
        Ok((seq, data))
    }
}

pub fn pick_segment(pl: &str) -> Result<(u64, String), String> {
    let mut media_seq = 0u64;
    let mut segs = vec![];
    for l in pl.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if let Some(v) = l.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            media_seq = v.trim().parse().unwrap_or(0);
        } else if !l.starts_with('#') {
            segs.push(l.to_string());
        }
    }
    if segs.is_empty() {
        return Err("empty playlist".into());
    }
    let idx = if segs.len() >= 2 { segs.len() - 2 } else { 0 };
    Ok((media_seq + idx as u64, segs.swap_remove(idx)))
}

pub fn post_json(url: &str, key: &str, body: &serde_json::Value) -> Result<String, String> {
    let resp = agent(30)
        .post(url)
        .header("content-type", "application/json")
        .header("x-key", key)
        .send(serde_json::to_vec(body).unwrap())
        .map_err(|e| e.to_string())?;
    let status = resp.status().as_u16();
    let text = resp.into_body().read_to_string().unwrap_or_default();
    if status != 200 {
        return Err(format!("HTTP {status}: {}", text.chars().take(200).collect::<String>()));
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    #[test]
    fn picks_second_to_last_with_seq() {
        let pl = "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:942\n#EXTINF:2.0,\na_0942.ts\n#EXTINF:2.0,\na_0943.ts\n#EXTINF:2.0,\na_0944.ts\n";
        assert_eq!(super::pick_segment(pl).unwrap(), (943, "a_0943.ts".to_string()));
    }
}
