//! What a check saw, kept for the user: the picture a check's boxes are drawn on, the
//! report that explains them, and small bounded stores to find them again (the latest per
//! camera for the tile's boxes, one per alert for its thumbnail).

use std::collections::{HashMap, VecDeque};
use std::hash::Hash;
use std::sync::Arc;
use std::time::Instant;

use detect::{BoxEvidence, CheckReport, Reason};
use eframe::egui;
use video::Frame;

use crate::layout::ChannelKey;
use crate::playback::Kind;
use crate::snapshot::to_rgb;

/// Latest-check entries kept (one per camera).
const LATEST_MAX: usize = 24;
/// Alert-attached entries kept (an alert list can hold 500; only the newest show a picture).
const BY_ALERT_MAX: usize = 40;

/// Widest picture kept per check. About 1.7 MB as RGB, plenty for a thumbnail and an
/// enlarged view.
pub const PICTURE_MAX_W: u32 = 800;

/// A small RGB copy of a frame, cheap to keep and to hand to the UI.
#[derive(Debug, Clone, PartialEq)]
pub struct Picture {
    pub width: u32,
    pub height: u32,
    /// `width * height * 3` bytes.
    pub rgb: Vec<u8>,
}

/// `f` as RGB, shrunk to at most `max_w` wide with its aspect kept (never enlarged).
///
/// Colours come from [`to_rgb`], so a picture matches a saved snapshot. Shrinking picks the
/// nearest source pixel: fast, and these pictures only carry boxes for the eye.
pub fn picture_of(f: &Frame, max_w: u32) -> Picture {
    let full = to_rgb(f);
    if f.width <= max_w || f.width == 0 || f.height == 0 {
        return Picture {
            width: f.width,
            height: f.height,
            rgb: full,
        };
    }
    let w = max_w.max(1);
    let h = ((u64::from(f.height) * u64::from(w)) / u64::from(f.width)).max(1) as u32;
    let mut rgb = Vec::with_capacity(w as usize * h as usize * 3);
    for y in 0..h {
        let sy = (u64::from(y) * u64::from(f.height) / u64::from(h)) as usize;
        for x in 0..w {
            let sx = (u64::from(x) * u64::from(f.width) / u64::from(w)) as usize;
            let at = (sy * f.width as usize + sx) * 3;
            rgb.extend_from_slice(&full[at..at + 3]);
        }
    }
    Picture {
        width: w,
        height: h,
        rgb,
    }
}

/// What one check saw.
#[derive(Debug)]
pub struct Evidence {
    pub key: ChannelKey,
    /// The recorder's event id; `None` for a test check.
    pub event: Option<u64>,
    /// A "Test now" check: shown, but never an alert.
    pub test: bool,
    /// When it was judged (for "2 s ago" and fading).
    pub at: Instant,
    /// When its picture was taken, in device-local seconds: shown, and in the file name of a
    /// saved picture.
    pub wall: i64,
    pub via: &'static str,
    pub total_ms: u32,
    pub report: CheckReport,
    pub picture: Option<Arc<Picture>>,
}

/// A map holding at most `cap` entries; inserting past it drops the least recently used.
/// Small caps only: order is kept in a `VecDeque` searched linearly.
pub struct Lru<K, V> {
    cap: usize,
    order: VecDeque<K>,
    map: HashMap<K, V>,
}

impl<K: Hash + Eq + Clone, V> Lru<K, V> {
    pub fn new(cap: usize) -> Self {
        Self {
            cap,
            order: VecDeque::new(),
            map: HashMap::new(),
        }
    }

    fn touch(&mut self, k: &K) {
        if let Some(i) = self.order.iter().position(|o| o == k) {
            self.order.remove(i);
        }
        self.order.push_back(k.clone());
    }

    pub fn insert(&mut self, k: K, v: V) {
        self.touch(&k);
        self.map.insert(k, v);
        while self.order.len() > self.cap {
            if let Some(old) = self.order.pop_front() {
                self.map.remove(&old);
            }
        }
    }

    /// The value for `k`, marking it as just used.
    pub fn get(&mut self, k: &K) -> Option<&V> {
        if self.map.contains_key(k) {
            self.touch(k);
        }
        self.map.get(k)
    }

    /// The value for `k` without changing the order.
    pub fn peek(&self, k: &K) -> Option<&V> {
        self.map.get(k)
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.map.len()
    }

    /// Keeps only the entries `keep` says yes to.
    pub fn retain(&mut self, mut keep: impl FnMut(&K, &V) -> bool) {
        let map = &mut self.map;
        map.retain(|k, v| keep(k, v));
        self.order.retain(|k| map.contains_key(k));
    }
}

/// The evidence the UI can still show.
pub struct EvidenceStore {
    latest: Lru<ChannelKey, Arc<Evidence>>,
    by_alert: Lru<u64, Arc<Evidence>>,
}

impl Default for EvidenceStore {
    fn default() -> Self {
        Self {
            latest: Lru::new(LATEST_MAX),
            by_alert: Lru::new(BY_ALERT_MAX),
        }
    }
}

impl EvidenceStore {
    /// Makes `e` the camera's latest check.
    pub fn record(&mut self, e: Arc<Evidence>) {
        self.latest.insert(e.key.clone(), e);
    }

    pub fn latest(&self, key: &str) -> Option<&Arc<Evidence>> {
        self.latest.peek(&key.to_owned())
    }

    /// Ties `e` to the alert it opened.
    pub fn attach(&mut self, alert_id: u64, e: Arc<Evidence>) {
        self.by_alert.insert(alert_id, e);
    }

    pub fn for_alert(&self, alert_id: u64) -> Option<&Arc<Evidence>> {
        self.by_alert.peek(&alert_id)
    }

    /// Drops everything of the cameras under `prefix` (the device signed out or went).
    pub fn forget_device(&mut self, prefix: &str) {
        self.latest.retain(|k, _| !k.starts_with(prefix));
        self.by_alert.retain(|_, e| !e.key.starts_with(prefix));
    }

    /// Entries held, for tests of the bounds.
    #[cfg(test)]
    fn len(&self) -> usize {
        self.latest.len() + self.by_alert.len()
    }
}

/// `p` shrunk to at most `max_w` wide, each new pixel the average of the source pixels it
/// covers (a thumbnail of an 800 px picture would alias badly with nearest-pixel picking).
/// A picture already narrow enough is copied.
pub fn shrink(p: &Picture, max_w: u32) -> Picture {
    if p.width <= max_w || p.width == 0 || p.height == 0 {
        return p.clone();
    }
    let w = max_w.max(1);
    let h = ((u64::from(p.height) * u64::from(w)) / u64::from(p.width)).max(1) as u32;
    let mut rgb = Vec::with_capacity(w as usize * h as usize * 3);
    for y in 0..h {
        let (sy0, sy1) = span(y, h, p.height);
        for x in 0..w {
            let (sx0, sx1) = span(x, w, p.width);
            let mut sum = [0u32; 3];
            for sy in sy0..sy1 {
                for sx in sx0..sx1 {
                    let at = (sy as usize * p.width as usize + sx as usize) * 3;
                    for (c, s) in sum.iter_mut().enumerate() {
                        *s += u32::from(p.rgb[at + c]);
                    }
                }
            }
            let n = (sy1 - sy0) * (sx1 - sx0);
            rgb.extend(sum.iter().map(|s| (s / n) as u8));
        }
    }
    Picture {
        width: w,
        height: h,
        rgb,
    }
}

/// The source pixels `[from, to)` (at least one) that output pixel `i` of `out` covers.
fn span(i: u32, out: u32, src: u32) -> (u32, u32) {
    let from = (u64::from(i) * u64::from(src) / u64::from(out)) as u32;
    let to = (u64::from(i + 1) * u64::from(src) / u64::from(out)) as u32;
    (from.min(src - 1), to.max(from + 1).min(src))
}

/// The colour a kept box of `label` is drawn in (the alert kind's colour).
pub fn label_color(label: detect::Label) -> egui::Color32 {
    match label {
        detect::Label::Person => Kind::Person,
        detect::Label::Vehicle => Kind::Vehicle,
        detect::Label::Animal => Kind::Animal,
    }
    .color()
}

/// A normalised box `[x0, y0, x1, y1]` as a rectangle inside `video` (the fitted video
/// rectangle on screen) under zoom `view` (`[x, y, w, h]` as `Zoom::view`). `None` when the
/// box is entirely outside the view; otherwise clipped to it.
pub fn to_screen(bbox: [f32; 4], video: egui::Rect, view: [f32; 4]) -> Option<egui::Rect> {
    let [vx, vy, vw, vh] = view;
    if vw <= 0.0 || vh <= 0.0 {
        return None;
    }
    let x0 = ((bbox[0] - vx) / vw).max(0.0);
    let y0 = ((bbox[1] - vy) / vh).max(0.0);
    let x1 = ((bbox[2] - vx) / vw).min(1.0);
    let y1 = ((bbox[3] - vy) / vh).min(1.0);
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    let at = |fx: f32, fy: f32| {
        egui::pos2(
            video.min.x + fx * video.width(),
            video.min.y + fy * video.height(),
        )
    };
    Some(egui::Rect::from_min_max(at(x0, y0), at(x1, y1)))
}

/// Burns the boxes of judged frame `frame` into `p`: kept ones solid, 2 px, in their kind's
/// colour; rejected ones as 1 px grey dashes. No text (the PNG stays simple; the enlarged
/// view labels boxes with the painter).
pub fn draw_boxes(p: &mut Picture, boxes: &[BoxEvidence], frame: usize) {
    for b in boxes.iter().filter(|b| b.frame == frame) {
        let kept = b.reason == Reason::Kept;
        let (rgb, width) = if kept {
            let c = label_color(b.label);
            ([c.r(), c.g(), c.b()], 2)
        } else {
            ([150, 150, 150], 1)
        };
        outline(p, b.bbox, rgb, width, !kept);
    }
}

/// Draws the rectangle `bbox` (normalised) as an outline `width` px thick, clipped to `p`.
fn outline(p: &mut Picture, bbox: [f32; 4], rgb: [u8; 3], width: i64, dashed: bool) {
    let (w, h) = (i64::from(p.width), i64::from(p.height));
    if w == 0 || h == 0 {
        return;
    }
    let px = |v: f32, n: i64| ((v.clamp(0.0, 1.0) * n as f32) as i64).min(n - 1);
    let (x0, y0, x1, y1) = (
        px(bbox[0], w),
        px(bbox[1], h),
        px(bbox[2], w),
        px(bbox[3], h),
    );
    let mut put = |x: i64, y: i64, step: i64| {
        // Dashes: 4 px on, 4 px off along the edge.
        if (0..w).contains(&x) && (0..h).contains(&y) && !(dashed && step / 4 % 2 == 1) {
            let at = (y * w + x) as usize * 3;
            p.rgb[at..at + 3].copy_from_slice(&rgb);
        }
    };
    for t in 0..width {
        for x in x0..=x1 {
            put(x, y0 + t, x - x0);
            put(x, y1 - t, x - x0);
        }
        for y in y0..=y1 {
            put(x0 + t, y, y - y0);
            put(x1 - t, y, y - y0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `w` x `h` frame with a luma ramp, so pixels differ.
    fn frame(w: u32, h: u32) -> Frame {
        Frame {
            width: w,
            height: h,
            y: (0..w * h).map(|i| (i * 7 % 200) as u8 + 20).collect(),
            uv: vec![128; (w.div_ceil(2) * h.div_ceil(2) * 2) as usize],
            color: video::ColorSpace::Bt709,
            full_range: false,
            pts_us: None,
            hw: false,
        }
    }

    #[test]
    fn small_frames_match_the_snapshot_colours() {
        let f = frame(4, 4);
        let p = picture_of(&f, 4);
        assert_eq!((p.width, p.height), (4, 4));
        assert_eq!(p.rgb, to_rgb(&f));
        assert_eq!(picture_of(&f, 800), p, "never enlarged");
    }

    #[test]
    fn wide_frames_shrink_keeping_the_aspect() {
        let f = frame(1600, 900);
        let p = picture_of(&f, PICTURE_MAX_W);
        assert_eq!((p.width, p.height), (800, 450));
        assert_eq!(p.rgb.len(), 800 * 450 * 3);
        // Top-left pixel is the source's top-left pixel.
        assert_eq!(p.rgb[..3], to_rgb(&f)[..3]);
    }

    #[test]
    fn shrink_averages_and_keeps_the_aspect() {
        // Left half black, right half white, 8x4 -> 2x1: one black pixel, one white.
        let mut rgb = Vec::new();
        for _ in 0..4 {
            for x in 0..8 {
                rgb.extend([if x < 4 { 0 } else { 255 }; 3]);
            }
        }
        let p = Picture {
            width: 8,
            height: 4,
            rgb,
        };
        let s = shrink(&p, 2);
        assert_eq!((s.width, s.height), (2, 1));
        assert_eq!(s.rgb, [0, 0, 0, 255, 255, 255]);
        assert_eq!(shrink(&p, 8), p, "never enlarged");
    }

    #[test]
    fn lru_drops_the_least_recently_used() {
        let mut l = Lru::new(3);
        for i in 0..3 {
            l.insert(i, i * 10);
        }
        assert_eq!(l.get(&0), Some(&0), "0 is now the newest");
        l.insert(3, 30);
        assert_eq!(l.len(), 3);
        assert!(l.peek(&1).is_none(), "1 was the oldest");
        assert!(l.peek(&0).is_some() && l.peek(&2).is_some() && l.peek(&3).is_some());
        l.insert(2, 21); // replacing keeps one entry
        assert_eq!((l.len(), l.peek(&2)), (3, Some(&21)));
    }

    fn evidence(key: &str) -> Arc<Evidence> {
        Arc::new(Evidence {
            key: key.to_owned(),
            event: Some(1),
            test: false,
            at: Instant::now(),
            wall: 0,
            via: "test",
            total_ms: 1,
            report: CheckReport::default(),
            picture: None,
        })
    }

    #[test]
    fn the_store_stays_bounded() {
        let mut s = EvidenceStore::default();
        for i in 0..1000 {
            let e = evidence(&format!("h:1/ch{}", i % 100));
            s.record(e.clone());
            s.attach(i, e);
        }
        assert_eq!(s.len(), LATEST_MAX + BY_ALERT_MAX);
        assert!(s.for_alert(999).is_some() && s.for_alert(0).is_none());
        assert!(s.latest("h:1/ch99").is_some());
    }

    #[test]
    fn forgetting_a_device_clears_its_evidence() {
        let mut s = EvidenceStore::default();
        for (id, key) in [(1, "a:1/ch0"), (2, "b:1/ch0")] {
            let e = evidence(key);
            s.record(e.clone());
            s.attach(id, e);
        }
        s.forget_device("a:1/");
        assert!(s.latest("a:1/ch0").is_none() && s.for_alert(1).is_none());
        assert!(s.latest("b:1/ch0").is_some() && s.for_alert(2).is_some());
    }

    fn rect() -> egui::Rect {
        egui::Rect::from_min_size(egui::pos2(100.0, 50.0), egui::vec2(400.0, 200.0))
    }

    #[test]
    fn to_screen_maps_the_full_view() {
        let r = to_screen([0.25, 0.5, 0.75, 1.0], rect(), [0.0, 0.0, 1.0, 1.0]).unwrap();
        assert_eq!(r.min, egui::pos2(200.0, 150.0));
        assert_eq!(r.max, egui::pos2(400.0, 250.0));
    }

    #[test]
    fn to_screen_follows_a_2x_zoom_and_clips() {
        // 2x centred: the view is [0.25, 0.25, 0.5, 0.5].
        let view = [0.25, 0.25, 0.5, 0.5];
        let r = to_screen([0.4, 0.4, 0.6, 0.6], rect(), view).unwrap();
        assert!((r.min.x - (100.0 + 0.3 * 400.0)).abs() < 1e-3);
        assert!((r.max.y - (50.0 + 0.7 * 200.0)).abs() < 1e-3);
        // Half in: clipped at the view's edge.
        let r = to_screen([0.1, 0.4, 0.5, 0.6], rect(), view).unwrap();
        assert_eq!(r.min.x, 100.0);
        // Outside.
        assert!(to_screen([0.0, 0.0, 0.2, 0.2], rect(), view).is_none());
        assert!(to_screen([0.8, 0.8, 0.9, 0.9], rect(), view).is_none());
    }

    #[test]
    fn draw_boxes_stays_in_bounds_and_marks_pixels() {
        let mut p = Picture {
            width: 20,
            height: 10,
            rgb: vec![0; 20 * 10 * 3],
        };
        let b = |bbox, reason, frame| BoxEvidence {
            frame,
            label: detect::Label::Person,
            class: 0,
            score: 0.9,
            bbox,
            from_crop: false,
            track: None,
            moved: None,
            reason,
        };
        let boxes = [
            b([0.1, 0.1, 0.5, 0.9], Reason::Kept, 0),
            b([-1.0, -1.0, 3.0, 3.0], Reason::LowScore, 0),
            b([0.0, 0.0, 1.0, 1.0], Reason::Kept, 1), // another frame: not drawn
        ];
        draw_boxes(&mut p, &boxes, 0);
        assert_eq!(p.rgb.len(), 20 * 10 * 3);
        let kept = label_color(detect::Label::Person);
        let at = (3 * 20 + 2) * 3; // left edge of the kept box
        assert_eq!(p.rgb[at..at + 3], [kept.r(), kept.g(), kept.b()]);
        assert!(p.rgb.contains(&150), "grey dashes drawn");
    }

    #[test]
    fn odd_shapes_stay_within_bounds() {
        let p = picture_of(&frame(1001, 7), 800);
        assert_eq!(p.width, 800);
        assert_eq!(p.rgb.len(), (p.width * p.height * 3) as usize);
        assert!(p.height >= 1);
    }
}
