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
