# malang-cctv-traffic

Low-cost road-congestion monitoring built on the public CCTV portal of
Kota Malang ([cctv.malangkota.go.id](https://cctv.malangkota.go.id/sebaran-cctv),
published by Diskomininfo Kota Malang).

**The idea:** rush hour repeats, so you don't need AI prediction or a 24/7
server — you need a few weeks of sparse samples. Every 10–15 minutes this repo's
scheduled workflow fetches one 2-second HLS segment per camera and measures
motion energy (mean absolute difference between downscaled consecutive frames
via ffmpeg). Rows go into a Cloudflare D1 database. After a few weeks an
hour × weekday heatmap answers "which hour is safe to go out?".

- `rust/` — the collector (`cctv-sampler`, one ~33 MB binary). It decodes segments
  in-process with OpenH264; ffmpeg is only a fallback for the one camera whose
  stream OpenH264 can't decode. Per camera it records `motion` (same scale as the
  old ffmpeg filter), `vehicles` and `occupancy` (cars, motorbikes, buses and
  trucks found by YOLOX-S in one frame, run with tract; occupancy = % of the frame
  covered by their boxes) and `seq` (HLS sequence number; a stream that stopped
  advancing is recorded as an error row, not as a sample).
  The model is not in the repo: download
  `https://github.com/Megvii-BaseDetection/YOLOX/releases/download/0.1.1rc0/yolox_s.onnx`
  (Apache-2.0, sha256 `c5c2d13e…998063`) to `ROOT/models/yolox_s.onnx` or set
  `CCTV_MODEL`. Without it the collector records motion only.
  `cargo build --release`, then `cctv-sampler --root DIR` (see `--help`).
- `sampler.py` — the previous Python + ffmpeg collector (kept for reference)
- `data/cameras_selected.csv` — the 17 monitored cameras (all public street cameras)
- `.github/workflows/sample.yml` — the scheduled collector
- `.github/workflows/probe.yml` — manual connectivity check

No personal data: no home locations, no secrets in the repo (the ingest key is
a GitHub Secret). The portal is fetched politely — one playlist + one tiny
probe per camera per round.

CSV columns: `ts,camera_id,name,role,bytes,motion,frames,occupancy,seq,vehicles`
(the first seven are the old schema; `frames=-1` marks a failed or stale sample).

Related pieces (not in this repo): a Cloudflare Worker that stores the samples in
D1 and answers "is it jammed now?" / "when should I go?" (phone page, JSON API,
Telegram push), and a launchd job on a Mac mini that runs the collector every
15 minutes from 05:00 to 24:00 WIB. The GitHub Actions workflow is disabled.
