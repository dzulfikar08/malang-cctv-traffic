//! Vehicle detection on one frame per segment with YOLOX-S (Apache-2.0,
//! Megvii; COCO classes) run by tract (pure Rust ONNX runtime).
//!
//! Model: models/yolox_s.onnx, from
//! https://github.com/Megvii-BaseDetection/YOLOX/releases/download/0.1.1rc0/yolox_s.onnx
//! Input 1x3x640x640 BGR float 0..255, letterboxed top-left, pad 114.
//! Output 1x8400x85 (cx, cy, w, h as grid offsets, objectness, 80 class scores).

use std::path::Path;
use tract_onnx::prelude::*;

pub const IN: usize = 640;
/// Detector input frame: 640x360 RGB (1280x720 halved).
pub const FW: usize = 640;
pub const FH: usize = 360;
const SCORE: f32 = 0.3;
const NMS_IOU: f32 = 0.45;
/// COCO ids: car, motorcycle, bus, truck.
const VEHICLES: [usize; 4] = [2, 3, 5, 7];

type Model = std::sync::Arc<TypedRunnableModel>;

pub struct Detector {
    model: Model,
}

pub struct Detection {
    pub vehicles: usize,
    /// Percent of the frame (minus the OSD bands) covered by vehicle boxes.
    pub coverage: f64,
    pub boxes: Vec<[f32; 4]>,
}

impl Detector {
    pub fn load(path: &Path) -> Result<Self, String> {
        let model = tract_onnx::onnx()
            .model_for_path(path)
            .and_then(|m| m.with_input_fact(0, f32::fact([1, 3, IN, IN]).into()))
            .and_then(|m| m.into_optimized())
            .and_then(|m| m.into_runnable())
            .map_err(|e| format!("model {}: {e}", path.display()))?;
        Ok(Detector { model })
    }

    /// `rgb`: FW x FH x 3 bytes.
    pub fn detect(&self, rgb: &[u8]) -> Result<Detection, String> {
        assert_eq!(rgb.len(), FW * FH * 3);
        let mut input = tract_ndarray::Array4::<f32>::from_elem((1, 3, IN, IN), 114.0);
        for y in 0..FH {
            for x in 0..FW {
                let p = (y * FW + x) * 3;
                // BGR channel order
                input[[0, 0, y, x]] = rgb[p + 2] as f32;
                input[[0, 1, y, x]] = rgb[p + 1] as f32;
                input[[0, 2, y, x]] = rgb[p] as f32;
            }
        }
        let out = self
            .model
            .run(tvec!(Tensor::from(input).into()))
            .map_err(|e| format!("detect: {e}"))?;
        let out = out[0].to_plain_array_view::<f32>().map_err(|e| e.to_string())?;
        let mut cands: Vec<([f32; 4], f32)> = vec![];
        let mut i = 0;
        for stride in [8usize, 16, 32] {
            let g = IN / stride;
            for gy in 0..g {
                for gx in 0..g {
                    let r = |k: usize| out[[0, i, k]];
                    let obj = r(4);
                    if obj > SCORE {
                        let (c, s) = VEHICLES.iter().map(|&c| (c, r(5 + c))).fold((0, 0.0), |a, b| if b.1 > a.1 { b } else { a });
                        let score = obj * s;
                        if c != 0 && score > SCORE {
                            let s = stride as f32;
                            let (cx, cy) = ((r(0) + gx as f32) * s, (r(1) + gy as f32) * s);
                            let (w, h) = (r(2).exp() * s, r(3).exp() * s);
                            cands.push(([cx - w / 2.0, cy - h / 2.0, cx + w / 2.0, cy + h / 2.0], score));
                        }
                    }
                    i += 1;
                }
            }
        }
        let boxes = nms(cands);
        Ok(Detection { vehicles: boxes.len(), coverage: coverage(&boxes), boxes })
    }
}

fn iou(a: &[f32; 4], b: &[f32; 4]) -> f32 {
    let iw = (a[2].min(b[2]) - a[0].max(b[0])).max(0.0);
    let ih = (a[3].min(b[3]) - a[1].max(b[1])).max(0.0);
    let inter = iw * ih;
    let area = |r: &[f32; 4]| (r[2] - r[0]) * (r[3] - r[1]);
    inter / (area(a) + area(b) - inter)
}

fn nms(mut c: Vec<([f32; 4], f32)>) -> Vec<[f32; 4]> {
    c.sort_by(|a, b| b.1.total_cmp(&a.1));
    let mut keep: Vec<[f32; 4]> = vec![];
    for (b, _) in c {
        if keep.iter().all(|k| iou(k, &b) < NMS_IOU) {
            keep.push(b);
        }
    }
    keep
}

/// Union of boxes on a coarse grid, as % of the frame between the OSD bands
/// (top and bottom 10%).
fn coverage(boxes: &[[f32; 4]]) -> f64 {
    const GW: usize = 160;
    const GH: usize = 90;
    let (top, bottom) = (GH / 10, GH - GH / 10);
    let mut grid = [[false; GW]; GH];
    let sx = GW as f32 / FW as f32;
    let sy = GH as f32 / FH as f32;
    for b in boxes {
        let x0 = ((b[0] * sx).floor().max(0.0) as usize).min(GW);
        let x1 = ((b[2] * sx).ceil().max(0.0) as usize).min(GW);
        let y0 = ((b[1] * sy).floor().max(0.0) as usize).min(GH);
        let y1 = ((b[3] * sy).ceil().max(0.0) as usize).min(GH);
        for row in &mut grid[y0..y1] {
            row[x0..x1].iter_mut().for_each(|c| *c = true);
        }
    }
    let covered: usize = grid[top..bottom].iter().map(|r| r.iter().filter(|&&c| c).count()).sum();
    100.0 * covered as f64 / (GW * (bottom - top)) as f64
}

/// Write the frame with boxes drawn (debug, --dump-frames).
pub fn write_ppm(path: &Path, rgb: &[u8], boxes: &[[f32; 4]]) -> std::io::Result<()> {
    let mut px = rgb.to_vec();
    for b in boxes {
        let (x0, y0) = (b[0].max(0.0) as usize, b[1].max(0.0) as usize);
        let (x1, y1) = ((b[2] as usize).min(FW - 1), (b[3] as usize).min(FH - 1));
        let mut put = |x: usize, y: usize| {
            let p = (y * FW + x) * 3;
            px[p..p + 3].copy_from_slice(&[255, 0, 0]);
        };
        for x in x0..=x1 {
            put(x, y0.min(FH - 1));
            put(x, y1);
        }
        for y in y0.min(FH - 1)..=y1 {
            put(x0.min(FW - 1), y);
            put(x1, y);
        }
    }
    let mut v = format!("P6\n{FW} {FH}\n255\n").into_bytes();
    v.extend_from_slice(&px);
    std::fs::write(path, v)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn coverage_counts_union_once() {
        let b = [0.0, 36.0, 320.0, 180.0];
        let c = coverage(&[b, b]);
        assert!((c - coverage(&[b])).abs() < 1e-9);
        assert!(c > 20.0 && c < 40.0, "{c}");
    }
}
