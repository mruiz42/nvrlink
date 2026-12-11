//! Moving-object filter and per-event verdict.
//!
//! A parked car or a statue would otherwise label every wind-triggered motion event. Over the
//! few frames captured for an event, a detection only counts if the pixels inside its box
//! changed between neighbouring frames (mean absolute luma difference).

use std::borrow::Cow;
use std::collections::BTreeMap;

use crate::{Detection, Label};

/// A brightness plane (0..255), possibly with row padding.
#[derive(Debug, Clone)]
pub struct Luma<'a> {
    width: u32,
    height: u32,
    stride: usize,
    data: Cow<'a, [u8]>,
}

impl<'a> Luma<'a> {
    /// `data` must hold `height` rows of `stride >= width` bytes (the last row may be short).
    pub fn new(width: u32, height: u32, stride: usize, data: Cow<'a, [u8]>) -> Self {
        debug_assert!(stride >= width as usize);
        debug_assert!(height == 0 || data.len() >= (height as usize - 1) * stride + width as usize);
        Self {
            width,
            height,
            stride,
            data,
        }
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    /// Row `y` (`width` bytes).
    ///
    /// # Panics
    /// If `y >= height`.
    pub fn row(&self, y: u32) -> &[u8] {
        let start = y as usize * self.stride;
        &self.data[start..start + self.width as usize]
    }
}

/// Sensitivity-dependent limits. The presets are the plan's D8 table; tune them after the live
/// check.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Params {
    /// Minimum detection score.
    pub score: f32,
    /// Minimum mean absolute luma change (0..255) inside the box for it to count as moving.
    pub luma_change: f32,
    /// Minimum box height at model-input scale, in pixels.
    pub min_height: f32,
}

impl Params {
    pub const LOW: Self = Self {
        score: 0.60,
        luma_change: 8.0,
        min_height: 24.0,
    };
    pub const NORMAL: Self = Self {
        score: 0.45,
        luma_change: 5.0,
        min_height: 16.0,
    };
    pub const HIGH: Self = Self {
        score: 0.30,
        luma_change: 3.0,
        min_height: 10.0,
    };
}

/// Mean absolute luma difference between two frames inside `bbox` (`[x0, y0, x1, y1]`, frame
/// pixels), or `None` when it can't be measured: the frames have different sizes, or the box
/// covers no pixels.
pub fn box_diff(a: &Luma, b: &Luma, bbox: [f32; 4]) -> Option<f32> {
    if a.width != b.width || a.height != b.height {
        return None;
    }
    let x0 = bbox[0].floor().clamp(0.0, a.width as f32) as usize;
    let x1 = bbox[2].ceil().clamp(0.0, a.width as f32) as usize;
    let y0 = bbox[1].floor().clamp(0.0, a.height as f32) as u32;
    let y1 = bbox[3].ceil().clamp(0.0, a.height as f32) as u32;
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    let diff: u64 = (y0..y1)
        .map(|y| {
            let (ra, rb) = (&a.row(y)[x0..x1], &b.row(y)[x0..x1]);
            ra.iter()
                .zip(rb)
                .map(|(p, q)| u64::from(p.abs_diff(*q)))
                .sum::<u64>()
        })
        .sum();
    let pixels = ((x1 - x0) as u64) * u64::from(y1 - y0);
    Some(diff as f32 / pixels as f32)
}

/// Whether the pixels inside `bbox` (`[x0, y0, x1, y1]`, frame pixels) differ between two
/// frames by at least `threshold` (mean absolute luma difference).
///
/// Returns `true` when it can't tell, so a doubtful event is kept rather than silently
/// dropped: when the frames have different sizes, or the box covers no pixels.
pub fn box_changed(a: &Luma, b: &Luma, bbox: [f32; 4], threshold: f32) -> bool {
    box_diff(a, b, bbox).is_none_or(|d| d >= threshold)
}

/// One captured frame with what the detector found in it.
#[derive(Debug, Clone)]
pub struct FrameDetections<'a> {
    pub luma: Luma<'a>,
    pub detections: &'a [Detection],
}

/// What an event turned out to contain: the best score per label, sorted by label.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Verdict {
    pub found: Vec<(Label, f32)>,
}

impl Verdict {
    /// True if nothing qualified (the event stays plain Motion).
    pub fn is_empty(&self) -> bool {
        self.found.is_empty()
    }
}

/// Combines the frames captured so far for one event into a verdict.
///
/// A detection counts when its score and box height reach `params` and either only one frame
/// exists (nothing to compare, so it is kept) or its box changed against a neighbouring frame
/// (the next one, or the previous one for the last frame). Call it after each frame and stop
/// capturing as soon as it is non-empty with at least two frames (the early stop).
pub fn verdict(frames: &[FrameDetections], params: &Params) -> Verdict {
    let mut best: BTreeMap<Label, f32> = BTreeMap::new();
    for (i, frame) in frames.iter().enumerate() {
        let other = frames
            .get(i + 1)
            .or_else(|| i.checked_sub(1).and_then(|j| frames.get(j)));
        for d in frame.detections {
            let big_enough = (d.bbox[3] - d.bbox[1]) * d.scale >= params.min_height;
            if d.score < params.score || !big_enough {
                continue;
            }
            let moving =
                other.is_none_or(|o| box_changed(&frame.luma, &o.luma, d.bbox, params.luma_change));
            if moving {
                let e = best.entry(d.label).or_insert(0.0);
                *e = e.max(d.score);
            }
        }
    }
    Verdict {
        found: best.into_iter().collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flat(v: u8) -> Luma<'static> {
        Luma::new(8, 8, 8, Cow::Owned(vec![v; 64]))
    }

    /// Left half `l`, right half `r`.
    fn split(l: u8, r: u8) -> Luma<'static> {
        let data = (0..64).map(|i| if i % 8 < 4 { l } else { r }).collect();
        Luma::new(8, 8, 8, Cow::Owned(data))
    }

    fn det(label: Label, score: f32, bbox: [f32; 4]) -> Detection {
        Detection {
            label,
            class: 0,
            score,
            bbox,
            scale: 1.0,
        }
    }

    #[test]
    fn identical_frames_are_static_and_changed_ones_are_not() {
        let whole = [0.0, 0.0, 8.0, 8.0];
        assert!(!box_changed(&flat(50), &flat(50), whole, 3.0));
        assert!(box_changed(&flat(50), &flat(60), whole, 3.0));
        // Only the left half changes: mean over the whole frame is 5, over the right half 0.
        assert!(box_changed(&split(0, 0), &split(10, 0), whole, 5.0));
        assert!(!box_changed(
            &split(0, 0),
            &split(10, 0),
            [4.0, 0.0, 8.0, 8.0],
            1.0
        ));
    }

    #[test]
    fn doubtful_comparisons_count_as_changed() {
        let small = Luma::new(4, 4, 4, Cow::Owned(vec![0; 16]));
        assert!(box_changed(&flat(0), &small, [0.0, 0.0, 4.0, 4.0], 3.0));
        assert!(box_changed(&flat(0), &flat(0), [3.0, 3.0, 3.0, 5.0], 3.0));
    }

    #[test]
    fn single_frame_keeps_detections_that_pass_score_and_size() {
        let ds = [
            det(Label::Person, 0.8, [0.0, 0.0, 4.0, 20.0]),
            det(Label::Animal, 0.2, [0.0, 0.0, 4.0, 20.0]),
        ];
        let v = verdict(
            &[FrameDetections {
                luma: flat(0),
                detections: &ds,
            }],
            &Params::NORMAL,
        );
        assert_eq!(v.found, vec![(Label::Person, 0.8)]);
    }

    #[test]
    fn static_object_is_dropped_and_moving_one_is_kept() {
        let ds = [det(Label::Vehicle, 0.9, [0.0, 0.0, 8.0, 20.0])];
        let frames = |b: u8| {
            vec![
                FrameDetections {
                    luma: flat(50),
                    detections: &ds,
                },
                FrameDetections {
                    luma: flat(b),
                    detections: &ds,
                },
            ]
        };
        assert!(verdict(&frames(50), &Params::NORMAL).is_empty());
        assert_eq!(
            verdict(&frames(70), &Params::NORMAL).found,
            vec![(Label::Vehicle, 0.9)]
        );
    }

    #[test]
    fn small_boxes_are_measured_at_model_input_scale() {
        let mut d = det(Label::Person, 0.9, [0.0, 0.0, 4.0, 10.0]);
        let frame = |d: &Detection| {
            verdict(
                &[FrameDetections {
                    luma: flat(0),
                    detections: std::slice::from_ref(d),
                }],
                &Params::NORMAL,
            )
        };
        assert!(frame(&d).is_empty()); // 10 px < 16
        d.scale = 2.0; // 20 px at input scale
        assert!(!frame(&d).is_empty());
    }

    #[test]
    fn best_score_per_label_is_reported_sorted() {
        let ds = [
            det(Label::Animal, 0.5, [0.0, 0.0, 4.0, 20.0]),
            det(Label::Person, 0.7, [0.0, 0.0, 4.0, 20.0]),
            det(Label::Person, 0.9, [4.0, 0.0, 8.0, 20.0]),
        ];
        let v = verdict(
            &[FrameDetections {
                luma: flat(0),
                detections: &ds,
            }],
            &Params::NORMAL,
        );
        assert_eq!(v.found, vec![(Label::Person, 0.9), (Label::Animal, 0.5)]);
    }
}
