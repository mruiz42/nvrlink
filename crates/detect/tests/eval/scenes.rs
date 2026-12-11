//! Deterministic synthetic scenes for the accuracy evaluation, built from the committed
//! CC0 / public-domain fixtures (`tests/fixtures`). No camera footage, no `rand` crate.
//!
//! Each scene is ten frames at t = -1.5 s ... +3.0 s, every 0.5 s. `expect` lists the kinds
//! that are present *and moving* in [-1.5, +2.0] s; everything else in the picture (the
//! parked cars) must not be reported.

use detect::{Image, Label};

/// Frame times of every synthetic scene, in ms relative to the motion push.
pub const T_MS: [i64; 10] = [-1500, -1000, -500, 0, 500, 1000, 1500, 2000, 2500, 3000];

/// A packed 8-bit RGB picture.
#[derive(Debug, Clone)]
pub struct Rgb {
    pub w: u32,
    pub h: u32,
    pub data: Vec<u8>,
}

impl Rgb {
    pub fn new(w: u32, h: u32, fill: u8) -> Self {
        Self {
            w,
            h,
            data: vec![fill; (w * h * 3) as usize],
        }
    }

    pub fn image(&self) -> Image<'_> {
        Image::Rgb {
            width: self.w,
            height: self.h,
            data: &self.data,
        }
    }

    /// Reads an 8-bit RGB or RGBA PNG (alpha dropped).
    pub fn load(path: &std::path::Path) -> Result<Self, String> {
        let file = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let mut reader = png::Decoder::new(std::io::BufReader::new(file))
            .read_info()
            .map_err(|e| format!("{}: {e}", path.display()))?;
        let size = reader
            .output_buffer_size()
            .ok_or_else(|| format!("{}: too large", path.display()))?;
        let mut buf = vec![0; size];
        let info = reader
            .next_frame(&mut buf)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        buf.truncate(info.buffer_size());
        if info.bit_depth != png::BitDepth::Eight {
            return Err(format!("{}: needs 8-bit samples", path.display()));
        }
        let data = match info.color_type {
            png::ColorType::Rgb => buf,
            png::ColorType::Rgba => buf
                .as_chunks::<4>()
                .0
                .iter()
                .flat_map(|p| [p[0], p[1], p[2]])
                .collect(),
            other => return Err(format!("{}: unsupported colour {other:?}", path.display())),
        };
        Ok(Self {
            w: info.width,
            h: info.height,
            data,
        })
    }

    fn fixture(name: &str) -> Self {
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name);
        Self::load(&path).unwrap_or_else(|e| panic!("{e}"))
    }

    fn px(&self, x: u32, y: u32) -> [u8; 3] {
        let i = ((y * self.w + x) * 3) as usize;
        [self.data[i], self.data[i + 1], self.data[i + 2]]
    }

    /// The rectangle `[x0, y0, x1, y1)`, clamped to the picture.
    pub fn crop(&self, r: [u32; 4]) -> Self {
        let (x1, y1) = (r[2].min(self.w), r[3].min(self.h));
        let (w, h) = (x1 - r[0], y1 - r[1]);
        let mut data = Vec::with_capacity((w * h * 3) as usize);
        for y in r[1]..y1 {
            let start = ((y * self.w + r[0]) * 3) as usize;
            data.extend_from_slice(&self.data[start..start + (w * 3) as usize]);
        }
        Self { w, h, data }
    }

    /// Bilinear resize (sampling at pixel centres).
    pub fn resize(&self, w: u32, h: u32) -> Self {
        let mut out = Self::new(w, h, 0);
        let (sx, sy) = (self.w as f32 / w as f32, self.h as f32 / h as f32);
        for y in 0..h {
            let fy = ((y as f32 + 0.5) * sy - 0.5).clamp(0.0, (self.h - 1) as f32);
            let (y0, ty) = (fy.floor() as u32, fy.fract());
            let y1 = (y0 + 1).min(self.h - 1);
            for x in 0..w {
                let fx = ((x as f32 + 0.5) * sx - 0.5).clamp(0.0, (self.w - 1) as f32);
                let (x0, tx) = (fx.floor() as u32, fx.fract());
                let x1 = (x0 + 1).min(self.w - 1);
                let (a, b, c, d) = (
                    self.px(x0, y0),
                    self.px(x1, y0),
                    self.px(x0, y1),
                    self.px(x1, y1),
                );
                let o = ((y * w + x) * 3) as usize;
                for ch in 0..3 {
                    let top = f32::from(a[ch]) * (1.0 - tx) + f32::from(b[ch]) * tx;
                    let bot = f32::from(c[ch]) * (1.0 - tx) + f32::from(d[ch]) * tx;
                    out.data[o + ch] = (top * (1.0 - ty) + bot * ty).round() as u8;
                }
            }
        }
        out
    }

    /// Averages `k` x `k` blocks (what a camera's sub stream roughly does to the main one).
    pub fn box_down(&self, k: u32) -> Self {
        let (w, h) = (self.w / k, self.h / k);
        let mut out = Self::new(w, h, 0);
        for y in 0..h {
            for x in 0..w {
                for ch in 0..3 {
                    let mut sum = 0u32;
                    for dy in 0..k {
                        for dx in 0..k {
                            sum += u32::from(self.px(x * k + dx, y * k + dy)[ch]);
                        }
                    }
                    out.data[((y * w + x) * 3) as usize + ch] = (sum / (k * k)) as u8;
                }
            }
        }
        out
    }

    /// Copies `src` with its top-left corner at (`x`, `y`); parts outside are skipped.
    pub fn paste(&mut self, src: &Self, x: i32, y: i32) {
        for sy in 0..src.h as i32 {
            let dy = y + sy;
            if dy < 0 || dy >= self.h as i32 {
                continue;
            }
            for sx in 0..src.w as i32 {
                let dx = x + sx;
                if dx < 0 || dx >= self.w as i32 {
                    continue;
                }
                let (s, d) = (
                    ((sy as u32 * src.w + sx as u32) * 3) as usize,
                    ((dy as u32 * self.w + dx as u32) * 3) as usize,
                );
                self.data[d..d + 3].copy_from_slice(&src.data[s..s + 3]);
            }
        }
    }

    /// Per-pixel colour map.
    fn map(&mut self, f: impl Fn([u8; 3]) -> [u8; 3]) {
        for p in self.data.as_chunks_mut::<3>().0 {
            *p = f(*p);
        }
    }

    /// Multiplies brightness by `num / 100`.
    fn scale_brightness(&mut self, percent: u32) {
        for v in &mut self.data {
            *v = (u32::from(*v) * percent / 100).min(255) as u8;
        }
    }

    /// Adds `delta` to every channel.
    fn offset(&mut self, delta: i32) {
        for v in &mut self.data {
            *v = (i32::from(*v) + delta).clamp(0, 255) as u8;
        }
    }

    /// Replaces colour by brightness (an infrared camera's monochrome picture).
    fn desaturate(&mut self) {
        self.map(|[r, g, b]| {
            let y = ((299 * u32::from(r) + 587 * u32::from(g) + 114 * u32::from(b)) / 1000) as u8;
            [y, y, y]
        });
    }

    /// Adds roughly Gaussian sensor noise of standard deviation `sigma`.
    fn noise(&mut self, sigma: f32, rng: &mut Rng) {
        for v in &mut self.data {
            let n = (rng.unit() + rng.unit() + rng.unit() + rng.unit()) / 1.1547 * sigma;
            *v = (f32::from(*v) + n).round().clamp(0.0, 255.0) as u8;
        }
    }
}

/// xorshift64*: small, seedable, the same on every platform.
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed.max(1))
    }

    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// Uniform in [-1, 1).
    fn unit(&mut self) -> f32 {
        (self.next() >> 40) as f32 / (1u64 << 23) as f32 - 1.0
    }
}

/// One scene: frames, their times and the kinds that should be reported.
pub struct Scene {
    pub name: String,
    pub expect: Vec<Label>,
    pub frames: Vec<Rgb>,
    pub t_ms: Vec<i64>,
}

// --- Patches ---------------------------------------------------------------------------
//
// Found once by running the Standard model on the fixtures (see `tests/fixtures.rs`):
//   carpark.png (640x420): Person [230, 35, 256, 115]
//   dog.png (640x480): Animal [242, 137, 437, 393]
//   night_animal.png (640x480): Animal [257, 204, 452, 327]
// The patches pad those boxes by a few pixels so the objects keep their surroundings.

/// The person with a little context: x0, y0, x1, y1 in `carpark.png`.
const PERSON_RECT: [u32; 4] = [222, 28, 266, 122];
/// The dog in `dog.png`.
const DOG_RECT: [u32; 4] = [225, 120, 455, 410];
/// The deer in `night_animal.png`.
const DEER_RECT: [u32; 4] = [235, 185, 475, 345];

/// Walking speed in box heights per frame step (0.35 heights per 0.5 s).
const STEP_HEIGHTS: f32 = 0.35;

/// The 640x360 car park with the person painted out (by copying the pixels to its right).
fn empty_carpark() -> Rgb {
    let mut bg = Rgb::fixture("carpark.png").crop([0, 0, 640, 360]);
    let w = PERSON_RECT[2] - PERSON_RECT[0];
    let cover = bg.crop([
        PERSON_RECT[2],
        PERSON_RECT[1],
        PERSON_RECT[2] + w,
        PERSON_RECT[3],
    ]);
    bg.paste(&cover, PERSON_RECT[0] as i32, PERSON_RECT[1] as i32);
    bg
}

fn person_patch() -> Rgb {
    Rgb::fixture("carpark.png").crop(PERSON_RECT)
}

/// Empty pavement scaled to 640x360 (the fixture is 427x252).
fn pavement() -> Rgb {
    Rgb::fixture("empty_pavement.png")
        .resize(640, 378)
        .crop([0, 0, 640, 360])
}

/// Builds frames by pasting `patch` on `bg`, moving right by `step` px per frame from
/// (`x0`, `y`), while `visible(t_ms)`; then `post(frame, k, rng)` adds scene effects.
fn walk(
    bg: &Rgb,
    patch: &Rgb,
    start: (i32, i32),
    step: f32,
    visible: impl Fn(i64) -> bool,
    seed: u64,
    post: impl Fn(&mut Rgb, usize, &mut Rng),
) -> Vec<Rgb> {
    let mut rng = Rng::new(seed);
    T_MS.iter()
        .enumerate()
        .map(|(k, &t)| {
            let mut f = bg.clone();
            if visible(t) {
                f.paste(patch, start.0 + (step * k as f32).round() as i32, start.1);
            }
            post(&mut f, k, &mut rng);
            f
        })
        .collect()
}

fn scene(name: &str, expect: &[Label], frames: Vec<Rgb>) -> Scene {
    Scene {
        name: name.into(),
        expect: expect.to_vec(),
        frames,
        t_ms: T_MS.to_vec(),
    }
}

/// Static frames with sensor noise `sigma` and `post` applied per frame.
fn still(bg: &Rgb, seed: u64, post: impl Fn(&mut Rgb, usize, &mut Rng)) -> Vec<Rgb> {
    let mut rng = Rng::new(seed);
    (0..T_MS.len())
        .map(|k| {
            let mut f = bg.clone();
            post(&mut f, k, &mut rng);
            f
        })
        .collect()
}

/// The HD canvas: the empty car park tiled 4 x 4 at native scale (2560x1440).
fn hd_canvas() -> Rgb {
    let tile = empty_carpark();
    let mut c = Rgb::new(2560, 1440, 0);
    for ty in 0..4 {
        for tx in 0..4 {
            c.paste(&tile, tx * 640, ty * 360);
        }
    }
    c
}

/// The distant person on the HD canvas: about 94 px tall in HD, 24 px in the sub stream.
fn far_person_frames(seed: u64) -> Vec<Rgb> {
    let patch = person_patch();
    let step = STEP_HEIGHTS * patch.h as f32;
    walk(
        &hd_canvas(),
        &patch,
        (1200, 600),
        step,
        |_| true,
        seed,
        |f, _, rng| f.noise(2.0, rng),
    )
}

/// Builds one scene on demand.
pub type SceneBuilder = fn() -> Scene;

/// Every synthetic scene, built one at a time (HD scenes are 11 MB per frame), so callers
/// score a scene and drop it before building the next.
pub fn synthetic() -> Vec<(&'static str, SceneBuilder)> {
    vec![
        ("parked_still", parked_still),
        ("parked_ir_switch", parked_ir_switch),
        ("parked_night_noise", parked_night_noise),
        ("parked_flicker", parked_flicker),
        ("person_walks", person_walks),
        ("person_leaving", person_leaving),
        ("dog_runs", dog_runs),
        ("deer_night", deer_night),
        ("far_person_sub", far_person_sub),
        ("far_person_hd", far_person_hd),
        ("empty_flicker", empty_flicker),
    ]
}

fn parked_still() -> Scene {
    let frames = still(&empty_carpark(), 1, |f, _, rng| f.noise(2.0, rng));
    scene("parked_still", &[], frames)
}

/// The camera switches to infrared at t = 0.5 s: brighter and colourless, everywhere.
fn parked_ir_switch() -> Scene {
    let frames = still(&empty_carpark(), 2, |f, k, rng| {
        if T_MS[k] >= 500 {
            f.desaturate();
            f.offset(35);
        }
        f.noise(2.0, rng);
    });
    scene("parked_ir_switch", &[], frames)
}

fn parked_night_noise() -> Scene {
    let frames = still(&empty_carpark(), 3, |f, _, rng| {
        f.scale_brightness(40);
        f.noise(8.0, rng);
    });
    scene("parked_night_noise", &[], frames)
}

/// One frame's flicker offset, +12 or -12. The sign is random per frame (a camera's 25 fps
/// against mains light beats against our 1 s sampling), not strictly alternating, which
/// would alias with the evaluation's 0.5 s and 1 s steps.
fn flicker(rng: &mut Rng) -> i32 {
    if rng.unit() < 0.0 { -12 } else { 12 }
}

/// Mains-lit scene flicker: the whole picture jumps by +-12 from frame to frame.
fn parked_flicker() -> Scene {
    let frames = still(&empty_carpark(), 4, |f, _, rng| {
        f.offset(flicker(rng));
        f.noise(2.0, rng);
    });
    scene("parked_flicker", &[], frames)
}

fn person_walks() -> Scene {
    let patch = person_patch();
    let step = STEP_HEIGHTS * patch.h as f32;
    let frames = walk(
        &empty_carpark(),
        &patch,
        (20, 230),
        step,
        |_| true,
        5,
        |f, _, rng| f.noise(2.0, rng),
    );
    scene("person_walks", &[Label::Person], frames)
}

/// Visible only until t = 0.3 s: gone before a check that starts at the push would look.
fn person_leaving() -> Scene {
    let patch = person_patch();
    let step = STEP_HEIGHTS * patch.h as f32;
    let frames = walk(
        &empty_carpark(),
        &patch,
        (20, 230),
        step,
        |t| t <= 300,
        6,
        |f, _, rng| f.noise(2.0, rng),
    );
    scene("person_leaving", &[Label::Person], frames)
}

fn dog_runs() -> Scene {
    let dog = Rgb::fixture("dog.png").crop(DOG_RECT);
    let patch = dog.resize(dog.w / 2, dog.h / 2);
    let step = STEP_HEIGHTS * patch.h as f32;
    let frames = walk(
        &pavement(),
        &patch,
        (30, 150),
        step,
        |_| true,
        7,
        |f, _, rng| f.noise(2.0, rng),
    );
    scene("dog_runs", &[Label::Animal], frames)
}

/// A deer (already a night picture) over a dark grey car park, with night noise.
fn deer_night() -> Scene {
    let patch = Rgb::fixture("night_animal.png").crop(DEER_RECT);
    let mut bg = empty_carpark();
    bg.desaturate();
    bg.scale_brightness(35);
    let step = STEP_HEIGHTS * 123.0;
    let frames = walk(
        &bg,
        &patch,
        (20, 150),
        step,
        |_| true,
        8,
        |f, _, rng| f.noise(4.0, rng),
    );
    scene("deer_night", &[Label::Animal], frames)
}

/// The distant person as the sub stream (640x360) shows it.
fn far_person_sub() -> Scene {
    let frames = far_person_frames(9).iter().map(|f| f.box_down(4)).collect();
    scene("far_person_sub", &[Label::Person], frames)
}

/// The same moment as the main stream (2560x1440).
fn far_person_hd() -> Scene {
    scene("far_person_hd", &[Label::Person], far_person_frames(9))
}

fn empty_flicker() -> Scene {
    let frames = still(&pavement(), 11, |f, _, rng| {
        f.offset(flicker(rng));
        f.noise(2.0, rng);
    });
    scene("empty_flicker", &[], frames)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scenes_are_deterministic_and_well_formed() {
        for (name, build) in synthetic() {
            if name.starts_with("far_person") {
                continue; // 11 MB frames; covered by the geometry test below
            }
            let (a, b) = (build(), build());
            assert_eq!(a.frames.len(), T_MS.len(), "{name}");
            assert_eq!((a.frames[0].w, a.frames[0].h), (640, 360), "{name}");
            for (x, y) in a.frames.iter().zip(&b.frames) {
                assert_eq!(x.data, y.data, "{name} must be reproducible");
            }
        }
    }

    #[test]
    fn hd_scene_is_four_times_the_sub_scene() {
        let hd = far_person_frames(9);
        let sub = hd[0].box_down(4);
        assert_eq!((hd[0].w, hd[0].h), (2560, 1440));
        assert_eq!((sub.w, sub.h), (640, 360));
    }

    #[test]
    fn rng_is_reproducible_and_centred() {
        let (mut a, mut b) = (Rng::new(7), Rng::new(7));
        let xs: Vec<f32> = (0..2000).map(|_| a.unit()).collect();
        assert!(
            xs.iter()
                .zip((0..2000).map(|_| b.unit()))
                .all(|(x, y)| *x == y)
        );
        let mean = xs.iter().sum::<f32>() / xs.len() as f32;
        assert!(mean.abs() < 0.1 && xs.iter().all(|v| (-1.0..1.0).contains(v)));
    }

    #[test]
    fn crop_resize_and_paste_keep_geometry() {
        let mut p = Rgb::new(4, 4, 10);
        p.paste(&Rgb::new(2, 2, 200), 3, 3); // mostly outside: only one pixel lands
        assert_eq!(p.px(3, 3), [200; 3]);
        assert_eq!(p.px(2, 2), [10; 3]);
        assert_eq!(p.crop([1, 1, 3, 3]).w, 2);
        assert_eq!(p.resize(8, 2).data.len(), 8 * 2 * 3);
    }
}
