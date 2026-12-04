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

use crate::motion::global_change;
use crate::moving::{Luma, box_changed, box_diff};
use crate::track::{Obs, TrackParams, associate};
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
    /// Boxes are linked across frames; one that moved (or grew or shrank) over the frames
    /// counts. A box seen in one frame only can't be tracked, so it counts if its pixels
    /// changed by [`SOLO_CHANGE`] *beyond* the picture-wide change (so infrared switching and
    /// auto-exposure don't count).
    Track(TrackParams),
}

/// Local luma change, above the picture-wide change, that lets a one-frame box count.
pub const SOLO_CHANGE: f32 = 5.0;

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
    /// [`Movement::Luma`], as in 0.6.0; three for [`Movement::Track`]).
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

    /// The defaults for new installs: per-class rules (see [`class_rules`]) and boxes tracked
    /// across frames instead of the luma test.
    pub fn preset(p: Preset) -> Self {
        let track = match p {
            Preset::Low => TrackParams::LOW,
            Preset::Normal => TrackParams::NORMAL,
            Preset::High => TrackParams::HIGH,
        };
        Self {
            rules: class_rules(p),
            movement: Movement::Track(track),
            ..Self::v060(p)
        }
    }
}

/// Score and minimum height (fraction of the picture) per class at Normal sensitivity, in
/// `Label` order. COCO confuses people most with posts and bins at night, and animals with
/// shadows and cars, so animals need the surest score, while a small car or a far person is
/// still worth a label. Few numbers on purpose: the evaluation can't tune more honestly.
const NORMAL_RULES: [(f32, f32); 3] = [(0.45, 0.040), (0.50, 0.040), (0.55, 0.030)];

/// Low asks for a surer score and a bigger box, High the opposite. Scores never go below
/// what the detector returns ([`crate::MIN_SCORE`]).
fn class_rules(p: Preset) -> [ClassRule; 3] {
    let (shift, size) = match p {
        Preset::Low => (0.12, 1.5),
        Preset::Normal => (0.0, 1.0),
        Preset::High => (-0.12, 0.6),
    };
    NORMAL_RULES.map(|(score, min_size)| ClassRule {
        enabled: true,
        score: (score + shift).max(crate::MIN_SCORE),
        min_size: min_size * size,
    })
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
        let last = i + 1 == frames.len();
        if i + 1 < min_frames(cfg) && !last {
            continue;
        }
        let (found, boxes) = judge(&lumas, &dets, &infos, cfg);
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

/// Frames judged before an early stop is allowed.
fn min_frames(cfg: &CheckConfig) -> usize {
    match cfg.movement {
        Movement::Luma { .. } => 2,
        Movement::Track(_) => 3,
    }
}

/// Judges every box of the frames seen so far.
fn judge(
    lumas: &[Luma],
    dets: &[Vec<Detection>],
    infos: &[FrameInfo],
    cfg: &CheckConfig,
) -> (Vec<(Label, f32)>, Vec<BoxEvidence>) {
    let mut boxes = evidence(dets, infos, cfg);
    match cfg.movement {
        Movement::Luma { change } => judge_luma(lumas, &mut boxes, dets, change),
        Movement::Track(p) => judge_track(lumas, &mut boxes, dets, infos, &p),
    }
    (best_scores(&boxes), boxes)
}

/// One [`BoxEvidence`] per detection, in frame order. Boxes that fail the class rules get
/// their reason; the rest are [`Reason::Kept`] for now and the movement test may demote them.
fn evidence(dets: &[Vec<Detection>], infos: &[FrameInfo], cfg: &CheckConfig) -> Vec<BoxEvidence> {
    let mut boxes = Vec::new();
    for (i, found) in dets.iter().enumerate() {
        let (w, h) = (infos[i].width as f32, infos[i].height as f32);
        for d in found {
            let rule = &cfg.rules[d.label as usize];
            let reason = if !rule.enabled {
                Reason::KindOff
            } else if d.score < rule.score {
                Reason::LowScore
            } else if (d.bbox[3] - d.bbox[1]) / h < rule.min_size {
                Reason::TooSmall
            } else {
                Reason::Kept
            };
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
    boxes
}

/// 0.6.0's test: a box moves if its pixels changed against the next frame (the previous one
/// for the last frame; a lone frame has no neighbour and keeps its boxes).
fn judge_luma(lumas: &[Luma], boxes: &mut [BoxEvidence], dets: &[Vec<Detection>], change: f32) {
    let mut at = 0;
    for (i, found) in dets.iter().enumerate() {
        let other = neighbour(lumas, i);
        for (k, d) in found.iter().enumerate() {
            let b = &mut boxes[at + k];
            if b.reason == Reason::Kept
                && !other.is_none_or(|(o, _)| box_changed(&lumas[i], o, d.bbox, change))
            {
                b.reason = Reason::NotMoving;
            }
        }
        at += found.len();
    }
}

/// The frame to compare frame `i` with: the next, or the previous for the last. `None` for a
/// lone frame. The index is the neighbour's.
fn neighbour<'a, 'l>(lumas: &'a [Luma<'l>], i: usize) -> Option<(&'a Luma<'l>, usize)> {
    let j = if i + 1 < lumas.len() {
        i + 1
    } else {
        i.checked_sub(1)?
    };
    Some((&lumas[j], j))
}

/// The tracker's test: see [`Movement::Track`].
fn judge_track(
    lumas: &[Luma],
    boxes: &mut [BoxEvidence],
    dets: &[Vec<Detection>],
    infos: &[FrameInfo],
    p: &TrackParams,
) {
    // Qualifying boxes per frame, as tracker observations, and where each sits in `boxes`.
    let mut starts = Vec::with_capacity(dets.len());
    let mut at = 0;
    for found in dets {
        starts.push(at);
        at += found.len();
    }
    let mut obs: Vec<Vec<Obs>> = vec![Vec::new(); dets.len()];
    let mut index: Vec<Vec<usize>> = vec![Vec::new(); dets.len()];
    for (f, found) in dets.iter().enumerate() {
        for k in 0..found.len() {
            let b = &boxes[starts[f] + k];
            if b.reason == Reason::Kept {
                obs[f].push(Obs {
                    label: b.label,
                    score: b.score,
                    bbox: b.bbox,
                });
                index[f].push(starts[f] + k);
            }
        }
    }
    let aspect = infos[0].width as f32 / infos[0].height as f32;
    let views: Vec<&[Obs]> = obs.iter().map(Vec::as_slice).collect();
    // The picture-wide change per frame, worked out only for frames that need it.
    let mut global: Vec<Option<Option<f32>>> = vec![None; dets.len()];
    for track in associate(&views, aspect, p) {
        let moving = track.is_moving(p);
        for &(f, k) in &track.members {
            let b = &mut boxes[index[f][k]];
            b.track = Some(track.id);
            b.moved = Some(track.shift);
            let keep = moving
                || (track.members.len() == 1
                    && solo_moved(lumas, &dets[f][index[f][k] - starts[f]], f, &mut global));
            if !keep {
                b.reason = Reason::NotMoving;
            }
        }
    }
}

/// Whether a box seen in one frame only changed locally: the mean luma change inside it
/// against a neighbouring frame, minus the picture-wide change, reaches [`SOLO_CHANGE`].
/// True when it can't tell (different frame sizes).
fn solo_moved(
    lumas: &[Luma],
    d: &Detection,
    frame: usize,
    global: &mut [Option<Option<f32>>],
) -> bool {
    let Some((other, j)) = neighbour(lumas, frame) else {
        return true;
    };
    let wide = *global[frame].get_or_insert_with(|| global_change(&lumas[frame], &lumas[j]));
    match (box_diff(&lumas[frame], other, d.bbox), wide) {
        (Some(inside), Some(wide)) => inside - wide >= SOLO_CHANGE,
        _ => true,
    }
}

/// Best score per kept label, sorted by label.
fn best_scores(boxes: &[BoxEvidence]) -> Vec<(Label, f32)> {
    let mut best: BTreeMap<Label, f32> = BTreeMap::new();
    for b in boxes.iter().filter(|b| b.reason == Reason::Kept) {
        let e = best.entry(b.label).or_insert(0.0);
        *e = e.max(b.score);
    }
    best.into_iter().collect()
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
    fn preset_tracks_with_the_matching_parameters() {
        for (p, track) in [
            (Preset::Low, TrackParams::LOW),
            (Preset::Normal, TrackParams::NORMAL),
            (Preset::High, TrackParams::HIGH),
        ] {
            assert_eq!(CheckConfig::preset(p).movement, Movement::Track(track));
        }
    }

    #[test]
    fn preset_rules_are_monotonic_and_above_the_detector_floor() {
        let rules = |p| CheckConfig::preset(p).rules;
        let (low, normal, high) = (
            rules(Preset::Low),
            rules(Preset::Normal),
            rules(Preset::High),
        );
        for i in 0..3 {
            assert!(low[i].score >= normal[i].score && normal[i].score >= high[i].score);
            assert!(low[i].min_size >= normal[i].min_size);
            assert!(normal[i].min_size >= high[i].min_size);
            assert!(high[i].score >= crate::MIN_SCORE);
            assert!([low[i], normal[i], high[i]].iter().all(|r| r.enabled));
        }
        // Normal: person 0.45 / 4 %, vehicle 0.50 / 4 %, animal 0.55 / 3 %.
        assert_eq!(
            normal.map(|r| (r.score, r.min_size)),
            [(0.45, 0.04), (0.50, 0.04), (0.55, 0.03)]
        );
    }

    fn tracked() -> CheckConfig {
        CheckConfig::preset(Preset::Normal)
    }

    /// A 4x8 box walking right by 3 px per frame (0.375 box heights, over NORMAL's 0.3).
    fn walker(n: usize) -> Vec<Vec<Detection>> {
        (0..n)
            .map(|i| {
                let x = 3.0 * i as f32;
                vec![det(Label::Person, 0.9, [x, 0.0, x + 4.0, 8.0])]
            })
            .collect()
    }

    #[test]
    fn a_static_box_under_a_brightness_step_is_not_moving_but_v060_keeps_it() {
        let ds = vec![det(Label::Vehicle, 0.9, BIG)];
        let p = pics(&[50, 90, 90]);
        let r = run(
            &Fake::new(vec![ds.clone()]),
            &frames(&p),
            &tracked(),
            &never,
        )
        .unwrap();
        assert!(r.found.is_empty(), "{r:?}");
        assert!(reasons(&r).iter().all(|&x| x == Reason::NotMoving));
        assert!(
            r.boxes
                .iter()
                .all(|b| b.track == Some(1) && b.moved == Some(0.0))
        );
        let old = run(&Fake::new(vec![ds]), &frames(&p), &normal(), &never).unwrap();
        assert_eq!(old.found, vec![(Label::Vehicle, 0.9)]);
    }

    #[test]
    fn a_walking_box_is_kept_even_in_a_still_picture() {
        let p = pics(&[50, 50, 50, 50]);
        let r = run(&Fake::new(walker(4)), &frames(&p), &tracked(), &never).unwrap();
        assert_eq!(r.found, vec![(Label::Person, 0.9)]);
        assert!(
            r.boxes
                .iter()
                .all(|b| b.reason == Reason::Kept && b.track == Some(1))
        );
        assert!(r.boxes[1].moved.unwrap() >= 0.3);
    }

    #[test]
    fn the_tracker_stops_early_only_after_three_frames() {
        let p = pics(&[50; 5]);
        let fake = Fake::new(walker(5));
        let r = run(&fake, &frames(&p), &tracked(), &never).unwrap();
        assert!(r.stopped_early);
        assert_eq!((r.frames.len(), fake.calls()), (3, 3));
    }

    #[test]
    fn a_one_frame_box_over_a_global_change_is_not_moving() {
        let lists = vec![vec![], vec![det(Label::Vehicle, 0.9, BIG)], vec![]];
        // The brightness steps between frames 1 and 2, its neighbour: everywhere, inside the
        // box too.
        let p = pics(&[50, 50, 90]);
        let r = run(&Fake::new(lists.clone()), &frames(&p), &tracked(), &never).unwrap();
        assert_eq!(reasons(&r), [Reason::NotMoving]);
        let old = run(&Fake::new(lists), &frames(&p), &normal(), &never).unwrap();
        assert_eq!(reasons(&old), [Reason::Kept], "0.6.0 was fooled");
    }

    #[test]
    fn a_one_frame_box_with_a_local_change_is_kept() {
        let lists = vec![vec![], vec![det(Label::Person, 0.9, BIG)], vec![]];
        let mut p = pics(&[50, 50, 50]);
        // Frame 2 brightens only the box's area (8 x 8 of 16 x 9 pixels).
        for row in 0..8 {
            p[2].0[row * W as usize..row * W as usize + 8].fill(220);
        }
        let r = run(&Fake::new(lists), &frames(&p), &tracked(), &never).unwrap();
        assert_eq!(reasons(&r), [Reason::Kept]);
        assert_eq!(r.found, vec![(Label::Person, 0.9)]);
    }

    #[test]
    fn a_moving_and_a_static_box_are_judged_apart() {
        let lists: Vec<Vec<Detection>> = walker(3)
            .into_iter()
            .map(|mut v| {
                v.push(det(Label::Vehicle, 0.8, [10.0, 0.0, 16.0, 8.0]));
                v
            })
            .collect();
        let p = pics(&[50, 50, 50]);
        let r = run(&Fake::new(lists), &frames(&p), &tracked(), &never).unwrap();
        assert_eq!(r.found, vec![(Label::Person, 0.9)]);
        let vehicle = r.boxes.iter().find(|b| b.label == Label::Vehicle).unwrap();
        assert_eq!(vehicle.reason, Reason::NotMoving);
    }
}
