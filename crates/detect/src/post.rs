//! Model output -> detections: YOLOX grid decode, class-wise NMS, COCO -> [`Label`].
//!
//! The exported YOLOX ONNX files output one row per grid cell over strides 8, 16 and 32
//! (`[1, N, 85]` = cx, cy, w, h, objectness, 80 class probabilities) with the grid offsets and
//! `exp` of the size *not* applied, so [`decode`] does that.

use crate::{DetectError, Detection, Label};

/// Strides of the three YOLOX heads, in output order.
const STRIDES: [u32; 3] = [8, 16, 32];
/// Values per output row: 4 box + 1 objectness + 80 classes.
pub const ROW: usize = 85;
/// IoU above which a same-class box is a duplicate.
const NMS_IOU: f32 = 0.45;

/// A decoded box before class mapping, in canvas (model input) pixels divided by the scale,
/// i.e. frame pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Candidate {
    pub class: usize,
    pub score: f32,
    pub bbox: [f32; 4],
}

/// Number of output rows a model with input `size` produces.
pub fn rows(size: u32) -> usize {
    STRIDES
        .iter()
        .map(|s| ((size / s) * (size / s)) as usize)
        .sum()
}

/// Decodes raw YOLOX output for a `size` x `size` input letterboxed with `scale`, keeping
/// scores >= `threshold`, then removes same-class duplicates. Best score first.
///
/// # Errors
/// [`DetectError::BadOutput`] if `raw` isn't exactly `rows(size) * 85` values.
pub fn decode(
    raw: &[f32],
    size: u32,
    scale: f32,
    threshold: f32,
) -> Result<Vec<Candidate>, DetectError> {
    if raw.len() != rows(size) * ROW {
        return Err(DetectError::BadOutput(format!(
            "{} values, expected {} for input {size}",
            raw.len(),
            rows(size) * ROW
        )));
    }
    let mut found = Vec::new();
    let (cells, _) = raw.as_chunks::<ROW>();
    let mut rows = cells.iter();
    for stride in STRIDES {
        let grid = size / stride;
        let st = stride as f32;
        for gy in 0..grid {
            for gx in 0..grid {
                let row = rows.next().expect("length checked above");
                let (class, best) = row[5..]
                    .iter()
                    .enumerate()
                    .fold((0, 0.0f32), |a, (c, &p)| if p > a.1 { (c, p) } else { a });
                let score = row[4] * best;
                if score < threshold {
                    continue;
                }
                let cx = (row[0] + gx as f32) * st;
                let cy = (row[1] + gy as f32) * st;
                let (w, h) = (row[2].exp() * st, row[3].exp() * st);
                found.push(Candidate {
                    class,
                    score,
                    bbox: [
                        (cx - w / 2.0) / scale,
                        (cy - h / 2.0) / scale,
                        (cx + w / 2.0) / scale,
                        (cy + h / 2.0) / scale,
                    ],
                });
            }
        }
    }
    Ok(nms(found))
}

/// Greedy class-wise non-maximum suppression, best score first.
pub fn nms(mut boxes: Vec<Candidate>) -> Vec<Candidate> {
    boxes.sort_by(|a, b| b.score.total_cmp(&a.score));
    let mut keep: Vec<Candidate> = Vec::new();
    for b in boxes {
        if !keep
            .iter()
            .any(|k| k.class == b.class && iou(&k.bbox, &b.bbox) > NMS_IOU)
        {
            keep.push(b);
        }
    }
    keep
}

/// Intersection over union of two `[x0, y0, x1, y1]` boxes; 0 for degenerate boxes.
pub fn iou(a: &[f32; 4], b: &[f32; 4]) -> f32 {
    let ix = (a[2].min(b[2]) - a[0].max(b[0])).max(0.0);
    let iy = (a[3].min(b[3]) - a[1].max(b[1])).max(0.0);
    let inter = ix * iy;
    let union = (a[2] - a[0]) * (a[3] - a[1]) + (b[2] - b[0]) * (b[3] - b[1]) - inter;
    if union > 0.0 { inter / union } else { 0.0 }
}

/// The nvrlink label for a COCO class index, or `None` for classes nvrlink ignores.
///
/// Birds, trains, boats and aeroplanes are deliberately not mapped: feeders and fly-pasts would
/// flood Animal, and the recorder's own animal kind doesn't cover birds either.
pub fn coco_label(class: usize) -> Option<Label> {
    match class {
        0 => Some(Label::Person),
        1 | 2 | 3 | 5 | 7 => Some(Label::Vehicle), // bicycle car motorcycle bus truck
        15..=23 => Some(Label::Animal), // cat dog horse sheep cow elephant bear zebra giraffe
        _ => None,
    }
}

/// Maps candidates to labelled [`Detection`]s: drops unmapped classes, clamps boxes to a
/// `width` x `height` frame and drops boxes that end up empty. `scale` is the letterbox scale.
pub fn detections(candidates: &[Candidate], scale: f32, width: u32, height: u32) -> Vec<Detection> {
    let (w, h) = (width as f32, height as f32);
    candidates
        .iter()
        .filter_map(|c| {
            let label = coco_label(c.class)?;
            let b = c.bbox;
            let bbox = [
                b[0].clamp(0.0, w),
                b[1].clamp(0.0, h),
                b[2].clamp(0.0, w),
                b[3].clamp(0.0, h),
            ];
            (bbox[2] > bbox[0] && bbox[3] > bbox[1]).then_some(Detection {
                label,
                class: c.class,
                score: c.score,
                bbox,
                scale,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Input 64: strides 8/16/32 give 64 + 16 + 4 = 84 rows.
    const SIZE: u32 = 64;

    fn blank() -> Vec<f32> {
        let mut raw = vec![0.0; rows(SIZE) * ROW];
        for row in raw.as_chunks_mut::<ROW>().0 {
            row[2] = 0.0; // exp(0) = 1 cell wide
            row[3] = 0.0;
        }
        raw
    }

    fn set(raw: &mut [f32], idx: usize, class: usize, obj: f32, p: f32) {
        raw[idx * ROW + 4] = obj;
        raw[idx * ROW + 5 + class] = p;
    }

    #[test]
    fn rows_for_640_is_8400() {
        assert_eq!(rows(640), 8400);
        assert_eq!(rows(SIZE), 84);
    }

    #[test]
    fn one_strong_cell_per_stride_is_decoded_with_grid_offsets() {
        let mut raw = blank();
        // stride 8: grid 8x8, cell (gx 2, gy 1) = idx 10, centre offset 0.5.
        raw[10 * ROW] = 0.5;
        raw[10 * ROW + 1] = 0.5;
        set(&mut raw, 10, 0, 1.0, 0.9);
        // stride 16: grid 4x4 starts at row 64, cell (3, 3) = 64 + 15.
        set(&mut raw, 79, 2, 1.0, 0.8);
        // stride 32: grid 2x2 starts at row 80, cell (0, 1) = 82.
        set(&mut raw, 82, 16, 1.0, 0.7);
        let out = decode(&raw, SIZE, 2.0, 0.3).unwrap();
        assert_eq!(out.len(), 3);
        assert_eq!((out[0].class, out[1].class, out[2].class), (0, 2, 16));
        // cx = (0.5 + 2) * 8 = 20, cy = (0.5 + 1) * 8 = 12, w = h = 8, scale 2.
        assert_eq!(out[0].bbox, [8.0, 4.0, 12.0, 8.0]);
        assert!((out[0].score - 0.9).abs() < 1e-6);
    }

    #[test]
    fn low_scores_are_dropped_and_wrong_length_is_an_error() {
        let mut raw = blank();
        set(&mut raw, 0, 0, 0.5, 0.5); // 0.25 < 0.3
        assert!(decode(&raw, SIZE, 1.0, 0.3).unwrap().is_empty());
        assert!(matches!(
            decode(&raw[1..], SIZE, 1.0, 0.3),
            Err(DetectError::BadOutput(_))
        ));
    }

    #[test]
    fn nms_removes_overlapping_same_class_duplicates_only() {
        let c = |class, score, x: f32| Candidate {
            class,
            score,
            bbox: [x, 0.0, x + 10.0, 10.0],
        };
        let out = nms(vec![
            c(0, 0.6, 1.0),
            c(0, 0.9, 0.0),
            c(2, 0.5, 0.0),
            c(0, 0.4, 50.0),
        ]);
        let got: Vec<(usize, f32)> = out.iter().map(|d| (d.class, d.score)).collect();
        assert_eq!(got, vec![(0, 0.9), (2, 0.5), (0, 0.4)]);
    }

    #[test]
    fn iou_basics() {
        assert_eq!(iou(&[0.0, 0.0, 10.0, 10.0], &[0.0, 0.0, 10.0, 10.0]), 1.0);
        assert_eq!(iou(&[0.0, 0.0, 10.0, 10.0], &[20.0, 0.0, 30.0, 10.0]), 0.0);
        assert_eq!(iou(&[0.0, 0.0, 0.0, 0.0], &[0.0, 0.0, 0.0, 0.0]), 0.0);
    }

    #[test]
    fn coco_mapping_follows_the_plan() {
        assert_eq!(coco_label(0), Some(Label::Person));
        for c in [1, 2, 3, 5, 7] {
            assert_eq!(coco_label(c), Some(Label::Vehicle), "class {c}");
        }
        for c in 15..=23 {
            assert_eq!(coco_label(c), Some(Label::Animal), "class {c}");
        }
        // bird, train, boat, airplane, keyboard
        for c in [14, 6, 8, 4, 66, 79] {
            assert_eq!(coco_label(c), None, "class {c}");
        }
    }

    #[test]
    fn detections_map_clamp_and_drop() {
        let cands = [
            Candidate {
                class: 0,
                score: 0.9,
                bbox: [-5.0, 2.0, 30.0, 500.0],
            },
            Candidate {
                class: 14,
                score: 0.9,
                bbox: [0.0, 0.0, 5.0, 5.0],
            }, // bird
            Candidate {
                class: 2,
                score: 0.8,
                bbox: [200.0, 0.0, 300.0, 10.0],
            }, // outside
        ];
        let out = detections(&cands, 2.0, 100, 50);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].label, Label::Person);
        assert_eq!(out[0].bbox, [0.0, 2.0, 30.0, 50.0]);
        assert_eq!(out[0].scale, 2.0);
    }
}
