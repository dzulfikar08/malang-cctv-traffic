//! Malang CCTV congestion sampler (Rust port of sampler.py).
//!
//! One round = for each camera in cameras_selected.csv:
//!   GET the live HLS playlist, download the newest finished segment,
//!   decode it in-process (OpenH264, no ffmpeg), and measure
//!   - motion:    mean abs difference between consecutive 160x90 gray frames
//!                (same definition as the old ffmpeg tblend/signalstats filter)
//!   - vehicles:  cars/motorbikes/buses/trucks found by YOLOX-S in one frame
//!   - occupancy: % of the picture (minus OSD bands) covered by those
//!                vehicles' boxes, moving or standing
//!   - seq:       HLS media sequence number of the segment, so a stream that
//!                stopped advancing (stale video) is detected instead of
//!                being recorded as a real sample.
//! Then append CSV rows and POST them to INGEST_URL (Cloudflare Worker).

mod decode;
mod detect;
mod portal;
mod sps;
mod state;
mod timefmt;

use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const CSV_HEADER: &str = "ts,camera_id,name,role,bytes,motion,frames,occupancy,seq,vehicles";

struct Camera {
    id: String,
    name: String,
    role: String,
}

#[derive(serde::Serialize, Clone)]
struct Row {
    ts: String,
    camera_id: String,
    name: String,
    role: String,
    bytes: Option<usize>,
    motion: Option<f64>,
    frames: i64,
    occupancy: Option<f64>,
    seq: Option<u64>,
    vehicles: Option<usize>,
    err: Option<String>,
    source: String,
}

struct Args {
    root: PathBuf,
    out: Option<PathBuf>,
    role: Option<String>,
    live: bool,
    no_ingest: bool,
    file: Vec<PathBuf>,
    dump: Option<PathBuf>,
    source: String,
}

const USAGE: &str = "cctv-sampler [--root DIR] [--out CSV] [-r ROLE] [--live] [--no-ingest]
             [--source NAME] [--dump-frames DIR] [--file SEG.ts ...]

  --root DIR        folder with data/cameras_selected.csv; state/ and data/ are
                    written here (default: current directory)
  --out CSV         CSV to append to (default ROOT/data/samples.csv)
  -r ROLE           only cameras with this role (commute, dest1+2, cafe, ...)
  --live            print a ranking, don't record or ingest
  --no-ingest       record the CSV but don't POST to INGEST_URL
  --source NAME     'source' sent to the worker (default: hostname)
  --dump-frames DIR write each camera's detector frame with boxes as PPM
  --file SEG.ts     offline: print motion/frames for local segment files
Env: INGEST_URL, INGEST_KEY (optional).";

fn parse_args() -> Args {
    let mut a = Args {
        root: PathBuf::from("."),
        out: None,
        role: None,
        live: false,
        no_ingest: false,
        file: vec![],
        dump: None,
        source: hostname(),
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut val = |name: &str| it.next().unwrap_or_else(|| die(&format!("{name} needs a value")));
        match arg.as_str() {
            "--root" => a.root = PathBuf::from(val("--root")),
            "--out" => a.out = Some(PathBuf::from(val("--out"))),
            "-r" | "--role" => a.role = Some(val("--role")),
            "--live" => a.live = true,
            "--no-ingest" => a.no_ingest = true,
            "--source" => a.source = val("--source"),
            "--dump-frames" => a.dump = Some(PathBuf::from(val("--dump-frames"))),
            "--file" => a.file.push(PathBuf::from(val("--file"))),
            "-h" | "--help" => {
                println!("{USAGE}");
                std::process::exit(0)
            }
            other => die(&format!("unknown argument {other}\n{USAGE}")),
        }
    }
    a
}

fn die(msg: &str) -> ! {
    eprintln!("{msg}");
    std::process::exit(2)
}

fn hostname() -> String {
    std::process::Command::new("hostname")
        .arg("-s")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "rust".into())
}

/// Minimal CSV field splitter (handles quoted fields, which camera names may need).
fn split_csv(line: &str) -> Vec<String> {
    let mut out = vec![];
    let mut cur = String::new();
    let mut q = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match (c, q) {
            ('"', true) if chars.peek() == Some(&'"') => {
                cur.push('"');
                chars.next();
            }
            ('"', _) => q = !q,
            (',', false) => out.push(std::mem::take(&mut cur)),
            _ => cur.push(c),
        }
    }
    out.push(cur);
    out
}

fn csv_field(s: &str) -> String {
    if s.contains([',', '"', '\n']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

fn load_cameras(path: &Path) -> Vec<Camera> {
    let f = File::open(path).unwrap_or_else(|e| die(&format!("{}: {e}", path.display())));
    let mut lines = BufReader::new(f).lines().map_while(Result::ok);
    let header = split_csv(lines.next().unwrap_or_default().trim_start_matches('\u{feff}'));
    let col = |n: &str| header.iter().position(|h| h == n).unwrap_or_else(|| die(&format!("cameras csv lacks {n}")));
    let (ci, cn, cr) = (col("stream_id"), col("name"), col("role"));
    lines
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            let f = split_csv(&l);
            Camera { id: f[ci].clone(), name: f[cn].clone(), role: f[cr].clone() }
        })
        .collect()
}

fn log_err(root: &Path, msg: &str) {
    let path = root.join("data/errors.log");
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{} {msg}", timefmt::now_wib());
    }
}

fn r3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

fn sample_camera(
    portal: &portal::Portal,
    det: Option<&detect::Detector>,
    cam: &Camera,
    root: &Path,
    dump: Option<&Path>,
    record_state: bool,
    source: &str,
) -> Row {
    let mut row = Row {
        ts: timefmt::now_wib(),
        camera_id: cam.id.clone(),
        name: cam.name.clone(),
        role: cam.role.clone(),
        bytes: None,
        motion: None,
        frames: -1,
        occupancy: None,
        seq: None,
        vehicles: None,
        err: None,
        source: source.to_string(),
    };
    let res = (|| -> Result<(), String> {
        let (seq, seg) = portal.newest_segment(&cam.id)?;
        row.seq = Some(seq);
        row.bytes = Some(seg.len());
        let mut st = state::CamState::load(root, &cam.id);
        if st.last_seq == Some(seq) || st.last_hash == Some(state::hash(&seg)) {
            return Err(format!("stale: segment {seq} already sampled last round (stream not advancing)"));
        }
        let m = decode::measure(&seg)?;
        row.motion = Some(r3(m.motion));
        row.frames = m.pairs as i64;
        if let (Some(det), Some(rgb)) = (det, &m.rgb) {
            match det.detect(rgb) {
                Ok(d) => {
                    row.vehicles = Some(d.vehicles);
                    row.occupancy = Some(r3(d.coverage));
                    if let Some(dir) = dump {
                        let _ = fs::create_dir_all(dir);
                        let _ = detect::write_ppm(&dir.join(format!("{}.ppm", cam.id)), rgb, &d.boxes);
                    }
                }
                Err(e) => log_err(root, &format!("{} {}: {e}", cam.id, cam.name)),
            }
        }
        if record_state {
            st.set(seq, state::hash(&seg));
            st.save(root, &cam.id).map_err(|e| format!("state save: {e}"))?;
        }
        Ok(())
    })();
    if let Err(e) = res {
        // A stale segment keeps its bytes/seq for diagnosis but no motion.
        if !e.starts_with("stale") {
            row.bytes = None;
        }
        row.motion = None;
        row.occupancy = None;
        row.vehicles = None;
        row.frames = -1;
        row.err = Some(e.chars().take(200).collect());
    }
    row
}

/// YOLOX-S model: $CCTV_MODEL or ROOT/models/yolox_s.onnx. Without it the
/// round still runs (motion only) and logs why.
fn load_detector(root: &Path) -> Option<detect::Detector> {
    let p = std::env::var_os("CCTV_MODEL").map(PathBuf::from).unwrap_or_else(|| root.join("models/yolox_s.onnx"));
    match detect::Detector::load(&p) {
        Ok(d) => Some(d),
        Err(e) => {
            eprintln!("vehicle detector off: {e}");
            log_err(root, &format!("vehicle detector off: {e}"));
            None
        }
    }
}

fn opt<T: ToString>(v: &Option<T>) -> String {
    v.as_ref().map(|x| x.to_string()).unwrap_or_default()
}

fn append_csv(path: &Path, rows: &[Row]) -> std::io::Result<()> {
    if let Some(p) = path.parent() {
        fs::create_dir_all(p)?;
    }
    let lock = File::create(path.with_extension("lock"))?;
    lock.lock()?;
    let fresh = !path.exists() || fs::metadata(path)?.len() == 0;
    if !fresh {
        let first = BufReader::new(File::open(path)?).lines().next().transpose()?.unwrap_or_default();
        if first.trim() != CSV_HEADER {
            return Err(std::io::Error::other(format!(
                "{} has header '{}', expected '{CSV_HEADER}' -- use a new --out file",
                path.display(),
                first.trim()
            )));
        }
    }
    let mut f = OpenOptions::new().create(true).append(true).open(path)?;
    let mut buf = String::new();
    if fresh {
        buf.push_str(CSV_HEADER);
        buf.push('\n');
    }
    for r in rows {
        let fields = [
            r.ts.clone(),
            r.camera_id.clone(),
            csv_field(&r.name),
            csv_field(&r.role),
            opt(&r.bytes),
            opt(&r.motion),
            r.frames.to_string(),
            opt(&r.occupancy),
            opt(&r.seq),
            opt(&r.vehicles),
        ];
        buf.push_str(&fields.join(","));
        buf.push('\n');
    }
    f.write_all(buf.as_bytes())
}

fn ingest(rows: &[Row], root: &Path) {
    let (Ok(url), Ok(key)) = (std::env::var("INGEST_URL"), std::env::var("INGEST_KEY")) else {
        return;
    };
    match portal::post_json(&url, &key, &serde_json::json!({ "rows": rows })) {
        Ok(body) => println!("ingested: {}", body.chars().take(200).collect::<String>()),
        Err(e) => {
            eprintln!("ingest failed: {e}");
            log_err(root, &format!("ingest: {e}"));
        }
    }
}

fn show_live(rows: &[Row]) {
    let mut v: Vec<&Row> = rows.iter().filter(|r| r.motion.is_some()).collect();
    if v.is_empty() {
        println!("no live data");
        return;
    }
    v.sort_by(|a, b| a.motion.partial_cmp(&b.motion).unwrap());
    println!("\n{:<46} {:>7} {:>6} {:>4}", "camera", "motion", "occ%", "veh");
    for r in v {
        println!("{:<46} {:>7.2} {:>6} {:>4}", r.name, r.motion.unwrap(), opt(&r.occupancy), opt(&r.vehicles));
    }
}

fn main() {
    let a = parse_args();

    let det = load_detector(&a.root);
    if !a.file.is_empty() {
        for p in &a.file {
            let seg = fs::read(p).unwrap_or_else(|e| die(&format!("{}: {e}", p.display())));
            match decode::measure(&seg) {
                Ok(m) => {
                    let d = det.as_ref().zip(m.rgb.as_ref()).map(|(d, rgb)| d.detect(rgb));
                    let veh = match &d {
                        Some(Ok(d)) => format!(" vehicles={} occ={:.1}", d.vehicles, d.coverage),
                        Some(Err(e)) => format!(" detect ERR {e}"),
                        None => String::new(),
                    };
                    println!("{} motion={:.3} frames={}{veh}", p.display(), m.motion, m.pairs);
                    if let (Some(dir), Some(Ok(d)), Some(rgb)) = (&a.dump, &d, &m.rgb) {
                        let _ = fs::create_dir_all(dir);
                        let stem = p.file_stem().unwrap_or_default().to_string_lossy();
                        let _ = detect::write_ppm(&dir.join(format!("{stem}.ppm")), rgb, &d.boxes);
                    }
                }
                Err(e) => println!("{} ERR {e}", p.display()),
            }
        }
        return;
    }

    let root = a.root.clone();
    let mut cams = load_cameras(&root.join("data/cameras_selected.csv"));
    if let Some(r) = &a.role {
        cams.retain(|c| &c.role == r);
    }
    if cams.is_empty() {
        die("no cameras matched");
    }
    let _ = fs::create_dir_all(root.join("data"));

    let portal = portal::Portal::new();
    if let Err(e) = portal.warm_up(3) {
        log_err(&root, &format!("portal down, round skipped: {e}"));
        println!("portal unreachable, round skipped: {e}");
        return;
    }
    let t0 = Instant::now();
    let mut rows = Vec::with_capacity(cams.len());
    for (i, cam) in cams.iter().enumerate() {
        let row = sample_camera(&portal, det.as_ref(), cam, &root, a.dump.as_deref(), !a.live, &a.source);
        match (&row.motion, &row.err) {
            (Some(m), _) => println!(
                "  ok  {:<45} motion={m:6.2} occ={:>6} veh={:>3} seq={} {} B",
                cam.name,
                opt(&row.occupancy),
                opt(&row.vehicles),
                opt(&row.seq),
                opt(&row.bytes)
            ),
            (None, e) => {
                let e = e.clone().unwrap_or_default();
                eprintln!("  ERR {:<45} {e}", cam.name);
                log_err(&root, &format!("{} {}: {e}", cam.id, cam.name));
            }
        }
        rows.push(row);
        if i + 1 < cams.len() {
            std::thread::sleep(Duration::from_millis(500));
        }
    }
    let ok = rows.iter().filter(|r| r.motion.is_some()).count();
    println!("\n{ok}/{} cameras in {:.0}s", rows.len(), t0.elapsed().as_secs_f64());

    if a.live {
        show_live(&rows);
        return;
    }
    let out = a.out.clone().unwrap_or_else(|| root.join("data/samples.csv"));
    match append_csv(&out, &rows) {
        Ok(()) => println!("appended -> {}", out.display()),
        Err(e) => {
            eprintln!("csv: {e}");
            log_err(&root, &format!("csv: {e}"));
        }
    }
    if !a.no_ingest {
        ingest(&rows, &root);
    }
}
