//! Local object detection for nvrlink's AI labels (#11).
//!
//! The crate turns a camera frame into [`Detection`]s (Person, Vehicle, Animal) with a YOLOX
//! model run by tract, a pure-Rust ONNX runtime. It has no network code: the app downloads or
//! loads the model file and uses [`verify`] to check it against the pinned SHA-256 in
//! [`MODELS`] *before* [`Detector::load`] hands it to tract's parser.
//!
//! Pipeline: [`Image`] -> [`pre::letterbox`] -> model -> [`post::decode`] (grid decode + NMS)
//! -> [`post::detections`] (COCO class -> [`Label`]) -> [`moving::verdict`] (drops static
//! objects over a few frames).

pub mod catalog;
pub mod check;
pub mod motion;
pub mod moving;
pub mod post;
pub mod pre;
pub mod report;
pub mod track;
pub mod verify;

use std::fmt;
use std::path::Path;

use std::sync::Arc;

use tract_onnx::prelude::*;

pub use catalog::{MODEL_BASE_URL, MODELS, ModelSpec, find, identify};
pub use check::{
    BoxEvidence, CheckConfig, CheckError, CheckFrame, CheckReport, ClassRule, Crops, Engine,
    FrameInfo, Interrupt, Movement, Preset, Reason, run,
};
pub use moving::{FrameDetections, Luma, Params, Verdict, box_changed, verdict};
pub use pre::Image;
pub use verify::{HashingReader, VerifyError, sha256_reader, verify};

/// The kinds of thing nvrlink labels an event with. Matches the recorder's own AI kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Label {
    Person,
    Vehicle,
    Animal,
}

/// One labelled object found in one frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Detection {
    pub label: Label,
    /// COCO class index (0..80) the label came from.
    pub class: usize,
    /// Objectness x class probability, 0..1.
    pub score: f32,
    /// `[x0, y0, x1, y1]` in pixels of the frame given to the detector, clamped to it.
    pub bbox: [f32; 4],
    /// Letterbox scale (frame pixels -> model input pixels) used for this detection. Lets
    /// callers compare box sizes at model-input scale, which is what [`Params`] are tuned in.
    pub scale: f32,
}

/// Why a detector call failed.
#[derive(Debug)]
pub enum DetectError {
    /// The [`Image`] buffers don't match its declared size, or the size is zero.
    BadImage(String),
    /// The model output doesn't have the YOLOX layout this crate expects.
    BadOutput(String),
    /// tract failed to parse, optimise or run the model.
    Model(String),
}

impl fmt::Display for DetectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadImage(m) => write!(f, "bad image: {m}"),
            Self::BadOutput(m) => write!(f, "unexpected model output: {m}"),
            Self::Model(m) => write!(f, "model error: {m}"),
        }
    }
}

impl std::error::Error for DetectError {}

/// How many inference threads "Auto" means: half the cores, at least 1 and at most 4.
///
/// Half, because the app decodes video and draws at the same time; at most 4, because tract's
/// speed-up flattens there (measured: Standard 120 ms on 1 thread, 55 ms on 4, 46 ms on 6).
///
/// Asked once: on Linux it reads files, and the app wants to know in every frame.
pub fn auto_threads() -> usize {
    static AUTO: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *AUTO.get_or_init(|| {
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
        (cores / 2).clamp(1, 4)
    })
}

/// Runs `f` with tract's matrix kernels spread over `n` threads, for this thread only.
///
/// The setting is a thread-local override, not tract's process-wide default, so other threads
/// (and other detectors) stay single-threaded and nothing needs resetting afterwards. Call
/// [`Detector::detect`] (or [`check::run`]) from inside `f`. A private pool of `n` threads
/// lives for the duration of the call, so wrap a whole job loop, not every frame.
///
/// `n <= 1` runs `f` directly. If the pool's threads can't be started (out of resources) the
/// work runs single-threaded rather than failing: slower, same result.
pub fn with_threads<R>(n: usize, f: impl FnOnce() -> R) -> R {
    if n <= 1 {
        return f();
    }
    // `multithread_with_name` panics (after printing why) when the pool can't be built; the
    // panic is caught only so the caller keeps working, with one thread. This crate has no
    // logger, so the panic message on stderr is the trace.
    let pool = std::panic::catch_unwind(|| {
        tract_linalg::multithread::Executor::multithread_with_name(n, "detector")
    });
    match pool {
        Ok(executor) => tract_linalg::multithread::multithread_tract_scope(executor, f),
        Err(_) => f(),
    }
}

/// Runs `engine` on the part `region` (`[x0, y0, x1, y1]`, pixels) of `image`, at the image's
/// native resolution, and returns the boxes in whole-image pixels.
///
/// The crop is letterboxed to the model's input like any picture, so a region smaller than
/// the input is enlarged: a distant person 20 px tall in a 4K frame becomes a big one.
/// [`Detection::scale`] stays the crop's own letterbox scale.
///
/// # Errors
/// [`DetectError::BadImage`] for an empty region, one outside the image or inconsistent
/// buffers, plus whatever the engine reports.
pub fn detect_region(
    engine: &dyn Engine,
    image: &Image,
    region: [u32; 4],
) -> Result<Vec<Detection>, DetectError> {
    let (rgb, width, height) = image.crop_rgb(region)?;
    let mut found = engine.detect(&Image::Rgb {
        width,
        height,
        data: &rgb,
    })?;
    let (dx, dy) = (region[0] as f32, region[1] as f32);
    for d in &mut found {
        d.bbox = [
            d.bbox[0] + dx,
            d.bbox[1] + dy,
            d.bbox[2] + dx,
            d.bbox[3] + dy,
        ];
    }
    Ok(found)
}

/// Lowest score [`Detector::detect`] returns. It is the loosest sensitivity's threshold, so
/// every [`Params`] preset can filter the result further but none needs a lower cut.
pub const MIN_SCORE: f32 = 0.30;

/// The optimised, runnable tract plan. Shared read-only, so [`Detector`] is `Send + Sync`.
type Plan = Arc<TypedRunnableModel>;

/// A loaded YOLOX model. Loaded once, then reused for every frame.
///
/// Not cheap to create (0.1 to 0.4 s), so build it on a worker thread, not the UI thread.
pub struct Detector {
    spec: ModelSpec,
    plan: Plan,
}

impl fmt::Debug for Detector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Detector")
            .field("spec", &self.spec)
            .finish()
    }
}

impl Detector {
    /// Loads and optimises the model at `path`, which must be the file described by `spec`.
    ///
    /// Callers must have run [`verify`] on `path` first; this function does not hash again so
    /// the worker can choose when to pay for it.
    ///
    /// # Errors
    /// [`DetectError::Model`] if tract can't parse or optimise the file.
    pub fn load(path: &Path, spec: &ModelSpec) -> Result<Self, DetectError> {
        let side = spec.input as usize;
        let plan = tract_onnx::onnx()
            .model_for_path(path)
            .and_then(|m| m.with_input_fact(0, f32::fact([1, 3, side, side]).into()))
            .and_then(|m| m.into_optimized())
            .and_then(|m| m.into_runnable())
            .map_err(|e| DetectError::Model(format!("{}: {e:#}", path.display())))?;
        Ok(Self { spec: *spec, plan })
    }

    /// The model this detector runs.
    pub fn spec(&self) -> &ModelSpec {
        &self.spec
    }

    /// Finds objects in `image`, best score first, all with `score >= MIN_SCORE`.
    ///
    /// Boxes are in `image` pixels. Sensitivity filtering (score, box size, motion) is the
    /// caller's job through [`moving::verdict`].
    ///
    /// # Errors
    /// [`DetectError::BadImage`] for inconsistent buffers, [`DetectError::BadOutput`] if the
    /// model's output isn't the expected YOLOX shape, [`DetectError::Model`] if inference fails.
    pub fn detect(&self, image: &Image) -> Result<Vec<Detection>, DetectError> {
        let side = self.spec.input as usize;
        let lb = pre::letterbox(image, self.spec.input)?;
        let input = tract_ndarray::Array4::from_shape_vec((1, 3, side, side), lb.data)
            .map_err(|e| DetectError::Model(e.to_string()))?;
        let outputs = self
            .plan
            .run(tvec!(Tensor::from(input).into()))
            .map_err(|e| DetectError::Model(format!("{e:#}")))?;
        let out = outputs
            .first()
            .ok_or_else(|| DetectError::BadOutput("the model has no output".into()))?;
        let view = out
            .to_plain_array_view::<f32>()
            .map_err(|e| DetectError::BadOutput(format!("{e:#}")))?;
        let raw = view
            .as_slice()
            .ok_or_else(|| DetectError::BadOutput("output isn't contiguous".into()))?;
        let found = post::decode(raw, self.spec.input, lb.scale, MIN_SCORE)?;
        Ok(post::detections(
            &found,
            lb.scale,
            image.width(),
            image.height(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// Reports one box at (1, 2)..(3, 4) of whatever picture it is given, and remembers the
    /// size of that picture.
    struct Spy(Mutex<Vec<(u32, u32)>>);

    impl Engine for Spy {
        fn input(&self) -> u32 {
            640
        }

        fn detect(&self, image: &Image) -> Result<Vec<Detection>, DetectError> {
            self.0.lock().unwrap().push((image.width(), image.height()));
            Ok(vec![Detection {
                label: Label::Person,
                class: 0,
                score: 0.9,
                bbox: [1.0, 2.0, 3.0, 4.0],
                scale: 1.0,
            }])
        }
    }

    #[test]
    fn auto_threads_is_between_one_and_four() {
        assert!((1..=4).contains(&auto_threads()));
    }

    #[test]
    fn with_threads_returns_the_closures_value_on_this_thread() {
        let here = std::thread::current().id();
        for n in [0, 1, 2, 4] {
            assert_eq!(
                with_threads(n, || (n, std::thread::current().id())),
                (n, here)
            );
        }
        // The override is gone afterwards: a nested call with 1 still works.
        assert_eq!(with_threads(2, || with_threads(1, || 7)), 7);
    }

    #[test]
    fn region_detections_are_mapped_back_to_the_whole_image() {
        let data = vec![0u8; 10 * 8 * 3];
        let img = Image::Rgb {
            width: 10,
            height: 8,
            data: &data,
        };
        let spy = Spy(Mutex::new(Vec::new()));
        let found = detect_region(&spy, &img, [4, 3, 9, 7]).unwrap();
        assert_eq!(
            *spy.0.lock().unwrap(),
            [(5, 4)],
            "the engine saw the crop only"
        );
        assert_eq!(found[0].bbox, [5.0, 5.0, 7.0, 7.0]);
        assert!(matches!(
            detect_region(&spy, &img, [4, 3, 11, 7]),
            Err(DetectError::BadImage(_))
        ));
    }
}
