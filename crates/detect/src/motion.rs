//! Frame differencing: where in the picture did something change (checks, always watch)?
//!
//! Frames are reduced to a coarse brightness [`Grid`] first, which averages sensor noise away
//! and makes the cost independent of the frame size. Changes that affect the whole picture
//! (infrared switching, auto-exposure, flicker) are cancelled by subtracting the median
//! change, so only local changes remain. Pure: no I/O, no clocks.

use crate::moving::Luma;

/// Mean brightness per cell of a `cols` x `rows` grid laid over a frame.
#[derive(Debug, Clone, PartialEq)]
pub struct Grid {
    cols: usize,
    rows: usize,
    cells: Vec<f32>,
}

impl Grid {
    /// Averages `luma` into `cols` x `rows` cells. Every cell covers at least one pixel, so
    /// the grid must not be larger than the frame; if it is, the frame's size is used.
    pub fn of(luma: &Luma, cols: usize, rows: usize) -> Self {
        let (w, h) = (luma.width() as usize, luma.height() as usize);
        let (cols, rows) = (cols.clamp(1, w.max(1)), rows.clamp(1, h.max(1)));
        let mut cells = Vec::with_capacity(cols * rows);
        for r in 0..rows {
            let (y0, y1) = (r * h / rows, ((r + 1) * h / rows).max(r * h / rows + 1));
            for c in 0..cols {
                let (x0, x1) = (c * w / cols, ((c + 1) * w / cols).max(c * w / cols + 1));
                let mut sum = 0u64;
                for y in y0..y1.min(h) {
                    let row = &luma.row(y as u32)[x0..x1.min(w)];
                    sum += row.iter().map(|&v| u64::from(v)).sum::<u64>();
                }
                let n = (y1.min(h) - y0) * (x1.min(w) - x0);
                cells.push(sum as f32 / n.max(1) as f32);
            }
        }
        Self { cols, rows, cells }
    }

    pub fn cols(&self) -> usize {
        self.cols
    }

    pub fn rows(&self) -> usize {
        self.rows
    }

    /// Brightness of the cell at column `c`, row `r`.
    ///
    /// # Panics
    /// If the cell is outside the grid.
    pub fn cell(&self, c: usize, r: usize) -> f32 {
        self.cells[r * self.cols + c]
    }
}

/// How [`regions`] decides what changed.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RegionParams {
    pub cols: usize,
    pub rows: usize,
    /// Cell brightness change (0..255), after the picture-wide change is removed, that counts.
    pub threshold: f32,
    /// Smallest changed area, in cells, that is reported.
    pub min_cells: usize,
}

impl RegionParams {
    /// 64 x 36 cells (10 px cells on a sub stream), 12 grey levels, 2 cells.
    pub const DEFAULT: Self = Self {
        cols: 64,
        rows: 36,
        threshold: 12.0,
        min_cells: 2,
    };
}

/// The median of `values` (the upper one for an even count). 0 for none.
fn median(values: &mut [f32]) -> f32 {
    if values.is_empty() {
        return 0.0;
    }
    let mid = values.len() / 2;
    *values.select_nth_unstable_by(mid, f32::total_cmp).1
}

/// Cells that changed between two grids beyond the picture-wide change, as a mask.
fn changed(a: &Grid, b: &Grid, threshold: f32) -> Vec<bool> {
    let mut diff: Vec<f32> = a
        .cells
        .iter()
        .zip(&b.cells)
        .map(|(p, q)| (p - q).abs())
        .collect();
    let global = median(&mut diff.clone());
    // The median of the absolute change is the typical change; a moving object covers few
    // cells, so it stays above it, while a global step or flicker moves every cell alike.
    diff.iter_mut().for_each(|d| *d = (*d - global).max(0.0));
    diff.into_iter().map(|d| d >= threshold).collect()
}

/// The areas that changed between neighbouring `grids`, biggest first.
///
/// For every neighbouring pair the change of each cell minus the median change (which
/// removes frame-wide brightness changes) is thresholded; changed cells of all pairs are
/// merged, grouped into 4-connected areas (areas at most one cell apart are joined), and
/// those of at least `p.min_cells` cells are returned as normalised `[x0, y0, x1, y1]` boxes (0..1). Ties go to the topmost, then
/// leftmost. Grids of different sizes are skipped.
pub fn regions(grids: &[Grid], p: &RegionParams) -> Vec<[f32; 4]> {
    let Some(first) = grids.first() else {
        return Vec::new();
    };
    let (cols, rows) = (first.cols, first.rows);
    let mut mask = vec![false; cols * rows];
    for pair in grids.windows(2) {
        if (pair[0].cols, pair[0].rows) != (cols, rows)
            || (pair[1].cols, pair[1].rows) != (cols, rows)
        {
            continue;
        }
        for (m, c) in mask
            .iter_mut()
            .zip(changed(&pair[0], &pair[1], p.threshold))
        {
            *m |= c;
        }
    }
    let mut found: Vec<(usize, [usize; 4])> = Vec::new(); // (cells, bounds in cells)
    let mut seen = vec![false; mask.len()];
    for start in 0..mask.len() {
        if !mask[start] || seen[start] {
            continue;
        }
        let (mut cells, mut b) = (0usize, [cols, rows, 0, 0]);
        let mut stack = vec![start];
        seen[start] = true;
        while let Some(i) = stack.pop() {
            let (c, r) = (i % cols, i / cols);
            cells += 1;
            b = [b[0].min(c), b[1].min(r), b[2].max(c + 1), b[3].max(r + 1)];
            let mut visit = |j: usize| {
                if mask[j] && !seen[j] {
                    seen[j] = true;
                    stack.push(j);
                }
            };
            if c > 0 {
                visit(i - 1);
            }
            if c + 1 < cols {
                visit(i + 1);
            }
            if r > 0 {
                visit(i - cols);
            }
            if r + 1 < rows {
                visit(i + cols);
            }
        }
        found.push((cells, b));
    }
    merge_near(&mut found);
    found.retain(|&(cells, _)| cells >= p.min_cells);
    found.sort_by_key(|&(cells, b)| (std::cmp::Reverse(cells), b[1], b[0]));
    found
        .into_iter()
        .map(|(_, b)| {
            [
                b[0] as f32 / cols as f32,
                b[1] as f32 / rows as f32,
                b[2] as f32 / cols as f32,
                b[3] as f32 / rows as f32,
            ]
        })
        .collect()
}

/// Merges areas whose bounds are at most one cell apart. A moving object leaves a strip where
/// it was and a strip where it is, with its overlap unchanged in between; one region around
/// both is what a crop wants.
fn merge_near(found: &mut Vec<(usize, [usize; 4])>) {
    let near = |a: &[usize; 4], b: &[usize; 4]| {
        a[0] <= b[2] + 1 && b[0] <= a[2] + 1 && a[1] <= b[3] + 1 && b[1] <= a[3] + 1
    };
    'again: loop {
        for i in 0..found.len() {
            for j in i + 1..found.len() {
                if near(&found[i].1, &found[j].1) {
                    let (cells, b) = found.remove(j);
                    let keep = &mut found[i];
                    keep.0 += cells;
                    keep.1 = [
                        keep.1[0].min(b[0]),
                        keep.1[1].min(b[1]),
                        keep.1[2].max(b[2]),
                        keep.1[3].max(b[3]),
                    ];
                    continue 'again;
                }
            }
        }
        return;
    }
}

/// The typical (median) absolute luma change between two equally sized frames, sampled on a
/// sparse pixel lattice. This is the picture-wide change: a brightness step or flicker gives
/// its size, a local movement hardly shifts it. `None` when the sizes differ.
pub fn global_change(a: &Luma, b: &Luma) -> Option<f32> {
    if (a.width(), a.height()) != (b.width(), b.height()) {
        return None;
    }
    // A 256-bin histogram of absolute differences over about 64 x 64 samples: exact enough
    // for a median of whole levels and independent of the frame size.
    let step_x = (a.width() as usize / 64).max(1);
    let step_y = (a.height() as usize / 64).max(1);
    let mut hist = [0u32; 256];
    let mut n = 0u32;
    for y in (0..a.height() as usize).step_by(step_y) {
        let (ra, rb) = (a.row(y as u32), b.row(y as u32));
        for x in (0..a.width() as usize).step_by(step_x) {
            hist[usize::from(ra[x].abs_diff(rb[x]))] += 1;
            n += 1;
        }
    }
    let mut seen = 0;
    for (level, count) in hist.iter().enumerate() {
        seen += count;
        if seen * 2 > n {
            return Some(level as f32);
        }
    }
    Some(0.0)
}

// --- Always watch: a background model and a motion gate --------------------------------

/// Grid size of the [`Background`] model.
const BG_COLS: usize = 80;
const BG_ROWS: usize = 45;
/// How fast the model learns (per sample): a change that stays is absorbed in about 20 samples.
const BG_RATE: f32 = 0.05;
/// Standard deviations a cell must stray from its mean to count as changed ...
const BG_SIGMAS: f32 = 4.0;
/// ... and the least that is, in grey levels, however still the cell has been.
const BG_MIN_DELTA: f32 = 10.0;

/// A per-cell model of what the picture normally looks like: running mean and variance of
/// each cell of an 80 x 45 brightness [`Grid`].
///
/// A cell counts as changed when it strays from its mean by more than 4 standard deviations
/// (at least 10 grey levels). Swaying branches and flickering lights widen the variance of
/// their cells until they stop counting; a frame-wide brightness change (infrared switching,
/// auto-exposure) is removed first, as the median deviation of all cells.
#[derive(Debug, Clone, Default)]
pub struct Background {
    /// Size of the pictures it was learnt from.
    size: (u32, u32),
    mean: Vec<f32>,
    var: Vec<f32>,
}

impl Background {
    pub fn new() -> Self {
        Self::default()
    }

    /// Compares `luma` with the model, then learns from it. Returns the fraction of cells
    /// (0..1) that changed. The first picture, and the first after a size change, only
    /// initialise the model and return 0.
    pub fn update(&mut self, luma: &Luma) -> f32 {
        let grid = Grid::of(luma, BG_COLS, BG_ROWS);
        // The picture's size, not the grid's: that is the same for nearly all of them.
        let size = (luma.width(), luma.height());
        if size != self.size {
            self.size = size;
            self.mean = grid.cells;
            self.var = vec![0.0; self.mean.len()];
            return 0.0;
        }
        let mut dev: Vec<f32> = grid
            .cells
            .iter()
            .zip(&self.mean)
            .map(|(x, m)| x - m)
            .collect();
        let wide = median(&mut dev.clone());
        let mut changed = 0usize;
        for (i, d) in dev.iter_mut().enumerate() {
            let local = *d - wide;
            if local.abs() > (BG_SIGMAS * self.var[i].sqrt()).max(BG_MIN_DELTA) {
                changed += 1;
            }
            // Learn the cell's own deviation (not the frame-wide one, which would inflate
            // every variance after a brightness step) and follow the raw level.
            self.var[i] = (1.0 - BG_RATE) * (self.var[i] + BG_RATE * local * local);
            self.mean[i] += BG_RATE * *d;
        }
        changed as f32 / self.mean.len() as f32
    }
}

/// Share of changed cells that counts as movement (0.5 %).
pub const GATE_FRACTION: f32 = 0.005;
/// Samples in a row at or above [`GATE_FRACTION`] that start a motion.
pub const GATE_START_SAMPLES: u32 = 2;
/// Milliseconds without such a sample after which the motion ends.
pub const GATE_END_MS: i64 = 3000;

/// Turns [`Background::update`] results into motion start and end events.
#[derive(Debug, Clone, Default)]
pub struct MotionGate {
    active: bool,
    streak: u32,
    last_hot_ms: i64,
}

impl MotionGate {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feeds one sample: the changed fraction at time `t_ms` (any steady clock, increasing).
    /// `Some(true)` when a motion starts (two samples in a row at or above 0.5 %),
    /// `Some(false)` when it ends (3 s since the last such sample), else `None`.
    pub fn feed(&mut self, changed: f32, t_ms: i64) -> Option<bool> {
        if changed >= GATE_FRACTION {
            self.streak += 1;
            self.last_hot_ms = t_ms;
            if !self.active && self.streak >= GATE_START_SAMPLES {
                self.active = true;
                return Some(true);
            }
        } else {
            self.streak = 0;
            if self.active && t_ms - self.last_hot_ms >= GATE_END_MS {
                self.active = false;
                return Some(false);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::borrow::Cow;

    /// A `w` x `h` plane of `base`, with `paint` applied to each pixel position.
    fn plane(w: u32, h: u32, base: u8, paint: impl Fn(u32, u32) -> Option<u8>) -> Vec<u8> {
        (0..h)
            .flat_map(|y| (0..w).map(move |x| (x, y)))
            .map(|(x, y)| paint(x, y).unwrap_or(base))
            .collect()
    }

    fn luma(w: u32, h: u32, data: &[u8]) -> Luma<'_> {
        Luma::new(w, h, w as usize, Cow::Borrowed(data))
    }

    const P: RegionParams = RegionParams {
        cols: 16,
        rows: 9,
        threshold: 12.0,
        min_cells: 2,
    };

    fn grid(w: u32, h: u32, data: &[u8]) -> Grid {
        Grid::of(&luma(w, h, data), P.cols, P.rows)
    }

    #[test]
    fn grid_averages_cells() {
        // 4x2 frame, 2x1 cells: left half 10, right half 30.
        let d = plane(4, 2, 10, |x, _| (x >= 2).then_some(30));
        let g = Grid::of(&luma(4, 2, &d), 2, 1);
        assert_eq!((g.cols(), g.rows()), (2, 1));
        assert_eq!((g.cell(0, 0), g.cell(1, 0)), (10.0, 30.0));
    }

    #[test]
    fn a_grid_larger_than_the_frame_shrinks_to_it() {
        let d = plane(3, 3, 7, |_, _| None);
        let g = Grid::of(&luma(3, 3, &d), 64, 36);
        assert_eq!((g.cols(), g.rows()), (3, 3));
    }

    #[test]
    fn a_global_step_gives_no_region() {
        let (w, h) = (160, 90);
        let a = grid(w, h, &plane(w, h, 60, |_, _| None));
        let b = grid(w, h, &plane(w, h, 120, |_, _| None));
        assert!(regions(&[a, b], &P).is_empty());
    }

    #[test]
    fn a_moving_square_gives_one_region_around_it() {
        let (w, h) = (160, 90);
        // A 30x30 bright square moves 20 px right (cells are 10x10): it leaves a strip behind and
        // covers a new one, with an unchanged column between them.
        let sq = |x0: u32| {
            move |x: u32, y: u32| {
                ((x0..x0 + 30).contains(&x) && (30..60).contains(&y)).then_some(200)
            }
        };
        let a = grid(w, h, &plane(w, h, 50, sq(20)));
        let b = grid(w, h, &plane(w, h, 50, sq(40)));
        let r = regions(&[a, b], &P);
        assert_eq!(r.len(), 1, "{r:?}");
        let (x0, y0, x1, y1) = (
            r[0][0] * 160.0,
            r[0][1] * 90.0,
            r[0][2] * 160.0,
            r[0][3] * 90.0,
        );
        assert_eq!((x0, y0, x1, y1), (20.0, 30.0, 70.0, 60.0));
    }

    #[test]
    fn a_square_over_a_global_step_is_still_found() {
        let (w, h) = (160, 90);
        let sq = |x: u32, y: u32| ((20..50).contains(&x) && (30..60).contains(&y)).then_some(250);
        let a = grid(w, h, &plane(w, h, 50, |_, _| None));
        let b = grid(w, h, &plane(w, h, 90, sq));
        let r = regions(&[a, b], &P);
        assert_eq!(r.len(), 1, "{r:?}");
    }

    #[test]
    fn regions_are_sorted_biggest_first_and_small_ones_dropped() {
        let (w, h) = (160, 90);
        let blobs = |x: u32, y: u32| {
            let big = (0..40).contains(&x) && (0..40).contains(&y); // 16 cells
            let small = (100..120).contains(&x) && (60..70).contains(&y); // 2 cells
            let dot = (150..160).contains(&x) && (80..90).contains(&y); // 1 cell: dropped
            (big || small || dot).then_some(220)
        };
        let a = grid(w, h, &plane(w, h, 40, |_, _| None));
        let b = grid(w, h, &plane(w, h, 40, blobs));
        let r = regions(&[a, b], &P);
        assert_eq!(r.len(), 2, "{r:?}");
        assert!(r[0][2] - r[0][0] > r[1][2] - r[1][0], "biggest first");
    }

    #[test]
    fn regions_of_nothing_or_one_grid_are_empty() {
        assert!(regions(&[], &P).is_empty());
        let (w, h) = (160, 90);
        assert!(regions(&[grid(w, h, &plane(w, h, 9, |_, _| None))], &P).is_empty());
    }

    #[test]
    fn global_change_is_the_median_and_ignores_a_local_one() {
        let (w, h) = (128, 128);
        let a = plane(w, h, 50, |_, _| None);
        let step = plane(w, h, 85, |_, _| None);
        assert_eq!(
            global_change(&luma(w, h, &a), &luma(w, h, &step)),
            Some(35.0)
        );
        // A bright 20x20 blob moves; the typical change stays 0.
        let blob = plane(w, h, 50, |x, y| (x < 20 && y < 20).then_some(255));
        assert_eq!(
            global_change(&luma(w, h, &a), &luma(w, h, &blob)),
            Some(0.0)
        );
        let other = plane(64, 64, 50, |_, _| None);
        assert_eq!(global_change(&luma(w, h, &a), &luma(64, 64, &other)), None);
    }

    // --- Background and MotionGate ------------------------------------------------------

    /// Tiny deterministic noise in -amp..=amp.
    struct Noise(u32);

    impl Noise {
        fn next(&mut self, amp: i32) -> i32 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 17;
            self.0 ^= self.0 << 5;
            (self.0 % (2 * amp as u32 + 1)) as i32 - amp
        }
    }

    const BW: u32 = 160;
    const BH: u32 = 90;

    /// A 160x90 picture: `base` plus noise, with `paint` overriding pixels.
    fn scene(base: i32, noise: &mut Noise, paint: impl Fn(u32, u32) -> Option<i32>) -> Vec<u8> {
        (0..BH)
            .flat_map(|y| (0..BW).map(move |x| (x, y)))
            .map(|(x, y)| (paint(x, y).unwrap_or(base) + noise.next(3)).clamp(0, 255) as u8)
            .collect()
    }

    /// Feeds `frames` (5 per second from t = 0) through a model and a gate; returns the
    /// changed fractions and the gate's events as (t_ms, started).
    fn watch(frames: &[Vec<u8>]) -> (Vec<f32>, Vec<(i64, bool)>) {
        let (mut bg, mut gate) = (Background::new(), MotionGate::new());
        let (mut fractions, mut events) = (Vec::new(), Vec::new());
        for (k, f) in frames.iter().enumerate() {
            let t = k as i64 * 200;
            let c = bg.update(&luma(BW, BH, f));
            fractions.push(c);
            if let Some(on) = gate.feed(c, t) {
                events.push((t, on));
            }
        }
        (fractions, events)
    }

    #[test]
    fn noise_alone_never_starts_a_motion() {
        let mut n = Noise(7);
        let frames: Vec<_> = (0..150).map(|_| scene(90, &mut n, |_, _| None)).collect();
        let (fractions, events) = watch(&frames);
        assert!(events.is_empty(), "{events:?}");
        assert!(fractions.iter().all(|&c| c < GATE_FRACTION));
    }

    #[test]
    fn a_global_brightness_step_does_not_start_a_motion() {
        let mut n = Noise(9);
        let frames: Vec<_> = (0..120)
            .map(|k| scene(if k < 60 { 80 } else { 130 }, &mut n, |_, _| None))
            .collect();
        let (fractions, events) = watch(&frames);
        assert!(events.is_empty(), "{events:?} {:?}", &fractions[58..64]);
    }

    #[test]
    fn a_moving_square_starts_and_ends_three_seconds_after_it_stops() {
        let mut n = Noise(3);
        // 60 still frames, then a 20x30 square walks 6 px per frame for 26 frames, then goes.
        let frames: Vec<_> = (0..160)
            .map(|k| {
                scene(70, &mut n, move |x, y| {
                    let x0 = 4 + 6 * (k - 60);
                    ((60..86).contains(&k)
                        && (x0..x0 + 20).contains(&(x as i32))
                        && (30..60).contains(&y))
                    .then_some(200)
                })
            })
            .collect();
        let (_, events) = watch(&frames);
        assert_eq!(events.len(), 2, "{events:?}");
        assert!(events[0].1 && !events[1].1);
        // Starts on the second moving sample (frame 61, t = 12.2 s) ...
        assert_eq!(events[0].0, 61 * 200);
        // ... and ends 3 s after the last changed sample (the square is last seen in frame 85, its cells being absorbed by then).
        let last_hot = events[1].0 - GATE_END_MS;
        assert!((83 * 200..=87 * 200).contains(&last_hot), "{events:?}");
    }

    #[test]
    fn a_swaying_texture_is_learnt() {
        let mut n = Noise(5);
        // A 40x30 patch (about 8 % of the picture) flips between 70 and 130 every frame.
        let frames: Vec<_> = (0..200)
            .map(|k| {
                scene(70, &mut n, move |x, y| {
                    (x < 40 && y < 30 && k % 2 == 1).then_some(130)
                })
            })
            .collect();
        let (fractions, _) = watch(&frames);
        assert!(
            fractions[1..10].iter().any(|&c| c >= GATE_FRACTION),
            "warm-up"
        );
        assert!(
            fractions[100..].iter().all(|&c| c < GATE_FRACTION),
            "{:?}",
            &fractions[100..110]
        );
    }

    #[test]
    fn a_size_change_restarts_the_model() {
        let mut bg = Background::new();
        let small = vec![50u8; 40 * 20];
        let big = vec![50u8; 160 * 90];
        assert_eq!(bg.update(&luma(40, 20, &small)), 0.0);
        assert_eq!(bg.update(&luma(160, 90, &big)), 0.0);
        assert_eq!(bg.update(&luma(160, 90, &big)), 0.0);
    }

    #[test]
    fn the_gate_needs_two_hot_samples_and_three_quiet_seconds() {
        let mut g = MotionGate::new();
        assert_eq!(g.feed(0.02, 0), None, "one hot sample is not enough");
        assert_eq!(g.feed(0.0, 200), None);
        assert_eq!(g.feed(0.02, 400), None, "the streak was broken");
        assert_eq!(g.feed(0.02, 600), Some(true));
        assert_eq!(g.feed(0.02, 800), None, "already active");
        assert_eq!(g.feed(0.0, 2_799), None);
        assert_eq!(g.feed(0.0, 3_800), Some(false));
        assert_eq!(g.feed(0.0, 4_000), None);
    }

    #[test]
    fn a_picture_of_another_size_starts_the_model_over() {
        // The same camera on its other stream: another size, and framed differently.
        let sub = plane(160, 90, 60, |x, _| (x < 80).then_some(200));
        let main = plane(320, 180, 60, |x, _| (x < 100).then_some(200));
        let mut b = Background::new();
        for _ in 0..10 {
            b.update(&luma(160, 90, &sub));
        }
        assert_eq!(b.update(&luma(320, 180, &main)), 0.0, "not movement");
        assert_eq!(b.update(&luma(320, 180, &main)), 0.0, "the new normal");
    }
}
