//! Model-backed tests: the real YOLOX files on public-domain fixture images.
//!
//! The models are tens of MB and never committed. Fetch them with
//! `ci/fetch-models.sh target/models` (or point `NVRLINK_MODEL_DIR` at a directory holding
//! them). Without a model a test prints a "skipped" line and passes, so a plain
//! `cargo test` works offline; with `NVRLINK_REQUIRE_MODEL=1` (CI) a missing model fails.
//! Fixture sources and licences are in `tests/fixtures/SOURCES.md`.

use std::path::PathBuf;
use std::sync::OnceLock;

use detect::{
    Detection, Detector, FrameDetections, Image, Label, MODELS, ModelSpec, Params, Verdict,
    verdict, verify,
};

/// A decoded fixture: packed RGB.
struct Fixture {
    width: u32,
    height: u32,
    rgb: Vec<u8>,
}

impl Fixture {
    fn load(name: &str) -> Self {
        let path = format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
        let file = std::fs::File::open(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
        let mut reader = png::Decoder::new(std::io::BufReader::new(file))
            .read_info()
            .unwrap();
        let mut buf = vec![0; reader.output_buffer_size().expect("fixture size")];
        let info = reader.next_frame(&mut buf).unwrap();
        assert_eq!(info.color_type, png::ColorType::Rgb, "{name} must be RGB");
        assert_eq!(info.bit_depth, png::BitDepth::Eight, "{name} must be 8-bit");
        buf.truncate(info.buffer_size());
        Self {
            width: info.width,
            height: info.height,
            rgb: buf,
        }
    }

    fn image(&self) -> Image<'_> {
        Image::Rgb {
            width: self.width,
            height: self.height,
            data: &self.rgb,
        }
    }
}

/// `NVRLINK_MODEL_DIR`, else `target/models`. Relative paths are taken from the workspace root
/// (where the commands in `ci/` are run), not from this crate, which is the test's working
/// directory.
fn model_dir() -> PathBuf {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let dir =
        std::env::var_os("NVRLINK_MODEL_DIR").map_or_else(|| "target/models".into(), PathBuf::from);
    root.join(dir)
}

/// The loaded detector for `spec`, or `None` (after saying so) when its file is absent.
/// Loaded once per test binary: loading costs 0.1 to 0.4 s and the tests share it.
fn detector(spec: &'static ModelSpec) -> Option<&'static Detector> {
    static LOADED: [OnceLock<Option<Detector>>; MODELS.len()] =
        [const { OnceLock::new() }; MODELS.len()];
    let slot = MODELS
        .iter()
        .position(|m| m == spec)
        .expect("catalog model");
    LOADED[slot]
        .get_or_init(|| {
            let path = model_dir().join(spec.file);
            if !path.exists() {
                assert!(
                    std::env::var_os("NVRLINK_REQUIRE_MODEL").is_none(),
                    "NVRLINK_REQUIRE_MODEL is set but {} is missing; run ci/fetch-models.sh target/models",
                    path.display()
                );
                eprintln!("skipped: model not found; run ci/fetch-models.sh target/models");
                return None;
            }
            // The same order as the app: hash first, then parse.
            verify(&path, spec).expect("model file matches its pinned SHA-256");
            Some(Detector::load(&path, spec).expect("model loads"))
        })
        .as_ref()
}

/// Runs `check` with each available detector and its model's label for messages.
fn for_each_model(check: impl Fn(&str, &Detector)) {
    for spec in &MODELS {
        if let Some(d) = detector(spec) {
            check(spec.label, d);
        }
    }
}

fn best(dets: &[Detection], label: Label) -> Option<f32> {
    dets.iter()
        .filter(|d| d.label == label)
        .map(|d| d.score)
        .max_by(f32::total_cmp)
}

fn summary(dets: &[Detection]) -> String {
    dets.iter()
        .map(|d| format!("{:?}/{} {:.2}", d.label, d.class, d.score))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Asserts the best `label` score in `dets` is at least `min`.
fn expect(model: &str, file: &str, dets: &[Detection], label: Label, min: f32) {
    let got = best(dets, label);
    assert!(
        got.is_some_and(|s| s >= min),
        "{model} {file}: wanted {label:?} >= {min}, got [{}]",
        summary(dets)
    );
}

fn detect_fixture(d: &Detector, file: &str) -> (Fixture, Vec<Detection>) {
    let fx = Fixture::load(file);
    let dets = d.detect(&fx.image()).expect("detect");
    (fx, dets)
}

#[test]
fn detector_can_move_to_the_worker_thread() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Detector>();
}

#[test]
fn load_rejects_a_file_that_is_not_a_model() {
    let path = std::env::temp_dir().join(format!("detect-not-a-model-{}", std::process::id()));
    std::fs::write(&path, b"this is not an ONNX file").unwrap();
    let err = Detector::load(&path, &MODELS[0]).unwrap_err();
    std::fs::remove_file(&path).unwrap();
    assert!(matches!(err, detect::DetectError::Model(_)), "{err}");

    let missing = path.with_extension("missing");
    assert!(matches!(
        Detector::load(&missing, &MODELS[0]),
        Err(detect::DetectError::Model(_))
    ));
}

#[test]
fn car_park_has_vehicles_and_the_distant_person() {
    for_each_model(|name, d| {
        let (fx, dets) = detect_fixture(d, "carpark.png");
        expect(name, "carpark", &dets, Label::Vehicle, 0.60);
        expect(name, "carpark", &dets, Label::Person, 0.50);
        // The person stands by the car boot, near x 245, y 47..115 of the 640x420 frame; this
        // also checks that boxes are mapped back to frame pixels.
        let p = dets.iter().find(|d| d.label == Label::Person).unwrap();
        let (cx, cy) = ((p.bbox[0] + p.bbox[2]) / 2.0, (p.bbox[1] + p.bbox[3]) / 2.0);
        assert!(
            (200.0..300.0).contains(&cx) && (50.0..130.0).contains(&cy),
            "{name}: person centre ({cx}, {cy}) in {}x{}",
            fx.width,
            fx.height
        );
        for d in &dets {
            assert!(d.bbox[0] >= 0.0 && d.bbox[2] <= fx.width as f32);
            assert!(d.bbox[1] >= 0.0 && d.bbox[3] <= fx.height as f32);
        }
    });
}

#[test]
fn distant_person_survives_grey_infrared_style_pictures() {
    for_each_model(|name, d| {
        let (_, dets) = detect_fixture(d, "carpark_grey.png");
        expect(name, "carpark_grey", &dets, Label::Person, 0.30);
        expect(name, "carpark_grey", &dets, Label::Vehicle, 0.60);
    });
}

#[test]
fn dog_is_an_animal_and_nothing_else() {
    for_each_model(|name, d| {
        let (_, dets) = detect_fixture(d, "dog.png");
        expect(name, "dog", &dets, Label::Animal, 0.80);
        assert!(best(&dets, Label::Person).is_none(), "{}", summary(&dets));
    });
}

#[test]
fn night_trail_camera_deer_is_an_animal() {
    for_each_model(|name, d| {
        let (_, dets) = detect_fixture(d, "night_animal.png");
        // 0.45 is the Normal sensitivity threshold: the default setting must catch it.
        expect(name, "night_animal", &dets, Label::Animal, 0.45);
    });
}

#[test]
fn empty_scenes_give_nothing() {
    for_each_model(|name, d| {
        for file in ["empty_pavement.png", "empty_synthetic.png"] {
            let (_, dets) = detect_fixture(d, file);
            assert!(dets.is_empty(), "{name} {file}: [{}]", summary(&dets));
        }
    });
}

#[test]
fn bad_buffers_are_an_error_not_a_panic() {
    for_each_model(|_, d| {
        let short = Image::Rgb {
            width: 64,
            height: 64,
            data: &[0; 10],
        };
        assert!(matches!(
            d.detect(&short),
            Err(detect::DetectError::BadImage(_))
        ));
    });
}

/// Packed RGB -> NV12 (BT.601 limited range, chroma averaged over 2x2), what the app's
/// decoder produces. The frame size must be even.
fn to_nv12(fx: &Fixture) -> (Vec<u8>, Vec<u8>) {
    let (w, h) = (fx.width as usize, fx.height as usize);
    let px = |x: usize, y: usize| {
        let i = (y * w + x) * 3;
        [fx.rgb[i] as f32, fx.rgb[i + 1] as f32, fx.rgb[i + 2] as f32]
    };
    let q = |v: f32| v.round().clamp(0.0, 255.0) as u8;
    let mut y_plane = Vec::with_capacity(w * h);
    for y in 0..h {
        for x in 0..w {
            let [r, g, b] = px(x, y);
            y_plane.push(q(16.0 + (65.481 * r + 128.553 * g + 24.966 * b) / 255.0));
        }
    }
    let mut uv = Vec::with_capacity(w * h / 2);
    for cy in 0..h / 2 {
        for cx in 0..w / 2 {
            let mut m = [0.0f32; 3];
            for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                let p = px(cx * 2 + dx, cy * 2 + dy);
                (0..3).for_each(|c| m[c] += p[c] / 4.0);
            }
            uv.push(q(
                128.0 + (-37.797 * m[0] - 74.203 * m[1] + 112.0 * m[2]) / 255.0
            ));
            uv.push(q(
                128.0 + (112.0 * m[0] - 93.786 * m[1] - 18.214 * m[2]) / 255.0
            ));
        }
    }
    (y_plane, uv)
}

#[test]
fn nv12_frames_give_the_same_labels_as_rgb() {
    let fx = Fixture::load("carpark.png");
    let (y, uv) = to_nv12(&fx);
    let nv12 = Image::Nv12 {
        width: fx.width,
        height: fx.height,
        y: &y,
        y_stride: fx.width as usize,
        uv: &uv,
        uv_stride: fx.width as usize,
    };
    for_each_model(|name, d| {
        let dets = d.detect(&nv12).unwrap();
        expect(name, "carpark (NV12)", &dets, Label::Vehicle, 0.60);
        expect(name, "carpark (NV12)", &dets, Label::Person, 0.50);
    });
}

/// The picture shifted right by `dx` pixels, the left edge repeated: a camera that panned.
fn panned(fx: &Fixture, dx: usize) -> Fixture {
    let (w, h) = (fx.width as usize, fx.height as usize);
    let mut rgb = Vec::with_capacity(fx.rgb.len());
    for y in 0..h {
        for x in 0..w {
            let i = (y * w + x.saturating_sub(dx)) * 3;
            rgb.extend_from_slice(&fx.rgb[i..i + 3]);
        }
    }
    Fixture {
        width: fx.width,
        height: fx.height,
        rgb,
    }
}

/// What the event verdict is for two frames, detecting on each the way the app's worker does.
fn two_frame_verdict(d: &Detector, a: &Fixture, b: &Fixture, params: &Params) -> Verdict {
    let (da, db) = (d.detect(&a.image()).unwrap(), d.detect(&b.image()).unwrap());
    verdict(
        &[
            FrameDetections {
                luma: a.image().luma().unwrap(),
                detections: &da,
            },
            FrameDetections {
                luma: b.image().luma().unwrap(),
                detections: &db,
            },
        ],
        params,
    )
}

fn labels(v: &Verdict) -> Vec<Label> {
    v.found.iter().map(|(l, _)| *l).collect()
}

#[test]
fn a_parked_scene_that_does_not_change_gives_no_verdict() {
    let still = Fixture::load("carpark.png");
    for_each_model(|name, d| {
        for params in [Params::LOW, Params::NORMAL, Params::HIGH] {
            let v = two_frame_verdict(d, &still, &still, &params);
            assert!(v.is_empty(), "{name}: {:?}", v.found);
        }
    });
}

#[test]
fn a_scene_that_changes_keeps_its_vehicles() {
    // The whole picture shifts 8 px, so every box's pixels change; the cars count.
    let a = Fixture::load("carpark.png");
    let b = panned(&a, 8);
    for_each_model(|name, d| {
        let v = two_frame_verdict(d, &a, &b, &Params::NORMAL);
        assert!(
            labels(&v).contains(&Label::Vehicle),
            "{name}: {:?}",
            v.found
        );
    });
}

#[test]
fn one_frame_cannot_be_compared_so_detections_are_kept() {
    let a = Fixture::load("carpark.png");
    for_each_model(|name, d| {
        let dets = d.detect(&a.image()).unwrap();
        let v = verdict(
            &[FrameDetections {
                luma: a.image().luma().unwrap(),
                detections: &dets,
            }],
            &Params::NORMAL,
        );
        assert_eq!(
            labels(&v),
            [Label::Person, Label::Vehicle],
            "{name}: {:?}",
            v.found
        );
    });
}

#[test]
fn low_sensitivity_drops_what_normal_keeps() {
    // The grey night-style person scores about 0.56 (Standard): above Normal's 0.45, below
    // Low's 0.60. Vehicles stay either way.
    let a = Fixture::load("carpark_grey.png");
    let Some(d) = detector(&MODELS[0]) else {
        return;
    };
    let dets = d.detect(&a.image()).unwrap();
    let single = |p: &Params| {
        verdict(
            &[FrameDetections {
                luma: a.image().luma().unwrap(),
                detections: &dets,
            }],
            p,
        )
    };
    assert!(labels(&single(&Params::NORMAL)).contains(&Label::Person));
    assert!(!labels(&single(&Params::LOW)).contains(&Label::Person));
    assert!(labels(&single(&Params::LOW)).contains(&Label::Vehicle));
}

#[test]
fn large_main_stream_frames_map_boxes_back_to_frame_pixels() {
    // The car park enlarged 4x (nearest neighbour), the size of a 2560x1680 main stream.
    // Block-averaging it back down recovers the 640x420 picture, so the labels must match
    // and every box must be four times as large.
    let small = Fixture::load("carpark.png");
    let k = 4;
    let (w, h) = (small.width as usize * k, small.height as usize * k);
    let mut rgb = Vec::with_capacity(w * h * 3);
    for y in 0..h {
        for x in 0..w {
            let i = ((y / k) * small.width as usize + x / k) * 3;
            rgb.extend_from_slice(&small.rgb[i..i + 3]);
        }
    }
    let big = Fixture {
        width: w as u32,
        height: h as u32,
        rgb,
    };
    for_each_model(|name, d| {
        let a = d.detect(&small.image()).unwrap();
        let b = d.detect(&big.image()).unwrap();
        let (pa, pb) = (best(&a, Label::Person), best(&b, Label::Person));
        assert!(
            pa.zip(pb).is_some_and(|(x, y)| (x - y).abs() < 0.05),
            "{name}: [{}] vs [{}]",
            summary(&a),
            summary(&b)
        );
        let pb_box = b.iter().find(|d| d.label == Label::Person).unwrap().bbox;
        let pa_box = a.iter().find(|d| d.label == Label::Person).unwrap().bbox;
        for i in 0..4 {
            assert!((pb_box[i] - 4.0 * pa_box[i]).abs() < 8.0, "{name}: box {i}");
        }
    });
}

#[test]
fn a_crop_finds_a_distant_person_the_whole_frame_pass_loses() {
    // The car park pasted at native scale into the middle of a 2560x1440 grey canvas (the
    // person is then about 80 px tall, as in a wide main-stream view). One 640 pass sees the
    // frame at a quarter of that size; a 320 px crop at the person's place sees it at 2x.
    let tile = Fixture::load("carpark.png");
    let (cw, ch) = (2560usize, 1440usize);
    let (ox, oy) = (1000usize, 500usize);
    let mut rgb = vec![114u8; cw * ch * 3];
    for y in 0..tile.height as usize {
        let src = y * tile.width as usize * 3;
        let dst = ((oy + y) * cw + ox) * 3;
        rgb[dst..dst + tile.width as usize * 3]
            .copy_from_slice(&tile.rgb[src..src + tile.width as usize * 3]);
    }
    let canvas = Fixture {
        width: cw as u32,
        height: ch as u32,
        rgb,
    };
    // The person stood at x 230..256, y 35..115 of the tile; crop 320x320 around it.
    let (px, py) = (ox + 243, oy + 75);
    let region = [
        (px - 160) as u32,
        (py - 160) as u32,
        (px + 160) as u32,
        (py + 160) as u32,
    ];
    for_each_model(|name, d| {
        let found = detect::detect_region(d, &canvas.image(), region).unwrap();
        expect(name, "canvas crop", &found, Label::Person, 0.50);
        let p = found.iter().find(|d| d.label == Label::Person).unwrap();
        let (cx, cy) = ((p.bbox[0] + p.bbox[2]) / 2.0, (p.bbox[1] + p.bbox[3]) / 2.0);
        assert!(
            (px as f32 - 40.0..px as f32 + 40.0).contains(&cx)
                && (py as f32 - 40.0..py as f32 + 40.0).contains(&cy),
            "{name}: person centre ({cx}, {cy}), wanted near ({px}, {py})"
        );
    });
}

/// Mean milliseconds per `detect` over 5 runs after one warm-up, run with `n` threads.
fn ms_per_frame(d: &Detector, fx: &Fixture, n: usize) -> f64 {
    detect::with_threads(n, || {
        d.detect(&fx.image()).expect("warm-up");
        let began = std::time::Instant::now();
        for _ in 0..5 {
            d.detect(&fx.image()).expect("detect");
        }
        began.elapsed().as_secs_f64() * 1000.0 / 5.0
    })
}

#[test]
fn threads_change_the_speed_not_the_detections() {
    let fx = Fixture::load("carpark.png");
    for_each_model(|name, d| {
        let one = detect::with_threads(1, || d.detect(&fx.image()).unwrap());
        let four = detect::with_threads(4, || d.detect(&fx.image()).unwrap());
        assert_eq!(
            one.len(),
            four.len(),
            "{name}: [{}] vs [{}]",
            summary(&one),
            summary(&four)
        );
        for (a, b) in one.iter().zip(&four) {
            assert_eq!((a.label, a.class), (b.label, b.class), "{name}");
            assert!(
                (a.score - b.score).abs() < 1e-3,
                "{name}: {} vs {}",
                a.score,
                b.score
            );
        }
        // Timings only mean something in a release build (debug tract is 10x slower).
        if !cfg!(debug_assertions) {
            eprintln!(
                "{name}: {:.0} ms/frame on 1 thread, {:.0} ms on 4",
                ms_per_frame(d, &fx, 1),
                ms_per_frame(d, &fx, 4)
            );
        }
    });
}
