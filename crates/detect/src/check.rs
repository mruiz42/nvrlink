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

use crate::motion::{Grid, RegionParams, global_change, regions};
use crate::moving::{Luma, box_changed, box_diff};
use crate::post::iou;
use crate::track::{Obs, TrackParams, associate};
use crate::{DetectError, Detection, Detector, Image, Label, detect_region};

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

/// Extra detector passes on crops around small moving regions, at the frame's native
/// resolution (see [`run`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Crops {
    pub enabled: bool,
    /// Crops per frame, at most.
    pub max_per_frame: usize,
    /// Only regions shorter than this fraction of the frame height get a crop; bigger things
    /// the whole-frame pass sees anyway.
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

    /// The defaults for new installs: per-class rules (see [`class_rules`]), boxes tracked
    /// across frames instead of the luma test, and crops around small moving regions.
    pub fn preset(p: Preset) -> Self {
        let track = match p {
            Preset::Low => TrackParams::LOW,
            Preset::Normal => TrackParams::NORMAL,
            Preset::High => TrackParams::HIGH,
        };
        Self {
            rules: class_rules(p),
            movement: Movement::Track(track),
            crops: Crops {
                enabled: true,
                max_per_frame: 2,
                max_region: 0.25,
            },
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

/// One detection of a frame: from the whole-frame pass or from a crop.
struct Found {
    det: Detection,
    from_crop: bool,
}

/// A box with the verdict so far, plus its frame-pixel position (the report keeps only the
/// normalised one; the movement tests need exact pixels).
struct Entry {
    ev: BoxEvidence,
    px: [f32; 4],
}

/// Runs the detector over `frames` and judges every box against `cfg`.
///
/// After each frame (from the second, or the third with [`Movement::Track`]) all frames so
/// far are judged together, and the check stops at once if something qualifies and
/// `cfg.early_stop` is set. With `cfg.crops` enabled each frame also gets a few extra passes
/// on crops around its moving regions (see [`plan_crops`]).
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
    let poll = || interrupt().map_or(Ok(()), |why| Err(CheckError::Interrupted(why)));
    let mut lumas: Vec<Luma> = Vec::with_capacity(frames.len());
    let mut grids: Vec<Option<Grid>> = vec![None; frames.len()];
    let mut dets: Vec<Vec<Found>> = Vec::with_capacity(frames.len());
    let mut infos: Vec<FrameInfo> = Vec::with_capacity(frames.len());
    for (i, frame) in frames.iter().enumerate() {
        poll()?;
        let began = Instant::now();
        let mut list: Vec<Found> = engine
            .detect(&frame.image)?
            .into_iter()
            .map(|det| Found {
                det,
                from_crop: false,
            })
            .collect();
        let mut crops = 0u8;
        if cfg.crops.enabled {
            for crop in plan_crops(frames, i, &mut grids, &list, cfg)? {
                poll()?;
                let (fw, fh) = (frame.image.width(), frame.image.height());
                let found = detect_region(engine, &frame.image, crop.rect)?;
                list.extend(
                    found
                        .into_iter()
                        .filter(|d| at_region(d.bbox, &crop, fw, fh))
                        .map(|det| Found {
                            det,
                            from_crop: true,
                        }),
                );
                crops += 1;
            }
        }
        dets.push(list);
        infos.push(FrameInfo {
            t_ms: frame.t_ms,
            width: frame.image.width(),
            height: frame.image.height(),
            ms: began.elapsed().as_millis().min(u128::from(u32::MAX)) as u32,
            crops,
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

/// Smallest crop side worth running (frames shorter than this use their full height): the
/// detector rescales a crop to its 640 input, so a much smaller one only blurs.
const MIN_CROP: u32 = 320;
/// Crop side as a multiple of the moving region's height: enough context for the detector.
const CROP_CONTEXT: f32 = 3.0;
/// Share of a moving region that a qualifying box must cover for the region to count as
/// already explained.
const COVERED: f32 = 0.5;

/// The luma grid of frame `i`, made on first use.
fn grid_of<'g>(
    frames: &[CheckFrame],
    i: usize,
    grids: &'g mut [Option<Grid>],
) -> Result<&'g Grid, DetectError> {
    if grids[i].is_none() {
        let p = RegionParams::DEFAULT;
        grids[i] = Some(Grid::of(&frames[i].image.luma()?, p.cols, p.rows));
    }
    Ok(grids[i].as_ref().expect("filled above"))
}

/// One extra detector pass: the crop and the moving region it was cut for.
struct Crop {
    /// `[x0, y0, x1, y1]` in frame pixels.
    rect: [u32; 4],
    /// The moving region, same units. Only objects at the region count: the rest of the
    /// crop is context the whole-frame pass already judged, and a differently framed crop
    /// per frame gives it different boxes, which the tracker would read as movement.
    region: [f32; 4],
}

/// The crops for frame `i`: small moving regions that no qualifying box of the whole-frame
/// pass explains, at most `crops.max_per_frame`.
///
/// Regions come from differencing the frame with its neighbour (the picture-wide change
/// removed, see [`crate::motion::regions`]). A crop is a square of three times the region's
/// height (at least [`MIN_CROP`], at most the frame's height), centred on it and kept inside
/// the frame, taken from the frame at its native resolution: an object 20 px tall in a sub
/// stream, or 80 px in a main stream, becomes a big one for the detector.
///
/// Something that moved far leaves two regions: where it is in this frame and where it is in
/// the neighbour. Only the first differs from the frame on the other side as well, so those
/// regions get their crops first.
fn plan_crops(
    frames: &[CheckFrame],
    i: usize,
    grids: &mut [Option<Grid>],
    found: &[Found],
    cfg: &CheckConfig,
) -> Result<Vec<Crop>, DetectError> {
    let j = if i + 1 < frames.len() { i + 1 } else { i - 1 };
    let (a, b) = (i.min(j), i.max(j));
    grid_of(frames, a, grids)?;
    grid_of(frames, b, grids)?;
    let pair = [
        grids[a].clone().expect("filled above"),
        grids[b].clone().expect("filled above"),
    ];
    let mut areas = regions(&pair, &RegionParams::DEFAULT);
    if i > 0 && i + 1 < frames.len() {
        let before = grid_of(frames, i - 1, grids)?.clone();
        let other = regions(
            &[before, grid_of(frames, i, grids)?.clone()],
            &RegionParams::DEFAULT,
        );
        let here = |r: &[f32; 4]| {
            other
                .iter()
                .any(|o| r[0] < o[2] && o[0] < r[2] && r[1] < o[3] && o[1] < r[3])
        };
        // Stable: biggest first within each group, as `regions` has them.
        areas.sort_by_key(|r| !here(r));
    }
    let (fw, fh) = (frames[i].image.width(), frames[i].image.height());
    let explained: Vec<[f32; 4]> = found
        .iter()
        .filter(|f| qualifies(&f.det, fh, cfg))
        .map(|f| norm(f.det.bbox, fw, fh))
        .collect();
    let mut out = Vec::new();
    for r in areas {
        if out.len() >= cfg.crops.max_per_frame {
            break;
        }
        let area = (r[2] - r[0]) * (r[3] - r[1]);
        let covered = explained.iter().any(|e| {
            let w = (r[2].min(e[2]) - r[0].max(e[0])).max(0.0);
            let h = (r[3].min(e[3]) - r[1].max(e[1])).max(0.0);
            w * h >= COVERED * area
        });
        if r[3] - r[1] >= cfg.crops.max_region || covered {
            continue;
        }
        out.push(Crop {
            rect: crop_around(r, fw, fh),
            region: [
                r[0] * fw as f32,
                r[1] * fh as f32,
                r[2] * fw as f32,
                r[3] * fh as f32,
            ],
        });
    }
    Ok(out)
}

/// Share of the region's size added on every side when asking whether a box is at the region.
const REGION_PAD: f32 = 0.25;

/// Whether a crop detection belongs to the crop's moving region: it overlaps the region
/// (padded by [`REGION_PAD`]) and isn't a fragment cut by the crop's edge.
fn at_region(bbox: [f32; 4], crop: &Crop, fw: u32, fh: u32) -> bool {
    let r = crop.region;
    let (px, py) = ((r[2] - r[0]) * REGION_PAD, (r[3] - r[1]) * REGION_PAD);
    let overlaps =
        bbox[0] < r[2] + px && bbox[2] > r[0] - px && bbox[1] < r[3] + py && bbox[3] > r[1] - py;
    overlaps && !cut_by_crop(bbox, crop.rect, fw, fh)
}

/// Pixels a box may stay away from a crop edge and still count as touching it.
const EDGE_SLACK: f32 = 2.0;

/// Whether a crop cut `bbox` (frame pixels): it touches a crop edge that isn't the frame's
/// own edge. Such a box is a fragment, e.g. half a parked car; its edge moves with the crop,
/// so a static object would look like a moving one. It is dropped, not reported.
fn cut_by_crop(bbox: [f32; 4], rect: [u32; 4], fw: u32, fh: u32) -> bool {
    let edge = |near: f32, crop: u32, frame: u32, lo: bool| {
        if lo {
            crop > 0 && near - crop as f32 <= EDGE_SLACK
        } else {
            crop < frame && crop as f32 - near <= EDGE_SLACK
        }
    };
    edge(bbox[0], rect[0], fw, true)
        || edge(bbox[1], rect[1], fh, true)
        || edge(bbox[2], rect[2], fw, false)
        || edge(bbox[3], rect[3], fh, false)
}

/// The square crop around normalised region `r` in a `fw` x `fh` frame.
fn crop_around(r: [f32; 4], fw: u32, fh: u32) -> [u32; 4] {
    let region_h = (r[3] - r[1]) * fh as f32;
    let side = ((CROP_CONTEXT * region_h).round() as u32)
        .clamp(MIN_CROP.min(fh), fh)
        .min(fw);
    let centre = |lo: f32, hi: f32, len: u32, side: u32| {
        let c = ((lo + hi) * 0.5 * len as f32).round() as i64;
        (c - i64::from(side) / 2).clamp(0, i64::from(len - side)) as u32
    };
    let x0 = centre(r[0], r[2], fw, side);
    let y0 = centre(r[1], r[3], fh, side);
    [x0, y0, x0 + side, y0 + side]
}

fn norm(b: [f32; 4], w: u32, h: u32) -> [f32; 4] {
    [
        b[0] / w as f32,
        b[1] / h as f32,
        b[2] / w as f32,
        b[3] / h as f32,
    ]
}

/// Whether `d` passes the class rules (enabled, score, size), movement aside.
fn qualifies(d: &Detection, frame_h: u32, cfg: &CheckConfig) -> bool {
    pre_reason(d, frame_h, cfg) == Reason::Kept
}

/// The verdict on a box before any movement test: why the class rules drop it, else `Kept`.
fn pre_reason(d: &Detection, frame_h: u32, cfg: &CheckConfig) -> Reason {
    let rule = &cfg.rules[d.label as usize];
    if !rule.enabled {
        Reason::KindOff
    } else if d.score < rule.score {
        Reason::LowScore
    } else if (d.bbox[3] - d.bbox[1]) / (frame_h as f32) < rule.min_size {
        Reason::TooSmall
    } else {
        Reason::Kept
    }
}

/// Judges every box of the frames seen so far.
fn judge(
    lumas: &[Luma],
    dets: &[Vec<Found>],
    infos: &[FrameInfo],
    cfg: &CheckConfig,
) -> (Vec<(Label, f32)>, Vec<BoxEvidence>) {
    let mut all = entries(dets, infos, cfg);
    match cfg.movement {
        Movement::Luma { change } => judge_luma(lumas, &mut all, change),
        Movement::Track(p) => judge_track(lumas, &mut all, infos, &p),
    }
    (best_scores(&all), all.into_iter().map(|e| e.ev).collect())
}

/// IoU above which two boxes of one label in one frame are the same object (the detector's
/// own NMS threshold, applied again across the whole-frame pass and the crops).
const DUPLICATE_IOU: f32 = 0.45;

/// One [`Entry`] per detection, in frame order. Boxes that fail the class rules get their
/// reason; of the rest, a lower-scoring twin of another is a [`Reason::Duplicate`]; the others
/// are [`Reason::Kept`] for now and the movement test may demote them.
fn entries(dets: &[Vec<Found>], infos: &[FrameInfo], cfg: &CheckConfig) -> Vec<Entry> {
    let mut out = Vec::new();
    for (i, found) in dets.iter().enumerate() {
        let (w, h) = (infos[i].width, infos[i].height);
        let first = out.len();
        out.extend(found.iter().map(|f| Entry {
            ev: BoxEvidence {
                frame: i,
                label: f.det.label,
                class: f.det.class,
                score: f.det.score,
                bbox: norm(f.det.bbox, w, h),
                from_crop: f.from_crop,
                track: None,
                moved: None,
                reason: pre_reason(&f.det, h, cfg),
            },
            px: f.det.bbox,
        }));
        mark_duplicates(&mut out[first..]);
    }
    out
}

/// Marks the lower-scoring box of every same-label pair that overlaps by more than
/// [`DUPLICATE_IOU`], among the boxes still `Kept`. Higher scores are placed first, so a
/// chain of overlaps keeps its best box.
fn mark_duplicates(frame: &mut [Entry]) {
    let mut order: Vec<usize> = (0..frame.len())
        .filter(|&k| frame[k].ev.reason == Reason::Kept)
        .collect();
    order.sort_by(|&a, &b| frame[b].ev.score.total_cmp(&frame[a].ev.score));
    let mut placed: Vec<usize> = Vec::new();
    for k in order {
        let twin = placed.iter().any(|&p| {
            frame[p].ev.label == frame[k].ev.label
                && iou(&frame[p].px, &frame[k].px) > DUPLICATE_IOU
        });
        if twin {
            frame[k].ev.reason = Reason::Duplicate;
        } else {
            placed.push(k);
        }
    }
}

/// 0.6.0's test: a box moves if its pixels changed against the next frame (the previous one
/// for the last frame; a lone frame has no neighbour and keeps its boxes).
fn judge_luma(lumas: &[Luma], entries: &mut [Entry], change: f32) {
    for e in entries.iter_mut().filter(|e| e.ev.reason == Reason::Kept) {
        let f = e.ev.frame;
        let other = neighbour(lumas, f);
        if !other.is_none_or(|(o, _)| box_changed(&lumas[f], o, e.px, change)) {
            e.ev.reason = Reason::NotMoving;
        }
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
fn judge_track(lumas: &[Luma], entries: &mut [Entry], infos: &[FrameInfo], p: &TrackParams) {
    // Boxes still in the running, per frame, as tracker observations; `index` maps an
    // observation back to its entry.
    let mut obs: Vec<Vec<Obs>> = vec![Vec::new(); infos.len()];
    let mut index: Vec<Vec<usize>> = vec![Vec::new(); infos.len()];
    for (n, e) in entries.iter().enumerate() {
        if e.ev.reason == Reason::Kept {
            obs[e.ev.frame].push(Obs {
                label: e.ev.label,
                score: e.ev.score,
                bbox: e.ev.bbox,
            });
            index[e.ev.frame].push(n);
        }
    }
    let aspect = infos[0].width as f32 / infos[0].height as f32;
    let views: Vec<&[Obs]> = obs.iter().map(Vec::as_slice).collect();
    // The picture-wide change per frame, worked out only for frames that need it.
    let mut global: Vec<Option<Option<f32>>> = vec![None; infos.len()];
    for track in associate(&views, aspect, p) {
        let moving = track.is_moving(p);
        for &(f, k) in &track.members {
            let e = &mut entries[index[f][k]];
            e.ev.track = Some(track.id);
            // Seen once, it has nowhere to have moved from.
            e.ev.moved = (track.members.len() > 1).then_some(track.shift);
            let keep =
                moving || (track.members.len() == 1 && solo_moved(lumas, e.px, f, &mut global));
            if !keep {
                e.ev.reason = Reason::NotMoving;
            }
        }
    }
}

/// Whether a box seen in one frame only changed locally: the mean luma change inside it
/// against a neighbouring frame, minus the picture-wide change, reaches [`SOLO_CHANGE`].
/// True when it can't tell (different frame sizes).
fn solo_moved(
    lumas: &[Luma],
    px: [f32; 4],
    frame: usize,
    global: &mut [Option<Option<f32>>],
) -> bool {
    let Some((other, j)) = neighbour(lumas, frame) else {
        return true;
    };
    let wide = *global[frame].get_or_insert_with(|| global_change(&lumas[frame], &lumas[j]));
    match (box_diff(&lumas[frame], other, px), wide) {
        (Some(inside), Some(wide)) => inside - wide >= SOLO_CHANGE,
        _ => true,
    }
}

/// Best score per kept label, sorted by label.
fn best_scores(entries: &[Entry]) -> Vec<(Label, f32)> {
    let mut best: BTreeMap<Label, f32> = BTreeMap::new();
    for e in entries.iter().filter(|e| e.ev.reason == Reason::Kept) {
        let slot = best.entry(e.ev.label).or_insert(0.0);
        *slot = slot.max(e.ev.score);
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

    // --- crops -------------------------------------------------------------------------

    const FW: usize = 640;
    const FH: usize = 360;

    /// `n` flat 640x360 RGB pictures with a 20x20 bright block per entry of `blocks`
    /// (top-left of frame 0), each moving 10 px right per frame.
    fn big_pics(n: usize, blocks: &[(usize, usize)]) -> Vec<Vec<u8>> {
        (0..n)
            .map(|k| {
                let mut p = vec![50u8; FW * FH * 3];
                for &(bx, by) in blocks {
                    for y in by..by + 20 {
                        let start = (y * FW + bx + 10 * k) * 3;
                        p[start..start + 60].fill(200);
                    }
                }
                p
            })
            .collect()
    }

    fn big_frames(p: &[Vec<u8>]) -> Vec<CheckFrame<'_>> {
        p.iter()
            .enumerate()
            .map(|(i, d)| CheckFrame {
                image: Image::Rgb {
                    width: FW as u32,
                    height: FH as u32,
                    data: d,
                },
                t_ms: i as i64 * 500,
            })
            .collect()
    }

    /// Sees `full` in whole frames and `crop` (in crop coordinates) in 320x320 crops, and
    /// counts both kinds of call.
    struct CropFake {
        full: Vec<Detection>,
        crop: Vec<Detection>,
        calls: Mutex<(usize, usize)>,
    }

    impl CropFake {
        fn new(full: Vec<Detection>, crop: Vec<Detection>) -> Self {
            Self {
                full,
                crop,
                calls: Mutex::new((0, 0)),
            }
        }
    }

    impl Engine for CropFake {
        fn input(&self) -> u32 {
            640
        }
        fn detect(&self, image: &Image) -> Result<Vec<Detection>, DetectError> {
            let mut c = self.calls.lock().unwrap();
            if image.width() == FW as u32 {
                c.0 += 1;
                Ok(self.full.clone())
            } else {
                assert_eq!((image.width(), image.height()), (320, 320), "crop size");
                c.1 += 1;
                Ok(self.crop.clone())
            }
        }
    }

    /// A person 20 px tall that only a crop sees, at x 145..165 of the crop.
    fn crop_person() -> Vec<Detection> {
        vec![det(Label::Person, 0.8, [145.0, 150.0, 165.0, 170.0])]
    }

    #[test]
    fn a_crop_finds_what_the_whole_frame_pass_missed() {
        let p = big_pics(4, &[(300, 150)]);
        let fake = CropFake::new(vec![], crop_person());
        let r = run(&fake, &big_frames(&p), &tracked(), &never).unwrap();
        assert_eq!(r.found, vec![(Label::Person, 0.8)], "{r:?}");
        assert!(
            r.boxes
                .iter()
                .all(|b| b.from_crop && b.reason == Reason::Kept)
        );
        assert!(r.frames.iter().all(|f| f.crops == 1));
        assert_eq!(
            *fake.calls.lock().unwrap(),
            (r.frames.len(), r.frames.len())
        );
        // Mapped back to the whole frame: the block moved, so did the crop's origin.
        let x = |i: usize| r.boxes[i].bbox[0] * FW as f32;
        assert_eq!((x(0), x(1)), (300.0, 310.0));

        let mut off = tracked();
        off.crops.enabled = false;
        let fake = CropFake::new(vec![], crop_person());
        let r = run(&fake, &big_frames(&p), &off, &never).unwrap();
        assert!(r.found.is_empty());
        assert_eq!(fake.calls.lock().unwrap().1, 0, "no crop passes when off");
    }

    #[test]
    fn a_region_a_qualifying_box_explains_gets_no_crop() {
        let p = big_pics(3, &[(300, 150)]);
        // A vehicle box around the moving block.
        let full = vec![det(Label::Vehicle, 0.9, [280.0, 140.0, 360.0, 190.0])];
        let fake = CropFake::new(full, crop_person());
        let r = run(&fake, &big_frames(&p), &tracked(), &never).unwrap();
        assert_eq!(fake.calls.lock().unwrap().1, 0);
        assert!(r.frames.iter().all(|f| f.crops == 0));
        // A box that fails the rules (too small) explains nothing.
        let tiny = vec![det(Label::Vehicle, 0.9, [300.0, 150.0, 330.0, 155.0])];
        let fake = CropFake::new(tiny, crop_person());
        run(&fake, &big_frames(&p), &tracked(), &never).unwrap();
        assert!(fake.calls.lock().unwrap().1 > 0);
    }

    #[test]
    fn big_regions_and_the_per_frame_cap_limit_the_crops() {
        // Three moving blocks: only two crops per frame.
        let p = big_pics(3, &[(40, 40), (300, 150), (500, 300)]);
        let fake = CropFake::new(vec![], vec![]);
        let r = run(&fake, &big_frames(&p), &tracked(), &never).unwrap();
        assert!(r.frames.iter().all(|f| f.crops == 2), "{:?}", r.frames);
        // A region taller than max_region (0.25 of 360 = 90 px) is left to the whole pass.
        let mut tall = big_pics(3, &[]);
        for (k, pic) in tall.iter_mut().enumerate() {
            for y in 100..220 {
                let start = (y * FW + 100 + 10 * k) * 3;
                pic[start..start + 300].fill(220);
            }
        }
        let fake = CropFake::new(vec![], vec![]);
        run(&fake, &big_frames(&tall), &tracked(), &never).unwrap();
        assert_eq!(fake.calls.lock().unwrap().1, 0);
    }

    #[test]
    fn the_lower_scoring_twin_across_pass_and_crop_is_a_duplicate() {
        let found = |score, bbox, from_crop| Found {
            det: det(Label::Person, score, bbox),
            from_crop,
        };
        // The whole pass sees the left part of a person at 0.7, the crop all of it at 0.8,
        // and a different person elsewhere.
        let dets = vec![vec![
            found(0.7, [300.0, 150.0, 312.0, 170.0], false),
            found(0.8, [300.0, 150.0, 320.0, 170.0], true),
            found(0.9, [400.0, 100.0, 420.0, 130.0], false),
        ]];
        let info = FrameInfo {
            t_ms: 0,
            width: 640,
            height: 360,
            ms: 0,
            crops: 1,
        };
        let e = entries(&dets, &[info], &tracked());
        let reasons: Vec<Reason> = e.iter().map(|x| x.ev.reason).collect();
        assert_eq!(reasons, [Reason::Duplicate, Reason::Kept, Reason::Kept]);
        assert!(e[1].ev.from_crop && !e[0].ev.from_crop);
    }

    #[test]
    fn boxes_cut_by_a_crop_edge_are_fragments_except_at_the_frame_edge() {
        let rect = [100, 0, 420, 320];
        // Touching the crop's right edge (inside the frame): cut.
        assert!(cut_by_crop([300.0, 100.0, 419.0, 200.0], rect, 640, 360));
        assert!(cut_by_crop([101.0, 100.0, 200.0, 200.0], rect, 640, 360));
        // Touching the crop's bottom edge, which is above the frame's bottom: cut.
        assert!(cut_by_crop([200.0, 250.0, 300.0, 319.0], rect, 640, 360));
        // Clear of every edge: fine. The crop's top edge is the frame's top: fine.
        assert!(!cut_by_crop([200.0, 0.0, 300.0, 200.0], rect, 640, 360));
        assert!(!cut_by_crop([200.0, 50.0, 300.0, 200.0], rect, 640, 360));
        // A crop that reaches the frame's right edge doesn't cut there.
        assert!(!cut_by_crop(
            [500.0, 50.0, 640.0, 200.0],
            [320, 0, 640, 320],
            640,
            360
        ));
    }

    #[test]
    fn only_boxes_at_the_moving_region_count() {
        let crop = Crop {
            rect: [100, 0, 420, 320],
            region: [200.0, 100.0, 220.0, 120.0],
        };
        // On the region, and just inside its padding (5 px): counts.
        assert!(at_region([205.0, 105.0, 215.0, 115.0], &crop, 640, 360));
        assert!(at_region([224.0, 105.0, 260.0, 115.0], &crop, 640, 360));
        // A parked car elsewhere in the crop: not the moving thing.
        assert!(!at_region([300.0, 150.0, 400.0, 250.0], &crop, 640, 360));
        // On the region but cut by the crop's edge: a fragment.
        let edge = Crop {
            region: [405.0, 100.0, 425.0, 120.0],
            ..crop
        };
        assert!(!at_region([400.0, 100.0, 419.0, 120.0], &edge, 640, 360));
    }

    #[test]
    fn crops_are_centred_clamped_and_never_smaller_than_the_floor() {
        // 640x360: a 20 px region gives the 320 floor; corners clamp inside the frame.
        assert_eq!(
            crop_around([0.0, 0.0, 0.03, 0.05], 640, 360),
            [0, 0, 320, 320]
        );
        assert_eq!(
            crop_around([0.95, 0.95, 1.0, 1.0], 640, 360),
            [320, 40, 640, 360]
        );
        assert_eq!(
            crop_around([0.45, 0.4, 0.5, 0.45], 640, 360),
            [144, 0, 464, 320]
        );
        // 3 x the region's height once that exceeds the floor (a 0.2 region on 1440 p).
        assert_eq!(
            crop_around([0.4, 0.4, 0.5, 0.6], 2560, 1440),
            [720, 288, 1584, 1152]
        );
        // A frame shorter than the floor uses its own height.
        assert_eq!(
            crop_around([0.5, 0.5, 0.6, 0.6], 200, 100),
            [60, 0, 160, 100]
        );
    }

    #[test]
    fn crops_go_first_to_where_the_object_is() {
        // A small block that is somewhere else entirely in every frame.
        let at = [(40, 40), (500, 40), (300, 300), (60, 300)];
        let pics: Vec<Vec<u8>> = at.iter().map(|&b| big_pics(1, &[b]).remove(0)).collect();
        let frames = big_frames(&pics);
        let mut cfg = tracked();
        cfg.crops.max_per_frame = 1;
        let mut grids = vec![None; frames.len()];
        // The first and last frame have one neighbour and can't tell.
        for (i, &(x, y)) in at.iter().enumerate().take(at.len() - 1).skip(1) {
            let crops = plan_crops(&frames, i, &mut grids, &[], &cfg).unwrap();
            assert_eq!(crops.len(), 1);
            let (x, y) = (x as f32, y as f32);
            let r = crops[0].region;
            assert!(
                r[0] <= x + 10.0 && x + 10.0 <= r[2] && r[1] <= y + 10.0 && y + 10.0 <= r[3],
                "frame {i}: {r:?} is not around {x},{y}"
            );
        }
    }

    #[test]
    fn a_box_seen_once_has_no_movement_to_report() {
        let p = pics(&[50, 90, 90]);
        let once = vec![vec![det(Label::Vehicle, 0.9, BIG)], vec![], vec![]];
        let r = run(&Fake::new(once), &frames(&p), &tracked(), &never).unwrap();
        assert_eq!(r.boxes.len(), 1);
        assert_eq!(r.boxes[0].moved, None);
    }
}
