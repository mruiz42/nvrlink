//! One AI check: the frames of a motion event in, a [`CheckReport`] out.
//!
//! This is the single pipeline the app and the evaluation both run, so measured numbers
//! describe what ships. It is pure apart from the [`Engine`] it is given (a fake in tests)
//! and the clock used for per-frame timings.
//!
//! Every box the detector returned is kept in the report with the [`Reason`] it was kept
//! or dropped, so the UI and the log can explain a verdict. [`CheckConfig::v060`] reproduces
//! 0.6.0's rules exactly (the "before" baseline of the evaluation).

use std::collections::BTreeMap;
use std::fmt;
use std::time::Instant;

use crate::moving::{Luma, box_changed};
use crate::{DetectError, Detection, Detector, Image, Label};

/// What a check needs from a detector; a trait so tests run without a model file.
pub trait Engine: Send + Sync {
    /// Square model input side (640).
    fn input(&self) -> u32;
    /// Finds objects in `image`, boxes in its pixels.
    ///
    /// # Errors
    /// Whatever the detector reports, see [`Detector::detect`].
    fn detect(&self, image: &Image) -> Result<Vec<Detection>, DetectError>;
}

impl Engine for Detector {
    fn input(&self) -> u32 {
        self.spec().input
    }

    fn detect(&self, image: &Image) -> Result<Vec<Detection>, DetectError> {
        Detector::detect(self, image)
    }
}

/// How a class of object is judged.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClassRule {
    /// False: boxes of this class are reported as [`Reason::KindOff`].
    pub enabled: bool,
    /// Minimum detection score.
    pub score: f32,
    /// Minimum box height as a fraction of the frame height (0..1). A fraction, so it means
    /// the same on the sub stream, the main stream and a crop.
    pub min_size: f32,
}

/// How "is it moving" is decided.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Movement {
    /// 0.6.0's test: mean absolute luma change inside the box between neighbouring frames
    /// reaches `change` (0..255).
    Luma { change: f32 },
}

/// Region crops at native resolution (used from the crop slice on).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Crops {
    pub enabled: bool,
    pub max_per_frame: usize,
    pub max_region: f32,
}

/// The user's sensitivity setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Preset {
    Low,
    Normal,
    High,
}

/// Everything that decides a check's verdict.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CheckConfig {
    /// Indexed by `Label as usize` (Person 0, Vehicle 1, Animal 2).
    pub rules: [ClassRule; 3],
    pub movement: Movement,
    pub crops: Crops,
    /// Stop once a qualifying moving object is found with enough frames judged (two for
    /// [`Movement::Luma`], as in 0.6.0).
    pub early_stop: bool,
}

/// 0.6.0's picture height the minimum sizes were tuned for: 640 model pixels wide, 16:9.
const V060_HEIGHT: f32 = 360.0;

impl CheckConfig {
    /// 0.6.0's behaviour: one score and one luma threshold for every class, minimum sizes
    /// of 24 / 16 / 10 model pixels (as a fraction of a 640x360 picture, exact for 16:9).
    pub fn v060(p: Preset) -> Self {
        let (score, change, min_px) = match p {
            Preset::Low => (0.60, 8.0, 24.0),
            Preset::Normal => (0.45, 5.0, 16.0),
            Preset::High => (0.30, 3.0, 10.0),
        };
        let rule = ClassRule {
            enabled: true,
            score,
            min_size: min_px / V060_HEIGHT,
        };
        Self {
            rules: [rule; 3],
            movement: Movement::Luma { change },
            crops: Crops {
                enabled: false,
                max_per_frame: 0,
                max_region: 0.0,
            },
            early_stop: true,
        }
    }

    /// The defaults for new installs. Equal to [`CheckConfig::v060`] until the accuracy
    /// slices change them.
    pub fn preset(p: Preset) -> Self {
        Self::v060(p)
    }
}

/// One frame of a check.
pub struct CheckFrame<'a> {
    pub image: Image<'a>,
    /// Milliseconds relative to the trigger; negative = pre-roll.
    pub t_ms: i64,
}

/// What became of one box.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    Kept,
    LowScore,
    TooSmall,
    NotMoving,
    KindOff,
    Duplicate,
}

/// One box the detector returned, with the verdict on it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BoxEvidence {
    /// Index into [`CheckReport::frames`].
    pub frame: usize,
    pub label: Label,
    /// COCO class index.
    pub class: usize,
    pub score: f32,
    /// Normalised `[x0, y0, x1, y1]`, 0..1 of the frame.
    pub bbox: [f32; 4],
    pub from_crop: bool,
    pub track: Option<u32>,
    /// Shift in box heights, when measured.
    pub moved: Option<f32>,
    pub reason: Reason,
}

/// Facts about one judged frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FrameInfo {
    pub t_ms: i64,
    pub width: u32,
    pub height: u32,
    /// Detector time for this frame.
    pub ms: u32,
    /// Crops run on top of the whole-frame pass.
    pub crops: u8,
}

/// The outcome of a check.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CheckReport {
    /// Best score per counted label, sorted by label (same shape as `moving::Verdict`).
    pub found: Vec<(Label, f32)>,
    pub boxes: Vec<BoxEvidence>,
    /// Frames actually judged (an early stop may leave some out).
    pub frames: Vec<FrameInfo>,
    /// The frame whose picture represents the check: most kept boxes, ties to the highest
    /// kept score, none kept: the last judged frame.
    pub best_frame: usize,
    pub stopped_early: bool,
}

/// Why a caller cut a check short.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Interrupt {
    Cancelled,
    Late,
}

/// Why a check produced no report.
#[derive(Debug)]
pub enum CheckError {
    /// Movement can't be told from fewer than two pictures.
    TooFewFrames,
    Interrupted(Interrupt),
    Detect(DetectError),
}

impl fmt::Display for CheckError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooFewFrames => f.write_str("too few frames"),
            Self::Interrupted(Interrupt::Cancelled) => f.write_str("cancelled"),
            Self::Interrupted(Interrupt::Late) => f.write_str("late"),
            Self::Detect(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for CheckError {}

impl From<DetectError> for CheckError {
    fn from(e: DetectError) -> Self {
        Self::Detect(e)
    }
}

/// Runs the detector over `frames` and judges every box against `cfg`.
///
/// After each frame from the second on, all frames so far are judged together (a frame is
/// compared with its next neighbour, or the previous one for the last), and the check stops
/// at once if something qualifies and `cfg.early_stop` is set.
///
/// `interrupt` is polled before every detector pass; a `Some` ends the check.
///
/// # Errors
/// [`CheckError::TooFewFrames`] for fewer than two frames, [`CheckError::Interrupted`] when
/// `interrupt` fires, [`CheckError::Detect`] when the detector or a frame buffer fails.
pub fn run(
    engine: &dyn Engine,
    frames: &[CheckFrame],
    cfg: &CheckConfig,
    interrupt: &dyn Fn() -> Option<Interrupt>,
) -> Result<CheckReport, CheckError> {
    if frames.len() < 2 {
        return Err(CheckError::TooFewFrames);
    }
    let mut lumas: Vec<Luma> = Vec::with_capacity(frames.len());
    let mut dets: Vec<Vec<Detection>> = Vec::with_capacity(frames.len());
    let mut infos: Vec<FrameInfo> = Vec::with_capacity(frames.len());
    for (i, frame) in frames.iter().enumerate() {
        if let Some(why) = interrupt() {
            return Err(CheckError::Interrupted(why));
        }
        let began = Instant::now();
        dets.push(engine.detect(&frame.image)?);
        infos.push(FrameInfo {
            t_ms: frame.t_ms,
            width: frame.image.width(),
            height: frame.image.height(),
            ms: began.elapsed().as_millis().min(u128::from(u32::MAX)) as u32,
            crops: 0,
        });
        lumas.push(frame.image.luma()?);
        if i == 0 {
            continue;
        }
        let (found, boxes) = judge(&lumas, &dets, &infos, cfg);
        let last = i + 1 == frames.len();
        if last || (cfg.early_stop && !found.is_empty()) {
            let best_frame = best_frame(&boxes, infos.len());
            return Ok(CheckReport {
                found,
                boxes,
                frames: infos,
                best_frame,
                stopped_early: !last,
            });
        }
    }
    unreachable!("the loop returns on the last of at least two frames")
}

/// Judges every box of the frames seen so far.
fn judge(
    lumas: &[Luma],
    dets: &[Vec<Detection>],
    infos: &[FrameInfo],
    cfg: &CheckConfig,
) -> (Vec<(Label, f32)>, Vec<BoxEvidence>) {
    let Movement::Luma { change } = cfg.movement;
    let mut best: BTreeMap<Label, f32> = BTreeMap::new();
    let mut boxes = Vec::new();
    for (i, found) in dets.iter().enumerate() {
        let (w, h) = (infos[i].width as f32, infos[i].height as f32);
        // The next frame, or the previous one for the last (a lone frame has no neighbour).
        let other = lumas
            .get(i + 1)
            .or_else(|| i.checked_sub(1).and_then(|j| lumas.get(j)));
        for d in found {
            let rule = &cfg.rules[d.label as usize];
            let size = (d.bbox[3] - d.bbox[1]) / h;
            let reason = if !rule.enabled {
                Reason::KindOff
            } else if d.score < rule.score {
                Reason::LowScore
            } else if size < rule.min_size {
                Reason::TooSmall
            } else if other.is_none_or(|o| box_changed(&lumas[i], o, d.bbox, change)) {
                Reason::Kept
            } else {
                Reason::NotMoving
            };
            if reason == Reason::Kept {
                let e = best.entry(d.label).or_insert(0.0);
                *e = e.max(d.score);
            }
            boxes.push(BoxEvidence {
                frame: i,
                label: d.label,
                class: d.class,
                score: d.score,
                bbox: [d.bbox[0] / w, d.bbox[1] / h, d.bbox[2] / w, d.bbox[3] / h],
                from_crop: false,
                track: None,
                moved: None,
                reason,
            });
        }
    }
    (best.into_iter().collect(), boxes)
}

/// The frame with the most kept boxes (ties: the highest kept score, then the earliest);
/// the last frame when nothing was kept.
fn best_frame(boxes: &[BoxEvidence], frames: usize) -> usize {
    let mut stats = vec![(0usize, 0.0f32); frames];
    for b in boxes.iter().filter(|b| b.reason == Reason::Kept) {
        let s = &mut stats[b.frame];
        s.0 += 1;
        s.1 = s.1.max(b.score);
    }
    let mut best = frames - 1;
    let mut best_stat = (0, 0.0);
    for (i, &(n, score)) in stats.iter().enumerate() {
        if n > best_stat.0 || (n > 0 && n == best_stat.0 && score > best_stat.1) {
            best = i;
            best_stat = (n, score);
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::moving::{FrameDetections, Params, verdict};
    use std::cell::Cell;
    use std::sync::Mutex;

    /// Frames are `W` x `H`, 16:9, so 0.6.0's pixel sizes and fractions agree.
    const W: u32 = 16;
    const H: u32 = 9;

    /// Returns a fixed list of boxes per call, in call order (the last list repeats).
    struct Fake {
        lists: Vec<Vec<Detection>>,
        calls: Mutex<usize>,
    }

    impl Fake {
        fn new(lists: Vec<Vec<Detection>>) -> Self {
            Self {
                lists,
                calls: Mutex::new(0),
            }
        }
        fn calls(&self) -> usize {
            *self.calls.lock().unwrap()
        }
    }

    impl Engine for Fake {
        fn input(&self) -> u32 {
            640
        }
        fn detect(&self, _: &Image) -> Result<Vec<Detection>, DetectError> {
            let mut n = self.calls.lock().unwrap();
            let i = (*n).min(self.lists.len() - 1);
            *n += 1;
            Ok(self.lists[i].clone())
        }
    }

    /// A box in frame pixels; `scale` is the 0.6.0 letterbox scale for this frame.
    fn det(label: Label, score: f32, bbox: [f32; 4]) -> Detection {
        Detection {
            label,
            class: 0,
            score,
            bbox,
            scale: 640.0 / W as f32,
        }
    }

    /// Flat NV12 pictures, one per brightness level (Y and UV buffers).
    fn pics(levels: &[u8]) -> Vec<(Vec<u8>, Vec<u8>)> {
        levels
            .iter()
            .map(|&v| {
                (
                    vec![v; (W * H) as usize],
                    vec![128; (W * H.div_ceil(2)) as usize],
                )
            })
            .collect()
    }

    fn frames(p: &[(Vec<u8>, Vec<u8>)]) -> Vec<CheckFrame<'_>> {
        p.iter()
            .enumerate()
            .map(|(i, (y, uv))| CheckFrame {
                image: Image::Nv12 {
                    width: W,
                    height: H,
                    y,
                    y_stride: W as usize,
                    uv,
                    uv_stride: W as usize,
                },
                t_ms: i as i64 * 1000,
            })
            .collect()
    }

    fn never() -> Option<Interrupt> {
        None
    }

    fn normal() -> CheckConfig {
        CheckConfig::v060(Preset::Normal)
    }

    /// A box 8 rows tall (0.89 of the frame), far above any minimum.
    const BIG: [f32; 4] = [0.0, 0.0, 8.0, 8.0];

    fn reasons(r: &CheckReport) -> Vec<Reason> {
        r.boxes.iter().map(|b| b.reason).collect()
    }

    #[test]
    fn every_reason_is_reported() {
        let mut cfg = normal();
        cfg.rules[Label::Animal as usize].enabled = false;
        cfg.early_stop = false;
        let ds = vec![
            det(Label::Person, 0.9, BIG),                    // moving: Kept
            det(Label::Person, 0.2, BIG),                    // LowScore
            det(Label::Person, 0.9, [0.0, 0.0, 2.0, 0.2]),   // TooSmall (0.02 of height)
            det(Label::Vehicle, 0.9, [8.0, 0.0, 16.0, 8.0]), // moving too, kept
            det(Label::Animal, 0.9, BIG),                    // KindOff
        ];
        // Brightness changes everywhere between the frames, so all boxes move.
        let p = pics(&[10, 200]);
        let r = run(&Fake::new(vec![ds]), &frames(&p), &cfg, &never).unwrap();
        assert_eq!(
            reasons(&r)[..5],
            [
                Reason::Kept,
                Reason::LowScore,
                Reason::TooSmall,
                Reason::Kept,
                Reason::KindOff
            ]
        );
        // Static pictures: the same boxes are NotMoving.
        let p = pics(&[50, 50]);
        let r = run(
            &Fake::new(vec![vec![det(Label::Person, 0.9, BIG)]]),
            &frames(&p),
            &cfg,
            &never,
        )
        .unwrap();
        assert!(reasons(&r).iter().all(|&x| x == Reason::NotMoving));
        assert!(r.found.is_empty());
    }

    #[test]
    fn boxes_are_normalised_and_best_score_per_label_sorted() {
        let ds = vec![
            det(Label::Animal, 0.5, [0.0, 0.0, 8.0, 4.5]),
            det(Label::Person, 0.7, BIG),
            det(Label::Person, 0.9, [8.0, 0.0, 16.0, 8.0]),
        ];
        let p = pics(&[10, 200]);
        let r = run(&Fake::new(vec![ds]), &frames(&p), &normal(), &never).unwrap();
        assert_eq!(r.found, vec![(Label::Person, 0.9), (Label::Animal, 0.5)]);
        assert_eq!(r.boxes[0].bbox, [0.0, 0.0, 0.5, 0.5]);
    }

    #[test]
    fn early_stop_after_the_second_frame_and_off_when_disabled() {
        let ds = vec![det(Label::Person, 0.9, BIG)];
        let p = pics(&[10, 200, 10]);
        let fake = Fake::new(vec![ds]);
        let r = run(&fake, &frames(&p), &normal(), &never).unwrap();
        assert!(r.stopped_early);
        assert_eq!(r.frames.len(), 2);
        assert_eq!(fake.calls(), 2);

        let mut cfg = normal();
        cfg.early_stop = false;
        let fake = Fake::new(vec![vec![det(Label::Person, 0.9, BIG)]]);
        let r = run(&fake, &frames(&p), &cfg, &never).unwrap();
        assert!(!r.stopped_early);
        assert_eq!(r.frames.len(), 3);
        assert_eq!(fake.calls(), 3);
    }

    #[test]
    fn nothing_found_judges_every_frame() {
        let p = pics(&[10, 200, 10]);
        let r = run(&Fake::new(vec![vec![]]), &frames(&p), &normal(), &never).unwrap();
        assert!(r.found.is_empty() && !r.stopped_early);
        assert_eq!((r.frames.len(), r.best_frame), (3, 2), "last frame");
    }

    #[test]
    fn best_frame_has_most_kept_boxes_then_highest_score() {
        let one = vec![det(Label::Person, 0.9, BIG)];
        let two = vec![
            det(Label::Person, 0.5, BIG),
            det(Label::Vehicle, 0.5, [8.0, 0.0, 16.0, 8.0]),
        ];
        let tie = vec![det(Label::Person, 0.95, BIG)];
        let mut cfg = normal();
        cfg.early_stop = false;
        // Frame 0 one box, frame 1 two boxes, frame 2 one box with the top score.
        let p = pics(&[10, 200, 10]);
        let r = run(
            &Fake::new(vec![one.clone(), two, tie.clone()]),
            &frames(&p),
            &cfg,
            &never,
        )
        .unwrap();
        assert_eq!(r.best_frame, 1, "most kept boxes");
        // Ties on count go to the higher score.
        let r = run(
            &Fake::new(vec![one, vec![], tie]),
            &frames(&p),
            &cfg,
            &never,
        )
        .unwrap();
        assert_eq!(r.best_frame, 2);
    }

    #[test]
    fn fewer_than_two_frames_is_an_error() {
        let p = pics(&[10]);
        let e = run(&Fake::new(vec![vec![]]), &frames(&p), &normal(), &never).unwrap_err();
        assert!(matches!(e, CheckError::TooFewFrames));
    }

    #[test]
    fn the_interrupt_is_polled_before_every_pass() {
        let p = pics(&[10, 200]);
        let fake = Fake::new(vec![vec![]]);
        let e = run(&fake, &frames(&p), &normal(), &|| {
            Some(Interrupt::Cancelled)
        })
        .unwrap_err();
        assert!(matches!(e, CheckError::Interrupted(Interrupt::Cancelled)));
        assert_eq!(fake.calls(), 0);

        let polls = Cell::new(0);
        let after_one = || {
            polls.set(polls.get() + 1);
            (polls.get() > 1).then_some(Interrupt::Late)
        };
        let e = run(&fake, &frames(&p), &normal(), &after_one).unwrap_err();
        assert!(matches!(e, CheckError::Interrupted(Interrupt::Late)));
        assert_eq!(fake.calls(), 1);
    }

    /// 0.6.0 equivalence: `v060` over frames gives the same `found` as `moving::verdict` with
    /// the matching `Params`, for varied boxes and brightness changes.
    #[test]
    fn v060_matches_moving_verdict() {
        let boxes_sets: Vec<Vec<Detection>> = vec![
            vec![det(Label::Person, 0.8, [0.0, 0.0, 4.0, 5.0])],
            vec![
                det(Label::Animal, 0.2, BIG),
                det(Label::Vehicle, 0.5, [0.0, 0.0, 16.0, 6.0]),
            ],
            vec![det(Label::Person, 0.9, [0.0, 0.0, 4.0, 0.3])], // 12 px at scale 40: small
            vec![
                det(Label::Animal, 0.5, BIG),
                det(Label::Person, 0.7, BIG),
                det(Label::Person, 0.9, [8.0, 0.0, 16.0, 8.0]),
            ],
        ];
        let levels: [&[u8]; 3] = [&[50, 50, 50], &[50, 70, 70], &[10, 12, 200]];
        for (preset, params) in [
            (Preset::Low, Params::LOW),
            (Preset::Normal, Params::NORMAL),
            (Preset::High, Params::HIGH),
        ] {
            for ds in &boxes_sets {
                for lv in levels {
                    let p = pics(lv);
                    let fr = frames(&p);
                    // 0.6.0 stops once non-empty with >= 2 frames; do the same by hand.
                    let mut expect = Vec::new();
                    for n in 2..=fr.len() {
                        let fd: Vec<FrameDetections> = fr[..n]
                            .iter()
                            .map(|f| FrameDetections {
                                luma: f.image.luma().unwrap(),
                                detections: ds,
                            })
                            .collect();
                        expect = verdict(&fd, &params).found;
                        if !expect.is_empty() {
                            break;
                        }
                    }
                    let got = run(
                        &Fake::new(vec![ds.clone()]),
                        &fr,
                        &CheckConfig::v060(preset),
                        &never,
                    )
                    .unwrap();
                    assert_eq!(got.found, expect, "{preset:?} {ds:?} {lv:?}");
                }
            }
        }
    }

    #[test]
    fn preset_equals_v060_for_now() {
        for p in [Preset::Low, Preset::Normal, Preset::High] {
            assert_eq!(CheckConfig::preset(p), CheckConfig::v060(p));
        }
    }
}
